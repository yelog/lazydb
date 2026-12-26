use super::*;
use crate::db::catalog::{ForeignKeyLink, LinkPage, LinkRequest};

const SCAN_TABLES: u32 = 128;
const SCAN_SLICE: Duration = Duration::from_secs(2);

fn catalog_error(error: sqlx::Error) -> DatabaseError {
    DatabaseError::from_sqlx(error, ErrorCategory::Sql)
}

struct ParentTable {
    name: String,
    columns: HashMap<String, String>,
    primary_key: Vec<String>,
}

impl ParentTable {
    async fn load(
        connection: &mut SqliteConnection,
        schema: &str,
        quoted_schema: &str,
        name: &str,
    ) -> Result<Self, DatabaseError> {
        let rows: Vec<(String, String, i64)> = sqlx::query_as(AssertSqlSafe(format!(
            "SELECT t.name, c.name, c.pk FROM {quoted_schema}.sqlite_schema t \
             CROSS JOIN pragma_table_xinfo(t.name, ?) c \
             WHERE t.type = 'table' AND t.name = ? COLLATE NOCASE ORDER BY c.pk"
        )))
        .bind(schema)
        .bind(name)
        .fetch_all(connection)
        .await
        .map_err(catalog_error)?;
        let mut parent = Self {
            name: rows
                .first()
                .map_or_else(|| name.to_owned(), |r| r.0.clone()),
            columns: HashMap::new(),
            primary_key: Vec::new(),
        };
        for (_, column, pk) in rows {
            if pk > 0 {
                parent.primary_key.push(column.clone());
            }
            parent.columns.insert(column.to_ascii_lowercase(), column);
        }
        Ok(parent)
    }

    fn resolve(&self, columns: &[Option<String>]) -> Option<Vec<String>> {
        if columns.iter().all(Option::is_none) {
            return (self.primary_key.len() == columns.len()).then(|| self.primary_key.clone());
        }
        columns
            .iter()
            .map(|name| {
                self.columns
                    .get(&name.as_ref()?.to_ascii_lowercase())
                    .cloned()
            })
            .collect()
    }
}

impl SqliteAdapter {
    /// Look up an identifier by exact catalog spelling, independent of fuzzy search limits.
    pub(crate) async fn exact_relations(
        &self,
        name: &QualifiedName,
        scope: &CatalogScope,
    ) -> Result<Vec<CatalogEntry>, DatabaseError> {
        let mut matches = Vec::new();
        if !scope.allows_database(&self.database)
            || name
                .database
                .as_ref()
                .is_some_and(|db| db != &self.database)
        {
            return Ok(matches);
        }
        let _permit = self.acquire_operation().await?;
        let mut tx = self.pool.begin().await.map_err(catalog_error)?;
        let database = self.database_entry()?;
        for alias in self.database_aliases(&mut tx).await? {
            if !scope.allows_schema(&self.database, &alias)
                || name.schema.as_ref().is_some_and(|s| s != &alias)
            {
                continue;
            }
            let sql = format!(
                "SELECT type, name FROM {}.sqlite_schema WHERE type IN ('table','view') \
                 AND name NOT GLOB 'sqlite_*' AND name = ? COLLATE BINARY",
                self.quote_identifier(&alias)
            );
            if let Some(row) = sqlx::query(AssertSqlSafe(sql))
                .bind(&name.object)
                .fetch_optional(&mut *tx)
                .await
                .map_err(catalog_error)?
            {
                let schema = self.schema_entry(&database, &alias)?;
                matches.push(self.object_search_entry(&schema, &row)?);
                if matches.len() == 5 {
                    break;
                }
            }
        }
        tx.rollback().await.map_err(catalog_error)?;
        Ok(matches)
    }

    pub(crate) async fn foreign_key_links(
        &self,
        relation: &CatalogEntry,
        scope: &CatalogScope,
        request: LinkRequest,
    ) -> Result<LinkPage, DatabaseError> {
        let name = &relation.qualified_name;
        let schema = name
            .schema
            .as_deref()
            .ok_or_else(|| catalog_internal("Missing SQLite schema"))?;
        if name.database.as_ref() != Some(&self.database)
            || !scope.allows_schema(&self.database, schema)
            || relation.id.connection_id != self.connection_id
        {
            return Err(DatabaseError::configuration(
                "Relation is outside the selected catalog",
            ));
        }
        let _permit = self.acquire_operation().await?;
        let mut tx = self.pool.begin().await.map_err(catalog_error)?;
        let quoted = self.quote_identifier(schema);
        let version: i64 =
            sqlx::query_scalar(AssertSqlSafe(format!("PRAGMA {quoted}.schema_version")))
                .fetch_one(&mut *tx)
                .await
                .map_err(catalog_error)?;
        let mut page = LinkPage {
            revision: version.to_string(),
            links: Vec::new(),
            next_table: None,
        };
        let tables = if request.incoming {
            // An FK cannot reference a different attached database. Restrict
            // the scan to ordinary tables in this alias, skipping virtual/shadow tables.
            let mut tables: Vec<String> = sqlx::query_scalar(
                "SELECT name FROM pragma_table_list() WHERE \"schema\" = ? AND type = 'table' \
                 AND name NOT GLOB 'sqlite_*' ORDER BY name COLLATE BINARY LIMIT ? OFFSET ?",
            )
            .bind(schema)
            .bind(i64::from(SCAN_TABLES + 1))
            .bind(i64::from(request.table_offset))
            .fetch_all(&mut *tx)
            .await
            .map_err(catalog_error)?;
            if tables.len() > SCAN_TABLES as usize {
                tables.pop();
                page.next_table = request.table_offset.checked_add(SCAN_TABLES);
            }
            tables
        } else {
            vec![name.object.clone()]
        };
        let mut skip = request.edge_offset;
        let mut parents = HashMap::new();
        let start = std::time::Instant::now();
        'tables: for (offset, table) in tables.into_iter().enumerate() {
            // Always advance at least one table. The hard request deadline
            // still covers individual stalled catalog calls.
            if offset > 0 && skip == 0 && start.elapsed() >= SCAN_SLICE {
                page.next_table = request.table_offset.checked_add(offset as u32);
                break;
            }
            for (id, fk) in Self::foreign_key_groups(&mut tx, schema, &table).await? {
                if !(request.outgoing && table == name.object
                    || request.incoming
                        && fk.referenced_relation.eq_ignore_ascii_case(&name.object))
                {
                    continue;
                }
                let parent_key = fk.referenced_relation.to_ascii_lowercase();
                // Apply the same reserved-name exclusion as exact lookup to both ends.
                if parent_key.starts_with("sqlite_") {
                    continue;
                }
                if skip > 0 {
                    skip -= 1;
                    continue;
                }
                // SQLite accepts references to missing columns. Resolve the catalog
                // spelling once per parent, including for many incoming constraints.
                let parent = match parents.entry(parent_key) {
                    std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::hash_map::Entry::Vacant(entry) => entry.insert(
                        ParentTable::load(&mut tx, schema, &quoted, &fk.referenced_relation)
                            .await?,
                    ),
                };
                page.links.push(ForeignKeyLink {
                    constraint: format!("fk_{table}_{id}"),
                    from: child_qualified_name(&self.database, schema, &table),
                    to: child_qualified_name(&self.database, schema, &parent.name),
                    column_pairs: parent
                        .resolve(&fk.referenced_columns)
                        .filter(|cols| cols.len() == fk.columns.len())
                        .map(|cols| fk.columns.into_iter().zip(cols).collect()),
                });
                if page.links.len() > request.limit {
                    break 'tables;
                }
            }
        }
        tx.rollback().await.map_err(catalog_error)?;
        Ok(page)
    }
}

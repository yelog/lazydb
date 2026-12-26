use super::*;
use crate::db::catalog::{ForeignKeyLink, LinkPage, LinkRequest};

impl PostgresAdapter {
    pub(crate) async fn exact_relations(
        &self,
        name: &QualifiedName,
        scope: &CatalogScope,
    ) -> Result<Vec<CatalogEntry>, DatabaseError> {
        let db = &self.current_database;
        if !scope.allows_database(db)
            || name
                .database
                .as_ref()
                .is_some_and(|requested| requested != db)
        {
            return Ok(Vec::new());
        }
        let rows = sqlx::query(
            r#"
            SELECT n.nspname::text AS schema, c.oid::bigint AS oid, c.relkind::text AS kind,
                   pg_catalog.obj_description(c.oid, 'pg_class') AS comment
            FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
            WHERE c.relkind IN ('r','p','m','v') AND c.relname::text = $1
              AND n.nspname <> 'information_schema' AND n.nspname NOT LIKE 'pg\_%' ESCAPE '\'
              AND ($2::text IS NULL OR n.nspname::text = $2)
              AND ($3::text[] IS NULL OR n.nspname::text = ANY($3))
            ORDER BY n.nspname COLLATE "C" LIMIT 5
        "#,
        )
        .bind(&name.object)
        .bind(&name.schema)
        .bind(search_schemas(scope, db))
        .fetch_all(&self.pool)
        .await
        .map_err(sql_error)?;
        rows.into_iter()
            .map(|row| {
                let kind = match row
                    .try_get::<String, _>("kind")
                    .map_err(decode_error)?
                    .as_str()
                {
                    "r" | "p" => CatalogKind::Table,
                    "m" => CatalogKind::MaterializedView,
                    "v" => CatalogKind::View,
                    _ => return Err(catalog_internal("Unknown PostgreSQL relation kind")),
                };
                let schema: String = row.try_get("schema").map_err(decode_error)?;
                let oid: i64 = row.try_get("oid").map_err(decode_error)?;
                let (native_kind, expandable) = search_kind_properties(kind)?;
                CatalogEntry::relation(
                    CatalogId::new(
                        self.connection_id,
                        kind,
                        [
                            db.clone(),
                            schema.clone(),
                            name.object.clone(),
                            oid.to_string(),
                        ],
                    ),
                    CatalogId::new(self.connection_id, CatalogKind::Schema, [db, &schema]),
                    qualified_object(db, &schema, &name.object),
                    native_kind,
                    OptionalMetadata::Supported(row.try_get("comment").map_err(decode_error)?),
                    expandable,
                )
                .map_err(catalog_invariant)
            })
            .collect()
    }

    pub(crate) async fn foreign_key_links(
        &self,
        relation: &CatalogEntry,
        scope: &CatalogScope,
        request: LinkRequest,
    ) -> Result<LinkPage, DatabaseError> {
        let mut tx = self.pool.begin().await.map_err(sql_error)?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await
            .map_err(sql_error)?;
        let verified = self
            .verify_relation(
                &mut tx,
                &relation.id,
                &CatalogTarget::RelationChildren {
                    relation: relation.id.clone(),
                },
                false,
            )
            .await?;
        if !scope.allows_schema(&verified.database, &verified.schema) {
            return Err(DatabaseError::configuration(
                "Relation is outside the selected catalog",
            ));
        }
        // One constraint row per FK, including self-references. Compute the
        // cursor revision over visible relationships only, before paging.
        let rows = sqlx::query(r#"
            WITH links AS (
              SELECT k.oid, k.conname::text AS constraint_name,
                     sn.nspname::text AS source_schema, s.relname::text AS source_table,
                     tn.nspname::text AS target_schema, t.relname::text AS target_table,
                     ARRAY(SELECT a.attname::text FROM pg_catalog.unnest(k.conkey)
                         WITH ORDINALITY AS key(num, pos)
                         JOIN pg_catalog.pg_attribute a ON a.attrelid=s.oid AND a.attnum=key.num
                         ORDER BY key.pos) AS source_columns,
                     ARRAY(SELECT a.attname::text FROM pg_catalog.unnest(k.confkey)
                         WITH ORDINALITY AS key(num, pos)
                         JOIN pg_catalog.pg_attribute a ON a.attrelid=t.oid AND a.attnum=key.num
                         ORDER BY key.pos) AS target_columns
              FROM pg_catalog.pg_constraint k
              JOIN pg_catalog.pg_class s ON s.oid=k.conrelid
              JOIN pg_catalog.pg_class t ON t.oid=k.confrelid
              JOIN pg_catalog.pg_namespace sn ON sn.oid=s.relnamespace
              JOIN pg_catalog.pg_namespace tn ON tn.oid=t.relnamespace
              WHERE k.contype='f' AND (($1 AND k.conrelid=$3::oid) OR ($2 AND k.confrelid=$3::oid))
                AND sn.nspname <> 'information_schema' AND sn.nspname NOT LIKE 'pg\_%' ESCAPE '\'
                AND tn.nspname <> 'information_schema' AND tn.nspname NOT LIKE 'pg\_%' ESCAPE '\'
                AND ($4::text[] IS NULL OR (sn.nspname::text=ANY($4) AND tn.nspname::text=ANY($4)))
            )
            SELECT links.*, (SELECT pg_catalog.md5(pg_catalog.string_agg(l::text,'|' ORDER BY l.oid))
                            FROM links l) AS revision
            FROM links ORDER BY oid LIMIT $5 OFFSET $6
        "#)
        .bind(request.outgoing).bind(request.incoming)
        .bind(relation_oid(verified.oid)?)
        .bind(search_schemas(scope, &verified.database))
        .bind((request.limit + 1) as i64)
        .bind(i64::from(request.edge_offset))
        .fetch_all(&mut *tx).await.map_err(sql_error)?;
        tx.rollback().await.map_err(sql_error)?;
        let revision = rows
            .first()
            .map(|row| row.try_get("revision"))
            .transpose()
            .map_err(decode_error)?
            .unwrap_or_default();
        let mut links = Vec::with_capacity(rows.len());
        for row in rows {
            let source: Vec<String> = row.try_get("source_columns").map_err(decode_error)?;
            let target: Vec<String> = row.try_get("target_columns").map_err(decode_error)?;
            let endpoint = |schema: &str, table: &str| -> Result<_, DatabaseError> {
                Ok(qualified_object(
                    &verified.database,
                    row.try_get(schema).map_err(decode_error)?,
                    row.try_get(table).map_err(decode_error)?,
                ))
            };
            links.push(ForeignKeyLink {
                constraint: row.try_get("constraint_name").map_err(decode_error)?,
                from: endpoint("source_schema", "source_table")?,
                to: endpoint("target_schema", "target_table")?,
                column_pairs: (!source.is_empty() && source.len() == target.len())
                    .then(|| source.into_iter().zip(target).collect()),
            });
        }
        Ok(LinkPage {
            revision,
            links,
            next_table: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::DatabaseConnection;
    use crate::profile::import_connection_url;

    #[tokio::test]
    #[ignore = "requires an isolated PostgreSQL database with schema creation privileges"]
    async fn postgres_relationships_respect_both_endpoints_and_composite_key_order() {
        let url = std::env::var("LAZYDB_TEST_POSTGRES_URL").expect("set LAZYDB_TEST_POSTGRES_URL");
        let imported = import_connection_url(&url, None).unwrap();
        let conn =
            DatabaseConnection::connect(&imported.profile, imported.transient_password.as_ref())
                .await
                .unwrap();
        let DatabaseConnection::Postgres(db) = &conn else {
            panic!("PostgreSQL required")
        };
        let schema = format!("fk_{}", Uuid::new_v4().simple());
        let hidden = format!("{schema}_other");
        conn.execute(&format!(
            r#"
            CREATE SCHEMA {schema};
            CREATE SCHEMA {hidden};
            CREATE TABLE {schema}.customers(id integer, tenant integer, PRIMARY KEY(tenant,id));
            CREATE TABLE {hidden}.sensitive(id integer PRIMARY KEY);
            CREATE TABLE {schema}."order.items"(id int PRIMARY KEY, tenant int, customer int,
                parent int REFERENCES {schema}."order.items"(id),
                hidden_id int REFERENCES {hidden}.sensitive(id),
                FOREIGN KEY(tenant,customer) REFERENCES {schema}.customers);
            CREATE TABLE {schema}.items(p int REFERENCES {schema}."order.items"(id));
            CREATE TABLE {hidden}.items(p int REFERENCES {schema}."order.items"(id));
        "#
        ))
        .await
        .unwrap();
        let scope =
            CatalogScope::for_profile(DatabaseKind::Postgres, &db.current_database, Some(&schema));
        let exact = |object: &str| QualifiedName {
            database: None,
            schema: None,
            object: object.to_owned(),
        };
        let entries = db
            .exact_relations(&exact("order.items"), &scope)
            .await
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert!(
            db.exact_relations(&exact("sensitive"), &scope)
                .await
                .unwrap()
                .is_empty()
        );
        let request = LinkRequest {
            incoming: true,
            outgoing: true,
            table_offset: 0,
            edge_offset: 0,
            limit: 50,
        };
        let all = db
            .foreign_key_links(&entries[0], &scope, request)
            .await
            .unwrap();
        let page = db
            .foreign_key_links(
                &entries[0],
                &scope,
                LinkRequest {
                    edge_offset: 2,
                    ..request
                },
            )
            .await
            .unwrap();
        conn.execute(&format!(
            "DROP SCHEMA {hidden} CASCADE; DROP SCHEMA {schema} CASCADE;"
        ))
        .await
        .unwrap();
        conn.close().await;
        assert_eq!(all.links.len(), 3);
        assert_eq!(page.revision, all.revision);
        assert_eq!(page.links.len(), 1);
        assert_eq!(page.links[0].constraint, all.links[2].constraint);
        assert_eq!(all.links.iter().filter(|l| l.from == l.to).count(), 1);
        assert!(
            all.links
                .iter()
                .all(|l| l.from.schema.as_ref() == Some(&schema)
                    && l.to.schema.as_ref() == Some(&schema))
        );
        let customer = all
            .links
            .iter()
            .find(|l| l.to.object == "customers")
            .unwrap();
        assert_eq!(
            customer.column_pairs,
            Some(vec![
                ("tenant".into(), "tenant".into()),
                ("customer".into(), "id".into())
            ])
        );
    }
}

//! Read-only Explorer listings. Metadata consumers that need an exact total or
//! multiple dependent queries per object still use the snapshot path.
use super::*;

pub(crate) fn explorer_groups(kind: DatabaseKind) -> &'static [ObjectGroup] {
    use ObjectGroup::*;
    match kind {
        DatabaseKind::MySql => &[Tables, Views, Functions, Procedures, Triggers],
        DatabaseKind::MariaDb => &[Tables, Views, Functions, Procedures, Triggers, Sequences],
        DatabaseKind::TiDb => &[Tables, Views],
        _ => &[],
    }
}

#[derive(Clone, Copy)]
pub(super) enum CatalogListing {
    Snapshot { lower_case_table_names: i64 },
    Explorer,
}

pub(super) fn listing_count(
    exact: Option<u64>,
    continuation: bool,
    len: usize,
    has_more: bool,
) -> Result<CatalogCount, DatabaseError> {
    match exact {
        Some(count) => Ok(CatalogCount::Exact(count)),
        None if continuation => Ok(CatalogCount::Unknown),
        None if has_more => Ok(CatalogCount::AtLeast(page_limit(len)? as u64)),
        None => exact_count(len),
    }
}

// DATABASE() is the requested mirrored namespace. Keep the non-binary
// predicates for information_schema lookup and require byte-for-byte identity
// before publishing names. The two outer joins distinguish an empty database
// from one that is hidden, missing, or resolved with a different spelling.
pub(super) fn login_sql() -> AssertSqlSafe<String> {
    AssertSqlSafe(format!(
        r#"SELECT probe.*, CURRENT_ROLE() AS active_role,
                  s.schema_name AS namespace_name, t.table_name AS table_name
           FROM ({PROBE_SQL}) probe
           LEFT JOIN information_schema.schemata s ON s.schema_name=DATABASE()
             AND BINARY s.schema_name=BINARY probe.current_database
             AND @@lower_case_table_names IN (0,1,2)
             AND s.schema_name NOT IN ('information_schema','mysql','performance_schema','sys')
           LEFT JOIN information_schema.tables t ON t.table_schema=DATABASE()
             AND BINARY t.table_schema=BINARY s.schema_name AND t.table_type='BASE TABLE'
           ORDER BY BINARY t.table_name LIMIT 100"#
    ))
}

pub(super) fn login_page(
    server: ServerInfo,
    schema: &str,
    rows: &[MySqlRow],
) -> Result<ExplorerLogin, DatabaseError> {
    let first = &rows[0];
    let present = supports_catalog_version_for_kind(server.kind, &server.version)
        && server.database == schema
        && server.current_user.as_ref().is_some_and(|u| !u.is_empty())
        && first
            .try_get::<Option<String>, _>("namespace_name")
            .map_err(decode_error)?
            .as_deref()
            == Some(schema);
    // A live result already reflects role grants. The account identifier on
    // its own is not enough to validate a cached page under an active role.
    let role: Option<String> = first.try_get("active_role").map_err(decode_error)?;
    let allow_cache =
        present && role.is_none_or(|role| role.is_empty() || role.eq_ignore_ascii_case("NONE"));
    let mut tables = Vec::with_capacity(rows.len());
    for row in rows {
        if let Some(name) = row.try_get("table_name").map_err(decode_error)? {
            tables.push((name, None));
        }
    }
    Ok(ExplorerLogin {
        server,
        tables: present.then_some(tables),
        allow_cache,
    })
}

// Validate on this physical connection. Pools routed through a proxy may
// encounter different server versions or case rules on later acquisitions.
// The scalar subquery preserves the server checks even for a missing schema.
const EXPLORER_NAMESPACE_SQL: &str = r#"
SELECT VERSION(), CAST(@@lower_case_table_names AS CHAR),
       (SELECT schema_name FROM information_schema.schemata
         WHERE schema_name NOT IN ('information_schema','mysql','performance_schema','sys')
           AND (BINARY schema_name = BINARY ?
                OR (@@lower_case_table_names IN (1,2) AND LOWER(schema_name) = LOWER(?)))
         LIMIT 1)
"#;

fn verified_name(
    target: &CatalogTarget,
    lower_case: i64,
    expected: &str,
    actual: Option<String>,
) -> Result<String, DatabaseError> {
    if let CatalogTarget::Groups { schema } | CatalogTarget::Objects { schema, .. } = target
        && !canonical_name_matches(lower_case, expected, &schema.native_path[1])
    {
        return Err(catalog_target_not_found(target));
    }
    actual
        .filter(|name| canonical_name_matches(lower_case, name, expected))
        .ok_or_else(|| catalog_target_not_found(target))
}

impl MySqlAdapter {
    pub(crate) async fn load_explorer_page(
        &self,
        request: &CatalogRequest,
    ) -> Result<CatalogPage, DatabaseError> {
        self.validate_page_request(request)?;
        let target = &request.key.target;
        let expected = match target {
            CatalogTarget::Databases => None,
            CatalogTarget::Schemas { database } => Some(database.native_path[0].as_str()),
            // Trigger ownership and relation details require multiple reads
            // from a consistent snapshot.
            CatalogTarget::Objects {
                group: ObjectGroup::Triggers,
                ..
            }
            | CatalogTarget::ProjectionChildren { .. }
            | CatalogTarget::RelationChildren { .. } => {
                return self.load_catalog_page(request).await;
            }
            CatalogTarget::Groups { schema } | CatalogTarget::Objects { schema, .. } => {
                Some(schema.native_path[0].as_str())
            }
        };
        let mut connection = self
            .pool
            .acquire()
            .await
            .map_err(|error| DatabaseError::from_sqlx(error, ErrorCategory::Network))?;
        let row = sqlx::query(EXPLORER_NAMESPACE_SQL)
            .bind(expected)
            .bind(expected)
            .fetch_one(&mut *connection)
            .await
            .map_err(sql_error)?;
        let version: String = row.try_get(0).map_err(decode_error)?;
        if !supports_catalog_version_for_kind(self.kind, &version) {
            return Err(unsupported_catalog_version(self.kind, &version));
        }
        let lower_case: i64 = row
            .try_get::<String, _>(1)
            .map_err(decode_error)?
            .parse()
            .map_err(|_| {
                catalog_internal("MySQL returned an invalid lower_case_table_names value")
            })?;
        if !(0..=2).contains(&lower_case) {
            return Err(catalog_internal(format!(
                "MySQL returned unsupported lower_case_table_names value {lower_case}"
            )));
        }

        let Some(expected) = expected else {
            return self
                .load_database_page(&mut connection, request, CatalogListing::Explorer)
                .await;
        };
        let database = verified_name(
            target,
            lower_case,
            expected,
            row.try_get(2).map_err(decode_error)?,
        )?;
        match target {
            CatalogTarget::Schemas { .. } => self.mirrored_schema_page(request, database),
            CatalogTarget::Groups { .. } => {
                self.load_group_page(&mut connection, request, database)
                    .await
            }
            CatalogTarget::Objects { schema, group } => {
                self.load_object_page(
                    &mut connection,
                    request,
                    schema,
                    *group,
                    database,
                    CatalogListing::Explorer,
                )
                .await
            }
            _ => unreachable!("only schema and object listings need a database"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listings_only_infer_totals_for_complete_first_pages() {
        assert_eq!(
            listing_count(None, false, 0, false).unwrap(),
            CatalogCount::Exact(0)
        );
        assert_eq!(
            listing_count(None, false, 100, false).unwrap(),
            CatalogCount::Exact(100)
        );
        assert_eq!(
            listing_count(None, false, 100, true).unwrap(),
            CatalogCount::AtLeast(101)
        );
        assert_eq!(
            listing_count(None, true, 2, false).unwrap(),
            CatalogCount::Unknown
        );
        assert_eq!(
            listing_count(Some(102), true, 2, false).unwrap(),
            CatalogCount::Exact(102)
        );
    }

    #[test]
    fn verified_names_preserve_server_case_rules_and_reject_missing_databases() {
        let schema = CatalogId::new(Uuid::new_v4(), CatalogKind::Schema, ["App", "app"]);
        let target = CatalogTarget::groups(schema).unwrap();
        let check =
            |mode, name: Option<&str>| verified_name(&target, mode, "App", name.map(str::to_owned));
        assert!(check(0, Some("App")).is_err());
        assert!(check(1, None).is_err());
        assert!(check(2, Some("Other")).is_err());
        assert_eq!(check(1, Some("app")).unwrap(), "app");
        assert_eq!(check(2, Some("App")).unwrap(), "App");
    }

    #[tokio::test]
    async fn explorer_pages_match_catalog_snapshots_when_configured() {
        for key in [
            "LAZYDB_TEST_MYSQL_URL",
            "LAZYDB_TEST_MARIADB_URL",
            "LAZYDB_TEST_TIDB_URL",
        ] {
            let Some(url) = std::env::var(key).ok().filter(|url| !url.trim().is_empty()) else {
                continue;
            };
            let imported =
                crate::profile::import_connection_url(&url, Some("explorer-pages")).unwrap();
            let profile = &imported.profile;
            let adapter = MySqlAdapter::connect(profile, imported.transient_password.as_ref())
                .await
                .unwrap();
            let db = profile
                .database
                .as_deref()
                .expect("test URL must select a database");
            let schema = CatalogId::new(profile.id, CatalogKind::Schema, [db, db]);
            let mut targets = vec![
                CatalogTarget::Databases,
                CatalogTarget::schemas(CatalogId::new(profile.id, CatalogKind::Database, [db]))
                    .unwrap(),
                CatalogTarget::groups(schema.clone()).unwrap(),
            ];
            for &group in explorer_groups(profile.kind) {
                targets.push(CatalogTarget::objects(schema.clone(), group).unwrap());
            }
            for target in targets {
                let mut request = CatalogRequest {
                    key: CatalogRequestKey {
                        connection: ConnectionIdentity {
                            profile_id: profile.id,
                            generation: 1,
                        },
                        catalog_epoch: 1,
                        request_id: 1,
                        target,
                        cursor: None,
                    },
                    scope: profile.catalog_scope.clone(),
                    page_size: 2,
                };
                // Compare the first and a continuation page without walking a large fixture.
                for _ in 0..2 {
                    let expected = adapter.load_catalog_page(&request).await.unwrap();
                    let page = adapter.load_explorer_page(&request).await.unwrap();
                    assert_eq!(page.entries, expected.entries);
                    assert_eq!(page.group_summaries, expected.group_summaries);
                    assert_eq!(page.next_cursor, expected.next_cursor);
                    if page.next_cursor.is_none() {
                        break;
                    }
                    request.key.cursor = page.next_cursor;
                    request.key.request_id += 1;
                }
            }
            adapter.close().await;
        }
    }
}

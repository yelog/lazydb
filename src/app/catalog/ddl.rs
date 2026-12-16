use super::*;
use crate::{
    model::explorer::CatalogTree,
    sql::{CatalogChangeImpact, CatalogChangeKind, CatalogChangeName},
};

impl App {
    pub(crate) fn reconcile_catalog_change(
        &mut self,
        tab_id: Uuid,
        impact: CatalogChangeImpact,
    ) -> Vec<Command> {
        if impact.is_none() {
            return Vec::new();
        }
        // The user may already have switched to another console. Validate
        // the session that ran this statement, not the currently focused tab.
        let Some(tab) = self
            .tabs
            .iter()
            .find(|tab| tab.id() == tab_id)
            .and_then(WorkspaceTab::as_console)
        else {
            return Vec::new();
        };
        let Some(target) = tab.execution_target.as_ref() else {
            return Vec::new();
        };
        let Some(session) = self.sessions.get(target) else {
            return Vec::new();
        };
        if session.status != crate::model::session::SessionStatus::Connected
            || tab
                .execution_connection
                .is_some_and(|id| id != session.identity)
            || tab.last_execution.as_ref().is_some_and(|last| {
                last.draft.connection != session.identity || last.draft.target != *target
            })
        {
            return Vec::new();
        }
        let profile_id = target.profile_id;
        let uncertain = tab.transaction_state == TransactionState::OutcomeUnknown;
        self.catalog_cache.invalidate(profile_id);
        let mut commands = if !uncertain
            && let Some((targets, obsolete)) = self.local_ddl_targets(target, &impact)
            && self.discard_ddl_metadata(profile_id, &targets, &obsolete)
        {
            self.commands_for_catalog_targets_with_intent(
                profile_id,
                &targets,
                CatalogRequestIntent::RefreshShallow,
            )
        } else {
            // A role change or ambiguous outcome must never leave the old
            // snapshot visible while waiting for a refresh that may fail.
            if uncertain || impact.invalidates_visibility() {
                self.clear_profile_catalog(profile_id, ExplorerConnectionStatus::Online);
                if let Some(state) = self.explorer.normalized.profiles.get_mut(&profile_id) {
                    state.advance_catalog_epoch();
                }
            }
            let commands =
                self.commands_for_catalog_targets(profile_id, &[CatalogTarget::Databases]);
            if let Some(Command::LoadCatalogPage(request)) = commands.first() {
                self.catalog_sync_pending = Some(request.key.connection);
                self.notify_info("Catalog", "Syncing catalog after SQL change");
            }
            commands
        };
        self.sync_catalog_consumers(profile_id);
        // Reject in-flight results from before the mutation and reissue the
        // live search using the updated catalog, including permission changes.
        if self.connection.profile_id == Some(profile_id) && self.omni.is_some() {
            let previous = self.omni_search_command();
            if let Some(omni) = self.omni.as_mut() {
                omni.query_changed();
            }
            self.refresh_omni_items();
            commands.extend(self.replace_omni_search(previous));
        }
        commands
    }

    fn discard_ddl_metadata(
        &mut self,
        profile_id: Uuid,
        targets: &[CatalogTarget],
        obsolete: &[CatalogId],
    ) -> bool {
        let tree = &mut self.explorer.normalized;
        let fallback = tree.selection_fallback_chain();
        let Some(state) = tree.profiles.get_mut(&profile_id) else {
            return false;
        };
        let mut removed = HashSet::new();
        for id in obsolete {
            let Ok(subtree) = state.catalog.remove_subtree(id) else {
                return false;
            };
            removed.extend(subtree);
        }
        // Keep the parent and unrelated subtrees. An obsolete column must
        // disappear from search and completion before the first reply.
        for target in targets {
            if matches!(
                target,
                CatalogTarget::RelationChildren { .. } | CatalogTarget::ProjectionChildren { .. }
            ) {
                let owner = owner_for_target(profile_id, target);
                let Ok(children) = state.catalog.reconcile_page(&owner, Vec::new()) else {
                    return false;
                };
                removed.extend(children);
            }
        }
        if !removed.is_empty() {
            state.remove_catalog_state_for(&removed);
            tree.reconcile_after_catalog_change(fallback);
        }
        true
    }

    /// Resolve against the actual catalog. Reconstructing a relation ID from
    /// SQL loses native identity components such as a PostgreSQL OID.
    pub(crate) fn local_ddl_targets(
        &self,
        target: &ExecutionTarget,
        impact: &CatalogChangeImpact,
    ) -> Option<(Vec<CatalogTarget>, Vec<CatalogId>)> {
        use CatalogChangeKind::*;
        let CatalogChangeImpact::Changed(changes) = impact else {
            return None;
        };
        let profile_id = target.profile_id;
        let profile = self
            .profiles
            .iter()
            .find(|profile| profile.id == profile_id)?;
        let state = self.explorer.normalized.profiles.get(&profile_id)?;
        let connection = *self.explorer.catalog_sessions.get(&profile_id)?;
        if profile.kind != state.kind
            || !target.is_valid(profile)
            || !self.catalog_session_can_serve_database(connection, target)
        {
            return None;
        }
        let dialect = SqlDialect::try_for_database_kind(profile.kind)?;
        let database = self.target_catalog_database(target);
        let catalog = &state.catalog;
        let denied = |owner: &ExplorerOwnerId| {
            matches!(
                state.load_states.get(owner),
                Some(ExplorerLoadState::PermissionDenied { .. })
            )
        };
        if denied(&ExplorerOwnerId::Profile(profile_id))
            || denied(&ExplorerOwnerId::Catalog(CatalogId::new(
                profile_id,
                CatalogKind::Database,
                [database],
            )))
        {
            return None;
        }
        let mut targets = Vec::new();
        let mut refresh = |target| {
            let owner = owner_for_target(profile_id, &target);
            if denied(&owner) {
                return None;
            }
            if (matches!(target, CatalogTarget::Objects { .. })
                || state.has_catalog_snapshot(&owner)
                || state.pending_requests.contains_key(&owner))
                && !targets.contains(&target)
            {
                targets.push(target);
            }
            Some(())
        };
        let mut removed = Vec::new();
        for change in changes {
            let schema = ddl_schema(catalog, target, database, dialect, &change.old_name)?;
            if !profile
                .catalog_scope
                .allows_schema(database, schema.native_path.get(1)?)
                || denied(&ExplorerOwnerId::Catalog(schema.clone()))
            {
                return None;
            }
            // An unqualified RENAME TO stays in the original schema.
            if change.kind == RenameTable
                && change.new_name.parts.len() > 1
                && ddl_schema(catalog, target, database, dialect, &change.new_name)? != schema
            {
                return None;
            }
            let group = match change.kind {
                CreateView | AlterView | DropView => ObjectGroup::Views,
                CreateTable | AlterTable | DropTable | RenameTable => ObjectGroup::Tables,
            };
            catalog.group_state(schema, group)?;
            let mut refresh_group = |group| {
                refresh(CatalogTarget::Objects {
                    schema: schema.clone(),
                    group,
                })
            };
            refresh_group(group)?;

            // SERIAL/IDENTITY columns own sequences, and triggers are
            // catalogued under the schema rather than below their relation.
            if dialect == SqlDialect::Postgres
                && matches!(change.kind, CreateTable | AlterTable | DropTable)
                && catalog
                    .group_state(schema, ObjectGroup::Sequences)
                    .is_some()
            {
                refresh_group(ObjectGroup::Sequences)?;
            }
            if matches!(change.kind, DropTable | DropView | RenameTable)
                && catalog.group_state(schema, ObjectGroup::Triggers).is_some()
            {
                refresh_group(ObjectGroup::Triggers)?;
            }

            let mut matches = catalog.group_children(schema, group).iter().filter(|id| {
                id.native_path
                    .get(2)
                    .is_some_and(|name| same_name(dialect, name, change.old_name.object()))
            });
            let Some(relation) = matches.next() else {
                // PostgreSQL may resolve an unqualified name in public when
                // the selected schema does not contain the relation.
                if dialect == SqlDialect::Postgres
                    && change.old_name.parts.len() == 1
                    && schema.native_path[1] != "public"
                    && !matches!(change.kind, CreateTable | CreateView)
                {
                    return None;
                }
                continue;
            };
            if matches.next().is_some() {
                return None;
            }
            // DROP, RENAME and CREATE over an obsolete entry invalidate its
            // native identity. Never fetch another page for that stale ID.
            if !matches!(change.kind, AlterTable | AlterView) {
                if !removed.contains(relation) {
                    removed.push(relation.clone());
                }
                continue;
            }

            refresh(CatalogTarget::RelationChildren {
                relation: relation.clone(),
            })?;
            if dialect == SqlDialect::ClickHouse && relation.kind == CatalogKind::Table {
                refresh(CatalogTarget::ProjectionChildren {
                    table: relation.clone(),
                })?;
            }
        }
        // A manual transaction can alter a table and later drop it.
        targets.retain(|target| match target {
            CatalogTarget::RelationChildren { relation } => !removed.contains(relation),
            CatalogTarget::ProjectionChildren { table } => !removed.contains(table),
            _ => true,
        });
        (!targets.is_empty()).then_some((targets, removed))
    }
}

fn ddl_schema<'a>(
    catalog: &'a CatalogTree,
    target: &ExecutionTarget,
    database: &str,
    dialect: SqlDialect,
    name: &CatalogChangeName,
) -> Option<&'a CatalogId> {
    use SqlDialect::*;
    let root = CatalogId::new(target.profile_id, CatalogKind::Database, [database]);
    let schemas = catalog.children(&root);
    // MySQL-family and ClickHouse model the database itself as the schema.
    // A partial catalog is not a reliable source of a default search path.
    let schema = match (dialect, name.parts.as_slice()) {
        (MySql | MariaDb | ClickHouse, [_]) => database,
        (MySql | MariaDb | ClickHouse, [db, _]) if db == database => database,
        (MySql | MariaDb | ClickHouse, _) => return None,
        (Sqlite, [_]) => "main",
        (Postgres | Snowflake | BigQuery, [_]) if target.schema.is_some() => {
            target.schema.as_deref()?
        }
        (_, [_]) => {
            let [only] = schemas else { return None };
            only.native_path.get(1)?
        }
        (_, [schema, _]) => schema,
        (Postgres | SqlServer | DuckDb | Snowflake | BigQuery, [db, schema, _])
            if db == database =>
        {
            schema
        }
        _ => return None,
    };
    let mut matches = schemas.iter().filter(|id| {
        matches!(id.native_path.as_slice(), [db, value] if db == database && same_name(dialect, value, schema))
    });
    let result = matches.next()?;
    matches.next().is_none().then_some(result)
}

fn same_name(dialect: SqlDialect, cached: &str, name: &str) -> bool {
    match dialect {
        // sqlparser retains quotes until CatalogChangeName folds identifiers.
        SqlDialect::Postgres
        | SqlDialect::Oracle
        | SqlDialect::Snowflake
        | SqlDialect::ClickHouse => cached == name,
        // Case sensitivity can depend on collation or server configuration.
        // All folded matches must agree on one native identity.
        _ => cached.eq_ignore_ascii_case(name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        db::{
            ServerInfo,
            catalog::{CatalogEntry, ColumnMetadata, OptionalMetadata, QualifiedName},
            query::{QueryOutcome, QueryStats},
        },
        profile::{CatalogScope, import_connection_url},
    };

    fn setup() -> (App, ExecutionTarget, CatalogId, CatalogId) {
        let profile = import_connection_url("postgres://localhost/app", Some("app"))
            .unwrap()
            .profile;
        let target = ExecutionTarget::from_profile(&profile);
        let id = profile.id;
        let mut app = App::new(vec![profile]);
        app.update(Action::NewConsole);
        let connect = app.update(Action::RequestConnect(id));
        let [Command::Connect { generation, .. }] = connect.as_slice() else {
            panic!("unexpected connect commands {connect:?}");
        };
        app.update(Action::ConnectionSucceeded {
            profile_id: id,
            generation: *generation,
            server: ServerInfo {
                kind: DatabaseKind::Postgres,
                version: "16".into(),
                database: "app".into(),
                current_user: None,
            },
            mutation_capabilities: Default::default(),
        });
        app.clear_profile_catalog(id, ExplorerConnectionStatus::Online);
        let state = app.explorer.normalized.profiles.get_mut(&id).unwrap();
        let name = |schema: Option<&str>, object: &str| QualifiedName {
            database: Some("app".into()),
            schema: schema.map(str::to_owned),
            object: object.into(),
        };
        let database = CatalogId::new(id, CatalogKind::Database, ["app"]);
        let schema = CatalogId::new(id, CatalogKind::Schema, ["app", "public"]);
        let table = CatalogId::new(id, CatalogKind::Table, ["app", "public", "Users", "42"]);
        let metadata = OptionalMetadata::Unsupported;
        state
            .catalog
            .insert_subtree(vec![
                CatalogEntry::database(
                    database.clone(),
                    name(None, "app"),
                    "db",
                    metadata.clone(),
                    true,
                )
                .unwrap(),
                CatalogEntry::schema(
                    schema.clone(),
                    database,
                    name(Some("public"), "public"),
                    "schema",
                    metadata.clone(),
                    true,
                )
                .unwrap(),
                CatalogEntry::relation(
                    table.clone(),
                    schema.clone(),
                    name(Some("public"), "Users"),
                    "table",
                    metadata.clone(),
                    true,
                )
                .unwrap(),
                CatalogEntry::relation_child(
                    CatalogId::new(
                        id,
                        CatalogKind::Column,
                        ["app", "public", "Users", "42", "n"],
                    ),
                    table.clone(),
                    name(Some("public"), "n"),
                    "column",
                    metadata,
                    CatalogMetadata::Column(ColumnMetadata::new(1, "INT", true)),
                )
                .unwrap(),
            ])
            .unwrap();
        for group in [ObjectGroup::Tables, ObjectGroup::Views] {
            state
                .catalog
                .set_group_state(&schema, group, CatalogGroupState::default())
                .unwrap();
        }
        state.load_states.insert(
            ExplorerOwnerId::Catalog(table.clone()),
            ExplorerLoadState::Loaded { next_cursor: None },
        );
        app.sync_catalog_consumers(id);
        (app, target, schema, table)
    }

    fn impact(sql: &str) -> CatalogChangeImpact {
        sql::extract_catalog_change_impact(sql, SqlDialect::Postgres)
    }

    #[test]
    fn reloads_only_the_matching_native_identity_and_cancels_superseded_details() {
        let (app, target, schema, users) = setup();
        let tables = CatalogTarget::objects(schema.clone(), ObjectGroup::Tables).unwrap();
        let columns = CatalogTarget::relation_children(users.clone()).unwrap();
        let mut changes = impact(r#"ALTER TABLE "Users" ADD COLUMN n int"#);
        changes.merge(impact(
            r#"ALTER TABLE public."Users" RENAME COLUMN n TO num"#,
        ));
        assert_eq!(
            app.local_ddl_targets(&target, &changes),
            Some((vec![tables.clone(), columns], vec![]))
        );
        changes.merge(impact(r#"DROP TABLE public."Users""#));
        changes.merge(impact(r#"CREATE TABLE public."Users" (id int)"#));
        assert_eq!(
            app.local_ddl_targets(&target, &changes),
            Some((vec![tables.clone()], vec![users.clone()]))
        );
        assert_eq!(
            app.local_ddl_targets(&target, &impact(r#"ALTER TABLE "Users" RENAME TO people"#)),
            Some((vec![tables.clone()], vec![users]))
        );
        assert_eq!(
            app.local_ddl_targets(&target, &impact("CREATE TABLE Users (id INT)")),
            Some((vec![tables], vec![]))
        );
        assert_eq!(
            app.local_ddl_targets(&target, &impact("CREATE VIEW v AS SELECT 1")),
            Some((
                vec![CatalogTarget::objects(schema, ObjectGroup::Views).unwrap()],
                vec![]
            ))
        );
    }

    #[test]
    fn manual_ddl_waits_for_commit_and_leaves_rollback_untouched() {
        for commit in [false, true] {
            let (mut app, target, schema, users) = setup();
            let id = target.profile_id;
            let tab_id = app.active_console().id;
            let connection = app.connection.active_identity().unwrap();
            app.active_console_mut().transaction_mode = TransactionMode::Manual;
            app.active_console_mut().transaction_state = TransactionState::Active;
            app.update(Action::ReplaceEditor(
                r#"ALTER TABLE public."Users" DROP COLUMN n"#.into(),
            ));
            app.update(Action::RunActiveSql);
            app.update(Action::ToggleExecutionConfirmationFocus);
            let dispatched = app.update(Action::ConfirmExecution);
            assert!(
                matches!(dispatched.as_slice(), [Command::ManualExecute { .. }]),
                "{dispatched:?}"
            );
            let transaction_generation = app.active_console().transaction_generation;
            let commands = app.update(Action::ManualQueryFinished {
                tab_id,
                connection,
                query_generation: app.active_console().generation,
                transaction_generation,
                outcome: QueryOutcome {
                    result_sets: Vec::new(),
                    stats: QueryStats::new(Default::default(), Default::default(), 0),
                },
            });
            assert!(commands.is_empty());
            assert!(!app.active_console().pending_catalog_change_impact.is_none());
            assert_eq!(
                app.explorer.normalized.profiles[&id]
                    .catalog
                    .children(&users)
                    .len(),
                1
            );
            app.update(if commit {
                Action::CommitTransaction
            } else {
                Action::RollbackTransaction
            });
            let query_generation = app.active_console().generation;
            let commands = app.update(if commit {
                Action::ManualCommitted {
                    tab_id,
                    query_generation,
                    transaction_generation,
                    connection,
                }
            } else {
                Action::ManualRolledBack {
                    tab_id,
                    query_generation,
                    transaction_generation,
                    connection,
                }
            });
            let state = &app.explorer.normalized.profiles[&id];
            assert!(app.active_console().pending_catalog_change_impact.is_none());
            assert_eq!(state.catalog.children(&users).is_empty(), commit);
            assert_eq!(
                app.explorer.completion_indexes[&id]
                    .entries()
                    .iter()
                    .any(|entry| entry.kind == CatalogKind::Column),
                !commit
            );
            if commit {
                let targets: Vec<_> = commands
                    .iter()
                    .filter_map(|command| match command {
                        Command::LoadCatalogPage(request) => Some(request.key.target.clone()),
                        _ => None,
                    })
                    .collect();
                assert_eq!(
                    targets,
                    vec![
                        CatalogTarget::objects(schema, ObjectGroup::Tables).unwrap(),
                        CatalogTarget::relation_children(users).unwrap(),
                    ]
                );
                assert!(app.catalog_sync_pending.is_none());
            } else {
                assert!(commands.is_empty());
            }
        }
    }

    #[test]
    fn drop_evicts_search_and_completion_before_the_new_page_arrives() {
        let (mut app, target, _, users) = setup();
        let id = target.profile_id;
        let tab_id = app.active_console().id;
        app.explorer
            .open_search(app.connection.active_identity(), 1);
        app.explorer.edit_search(|query| query.push_str("Users"));
        app.explorer.refresh_frontend_search();
        assert!(
            !app.explorer
                .search
                .as_ref()
                .unwrap()
                .frontend_match_rows
                .is_empty()
        );
        app.update(Action::OpenOmni);
        app.update(Action::OmniEdit(
            crate::model::text_input::TextInputEdit::Insert('u'),
        ));
        let generation = app.omni.as_ref().unwrap().query_generation;
        let commands = app.reconcile_catalog_change(tab_id, impact(r#"DROP TABLE public."Users""#));
        assert!(
            app.explorer.normalized.profiles[&id]
                .catalog
                .get(&users)
                .is_none()
        );
        assert!(
            app.explorer
                .search
                .as_ref()
                .unwrap()
                .frontend_match_rows
                .is_empty()
        );
        assert!(
            !app.explorer.completion_indexes[&id]
                .entries()
                .iter()
                .any(|entry| entry.owning_relation_id() == Some(&users))
        );
        assert!(commands.iter().any(|command| matches!(command, Command::SearchCatalog { request, .. } if request.generation > generation)));
    }

    #[test]
    fn role_change_purges_the_old_snapshot_before_reloading() {
        let (mut app, target, _, _) = setup();
        let old_epoch = app.explorer.normalized.profiles[&target.profile_id].catalog_epoch;
        let commands =
            app.reconcile_catalog_change(app.active_console().id, impact("SET ROLE reader"));
        assert!(
            matches!(commands.as_slice(), [Command::LoadCatalogPage(request)] if request.key.target == CatalogTarget::Databases)
        );
        let state = &app.explorer.normalized.profiles[&target.profile_id];
        assert!(state.catalog.is_empty());
        assert!(state.catalog_epoch > old_epoch);
        assert!(
            app.explorer
                .completion_indexes
                .get(&target.profile_id)
                .is_none_or(|index| index.entries().is_empty())
        );
        assert_eq!(app.catalog_sync_pending, app.connection.active_identity());
    }

    #[test]
    fn rejects_out_of_scope_unknown_and_denied_targets() {
        let (mut app, target, schema, _) = setup();
        for sql in [
            "DROP TABLE other.public.users",
            "DROP TABLE unknown.users",
            "SET ROLE reader",
        ] {
            assert!(app.local_ddl_targets(&target, &impact(sql)).is_none());
        }
        let change = impact("CREATE TABLE public.items (id INT)");
        app.profiles[0].catalog_scope =
            CatalogScope::for_profile(DatabaseKind::Postgres, "app", Some("other"));
        assert!(app.local_ddl_targets(&target, &change).is_none());
        app.profiles[0].catalog_scope =
            CatalogScope::for_profile(DatabaseKind::Postgres, "app", None);
        app.explorer
            .normalized
            .profiles
            .get_mut(&target.profile_id)
            .unwrap()
            .load_states
            .insert(
                ExplorerOwnerId::Group {
                    parent: schema,
                    group: ObjectGroup::Tables,
                },
                ExplorerLoadState::PermissionDenied { request_id: 1 },
            );
        assert!(app.local_ddl_targets(&target, &change).is_none());
    }
}

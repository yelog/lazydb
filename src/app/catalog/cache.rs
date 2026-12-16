use super::*;
use crate::{
    catalog_cache::Snapshot,
    db::catalog::{CatalogEntry, OptionalMetadata, QualifiedName},
    model::explorer::CatalogTree,
};

impl App {
    pub(super) fn remember_table_page(&self, connection: ConnectionIdentity, schema: &CatalogId) {
        let id = connection.profile_id;
        let Some(profile) = self.profiles.iter().find(|p| p.id == id) else {
            return;
        };
        if !matches!(
            profile.kind,
            DatabaseKind::Postgres
                | DatabaseKind::MySql
                | DatabaseKind::MariaDb
                | DatabaseKind::TiDb
        ) || !self
            .catalog_focus(connection)
            .is_some_and(|f| f.matches(schema))
        {
            return;
        }
        let Some(session) = self.sessions.get_by_identity(connection) else {
            return;
        };
        let Some(server) = session.server.as_ref() else {
            return;
        };
        let Some(name) = schema.native_path.get(1) else {
            return;
        };
        let tables = self.explorer.normalized.profiles[&id]
            .catalog
            .group_children(schema, ObjectGroup::Tables)
            .iter()
            .take(100)
            .filter_map(|table| {
                Some((
                    table.native_path.get(2)?.clone(),
                    table.native_path.get(3).cloned(),
                ))
            })
            .collect();
        self.catalog_cache
            .remember(profile, &session.target, server, name, tables);
    }

    pub(crate) fn restore_verified_catalog(
        &mut self,
        identity: ConnectionIdentity,
        profile: &ConnectionProfile,
        target: &ExecutionTarget,
    ) -> bool {
        let id = profile.id;
        let Some(state) = self.explorer.normalized.profiles.get_mut(&id) else {
            return false;
        };
        if !state.catalog.is_empty() {
            return false;
        }
        let Some((snapshot, cached)) = self.catalog_cache.take(identity, profile, target) else {
            return false;
        };
        let Some(catalog) = verified_tree(profile, target, snapshot) else {
            return false;
        };
        // Partial coverage only. The regular refresh reconciles all pages,
        // comments, counts and other schemas with the newly connected server.
        self.explorer.normalized.expanded.extend(
            catalog
                .entries()
                .keys()
                .filter(|id| matches!(id.kind, CatalogKind::Database | CatalogKind::Schema))
                .cloned()
                .map(ExplorerNodeId::Catalog),
        );
        state.catalog = catalog;
        self.sync_catalog_consumers(id);
        if cached {
            self.notify_info(
                "Catalog",
                "Cached table names verified. Refreshing the catalog…",
            );
        }
        true
    }

    // Grants can be inherited through roles. Rebuild a visible or pending
    // catalog after a principal change even if it names a different account.
    pub(crate) fn refresh_catalog_permissions(
        &mut self,
        connection: ConnectionIdentity,
    ) -> Vec<Command> {
        let id = connection.profile_id;
        self.catalog_cache.invalidate(id);
        if !self.session_is_connected(connection)
            || !self
                .explorer
                .normalized
                .profiles
                .get(&id)
                .is_some_and(|state| {
                    !state.catalog.is_empty() || !state.pending_requests.is_empty()
                })
        {
            return Vec::new();
        }
        self.clear_profile_catalog(id, ExplorerConnectionStatus::Online);
        if let Some(state) = self.explorer.normalized.profiles.get_mut(&id) {
            state.advance_catalog_epoch();
        }
        self.commands_for_catalog_targets(id, &[CatalogTarget::Databases])
    }

    pub(crate) fn sync_catalog_consumers(&mut self, id: Uuid) {
        if let Some(search) = self.explorer.search.as_mut()
            && search
                .connection
                .is_some_and(|connection| connection.profile_id == id)
        {
            search.generation = search.generation.saturating_add(1);
            search.hits.clear();
            search.rows.clear();
            search.match_rows.clear();
            search.truncated = false;
            search.total_count = None;
            search.located = None;
        }
        for tab in self
            .tabs
            .iter_mut()
            .filter_map(WorkspaceTab::as_console_mut)
        {
            if tab
                .execution_target
                .as_ref()
                .is_some_and(|target| target.profile_id == id)
            {
                tab.completion = None;
                // A still-current request is recomputed when the page arrives.
                tab.query.completion = None;
                tab.semantic_diagnostics.clear();
            }
        }
        if let Some(state) = self.explorer.normalized.profiles.get(&id)
            && !state.catalog.is_empty()
            && let Some(profile) = self.profiles.iter().find(|profile| profile.id == id)
        {
            self.explorer
                .completion_indexes
                .entry(id)
                .or_default()
                .sync_catalog(state.catalog.entries(), &profile.catalog_scope, None);
        } else {
            self.explorer.completion_indexes.remove(&id);
        }
        self.explorer.catalog_generation = self.explorer.catalog_generation.saturating_add(1);
        self.explorer
            .rebuild_projection_for(id, self.explorer.active_profile == Some(id));
        self.explorer.refresh_frontend_search();
    }
}

fn verified_tree(
    profile: &ConnectionProfile,
    target: &ExecutionTarget,
    snapshot: Snapshot,
) -> Option<CatalogTree> {
    let database = &target.database;
    let schema = &snapshot.schema;
    let db_id = CatalogId::new(profile.id, CatalogKind::Database, [database.clone()]);
    let schema_id = CatalogId::new(
        profile.id,
        CatalogKind::Schema,
        [database.clone(), schema.clone()],
    );
    let qualified = |name: &str, schema: Option<String>| QualifiedName {
        database: Some(database.clone()),
        schema,
        object: name.to_owned(),
    };
    let mut entries = vec![
        CatalogEntry::database(
            db_id.clone(),
            qualified(database, None),
            "database",
            OptionalMetadata::Unsupported,
            true,
        )
        .ok()?,
        CatalogEntry::schema(
            schema_id.clone(),
            db_id,
            qualified(schema, Some(schema.clone())),
            "schema",
            OptionalMetadata::Unsupported,
            true,
        )
        .ok()?,
    ];
    for (name, oid) in snapshot.tables {
        let mut path = vec![database.clone(), schema.clone(), name.clone()];
        path.extend(oid);
        let id = CatalogId::new(profile.id, CatalogKind::Table, path);
        entries.push(
            CatalogEntry::relation(
                id,
                schema_id.clone(),
                qualified(&name, Some(schema.clone())),
                "table",
                OptionalMetadata::Unsupported,
                true,
            )
            .ok()?,
        );
    }
    let mut tree = CatalogTree::new(profile.id);
    tree.insert_subtree(entries).ok()?;
    let groups = match profile.kind {
        DatabaseKind::Postgres => crate::db::postgres::PostgresAdapter::EXPLORER_GROUPS,
        kind => crate::db::mysql::explorer_groups(kind),
    };
    tree.replace_group_states(
        &schema_id,
        groups
            .iter()
            .map(|g| (*g, CatalogGroupState::default()))
            .collect(),
    )
    .ok()?;
    Some(tree)
}

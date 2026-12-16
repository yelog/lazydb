//! A bounded first-page cache. No cached identifier is published until the
//! new session confirms the server, account and ordered page in one query.
use crate::{
    config::CatalogCacheMode,
    db::{ExplorerLogin, ServerInfo},
    identity::ConnectionIdentity,
    model::execution_target::ExecutionTarget,
    profile::{CatalogSelection, ConnectionProfile, CredentialPolicy, DatabaseKind, Environment},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

const TTL: u64 = 300;
const MAX_PROFILES: usize = 16;
const MAX_BYTES: u64 = 1024 * 1024;
const FILE_NAME: &str = "catalog-v1.json";

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn digest(value: impl Serialize) -> Option<String> {
    Some(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&value).ok()?)
    ))
}

fn scope_key(profile: &ConnectionProfile, target: &ExecutionTarget) -> Option<String> {
    if !matches!(
        profile.kind,
        DatabaseKind::Postgres | DatabaseKind::MySql | DatabaseKind::MariaDb | DatabaseKind::TiDb
    ) || !target.is_valid(profile)
    {
        return None;
    }
    let mut safe = profile.clone();
    safe.credential_policy = CredentialPolicy::None;
    digest((
        1,
        env!("CARGO_PKG_VERSION"),
        safe,
        &target.database,
        &target.schema,
    ))
}

#[derive(Clone, Deserialize, Serialize, PartialEq)]
pub(crate) struct Snapshot {
    profile_id: Uuid,
    scope: String,
    server: String,
    stored: u64,
    pub schema: String,
    pub tables: Vec<(String, Option<String>)>,
    #[serde(skip)]
    memory_only: bool,
}

impl Snapshot {
    fn fresh(&self, time: u64) -> bool {
        time.checked_sub(self.stored).is_some_and(|age| age < TTL) && self.tables.len() <= 100
    }

    fn confirmed_by(&self, server: &ServerInfo, tables: &[(String, Option<String>)]) -> bool {
        server.current_user.as_ref().is_some_and(|u| !u.is_empty())
            && digest(server).as_ref() == Some(&self.server)
            && self.tables == tables
    }

    fn matches(&self, profile: &ConnectionProfile, target: &ExecutionTarget) -> bool {
        self.fresh(now())
            && profile.id == self.profile_id
            && profile
                .catalog_scope
                .allows_schema(&target.database, &self.schema)
            && target
                .schema
                .as_ref()
                .is_none_or(|schema| schema == &self.schema)
            && scope_key(profile, target).as_ref() == Some(&self.scope)
    }
}

#[derive(Default)]
struct State {
    records: HashMap<Uuid, Snapshot>,
    // One handoff per profile, independent of persistent cache mode.
    logins: HashMap<Uuid, Login>,
}

struct Login {
    connection: ConnectionIdentity,
    page: Option<(Snapshot, bool)>,
}

#[derive(Clone, Default)]
pub(crate) struct CatalogCache {
    mode: CatalogCacheMode,
    path: Option<PathBuf>,
    inner: Arc<Mutex<State>>,
}

impl CatalogCache {
    pub fn open(mode: CatalogCacheMode, dir: &Path) -> Self {
        let path = dir.join(FILE_NAME);
        if mode == CatalogCacheMode::Off {
            let _ = fs::remove_file(&path);
        }
        let path = (mode == CatalogCacheMode::Disk).then_some(path);
        let mut state = State::default();
        if let Some(path) = &path
            && let Ok(meta) = fs::symlink_metadata(path)
            && meta.is_file()
            && meta.len() <= MAX_BYTES
            && let Ok(file) = fs::File::open(path)
        {
            let mut bytes = Vec::new();
            if file.take(MAX_BYTES + 1).read_to_end(&mut bytes).is_ok()
                && bytes.len() as u64 <= MAX_BYTES
                && let Ok(records) = serde_json::from_slice::<Vec<Snapshot>>(&bytes)
            {
                for record in records
                    .into_iter()
                    .filter(|s| !s.tables.is_empty() && s.fresh(now()))
                    .take(MAX_PROFILES)
                {
                    state.records.insert(record.profile_id, record);
                }
            }
        }
        Self {
            mode,
            path,
            inner: Arc::new(Mutex::new(state)),
        }
    }

    pub fn flush(&self) {
        let Some(path) = &self.path else { return };
        let Ok(state) = self.inner.lock() else { return };
        let records: Vec<_> = state
            .records
            .values()
            .filter(|s| !s.memory_only && !s.tables.is_empty() && s.fresh(now()))
            .collect();
        if records.is_empty() {
            let _ = fs::remove_file(path);
        } else if let Ok(bytes) = serde_json::to_vec(&records)
            && bytes.len() as u64 <= MAX_BYTES
            && let Some(dir) = path.parent()
            && let Ok(mut file) = tempfile::NamedTempFile::new_in(dir)
            && file.write_all(&bytes).is_ok()
        {
            let _ = file.persist(path);
        }
    }

    pub fn invalidate(&self, id: Uuid) {
        if let Ok(mut state) = self.inner.lock() {
            state.logins.remove(&id);
            state.records.remove(&id);
        }
    }

    pub fn remember(
        &self,
        profile: &ConnectionProfile,
        target: &ExecutionTarget,
        server: &ServerInfo,
        schema: &str,
        tables: Vec<(String, Option<String>)>,
    ) {
        if self.mode == CatalogCacheMode::Off
            || server.kind != profile.kind
            || server.database != target.database
            || server.current_user.as_ref().is_none_or(String::is_empty)
        {
            return;
        }
        let (Some(scope), Some(server)) = (scope_key(profile, target), digest(server)) else {
            return;
        };
        let record = Snapshot {
            profile_id: profile.id,
            scope,
            server,
            stored: now(),
            schema: schema.into(),
            tables,
            memory_only: profile.environment == Environment::Production,
        };
        if record.tables.is_empty() || !record.matches(profile, target) {
            self.invalidate(profile.id);
            return;
        }
        if let Ok(mut state) = self.inner.lock() {
            state.records.insert(profile.id, record);
            if state.records.len() > MAX_PROFILES
                && let Some(old) = state
                    .records
                    .values()
                    .min_by_key(|s| s.stored)
                    .map(|s| s.profile_id)
            {
                state.records.remove(&old);
            }
        }
    }

    /// Select only an in-scope namespace. The stored page is a hint for
    /// connections with no explicit schema, never a source of authority.
    pub fn begin_login(
        &self,
        connection: ConnectionIdentity,
        profile: &ConnectionProfile,
        target: &ExecutionTarget,
    ) -> Option<String> {
        if connection.profile_id != profile.id
            || !target.is_valid(profile)
            || !matches!(
                profile.kind,
                DatabaseKind::Postgres
                    | DatabaseKind::MySql
                    | DatabaseKind::MariaDb
                    | DatabaseKind::TiDb
            )
        {
            return None;
        }
        let mut state = self.inner.lock().ok()?;
        if state
            .logins
            .get(&profile.id)
            .is_some_and(|pending| pending.connection.generation > connection.generation)
        {
            return None;
        }
        let schema = target
            .schema
            .clone()
            .or_else(|| {
                state
                    .records
                    .get(&profile.id)
                    .filter(|s| s.matches(profile, target))
                    .map(|s| s.schema.clone())
            })
            .or_else(|| {
                if profile
                    .catalog_scope
                    .allows_schema(&target.database, "public")
                {
                    return Some("public".to_owned());
                }
                let CatalogSelection::Selected(databases) = &profile.catalog_scope.databases else {
                    return None;
                };
                let db = databases.iter().find(|d| d.name == target.database)?;
                let CatalogSelection::Selected(schemas) = &db.schemas else {
                    return None;
                };
                schemas.first().cloned()
            })?;
        if schema.is_empty()
            || !profile
                .catalog_scope
                .allows_schema(&target.database, &schema)
        {
            return None;
        }
        state.logins.insert(
            profile.id,
            Login {
                connection,
                page: None,
            },
        );
        Some(schema)
    }

    /// Hand off live names only after the runtime has installed this exact
    /// connection. Invalidations during login cancel the handoff as well.
    pub fn install(
        &self,
        connection: ConnectionIdentity,
        profile: &ConnectionProfile,
        target: &ExecutionTarget,
        schema: String,
        login: &mut ExplorerLogin,
    ) {
        let Ok(mut state) = self.inner.lock() else {
            return;
        };
        let id = profile.id;
        if state
            .logins
            .get(&id)
            .is_none_or(|pending| pending.connection != connection)
        {
            return;
        }
        let server = &login.server;
        let Some(tables) = login.tables.take().filter(|tables| {
            server.kind == profile.kind
                && server.database == target.database
                && server
                    .current_user
                    .as_ref()
                    .is_some_and(|user| !user.is_empty())
                && tables.len() <= 100
        }) else {
            state.records.remove(&id);
            state.logins.remove(&id);
            return;
        };
        let cached = state
            .records
            .get(&id)
            .filter(|record| {
                login.allow_cache
                    && record.schema == schema
                    && record.matches(profile, target)
                    && record.confirmed_by(server, &tables)
            })
            .cloned();
        let page = if let Some(verified) = cached {
            (verified, true)
        } else {
            state.records.remove(&id);
            let (Some(scope), Some(server)) = (scope_key(profile, target), digest(server)) else {
                return;
            };
            (
                Snapshot {
                    profile_id: id,
                    scope,
                    server,
                    stored: now(),
                    schema,
                    tables,
                    memory_only: true,
                },
                false,
            )
        };
        state.logins.insert(
            id,
            Login {
                connection,
                page: Some(page),
            },
        );
    }

    pub fn take(
        &self,
        identity: ConnectionIdentity,
        profile: &ConnectionProfile,
        target: &ExecutionTarget,
    ) -> Option<(Snapshot, bool)> {
        let mut state = self.inner.lock().ok()?;
        if state.logins.get(&profile.id)?.connection != identity {
            return None;
        }
        state
            .logins
            .remove(&profile.id)?
            .page
            .filter(|(s, _)| s.matches(profile, target))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        action::{Action, Command},
        app::App,
        db::catalog::{CatalogId, CatalogKind, CatalogTarget, ObjectGroup},
        model::explorer::{ExplorerNodeId, ExplorerOwnerId},
        profile::{CatalogSelection, import_connection_url},
    };

    fn fixture() -> (ConnectionProfile, ExecutionTarget, ServerInfo) {
        let mut profile = import_connection_url(
            "postgres://tester@private.example/app",
            Some("sensitive-label"),
        )
        .unwrap()
        .profile;
        profile.credential_policy = CredentialPolicy::System("keychain-reference".to_owned());
        let target = ExecutionTarget::from_profile(&profile);
        let server = ServerInfo {
            kind: profile.kind,
            version: "16.2".into(),
            database: target.database.clone(),
            current_user: Some("test_account".into()),
        };
        (profile, target, server)
    }

    fn populate(
        cache: &CatalogCache,
        profile: &ConnectionProfile,
        target: &ExecutionTarget,
        server: &ServerInfo,
    ) -> Snapshot {
        cache.remember(
            profile,
            target,
            server,
            "public",
            vec![("items".into(), Some("888".into()))],
        );
        cache.inner.lock().unwrap().records[&profile.id].clone()
    }

    #[test]
    fn identity_scope_native_object_and_expiry_are_all_required() {
        let cache = CatalogCache::default();
        let (mut profile, target, mut server) = fixture();
        let record = populate(&cache, &profile, &target, &server);
        assert!(record.matches(&profile, &target));
        assert!(record.fresh(record.stored + TTL - 1));
        assert!(!record.fresh(record.stored + TTL));
        assert!(!record.fresh(record.stored - 1));
        assert!(record.confirmed_by(&server, &record.tables));
        assert!(!record.confirmed_by(&server, &[("items".into(), Some("889".into()))]));
        assert!(!record.confirmed_by(&server, &[("renamed".into(), Some("888".into()))]));
        assert!(!record.confirmed_by(&server, &[]));
        server.current_user = Some("someone_else".into());
        assert!(!record.confirmed_by(&server, &record.tables));
        let mut other = target.clone();
        other.schema = Some("internal".into());
        assert!(!record.matches(&profile, &other));
        let old = profile.clone();
        profile.host = Some("other.example".into());
        assert!(!record.matches(&profile, &target));
        profile = old;
        profile.catalog_scope.databases = CatalogSelection::Selected(Vec::new());
        assert!(!record.matches(&profile, &target));
    }

    #[test]
    fn verification_is_single_use_and_never_resurrects_an_invalidated_record() {
        let cache = CatalogCache::default();
        let (profile, target, server) = fixture();
        let id = ConnectionIdentity {
            profile_id: profile.id,
            generation: 7,
        };
        let record = populate(&cache, &profile, &target, &server);
        assert!(cache.take(id, &profile, &target).is_none());
        let schema = cache.begin_login(id, &profile, &target).unwrap();
        let login = || ExplorerLogin {
            server: server.clone(),
            tables: Some(record.tables.clone()),
            allow_cache: true,
        };
        cache.install(id, &profile, &target, schema.clone(), &mut login());
        assert!(
            cache
                .take(
                    ConnectionIdentity {
                        generation: 8,
                        ..id
                    },
                    &profile,
                    &target
                )
                .is_none()
        );
        assert!(cache.take(id, &profile, &target).is_some());
        assert!(cache.take(id, &profile, &target).is_none());
        cache.begin_login(id, &profile, &target).unwrap();
        cache.invalidate(profile.id);
        cache.install(id, &profile, &target, schema, &mut login());
        assert!(cache.take(id, &profile, &target).is_none());
    }

    #[test]
    fn persistence_is_opt_in_bounded_and_excludes_production_and_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let (mut profile, target, server) = fixture();
        let memory = CatalogCache::open(CatalogCacheMode::Memory, dir.path());
        populate(&memory, &profile, &target, &server);
        memory.flush();
        assert!(!path.exists());
        let disk = CatalogCache::open(CatalogCacheMode::Disk, dir.path());
        profile.environment = Environment::Production;
        populate(&disk, &profile, &target, &server);
        disk.flush();
        assert!(!path.exists());
        profile.environment = Environment::Development;
        populate(&disk, &profile, &target, &server);
        disk.flush();
        let saved = fs::read_to_string(&path).unwrap();
        for excluded in [
            "test_account",
            "private.example",
            "keychain-reference",
            "sensitive-label",
            "tester",
        ] {
            assert!(!saved.contains(excluded));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
        }
        let reopened = CatalogCache::open(CatalogCacheMode::Disk, dir.path());
        assert_eq!(reopened.inner.lock().unwrap().records.len(), 1);
        assert!(reopened.inner.lock().unwrap().logins.is_empty());
        fs::write(&path, b"{broken").unwrap();
        assert!(
            CatalogCache::open(CatalogCacheMode::Disk, dir.path())
                .inner
                .lock()
                .unwrap()
                .records
                .is_empty()
        );
        fs::File::create(&path)
            .unwrap()
            .set_len(MAX_BYTES + 1)
            .unwrap();
        assert!(
            CatalogCache::open(CatalogCacheMode::Disk, dir.path())
                .inner
                .lock()
                .unwrap()
                .records
                .is_empty()
        );
        let off = CatalogCache::open(CatalogCacheMode::Off, dir.path());
        off.remember(
            &profile,
            &target,
            &server,
            "public",
            vec![("items".into(), None)],
        );
        assert!(!path.exists());
        assert!(off.inner.lock().unwrap().records.is_empty());
        for _ in 0..MAX_PROFILES + 2 {
            profile.id = Uuid::new_v4();
            let target = ExecutionTarget::from_profile(&profile);
            disk.remember(
                &profile,
                &target,
                &server,
                "public",
                vec![("items".into(), Some("888".into()))],
            );
        }
        assert_eq!(disk.inner.lock().unwrap().records.len(), MAX_PROFILES);
    }

    #[test]
    fn cold_login_honors_scope_and_newer_connections_even_when_caching_is_off() {
        let (mut profile, target, server) = fixture();
        let directory = tempfile::tempdir().unwrap();
        let cache = CatalogCache::open(CatalogCacheMode::Off, directory.path());
        let first = ConnectionIdentity {
            profile_id: profile.id,
            generation: 1,
        };
        let current = ConnectionIdentity {
            generation: 2,
            ..first
        };
        let name = "Sales team's Data";
        profile.catalog_scope.databases =
            CatalogSelection::Selected(vec![crate::profile::DatabaseScope {
                name: target.database.clone(),
                schemas: CatalogSelection::Selected(vec![name.into()]),
            }]);
        let schema = cache.begin_login(first, &profile, &target).unwrap();
        assert_eq!(schema, name);
        assert_eq!(
            cache.begin_login(current, &profile, &target),
            Some(schema.clone())
        );
        let page = || ExplorerLogin {
            server: server.clone(),
            tables: Some(vec![("fresh".into(), Some("42".into()))]),
            allow_cache: true,
        };
        cache.install(first, &profile, &target, schema.clone(), &mut page());
        assert!(cache.take(first, &profile, &target).is_none());
        cache.install(current, &profile, &target, schema, &mut page());
        let (preview, cached) = cache.take(current, &profile, &target).unwrap();
        assert!(!cached);
        assert_eq!(preview.tables[0].0, "fresh");
        assert!(cache.inner.lock().unwrap().records.is_empty());
        assert!(cache.inner.lock().unwrap().logins.is_empty());
        assert!(!directory.path().join(FILE_NAME).exists());
        let mut invalid = target.clone();
        invalid.schema = Some("public".into());
        assert!(cache.begin_login(current, &profile, &invalid).is_none());
        profile.kind = DatabaseKind::CockroachDb;
        assert!(cache.begin_login(current, &profile, &target).is_none());
    }

    #[test]
    fn live_probe_suppresses_stale_records_and_distinguishes_empty_from_inaccessible() {
        let (profile, target, server) = fixture();
        let cache = CatalogCache::default();
        let id = ConnectionIdentity {
            profile_id: profile.id,
            generation: 1,
        };
        let login =
            |live: Option<Vec<(String, Option<String>)>>, allow_cache: bool, info: ServerInfo| {
                let schema = cache.begin_login(id, &profile, &target).unwrap();
                cache.install(
                    id,
                    &profile,
                    &target,
                    schema,
                    &mut ExplorerLogin {
                        server: info,
                        tables: live,
                        allow_cache,
                    },
                );
                cache.take(id, &profile, &target)
            };
        let old = populate(&cache, &profile, &target, &server);
        assert!(
            login(Some(old.tables.clone()), true, server.clone())
                .unwrap()
                .1
        );
        assert!(!login(Some(old.tables), false, server.clone()).unwrap().1);
        assert!(cache.inner.lock().unwrap().records.is_empty());
        populate(&cache, &profile, &target, &server);
        let (fresh, cached) = login(
            Some(vec![("changed".into(), Some("123".into()))]),
            true,
            server.clone(),
        )
        .unwrap();
        assert!(!cached);
        assert_eq!(fresh.tables[0].0, "changed");
        assert!(cache.inner.lock().unwrap().records.is_empty());
        let (empty, cached) = login(Some(vec![]), true, server.clone()).unwrap();
        assert!(!cached && empty.tables.is_empty());
        assert!(login(None, true, server.clone()).is_none());
        assert!(
            login(
                Some(vec![]),
                true,
                ServerInfo {
                    current_user: None,
                    ..server.clone()
                }
            )
            .is_none()
        );
        assert!(
            login(
                Some(vec![]),
                true,
                ServerInfo {
                    database: "other".into(),
                    ..server
                }
            )
            .is_none()
        );
    }

    #[test]
    fn cold_page_is_searchable_and_expandable_while_authoritative_refresh_is_pending() {
        verify_initial_page(false);
    }

    #[test]
    fn restored_page_is_searchable_and_expandable_while_authoritative_refresh_is_pending() {
        verify_initial_page(true);
    }

    #[test]
    fn first_native_page_replaces_preview_and_continuations_extend_both_indexes() {
        use crate::db::catalog::{
            CatalogCount, CatalogCursor, CatalogEntry, CatalogPage, OptionalMetadata, QualifiedName,
        };
        let (mut app, id) = verify_initial_page(false);
        let schema = CatalogId::new(id, CatalogKind::Schema, ["app", "public"]);
        let owner = ExplorerOwnerId::Group {
            parent: schema.clone(),
            group: ObjectGroup::Tables,
        };
        for (page, size) in [100, 100, 1].into_iter().enumerate() {
            let request = app.explorer.normalized.profiles[&id].pending_requests[&owner].clone();
            let entries = (0..size)
                .map(|i| {
                    let oid = (1000 + page * 100 + i).to_string();
                    let name = format!("table_{oid}");
                    CatalogEntry::relation(
                        CatalogId::new(id, CatalogKind::Table, ["app", "public", &name, &oid]),
                        schema.clone(),
                        QualifiedName {
                            database: Some("app".into()),
                            schema: Some("public".into()),
                            object: name,
                        },
                        "table",
                        OptionalMetadata::Supported(None),
                        true,
                    )
                    .unwrap()
                })
                .collect::<Vec<_>>();
            let last = entries.last().unwrap().qualified_name.object.clone();
            let next = (page < 2).then(|| CatalogCursor::from_keyset(&last, &last).unwrap());
            let result =
                CatalogPage::new(&request, entries, CatalogCount::Exact(201), next).unwrap();
            app.update(Action::CatalogPageLoaded(result));
            let index = app.explorer.completion_indexes[&id].entries();
            assert_eq!(
                index
                    .iter()
                    .filter(|e| e.id.kind == CatalogKind::Table)
                    .count(),
                page * 100 + size
            );
            assert!(index.iter().any(|e| e.qualified_name.object == last));
            assert!(!index.iter().any(|e| e.qualified_name.object == "items"));
            assert!(
                !app.explorer
                    .normalized
                    .filtered_search_rows(Some(id), &last)
                    .1
                    .is_empty()
            );
            assert!(
                app.explorer
                    .normalized
                    .filtered_search_rows(Some(id), "items")
                    .1
                    .is_empty()
            );
        }
    }

    fn verify_initial_page(cached: bool) -> (App, Uuid) {
        let (profile, target, server) = fixture();
        let id = profile.id;
        let mut app = App::new(vec![profile.clone()]);
        app.update(Action::NewConsole);
        let connect = app.update(Action::RequestConnect(id));
        let [Command::Connect { generation, .. }] = connect.as_slice() else {
            panic!("missing connect")
        };
        let connection = ConnectionIdentity {
            profile_id: id,
            generation: *generation,
        };
        if cached {
            populate(&app.catalog_cache, &profile, &target, &server);
        }
        let schema = app
            .catalog_cache
            .begin_login(connection, &profile, &target)
            .unwrap();
        app.catalog_cache.install(
            connection,
            &profile,
            &target,
            schema,
            &mut ExplorerLogin {
                server: server.clone(),
                tables: Some(vec![("items".into(), Some("888".into()))]),
                allow_cache: true,
            },
        );
        let commands = app.update(Action::ConnectionSucceeded {
            profile_id: id,
            generation: *generation,
            server,
            mutation_capabilities: Default::default(),
        });
        assert!(commands.iter().any(
            |c| matches!(c,Command::LoadCatalogPage(r) if r.key.target == CatalogTarget::Databases)
        ));
        let schema = CatalogId::new(id, CatalogKind::Schema, ["app", "public"]);
        let relation = CatalogId::new(id, CatalogKind::Table, ["app", "public", "items", "888"]);
        let state = &app.explorer.normalized.profiles[&id];
        assert!(state.catalog.get(&relation).is_some());
        assert!(!state.load_states.contains_key(&ExplorerOwnerId::Group {
            parent: schema.clone(),
            group: ObjectGroup::Tables
        }));
        assert!(
            app.explorer.completion_indexes[&id]
                .entries()
                .iter()
                .any(|e| e.id == relation)
        );
        assert!(
            !app.explorer
                .normalized
                .filtered_search_rows(Some(id), "items")
                .1
                .is_empty()
        );
        app.explorer.apply_catalog_selection(ExplorerNodeId::Group {
            parent: schema,
            group: ObjectGroup::Tables,
        });
        assert!(app.update(Action::ExplorerToggle).is_empty());
        assert!(app.update(Action::RefreshCatalog).iter().any(|c|matches!(c,Command::LoadCatalogPage(r) if matches!(r.key.target,CatalogTarget::Objects{..}))));
        assert!(
            !app.catalog_cache
                .inner
                .lock()
                .unwrap()
                .records
                .contains_key(&id)
        );
        (app, id)
    }
}

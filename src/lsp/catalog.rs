use std::collections::HashMap;
use std::sync::Arc;

use futures_util::{StreamExt, stream};
use tokio::{
    sync::{Mutex, OnceCell, Semaphore},
    time::{Instant, timeout_at},
};

use crate::sql::CompletionIndex;
use crate::{
    connections::DatabaseConnector,
    db::{
        DatabaseConnection,
        catalog::{
            CatalogEntry, CatalogId, CatalogKind, CatalogRequest, CatalogRequestKey, CatalogTarget,
            ObjectGroup,
        },
    },
    identity::ConnectionIdentity,
    persistence::{
        credentials::CredentialResolver, local_credentials::LocalCredentialStore, paths::AppPaths,
        profiles::ProfileStore, secrets::NativeSecretStore,
    },
    profile::{CatalogScope, ConnectionProfile},
};

#[async_trait::async_trait]
pub trait CatalogTargetLoader: Send + Sync {
    async fn load(
        &self,
        target: CatalogTarget,
        scope: &CatalogScope,
    ) -> anyhow::Result<Vec<CatalogEntry>>;
}

#[derive(Clone, Debug, Default)]
pub struct CatalogLoadStatus {
    pub complete: bool,
    pub errors: Vec<String>,
}

pub async fn discover_index(
    loader: &dyn CatalogTargetLoader,
    scope: &CatalogScope,
) -> (CompletionIndex, CatalogLoadStatus) {
    let mut entries = Vec::new();
    let mut status = CatalogLoadStatus {
        complete: true,
        errors: Vec::new(),
    };
    let databases = load_target_page(loader, scope, CatalogTarget::Databases, &mut status).await;
    entries.extend(databases.iter().cloned());
    for database in databases
        .iter()
        .filter(|entry| entry.kind == CatalogKind::Database)
    {
        let schemas = load_target_page(
            loader,
            scope,
            CatalogTarget::Schemas {
                database: database.id.clone(),
            },
            &mut status,
        )
        .await;
        entries.extend(schemas.iter().cloned());
        for schema in schemas
            .iter()
            .filter(|entry| entry.kind == CatalogKind::Schema)
        {
            for group in [
                ObjectGroup::Tables,
                ObjectGroup::Views,
                ObjectGroup::MaterializedViews,
                ObjectGroup::Sequences,
                ObjectGroup::Types,
                ObjectGroup::Functions,
                ObjectGroup::Procedures,
            ] {
                let Ok(target) = CatalogTarget::objects(schema.id.clone(), group) else {
                    continue;
                };
                let relations = load_target_page(loader, scope, target, &mut status).await;
                for relation in relations.iter().filter(|entry| entry.kind.is_relation()) {
                    let Ok(target) = CatalogTarget::relation_children(relation.id.clone()) else {
                        continue;
                    };
                    let children = load_target_page(loader, scope, target, &mut status).await;
                    entries.push(relation.clone());
                    entries.extend(children);
                }
            }
        }
    }
    let mut index = CompletionIndex::default();
    index.replace_scoped(&entries, scope);
    (index, status)
}

async fn load_target_page(
    loader: &dyn CatalogTargetLoader,
    scope: &CatalogScope,
    target: CatalogTarget,
    status: &mut CatalogLoadStatus,
) -> Vec<CatalogEntry> {
    match loader.load(target.clone(), scope).await {
        Ok(entries) => entries,
        Err(error) => {
            if !is_unsupported_catalog_error(&error) {
                status
                    .errors
                    .push(format!("{} failed: {}", target.description(), error));
                status.complete = false;
            }
            Vec::new()
        }
    }
}

fn is_unsupported_catalog_error(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<crate::db::DatabaseError>()
        .and_then(|error| error.code.as_deref())
        .is_some_and(|code| code == "catalog_target_unsupported")
}

pub const CATALOG_TTL: std::time::Duration = std::time::Duration::from_secs(60);
pub const CATALOG_RETRY_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(2);
pub const CATALOG_IO_BUDGET: std::time::Duration = std::time::Duration::from_secs(2);
pub const CATALOG_MAX_CONCURRENCY: usize = 4;

type Clock = std::sync::Arc<dyn Fn() -> std::time::Instant + Send + Sync>;

#[derive(Clone, Debug)]
struct TargetLoad {
    outcome: TargetLoadOutcome,
    expires_at: std::time::Instant,
}

#[derive(Clone, Debug)]
pub struct TargetLoadOutcome {
    pub entries: Arc<Vec<CatalogEntry>>,
    pub incomplete: bool,
}

// The target cache replaces the entire Arc on expiry. Keeping the handles
// prevents pointer reuse and ties the index to the exact visible batches.
#[derive(Default)]
struct BaseIndexCache {
    sources: Vec<Arc<Vec<CatalogEntry>>>,
    index: Option<CompletionIndex>,
}

impl BaseIndexCache {
    fn take_matching(&mut self, sources: &[Arc<Vec<CatalogEntry>>]) -> Option<CompletionIndex> {
        if self.sources.len() == sources.len()
            && self
                .sources
                .iter()
                .zip(sources)
                .all(|(a, b)| Arc::ptr_eq(a, b))
        {
            self.index.take()
        } else {
            None
        }
    }
}

pub struct CatalogTargetService {
    loader: Arc<dyn CatalogTargetLoader>,
    scope: CatalogScope,
    database: Option<String>,
    schema: Option<String>,
    targets: Mutex<HashMap<CatalogTarget, Arc<OnceCell<TargetLoad>>>>,
    load_permits: Semaphore,
    base_index: std::sync::Mutex<BaseIndexCache>,
    clock: Clock,
}

impl std::fmt::Debug for CatalogTargetService {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CatalogTargetService")
            .field("database", &self.database)
            .field("schema", &self.schema)
            .finish_non_exhaustive()
    }
}

impl CatalogTargetService {
    pub fn new(
        loader: Arc<dyn CatalogTargetLoader>,
        scope: CatalogScope,
        database: Option<String>,
        schema: Option<String>,
    ) -> Arc<Self> {
        Arc::new(Self::with_clock(
            loader,
            scope,
            database,
            schema,
            std::sync::Arc::new(std::time::Instant::now),
        ))
    }

    pub fn with_clock(
        loader: Arc<dyn CatalogTargetLoader>,
        scope: CatalogScope,
        database: Option<String>,
        schema: Option<String>,
        clock: Clock,
    ) -> Self {
        Self {
            loader,
            scope,
            database,
            schema,
            targets: Mutex::new(HashMap::new()),
            load_permits: Semaphore::new(CATALOG_MAX_CONCURRENCY),
            base_index: Default::default(),
            clock,
        }
    }

    pub fn completion_context(&self) -> crate::sql::CompletionContext<'_> {
        crate::sql::CompletionContext {
            database: self.database.as_deref(),
            schema: self.schema.as_deref(),
        }
    }

    pub async fn ensure(self: &Arc<Self>, target: CatalogTarget) -> TargetLoadOutcome {
        let cell = {
            let mut targets = self.targets.lock().await;
            let cell = targets
                .entry(target.clone())
                .or_insert_with(|| Arc::new(OnceCell::new()));
            if let Some(state) = cell.get() {
                if (self.clock)() < state.expires_at {
                    return state.outcome.clone();
                }
                *cell = Arc::new(OnceCell::new());
            }
            cell.clone()
        };
        cell.get_or_init(|| self.load_target(target))
            .await
            .outcome
            .clone()
    }

    async fn load_target(&self, target: CatalogTarget) -> TargetLoad {
        // Share the limit across overlapping requests. Cache hits and waiters
        // on an in-progress target must not consume a second permit.
        let _permit = self
            .load_permits
            .acquire()
            .await
            .expect("catalog semaphore never closed");
        let attempted_at = (self.clock)();
        let (entries, incomplete) = match self.loader.load(target, &self.scope).await {
            Ok(entries) => (entries, false),
            Err(error) => (Vec::new(), !is_unsupported_catalog_error(&error)),
        };
        TargetLoad {
            outcome: TargetLoadOutcome {
                entries: Arc::new(entries),
                incomplete,
            },
            expires_at: if incomplete {
                attempted_at + CATALOG_RETRY_COOLDOWN
            } else {
                (self.clock)() + CATALOG_TTL
            },
        }
    }

    pub async fn ensure_many(
        self: &Arc<Self>,
        targets: Vec<CatalogTarget>,
        budget: std::time::Duration,
    ) -> (Vec<Arc<Vec<CatalogEntry>>>, bool) {
        self.ensure_many_until(targets, Instant::now() + budget)
            .await
    }

    async fn ensure_many_until(
        self: &Arc<Self>,
        mut targets: Vec<CatalogTarget>,
        deadline: Instant,
    ) -> (Vec<Arc<Vec<CatalogEntry>>>, bool) {
        let mut results = Vec::new();
        let mut incomplete = false;
        // A block of slow misses must not hide cached results later in the batch.
        if !targets.is_empty() {
            let cache = self.targets.lock().await;
            let now = (self.clock)();
            targets.retain(|target| {
                if let Some(state) = cache.get(target).and_then(|cell| cell.get())
                    && now < state.expires_at
                {
                    incomplete |= state.outcome.incomplete;
                    results.push(state.outcome.entries.clone());
                    return false;
                }
                true
            });
        }
        if targets.is_empty() || deadline <= Instant::now() {
            return (results, incomplete || !targets.is_empty());
        }
        let mut pending = stream::iter(targets)
            .map(|target| self.ensure(target))
            .buffer_unordered(CATALOG_MAX_CONCURRENCY);
        let collect = async {
            while let Some(outcome) = pending.next().await {
                incomplete |= outcome.incomplete;
                results.push(outcome.entries);
            }
        };
        if timeout_at(deadline, collect).await.is_err() {
            incomplete = true;
        }
        (results, incomplete)
    }

    pub async fn warm(
        self: &Arc<Self>,
        context: crate::sql::CompletionContext<'_>,
        qualifiers: &[String],
    ) -> (Vec<CatalogEntry>, bool) {
        let (batches, incomplete) = self
            .warm_until(context, qualifiers, Instant::now() + CATALOG_IO_BUDGET)
            .await;
        (
            batches
                .iter()
                .flat_map(|batch| batch.iter().cloned())
                .collect(),
            incomplete,
        )
    }

    /// The caller owns the working index. Overlapping completions can build
    /// independently, without holding a cache lock across I/O or SQL parsing.
    pub(super) fn take_index(&self, batches: &[Arc<Vec<CatalogEntry>>]) -> CompletionIndex {
        let cached = self.base_index.lock().unwrap().take_matching(batches);
        cached.unwrap_or_else(|| {
            CompletionIndex::from_catalog_batches(batches.iter().map(|batch| batch.as_slice()))
        })
    }

    pub(super) fn return_index(
        &self,
        sources: Vec<Arc<Vec<CatalogEntry>>>,
        mut index: CompletionIndex,
        base_len: usize,
    ) {
        index.truncate(base_len);
        let previous = std::mem::replace(
            &mut *self.base_index.lock().unwrap(),
            BaseIndexCache {
                sources,
                index: Some(index),
            },
        );
        drop(previous);
    }

    pub(super) async fn warm_until(
        self: &Arc<Self>,
        context: crate::sql::CompletionContext<'_>,
        qualifiers: &[String],
        deadline: Instant,
    ) -> (Vec<Arc<Vec<CatalogEntry>>>, bool) {
        let Ok(databases) = timeout_at(deadline, self.ensure(CatalogTarget::Databases)).await
        else {
            return (Vec::new(), true);
        };
        let by_name = |name: &str| {
            databases
                .entries
                .iter()
                .find(|entry| {
                    entry.kind == CatalogKind::Database
                        && entry
                            .id
                            .native_path
                            .first()
                            .is_some_and(|part| part.eq_ignore_ascii_case(name))
                })
                .map(|entry| &entry.id)
        };
        let current = match context.database {
            Some(name) => by_name(name),
            None => databases
                .entries
                .iter()
                .find(|entry| entry.kind == CatalogKind::Database)
                .map(|entry| &entry.id),
        };
        let qualified = qualifiers.first().and_then(|name| by_name(name));
        let schema_targets = current
            .into_iter()
            .chain(qualified.filter(|id| Some(*id) != current))
            .map(|database| CatalogTarget::Schemas {
                database: database.clone(),
            })
            .collect();
        let (schemas, schemas_incomplete) = self.ensure_many_until(schema_targets, deadline).await;

        let mut merged = vec![Arc::clone(&databases.entries)];
        let mut targets = Vec::new();
        for batch in schemas {
            for schema in batch
                .iter()
                .filter(|entry| entry.kind == CatalogKind::Schema)
            {
                let requested_schema = schema.parent_id.as_ref() == qualified
                    && qualifiers.get(1).is_some_and(|name| {
                        schema.qualified_name.object.eq_ignore_ascii_case(name)
                    });
                if schema.parent_id.as_ref() != current && !requested_schema {
                    continue;
                }
                for group in [
                    ObjectGroup::Tables,
                    ObjectGroup::Views,
                    ObjectGroup::MaterializedViews,
                ] {
                    if let Ok(target) = CatalogTarget::objects(schema.id.clone(), group) {
                        targets.push(target);
                    }
                }
            }
            merged.push(batch);
        }
        let (entries, incomplete) = self.ensure_many_until(targets, deadline).await;
        merged.extend(entries);
        (
            merged,
            incomplete || databases.incomplete || schemas_incomplete,
        )
    }

    pub async fn load_children(
        self: &Arc<Self>,
        relations: &[CatalogId],
    ) -> (Vec<CatalogEntry>, bool) {
        self.load_children_until(relations, Instant::now() + CATALOG_IO_BUDGET)
            .await
    }

    pub(super) async fn load_children_until(
        self: &Arc<Self>,
        relations: &[CatalogId],
        deadline: Instant,
    ) -> (Vec<CatalogEntry>, bool) {
        let targets = relations
            .iter()
            .filter_map(|relation| CatalogTarget::relation_children(relation.clone()).ok())
            .collect();
        let (entries, incomplete) = self.ensure_many_until(targets, deadline).await;
        let mut merged = Vec::new();
        for batch in entries {
            merged.extend(batch.iter().cloned());
        }
        (merged, incomplete)
    }
}

#[derive(Clone, Debug)]
pub struct CatalogProvider {
    connection: Arc<DatabaseConnection>,
    profile: ConnectionProfile,
    connector: DatabaseConnector,
}

impl CatalogProvider {
    pub fn profile_id(&self) -> uuid::Uuid {
        self.profile.id
    }

    pub fn completion_context(&self) -> crate::sql::CompletionContext<'_> {
        crate::sql::CompletionContext {
            database: self.profile.catalog_database(),
            schema: self.profile.default_schema.as_deref(),
        }
    }

    pub fn dialect(&self) -> crate::cli::LspDialect {
        crate::cli::LspDialect::from(self.profile.kind)
    }

    pub fn catalog_scope(&self) -> &CatalogScope {
        &self.profile.catalog_scope
    }

    pub async fn from_config(
        project: Option<&std::path::Path>,
        config: Option<std::path::PathBuf>,
        selector: Option<&str>,
    ) -> anyhow::Result<Option<Self>> {
        let ssh = AppPaths::discover()
            .ok()
            .and_then(|paths| {
                crate::persistence::settings::AppSettings::load(paths.settings_file()).ok()
            })
            .map(|settings| settings.connections.ssh)
            .unwrap_or_default();
        Self::from_config_with_connector(
            project,
            config,
            selector,
            DatabaseConnector::with_ssh_config(ssh),
        )
        .await
    }

    pub(crate) async fn from_config_with_connector(
        project: Option<&std::path::Path>,
        config: Option<std::path::PathBuf>,
        selector: Option<&str>,
        connector: DatabaseConnector,
    ) -> anyhow::Result<Option<Self>> {
        let project = crate::agent::context::AgentProjectContext::resolve(project)?;
        let paths = AppPaths::discover()?;
        let profile_store = ProfileStore::new(config.unwrap_or_else(|| paths.profiles_file()))
            .with_credential_key_path(paths.credential_key_file());
        let profiles = profile_store.load()?;
        let visible = project.visible_profiles(&profiles.profiles);
        let selected = crate::agent::selection::select_profile(&visible, selector)
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        let resolver = CredentialResolver::new(
            std::sync::Arc::new(NativeSecretStore),
            LocalCredentialStore::new(profile_store.credential_key_path(), "lazydb")
                .with_fallback_key_path(
                    profile_store
                        .path()
                        .parent()
                        .map(|parent| parent.join("credential.key"))
                        .unwrap_or_else(|| std::path::PathBuf::from("credential.key")),
                ),
        );
        let password = resolver.resolve_headless(selected.profile).await?;
        let connection = connector
            .connect(selected.profile, password.as_ref())
            .await?;
        Ok(Some(Self {
            connection: std::sync::Arc::new(connection),
            profile: selected.profile.clone(),
            connector,
        }))
    }

    pub(crate) fn connector(&self) -> DatabaseConnector {
        self.connector.clone()
    }
}

#[async_trait::async_trait]
impl CatalogTargetLoader for CatalogProvider {
    async fn load(
        &self,
        target: CatalogTarget,
        scope: &CatalogScope,
    ) -> anyhow::Result<Vec<CatalogEntry>> {
        self.load_target(target, self.connection_identity(), scope.clone())
            .await
    }
}

impl CatalogProvider {
    fn connection_identity(&self) -> ConnectionIdentity {
        ConnectionIdentity {
            profile_id: self.profile.id,
            generation: 0,
        }
    }

    async fn load_target(
        &self,
        target: CatalogTarget,
        connection: ConnectionIdentity,
        scope: CatalogScope,
    ) -> anyhow::Result<Vec<CatalogEntry>> {
        let mut cursor = None;
        let mut request_id = 1;
        let mut entries = Vec::new();
        loop {
            let request = CatalogRequest {
                key: CatalogRequestKey {
                    connection,
                    catalog_epoch: 0,
                    request_id,
                    target: target.clone(),
                    cursor: cursor.clone(),
                },
                scope: scope.clone(),
                page_size: 500,
            };
            let page = self.connection.load_catalog_page(&request).await?;
            entries.extend(page.entries);
            let Some(next) = page.next_cursor else {
                break;
            };
            cursor = Some(next);
            request_id += 1;
        }
        Ok(entries)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_index_is_reused_only_for_the_same_catalog_snapshots() {
        let source = Arc::new(Vec::new());
        let mut cache = BaseIndexCache {
            sources: vec![Arc::clone(&source)],
            index: Some(CompletionIndex::default()),
        };
        assert!(cache.take_matching(&[Arc::new(Vec::new())]).is_none());
        assert!(cache.take_matching(std::slice::from_ref(&source)).is_some());
        assert!(cache.take_matching(&[source]).is_none());
    }
}

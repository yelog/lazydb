#![allow(clippy::type_complexity)]

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};
use uuid::Uuid;

use crate::{
    action::{Action, Command, ProfileAccessChange, ProfileOrganizationMutation},
    app::App,
    cli::{Cli, ColorMode, MouseMode},
    connections::DatabaseConnector,
    db::{
        DatabaseConnection, DatabaseError,
        catalog::{CatalogDiscovery, DiscoveredDatabase},
        transaction::TransactionRequest,
    },
    input::{
        keymap::{Keymap, map_paste},
        mouse::map_mouse,
    },
    model::{
        execution_target::ExecutionTarget,
        profile_manager::{CredentialUpdate, ProfileChange, ProfileSubmission},
        workspace::ConnectionIdentity,
    },
    persistence::{
        credentials::CredentialResolver,
        local_credentials::LocalCredentialStore,
        paths::AppPaths,
        profiles::ProfileStore,
        secrets::{
            NativeSecretStore, SecretStore, SecretStoreAvailability, SecretStoreError, keyring_ref,
            profile_id_from_ref,
        },
        workspace::{WorkspaceSession, WorkspaceStore},
    },
    profile::{ConnectionProfile, CredentialPolicy, ProfileCollection, import_connection_url},
    security::sanitize_terminal_text,
    terminal::TerminalSession,
    ui::{self, UiState, theme::Theme},
};
use anyhow::{Context, Result};
use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyEventKind, MouseEventKind};
use futures_util::FutureExt;
use futures_util::StreamExt;
use secrecy::SecretString;
use tokio_util::sync::CancellationToken;

const EXPLORER_METADATA_TIMEOUT: Duration = Duration::from_secs(30);
const GRID_INPUT_BATCH_MAX_EVENTS: usize = 64;
const CONNECTOR_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
const GRID_INPUT_BATCH_BUDGET: Duration = Duration::from_millis(2);

fn is_grid_navigation_action(action: &Action) -> bool {
    matches!(
        action,
        Action::GridMove { .. }
            | Action::GridScrollRows { .. }
            | Action::GridScrollColumns { .. }
            | Action::GridSelectRow(_)
            | Action::GridSelectColumn(_)
            | Action::GridAlignSelectedRow(_)
    )
}

async fn handle_smart_focus(
    app: &mut App,
    runtime: &mut Runtime,
    terminal: &TerminalSession,
    direction: crate::model::pane_navigation::PaneDirection,
) {
    use crate::model::pane_navigation::{PaneNavigation, PaneTarget, navigate};
    use crate::model::redis_browser::RedisBrowserFocus;
    use crate::ui::layout::AppLayout;

    if app.overlay.is_some() {
        return;
    }
    let Ok(area) = terminal.size() else {
        return;
    };
    if area.width < 56 || area.height < 16 {
        return;
    }
    let is_special = matches!(
        app.tabs.get(app.active_tab),
        Some(
            crate::model::tab::WorkspaceTab::Relation(_)
                | crate::model::tab::WorkspaceTab::Dashboard(_)
                | crate::model::tab::WorkspaceTab::RedisBrowser(_)
                | crate::model::tab::WorkspaceTab::PrincipalDdl(_)
        )
    );
    let layout = AppLayout::calculate(
        area,
        app.focus,
        is_special,
        app.pane_sizes,
        app.pane_maximized,
    );
    let mut panes = Vec::new();
    if let Some(rect) = layout.explorer {
        panes.push((PaneTarget::Explorer, rect));
    }
    if let Some(rect) = layout.editor {
        panes.push((PaneTarget::Editor, rect));
    }
    if let Some(rect) = layout.results {
        panes.push((PaneTarget::Results, rect));
    }
    if let Some(rect) = layout.relation {
        if matches!(
            app.tabs.get(app.active_tab),
            Some(crate::model::tab::WorkspaceTab::RedisBrowser(_))
        ) {
            let redis = crate::ui::layout::RedisBrowserLayout::calculate(
                rect,
                app.pane_sizes.redis_keys_width,
            );
            panes.push((PaneTarget::RedisKeys, redis.keys));
            panes.push((PaneTarget::RedisPreview, redis.preview));
        } else {
            panes.push((PaneTarget::Relation, rect));
        }
    }
    let source = match app.tabs.get(app.active_tab) {
        Some(crate::model::tab::WorkspaceTab::RedisBrowser(tab)) => match tab.focus {
            RedisBrowserFocus::Keys => PaneTarget::RedisKeys,
            RedisBrowserFocus::Preview => PaneTarget::RedisPreview,
        },
        _ => match app.focus {
            crate::model::workspace::Focus::Explorer => PaneTarget::Explorer,
            crate::model::workspace::Focus::Editor => PaneTarget::Editor,
            crate::model::workspace::Focus::Results => {
                if layout.relation.is_some() {
                    PaneTarget::Relation
                } else {
                    PaneTarget::Results
                }
            }
        },
    };
    match navigate(source, direction, &panes) {
        PaneNavigation::Internal(PaneTarget::Explorer) => {
            apply_action(
                app,
                runtime,
                Action::Focus(crate::model::workspace::Focus::Explorer),
            );
        }
        PaneNavigation::Internal(PaneTarget::Editor) => {
            apply_action(
                app,
                runtime,
                Action::Focus(crate::model::workspace::Focus::Editor),
            );
        }
        PaneNavigation::Internal(PaneTarget::Results | PaneTarget::Relation) => {
            apply_action(
                app,
                runtime,
                Action::Focus(crate::model::workspace::Focus::Results),
            );
        }
        PaneNavigation::Internal(PaneTarget::RedisKeys) => {
            apply_action(
                app,
                runtime,
                Action::RedisFocusPane(RedisBrowserFocus::Keys),
            );
        }
        PaneNavigation::Internal(PaneTarget::RedisPreview) => {
            apply_action(
                app,
                runtime,
                Action::RedisFocusPane(RedisBrowserFocus::Preview),
            );
        }
        PaneNavigation::Boundary(direction) => {
            if crate::terminal::kitty::available() {
                let _ = crate::terminal::kitty::neighboring_window(direction).await;
            }
        }
        PaneNavigation::Blocked => {}
    }
}

async fn handle_smart_resize(
    app: &mut App,
    runtime: &mut Runtime,
    terminal: &TerminalSession,
    direction: crate::model::pane_navigation::PaneDirection,
) {
    use crate::model::pane_resize::{SmartResizeDecision, SmartResizePane, decide};
    use crate::model::redis_browser::RedisBrowserFocus;
    use crate::ui::layout::{AppLayout, RedisBrowserLayout};

    if app.overlay.is_some() || app.omni.is_some() {
        return;
    }
    let Ok(area) = terminal.size() else {
        return;
    };
    let is_redis = matches!(
        app.tabs.get(app.active_tab),
        Some(crate::model::tab::WorkspaceTab::RedisBrowser(_))
    );
    let is_special = matches!(
        app.tabs.get(app.active_tab),
        Some(
            crate::model::tab::WorkspaceTab::Relation(_)
                | crate::model::tab::WorkspaceTab::Dashboard(_)
                | crate::model::tab::WorkspaceTab::RedisBrowser(_)
                | crate::model::tab::WorkspaceTab::PrincipalDdl(_)
        )
    );
    let layout = AppLayout::calculate(
        area,
        app.focus,
        is_special,
        app.pane_sizes,
        app.pane_maximized,
    );
    if matches!(layout.mode, crate::ui::layout::LayoutMode::TooSmall) {
        return;
    }
    let redis_layout = layout
        .relation
        .map(|rect| RedisBrowserLayout::calculate(rect, app.pane_sizes.redis_keys_width));
    let source = if app.focus == crate::model::workspace::Focus::Explorer {
        SmartResizePane::Explorer
    } else if is_redis {
        match app.tabs.get(app.active_tab) {
            Some(crate::model::tab::WorkspaceTab::RedisBrowser(tab)) => match tab.focus {
                RedisBrowserFocus::Keys => SmartResizePane::RedisKeys,
                RedisBrowserFocus::Preview => SmartResizePane::RedisPreview,
            },
            _ => SmartResizePane::Results,
        }
    } else if layout.relation.is_some() {
        SmartResizePane::Relation
    } else {
        match app.focus {
            crate::model::workspace::Focus::Editor => SmartResizePane::Editor,
            crate::model::workspace::Focus::Results => SmartResizePane::Results,
            crate::model::workspace::Focus::Explorer => SmartResizePane::Explorer,
        }
    };
    let explorer = layout.resize_bounds(crate::model::workspace::PaneSplit::ExplorerWidth);
    let editor = layout.resize_bounds(crate::model::workspace::PaneSplit::EditorHeight);
    let redis = redis_layout.and_then(|layout| layout.resize_bounds());
    match decide(source, direction, explorer, editor, redis) {
        SmartResizeDecision::Internal { split, size } => {
            let mut metrics = layout.pane_metrics;
            metrics.redis_keys_width = redis_layout.and_then(|redis| redis.keys_width);
            apply_action(app, runtime, Action::PaneLayoutChanged(metrics));
            apply_action(app, runtime, Action::SetPaneSize { split, size });
        }
        SmartResizeDecision::Boundary(direction) if crate::terminal::kitty::available() => {
            let _ = crate::terminal::kitty::resize_window(direction, 3).await;
        }
        SmartResizeDecision::Boundary(_) | SmartResizeDecision::Blocked => {}
    }
}

async fn handle_smart_maximize(app: &mut App) {
    if app.overlay.is_some() || app.omni.is_some() {
        return;
    }
    if !crate::terminal::kitty::available() {
        app.pane_maximized = !app.pane_maximized;
        return;
    }
    match crate::terminal::kitty::toggle_maximized().await {
        Ok(target) => app.pane_maximized = target.unwrap_or(!app.pane_maximized),
        Err(error) => {
            app.notify_warning("Kitty", format!("Could not synchronize pane zoom: {error}"))
        }
    }
}

fn is_candidate_grid_key(key: KeyEvent) -> bool {
    if !key.modifiers.is_empty() || matches!(key.kind, KeyEventKind::Release) {
        return false;
    }
    matches!(
        key.code,
        KeyCode::Char('h' | 'j' | 'k' | 'l' | 'H' | 'L' | 'M' | 'G')
            | KeyCode::Left
            | KeyCode::Right
            | KeyCode::Up
            | KeyCode::Down
            | KeyCode::PageUp
            | KeyCode::PageDown
    )
}

#[cfg(test)]
mod grid_input_batch_tests {
    use super::{is_candidate_grid_key, is_grid_navigation_action};
    use crate::action::Action;
    use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Press)
    }

    #[test]
    fn candidate_keys_are_limited_to_unmodified_grid_navigation() {
        for code in [
            KeyCode::Char('h'),
            KeyCode::Char('j'),
            KeyCode::Char('k'),
            KeyCode::Char('l'),
            KeyCode::Up,
            KeyCode::Down,
            KeyCode::PageUp,
            KeyCode::PageDown,
        ] {
            assert!(is_candidate_grid_key(key(code)));
        }
        assert!(!is_candidate_grid_key(KeyEvent::new(
            KeyCode::Char('j'),
            KeyModifiers::CONTROL,
        )));
        assert!(!is_candidate_grid_key(KeyEvent::new_with_kind(
            KeyCode::Char('j'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        )));
        assert!(!is_candidate_grid_key(key(KeyCode::Char('x'))));
    }

    #[test]
    fn only_grid_actions_are_eligible_for_batching() {
        assert!(is_grid_navigation_action(&Action::GridMove {
            rows: 1,
            columns: 0,
        }));
        assert!(is_grid_navigation_action(&Action::GridScrollRows {
            direction: 1,
            amount: crate::model::tab::GridScrollAmount::Lines(3),
        }));
        assert!(!is_grid_navigation_action(&Action::Focus(
            crate::model::workspace::Focus::Results,
        )));
        assert!(!is_grid_navigation_action(&Action::GridSelect {
            row: 1,
            column: 0,
        }));
    }
}

fn drain_grid_navigation_events(
    events: &mut EventStream,
    pending: &mut Option<std::io::Result<Event>>,
    app: &mut App,
    runtime: &mut Runtime,
    keymap: &mut Keymap,
) -> bool {
    let started = std::time::Instant::now();
    let mut redraw = false;
    for _ in 0..GRID_INPUT_BATCH_MAX_EVENTS {
        if started.elapsed() >= GRID_INPUT_BATCH_BUDGET {
            break;
        }
        let Some(next) = events.next().now_or_never().flatten() else {
            break;
        };
        let Ok(Event::Key(key)) = next else {
            *pending = Some(next);
            break;
        };
        if !is_candidate_grid_key(key) {
            *pending = Some(Ok(Event::Key(key)));
            break;
        }
        let Some(action) = keymap.map(key, app) else {
            *pending = Some(Ok(Event::Key(key)));
            break;
        };
        if !is_grid_navigation_action(&action) {
            apply_action(app, runtime, action);
            redraw = true;
            break;
        }
        let before = app.active_grid_navigation_state();
        apply_action(app, runtime, action);
        redraw |= before != app.active_grid_navigation_state();
    }
    redraw
}
use tokio::{
    sync::{Mutex, mpsc},
    task::{self, JoinHandle},
    time::sleep,
    time::{MissedTickBehavior, interval, timeout},
};

pub(crate) mod connections;
mod data_ops;
pub(crate) mod duckdb;
pub(crate) mod transaction;

use connections::{ConnectionAttempts, ConnectionKey};
use transaction::ForcedCloseHandle;

#[derive(Clone, Debug)]
enum ThemeUpdate {
    Theme(Theme),
    Error(String),
}

fn apply_theme_update(theme: &mut Theme, update: ThemeUpdate) -> (bool, Option<String>) {
    match update {
        ThemeUpdate::Theme(next) => {
            let changed = *theme != next;
            *theme = next;
            (changed, None)
        }
        ThemeUpdate::Error(error) => (false, Some(error)),
    }
}

async fn poll_external_theme(
    path: std::path::PathBuf,
    sender: tokio::sync::watch::Sender<ThemeUpdate>,
) {
    let mut source = crate::ui::theme::external::ExternalThemeSource::new(path);
    let mut ticker = interval(Duration::from_millis(250));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        ticker.tick().await;
        let update = match source.check().await {
            crate::ui::theme::external::SourceOutcome::ThemeChanged(theme) => {
                ThemeUpdate::Theme(theme)
            }
            crate::ui::theme::external::SourceOutcome::Error(error) => {
                ThemeUpdate::Error(error.to_string())
            }
            crate::ui::theme::external::SourceOutcome::Unchanged => continue,
        };
        if sender.send(update).is_err() {
            break;
        }
    }
}

fn clipboard_write_failure_message() -> String {
    "Clipboard unavailable".to_owned()
}

fn configured_database_connector() -> DatabaseConnector {
    let ssh = AppPaths::discover()
        .ok()
        .and_then(|paths| {
            crate::persistence::settings::AppSettings::load(paths.settings_file()).ok()
        })
        .map(|settings| settings.connections.ssh)
        .unwrap_or_default();
    DatabaseConnector::with_ssh_config(ssh)
}

#[derive(Clone, Debug)]
struct ActiveConnection {
    database: DatabaseConnection,
    target: ExecutionTarget,
}

struct CatalogMutationConnection {
    database: DatabaseConnection,
    owned: bool,
}

impl CatalogMutationConnection {
    async fn close_if_owned(self) {
        if self.owned {
            self.database.close().await;
        }
    }
}

#[derive(Clone)]
struct ProfileRegistry {
    groups: Vec<crate::profile::ConnectionGroup>,
    order: Vec<Uuid>,
    profiles: HashMap<Uuid, ConnectionProfile>,
    revisions: HashMap<Uuid, u64>,
    persisted: HashSet<Uuid>,
    session_secrets: HashMap<Uuid, SecretString>,
    startup_password_profile: Option<Uuid>,
    startup_password: Option<SecretString>,
}

struct ManualTransactionEntry {
    connection: ConnectionIdentity,
    target: ExecutionTarget,
    console_id: Uuid,
    transaction_id: Uuid,
    transaction_generation: u64,
    request_sender: tokio::sync::mpsc::UnboundedSender<crate::db::transaction::TransactionRequest>,
    worker_handle: JoinHandle<crate::db::transaction::WorkerDisposition>,
    cancellation_sender: Option<tokio::sync::oneshot::Sender<()>>,
    forced_close_handle: ForcedCloseHandle,
}

type WorkspaceRevision = (
    u64,
    crate::persistence::workspace::WorkspaceSnapshot,
    crate::persistence::mongodb_workspace::PersistedMongoWorkspace,
);

struct WorkspaceSaveQueue {
    session: Arc<StdMutex<WorkspaceSession>>,
    store: WorkspaceStore,
    pending: Option<WorkspaceRevision>,
    failed: Option<WorkspaceRevision>,
    active: Option<JoinHandle<()>>,
    next_revision: u64,
    acknowledged_revision: u64,
    flushing: Option<u64>,
}

impl WorkspaceSaveQueue {
    fn new(store: WorkspaceStore, session: WorkspaceSession) -> Self {
        Self {
            session: Arc::new(StdMutex::new(session)),
            store,
            pending: None,
            failed: None,
            active: None,
            next_revision: 0,
            acknowledged_revision: 0,
            flushing: None,
        }
    }

    fn offer(
        &mut self,
        revision: u64,
        snapshot: crate::persistence::workspace::WorkspaceSnapshot,
        mongo: crate::persistence::mongodb_workspace::PersistedMongoWorkspace,
    ) {
        self.next_revision = self.next_revision.max(revision);
        self.pending = Some((revision, snapshot, mongo));
    }

    fn flush(&mut self, revision: u64, sender: mpsc::UnboundedSender<Action>) {
        self.flushing = Some(revision);
        self.poll(sender);
    }

    fn poll(&mut self, sender: mpsc::UnboundedSender<Action>) {
        // The acknowledgement releases the slot. A finished worker can still
        // have an unread completion event in the UI queue.
        if self.active.is_some() {
            return;
        }
        let Some((revision, snapshot, mongo_snapshot)) = self.pending.take() else {
            if let Some(revision) = self.flushing
                && self.acknowledged_revision >= revision
            {
                let _ = sender.send(Action::WorkspaceSaveFlushed { revision });
                self.flushing = None;
            }
            return;
        };
        let store = self.store.clone();
        let session = Arc::clone(&self.session);
        self.failed = Some((revision, snapshot.clone(), mongo_snapshot.clone()));
        self.active = Some(tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                session
                    .lock()
                    .expect("workspace session mutex poisoned")
                    .save(&store, snapshot, mongo_snapshot)
            })
            .await
            .unwrap_or_else(|error| {
                Err(crate::persistence::workspace::WorkspaceError::Invalid(
                    format!("workspace save worker failed: {error}"),
                ))
            });
            let action = match result {
                Ok(backups) => {
                    for path in backups {
                        let _ = sender.send(Action::WorkspaceSaveWarning(format!(
                            "Concurrent draft edits. The previous disk version was saved to {}",
                            path.display()
                        )));
                    }
                    Action::WorkspaceSaveSucceeded { revision }
                }
                Err(error) => Action::WorkspaceSaveFailed {
                    revision,
                    message: error.to_string(),
                    retryable: error.is_retryable(),
                },
            };
            let _ = sender.send(action);
        }));
    }

    fn complete(&mut self, revision: u64, succeeded: bool, sender: mpsc::UnboundedSender<Action>) {
        // The worker sends its completion action only after the blocking save
        // returns. Dropping this completed wrapper releases the queue slot even
        // if Tokio has not observed the outer task as finished yet.
        self.active.take();
        if succeeded {
            self.acknowledged_revision = self.acknowledged_revision.max(revision);
        }
        if succeeded
            && self
                .failed
                .as_ref()
                .is_some_and(|(failed_revision, _, _)| *failed_revision == revision)
        {
            self.failed = None;
        }
        if self.next_revision < revision {
            return;
        }
        self.poll(sender);
    }

    fn retry(&mut self, sender: mpsc::UnboundedSender<Action>) {
        if self.pending.is_none() {
            self.pending = self.failed.take();
        }
        self.poll(sender);
    }
}

pub struct Runtime {
    data_operations: data_ops::DataOperationsRuntime,
    registry: Arc<Mutex<ProfileRegistry>>,
    profile_store: ProfileStore,
    workspace_store: Option<WorkspaceStore>,
    mongo_workspace_store: Option<crate::persistence::mongodb_workspace::MongoWorkspaceStore>,
    settings_store: Option<crate::persistence::settings::SettingsStore>,
    workspace_save: Option<WorkspaceSaveQueue>,
    secret_store: Arc<dyn SecretStore>,
    local_credential_store: LocalCredentialStore,
    profile_mutation: Arc<Mutex<()>>,
    event_sender: mpsc::UnboundedSender<Action>,
    connection: Arc<Mutex<HashMap<ConnectionKey, ActiveConnection>>>,
    connector: DatabaseConnector,
    duckdb_sessions: Arc<Mutex<duckdb::DuckDbSessions>>,
    connection_attempts: Arc<StdMutex<ConnectionAttempts>>,
    profile_test_cancellation: CancellationToken,
    profile_discovery_cancellation: CancellationToken,
    query_tasks: HashMap<(Uuid, u64), JoinHandle<()>>,
    bigquery_cancellations: Arc<
        StdMutex<HashMap<(Uuid, u64), (ConnectionIdentity, tokio_util::sync::CancellationToken)>>,
    >,
    duckdb_query_interrupts:
        Arc<StdMutex<HashMap<(Uuid, u64), (Uuid, crate::db::duckdb::DuckDbOperationHandle)>>>,
    cancelled_queries: Arc<StdMutex<HashSet<(Uuid, u64)>>>,
    duckdb_query_generations: Arc<StdMutex<HashSet<(Uuid, u64)>>>,
    duckdb_query_connections: Arc<StdMutex<HashMap<(Uuid, u64), ConnectionIdentity>>>,
    catalog_drop_plan_tasks: HashMap<(ConnectionIdentity, u64), JoinHandle<()>>,
    catalog_drop_execute_tasks: HashMap<(ConnectionIdentity, u64), JoinHandle<()>>,
    catalog_mutation_tasks: HashMap<(ConnectionIdentity, u64), JoinHandle<()>>,
    redis_mutation_tasks: HashMap<(ConnectionIdentity, u64), JoinHandle<()>>,
    relation_tasks: HashMap<crate::model::relation::RelationRequest, JoinHandle<()>>,
    principal_tasks: HashMap<crate::model::principal::PrincipalDdlRequest, JoinHandle<()>>,
    principal_details_tasks:
        HashMap<crate::model::principal::PrincipalDetailsRequest, JoinHandle<()>>,
    dashboard_metric_tasks: HashMap<(Uuid, u64), JoinHandle<()>>,
    dashboard_metadata_tasks: HashMap<(Uuid, u64), JoinHandle<()>>,
    dashboard_process_tasks: HashMap<(Uuid, u64), JoinHandle<()>>,
    known_relations: Arc<StdMutex<HashSet<(ConnectionIdentity, crate::db::catalog::CatalogId)>>>,
    known_relation_targets: Arc<
        StdMutex<
            HashMap<
                (ConnectionIdentity, crate::db::catalog::CatalogId),
                crate::db::catalog::CatalogTarget,
            >,
        >,
    >,
    latest_catalog_requests: Arc<
        StdMutex<
            HashMap<
                (ConnectionIdentity, crate::db::catalog::CatalogTarget),
                crate::db::catalog::CatalogRequestKey,
            >,
        >,
    >,
    background_tasks: Vec<JoinHandle<()>>,
    update_check_task: Option<JoinHandle<()>>,
    update_install_task: Option<JoinHandle<()>>,
    update_startup_task: Option<JoinHandle<()>>,
    profile_tasks: Vec<JoinHandle<()>>,
    completion_tasks: HashMap<Uuid, JoinHandle<()>>,
    diagnostic_tasks: HashMap<Uuid, JoinHandle<()>>,
    catalog_search_tasks: HashMap<
        (crate::action::CatalogSearchOwner, u64),
        (ConnectionIdentity, u64, JoinHandle<()>),
    >,
    manual_transactions: HashMap<Uuid, ManualTransactionEntry>,
    relation_transactions: HashMap<Uuid, ManualTransactionEntry>,
    relation_mutation_blocked: Arc<StdMutex<HashSet<(Uuid, ConnectionIdentity)>>>,
    clipboard: crate::config::ClipboardConfig,
    history_recorder: Option<crate::history::HistoryRecorder>,
    history_store: Option<crate::persistence::sql_history::HistoryStore>,
    history_executions: HashMap<(Uuid, u64), Uuid>,
    mongo_transaction_workers: std::sync::Arc<
        StdMutex<
            HashMap<
                Uuid,
                (
                    u64,
                    crate::db::mongodb::transaction::MongoTransactionWorkerSender,
                ),
            >,
        >,
    >,
}

#[derive(Debug)]
pub enum RunOutcome {
    Exit,
    Restart { executable: std::path::PathBuf },
}

impl Runtime {
    pub fn new(
        profiles: Vec<ConnectionProfile>,
        persisted: HashSet<Uuid>,
        session_secrets: HashMap<Uuid, SecretString>,
        startup_password: Option<(Uuid, SecretString)>,
        profile_store: ProfileStore,
        secret_store: Arc<dyn SecretStore>,
        event_sender: mpsc::UnboundedSender<Action>,
    ) -> Self {
        Self::new_with_collection(
            ProfileCollection::from(profiles),
            persisted,
            session_secrets,
            startup_password,
            profile_store,
            secret_store,
            event_sender,
        )
    }

    pub fn new_with_collection(
        collection: ProfileCollection,
        persisted: HashSet<Uuid>,
        session_secrets: HashMap<Uuid, SecretString>,
        startup_password: Option<(Uuid, SecretString)>,
        profile_store: ProfileStore,
        secret_store: Arc<dyn SecretStore>,
        event_sender: mpsc::UnboundedSender<Action>,
    ) -> Self {
        let profiles = collection.profiles;
        let mongo_transaction_workers = Arc::new(StdMutex::new(HashMap::new()));
        let local_credential_store = local_credential_store_for(&profile_store);
        let data_operations = data_ops::DataOperationsRuntime::new(&profile_store);
        let mut order = Vec::with_capacity(profiles.len());
        let mut profiles_by_id = HashMap::with_capacity(profiles.len());
        for profile in profiles {
            if let std::collections::hash_map::Entry::Vacant(entry) =
                profiles_by_id.entry(profile.id)
            {
                order.push(profile.id);
                entry.insert(profile);
            }
        }
        let revisions = profiles_by_id
            .keys()
            .map(|profile_id| (*profile_id, 0))
            .collect();
        let (startup_password_profile, startup_password) = startup_password
            .map(|(profile_id, password)| (Some(profile_id), Some(password)))
            .unwrap_or((None, None));
        Self {
            data_operations,
            registry: Arc::new(Mutex::new(ProfileRegistry {
                groups: collection.groups,
                order,
                profiles: profiles_by_id,
                revisions,
                persisted,
                session_secrets,
                startup_password_profile,
                startup_password,
            })),
            profile_store,
            workspace_store: None,
            mongo_workspace_store: None,
            settings_store: None,
            workspace_save: None,
            secret_store,
            local_credential_store,
            profile_mutation: Arc::new(Mutex::new(())),
            event_sender,
            connection: Arc::new(Mutex::new(HashMap::new())),
            connector: configured_database_connector(),
            duckdb_sessions: Arc::new(Mutex::new(duckdb::DuckDbSessions::default())),
            connection_attempts: Arc::new(StdMutex::new(ConnectionAttempts::default())),
            profile_test_cancellation: CancellationToken::new(),
            profile_discovery_cancellation: CancellationToken::new(),
            query_tasks: HashMap::new(),
            bigquery_cancellations: Arc::new(StdMutex::new(HashMap::new())),
            duckdb_query_interrupts: Arc::new(StdMutex::new(HashMap::new())),
            cancelled_queries: Arc::new(StdMutex::new(HashSet::new())),
            duckdb_query_generations: Arc::new(StdMutex::new(HashSet::new())),
            duckdb_query_connections: Arc::new(StdMutex::new(HashMap::new())),
            catalog_drop_plan_tasks: HashMap::new(),
            catalog_drop_execute_tasks: HashMap::new(),
            catalog_mutation_tasks: HashMap::new(),
            redis_mutation_tasks: HashMap::new(),
            relation_tasks: HashMap::new(),
            principal_tasks: HashMap::new(),
            principal_details_tasks: HashMap::new(),
            dashboard_metric_tasks: HashMap::new(),
            dashboard_metadata_tasks: HashMap::new(),
            dashboard_process_tasks: HashMap::new(),
            known_relations: Arc::new(StdMutex::new(HashSet::new())),
            known_relation_targets: Arc::new(StdMutex::new(HashMap::new())),
            latest_catalog_requests: Arc::new(StdMutex::new(HashMap::new())),
            background_tasks: Vec::new(),
            update_check_task: None,
            update_install_task: None,
            update_startup_task: None,
            profile_tasks: Vec::new(),
            completion_tasks: HashMap::new(),
            diagnostic_tasks: HashMap::new(),
            catalog_search_tasks: HashMap::new(),
            manual_transactions: HashMap::new(),
            relation_transactions: HashMap::new(),
            relation_mutation_blocked: Arc::new(StdMutex::new(HashSet::new())),
            clipboard: crate::config::ClipboardConfig {
                backend: crate::config::ClipboardBackend::System,
                max_bytes: 1_000_000,
            },
            history_recorder: None,
            history_store: None,
            history_executions: HashMap::new(),
            mongo_transaction_workers,
        }
    }

    pub fn set_history_recorder(&mut self, recorder: crate::history::HistoryRecorder) {
        self.history_recorder = Some(recorder);
    }

    pub fn set_history_store(&mut self, store: crate::persistence::sql_history::HistoryStore) {
        self.history_store = Some(store);
    }

    pub fn set_clipboard_config(&mut self, clipboard: crate::config::ClipboardConfig) {
        self.clipboard = clipboard;
    }

    pub fn set_workspace_store(&mut self, store: WorkspaceStore) {
        let session = match store.load_session() {
            Ok((sql, mongo)) => {
                WorkspaceSession::new(sql.unwrap_or_default(), mongo.unwrap_or_default())
            }
            Err(error) => {
                // With no trusted baseline we can admit additions and archive
                // conflicting content, but cannot infer deletions from absence.
                let _ = self.event_sender.send(Action::WorkspaceSaveWarning(format!(
                    "Could not read the initial workspace: {error}. Existing drafts will be preserved on the next save."
                )));
                WorkspaceSession::default()
            }
        };
        self.install_workspace_store(store, session);
    }

    pub fn set_mongo_workspace_store(
        &mut self,
        store: crate::persistence::mongodb_workspace::MongoWorkspaceStore,
    ) {
        self.mongo_workspace_store = Some(store);
    }

    fn install_workspace_store(&mut self, store: WorkspaceStore, session: WorkspaceSession) {
        self.workspace_save = Some(WorkspaceSaveQueue::new(store.clone(), session));
        self.workspace_store = Some(store);
    }

    pub fn set_settings_store(&mut self, store: crate::persistence::settings::SettingsStore) {
        self.settings_store = Some(store);
    }

    pub fn dispatch(&mut self, command: Command) {
        self.query_tasks.retain(|_, task| !task.is_finished());
        self.bigquery_cancellations
            .lock()
            .expect("BigQuery cancellation registry poisoned")
            .retain(|key, _| self.query_tasks.contains_key(key));
        self.duckdb_query_interrupts
            .lock()
            .expect("DuckDB operation registry poisoned")
            .retain(|key, _| self.query_tasks.contains_key(key));
        self.duckdb_query_generations
            .lock()
            .expect("DuckDB query registry poisoned")
            .retain(|key| self.query_tasks.contains_key(key));
        self.duckdb_query_connections
            .lock()
            .expect("DuckDB query connection registry poisoned")
            .retain(|key, _| self.query_tasks.contains_key(key));
        self.history_executions
            .retain(|key, _| self.query_tasks.contains_key(key));
        self.catalog_drop_plan_tasks
            .retain(|_, task| !task.is_finished());
        self.catalog_drop_execute_tasks
            .retain(|_, task| !task.is_finished());
        self.catalog_mutation_tasks
            .retain(|_, task| !task.is_finished());
        self.redis_mutation_tasks
            .retain(|_, task| !task.is_finished());
        self.relation_tasks.retain(|_, task| !task.is_finished());
        self.principal_tasks.retain(|_, task| !task.is_finished());
        self.dashboard_metric_tasks
            .retain(|_, task| !task.is_finished());
        self.dashboard_metadata_tasks
            .retain(|_, task| !task.is_finished());
        self.dashboard_process_tasks
            .retain(|_, task| !task.is_finished());
        self.background_tasks.retain(|task| !task.is_finished());
        self.profile_tasks.retain(|task| !task.is_finished());
        match command {
            Command::PlanDataOperation {
                request_id,
                spec,
                policy,
            } => {
                self.plan_data_operation(request_id, spec, policy);
            }
            Command::RunDataOperation {
                request_id,
                plan,
                policy,
            } => {
                self.run_data_operation(request_id, plan, policy);
            }
            Command::CancelDataOperation { request_id } => {
                self.cancel_data_operation(request_id);
            }
            Command::LoadDataTasks { request_id } => self.load_data_tasks(request_id),
            Command::PersistHelpPanelView(view) => {
                if let Some(store) = self.settings_store.as_ref()
                    && let Err(error) = store.save_help_panel(view)
                {
                    let _ = self
                        .event_sender
                        .send(Action::HelpPanelSettingsWriteFailed(error.to_string()));
                }
            }
            Command::CheckSecretStoreAvailability => self.check_secret_store_availability(),
            Command::TestProfile {
                request_id,
                submission,
            } => {
                let cancellation = self.begin_profile_test();
                self.test_profile(request_id, submission, cancellation);
            }
            Command::DiscoverProfileCatalog {
                request_id,
                submission,
            } => {
                let cancellation = self.begin_profile_discovery();
                self.discover_profile_catalog(request_id, submission, cancellation);
            }
            Command::CancelProfileConnections => {
                self.profile_test_cancellation.cancel();
                self.profile_discovery_cancellation.cancel();
            }
            Command::SaveProfile {
                request_id,
                submission,
                connect,
            } => self.save_profile(request_id, submission, connect),
            Command::DeleteProfile {
                request_id,
                profile_id,
            } => self.delete_profile(request_id, profile_id),
            Command::UpdateProfileAccess {
                request_id,
                profile_id,
                change,
            } => self.update_profile_access(request_id, profile_id, change),
            Command::UpdateProfileOrganization {
                request_id,
                mutation,
            } => self.update_profile_organization(request_id, mutation),
            Command::Disconnect { connection } => self.disconnect(connection),
            Command::Connect {
                profile_id,
                generation,
                target,
                console_id,
            } => {
                self.connect(profile_id, generation, target, console_id);
            }
            Command::LoadCatalogPage(request) => self.load_catalog_page(request),
            Command::DiscoverRedisDatabases {
                profile_id,
                generation,
            } => self.discover_redis_databases(profile_id, generation),
            Command::DiscoverMongoDatabases {
                profile_id,
                generation,
            } => self.discover_mongo_databases(profile_id, generation),
            Command::DiscoverMongoCollections {
                profile_id,
                generation,
                database,
            } => self.discover_mongo_collections(profile_id, generation, database),
            Command::DiscoverMongoIndexes {
                profile_id,
                generation,
                namespace,
            } => self.discover_mongo_indexes(profile_id, generation, namespace),
            Command::LoadMongoPage {
                tab_id,
                profile_id,
                generation,
                connection_generation,
                spec,
            } => self.load_mongo_page(tab_id, profile_id, generation, connection_generation, spec),
            Command::LoadMongoRelationPreview(request) => self.load_mongo_relation_preview(request),
            Command::LoadMongoRelationStructure { request, documents } => {
                self.load_mongo_relation_structure(request, documents)
            }
            Command::RunMongoConsole {
                tab_id,
                profile_id,
                database,
                generation,
                connection_generation,
                command,
                transaction_generation,
            } => {
                if let Some(transaction_generation) = transaction_generation {
                    match crate::mongodb_command::parse_command(&command, &database) {
                        Ok(parsed)
                            if parsed.risk
                                == crate::mongodb_command::MongoCommandRisk::ReadOnly
                                && parsed.kind
                                    == crate::mongodb_command::MongoCommandKind::Find
                                && parsed.validate_supported_fields().is_ok() =>
                        {
                            self.run_mongo_transaction_command(
                                tab_id,
                                database,
                                transaction_generation,
                                parsed.command,
                            );
                        }
                        _ => {
                            let _ = self.event_sender.send(Action::MongoConsoleFailed { tab_id, generation, message: "Only supported collection find commands can run in a transaction".into() });
                        }
                    }
                } else {
                    let active_transaction = self
                        .mongo_transaction_workers
                        .lock()
                        .ok()
                        .and_then(|workers| workers.get(&tab_id).map(|(active, _)| *active));
                    if let Some(transaction_generation) = active_transaction {
                        match crate::mongodb_command::parse_command(&command, &database) {
                            Ok(parsed)
                                if parsed.risk
                                    == crate::mongodb_command::MongoCommandRisk::ReadOnly
                                    && parsed.kind
                                        == crate::mongodb_command::MongoCommandKind::Find
                                    && parsed.validate_supported_fields().is_ok() =>
                            {
                                self.run_mongo_transaction_command(
                                    tab_id,
                                    database,
                                    transaction_generation,
                                    parsed.command,
                                )
                            }
                            _ => {
                                let _ = self.event_sender.send(Action::MongoConsoleFailed { tab_id, generation, message: "Only supported collection find commands can run in a transaction".into() });
                            }
                        }
                    } else if transaction_generation.is_none() {
                        self.run_mongo_console(
                            tab_id,
                            profile_id,
                            database,
                            connection_generation,
                            generation,
                            command,
                        )
                    } else {
                        let _ = self.event_sender.send(Action::MongoConsoleFailed {
                            tab_id,
                            generation,
                            message:
                                "Only supported collection find commands can run in a transaction"
                                    .into(),
                        });
                    }
                }
            }
            Command::RunMongoManagement {
                profile_id,
                generation,
                operation,
                draft,
            } => self.run_mongo_management(profile_id, generation, operation, draft),
            Command::RefreshMongoMonitor {
                profile_id,
                database,
                connection_generation,
                generation,
            } => {
                self.refresh_mongo_monitor(profile_id, database, connection_generation, generation)
            }
            Command::LoadMongoPrincipals {
                profile_id,
                database,
                connection_generation,
                generation,
            } => {
                self.load_mongo_principals(profile_id, database, connection_generation, generation)
            }
            Command::ExecuteMongoPrincipalMutation {
                profile_id,
                connection_generation,
                selected_database,
                mutation,
            } => self.execute_mongo_principal_mutation(
                profile_id,
                connection_generation,
                selected_database,
                mutation,
            ),
            Command::MongoTransactionBegin {
                tab_id,
                profile_id,
                database,
                connection_generation,
                generation,
            } => self.begin_mongo_transaction(
                tab_id,
                profile_id,
                database,
                connection_generation,
                generation,
            ),
            Command::MongoTransactionCommand {
                tab_id,
                database,
                generation,
                command,
            } => self.run_mongo_transaction_command(tab_id, database, generation, command),
            Command::MongoTransactionCommit { tab_id, generation } => {
                self.finish_mongo_transaction(tab_id, generation, true)
            }
            Command::MongoTransactionAbort { tab_id, generation } => {
                self.finish_mongo_transaction(tab_id, generation, false)
            }
            Command::UnregisterMongoTransactionWorker { tab_id, generation } => {
                let mut workers = self
                    .mongo_transaction_workers
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if workers
                    .get(&tab_id)
                    .is_some_and(|(active, _)| *active == generation)
                {
                    workers.remove(&tab_id);
                }
            }
            Command::ReplaceMongoDocument {
                tab_id,
                profile_id,
                connection_generation,
                mutation_generation,
                namespace,
                id,
                expected,
                replacement,
            } => self.replace_mongo_document(
                tab_id,
                profile_id,
                connection_generation,
                mutation_generation,
                namespace,
                id,
                expected,
                replacement,
            ),
            Command::ReplaceMongoRelationDocument {
                tab_id,
                tab_generation,
                connection,
                namespace,
                id,
                expected,
                replacement,
            } => self.replace_mongo_relation_document(
                tab_id,
                tab_generation,
                connection,
                namespace,
                id,
                expected,
                replacement,
            ),
            Command::DeleteMongoRelationDocuments {
                tab_id,
                tab_generation,
                request_id,
                connection,
                namespace,
                documents,
            } => self.delete_mongo_relation_documents(
                tab_id,
                tab_generation,
                request_id,
                connection,
                namespace,
                documents,
            ),
            Command::InsertMongoDocuments {
                tab_id,
                profile_id,
                generation,
                mutation_generation,
                namespace,
                documents,
            } => self.mutate_mongo_insert(
                tab_id,
                profile_id,
                generation,
                mutation_generation,
                namespace,
                documents,
            ),
            Command::DeleteMongoDocument {
                tab_id,
                profile_id,
                generation,
                mutation_generation,
                namespace,
                id,
                expected,
            } => self.mutate_mongo_delete(
                tab_id,
                profile_id,
                generation,
                mutation_generation,
                namespace,
                id,
                expected,
            ),
            Command::ScanRedisKeys(request) => self.scan_redis_keys(request),
            Command::DeleteRedisKey {
                tab_id,
                connection: request_connection,
                key,
            } => self.delete_redis_key(tab_id, request_connection, key),
            Command::DeleteRedisPrefix {
                tab_id,
                connection,
                target,
                prefix,
            } => self.delete_redis_prefix(tab_id, connection, target, prefix),
            Command::DeleteRedisKeys {
                tab_id,
                connection,
                target,
                keys,
            } => self.delete_redis_keys(tab_id, connection, target, keys),
            Command::LoadRedisPreview {
                tab_id,
                generation,
                preview_generation,
                key,
            } => self.load_redis_preview(tab_id, generation, preview_generation, key),
            Command::LoadRedisValuePage {
                tab_id,
                connection: request_connection,
                preview_generation,
                request,
            } => {
                self.load_redis_value_page(tab_id, request_connection, preview_generation, request)
            }
            Command::LoadRedisValuePreview {
                tab_id,
                connection: request_connection,
                preview_generation,
                key,
            } => self.load_redis_value_preview(tab_id, request_connection, preview_generation, key),
            Command::FormatLargeRedisValuePage {
                tab_id,
                connection,
                preview_generation,
                format,
                page,
            } => self.format_large_redis_value_page(
                tab_id,
                connection,
                preview_generation,
                format,
                page,
            ),
            Command::PlanRedisMutation {
                request,
                operation,
                ttl,
                baseline,
            } => self.plan_redis_mutation(request, operation, ttl, baseline),
            Command::ExecuteRedisMutation(plan) => self.execute_redis_mutation(plan),
            Command::ResolveCatalogRelation {
                connection,
                catalog_epoch,
                request_id,
                relation,
                scope,
            } => self.resolve_catalog_relation(
                connection,
                catalog_epoch,
                request_id,
                relation,
                scope,
            ),
            Command::ReconcileCatalogRelation {
                connection,
                old_relation,
                new_relation,
            } => self.reconcile_catalog_relation(connection, old_relation, new_relation),
            Command::LoadCatalogObjectDefinition(request) => {
                self.load_catalog_object_definition(request)
            }
            Command::LoadCatalogOwnerContext(request) => self.load_catalog_owner_context(request),
            Command::SearchCatalog { owner, request } => self.search_catalog(owner, request),
            Command::CancelCatalogSearch {
                owner,
                session_id,
                generation,
            } => {
                let key = (owner, session_id);
                if self
                    .catalog_search_tasks
                    .get(&key)
                    .is_some_and(|(_, current_generation, _)| *current_generation == generation)
                    && let Some((_, _, task)) = self.catalog_search_tasks.remove(&key)
                {
                    task.abort();
                }
            }
            Command::PlanCatalogDrop(request) => self.plan_catalog_drop(request),
            Command::PlanPrincipalDrop(request) => self.plan_principal_drop(request),
            Command::PlanPrincipalMutation(request) => self.plan_principal_mutation(request),
            Command::ExecutePrincipalMutation(plan) => self.execute_principal_mutation(plan),
            Command::ExecutePrincipalDrop(plan) => self.execute_principal_drop(plan),
            Command::ExecuteCatalogDrop(plan) => self.execute_catalog_drop(plan),
            Command::PlanCatalogMutation {
                request,
                draft,
                baseline,
            } => self.plan_catalog_mutation(request, draft, baseline),
            Command::ExecuteCatalogMutation(plan) => self.execute_catalog_mutation(plan),
            Command::LoadRelationPreview(request) | Command::LoadRelationDdl(request) => {
                self.load_relation(request)
            }
            Command::CancelRelationRequest(request) => {
                if let Some(task) = self.relation_tasks.remove(&request) {
                    task.abort();
                }
            }
            Command::LoadPrincipals(request) => self.load_principals(request),
            Command::LoadPrincipalDdl(request) => self.load_principal_ddl(request),
            Command::LoadPrincipalDetails(request) => self.load_principal_details(request),
            Command::CancelPrincipalDdl(request) => {
                if let Some(task) = self.principal_tasks.remove(&request) {
                    task.abort();
                }
            }
            Command::RunQuery {
                connection,
                target,
                tab_id,
                generation,
                console_id,
                sql,
            } => self.run_query(connection, target, tab_id, generation, console_id, sql),
            Command::LoadSqlHistory {
                overlay_id,
                generation,
                request,
            } => self.load_sql_history(overlay_id, generation, request),
            Command::LoadDashboardMetrics {
                tab_id,
                tab_generation,
                connection,
            } => self.load_dashboard_metrics(tab_id, tab_generation, connection),
            Command::LoadDashboardMetadata {
                tab_id,
                tab_generation,
                connection,
            } => self.load_dashboard_metadata(tab_id, tab_generation, connection),
            Command::LoadDashboardProcesses {
                tab_id,
                tab_generation,
                connection,
            } => self.load_dashboard_processes(tab_id, tab_generation, connection),
            Command::CancelDashboardTasks {
                tab_id,
                tab_generation,
            } => {
                let key = (tab_id, tab_generation);
                if let Some(task) = self.dashboard_metric_tasks.remove(&key) {
                    task.abort();
                }
                if let Some(task) = self.dashboard_metadata_tasks.remove(&key) {
                    task.abort();
                }
                if let Some(task) = self.dashboard_process_tasks.remove(&key) {
                    task.abort();
                }
            }
            Command::RunQueryPage {
                connection,
                target,
                tab_id,
                generation,
                console_id,
                source_sql,
                dialect,
                page,
            } => self.run_query_page(
                connection, target, tab_id, generation, console_id, source_sql, dialect, page,
            ),
            Command::RunDerivedQuery {
                connection,
                target,
                tab_id,
                console_id,
                source_generation,
                derived_generation,
                sql,
            } => self.run_derived_query(
                connection,
                target,
                tab_id,
                console_id,
                source_generation,
                derived_generation,
                sql,
            ),
            Command::RunDerivedQueryPage {
                connection,
                target,
                tab_id,
                console_id,
                source_generation,
                derived_generation,
                source_sql,
                where_clause,
                order_by_clause,
                dialect,
                page,
            } => self.run_derived_query_page(
                connection,
                target,
                tab_id,
                console_id,
                source_generation,
                derived_generation,
                source_sql,
                where_clause,
                order_by_clause,
                dialect,
                page,
            ),
            Command::ManualBegin {
                connection,
                target,
                tab_id,
                console_id,
                query_generation,
                transaction_generation,
            } => self.manual_begin(
                connection,
                target,
                tab_id,
                console_id,
                query_generation,
                transaction_generation,
            ),
            Command::ManualExecute {
                connection,
                target,
                tab_id,
                console_id,
                query_generation,
                transaction_generation,
                sql,
            } => self.manual_execute(
                connection,
                target,
                tab_id,
                console_id,
                query_generation,
                transaction_generation,
                sql,
            ),
            Command::ManualExecutePage {
                connection,
                target,
                tab_id,
                console_id,
                query_generation,
                transaction_generation,
                source_sql,
                dialect,
                count_sql,
                page,
            } => self.manual_execute_page(
                connection,
                target,
                tab_id,
                console_id,
                query_generation,
                transaction_generation,
                source_sql,
                dialect,
                count_sql,
                page,
            ),
            Command::ManualCommit {
                connection,
                tab_id,
                query_generation,
                transaction_generation,
            } => self.manual_commit(connection, tab_id, query_generation, transaction_generation),
            Command::ManualRollback {
                connection,
                tab_id,
                query_generation,
                transaction_generation,
            } => self.manual_rollback(connection, tab_id, query_generation, transaction_generation),
            Command::RelationMutation { request } => self.relation_mutation(request),
            Command::RelationCommit {
                tab_id,
                generation,
                connection,
            } => self.relation_transaction_end(tab_id, generation, connection, true),
            Command::RelationRollback {
                tab_id,
                generation,
                connection,
            } => self.relation_transaction_end(tab_id, generation, connection, false),
            Command::CancelQuery { tab_id, generation } => {
                self.cancelled_queries
                    .lock()
                    .expect("cancelled query registry poisoned")
                    .insert((tab_id, generation));
                let operation = self
                    .duckdb_query_interrupts
                    .lock()
                    .expect("DuckDB operation registry poisoned")
                    .remove(&(tab_id, generation));
                let is_duckdb = operation.is_some()
                    || self
                        .duckdb_query_generations
                        .lock()
                        .expect("DuckDB query registry poisoned")
                        .contains(&(tab_id, generation));
                if let Some((_, operation)) = operation {
                    operation.cancel();
                }
                let is_bigquery = if let Some((_, cancel)) = self
                    .bigquery_cancellations
                    .lock()
                    .expect("BigQuery cancellation registry poisoned")
                    .get(&(tab_id, generation))
                {
                    cancel.cancel();
                    true
                } else {
                    false
                };
                if !is_duckdb
                    && !is_bigquery
                    && let Some(task) = self.query_tasks.remove(&(tab_id, generation))
                {
                    task.abort();
                }
                if let Some(execution_id) = self.history_executions.remove(&(tab_id, generation))
                    && let Some(recorder) = self.history_recorder.clone()
                {
                    tokio::spawn(async move {
                        let _ = recorder
                            .finish_with_certainty(
                                execution_id,
                                crate::model::sql_history::HistoryExecutionStatus::Cancelled,
                                crate::model::sql_history::HistoryResultCertainty::Unknown,
                                None,
                                None,
                                None,
                            )
                            .await;
                    });
                }
            }
            Command::ReleaseDuckDbConsole {
                connection,
                console_id,
            } => {
                let manual_key = self.manual_transactions.iter().find_map(|(tab_id, entry)| {
                    (entry.console_id == console_id && entry.connection == connection)
                        .then_some(*tab_id)
                });
                if let Some(entry) =
                    manual_key.and_then(|tab_id| self.manual_transactions.remove(&tab_id))
                {
                    let operation_keys = self
                        .duckdb_query_generations
                        .lock()
                        .expect("DuckDB query registry poisoned")
                        .iter()
                        .copied()
                        .filter(|(tab, _)| *tab == console_id)
                        .collect::<Vec<_>>();
                    for key in operation_keys {
                        if let Some((_, operation)) = self
                            .duckdb_query_interrupts
                            .lock()
                            .expect("DuckDB operation registry poisoned")
                            .remove(&key)
                        {
                            operation.cancel();
                        }
                    }
                    let sessions = Arc::clone(&self.duckdb_sessions);
                    self.background_tasks.push(tokio::spawn(async move {
                        shutdown_transaction_entry(entry).await;
                        let databases = sessions
                            .lock()
                            .await
                            .remove_console_if_idle(connection, console_id);
                        for database in databases {
                            database.close().await;
                        }
                    }));
                    return;
                }
                let operation_keys = self
                    .duckdb_query_generations
                    .lock()
                    .expect("DuckDB query registry poisoned")
                    .iter()
                    .copied()
                    .filter(|(tab, _)| *tab == console_id)
                    .collect::<Vec<_>>();
                for key in operation_keys {
                    if let Some((_, operation)) = self
                        .duckdb_query_interrupts
                        .lock()
                        .expect("DuckDB operation registry poisoned")
                        .remove(&key)
                    {
                        operation.cancel();
                    }
                }
                let sessions = Arc::clone(&self.duckdb_sessions);
                self.background_tasks.push(tokio::spawn(async move {
                    let databases = sessions
                        .lock()
                        .await
                        .remove_console_if_idle(connection, console_id);
                    for database in databases {
                        database.close().await;
                    }
                }));
            }
            Command::CancelManual {
                tab_id,
                transaction_generation,
                ..
            } => {
                if let Some(entry) = self.manual_transactions.get_mut(&tab_id)
                    && entry.transaction_generation == transaction_generation
                    && let Some(cancel) = entry.cancellation_sender.take()
                {
                    let _ = cancel.send(());
                }
            }
            Command::ScheduleCompletion(key) => {
                if let Some(task) = self.completion_tasks.remove(&key.console_id) {
                    task.abort();
                }
                let console_id = key.console_id;
                let sender = self.event_sender.clone();
                let task = tokio::spawn(async move {
                    sleep(Duration::from_millis(120)).await;
                    let _ = sender.send(Action::CompletionDue(key));
                });
                self.completion_tasks.insert(console_id, task);
            }
            Command::ScheduleDiagnostics(key) => {
                let console_id = key.console_id;
                if let Some(task) = self.diagnostic_tasks.remove(&key.console_id) {
                    task.abort();
                }
                let sender = self.event_sender.clone();
                let task = tokio::spawn(async move {
                    sleep(Duration::from_millis(300)).await;
                    let _ = sender.send(Action::DiagnosticDue(key));
                });
                self.diagnostic_tasks.insert(console_id, task);
            }
            Command::AnalyzeDiagnostics {
                key,
                text,
                context,
                catalog,
            } => {
                let sender = self.event_sender.clone();
                tokio::spawn(async move {
                    let diagnostics = tokio::task::spawn_blocking(move || {
                        let syntax = crate::sql::diagnose_sql(&text, context.dialect);
                        if !syntax.is_empty() {
                            return (syntax, Vec::new());
                        }
                        let analysis = crate::sql::analyze_semantics(&text, &context, &catalog);
                        (analysis.diagnostics, analysis.dependencies)
                    })
                    .await
                    .unwrap_or_default();
                    let _ = sender.send(Action::DiagnosticsReady {
                        key,
                        diagnostics: diagnostics.0,
                        dependencies: diagnostics.1,
                    });
                });
            }
            Command::CheckForUpdate {
                request_id,
                automatic,
            } => {
                if self
                    .update_check_task
                    .as_ref()
                    .is_some_and(|task| !task.is_finished())
                {
                    return;
                }
                let sender = self.event_sender.clone();
                self.update_check_task = Some(tokio::spawn(async move {
                    match crate::update::inspect_current_installation(None, false).await {
                        Ok(inspection) => {
                            let _ = sender.send(Action::UpdateCheckCompleted {
                                request_id,
                                inspection,
                            });
                        }
                        Err(error) => {
                            let _ = sender.send(Action::UpdateCheckFailed {
                                request_id,
                                automatic,
                                message: format!("{error:#}"),
                            });
                        }
                    }
                }));
            }
            Command::InstallUpdate {
                request_id,
                channel,
            } => {
                if self
                    .update_install_task
                    .as_ref()
                    .is_some_and(|task| !task.is_finished())
                {
                    return;
                }
                let sender = self.event_sender.clone();
                self.update_install_task = Some(tokio::spawn(async move {
                    let progress_sender = sender.clone();
                    match crate::update::install_current_native_with_progress(
                        Some(channel),
                        false,
                        move |progress| {
                            let _ = progress_sender.send(Action::UpdateInstallProgress {
                                request_id,
                                progress,
                            });
                        },
                    )
                    .await
                    {
                        Ok(inspection) => {
                            let _ = sender.send(Action::UpdateInstalled {
                                request_id,
                                inspection,
                            });
                        }
                        Err(error) => {
                            let _ = sender.send(Action::UpdateInstallFailed {
                                request_id,
                                message: format!("{error:#}"),
                            });
                        }
                    }
                }));
            }
            Command::ScheduleUpdateCheck { delay_ms } => {
                if self
                    .update_startup_task
                    .as_ref()
                    .is_some_and(|task| !task.is_finished())
                {
                    return;
                }
                let sender = self.event_sender.clone();
                self.update_startup_task = Some(tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    let _ = sender.send(Action::StartUpdateCheck { automatic: true });
                }));
            }
            Command::PersistWorkspace {
                revision,
                snapshot,
                mongo,
            } => {
                if let Some(queue) = self.workspace_save.as_mut() {
                    queue.offer(revision, snapshot, mongo);
                    queue.poll(self.event_sender.clone());
                }
            }
            Command::CloseMongoConsoleDocument(id) | Command::DeleteMongoConsoleDocument(id) => {
                if let Some(store) = self.mongo_workspace_store.clone().or_else(|| {
                    self.workspace_store
                        .as_ref()
                        .map(WorkspaceStore::mongodb_store)
                }) {
                    let delete = matches!(command, Command::DeleteMongoConsoleDocument(_));
                    let sender = self.event_sender.clone();
                    self.background_tasks.push(tokio::spawn(async move {
                        let result = tokio::task::spawn_blocking(move || {
                            if delete {
                                store.delete_console(id)
                            } else {
                                store.mark_closed(id)
                            }
                        })
                        .await;
                        if let Err(error) = result
                            .map_err(|error| error.to_string())
                            .and_then(|result| result.map_err(|error| error.to_string()))
                        {
                            let operation = if delete { "delete" } else { "close" };
                            let _ = sender.send(Action::WorkspaceSaveWarning(format!(
                                "Could not {operation} Mongo draft {id}: {error}"
                            )));
                        }
                    }));
                }
            }
            Command::FlushWorkspace { revision } => {
                if let Some(queue) = self.workspace_save.as_mut() {
                    queue.flush(revision, self.event_sender.clone());
                }
            }
            Command::ContinueWorkspaceSave => {
                if let Some(queue) = self.workspace_save.as_mut() {
                    queue.poll(self.event_sender.clone());
                }
            }
            Command::CompleteWorkspaceSave {
                revision,
                succeeded,
            } => {
                if let Some(queue) = self.workspace_save.as_mut() {
                    queue.complete(revision, succeeded, self.event_sender.clone());
                }
            }
            Command::RetryWorkspaceSave => {
                if let Some(queue) = self.workspace_save.as_mut() {
                    queue.retry(self.event_sender.clone());
                }
            }
            Command::DeleteSqlFile(id) => {
                if let Some(store) = self.workspace_store.clone() {
                    let sender = self.event_sender.clone();
                    self.background_tasks.push(tokio::spawn(async move {
                        let result = tokio::task::spawn_blocking(move || {
                            let _lock = store.wait_for_lock()?;
                            if store.load()?.is_some_and(|snapshot| {
                                snapshot.sql.iter().any(|(found, _)| *found == id)
                            }) {
                                return Ok(());
                            }
                            store.delete_sql_file(id)
                        })
                        .await;
                        if let Err(error) = result
                            .map_err(|error| error.to_string())
                            .and_then(|result| result.map_err(|error| error.to_string()))
                        {
                            let _ = sender.send(Action::WorkspaceSaveWarning(format!(
                                "Could not remove SQL draft {id}: {error}"
                            )));
                        }
                    }));
                }
            }
            Command::WriteClipboard(payload) => {
                match self.clipboard.backend {
                    crate::config::ClipboardBackend::Off => {
                        let _ = self.event_sender.send(Action::ClipboardWriteFailed {
                            message: "Clipboard is disabled by configuration".to_owned(),
                        });
                        return;
                    }
                    crate::config::ClipboardBackend::Osc52 => {
                        let _ = self.event_sender.send(Action::Osc52Clipboard { payload });
                        return;
                    }
                    crate::config::ClipboardBackend::System => {}
                }
                let sender = self.event_sender.clone();
                task::spawn_blocking(move || {
                    let description = payload.description.clone();
                    let result = arboard::Clipboard::new()
                        .and_then(|mut clipboard| clipboard.set_text(payload.text));
                    let action = match result {
                        Ok(()) => Action::ClipboardWritten { description },
                        Err(_) => Action::ClipboardWriteFailed {
                            message: clipboard_write_failure_message(),
                        },
                    };
                    let _ = sender.send(action);
                });
            }
            Command::Quit => {}
        }
    }

    fn begin_profile_test(&mut self) -> CancellationToken {
        self.profile_test_cancellation.cancel();
        let cancellation = CancellationToken::new();
        self.profile_test_cancellation = cancellation.clone();
        cancellation
    }

    fn begin_profile_discovery(&mut self) -> CancellationToken {
        self.profile_discovery_cancellation.cancel();
        let cancellation = CancellationToken::new();
        self.profile_discovery_cancellation = cancellation.clone();
        cancellation
    }

    fn test_profile(
        &mut self,
        request_id: u64,
        submission: ProfileSubmission,
        cancellation: CancellationToken,
    ) {
        let registry = Arc::clone(&self.registry);
        let secret_store = Arc::clone(&self.secret_store);
        let local_credential_store = self.local_credential_store.clone();
        let connector = self.connector.clone();
        let sender = self.event_sender.clone();
        self.background_tasks.push(tokio::spawn(async move {
            let action = tokio::select! {
                _ = cancellation.cancelled() => None,
                action = async {
                    let ProfileSubmission {
                        profile,
                        credential,
                        discovery_fingerprint,
                    } = submission;
                    let password = match resolve_submission_password(
                        &registry,
                        &secret_store,
                        &local_credential_store,
                        &profile,
                        credential,
                    )
                    .await
                    {
                        Ok(password) => password,
                        Err(message) => {
                            return Some(Action::ProfileTestFailed {
                                request_id,
                                message,
                            });
                        }
                    };
                    match connector.connect(&profile, password.as_ref()).await {
                        Ok(database) => {
                            match database.probe().await {
                                Ok(server) => {
                                    let capabilities = database.catalog_capabilities();
                                    let discovery = if profile.kind.is_redis_compatible() {
                                        None
                                    } else {
                                        Some(
                                            database
                                                .discover_catalog_scope()
                                                .await
                                                .map_err(|error| {
                                                    sanitize_terminal_text(&error.to_string())
                                                }),
                                        )
                                    };
                                    database.close().await;
                                    Some(Action::ProfileTestSucceeded {
                                        request_id,
                                        fingerprint: discovery_fingerprint,
                                        server,
                                        capabilities,
                                        discovery,
                                    })
                                }
                                Err(error) => {
                                    database.close().await;
                                    Some(Action::ProfileTestFailed {
                                        request_id,
                                        message: sanitize_terminal_text(&error.to_string()),
                                    })
                                }
                            }
                        }
                        Err(error) => Some(Action::ProfileTestFailed {
                            request_id,
                            message: sanitize_terminal_text(&error.to_string()),
                        }),
                    }
                } => action,
            };
            if let Some(action) = action {
                let _ = sender.send(action);
            }
        }));
    }

    fn discover_mongo_databases(&mut self, profile_id: Uuid, generation: u64) {
        let connection = Arc::clone(&self.connection);
        let sender = self.event_sender.clone();
        self.background_tasks.push(tokio::spawn(async move {
            let database = connection
                .lock()
                .await
                .iter()
                .find(|(key, _)| {
                    key.identity.profile_id == profile_id && key.identity.generation == generation
                })
                .map(|(_, active)| active.database.clone());
            let result = match database {
                Some(DatabaseConnection::MongoDb(adapter)) => {
                    adapter
                        .list_databases_with_authority(
                            crate::db::mongodb::types::DatabaseListAuthority::AuthorizedOnly,
                        )
                        .await
                }
                _ => Err(DatabaseError::configuration(
                    "MongoDB connection is not active",
                )),
            };
            match result {
                Ok(listing) => {
                    let _ = sender.send(Action::MongoDatabasesLoaded {
                        profile_id,
                        generation,
                        listing,
                    });
                }
                Err(error) => {
                    let _ = sender.send(Action::MongoDatabasesFailed {
                        profile_id,
                        generation,
                        message: error.message,
                    });
                }
            }
        }));
    }

    fn discover_mongo_collections(
        &mut self,
        profile_id: Uuid,
        generation: u64,
        database_name: String,
    ) {
        let connection = Arc::clone(&self.connection);
        let sender = self.event_sender.clone();
        self.background_tasks.push(tokio::spawn(async move {
            let database = connection
                .lock()
                .await
                .iter()
                .find(|(key, _)| {
                    key.identity.profile_id == profile_id && key.identity.generation == generation
                })
                .map(|(_, active)| active.database.clone());
            let result = match database {
                Some(DatabaseConnection::MongoDb(adapter)) => {
                    adapter.list_collections(&database_name).await
                }
                _ => Err(DatabaseError::configuration(
                    "MongoDB connection is not active",
                )),
            };
            match result {
                Ok(collections) => {
                    let _ = sender.send(Action::MongoCollectionsLoaded {
                        profile_id,
                        generation,
                        database: database_name,
                        collections,
                    });
                }
                Err(error) => {
                    let _ = sender.send(Action::MongoCollectionsFailed {
                        profile_id,
                        generation,
                        database: database_name,
                        message: error.message,
                    });
                }
            }
        }));
    }

    fn discover_mongo_indexes(
        &mut self,
        profile_id: Uuid,
        generation: u64,
        namespace: crate::db::mongodb::types::MongoNamespace,
    ) {
        let connection = Arc::clone(&self.connection);
        let sender = self.event_sender.clone();
        self.background_tasks.push(tokio::spawn(async move {
            let database = connection
                .lock()
                .await
                .iter()
                .find(|(key, _)| {
                    key.identity.profile_id == profile_id && key.identity.generation == generation
                })
                .map(|(_, active)| active.database.clone());
            let result = match database {
                Some(DatabaseConnection::MongoDb(adapter)) => {
                    adapter.list_indexes(&namespace).await
                }
                _ => Err(DatabaseError::configuration(
                    "MongoDB connection is not active",
                )),
            };
            match result {
                Ok(indexes) => {
                    let _ = sender.send(Action::MongoIndexesLoaded {
                        profile_id,
                        generation,
                        namespace,
                        indexes,
                    });
                }
                Err(error) => {
                    let _ = sender.send(Action::MongoIndexesFailed {
                        profile_id,
                        generation,
                        namespace,
                        message: error.message,
                    });
                }
            }
        }));
    }

    fn load_mongo_page(
        &mut self,
        tab_id: Uuid,
        profile_id: Uuid,
        generation: u64,
        connection_generation: u64,
        spec: crate::db::mongodb::types::FindSpec,
    ) {
        let connection = Arc::clone(&self.connection);
        let sender = self.event_sender.clone();
        self.background_tasks.push(tokio::spawn(async move {
            let database = connection
                .lock()
                .await
                .iter()
                .find(|(key, _)| {
                    key.identity.profile_id == profile_id
                        && key.identity.generation == connection_generation
                })
                .map(|(_, active)| active.database.clone());
            let result = match database {
                Some(DatabaseConnection::MongoDb(adapter)) => adapter.find_page(&spec).await,
                _ => Err(DatabaseError::configuration(
                    "MongoDB connection is not active",
                )),
            };
            match result {
                Ok(page) => {
                    let _ = sender.send(Action::MongoPageLoaded {
                        tab_id,
                        profile_id,
                        generation,
                        connection_generation,
                        page,
                    });
                }
                Err(error) => {
                    let _ = sender.send(Action::MongoPageFailed {
                        tab_id,
                        generation,
                        message: error.message,
                    });
                }
            }
        }));
    }

    /// Replaces the one document a MongoDB relation tab is editing, bounded to
    /// its original `_id` value.
    ///
    /// The result carries the tab generation the save was planned under, so the
    /// reducer can drop a result that belongs to a page or connection that has
    /// already been replaced.
    #[allow(clippy::too_many_arguments)]
    fn replace_mongo_relation_document(
        &mut self,
        tab_id: Uuid,
        tab_generation: u64,
        connection: ConnectionIdentity,
        namespace: crate::db::mongodb::types::MongoNamespace,
        id: mongodb::bson::Bson,
        expected: mongodb::bson::Document,
        replacement: mongodb::bson::Document,
    ) {
        let active = Arc::clone(&self.connection);
        let sender = self.event_sender.clone();
        self.background_tasks.push(tokio::spawn(async move {
            let database = active_database(active, connection).await;
            let result = match database {
                Some(DatabaseConnection::MongoDb(adapter)) => {
                    adapter
                        .compare_and_replace_document_detailed(
                            &namespace,
                            id.clone(),
                            &expected,
                            replacement,
                        )
                        .await
                }
                _ => Err(DatabaseError::configuration(
                    "MongoDB connection is not active",
                )),
            };
            let action = match result {
                Ok(outcome) => match relation_replace_outcome_message(&outcome) {
                    None => Action::MongoRelationDocumentReplaced {
                        tab_id,
                        tab_generation,
                        id,
                    },
                    Some(message) => Action::MongoRelationDocumentReplaceFailed {
                        tab_id,
                        tab_generation,
                        id,
                        message: message.to_owned(),
                    },
                },
                Err(error) => Action::MongoRelationDocumentReplaceFailed {
                    tab_id,
                    tab_generation,
                    id,
                    message: error.message,
                },
            };
            let _ = sender.send(action);
        }));
    }

    /// Deletes every document a MongoDB relation tab marked for deletion, in
    /// one bounded bulk write.
    ///
    /// The ids are the `_id` values the marked grid rows were loaded with, and
    /// the result carries the tab generation the commit was planned under, so
    /// the reducer can drop a result that belongs to a page or connection that
    /// has already been replaced.
    fn delete_mongo_relation_documents(
        &mut self,
        tab_id: Uuid,
        tab_generation: u64,
        request_id: Uuid,
        connection: ConnectionIdentity,
        namespace: crate::db::mongodb::types::MongoNamespace,
        documents: Vec<mongodb::bson::Document>,
    ) {
        let active = Arc::clone(&self.connection);
        let registry = Arc::clone(&self.registry);
        let sender = self.event_sender.clone();
        let ids = documents
            .iter()
            .filter_map(|document| document.get("_id").cloned())
            .collect();
        self.background_tasks.push(tokio::spawn(async move {
            let result = async {
                let profile = registry
                    .lock()
                    .await
                    .profiles
                    .get(&connection.profile_id)
                    .cloned()
                    .ok_or_else(|| {
                        DatabaseError::configuration("MongoDB profile no longer exists")
                    })?;
                if profile.kind != crate::profile::DatabaseKind::MongoDb {
                    return Err(DatabaseError::configuration(
                        "This relation is not a MongoDB collection",
                    ));
                }
                if profile.read_only {
                    return Err(DatabaseError::configuration(
                        crate::model::relation_edit::MONGODB_READ_ONLY_MESSAGE,
                    ));
                }
                match active_database(active, connection).await {
                    Some(DatabaseConnection::MongoDb(adapter)) => {
                        adapter
                            .delete_documents_detailed(&namespace, documents)
                            .await
                    }
                    _ => Err(DatabaseError::configuration(
                        "MongoDB connection is not active",
                    )),
                }
            }
            .await;
            let action = match result {
                Ok(outcome) => {
                    match crate::db::mongodb::mutation::delete_outcome_message(&outcome) {
                        None => Action::MongoRelationDocumentDeleted {
                            tab_id,
                            tab_generation,
                            request_id,
                            ids,
                        },
                        Some(message) => Action::MongoRelationDocumentDeleteFailed {
                            tab_id,
                            tab_generation,
                            request_id,
                            ids,
                            message: message.to_owned(),
                        },
                    }
                }
                Err(error) => Action::MongoRelationDocumentDeleteFailed {
                    tab_id,
                    tab_generation,
                    request_id,
                    ids,
                    message: error.message,
                },
            };
            let _ = sender.send(action);
        }));
    }

    /// Loads one document page as a relation preview so a MongoDB collection
    /// reuses the SQL relation tab, its grid and its pagination.
    fn load_mongo_relation_preview(&mut self, request: crate::model::relation::RelationRequest) {
        let Some(namespace) = crate::db::mongodb::types::MongoNamespace::from_native_path(
            &request.relation.object_id.native_path,
        ) else {
            let _ = self.event_sender.send(Action::RelationFailed {
                request,
                message: "MongoDB relation is not addressable as a collection".to_owned(),
            });
            return;
        };
        let connection = Arc::clone(&self.connection);
        let sender = self.event_sender.clone();
        self.background_tasks.push(tokio::spawn(async move {
            let database = active_database(connection, request.connection).await;
            let result = match database {
                Some(DatabaseConnection::MongoDb(adapter)) => {
                    adapter.relation_page(&namespace, request.page).await
                }
                _ => Err(DatabaseError::configuration(
                    "MongoDB connection is not active",
                )),
            };
            match result {
                Ok(page) => {
                    // The BSON originals travel with the preview: the document
                    // modal must write the `_id` the server returned, not the
                    // text the grid renders.
                    let _ = sender.send(Action::MongoRelationPreviewLoaded {
                        request,
                        preview: Box::new(page.preview),
                        documents: page.documents,
                    });
                }
                Err(error) => {
                    let _ = sender.send(Action::RelationFailed {
                        request,
                        message: error.to_string(),
                    });
                }
            }
        }));
    }

    /// Loads the structure report of a MongoDB collection for the DDL view.
    ///
    /// MongoDB has no DDL, so the report combines the metadata the server
    /// really reports with a schema inferred from the documents the DATA grid
    /// loaded. The exact page documents travel with the command, so opening the
    /// structure view does not issue another find or infer from a newer page.
    fn load_mongo_relation_structure(
        &mut self,
        request: crate::model::relation::RelationRequest,
        documents: Option<Vec<crate::db::mongodb::types::MongoDocument>>,
    ) {
        let Some(namespace) = crate::db::mongodb::types::MongoNamespace::from_native_path(
            &request.relation.object_id.native_path,
        ) else {
            let _ = self
                .event_sender
                .send(Action::MongoRelationStructureLoaded {
                    request,
                    result: Err("MongoDB relation is not addressable as a collection".to_owned()),
                });
            return;
        };
        let connection = Arc::clone(&self.connection);
        let sender = self.event_sender.clone();
        self.background_tasks.push(tokio::spawn(async move {
            let database = active_database(connection, request.connection).await;
            let result = match database {
                Some(DatabaseConnection::MongoDb(adapter)) => {
                    match adapter.collection_structure(&namespace).await {
                        Ok(metadata) => {
                            let schema = documents
                                .as_deref()
                                .map(crate::model::mongodb_structure::infer_schema_documents);
                            Ok(Box::new(
                                crate::model::mongodb_structure::MongoStructureSnapshot {
                                    metadata,
                                    schema,
                                },
                            ))
                        }
                        Err(error) => Err(error.to_string()),
                    }
                }
                _ => Err("MongoDB connection is not active".to_owned()),
            };
            let _ = sender.send(Action::MongoRelationStructureLoaded { request, result });
        }));
    }

    fn run_mongo_console(
        &mut self,
        tab_id: Uuid,
        profile_id: Uuid,
        database: String,
        connection_generation: u64,
        generation: u64,
        command_text: String,
    ) {
        let execution_id = Uuid::new_v4();
        let started = std::time::Instant::now();
        let connection = Arc::clone(&self.connection);
        let registry = Arc::clone(&self.registry);
        let recorder = self.history_recorder.clone();
        let sender = self.event_sender.clone();
        self.background_tasks.push(tokio::spawn(async move {
            let parsed_summary =
                crate::mongodb_command::parse_command(&command_text, &database).ok();
            if let (Some(recorder), Some(parsed)) = (&recorder, &parsed_summary) {
                let _ = recorder
                    .start_mongo(crate::model::sql_history::MongoCommandHistory {
                        execution_id,
                        profile_id,
                        database: database.clone(),
                        command_name: parsed.command_name.clone(),
                        status: crate::model::sql_history::HistoryExecutionStatus::Running,
                        certainty: crate::model::sql_history::HistoryResultCertainty::Confirmed,
                        returned_documents: None,
                        elapsed_millis: None,
                        redacted: false,
                    })
                    .await;
            }
            let connections = connection.lock().await;
            let Some(adapter) = connections
                .iter()
                .find(|(key, active)| {
                    key.identity.profile_id == profile_id
                        && key.identity.generation == connection_generation
                        && active.target.database == database
                        && matches!(active.database, DatabaseConnection::MongoDb(_))
                })
                .and_then(|(_, active)| match &active.database {
                    DatabaseConnection::MongoDb(adapter) => Some(adapter.clone()),
                    _ => None,
                })
            else {
                let _ = sender.send(Action::MongoConsoleFailed {
                    tab_id,
                    generation,
                    message: "MongoDB connection is not active".into(),
                });
                return;
            };
            let parsed = match crate::mongodb_command::parse_command(&command_text, &database) {
                Ok(parsed) if parsed.risk == crate::mongodb_command::MongoCommandRisk::ReadOnly => {
                    parsed
                }
                Ok(_) => {
                    let _ = sender.send(Action::MongoConsoleFailed {
                        tab_id,
                        generation,
                        message: "Mongo console accepts read-only commands".into(),
                    });
                    if let Some(recorder) = &recorder {
                        let _ = recorder
                            .finish_mongo(
                                execution_id,
                                crate::model::sql_history::HistoryExecutionStatus::NotExecuted,
                                crate::model::sql_history::HistoryResultCertainty::Confirmed,
                                None,
                                Some(started.elapsed().as_millis()),
                            )
                            .await;
                    }
                    return;
                }
                Err(error) => {
                    let _ = sender.send(Action::MongoConsoleFailed {
                        tab_id,
                        generation,
                        message: error.to_string(),
                    });
                    if let Some(recorder) = &recorder {
                        let _ = recorder
                            .finish_mongo(
                                execution_id,
                                crate::model::sql_history::HistoryExecutionStatus::NotExecuted,
                                crate::model::sql_history::HistoryResultCertainty::Confirmed,
                                None,
                                Some(started.elapsed().as_millis()),
                            )
                            .await;
                    }
                    return;
                }
            };
            {
                let profile = registry.lock().await.profiles.get(&profile_id).cloned();
                let Some(profile) = profile else {
                    let _ = sender.send(Action::MongoConsoleFailed {
                        tab_id,
                        generation,
                        message: "MongoDB profile no longer exists".into(),
                    });
                    return;
                };
                if let Err(error) = crate::mongodb_command::authorize_command(
                    &profile,
                    &parsed,
                    crate::mongodb_command::MongoWritePolicy::Deny,
                ) {
                    let _ = sender.send(Action::MongoConsoleFailed {
                        tab_id,
                        generation,
                        message: error.to_string(),
                    });
                    return;
                }
            }
            if parsed.kind == crate::mongodb_command::MongoCommandKind::Explain {
                let inner = parsed.command.get_document("explain");
                let explain_database =
                    inner
                        .ok()
                        .and_then(|inner| inner.keys().next())
                        .filter(|name| {
                            *name == "dbStats" || *name == "serverStatus" || *name == "buildInfo"
                        });
                if explain_database.is_some() {
                    let _ = sender.send(Action::MongoConsoleFailed {
                        tab_id,
                        generation,
                        message:
                            "Explain is available for find, count, distinct, and aggregate only"
                                .into(),
                    });
                    return;
                }
            }
            if parsed.validate_supported_fields().is_err() || parsed.capability().is_err() {
                let _ = sender.send(Action::MongoConsoleFailed {
                    tab_id,
                    generation,
                    message: "unsupported Mongo read command or field".into(),
                });
                if let Some(recorder) = &recorder {
                    let _ = recorder
                        .finish_mongo(
                            execution_id,
                            crate::model::sql_history::HistoryExecutionStatus::NotExecuted,
                            crate::model::sql_history::HistoryResultCertainty::Confirmed,
                            None,
                            Some(started.elapsed().as_millis()),
                        )
                        .await;
                }
                return;
            }
            drop(connections);
            let adapter_for_read = adapter.clone();
            let parsed_for_read = parsed.clone();
            let result = crate::agent::mongodb::execute_read(
                &adapter_for_read,
                &parsed_for_read,
                500,
                4 * 1024 * 1024,
            )
            .await
            .map(|(documents_ejson, reply_ejson, count, truncated)| {
                crate::model::mongodb_console::MongoConsoleResult {
                    documents_ejson,
                    reply_ejson,
                    count,
                    truncated,
                }
            })
            .map_err(|error| error.message);
            if let Ok(result) = &result {
                let result_bytes = result
                    .documents_ejson
                    .iter()
                    .map(String::len)
                    .sum::<usize>()
                    .saturating_add(result.reply_ejson.as_ref().map_or(0, String::len));
                if result_bytes > 4 * 1024 * 1024 {
                    let _ = sender.send(Action::MongoConsoleFailed {
                        tab_id,
                        generation,
                        message: "Mongo console result exceeds its 4 MiB output budget".into(),
                    });
                    return;
                }
            }
            match result {
                Ok(result) => {
                    if let Some(recorder) = &recorder {
                        let _ = recorder
                            .finish_mongo(
                                execution_id,
                                crate::model::sql_history::HistoryExecutionStatus::Succeeded,
                                crate::model::sql_history::HistoryResultCertainty::Confirmed,
                                Some(result.count.map_or(result.documents_ejson.len(), |count| {
                                    count.min(usize::MAX as u64) as usize
                                })),
                                Some(started.elapsed().as_millis()),
                            )
                            .await;
                    }
                    let _ = sender.send(Action::MongoConsoleCompleted {
                        tab_id,
                        generation,
                        result,
                    });
                }
                Err(message) => {
                    if let Some(recorder) = &recorder {
                        let _ = recorder
                            .finish_mongo(
                                execution_id,
                                crate::model::sql_history::HistoryExecutionStatus::Failed,
                                crate::model::sql_history::HistoryResultCertainty::Confirmed,
                                None,
                                Some(started.elapsed().as_millis()),
                            )
                            .await;
                    }
                    let _ = sender.send(Action::MongoConsoleFailed {
                        tab_id,
                        generation,
                        message,
                    });
                }
            }
        }));
    }

    fn begin_mongo_transaction(
        &mut self,
        tab_id: Uuid,
        profile_id: Uuid,
        database: String,
        connection_generation: u64,
        generation: u64,
    ) {
        if let Ok(mut workers) = self.mongo_transaction_workers.lock() {
            workers.remove(&tab_id);
        }
        let connection = Arc::clone(&self.connection);
        let worker_registry = Arc::clone(&self.mongo_transaction_workers);
        let sender = self.event_sender.clone();
        let profiles = Arc::clone(&self.registry);
        self.background_tasks.push(tokio::spawn(async move {
            let profile = profiles.lock().await.profiles.get(&profile_id).cloned();
            let Some(profile) = profile else {
                let _ = sender.send(Action::MongoTransactionFailed {
                    tab_id,
                    generation,
                    message: "MongoDB profile no longer exists".into(),
                });
                return;
            };
            if !profile.catalog_scope.allows_database(&database) {
                let _ = sender.send(Action::MongoTransactionFailed {
                    tab_id,
                    generation,
                    message: "MongoDB transaction database is outside the profile scope".into(),
                });
                return;
            }
            let adapter = connection
                .lock()
                .await
                .iter()
                .find(|(key, active)| {
                    key.identity.profile_id == profile_id
                        && active.target.database == database
                        && key.identity.generation == connection_generation
                })
                .and_then(|(_, active)| match &active.database {
                    DatabaseConnection::MongoDb(adapter) => Some(adapter.clone()),
                    _ => None,
                });
            let Some(adapter) = adapter else {
                let _ = sender.send(Action::MongoTransactionFailed {
                    tab_id,
                    generation,
                    message: "MongoDB connection is not active for this console database".into(),
                });
                return;
            };
            match adapter.begin_session_transaction().await {
                Ok(transaction) => {
                    // The worker owns the session and serializes every operation through one channel.
                    let requests = crate::db::mongodb::transaction::spawn_transaction_worker(
                        transaction,
                        database,
                        tab_id,
                        generation,
                        sender.clone(),
                    );
                    if let Ok(mut workers) = worker_registry.lock() {
                        workers.insert(tab_id, (generation, requests));
                    }
                    let _ = sender.send(Action::MongoTransactionWorkerReady { tab_id, generation });
                }
                Err(error) => {
                    let _ = sender.send(Action::MongoTransactionFailed {
                        tab_id,
                        generation,
                        message: error.message,
                    });
                }
            }
        }));
    }

    fn run_mongo_transaction_command(
        &mut self,
        tab_id: Uuid,
        database: String,
        generation: u64,
        command: mongodb::bson::Document,
    ) {
        let workers = Arc::clone(&self.mongo_transaction_workers);
        let sender = self.event_sender.clone();
        self.background_tasks.push(tokio::spawn(async move {
            let worker = workers.lock().ok().and_then(|workers| {
                workers
                    .get(&tab_id)
                    .filter(|(active, _)| *active == generation)
                    .map(|(_, worker)| worker.clone())
            });
            if let Some(worker) = worker {
                if worker
                    .send(
                        crate::db::mongodb::transaction::MongoTransactionRequest::Command {
                            database,
                            command,
                        },
                    )
                    .is_err()
                {
                    let _ = sender.send(Action::MongoTransactionFailed {
                        tab_id,
                        generation,
                        message: "Mongo transaction worker stopped".into(),
                    });
                }
            } else {
                let _ = sender.send(Action::MongoTransactionFailed {
                    tab_id,
                    generation,
                    message: "Mongo transaction is no longer active".into(),
                });
            }
        }));
    }

    fn finish_mongo_transaction(&mut self, tab_id: Uuid, generation: u64, commit: bool) {
        let workers = Arc::clone(&self.mongo_transaction_workers);
        let events = self.event_sender.clone();
        self.background_tasks.push(tokio::spawn(async move {
            let worker = workers.lock().ok().and_then(|workers| {
                workers
                    .get(&tab_id)
                    .filter(|(active, _)| *active == generation)
                    .map(|(_, worker)| worker.clone())
            });
            if let Some(sender) = worker {
                let request = if commit {
                    crate::db::mongodb::transaction::MongoTransactionRequest::Commit
                } else {
                    crate::db::mongodb::transaction::MongoTransactionRequest::Abort
                };
                if sender.send(request).is_err() {
                    let _ = events.send(Action::MongoTransactionFailed {
                        tab_id,
                        generation,
                        message: "Mongo transaction worker stopped".into(),
                    });
                }
            } else {
                let _ = events.send(Action::MongoTransactionFailed {
                    tab_id,
                    generation,
                    message: "Mongo transaction is no longer active".into(),
                });
            }
        }));
    }

    fn refresh_mongo_monitor(
        &mut self,
        profile_id: Uuid,
        database: String,
        connection_generation: u64,
        generation: u64,
    ) {
        let connection = Arc::clone(&self.connection);
        let registry = Arc::clone(&self.registry);
        let sender = self.event_sender.clone();
        self.background_tasks.push(tokio::spawn(async move {
            let profile = registry.lock().await.profiles.get(&profile_id).cloned();
            let Some(profile) = profile else {
                let _ = sender.send(Action::MongoMonitorFailed {
                    profile_id,
                    generation,
                    connection_generation,
                    database,
                    message: "MongoDB profile no longer exists".into(),
                });
                return;
            };
            if !profile.catalog_scope.allows_database(&database) {
                let _ = sender.send(Action::MongoMonitorFailed {
                    profile_id,
                    generation,
                    connection_generation,
                    database,
                    message: "MongoDB database is outside the profile scope".into(),
                });
                return;
            }
            let adapter = connection
                .lock()
                .await
                .iter()
                .find(|(key, active)| {
                    key.identity.profile_id == profile_id
                        && key.identity.generation == connection_generation
                        && active.target.database == database
                })
                .and_then(|(_, active)| match &active.database {
                    DatabaseConnection::MongoDb(adapter) => Some(adapter.clone()),
                    _ => None,
                });
            let Some(adapter) = adapter else {
                let _ = sender.send(Action::MongoMonitorFailed {
                    profile_id,
                    generation,
                    connection_generation,
                    database,
                    message: "MongoDB connection is not active".into(),
                });
                return;
            };
            let snapshot =
                crate::db::mongodb::monitor::sample_adapter(&adapter, &database, None).await;
            let _ = sender.send(Action::MongoMonitorCompleted {
                profile_id,
                generation,
                connection_generation,
                database,
                snapshot,
            });
        }));
    }

    fn load_mongo_principals(
        &mut self,
        profile_id: Uuid,
        database: String,
        connection_generation: u64,
        generation: u64,
    ) {
        let connection = Arc::clone(&self.connection);
        let registry = Arc::clone(&self.registry);
        let sender = self.event_sender.clone();
        self.background_tasks.push(tokio::spawn(async move {
            let profile = registry.lock().await.profiles.get(&profile_id).cloned();
            let Some(profile) = profile else {
                let _ = sender.send(Action::MongoPrincipalsFailed {
                    profile_id,
                    generation,
                    connection_generation,
                    database,
                    message: "MongoDB profile no longer exists".into(),
                });
                return;
            };
            if !profile.catalog_scope.allows_database(&database) {
                let _ = sender.send(Action::MongoPrincipalsFailed {
                    profile_id,
                    generation,
                    connection_generation,
                    database,
                    message: "MongoDB database is outside the profile scope".into(),
                });
                return;
            }
            let adapter = connection
                .lock()
                .await
                .iter()
                .find(|(key, active)| {
                    key.identity.profile_id == profile_id
                        && key.identity.generation == connection_generation
                        && active.target.database == database
                })
                .and_then(|(_, active)| match &active.database {
                    DatabaseConnection::MongoDb(adapter) => Some(adapter.clone()),
                    _ => None,
                });
            let Some(adapter) = adapter else {
                let _ = sender.send(Action::MongoPrincipalsFailed {
                    profile_id,
                    generation,
                    connection_generation,
                    database,
                    message: "MongoDB connection is not active".into(),
                });
                return;
            };
            let users = crate::db::mongodb::principal::users_for_adapter(&adapter, &database).await;
            let roles = crate::db::mongodb::principal::roles(&adapter, &database).await;
            match (users, roles) {
                (Ok(users), Ok(roles)) => {
                    let _ = sender.send(Action::MongoPrincipalsLoaded {
                        profile_id,
                        generation,
                        connection_generation,
                        database,
                        users,
                        roles,
                    });
                }
                (users, roles) => {
                    let error = users.err().or_else(|| roles.err()).unwrap();
                    let _ = sender.send(Action::MongoPrincipalsFailed {
                        profile_id,
                        generation,
                        connection_generation,
                        database,
                        message: error.to_string(),
                    });
                }
            }
        }));
    }

    fn execute_mongo_principal_mutation(
        &mut self,
        profile_id: Uuid,
        connection_generation: u64,
        selected_database: String,
        mutation: crate::db::mongodb::principal::MongoPrincipalMutation,
    ) {
        let connection = Arc::clone(&self.connection);
        let registry = Arc::clone(&self.registry);
        let sender = self.event_sender.clone();
        self.background_tasks.push(tokio::spawn(async move {
            let mutation_database = mutation.database.clone();
            let mutation_command = mutation.command_name().unwrap_or("principal").to_owned();
            let mutation_target = mutation.target_name().unwrap_or("principal").to_owned();
            let confirmation_target = mutation.confirmation_target();
            let Some(profile) = registry.lock().await.profiles.get(&profile_id).cloned() else {
                let _ = sender.send(Action::MongoPrincipalMutationFailed {
                    profile_id,
                    connection_generation,
                    database: mutation_database.clone(),
                    command_name: mutation_command.clone(),
                    target: mutation_target.clone(),
                    confirmation_target: confirmation_target.clone(),
                    message: "MongoDB profile no longer exists".into(),
                });
                return;
            };
            if !mutation.targets_database(&selected_database) {
                let _ = sender.send(Action::MongoPrincipalMutationFailed {
                    profile_id,
                    connection_generation,
                    database: mutation_database.clone(),
                    command_name: mutation_command.clone(),
                    target: mutation_target.clone(),
                    confirmation_target: confirmation_target.clone(),
                    message:
                        "MongoDB principal database does not match the selected profile database"
                            .into(),
                });
                return;
            }
            let adapter = connection
                .lock()
                .await
                .iter()
                .find(|(key, active)| {
                    key.identity.profile_id == profile_id
                        && key.identity.generation == connection_generation
                        && active.target.database == selected_database
                })
                .and_then(|(_, active)| match &active.database {
                    DatabaseConnection::MongoDb(adapter) => Some(adapter.clone()),
                    _ => None,
                });
            let Some(adapter) = adapter else {
                let _ = sender.send(Action::MongoPrincipalMutationFailed {
                    profile_id,
                    connection_generation,
                    database: mutation_database.clone(),
                    command_name: mutation_command.clone(),
                    target: mutation_target.clone(),
                    confirmation_target: confirmation_target.clone(),
                    message: "MongoDB connection generation is no longer active".into(),
                });
                return;
            };
            if !profile.catalog_scope.allows_database(&mutation.database) {
                let _ = sender.send(Action::MongoPrincipalMutationFailed {
                    profile_id,
                    connection_generation,
                    database: mutation_database.clone(),
                    command_name: mutation_command.clone(),
                    target: mutation_target.clone(),
                    confirmation_target: confirmation_target.clone(),
                    message: "MongoDB principal target is outside the profile database scope"
                        .into(),
                });
                return;
            }
            if profile.read_only {
                let _ = sender.send(Action::MongoPrincipalMutationFailed {
                    profile_id,
                    connection_generation,
                    database: mutation_database.clone(),
                    command_name: mutation_command.clone(),
                    target: mutation_target.clone(),
                    confirmation_target: confirmation_target.clone(),
                    message: "MongoDB principal writes are disabled for this read-only profile"
                        .into(),
                });
                return;
            }
            let target = mutation.target_name().unwrap_or("principal").to_owned();
            match mutation.execute(adapter.client()).await {
                Ok(()) => {
                    let _ = sender.send(Action::MongoPrincipalMutationSucceeded {
                        profile_id,
                        connection_generation,
                        database: mutation.database.clone(),
                        command_name: mutation.command_name().unwrap_or("principal").to_owned(),
                        target,
                        confirmation_target,
                    });
                }
                Err(error) => {
                    let _ = sender.send(Action::MongoPrincipalMutationFailed {
                        profile_id,
                        connection_generation,
                        database: mutation_database.clone(),
                        command_name: mutation_command.clone(),
                        target: mutation_target.clone(),
                        confirmation_target: confirmation_target.clone(),
                        message: error.message,
                    });
                }
            }
        }));
    }

    fn run_mongo_management(
        &mut self,
        profile_id: Uuid,
        generation: u64,
        operation: crate::model::mongodb_management::MongoManagementOperation,
        draft: mongodb::bson::Document,
    ) {
        let connection = Arc::clone(&self.connection);
        let registry = Arc::clone(&self.registry);
        let sender = self.event_sender.clone();
        self.background_tasks.push(tokio::spawn(async move {
            let Some(profile) = registry.lock().await.profiles.get(&profile_id).cloned() else {
                let _ = sender.send(Action::MongoManagementFailed {
                    profile_id,
                    generation,
                    message: "MongoDB profile no longer exists".into(),
                });
                return;
            };
            if profile.read_only {
                let _ = sender.send(Action::MongoManagementFailed {
                    profile_id,
                    generation,
                    message: "MongoDB profile is read-only".into(),
                });
                return;
            }
            if let Err(error) =
                crate::db::mongodb::MongoAdapter::validate_management_request(&operation, &draft)
            {
                let _ = sender.send(Action::MongoManagementFailed {
                    profile_id,
                    generation,
                    message: error.message,
                });
                return;
            }
            if !profile.catalog_scope.allows_database(operation.database()) {
                let _ = sender.send(Action::MongoManagementFailed {
                    profile_id,
                    generation,
                    message: "MongoDB namespace is outside the profile database scope".into(),
                });
                return;
            }
            let adapter = connection
                .lock()
                .await
                .iter()
                .find(|(key, _)| {
                    key.identity.profile_id == profile_id && key.identity.generation == generation
                })
                .and_then(|(_, active)| match &active.database {
                    DatabaseConnection::MongoDb(adapter) => Some(adapter.clone()),
                    _ => None,
                });
            let Some(adapter) = adapter else {
                let _ = sender.send(Action::MongoManagementFailed {
                    profile_id,
                    generation,
                    message: "MongoDB connection generation is no longer active".into(),
                });
                return;
            };
            match adapter.manage(&operation, draft).await {
                Ok((namespace, message)) => {
                    let _ = sender.send(Action::MongoManagementCompleted {
                        profile_id,
                        generation,
                        namespace,
                        message,
                    });
                }
                Err(error) => {
                    let _ = sender.send(Action::MongoManagementFailed {
                        profile_id,
                        generation,
                        message: error.message,
                    });
                }
            }
        }));
    }

    fn mutate_mongo_insert(
        &mut self,
        tab_id: Uuid,
        profile_id: Uuid,
        generation: u64,
        mutation_generation: u64,
        namespace: crate::db::mongodb::types::MongoNamespace,
        documents: Vec<mongodb::bson::Document>,
    ) {
        let connection = Arc::clone(&self.connection);
        let sender = self.event_sender.clone();
        self.background_tasks.push(tokio::spawn(async move {
            let database = connection
                .lock()
                .await
                .iter()
                .find(|(key, _)| {
                    key.identity.profile_id == profile_id && key.identity.generation == generation
                })
                .map(|(_, active)| active.database.clone());
            let result = match database {
                Some(DatabaseConnection::MongoDb(adapter)) => adapter
                    .insert_documents_detailed(&namespace, documents)
                    .await
                    .map_err(|e| e.message),
                _ => Err("MongoDB connection is not active".to_owned()),
            };
            let action = match result {
                Ok(outcome) => Action::MongoMutationOutcome {
                    tab_id,
                    generation,
                    mutation_generation,
                    operation: crate::model::mongodb_browser::MongoMutationKind::Insert,
                    outcome,
                },
                Err(message) => Action::MongoMutationFailed {
                    tab_id,
                    generation,
                    mutation_generation: Some(mutation_generation),
                    message,
                },
            };
            let _ = sender.send(action);
        }));
    }

    #[allow(clippy::too_many_arguments)]
    fn mutate_mongo_delete(
        &mut self,
        tab_id: Uuid,
        profile_id: Uuid,
        generation: u64,
        mutation_generation: u64,
        namespace: crate::db::mongodb::types::MongoNamespace,
        id: mongodb::bson::Bson,
        expected: mongodb::bson::Document,
    ) {
        let connection = Arc::clone(&self.connection);
        let sender = self.event_sender.clone();
        self.background_tasks.push(tokio::spawn(async move {
            let database = connection
                .lock()
                .await
                .iter()
                .find(|(key, _)| {
                    key.identity.profile_id == profile_id && key.identity.generation == generation
                })
                .map(|(_, active)| active.database.clone());
            let result = match database {
                Some(DatabaseConnection::MongoDb(adapter)) => adapter
                    .delete_document_detailed(&namespace, id, &expected)
                    .await
                    .map_err(|e| e.message),
                _ => Err("MongoDB connection is not active".to_owned()),
            };
            let action = match result {
                Ok(outcome) => Action::MongoMutationOutcome {
                    tab_id,
                    generation,
                    mutation_generation,
                    operation: crate::model::mongodb_browser::MongoMutationKind::Delete,
                    outcome,
                },
                Err(message) => Action::MongoMutationFailed {
                    tab_id,
                    generation,
                    mutation_generation: Some(mutation_generation),
                    message,
                },
            };
            let _ = sender.send(action);
        }));
    }

    #[allow(clippy::too_many_arguments)]
    fn replace_mongo_document(
        &mut self,
        tab_id: Uuid,
        profile_id: Uuid,
        generation: u64,
        mutation_generation: u64,
        namespace: crate::db::mongodb::types::MongoNamespace,
        id: mongodb::bson::Bson,
        expected: mongodb::bson::Document,
        replacement: mongodb::bson::Document,
    ) {
        let connection = Arc::clone(&self.connection);
        let sender = self.event_sender.clone();
        self.background_tasks.push(tokio::spawn(async move {
            let database = connection
                .lock()
                .await
                .iter()
                .find(|(key, _)| {
                    key.identity.profile_id == profile_id && key.identity.generation == generation
                })
                .map(|(_, active)| active.database.clone());
            let result = match database {
                Some(DatabaseConnection::MongoDb(adapter)) => {
                    adapter
                        .compare_and_replace_document_detailed(
                            &namespace,
                            id,
                            &expected,
                            replacement,
                        )
                        .await
                }
                _ => Err(DatabaseError::configuration(
                    "MongoDB connection is not active",
                )),
            };
            match result {
                Ok(crate::db::mongodb::mutation::MongoMutationOutcome::Confirmed {
                    affected: 1,
                }) => {
                    let _ = sender.send(Action::MongoDocumentReplaceOutcome {
                        tab_id,
                        profile_id,
                        connection_generation: generation,
                        mutation_generation,
                        outcome: crate::db::mongodb::mutation::MongoMutationOutcome::Confirmed {
                            affected: 1,
                        },
                    });
                }
                Ok(crate::db::mongodb::mutation::MongoMutationOutcome::Confirmed {
                    affected: 0,
                }) => {
                    let _ = sender.send(Action::MongoMutationConflict {
                        tab_id,
                        generation,
                        message: "document changed since it was loaded".into(),
                    });
                }
                Ok(outcome) => {
                    let _ = sender.send(Action::MongoDocumentReplaceOutcome {
                        tab_id,
                        profile_id,
                        connection_generation: generation,
                        mutation_generation,
                        outcome,
                    });
                }
                Err(error) => {
                    let _ = sender.send(Action::MongoDocumentReplaceFailed {
                        tab_id,
                        generation,
                        mutation_generation,
                        message: error.message,
                    });
                }
            }
        }));
    }

    fn discover_redis_databases(&mut self, profile_id: Uuid, generation: u64) {
        let registry = Arc::clone(&self.registry);
        let connection = Arc::clone(&self.connection);
        let sender = self.event_sender.clone();
        self.background_tasks.push(tokio::spawn(async move {
            let profile = registry.lock().await.profiles.get(&profile_id).cloned();
            let Some(profile) = profile else {
                return;
            };
            let database = {
                let database = connection.lock().await;
                database
                    .iter()
                    .find(|(key, _)| {
                        key.identity.profile_id == profile_id
                            && key.identity.generation == generation
                    })
                    .map(|(_, active)| active.database.clone())
            };
            let Some(database) = database else {
                let _ = sender.send(Action::RedisDatabasesFailed {
                    profile_id,
                    generation,
                    message: "Redis connection is not active".to_owned(),
                });
                return;
            };
            let result = match &database {
                DatabaseConnection::Redis(adapter) => {
                    let current = profile
                        .database
                        .as_deref()
                        .and_then(|value| value.parse::<u32>().ok())
                        .unwrap_or(0);
                    timeout(
                        EXPLORER_METADATA_TIMEOUT,
                        adapter.discover_databases(current, &[current]),
                    )
                    .await
                    .map_err(|_| {
                        DatabaseError::configuration(
                            "Key-value database discovery timed out after 30 seconds",
                        )
                    })
                    .unwrap_or_else(Err)
                }
                _ => Err(DatabaseError::configuration(
                    "Key-value database discovery requires a Redis-compatible connection",
                )),
            };
            match result {
                Ok(discovery) => {
                    let _ = sender.send(Action::RedisDatabasesLoaded {
                        profile_id,
                        generation,
                        discovery,
                    });
                }
                Err(error) => {
                    let _ = sender.send(Action::RedisDatabasesFailed {
                        profile_id,
                        generation,
                        message: error.to_string(),
                    });
                }
            }
        }));
    }

    fn scan_redis_keys(&mut self, request: crate::db::redis::types::KeyScanRequest) {
        let connection = Arc::clone(&self.connection);
        let sender = self.event_sender.clone();
        self.background_tasks.push(tokio::spawn(async move {
            let database = {
                let database = connection.lock().await;
                database
                    .iter()
                    .find(|(key, _)| {
                        key.identity == request.identity.connection
                            && key.target.schema.is_none()
                            && key.target.database == request.identity.target.database.to_string()
                    })
                    .map(|(_, active)| active.database.clone())
            };
            let Some(database) = database else {
                let _ = sender.send(Action::RedisKeysFailed {
                    identity: request.identity,
                    message: "Redis connection is not active".into(),
                });
                return;
            };
            let cursor = match request.position {
                crate::db::redis::types::ScanPosition::Start => 0,
                crate::db::redis::types::ScanPosition::Continue(cursor) => cursor,
                crate::db::redis::types::ScanPosition::Complete => return,
            };
            let result = match database {
                DatabaseConnection::Redis(adapter) => {
                    adapter
                        .scan_keys(cursor, &request.pattern, request.count_hint)
                        .await
                }
                _ => Err(DatabaseError::configuration(
                    "Redis key scanning requires a Redis connection",
                )),
            };
            match result {
                Ok((cursor, keys)) => {
                    let _ = sender.send(Action::RedisKeysLoaded(
                        crate::db::redis::types::KeyScanBatch {
                            identity: request.identity,
                            keys,
                            next: crate::db::redis::types::ScanPosition::next(cursor),
                        },
                    ));
                }
                Err(error) => {
                    let _ = sender.send(Action::RedisKeysFailed {
                        identity: request.identity,
                        message: error.to_string(),
                    });
                }
            }
        }));
    }

    fn delete_redis_key(
        &mut self,
        tab_id: uuid::Uuid,
        request_connection: crate::identity::ConnectionIdentity,
        key: crate::db::redis::types::RedisKeyId,
    ) {
        let connection = Arc::clone(&self.connection);
        let sender = self.event_sender.clone();
        self.background_tasks.push(tokio::spawn(async move {
            let database = {
                let database = connection.lock().await;
                database
                    .iter()
                    .find(|(identity, active)| {
                        identity.identity == request_connection
                            && identity.target.database == key.target.database.to_string()
                            && identity.target.schema.is_none()
                            && matches!(active.database, DatabaseConnection::Redis(_))
                    })
                    .map(|(_, active)| active.database.clone())
            };
            let result = match database {
                Some(DatabaseConnection::Redis(adapter)) => adapter.delete_key(&key.key).await,
                _ => Err(DatabaseError::configuration(
                    "Redis connection is not active",
                )),
            };
            match result {
                Ok(_) => {
                    let _ = sender.send(Action::RedisKeyDeleted { tab_id, key });
                }
                Err(error) => {
                    let _ = sender.send(Action::RedisKeyDeleteFailed {
                        tab_id,
                        key,
                        message: error.to_string(),
                    });
                }
            }
        }));
    }

    fn delete_redis_prefix(
        &mut self,
        tab_id: uuid::Uuid,
        request_connection: crate::identity::ConnectionIdentity,
        target: crate::db::redis::types::RedisTarget,
        prefix: Vec<u8>,
    ) {
        let connection = Arc::clone(&self.connection);
        let sender = self.event_sender.clone();
        self.background_tasks.push(tokio::spawn(async move {
            let database = {
                let database = connection.lock().await;
                database
                    .iter()
                    .find(|(identity, active)| {
                        identity.identity == request_connection
                            && identity.target.database == target.database.to_string()
                            && identity.target.schema.is_none()
                            && matches!(active.database, DatabaseConnection::Redis(_))
                    })
                    .map(|(_, active)| active.database.clone())
            };
            let Some(DatabaseConnection::Redis(adapter)) = database else {
                return;
            };
            let mut cursor = 0;
            let mut all_keys = Vec::new();
            loop {
                let Ok((next, keys)) = adapter.scan_keys(cursor, b"*", 200).await else {
                    return;
                };
                let matches = keys
                    .into_iter()
                    .filter(|key| key.starts_with(&prefix))
                    .collect::<Vec<_>>();
                all_keys.extend(matches);
                if next == 0 {
                    let _ = sender.send(Action::RedisDeletePrepared {
                        tab_id,
                        target: crate::model::workspace::RedisDeleteTarget::Prefix {
                            target: target.clone(),
                            prefix: prefix.clone(),
                        },
                        keys: std::mem::take(&mut all_keys),
                    });
                }
                if next == 0 {
                    break;
                }
                cursor = next;
            }
        }));
    }

    fn delete_redis_keys(
        &mut self,
        tab_id: uuid::Uuid,
        request_connection: crate::identity::ConnectionIdentity,
        target: crate::db::redis::types::RedisTarget,
        keys: Vec<Vec<u8>>,
    ) {
        let connection = Arc::clone(&self.connection);
        let sender = self.event_sender.clone();
        self.background_tasks.push(tokio::spawn(async move {
            let database = connection
                .lock()
                .await
                .iter()
                .find(|(identity, active)| {
                    identity.identity == request_connection
                        && identity.target.database == target.database.to_string()
                        && matches!(active.database, DatabaseConnection::Redis(_))
                })
                .map(|(_, active)| active.database.clone());
            let Some(DatabaseConnection::Redis(adapter)) = database else {
                return;
            };
            let mut deleted = 0;
            let mut missing = 0;
            let mut failed = None;
            for batch in keys.chunks(100) {
                for key in batch {
                    match adapter.delete_key(key).await {
                        Ok(count) if count > 0 => deleted += 1,
                        Ok(_) => missing += 1,
                        Err(error) => {
                            failed = Some(error.to_string());
                            break;
                        }
                    }
                }
                if failed.is_some() {
                    break;
                }
            }
            let _ = sender.send(Action::RedisDeleteBatchCompleted {
                tab_id,
                target,
                keys,
                deleted,
                missing,
                failed,
            });
        }));
    }

    fn load_redis_preview(
        &mut self,
        tab_id: Uuid,
        generation: u64,
        preview_generation: u64,
        key: crate::db::redis::types::RedisKeyId,
    ) {
        let connection = Arc::clone(&self.connection);
        let sender = self.event_sender.clone();
        self.background_tasks.push(tokio::spawn(async move {
            let database = {
                let database = connection.lock().await;
                database
                    .iter()
                    .find(|(active_key, _)| {
                        active_key.identity.profile_id == key.target.profile_id
                            && active_key.target.database == key.target.database.to_string()
                            && active_key.target.schema.is_none()
                    })
                    .map(|(_, active)| active.database.clone())
            };
            let result = match database {
                Some(DatabaseConnection::Redis(adapter)) => adapter.preview_key(&key).await,
                Some(_) => Err(DatabaseError::configuration(
                    "Redis preview requires a Redis connection",
                )),
                None => Err(DatabaseError::configuration(
                    "Redis connection is not active",
                )),
            };
            match result {
                Ok(content) => {
                    let _ = sender.send(Action::RedisPreviewLoaded {
                        tab_id,
                        generation,
                        preview_generation,
                        key,
                        content,
                    });
                }
                Err(error) => {
                    let _ = sender.send(Action::RedisPreviewFailed {
                        tab_id,
                        generation,
                        preview_generation,
                        key,
                        message: error.to_string(),
                    });
                }
            }
        }));
    }

    fn load_redis_value_page(
        &mut self,
        tab_id: Uuid,
        request_connection: crate::identity::ConnectionIdentity,
        preview_generation: u64,
        request: crate::db::redis::read::RedisReadRequest,
    ) {
        let connection = Arc::clone(&self.connection);
        let sender = self.event_sender.clone();
        self.background_tasks.push(tokio::spawn(async move {
            let key = match &request {
                crate::db::redis::read::RedisReadRequest::StringRange { key, .. }
                | crate::db::redis::read::RedisReadRequest::HashScan { key, .. }
                | crate::db::redis::read::RedisReadRequest::ListRange { key, .. }
                | crate::db::redis::read::RedisReadRequest::SetScan { key, .. }
                | crate::db::redis::read::RedisReadRequest::SortedSetRange { key, .. }
                | crate::db::redis::read::RedisReadRequest::StreamRange { key, .. } => key,
            };
            let database = {
                let database = connection.lock().await;
                database
                    .iter()
                    .find(|(active_key, _)| {
                        active_key.identity == request_connection
                            && active_key.target.database == key.target.database.to_string()
                            && active_key.target.schema.is_none()
                    })
                    .map(|(_, active)| active.database.clone())
            };
            let result = match database {
                Some(crate::db::DatabaseConnection::Redis(adapter)) => {
                    adapter.read_value_page(&request).await
                }
                Some(_) => Err(crate::db::DatabaseError::configuration(
                    "Redis value pages require a Redis connection",
                )),
                None => Err(crate::db::DatabaseError::configuration(
                    "Redis connection is not active",
                )),
            };
            match result {
                Ok(page) => {
                    let _ = sender.send(Action::RedisValuePageLoaded {
                        tab_id,
                        connection: request_connection,
                        preview_generation,
                        page,
                    });
                }
                Err(error) => {
                    let _ = sender.send(Action::RedisValuePageFailed {
                        tab_id,
                        connection: request_connection,
                        preview_generation,
                        key: key.clone(),
                        message: error.to_string(),
                    });
                }
            }
        }));
    }

    fn load_redis_value_preview(
        &mut self,
        tab_id: Uuid,
        request_connection: crate::identity::ConnectionIdentity,
        preview_generation: u64,
        key: crate::db::redis::types::RedisKeyId,
    ) {
        let connection = Arc::clone(&self.connection);
        let sender = self.event_sender.clone();
        self.background_tasks.push(tokio::spawn(async move {
            let database = {
                let database = connection.lock().await;
                database
                    .iter()
                    .find(|(active_key, _)| {
                        active_key.identity == request_connection
                            && active_key.target.database == key.target.database.to_string()
                            && active_key.target.schema.is_none()
                    })
                    .map(|(_, active)| active.database.clone())
            };
            let result = match database {
                Some(DatabaseConnection::Redis(adapter)) => {
                    let metadata = match adapter.key_metadata(&key).await {
                        Ok(metadata) => metadata,
                        Err(error) => {
                            let _ = sender.send(Action::RedisValuePageFailed {
                                tab_id,
                                connection: request_connection,
                                preview_generation,
                                key: key.clone(),
                                message: error.to_string(),
                            });
                            return;
                        }
                    };
                    let request = match metadata.value_type {
                        crate::db::redis::read::RedisType::String => {
                            crate::db::redis::read::RedisReadRequest::StringRange {
                                key: key.clone(),
                                start: 0,
                                end: 64 * 1024 - 1,
                            }
                        }
                        crate::db::redis::read::RedisType::Hash => {
                            crate::db::redis::read::RedisReadRequest::HashScan {
                                key: key.clone(),
                                cursor: 0,
                                count: 200,
                            }
                        }
                        crate::db::redis::read::RedisType::List => {
                            crate::db::redis::read::RedisReadRequest::ListRange {
                                key: key.clone(),
                                start: 0,
                                end: 199,
                            }
                        }
                        crate::db::redis::read::RedisType::Set => {
                            crate::db::redis::read::RedisReadRequest::SetScan {
                                key: key.clone(),
                                cursor: 0,
                                count: 200,
                            }
                        }
                        crate::db::redis::read::RedisType::SortedSet => {
                            crate::db::redis::read::RedisReadRequest::SortedSetRange {
                                key: key.clone(),
                                start: 0,
                                end: 199,
                            }
                        }
                        crate::db::redis::read::RedisType::Stream => {
                            crate::db::redis::read::RedisReadRequest::StreamRange {
                                key: key.clone(),
                                start: b"-".to_vec(),
                                count: 200,
                            }
                        }
                        _ => return,
                    };
                    adapter
                        .read_value_page_with_metadata(&request, metadata)
                        .await
                }
                Some(_) => Err(DatabaseError::configuration(
                    "Redis value preview requires a Redis connection",
                )),
                None => Err(DatabaseError::configuration(
                    "Redis connection is not active",
                )),
            };
            match result {
                Ok(page) => {
                    let _ = sender.send(Action::RedisValuePageLoaded {
                        tab_id,
                        connection: request_connection,
                        preview_generation,
                        page,
                    });
                }
                Err(error) => {
                    let _ = sender.send(Action::RedisValuePageFailed {
                        tab_id,
                        connection: request_connection,
                        preview_generation,
                        key,
                        message: error.to_string(),
                    });
                }
            }
        }));
    }

    fn format_large_redis_value_page(
        &mut self,
        tab_id: Uuid,
        connection: crate::identity::ConnectionIdentity,
        preview_generation: u64,
        format: crate::value_preview::PreviewFormat,
        page: crate::db::redis::read::RedisValuePage,
    ) {
        let sender = self.event_sender.clone();
        self.background_tasks
            .push(tokio::task::spawn_blocking(move || {
                let result = crate::ui::redis_value::format_page(&page, format);
                let _ = sender.send(Action::RedisValuePageFormatted {
                    tab_id,
                    connection,
                    preview_generation,
                    format,
                    page,
                    result,
                });
            }));
    }

    fn check_secret_store_availability(&mut self) {
        let secret_store = Arc::clone(&self.secret_store);
        let sender = self.event_sender.clone();
        self.background_tasks.push(tokio::spawn(async move {
            let availability = SecretStoreAvailability::from_result(secret_store.available().await);
            let _ = sender.send(Action::SystemCredentialAvailability(availability));
        }));
    }

    fn discover_profile_catalog(
        &mut self,
        request_id: u64,
        submission: ProfileSubmission,
        cancellation: CancellationToken,
    ) {
        let registry = Arc::clone(&self.registry);
        let secret_store = Arc::clone(&self.secret_store);
        let local_credential_store = self.local_credential_store.clone();
        let connector = self.connector.clone();
        let sender = self.event_sender.clone();
        self.background_tasks.push(tokio::spawn(async move {
            let action = tokio::select! {
                _ = cancellation.cancelled() => None,
                action = async {
                    let ProfileSubmission {
                        profile,
                        credential,
                        discovery_fingerprint,
                    } = submission;
                    let password = match resolve_submission_password(
                        &registry,
                        &secret_store,
                        &local_credential_store,
                        &profile,
                        credential,
                    )
                    .await
                    {
                        Ok(password) => password,
                        Err(message) => {
                            return Some(Action::ProfileCatalogDiscoveryFailed {
                                request_id,
                                fingerprint: discovery_fingerprint,
                                message,
                            });
                        }
                    };
                    match discover_profile_catalog(&connector, &profile, password.as_ref()).await {
                        Ok((server, capabilities, discovery)) => {
                            Some(Action::ProfileCatalogDiscoverySucceeded {
                                request_id,
                                fingerprint: discovery_fingerprint,
                                server,
                                capabilities,
                                discovery,
                            })
                        }
                        Err(message) => Some(Action::ProfileCatalogDiscoveryFailed {
                            request_id,
                            fingerprint: discovery_fingerprint,
                            message,
                        }),
                    }
                } => action,
            };
            if let Some(action) = action {
                let _ = sender.send(action);
            }
        }));
    }

    fn save_profile(&mut self, request_id: u64, submission: ProfileSubmission, connect: bool) {
        let registry = Arc::clone(&self.registry);
        let mutation = Arc::clone(&self.profile_mutation);
        let profile_store = self.profile_store.clone();
        let secret_store = Arc::clone(&self.secret_store);
        let local_credential_store = self.local_credential_store.clone();
        let sender = self.event_sender.clone();
        self.profile_tasks.push(tokio::spawn(async move {
            let _mutation_guard = mutation.lock().await;
            match save_profile_transaction(
                registry,
                profile_store,
                secret_store,
                local_credential_store,
                submission,
            )
            .await
            {
                Ok(saved) => {
                    let _ = sender.send(Action::ProfileSaved {
                        request_id,
                        profile: saved.profile,
                        warning: saved.warning,
                        change: saved.change,
                        connect,
                    });
                }
                Err(message) => {
                    let _ = sender.send(Action::ProfileSaveFailed {
                        request_id,
                        message,
                    });
                }
            }
        }));
    }

    fn delete_profile(&mut self, request_id: u64, profile_id: Uuid) {
        let registry = Arc::clone(&self.registry);
        let mutation = Arc::clone(&self.profile_mutation);
        let profile_store = self.profile_store.clone();
        let secret_store = Arc::clone(&self.secret_store);
        let connection = Arc::clone(&self.connection);
        let sender = self.event_sender.clone();
        self.profile_tasks.push(tokio::spawn(async move {
            let _mutation_guard = mutation.lock().await;
            match delete_profile_transaction(
                registry,
                profile_store,
                secret_store,
                connection,
                profile_id,
            )
            .await
            {
                Ok(active_connection) => {
                    let _ = sender.send(Action::ProfileDeleted {
                        request_id,
                        profile_id,
                        active_connection,
                    });
                }
                Err(message) => {
                    let _ = sender.send(Action::ProfileDeleteFailed {
                        request_id,
                        message,
                    });
                }
            }
        }));
    }

    fn update_profile_access(
        &mut self,
        request_id: u64,
        profile_id: Uuid,
        change: ProfileAccessChange,
    ) {
        let registry = Arc::clone(&self.registry);
        let mutation = Arc::clone(&self.profile_mutation);
        let profile_store = self.profile_store.clone();
        let sender = self.event_sender.clone();
        self.profile_tasks.push(tokio::spawn(async move {
            let _mutation_guard = mutation.lock().await;
            let snapshot = registry.lock().await.clone();
            if !snapshot.profiles.contains_key(&profile_id) {
                let _ = sender.send(Action::ProfileAccessUpdateFailed {
                    request_id,
                    profile_id,
                    message: "Connection profile no longer exists".to_owned(),
                });
                return;
            };
            if !snapshot.persisted.contains(&profile_id) {
                let _ = sender.send(Action::ProfileAccessUpdateFailed {
                    request_id,
                    profile_id,
                    message: "Session connections have no saved access scope".to_owned(),
                });
                return;
            }
            let mut next = snapshot;
            let expected_collection = next.ordered_persisted_collection();
            let profile = next
                .profiles
                .get_mut(&profile_id)
                .expect("profile checked above");
            match change {
                ProfileAccessChange::MakeGlobal => {
                    profile.access = crate::profile::ProfileAccess::Global
                }
                ProfileAccessChange::MakeProjectOnly(root) => {
                    profile.access = crate::profile::ProfileAccess::Projects { roots: vec![root] };
                }
                ProfileAccessChange::AddProject(root) => {
                    if let crate::profile::ProfileAccess::Global = profile.access {
                        profile.access =
                            crate::profile::ProfileAccess::Projects { roots: Vec::new() };
                    }
                    profile.access.add_project(root);
                }
                ProfileAccessChange::RemoveProject(root) => profile.access.remove_project(&root),
            }
            let access = profile.access.clone();
            let collection = next.ordered_persisted_collection();
            if let Err(message) =
                save_profiles(profile_store, expected_collection, collection).await
            {
                let _ = sender.send(Action::ProfileAccessUpdateFailed {
                    request_id,
                    profile_id,
                    message,
                });
                return;
            }
            *registry.lock().await = next;
            let _ = sender.send(Action::ProfileAccessUpdated {
                request_id,
                profile_id,
                access,
            });
        }));
    }

    fn update_profile_organization(
        &mut self,
        request_id: u64,
        mutation: ProfileOrganizationMutation,
    ) {
        let registry = Arc::clone(&self.registry);
        let profile_mutation = Arc::clone(&self.profile_mutation);
        let store = self.profile_store.clone();
        let sender = self.event_sender.clone();
        self.profile_tasks.push(tokio::spawn(async move {
            let _guard = profile_mutation.lock().await;
            let snapshot = registry.lock().await.clone();
            let mut collection = snapshot.ordered_collection();
            let expected_persisted = snapshot.ordered_persisted_collection();
            let result = match mutation {
                ProfileOrganizationMutation::CreateGroup { id, name } => {
                    crate::model::profile_organization::create_group(&mut collection, id, name)
                        .map(|_| ())
                }
                ProfileOrganizationMutation::RenameGroup { group_id, name } => {
                    crate::model::profile_organization::rename_group(
                        &mut collection,
                        group_id,
                        name,
                    )
                }
                ProfileOrganizationMutation::DeleteGroup { group_id } => {
                    crate::model::profile_organization::delete_group(&mut collection, group_id)
                        .map(|_| ())
                }
                ProfileOrganizationMutation::AssignProfile {
                    profile_id,
                    group_id,
                } => crate::model::profile_organization::assign_profile(
                    &mut collection,
                    profile_id,
                    group_id,
                ),
                ProfileOrganizationMutation::MoveProfile {
                    profile_id,
                    sibling_ids,
                    direction,
                } => crate::model::profile_organization::move_profile(
                    &mut collection,
                    profile_id,
                    &sibling_ids,
                    direction,
                )
                .map(|_| ()),
            };
            if let Err(error) = result {
                let _ = sender.send(Action::ProfileOrganizationSaveFailed {
                    request_id,
                    message: sanitize_terminal_text(&error.to_string()),
                });
                return;
            }
            let persisted = ProfileCollection {
                groups: collection.groups.clone(),
                profiles: collection
                    .profiles
                    .iter()
                    .filter(|profile| snapshot.persisted.contains(&profile.id))
                    .cloned()
                    .collect(),
            };
            if let Err(error) = save_profiles(store, expected_persisted, persisted).await {
                let _ = sender.send(Action::ProfileOrganizationSaveFailed {
                    request_id,
                    message: error,
                });
                return;
            }
            let mut next = snapshot;
            next.groups = collection.groups.clone();
            next.order = collection
                .profiles
                .iter()
                .map(|profile| profile.id)
                .collect();
            next.profiles = collection
                .profiles
                .iter()
                .cloned()
                .map(|profile| (profile.id, profile))
                .collect();
            *registry.lock().await = next;
            let _ = sender.send(Action::ProfileOrganizationSaved {
                request_id,
                collection,
            });
        }));
    }

    fn disconnect(&mut self, expected: ConnectionIdentity) {
        for (identity, cancel) in self
            .bigquery_cancellations
            .lock()
            .expect("BigQuery cancellation registry poisoned")
            .values()
        {
            if *identity == expected {
                cancel.cancel();
            }
        }
        let operation_keys = self
            .duckdb_query_connections
            .lock()
            .expect("DuckDB query connection registry poisoned")
            .iter()
            .filter_map(|(key, identity)| (*identity == expected).then_some(*key))
            .collect::<Vec<_>>();
        for key in operation_keys {
            if let Some((_, operation)) = self
                .duckdb_query_interrupts
                .lock()
                .expect("DuckDB operation registry poisoned")
                .remove(&key)
            {
                operation.cancel();
            }
        }
        self.catalog_search_tasks
            .retain(|(owner, _), (identity, _, task)| {
                let should_abort =
                    *owner == crate::action::CatalogSearchOwner::Explorer && *identity == expected;
                if should_abort {
                    task.abort();
                    false
                } else {
                    true
                }
            });
        let connection = Arc::clone(&self.connection);
        let known_relations = Arc::clone(&self.known_relations);
        let known_relation_targets = Arc::clone(&self.known_relation_targets);
        let latest_catalog_requests = Arc::clone(&self.latest_catalog_requests);
        let duckdb_sessions = Arc::clone(&self.duckdb_sessions);
        let mutation = Arc::clone(&self.profile_mutation);
        let attempts = Arc::clone(&self.connection_attempts);
        let sender = self.event_sender.clone();
        {
            let mut attempts = attempts.lock().expect("connection attempt mutex poisoned");
            attempts.cancel_matching(expected);
        }
        let manual_transactions = self
            .manual_transactions
            .keys()
            .copied()
            .filter(|tab_id| {
                self.manual_transactions
                    .get(tab_id)
                    .is_some_and(|entry| entry.connection == expected)
            })
            .collect::<Vec<_>>();
        let mut manual_entries = Vec::new();
        for tab_id in manual_transactions {
            if let Some(entry) = self.manual_transactions.remove(&tab_id) {
                manual_entries.push(entry);
            }
        }
        let relation_transactions = self
            .relation_transactions
            .keys()
            .copied()
            .filter(|tab_id| {
                self.relation_transactions
                    .get(tab_id)
                    .is_some_and(|entry| entry.connection == expected)
            })
            .collect::<Vec<_>>();
        let mut relation_entries = Vec::new();
        for tab_id in relation_transactions {
            if let Some(entry) = self.relation_transactions.remove(&tab_id) {
                relation_entries.push(entry);
            }
        }
        self.background_tasks.push(tokio::spawn(async move {
            for entry in manual_entries {
                shutdown_transaction_entry(entry).await;
            }
            for entry in relation_entries {
                let _ = entry
                    .request_sender
                    .send(crate::db::transaction::TransactionRequest::Shutdown);
                let _ = entry.worker_handle.await;
            }
            let _mutation_guard = mutation.lock().await;
            let removed_connections = {
                let mut guard = connection.lock().await;
                let keys = guard
                    .keys()
                    .filter(|key| key.identity == expected)
                    .cloned()
                    .collect::<Vec<_>>();
                keys.into_iter()
                    .filter_map(|key| guard.remove(&key))
                    .collect::<Vec<_>>()
            };
            let duckdb_sessions_to_close = duckdb_sessions.lock().await.remove_generation(expected);
            if !removed_connections.is_empty() || !duckdb_sessions_to_close.is_empty() {
                if let Ok(mut known) = known_relations.lock() {
                    known.retain(|(identity, _)| *identity != expected);
                }
                if let Ok(mut targets) = known_relation_targets.lock() {
                    targets.retain(|(identity, _), _| *identity != expected);
                }
                if let Ok(mut latest) = latest_catalog_requests.lock() {
                    latest.retain(|(connection, _), _| *connection != expected);
                }
                for active in removed_connections {
                    if active.database.kind() != crate::profile::DatabaseKind::DuckDb {
                        active.database.close().await;
                    }
                }
            }
            for database in duckdb_sessions_to_close {
                database.close().await;
            }
            let _ = sender.send(Action::DisconnectCompleted {
                connection: expected,
            });
        }));
    }

    fn connect(
        &mut self,
        profile_id: Uuid,
        generation: u64,
        target: ExecutionTarget,
        console_id: Uuid,
    ) {
        let registry = Arc::clone(&self.registry);
        let mutation = Arc::clone(&self.profile_mutation);
        let secret_store = Arc::clone(&self.secret_store);
        let local_credential_store = self.local_credential_store.clone();
        let sender = self.event_sender.clone();
        let connection = Arc::clone(&self.connection);
        let attempts = Arc::clone(&self.connection_attempts);
        let known_relations = Arc::clone(&self.known_relations);
        let known_relation_targets = Arc::clone(&self.known_relation_targets);
        let latest_catalog_requests = Arc::clone(&self.latest_catalog_requests);
        let duckdb_sessions = Arc::clone(&self.duckdb_sessions);
        let connector = self.connector.clone();
        let expected = ConnectionIdentity {
            profile_id,
            generation,
        };
        let key = ConnectionKey::new(expected, target.clone());
        {
            let mut attempts = attempts.lock().expect("connection attempt mutex poisoned");
            if !attempts.start(key.clone()) {
                return;
            }
        }
        let cancellation = attempts
            .lock()
            .expect("connection attempt mutex poisoned")
            .cancellation(&key)
            .expect("connection attempt cancellation exists");
        self.background_tasks.push(tokio::spawn(async move {
            let finish_attempt = || {
                attempts
                    .lock()
                    .expect("connection attempt mutex poisoned")
                    .finish(&key);
            };
            let mutation_guard = mutation.lock().await;
            let profile = {
                let registry = registry.lock().await;
                registry.profiles.get(&profile_id).cloned().map(|profile| {
                    let revision = registry.revisions.get(&profile_id).copied().unwrap_or(0);
                    (profile, revision)
                })
            };
            let Some((profile, profile_revision)) = profile else {
                finish_attempt();
                let _ = sender.send(Action::ConnectionFailed {
                    profile_id,
                    generation,
                    message: "Connection profile no longer exists".to_owned(),
                });
                return;
            };
            let password = match resolve_profile_password(
                &registry,
                &secret_store,
                &local_credential_store,
                &profile,
            )
            .await
            {
                Ok(password) => password,
                Err(message) => {
                    finish_attempt();
                    let _ = sender.send(Action::CredentialsRequired {
                        profile_id,
                        generation,
                        message,
                    });
                    return;
                }
            };
            drop(mutation_guard);
            if !target.is_valid(&profile) {
                finish_attempt();
                let _ = sender.send(Action::ConnectionFailed {
                    profile_id,
                    generation,
                    message: "Execution target is invalid for this profile".to_owned(),
                });
                return;
            }
            let reusable_embedded = if profile.kind == crate::profile::DatabaseKind::Sqlite {
                connection
                    .lock()
                    .await
                    .get(&key)
                    .map(|active| active.database.clone())
            } else {
                None
            };
            let duckdb_owner = if profile.kind == crate::profile::DatabaseKind::DuckDb {
                duckdb_sessions.lock().await.root(expected)
            } else {
                None
            };
            let reused_embedded = reusable_embedded.is_some();
            let reused_duckdb_session = duckdb_sessions
                .lock()
                .await
                .has_session(expected, &target, console_id);
            let connect_timeout = connector.connect_timeout(&profile);
            let connecting = async {
                timeout(connect_timeout, async {
                    let connected = match reusable_embedded {
                        Some(database) => database,
                        None if duckdb_owner.is_some() => duckdb_owner.as_ref().unwrap().clone(),
                        None => {
                            connector
                                .connect_target(&profile, password.as_ref(), &target)
                                .await?
                        }
                    };
                    let database = if profile.kind == crate::profile::DatabaseKind::DuckDb {
                        let mut sessions = duckdb_sessions.lock().await;
                        let root = sessions.root_connected(expected, connected);
                        sessions.console_session(expected, target.clone(), console_id, root)?
                    } else {
                        connected
                    };
                    let server = match database.probe().await {
                        Ok(server) => server,
                        Err(error) => {
                            if !reused_embedded
                                && duckdb_owner.is_none()
                                && profile.kind != crate::profile::DatabaseKind::DuckDb
                            {
                                database.close().await;
                            }
                            return Err(error);
                        }
                    };
                    let mutation_capabilities = database.catalog_mutation_capabilities();
                    Ok::<_, crate::db::DatabaseError>((database, server, mutation_capabilities))
                })
                .await
                .map_err(|_| {
                    DatabaseError::configuration(format!(
                        "connection timed out after {} seconds",
                        connect_timeout.as_secs()
                    ))
                })
            };
            let candidate = tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    Err(DatabaseError::configuration("connection attempt cancelled"))
                }
                candidate = connecting => candidate,
            };
            match candidate {
                Ok(Ok((database, server, mutation_capabilities))) => {
                    let mutation_guard = mutation.lock().await;
                    if !profile_revision_is_current(&registry, &profile, profile_revision).await {
                        if profile.kind != crate::profile::DatabaseKind::DuckDb {
                            database.close().await;
                        }
                        finish_attempt();
                        return;
                    }
                    let mut active = connection.lock().await;
                    let mut candidate = Some(database);
                    let installation = {
                        let attempt_guard =
                            attempts.lock().expect("connection attempt mutex poisoned");
                        if !attempt_guard.is_current(&key) {
                            None
                        } else {
                            let replaced = active
                                .keys()
                                .find(|active_key| active_key.target == target)
                                .cloned()
                                .and_then(|active_key| {
                                    active
                                        .remove(&active_key)
                                        .map(|connection| (active_key, connection))
                                });
                            if let Some((replaced_key, _)) = &replaced {
                                if let Ok(mut known) = known_relations.lock() {
                                    known
                                        .retain(|(identity, _)| *identity != replaced_key.identity);
                                }
                                if let Ok(mut targets) = known_relation_targets.lock() {
                                    targets.retain(|(identity, _), _| {
                                        *identity != replaced_key.identity
                                    });
                                }
                                if let Ok(mut latest) = latest_catalog_requests.lock() {
                                    latest.retain(|(identity, _), _| {
                                        *identity != replaced_key.identity
                                    });
                                }
                            }
                            Some((
                                replaced,
                                active.insert(
                                    key.clone(),
                                    ActiveConnection {
                                        database: candidate
                                            .take()
                                            .expect("connection candidate exists"),
                                        target: key.target.clone(),
                                    },
                                ),
                            ))
                        }
                    };
                    drop(active);
                    let Some((replaced, previous)) = installation else {
                        let candidate = candidate.take().expect("connection candidate exists");
                        if !reused_embedded
                            && !reused_duckdb_session
                            && duckdb_owner.is_none()
                            && profile.kind != crate::profile::DatabaseKind::DuckDb
                        {
                            candidate.close().await;
                        }
                        finish_attempt();
                        return;
                    };
                    let _ = sender.send(Action::ConnectionSucceeded {
                        profile_id,
                        generation,
                        server,
                        mutation_capabilities,
                    });
                    drop(mutation_guard);
                    if let Some((replaced_key, replaced)) = replaced
                        && replaced_key.identity != expected
                        && replaced.database.kind() != crate::profile::DatabaseKind::DuckDb
                    {
                        replaced.database.close().await;
                    }
                    if let Some(previous) = previous
                        && !reused_embedded
                        && profile.kind != crate::profile::DatabaseKind::DuckDb
                    {
                        previous.database.close().await;
                    }
                }
                Ok(Err(error)) | Err(error) => {
                    let _mutation_guard = mutation.lock().await;
                    if profile_revision_is_current(&registry, &profile, profile_revision).await
                        && connection_attempt_is_current(&attempts, &key)
                    {
                        let _ = sender.send(Action::ConnectionFailed {
                            profile_id,
                            generation,
                            message: error.to_string(),
                        });
                    }
                }
            }
            finish_attempt();
        }));
    }

    fn load_catalog_page(&mut self, request: crate::db::catalog::CatalogRequest) {
        let sender = self.event_sender.clone();
        let connection = Arc::clone(&self.connection);
        let known_relations = Arc::clone(&self.known_relations);
        let known_relation_targets = Arc::clone(&self.known_relation_targets);
        let latest_catalog_requests = Arc::clone(&self.latest_catalog_requests);
        if let Ok(mut latest) = latest_catalog_requests.lock() {
            latest.insert(
                (request.key.connection, request.key.target.clone()),
                request.key.clone(),
            );
        }
        self.background_tasks.push(tokio::spawn(async move {
            let key = request.key.clone();
            let database = {
                let guard = connection.lock().await;
                guard
                    .iter()
                    .find(|(connection_key, _)| connection_key.identity == key.connection)
                    .map(|(_, active)| active.database.clone())
            };
            let Some(database) = database else {
                let _ = sender.send(Action::CatalogPageFailed {
                    key,
                    category: crate::db::ErrorCategory::Internal,
                    message: "catalog request connection is no longer active".to_owned(),
                });
                return;
            };
            match timeout(
                EXPLORER_METADATA_TIMEOUT,
                database.load_catalog_page(&request),
            )
            .await
            {
                Err(_) => {
                    let accepted = latest_catalog_requests.lock().is_ok_and(|latest| {
                        latest.get(&(request.key.connection, request.key.target.clone()))
                            == Some(&request.key)
                    });
                    let active = active_database(Arc::clone(&connection), request.key.connection)
                        .await
                        .is_some();
                    if active && accepted {
                        let _ = sender.send(Action::CatalogPageFailed {
                            key,
                            category: crate::db::ErrorCategory::Network,
                            message: "catalog request timed out after 30 seconds".to_owned(),
                        });
                    }
                }
                Ok(Ok(page)) => {
                    if let Err(error) = page.validate_for(&request) {
                        let _ = sender.send(Action::CatalogPageFailed {
                            key,
                            category: crate::db::ErrorCategory::Internal,
                            message: format!("adapter returned invalid catalog page: {error}"),
                        });
                    } else {
                        let accepted = latest_catalog_requests.lock().is_ok_and(|latest| {
                            latest.get(&(request.key.connection, request.key.target.clone()))
                                == Some(&request.key)
                        });
                        let active =
                            active_database(Arc::clone(&connection), request.key.connection)
                                .await
                                .is_some();
                        if !active || !accepted {
                            return;
                        }
                        reconcile_known_relations(
                            &known_relations,
                            &known_relation_targets,
                            &request,
                            &page,
                        );
                        let _ = sender.send(Action::CatalogPageLoaded(page));
                    }
                }
                Ok(Err(error)) => {
                    let accepted = latest_catalog_requests.lock().is_ok_and(|latest| {
                        latest.get(&(request.key.connection, request.key.target.clone()))
                            == Some(&request.key)
                    });
                    let active = active_database(Arc::clone(&connection), request.key.connection)
                        .await
                        .is_some();
                    if !active || !accepted {
                        return;
                    }
                    let _ = sender.send(Action::CatalogPageFailed {
                        key,
                        category: error.category,
                        message: error.to_string(),
                    });
                }
            }
        }));
    }

    fn resolve_catalog_relation(
        &mut self,
        connection: ConnectionIdentity,
        catalog_epoch: u64,
        request_id: u64,
        relation: crate::db::catalog::CatalogId,
        scope: crate::profile::CatalogScope,
    ) {
        let sender = self.event_sender.clone();
        let database = Arc::clone(&self.connection);
        self.background_tasks.push(tokio::spawn(async move {
            let Some(database) = active_database(Arc::clone(&database), connection).await else {
                let _ = sender.send(Action::CatalogRelationResolutionFailed {
                    connection,
                    catalog_epoch,
                    request_id,
                    relation,
                    category: crate::db::ErrorCategory::Internal,
                    message: "catalog relation request connection is no longer active".to_owned(),
                });
                return;
            };
            match database
                .resolve_relation_identity_with_scope(&relation, &scope)
                .await
            {
                Ok(entry) => {
                    let _ = sender.send(Action::CatalogRelationResolved {
                        connection,
                        catalog_epoch,
                        request_id,
                        relation,
                        entry,
                    });
                }
                Err(error) => {
                    let _ = sender.send(Action::CatalogRelationResolutionFailed {
                        connection,
                        catalog_epoch,
                        request_id,
                        relation,
                        category: error.category,
                        message: error.to_string(),
                    });
                }
            }
        }));
    }

    fn reconcile_catalog_relation(
        &self,
        connection: ConnectionIdentity,
        old_relation: crate::db::catalog::CatalogId,
        new_relation: crate::db::catalog::CatalogId,
    ) {
        reconcile_catalog_relation(
            &self.known_relations,
            &self.known_relation_targets,
            connection,
            old_relation,
            new_relation,
        );
    }

    fn load_catalog_object_definition(
        &mut self,
        request: crate::db::catalog_mutation::CatalogObjectDefinitionRequest,
    ) {
        let sender = self.event_sender.clone();
        let connection = Arc::clone(&self.connection);
        let registry = Arc::clone(&self.registry);
        let secret_store = Arc::clone(&self.secret_store);
        let local_credential_store = self.local_credential_store.clone();
        let connector = self.connector.clone();
        self.background_tasks.push(tokio::spawn(async move {
            let routed = match resolve_catalog_mutation_connection(
                Arc::clone(&connection),
                request.connection,
                crate::db::catalog_mutation::CatalogMutationTarget::Database(
                    request.target.clone(),
                ),
                connector,
                &registry,
                &secret_store,
                &local_credential_store,
            )
            .await
            {
                Ok(routed) => routed,
                Err(message) => {
                    let _ =
                        sender.send(Action::CatalogObjectDefinitionLoadFailed { request, message });
                    return;
                }
            };
            match routed
                .database
                .load_catalog_object_definition(&request)
                .await
            {
                Ok(definition) => {
                    let _ = sender.send(Action::CatalogObjectDefinitionLoaded {
                        request,
                        definition,
                    });
                }
                Err(error) => {
                    let _ = sender.send(Action::CatalogObjectDefinitionLoadFailed {
                        request,
                        message: sanitize_terminal_text(&error.to_string()),
                    });
                }
            }
            routed.close_if_owned().await;
        }));
    }

    fn load_catalog_owner_context(
        &mut self,
        request: crate::db::catalog_mutation::CatalogOwnerContextRequest,
    ) {
        let sender = self.event_sender.clone();
        let connection = Arc::clone(&self.connection);
        let registry = Arc::clone(&self.registry);
        let secret_store = Arc::clone(&self.secret_store);
        let local_credential_store = self.local_credential_store.clone();
        let connector = self.connector.clone();
        self.background_tasks.push(tokio::spawn(async move {
            let routed = match resolve_catalog_mutation_connection(
                Arc::clone(&connection),
                request.connection,
                crate::db::catalog_mutation::CatalogMutationTarget::Database(
                    request.target.clone(),
                ),
                connector,
                &registry,
                &secret_store,
                &local_credential_store,
            )
            .await
            {
                Ok(routed) => routed,
                Err(message) => {
                    let _ = sender.send(Action::CatalogOwnerContextLoadFailed { request, message });
                    return;
                }
            };
            match routed.database.load_catalog_owner_context(&request).await {
                Ok(Some(context)) => {
                    let _ = sender.send(Action::CatalogOwnerContextLoaded { request, context });
                }
                Ok(None) => {
                    let _ = sender.send(Action::CatalogOwnerContextLoadFailed {
                        request,
                        message: "owner role discovery is not supported for this connection".into(),
                    });
                }
                Err(error) => {
                    let _ = sender.send(Action::CatalogOwnerContextLoadFailed {
                        request,
                        message: sanitize_terminal_text(&error.to_string()),
                    });
                }
            }
            routed.close_if_owned().await;
        }));
    }

    fn plan_principal_drop(&mut self, request: crate::db::principal_drop::PrincipalDropRequest) {
        let sender = self.event_sender.clone();
        let connection = Arc::clone(&self.connection);
        let task_request = request.clone();
        self.background_tasks.push(tokio::spawn(async move {
            let Some(database) = active_database(connection, request.connection).await else {
                let _ = sender.send(Action::PrincipalDropPlanFailed {
                    request: task_request,
                    message: "principal drop connection is no longer active".into(),
                });
                return;
            };
            if let Err(error) = request.validate() {
                let _ = sender.send(Action::PrincipalDropPlanFailed {
                    request: task_request,
                    message: error.to_string(),
                });
                return;
            }
            match database.plan_principal_drop(request) {
                Ok(plan) => {
                    let _ = sender.send(Action::PrincipalDropPlanReady(plan));
                }
                Err(error) => {
                    let _ = sender.send(Action::PrincipalDropPlanFailed {
                        request: task_request,
                        message: error.to_string(),
                    });
                }
            }
        }));
    }

    fn plan_principal_mutation(&mut self, request: crate::db::principal::PrincipalMutationRequest) {
        let sender = self.event_sender.clone();
        let connection = Arc::clone(&self.connection);
        let task_request = request.clone();
        self.background_tasks.push(tokio::spawn(async move {
            let Some(database) = active_database(connection, request.connection).await else {
                let _ = sender.send(Action::PrincipalMutationPlanFailed {
                    request: task_request,
                    message: "principal mutation connection is no longer active".into(),
                });
                return;
            };
            match database.plan_principal_mutation(
                &request.principal,
                request.connection,
                request.database.as_deref(),
                request.mutation,
            ) {
                Ok(plan) => {
                    let _ = sender.send(Action::PrincipalMutationPlanReady(plan));
                }
                Err(error) => {
                    let _ = sender.send(Action::PrincipalMutationPlanFailed {
                        request: task_request,
                        message: error.to_string(),
                    });
                }
            }
        }));
    }

    fn execute_principal_mutation(&mut self, plan: crate::db::principal::PrincipalMutationPlan) {
        let sender = self.event_sender.clone();
        let connection = Arc::clone(&self.connection);
        let registry = Arc::clone(&self.registry);
        self.background_tasks.push(tokio::spawn(async move {
            let Some(database) = active_database(connection, plan.connection).await else {
                let _ = sender.send(Action::PrincipalMutationFailed {
                    plan,
                    message: "principal mutation connection is no longer active".into(),
                });
                return;
            };
            let read_only = registry
                .lock()
                .await
                .profiles
                .get(&plan.principal.id.profile_id)
                .is_some_and(|profile| profile.read_only);
            if read_only {
                let _ = sender.send(Action::PrincipalMutationFailed {
                    plan,
                    message: "principal mutation is unavailable on a read-only profile".into(),
                });
                return;
            }
            match database.execute(&plan.sql).await {
                Ok(_) => {
                    let _ = sender.send(Action::PrincipalMutationSucceeded { plan });
                }
                Err(error) => {
                    let _ = sender.send(Action::PrincipalMutationFailed {
                        plan,
                        message: error.to_string(),
                    });
                }
            }
        }));
    }

    fn execute_principal_drop(&mut self, plan: crate::db::principal_drop::PrincipalDropPlan) {
        let sender = self.event_sender.clone();
        let connection = Arc::clone(&self.connection);
        let registry = Arc::clone(&self.registry);
        self.background_tasks.push(tokio::spawn(async move {
            if let Err(error) = plan.request.validate() {
                let _ = sender.send(Action::PrincipalDropFailed {
                    plan,
                    message: error.to_string(),
                });
                return;
            }
            let Some(database) = active_database(connection, plan.request.connection).await else {
                let _ = sender.send(Action::PrincipalDropFailed {
                    plan,
                    message: "principal drop connection is no longer active".into(),
                });
                return;
            };
            let read_only = registry
                .lock()
                .await
                .profiles
                .get(&plan.request.connection.profile_id)
                .is_some_and(|profile| profile.read_only);
            if read_only {
                let _ = sender.send(Action::PrincipalDropFailed {
                    plan,
                    message: "principal drop is unavailable on a read-only profile".into(),
                });
                return;
            }
            match database.execute(plan.sql()).await {
                Ok(_) => {
                    let _ = sender.send(Action::PrincipalDropSucceeded { plan });
                }
                Err(error) => {
                    let _ = sender.send(Action::PrincipalDropFailed {
                        plan,
                        message: sanitize_terminal_text(&error.to_string()),
                    });
                }
            }
        }));
    }

    fn plan_catalog_drop(&mut self, request: crate::db::catalog_drop::CatalogDropRequest) {
        let key = (request.connection, request.request_id);
        if self.catalog_drop_plan_tasks.contains_key(&key) {
            return;
        }
        let sender = self.event_sender.clone();
        let connection = Arc::clone(&self.connection);
        let registry = Arc::clone(&self.registry);
        let task_request = request.clone();
        let task = tokio::spawn(async move {
            let fail = |error| {
                let _ = sender.send(Action::CatalogDropPlanFailed {
                    request: task_request.clone(),
                    error,
                });
            };
            if let Err(error) = task_request.validate() {
                fail(error);
                return;
            }
            let Some(database) =
                active_database(Arc::clone(&connection), task_request.connection).await
            else {
                fail(crate::db::catalog_drop::CatalogDropError::Unsupported {
                    kind: task_request.object.kind,
                    reason: "catalog drop connection is no longer active".to_owned(),
                });
                return;
            };
            let profile = registry
                .lock()
                .await
                .profiles
                .get(&task_request.connection.profile_id)
                .cloned();
            let Some(profile) = profile else {
                fail(crate::db::catalog_drop::CatalogDropError::Unsupported {
                    kind: task_request.object.kind,
                    reason: "catalog drop profile is no longer active".to_owned(),
                });
                return;
            };
            if profile.read_only {
                fail(crate::db::catalog_drop::CatalogDropError::Unsupported {
                    kind: task_request.object.kind,
                    reason: "catalog drop is unavailable on a read-only profile".to_owned(),
                });
                return;
            }
            let Some(entry) = task_request.entry.as_ref() else {
                fail(crate::db::catalog_drop::CatalogDropError::Unsupported {
                    kind: task_request.object.kind,
                    reason: "catalog drop request has no catalog entry".to_owned(),
                });
                return;
            };
            match database.plan_catalog_drop(task_request.clone(), entry) {
                Ok(plan) => {
                    let _ = sender.send(Action::CatalogDropPlanReady(plan));
                }
                Err(error) => fail(error),
            }
        });
        self.catalog_drop_plan_tasks.insert(key, task);
    }

    fn plan_catalog_mutation(
        &mut self,
        request: crate::db::catalog_mutation::CatalogMutationRequest,
        draft: crate::model::catalog_editor::CatalogDraft,
        baseline: Option<crate::db::catalog_mutation::CatalogObjectDefinition>,
    ) {
        let sender = self.event_sender.clone();
        let connection = Arc::clone(&self.connection);
        let task_request = request.clone();
        self.background_tasks.push(tokio::spawn(async move {
            let Some(database) = active_database(connection, request.connection).await else {
                let _ = sender.send(Action::CatalogMutationPlanFailed {
                    request: task_request,
                    message: "Active connection is no longer available".into(),
                });
                return;
            };
            match database.plan_catalog_mutation(request, draft, baseline) {
                Ok(plan) => {
                    let _ = sender.send(Action::CatalogMutationPlanReady(plan));
                }
                Err(error) => {
                    let _ = sender.send(Action::CatalogMutationPlanFailed {
                        request: task_request,
                        message: sanitize_terminal_text(&error.to_string()),
                    });
                }
            }
        }));
    }

    fn execute_catalog_mutation(&mut self, plan: crate::db::catalog_mutation::CatalogMutationPlan) {
        let key = (plan.request.connection, plan.request.request_id);
        if self.catalog_mutation_tasks.contains_key(&key) {
            return;
        }
        let sender = self.event_sender.clone();
        let connection = Arc::clone(&self.connection);
        let registry = Arc::clone(&self.registry);
        let secret_store = Arc::clone(&self.secret_store);
        let local_credential_store = self.local_credential_store.clone();
        let connector = self.connector.clone();
        let task_plan = plan.clone();
        let task = tokio::spawn(async move {
            if let Err(error) = task_plan.validate() {
                let _ = sender.send(Action::CatalogMutationFailed {
                    plan: task_plan,
                    message: error.to_string(),
                    outcome_unknown: false,
                });
                return;
            }
            let target = task_plan.execution_target.clone();
            let database = match resolve_catalog_mutation_connection(
                Arc::clone(&connection),
                task_plan.request.connection,
                target.clone(),
                connector,
                &registry,
                &secret_store,
                &local_credential_store,
            )
            .await
            {
                Ok(database) => database,
                Err(message) => {
                    let _ = sender.send(Action::CatalogMutationFailed {
                        plan: task_plan,
                        message,
                        outcome_unknown: false,
                    });
                    return;
                }
            };
            let Some(profile) = registry
                .lock()
                .await
                .profiles
                .get(&task_plan.request.connection.profile_id)
                .cloned()
            else {
                let _ = sender.send(Action::CatalogMutationFailed {
                    plan: task_plan,
                    message: "Mutation profile no longer exists".into(),
                    outcome_unknown: false,
                });
                database.close_if_owned().await;
                return;
            };
            if profile.read_only {
                let _ = sender.send(Action::CatalogMutationFailed {
                    plan: task_plan,
                    message: "Schema mutation is unavailable on a read-only profile".into(),
                    outcome_unknown: false,
                });
                database.close_if_owned().await;
                return;
            }
            if task_plan.baseline_fingerprint.is_some()
                && let Some((object, principal)) = match &task_plan.request.anchor {
                    crate::db::catalog_mutation::CatalogMutationAnchor::Catalog(object) => {
                        Some((object.clone(), None))
                    }
                    crate::db::catalog_mutation::CatalogMutationAnchor::Principal(entry) => Some((
                        crate::db::catalog::CatalogId::new(
                            entry.id.profile_id,
                            crate::db::catalog::CatalogKind::Database,
                            ["__role__", entry.name.as_str()],
                        ),
                        Some(entry.clone()),
                    )),
                    _ => None,
                }
            {
                let definition_target = if database.database.kind()
                    == crate::profile::DatabaseKind::ClickHouse
                    && matches!(
                        object.kind,
                        crate::db::catalog::CatalogKind::Table
                            | crate::db::catalog::CatalogKind::View
                    ) {
                    let database_name = object.native_path.first().cloned().unwrap_or_default();
                    crate::model::execution_target::ExecutionTarget {
                        profile_id: task_plan.request.connection.profile_id,
                        database: database_name.clone(),
                        schema: Some(database_name),
                    }
                } else {
                    target.execution_target(task_plan.request.connection.profile_id)
                };
                let request = crate::db::catalog_mutation::CatalogObjectDefinitionRequest {
                    connection: task_plan.request.connection,
                    request_id: task_plan.request.request_id,
                    catalog_epoch: task_plan.request.catalog_epoch,
                    object,
                    target: definition_target,
                    principal,
                };
                match database
                    .database
                    .load_catalog_object_definition(&request)
                    .await
                {
                    Ok(definition) if task_plan.baseline_matches_definition(&definition) => {}
                    Ok(_) => {
                        let _ = sender.send(Action::CatalogMutationFailed {
                            plan: task_plan,
                            message: "Schema changed since the plan was created".into(),
                            outcome_unknown: false,
                        });
                        database.close_if_owned().await;
                        return;
                    }
                    Err(error) => {
                        let category = match error.category {
                            crate::db::ErrorCategory::Permission => "permission denied",
                            crate::db::ErrorCategory::Authentication => "authentication failed",
                            _ => "could not verify the schema before mutation",
                        };
                        let message =
                            format!("{category}: {}", sanitize_terminal_text(&error.to_string()));
                        let _ = sender.send(Action::CatalogMutationFailed {
                            plan: task_plan,
                            message,
                            outcome_unknown: false,
                        });
                        database.close_if_owned().await;
                        return;
                    }
                }
            }
            match database.database.execute_catalog_mutation(&task_plan).await {
                Ok(outcome) => {
                    let _ = sender.send(Action::CatalogMutationSucceeded {
                        plan: task_plan,
                        outcome,
                    });
                }
                Err(error) => {
                    let outcome_unknown = catalog_mutation_outcome_unknown(
                        database.database.kind(),
                        error.category,
                        true,
                    );
                    let message = if outcome_unknown {
                        format!(
                            "ClickHouse did not confirm whether the statement was applied: {}. The catalog has been refreshed; inspect the object before retrying.",
                            sanitize_terminal_text(&error.to_string())
                        )
                    } else {
                        sanitize_terminal_text(&error.to_string())
                    };
                    let _ = sender.send(Action::CatalogMutationFailed {
                        plan: task_plan,
                        message,
                        outcome_unknown,
                    });
                }
            }
            database.close_if_owned().await;
        });
        self.catalog_mutation_tasks.insert(key, task);
    }

    fn plan_redis_mutation(
        &mut self,
        request: crate::db::redis::mutation::RedisMutationRequest,
        operation: crate::db::redis::mutation::RedisMutationOperation,
        ttl: crate::db::redis::mutation::RedisTtlMutation,
        baseline: Option<crate::db::redis::mutation::RedisKeyBaseline>,
    ) {
        let sender = self.event_sender.clone();
        let connection = Arc::clone(&self.connection);
        let task_request = request.clone();
        self.background_tasks.push(tokio::spawn(async move {
            let Some(database) = active_database(connection, request.connection).await else {
                let _ = sender.send(Action::RedisMutationPlanFailed {
                    request: task_request,
                    message: "Active Redis connection is no longer available".into(),
                });
                return;
            };
            match database.plan_redis_operation(request, operation, ttl, baseline) {
                Ok(plan) => {
                    let _ = sender.send(Action::RedisMutationPlanReady(plan));
                }
                Err(error) => {
                    let _ = sender.send(Action::RedisMutationPlanFailed {
                        request: task_request,
                        message: sanitize_terminal_text(&error.to_string()),
                    });
                }
            }
        }));
    }

    fn execute_redis_mutation(&mut self, plan: crate::db::redis::mutation::RedisMutationPlan) {
        let key = (plan.request.connection, plan.request.request_id);
        if self.redis_mutation_tasks.contains_key(&key) {
            return;
        }
        let sender = self.event_sender.clone();
        let connection = Arc::clone(&self.connection);
        let registry = Arc::clone(&self.registry);
        let task_plan = plan.clone();
        let task = tokio::spawn(async move {
            if let Err(error) = task_plan.validate() {
                let _ = sender.send(Action::RedisMutationFailed {
                    plan: task_plan,
                    message: error.to_string(),
                });
                return;
            }
            let Some(database) =
                active_database(Arc::clone(&connection), task_plan.request.connection).await
            else {
                let _ = sender.send(Action::RedisMutationFailed {
                    plan: task_plan,
                    message: "Active Redis connection is no longer available".into(),
                });
                return;
            };
            let profile = registry
                .lock()
                .await
                .profiles
                .get(&task_plan.request.connection.profile_id)
                .cloned();
            let Some(profile) = profile else {
                let _ = sender.send(Action::RedisMutationFailed {
                    plan: task_plan,
                    message: "Redis mutation profile no longer exists".into(),
                });
                return;
            };
            if profile.read_only {
                let _ = sender.send(Action::RedisMutationFailed {
                    plan: task_plan,
                    message: "Redis mutation is unavailable on a read-only profile".into(),
                });
                return;
            }
            match database.execute_redis_mutation(&task_plan).await {
                Ok(result) => {
                    let _ = sender.send(Action::RedisMutationSucceeded {
                        plan: task_plan,
                        result,
                    });
                }
                Err(error) => {
                    let _ = sender.send(Action::RedisMutationFailed {
                        plan: task_plan,
                        message: sanitize_terminal_text(&error.to_string()),
                    });
                }
            }
        });
        self.redis_mutation_tasks.insert(key, task);
    }

    fn execute_catalog_drop(&mut self, plan: crate::db::catalog_drop::CatalogDropPlan) {
        let key = (plan.request.connection, plan.request.request_id);
        if self.catalog_drop_execute_tasks.contains_key(&key) {
            return;
        }
        let sender = self.event_sender.clone();
        let connection = Arc::clone(&self.connection);
        let registry = Arc::clone(&self.registry);
        let secret_store = Arc::clone(&self.secret_store);
        let local_credential_store = self.local_credential_store.clone();
        let connector = self.connector.clone();
        let target = plan.execution_target.clone();
        if let crate::db::catalog_drop::CatalogDropExecutionTarget::MaintenanceDatabase(
            maintenance_database,
        ) = target
        {
            let task_plan = plan.clone();
            let task = tokio::spawn(async move {
                let clickhouse = registry
                    .lock()
                    .await
                    .profiles
                    .get(&task_plan.request.connection.profile_id)
                    .is_some_and(|profile| {
                        profile.kind == crate::profile::DatabaseKind::ClickHouse
                    });
                if clickhouse {
                    execute_clickhouse_database_drop(
                        task_plan,
                        maintenance_database,
                        connector.clone(),
                        registry,
                        secret_store,
                        local_credential_store,
                        sender,
                    )
                    .await;
                } else {
                    execute_catalog_drop_on_maintenance(
                        task_plan,
                        maintenance_database,
                        connector,
                        connection,
                        registry,
                        secret_store,
                        local_credential_store,
                        sender,
                    )
                    .await;
                }
            });
            self.catalog_drop_execute_tasks.insert(key, task);
            return;
        }
        let task_plan = plan.clone();
        let task = tokio::spawn(async move {
            if let Err(error) = task_plan.validate() {
                let _ = sender.send(Action::CatalogDropFailed {
                    plan: task_plan,
                    message: error.to_string(),
                });
                return;
            }
            let Some(database) =
                active_database(Arc::clone(&connection), task_plan.request.connection).await
            else {
                let _ = sender.send(Action::CatalogDropFailed {
                    plan: task_plan,
                    message: "catalog drop connection is no longer active".to_owned(),
                });
                return;
            };
            let profile = registry
                .lock()
                .await
                .profiles
                .get(&task_plan.request.connection.profile_id)
                .cloned();
            if profile.is_none() {
                let _ = sender.send(Action::CatalogDropFailed {
                    plan: task_plan,
                    message: "catalog drop profile is no longer active".to_owned(),
                });
                return;
            }
            if profile.as_ref().is_some_and(|profile| profile.read_only) {
                let _ = sender.send(Action::CatalogDropFailed {
                    plan: task_plan,
                    message: "catalog drop is unavailable on a read-only profile".to_owned(),
                });
                return;
            }
            let profile = profile.unwrap();
            let mut owned_drop_database = None;
            let result = if profile.kind == crate::profile::DatabaseKind::Postgres
                && task_plan.kind == crate::db::catalog::CatalogKind::Schema
            {
                let entry = task_plan.request.entry.as_ref();
                let database_name = entry
                    .and_then(|entry| entry.qualified_name.database.as_deref())
                    .filter(|database| !database.is_empty());
                if let Some(database_name) = database_name {
                    let target = ExecutionTarget {
                        profile_id: profile.id,
                        database: database_name.to_owned(),
                        schema: entry.and_then(|entry| entry.qualified_name.schema.clone()),
                    };
                    if !target.is_valid(&profile) {
                        Err(DatabaseError::configuration(
                            "schema drop target is invalid for this PostgreSQL profile",
                        ))
                    } else {
                        let active = connection
                            .lock()
                            .await
                            .get(&ConnectionKey::new(
                                task_plan.request.connection,
                                target.clone(),
                            ))
                            .map(|active| active.database.clone());
                        let routed = if let Some(database) = active {
                            Ok(database)
                        } else {
                            match resolve_profile_password(
                                &registry,
                                &secret_store,
                                &local_credential_store,
                                &profile,
                            )
                            .await
                            {
                                Ok(password) => connector
                                    .connect_target(&profile, password.as_ref(), &target)
                                    .await
                                    .inspect(|database| {
                                        owned_drop_database = Some(database.clone());
                                    }),
                                Err(error) => Err(DatabaseError::configuration(error)),
                            }
                        };
                        match routed {
                            Err(error) => Err(error),
                            Ok(target_database) => {
                                match target_database.execute(task_plan.sql()).await {
                                    Ok(outcome) => Ok(outcome),
                                    Err(error)
                                        if catalog_drop_requires_cascade(
                                            profile.kind,
                                            &task_plan,
                                            &error,
                                        ) =>
                                    {
                                        let cascade_plan = entry
                                            .ok_or_else(|| {
                                                DatabaseError::configuration(
                                                    "schema drop entry is missing",
                                                )
                                            })
                                            .and_then(|entry| {
                                                crate::db::postgres::PostgresAdapter::plan_catalog_drop_cascade(
                                                    task_plan.request.clone(),
                                                    entry,
                                                )
                                                .map_err(|error| {
                                                    DatabaseError::configuration(error.to_string())
                                                })
                                            });
                                        match cascade_plan {
                                            Ok(cascade_plan) => {
                                                let _ = sender.send(
                                                    Action::CatalogDropCascadeRequired {
                                                        original_plan: Box::new(task_plan),
                                                        cascade_plan: Box::new(cascade_plan),
                                                    },
                                                );
                                                if let Some(database) = owned_drop_database.take() {
                                                    database.close().await;
                                                }
                                                return;
                                            }
                                            Err(plan_error) => Err(plan_error),
                                        }
                                    }
                                    Err(error) => Err(error),
                                }
                            }
                        }
                    }
                } else {
                    Err(DatabaseError::configuration(
                        "schema drop entry has no PostgreSQL database name",
                    ))
                }
            } else if profile.kind == crate::profile::DatabaseKind::Oracle {
                Runtime::execute_oracle_catalog_drop(
                    &task_plan,
                    &profile,
                    &connector,
                    &registry,
                    &secret_store,
                    &local_credential_store,
                )
                .await
            } else {
                database.execute(task_plan.sql()).await
            };
            if let Some(database) = owned_drop_database {
                database.close().await;
            }
            match result {
                Ok(outcome) => {
                    let _ = sender.send(Action::CatalogDropSucceeded {
                        plan: task_plan,
                        outcome,
                    });
                }
                Err(error) => {
                    let _ = sender.send(Action::CatalogDropFailed {
                        plan: task_plan,
                        message: sanitize_terminal_text(&error.to_string()),
                    });
                }
            }
        });
        self.catalog_drop_execute_tasks.insert(key, task);
    }

    async fn execute_oracle_catalog_drop(
        plan: &crate::db::catalog_drop::CatalogDropPlan,
        profile: &crate::profile::ConnectionProfile,
        connector: &DatabaseConnector,
        registry: &Arc<Mutex<ProfileRegistry>>,
        secret_store: &Arc<dyn SecretStore>,
        local_credential_store: &LocalCredentialStore,
    ) -> Result<crate::db::query::QueryOutcome, DatabaseError> {
        let entry = plan.request.entry.as_ref().ok_or_else(|| {
            DatabaseError::configuration("Oracle catalog drop request has no catalog entry")
        })?;
        let target = ExecutionTarget {
            profile_id: profile.id,
            database: entry.qualified_name.database.clone().ok_or_else(|| {
                DatabaseError::configuration("Oracle catalog entry has no database")
            })?,
            schema: entry.qualified_name.schema.clone(),
        };
        if !target.is_valid(profile) {
            return Err(DatabaseError::configuration(
                "Oracle catalog drop target is invalid for this profile",
            ));
        }
        let password =
            resolve_profile_password(registry, secret_store, local_credential_store, profile)
                .await
                .map_err(DatabaseError::configuration)?;
        let database = connector
            .connect_target(profile, password.as_ref(), &target)
            .await?;
        let result = database.execute(plan.sql()).await;
        database.close().await;
        result
    }

    fn search_catalog(
        &mut self,
        owner: crate::action::CatalogSearchOwner,
        request: crate::db::catalog::CatalogSearchRequest,
    ) {
        let task_key = (owner, request.session_id);
        let task_generation = request.generation;
        if let Some((_, _, task)) = self.catalog_search_tasks.remove(&task_key) {
            task.abort();
        }
        let identity = request.connection;
        if let crate::action::CatalogSearchOwner::Explorer = owner {
            self.catalog_search_tasks
                .retain(|(existing_owner, _), (_, _, task)| {
                    if *existing_owner == owner {
                        task.abort();
                        false
                    } else {
                        true
                    }
                });
        }
        let sender = self.event_sender.clone();
        let connection = Arc::clone(&self.connection);
        let task = tokio::spawn(async move {
            sleep(Duration::from_millis(150)).await;
            let Some(database) = active_database(Arc::clone(&connection), request.connection).await
            else {
                return;
            };
            let identity = request.connection;
            let session_id = request.session_id;
            let generation = request.generation;
            match database.search_catalog(&request).await {
                Ok(page) => {
                    if active_database(connection, identity).await.is_some() {
                        let _ = sender.send(Action::CatalogSearchSucceeded { owner, page });
                    }
                }
                Err(error) => {
                    if active_database(connection, identity).await.is_some() {
                        let _ = sender.send(Action::CatalogSearchFailed {
                            owner,
                            connection: identity,
                            session_id,
                            generation,
                            message: sanitize_terminal_text(&error.to_string()),
                        });
                    }
                }
            }
        });
        self.catalog_search_tasks
            .insert(task_key, (identity, task_generation, task));
    }

    fn load_relation(&mut self, request: crate::model::relation::RelationRequest) {
        if request.relation.profile_id != request.connection.profile_id
            || !request.relation.object_id.kind.is_relation()
        {
            let _ = self.event_sender.send(Action::RelationFailed {
                request,
                message: "relation request is not owned by the active profile".to_owned(),
            });
            return;
        }
        if self.relation_tasks.contains_key(&request) {
            return;
        }
        let sender = self.event_sender.clone();
        let duckdb_sessions = Arc::clone(&self.duckdb_sessions);
        let connection = Arc::clone(&self.connection);
        let task_request = request.clone();
        let task = tokio::spawn(async move {
            let duckdb_database = {
                let mut sessions = duckdb_sessions.lock().await;
                if let Some((_, session)) = sessions
                    .console_session_for_profile(task_request.connection, task_request.console_id)
                {
                    Some(session)
                } else if let Some(root) = sessions.root(task_request.connection) {
                    let target = ExecutionTarget {
                        profile_id: task_request.connection.profile_id,
                        database: task_request
                            .relation
                            .object_id
                            .native_path
                            .first()
                            .cloned()
                            .unwrap_or_default(),
                        schema: Some("main".into()),
                    };
                    sessions
                        .console_session(
                            task_request.connection,
                            target,
                            task_request.console_id,
                            root,
                        )
                        .ok()
                } else {
                    None
                }
            };
            let database = duckdb_database.or_else(|| None);
            let database = if database.is_none() {
                active_database(connection, task_request.connection).await
            } else {
                database
            };
            let Some(database) = database else {
                let _ = sender.send(Action::RelationFailed {
                    request: task_request,
                    message: "No active database connection".to_owned(),
                });
                return;
            };
            let result = match task_request.kind {
                crate::model::relation::RelationRequestKind::Preview => database
                    .preview_relation_with_scope(
                        &task_request.relation.object_id,
                        &task_request.scope,
                        &task_request.options,
                        task_request.page,
                    )
                    .await
                    .map(crate::model::relation::RelationSnapshot::Preview),
                crate::model::relation::RelationRequestKind::Ddl => database
                    .relation_ddl_with_scope(&task_request.relation.object_id, &task_request.scope)
                    .await
                    .map(|snapshot| {
                        crate::model::relation::RelationSnapshot::Ddl(Box::new(snapshot))
                    }),
            };
            match result {
                Ok(snapshot) => {
                    let _ = sender.send(Action::RelationSucceeded {
                        request: task_request,
                        snapshot: Box::new(snapshot),
                    });
                }
                Err(error) => {
                    let _ = sender.send(Action::RelationFailed {
                        request: task_request,
                        message: error.to_string(),
                    });
                }
            }
        });
        self.relation_tasks.insert(request, task);
    }

    fn load_principals(&mut self, request: crate::model::principal::PrincipalListRequest) {
        let sender = self.event_sender.clone();
        let connection = Arc::clone(&self.connection);
        self.background_tasks.push(tokio::spawn(async move {
            let identity = ConnectionIdentity {
                profile_id: request.profile_id,
                generation: request.generation,
            };
            let Some(database) = active_database(connection, identity).await else {
                let _ = sender.send(Action::PrincipalPageFailed {
                    profile_id: request.profile_id,
                    request_id: request.request_id,
                    message: "principal request connection is no longer active".to_owned(),
                });
                return;
            };
            match database.list_principals().await {
                Ok(mut page) => {
                    page.connection = identity;
                    let _ = sender.send(Action::PrincipalPageLoaded {
                        profile_id: request.profile_id,
                        request_id: request.request_id,
                        page,
                    });
                }
                Err(error) => {
                    let _ = sender.send(Action::PrincipalPageFailed {
                        profile_id: request.profile_id,
                        request_id: request.request_id,
                        message: error.to_string(),
                    });
                }
            }
        }));
    }

    fn load_principal_ddl(&mut self, request: crate::model::principal::PrincipalDdlRequest) {
        if self.principal_tasks.contains_key(&request) {
            return;
        }
        let sender = self.event_sender.clone();
        let connection = Arc::clone(&self.connection);
        let task_request = request.clone();
        let task = tokio::spawn(async move {
            let Some(database) = active_database(connection, task_request.connection).await else {
                let _ = sender.send(Action::PrincipalDdlFailed {
                    request: task_request,
                    message: "principal DDL connection is no longer active".to_owned(),
                });
                return;
            };
            match database.principal_ddl(&task_request.entry).await {
                Ok(ddl) => {
                    let _ = sender.send(Action::PrincipalDdlLoaded {
                        request: task_request,
                        ddl,
                    });
                }
                Err(error) => {
                    let _ = sender.send(Action::PrincipalDdlFailed {
                        request: task_request,
                        message: error.to_string(),
                    });
                }
            }
        });
        self.principal_tasks.insert(request, task);
    }

    fn load_principal_details(
        &mut self,
        request: crate::model::principal::PrincipalDetailsRequest,
    ) {
        if self.principal_details_tasks.contains_key(&request) {
            return;
        }
        let sender = self.event_sender.clone();
        let connection = Arc::clone(&self.connection);
        let task_request = request.clone();
        let task = tokio::spawn(async move {
            let Some(database) = active_database(connection, task_request.connection).await else {
                let _ = sender.send(Action::PrincipalDetailsFailed {
                    request: task_request,
                    message: "principal details connection is no longer active".to_owned(),
                });
                return;
            };
            match database
                .principal_details(&task_request.entry, &task_request.target)
                .await
            {
                Ok(details) => {
                    let _ = sender.send(Action::PrincipalDetailsLoaded {
                        request: task_request,
                        details,
                    });
                }
                Err(error) => {
                    let _ = sender.send(Action::PrincipalDetailsFailed {
                        request: task_request,
                        message: error.to_string(),
                    });
                }
            }
        });
        self.principal_details_tasks.insert(request, task);
    }

    fn run_query(
        &mut self,
        expected: ConnectionIdentity,
        target: ExecutionTarget,
        tab_id: Uuid,
        generation: u64,
        console_id: Uuid,
        sql: String,
    ) {
        let sender = self.event_sender.clone();
        let connection = Arc::clone(&self.connection);
        let recorder = self.history_recorder.clone();
        let execution_id = Uuid::new_v4();
        let operation_id = Uuid::new_v4();
        let duckdb_sessions = Arc::clone(&self.duckdb_sessions);
        let operation_registry = Arc::clone(&self.duckdb_query_interrupts);
        let cancelled_queries = Arc::clone(&self.cancelled_queries);
        let cancelled_queries_for_cleanup = Arc::clone(&cancelled_queries);
        let duckdb_query_generations = Arc::clone(&self.duckdb_query_generations);
        let duckdb_query_connections = Arc::clone(&self.duckdb_query_connections);
        self.history_executions
            .insert((tab_id, generation), execution_id);
        let profiles = Arc::clone(&self.registry);
        // Register before spawning: cancellation can arrive before the driver is resolved.
        // Other adapters remove this reservation before starting native work.
        let query_cancel = tokio_util::sync::CancellationToken::new();
        let bigquery_cancellations = Arc::clone(&self.bigquery_cancellations);
        bigquery_cancellations
            .lock()
            .expect("BigQuery cancellation registry poisoned")
            .insert((tab_id, generation), (expected, query_cancel.clone()));
        let task = tokio::spawn(async move {
            let profile = profiles
                .lock()
                .await
                .profiles
                .get(&target.profile_id)
                .cloned();
            let native_rest = profile
                .as_ref()
                .is_some_and(|profile| profile.kind.is_search_rest());
            let history = crate::model::sql_history::ExecutionHistory {
                execution_id,
                operation_id,
                transaction_id: None,
                sql: sql.clone(),
                status: crate::model::sql_history::HistoryExecutionStatus::Running,
                certainty: crate::model::sql_history::HistoryResultCertainty::Confirmed,
                transaction_outcome:
                    crate::model::sql_history::HistoryTransactionOutcome::NotApplicable,
                affected_rows: None,
                returned_rows: None,
                requested_at: chrono::Utc::now().timestamp_millis(),
                elapsed_millis: None,
                profile_id: Some(target.profile_id),
                database: Some(target.database.clone()),
                schema: target.schema.clone(),
                language: if native_rest {
                    crate::model::sql_history::HistoryLanguage::Rest
                } else {
                    crate::model::sql_history::HistoryLanguage::Sql
                },
                mongo_command: None,
            };
            if let Some(recorder) = &recorder {
                let _ = recorder.start(history).await;
            }
            let database =
                active_database_for_target(Arc::clone(&connection), expected, &target).await;
            let database = match database {
                Some(database) => duckdb_sessions
                    .lock()
                    .await
                    .console_session(expected, target.clone(), console_id, database)
                    .ok(),
                None => None,
            };
            let Some(database) = database else {
                bigquery_cancellations
                    .lock()
                    .expect("BigQuery cancellation registry poisoned")
                    .remove(&(tab_id, generation));
                if let Some(recorder) = &recorder {
                    let _ = recorder
                        .finish(
                            execution_id,
                            crate::model::sql_history::HistoryExecutionStatus::Failed,
                            None,
                            None,
                        )
                        .await;
                }
                let _ = sender.send(Action::QueryFailed {
                    tab_id,
                    generation,
                    connection: expected,
                    message: "Active connection does not match the execution target".to_owned(),
                });
                return;
            };
            let is_bigquery = matches!(database, DatabaseConnection::BigQuery(_));
            if !is_bigquery {
                bigquery_cancellations
                    .lock()
                    .expect("BigQuery cancellation registry poisoned")
                    .remove(&(tab_id, generation));
                if query_cancel.is_cancelled() && !matches!(database, DatabaseConnection::DuckDb(_))
                {
                    return;
                }
            }
            let is_duckdb = matches!(database, DatabaseConnection::DuckDb(_));
            if is_duckdb {
                duckdb_query_generations
                    .lock()
                    .expect("DuckDB query registry poisoned")
                    .insert((tab_id, generation));
                duckdb_query_connections
                    .lock()
                    .expect("DuckDB query connection registry poisoned")
                    .insert((tab_id, generation), expected);
            }
            let cancel_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
            if cancelled_queries
                .lock()
                .expect("cancelled query registry poisoned")
                .contains(&(tab_id, generation))
            {
                cancel_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            let registry_for_start = Arc::clone(&operation_registry);
            let cancel_flag_for_start = Arc::clone(&cancel_flag);
            let authorization = if database.kind().is_search_rest() || is_bigquery {
                let current_profile = profiles
                    .lock()
                    .await
                    .profiles
                    .get(&target.profile_id)
                    .cloned();
                authorize_profile_execution(current_profile.as_ref(), database.kind(), &sql)
            } else {
                Ok(())
            };
            let budget = crate::db::query::QueryBudget::INTERACTIVE;
            let result = match authorization {
                Err(error) => Err(error),
                Ok(()) => {
                    if let DatabaseConnection::BigQuery(adapter) = &database {
                        adapter
                            .execute_cancellable_with_budget(&sql, budget, query_cancel.clone())
                            .await
                    } else {
                        database
                            .execute_with_budget_cancellable(
                                &sql,
                                budget,
                                operation_id,
                                cancel_flag,
                                move |operation| {
                                    let key = (tab_id, generation);
                                    let mut registry = registry_for_start
                                        .lock()
                                        .expect("DuckDB operation registry poisoned");
                                    registry.insert(key, (operation_id, operation));
                                    if cancel_flag_for_start
                                        .load(std::sync::atomic::Ordering::SeqCst)
                                        && let Some((_, operation)) = registry.remove(&key)
                                    {
                                        operation.cancel();
                                    }
                                },
                            )
                            .await
                    }
                }
            };
            bigquery_cancellations
                .lock()
                .expect("BigQuery cancellation registry poisoned")
                .remove(&(tab_id, generation));
            if is_bigquery && query_cancel.is_cancelled() {
                if let Some(recorder) = &recorder {
                    let _ = recorder
                        .finish_with_certainty(
                            execution_id,
                            crate::model::sql_history::HistoryExecutionStatus::Cancelled,
                            crate::model::sql_history::HistoryResultCertainty::Unknown,
                            None,
                            None,
                            None,
                        )
                        .await;
                }
                let message = match result {
                    Err(error) => error.output_message(),
                    Ok(_) => "BigQuery job completed before cancellation was observed; results were not collected".into(),
                };
                let _ = sender.send(Action::QueryCancellationCompleted {
                    tab_id,
                    generation,
                    connection: expected,
                    message,
                });
                cancelled_queries_for_cleanup
                    .lock()
                    .expect("cancelled query registry poisoned")
                    .remove(&(tab_id, generation));
                return;
            }
            match result {
                Ok(outcome) => {
                    if let Some(recorder) = &recorder {
                        let status = if outcome.stats.response_error.is_some() {
                            crate::model::sql_history::HistoryExecutionStatus::Failed
                        } else {
                            crate::model::sql_history::HistoryExecutionStatus::Succeeded
                        };
                        let _ = recorder
                            .finish_with_certainty(
                                execution_id,
                                status,
                                crate::model::sql_history::HistoryResultCertainty::Confirmed,
                                Some(
                                    outcome
                                        .result_sets
                                        .iter()
                                        .map(|set| set.affected_rows)
                                        .sum(),
                                ),
                                Some(outcome.stats.fetched_row_count),
                                Some(outcome.stats.total().as_millis()),
                            )
                            .await;
                    }
                    let _ = sender.send(Action::QueryFinished {
                        tab_id,
                        generation,
                        connection: expected,
                        outcome,
                    });
                }
                Err(error) => {
                    if let Some(recorder) = &recorder {
                        let _ = recorder
                            .finish_with_certainty(
                                execution_id,
                                crate::model::sql_history::HistoryExecutionStatus::Failed,
                                query_error_certainty(database.kind(), &sql, &error),
                                None,
                                None,
                                None,
                            )
                            .await;
                    }
                    let _ = sender.send(Action::QueryFailed {
                        tab_id,
                        generation,
                        connection: expected,
                        message: error.output_message(),
                    });
                }
            }
            operation_registry
                .lock()
                .expect("DuckDB operation registry poisoned")
                .remove(&(tab_id, generation));
            cancelled_queries_for_cleanup
                .lock()
                .expect("cancelled query registry poisoned")
                .remove(&(tab_id, generation));
            duckdb_query_generations
                .lock()
                .expect("DuckDB query registry poisoned")
                .remove(&(tab_id, generation));
            duckdb_query_connections
                .lock()
                .expect("DuckDB query connection registry poisoned")
                .remove(&(tab_id, generation));
        });
        self.query_tasks.insert((tab_id, generation), task);
    }

    fn load_sql_history(
        &mut self,
        overlay_id: uuid::Uuid,
        generation: u64,
        request: crate::persistence::sql_history::HistoryPageRequest,
    ) {
        let Some(store) = self.history_store.clone() else {
            let _ = self.event_sender.send(Action::SqlHistoryLoadFailed {
                overlay_id,
                generation,
                message: "SQL history database is not available".into(),
            });
            return;
        };
        let sender = self.event_sender.clone();
        self.background_tasks.push(tokio::spawn(async move {
            match store.page(request).await {
                Ok(page) => {
                    let _ = sender.send(Action::SqlHistoryLoaded {
                        overlay_id,
                        generation,
                        page,
                    });
                }
                Err(error) => {
                    let _ = sender.send(Action::SqlHistoryLoadFailed {
                        overlay_id,
                        generation,
                        message: error.to_string(),
                    });
                }
            }
        }));
    }

    fn load_dashboard_metrics(
        &mut self,
        tab_id: Uuid,
        tab_generation: u64,
        expected: ConnectionIdentity,
    ) {
        let key = (tab_id, tab_generation);
        if self.dashboard_metric_tasks.contains_key(&key) {
            return;
        }
        let sender = self.event_sender.clone();
        let connection = Arc::clone(&self.connection);
        let task = tokio::spawn(async move {
            let Some(database) = active_database(connection, expected).await else {
                let _ = sender.send(Action::DashboardMetricsFailed {
                    tab_id,
                    tab_generation,
                    connection: expected,
                    message: "Active connection is no longer available".into(),
                });
                return;
            };
            match database.load_monitor_snapshot().await {
                Ok(snapshot) => {
                    let _ = sender.send(Action::DashboardMetricsLoaded {
                        tab_id,
                        tab_generation,
                        connection: expected,
                        snapshot,
                    });
                }
                Err(error) => {
                    let _ = sender.send(Action::DashboardMetricsFailed {
                        tab_id,
                        tab_generation,
                        connection: expected,
                        message: error.to_string(),
                    });
                }
            }
        });
        self.dashboard_metric_tasks.insert(key, task);
    }

    fn load_dashboard_metadata(
        &mut self,
        tab_id: Uuid,
        tab_generation: u64,
        expected: ConnectionIdentity,
    ) {
        let key = (tab_id, tab_generation);
        if self.dashboard_metadata_tasks.contains_key(&key) {
            return;
        }
        let sender = self.event_sender.clone();
        let connection = Arc::clone(&self.connection);
        let task = tokio::spawn(async move {
            let Some(database) = active_database(connection, expected).await else {
                return;
            };
            match database.load_monitor_metadata().await {
                Ok(metadata) => {
                    let _ = sender.send(Action::DashboardMetadataLoaded {
                        tab_id,
                        tab_generation,
                        connection: expected,
                        metadata,
                    });
                }
                Err(error) => {
                    let _ = sender.send(Action::DashboardMetadataFailed {
                        tab_id,
                        tab_generation,
                        connection: expected,
                        message: error.to_string(),
                    });
                }
            }
        });
        self.dashboard_metadata_tasks.insert(key, task);
    }

    fn load_dashboard_processes(
        &mut self,
        tab_id: Uuid,
        tab_generation: u64,
        expected: ConnectionIdentity,
    ) {
        let key = (tab_id, tab_generation);
        if self.dashboard_process_tasks.contains_key(&key) {
            return;
        }
        let sender = self.event_sender.clone();
        let connection = Arc::clone(&self.connection);
        let task = tokio::spawn(async move {
            let Some(database) = active_database(connection, expected).await else {
                let _ = sender.send(Action::DashboardProcessesFailed {
                    tab_id,
                    tab_generation,
                    connection: expected,
                    message: "Active connection is no longer available".into(),
                });
                return;
            };
            match database.load_process_snapshot().await {
                Ok(snapshot) => {
                    let _ = sender.send(Action::DashboardProcessesLoaded {
                        tab_id,
                        tab_generation,
                        connection: expected,
                        snapshot,
                    });
                }
                Err(error) => {
                    let _ = sender.send(Action::DashboardProcessesFailed {
                        tab_id,
                        tab_generation,
                        connection: expected,
                        message: error.to_string(),
                    });
                }
            }
        });
        self.dashboard_process_tasks.insert(key, task);
    }

    #[allow(clippy::too_many_arguments)]
    fn run_query_page(
        &mut self,
        expected: ConnectionIdentity,
        target: ExecutionTarget,
        tab_id: Uuid,
        generation: u64,
        console_id: Uuid,
        source_sql: String,
        dialect: crate::sql::SqlDialect,
        mut page: crate::model::pagination::PageRequest,
    ) {
        let operation_id = Uuid::new_v4();
        let sender = self.event_sender.clone();
        let connection = Arc::clone(&self.connection);
        let duckdb_sessions = Arc::clone(&self.duckdb_sessions);
        let recorder = self.history_recorder.clone();
        let task = tokio::spawn(async move {
            let active =
                active_database_for_target(Arc::clone(&connection), expected, &target).await;
            let database = match active {
                Some(database) => duckdb_sessions
                    .lock()
                    .await
                    .console_session(expected, target.clone(), console_id, database)
                    .ok(),
                None => None,
            };
            let Some(database) = database else {
                let _ = sender.send(Action::QueryPageFailed {
                    tab_id,
                    generation,
                    connection: expected,
                    message: "Active connection does not match the execution target".into(),
                });
                return;
            };
            let query = match crate::sql::build_paginated_query(&source_sql, dialect, page) {
                Ok(query) => query,
                Err(error) => {
                    let _ = sender.send(Action::QueryPageFailed {
                        tab_id,
                        generation,
                        connection: expected,
                        message: error.to_string(),
                    });
                    return;
                }
            };
            let total = if page.resolve_total {
                let count_execution_id = Uuid::new_v4();
                if let Some(recorder) = &recorder {
                    let _ = recorder
                        .start(crate::model::sql_history::ExecutionHistory {
                            execution_id: count_execution_id,
                            operation_id,
                            transaction_id: None,
                            sql: query.count_sql.clone(),
                            status: crate::model::sql_history::HistoryExecutionStatus::Running,
                            certainty: crate::model::sql_history::HistoryResultCertainty::Confirmed,
                            transaction_outcome:
                                crate::model::sql_history::HistoryTransactionOutcome::NotApplicable,
                            affected_rows: None,
                            returned_rows: None,
                            requested_at: chrono::Utc::now().timestamp_millis(),
                            elapsed_millis: None,
                            profile_id: Some(target.profile_id),
                            database: Some(target.database.clone()),
                            schema: target.schema.clone(),
                            language: crate::model::sql_history::HistoryLanguage::Sql,
                            mongo_command: None,
                        })
                        .await;
                }
                match database.execute(&query.count_sql).await {
                    Ok(outcome) => match count_from_outcome(&outcome) {
                        Ok(total) => {
                            if let Some(recorder) = &recorder {
                                let _ = recorder
                                    .finish_with_certainty(
                                        count_execution_id,
                                        crate::model::sql_history::HistoryExecutionStatus::Succeeded,
                                        crate::model::sql_history::HistoryResultCertainty::Confirmed,
                                        None,
                                        Some(outcome.stats.row_count),
                                        Some(outcome.stats.total().as_millis()),
                                    )
                                    .await;
                            }
                            Some(total)
                        }
                        Err(error) => {
                            if let Some(recorder) = &recorder {
                                let _ = recorder
                                    .finish_with_certainty(
                                        count_execution_id,
                                        crate::model::sql_history::HistoryExecutionStatus::Failed,
                                        crate::model::sql_history::HistoryResultCertainty::Confirmed,
                                        None,
                                        None,
                                        Some(outcome.stats.total().as_millis()),
                                    )
                                    .await;
                            }
                            let _ = sender.send(Action::QueryPageFailed {
                                tab_id,
                                generation,
                                connection: expected,
                                message: error.0,
                            });
                            return;
                        }
                    },
                    Err(error) => {
                        if let Some(recorder) = &recorder {
                            let _ = recorder
                                .finish_with_certainty(
                                    count_execution_id,
                                    crate::model::sql_history::HistoryExecutionStatus::Failed,
                                    crate::model::sql_history::HistoryResultCertainty::Confirmed,
                                    None,
                                    None,
                                    None,
                                )
                                .await;
                        }
                        let _ = sender.send(Action::QueryPageFailed {
                            tab_id,
                            generation,
                            connection: expected,
                            message: error.output_message(),
                        });
                        return;
                    }
                }
            } else {
                None
            };
            if let Some(total) = total {
                page.offset =
                    crate::model::pagination::ResultPagination::last_offset(page.size, total);
            }
            let query = match crate::sql::build_paginated_query(&source_sql, dialect, page) {
                Ok(query) => query,
                Err(error) => {
                    let _ = sender.send(Action::QueryPageFailed {
                        tab_id,
                        generation,
                        connection: expected,
                        message: error.to_string(),
                    });
                    return;
                }
            };
            let page_execution_id = Uuid::new_v4();
            if let Some(recorder) = &recorder {
                let _ = recorder
                    .start(crate::model::sql_history::ExecutionHistory {
                        execution_id: page_execution_id,
                        operation_id,
                        transaction_id: None,
                        sql: query.page_sql.clone(),
                        status: crate::model::sql_history::HistoryExecutionStatus::Running,
                        certainty: crate::model::sql_history::HistoryResultCertainty::Confirmed,
                        transaction_outcome:
                            crate::model::sql_history::HistoryTransactionOutcome::NotApplicable,
                        affected_rows: None,
                        returned_rows: None,
                        requested_at: chrono::Utc::now().timestamp_millis(),
                        elapsed_millis: None,
                        profile_id: Some(target.profile_id),
                        database: Some(target.database.clone()),
                        schema: target.schema.clone(),
                        language: crate::model::sql_history::HistoryLanguage::Sql,
                        mongo_command: None,
                    })
                    .await;
            }
            match database
                .execute_with_budget(&query.page_sql, crate::db::query::QueryBudget::INTERACTIVE)
                .await
            {
                Ok(mut outcome) => {
                    if let Some(recorder) = &recorder {
                        let _ = recorder
                            .finish_with_certainty(
                                page_execution_id,
                                crate::model::sql_history::HistoryExecutionStatus::Succeeded,
                                crate::model::sql_history::HistoryResultCertainty::Confirmed,
                                None,
                                Some(outcome.stats.row_count),
                                Some(outcome.stats.total().as_millis()),
                            )
                            .await;
                    }
                    let pagination = crate::model::pagination::ResultPagination::from_query(
                        page,
                        &mut outcome,
                        total,
                    );
                    let _ = sender.send(Action::QueryPageFinished {
                        tab_id,
                        generation,
                        connection: expected,
                        outcome,
                        pagination,
                    });
                }
                Err(error) => {
                    if let Some(recorder) = &recorder {
                        let _ = recorder
                            .finish_with_certainty(
                                page_execution_id,
                                crate::model::sql_history::HistoryExecutionStatus::Failed,
                                crate::model::sql_history::HistoryResultCertainty::Confirmed,
                                None,
                                None,
                                None,
                            )
                            .await;
                    }
                    let _ = sender.send(Action::QueryPageFailed {
                        tab_id,
                        generation,
                        connection: expected,
                        message: error.to_string(),
                    });
                }
            }
        });
        self.query_tasks.insert((tab_id, generation), task);
    }

    #[allow(clippy::too_many_arguments)]
    fn run_derived_query(
        &mut self,
        expected: ConnectionIdentity,
        target: ExecutionTarget,
        tab_id: Uuid,
        console_id: Uuid,
        source_generation: u64,
        derived_generation: u64,
        sql: String,
    ) {
        let sender = self.event_sender.clone();
        let connection = Arc::clone(&self.connection);
        let duckdb_sessions = Arc::clone(&self.duckdb_sessions);
        let task = tokio::spawn(async move {
            let active =
                active_database_for_target(Arc::clone(&connection), expected, &target).await;
            let database = match active {
                Some(database) => duckdb_sessions
                    .lock()
                    .await
                    .console_session(expected, target.clone(), console_id, database)
                    .ok(),
                None => None,
            };
            let Some(database) = database else {
                let _ = sender.send(Action::DerivedQueryFailed {
                    tab_id,
                    source_generation,
                    derived_generation,
                    connection: expected,
                    target,
                    message: "Active connection does not match the execution target".into(),
                });
                return;
            };
            match database
                .execute_with_budget(&sql, crate::db::query::QueryBudget::INTERACTIVE)
                .await
            {
                Ok(outcome) => {
                    let _ = sender.send(Action::DerivedQueryFinished {
                        tab_id,
                        source_generation,
                        derived_generation,
                        connection: expected,
                        target,
                        outcome,
                    });
                }
                Err(error) => {
                    let _ = sender.send(Action::DerivedQueryFailed {
                        tab_id,
                        source_generation,
                        derived_generation,
                        connection: expected,
                        target,
                        message: error.to_string(),
                    });
                }
            }
        });
        self.query_tasks.insert((tab_id, derived_generation), task);
    }

    #[allow(clippy::too_many_arguments)]
    fn run_derived_query_page(
        &mut self,
        expected: ConnectionIdentity,
        target: ExecutionTarget,
        tab_id: Uuid,
        console_id: Uuid,
        source_generation: u64,
        derived_generation: u64,
        source_sql: String,
        where_clause: String,
        order_by_clause: String,
        dialect: crate::sql::SqlDialect,
        mut page: crate::model::pagination::PageRequest,
    ) {
        let sender = self.event_sender.clone();
        let connection = Arc::clone(&self.connection);
        let duckdb_sessions = Arc::clone(&self.duckdb_sessions);
        let task = tokio::spawn(async move {
            let active =
                active_database_for_target(Arc::clone(&connection), expected, &target).await;
            let database = match active {
                Some(database) => duckdb_sessions
                    .lock()
                    .await
                    .console_session(expected, target.clone(), console_id, database)
                    .ok(),
                None => None,
            };
            let Some(database) = database else {
                let _ = sender.send(Action::DerivedQueryPageFailed {
                    tab_id,
                    source_generation,
                    derived_generation,
                    connection: expected,
                    target,
                    message: "Active connection does not match the execution target".into(),
                });
                return;
            };
            let query = match crate::sql::build_derived_paginated_query(
                &source_sql,
                &where_clause,
                &order_by_clause,
                dialect,
                page,
            ) {
                Ok(query) => query,
                Err(error) => {
                    let _ = sender.send(Action::DerivedQueryPageFailed {
                        tab_id,
                        source_generation,
                        derived_generation,
                        connection: expected,
                        target,
                        message: error.to_string(),
                    });
                    return;
                }
            };
            let total = if page.resolve_total {
                match database.execute(&query.count_sql).await {
                    Ok(outcome) => match count_from_outcome(&outcome) {
                        Ok(total) => Some(total),
                        Err(error) => {
                            let _ = sender.send(Action::DerivedQueryPageFailed {
                                tab_id,
                                source_generation,
                                derived_generation,
                                connection: expected,
                                target,
                                message: error.0,
                            });
                            return;
                        }
                    },
                    Err(error) => {
                        let _ = sender.send(Action::DerivedQueryPageFailed {
                            tab_id,
                            source_generation,
                            derived_generation,
                            connection: expected,
                            target,
                            message: error.to_string(),
                        });
                        return;
                    }
                }
            } else {
                None
            };
            if let Some(total) = total {
                page.offset =
                    crate::model::pagination::ResultPagination::last_offset(page.size, total);
            }
            let query = match crate::sql::build_derived_paginated_query(
                &source_sql,
                &where_clause,
                &order_by_clause,
                dialect,
                page,
            ) {
                Ok(query) => query,
                Err(error) => {
                    let _ = sender.send(Action::DerivedQueryPageFailed {
                        tab_id,
                        source_generation,
                        derived_generation,
                        connection: expected,
                        target,
                        message: error.to_string(),
                    });
                    return;
                }
            };
            match database
                .execute_with_budget(&query.page_sql, crate::db::query::QueryBudget::INTERACTIVE)
                .await
            {
                Ok(mut outcome) => {
                    let pagination = crate::model::pagination::ResultPagination::from_query(
                        page,
                        &mut outcome,
                        total,
                    );
                    let _ = sender.send(Action::DerivedQueryPageFinished {
                        tab_id,
                        source_generation,
                        derived_generation,
                        connection: expected,
                        target,
                        outcome,
                        pagination,
                    });
                }
                Err(error) => {
                    let _ = sender.send(Action::DerivedQueryPageFailed {
                        tab_id,
                        source_generation,
                        derived_generation,
                        connection: expected,
                        target,
                        message: error.to_string(),
                    });
                }
            }
        });
        self.query_tasks.insert((tab_id, derived_generation), task);
    }

    fn manual_begin(
        &mut self,
        connection: ConnectionIdentity,
        target: ExecutionTarget,
        tab_id: Uuid,
        console_id: Uuid,
        query_generation: u64,
        transaction_generation: u64,
    ) {
        self.reap_finished_manual_worker(tab_id);
        self.ensure_manual_worker(
            connection,
            target,
            tab_id,
            console_id,
            query_generation,
            transaction_generation,
            None,
        );
    }

    fn relation_mutation(&mut self, request: crate::db::mutation::RelationMutationRequest) {
        let tab_id = request.tab_id;
        if self
            .relation_mutation_blocked
            .lock()
            .is_ok_and(|blocked| blocked.contains(&(tab_id, request.connection)))
        {
            let _ = self.event_sender.send(Action::RelationMutationFailed {
                request,
                message: "Relation transaction outcome is unknown; reconnect before mutating"
                    .into(),
                diagnostic: None,
            });
            return;
        }
        if self
            .relation_transactions
            .get(&tab_id)
            .is_some_and(|entry| entry.worker_handle.is_finished())
        {
            self.relation_transactions.remove(&tab_id);
        }
        let generation = request.edit_generation;
        let (reply, result) = tokio::sync::oneshot::channel();
        let (cancel, cancellation) = tokio::sync::oneshot::channel();
        self.ensure_relation_worker(request.clone(), cancellation, reply);
        let sender = self.event_sender.clone();
        let blocked = Arc::clone(&self.relation_mutation_blocked);
        self.background_tasks.push(tokio::spawn(async move {
            match result.await {
                Ok(Ok(result)) => {
                    let _ = sender.send(Action::RelationMutationSucceeded { request, result });
                }
                Ok(Err(error)) => {
                    let _ = sender.send(Action::RelationMutationFailed {
                        request,
                        message: error.relation_diagnostic().as_ref().map_or_else(
                            || error.0.clone(),
                            crate::db::transaction::RelationMutationDiagnostic::safe_message,
                        ),
                        diagnostic: error.relation_diagnostic(),
                    });
                }
                Err(_) => {
                    if let Ok(mut blocked) = blocked.lock() {
                        blocked.insert((tab_id, request.connection));
                    }
                    let _ = sender.send(Action::RelationMutationFailed {
                        request,
                        message: "Relation mutation acknowledgement was lost".into(),
                        diagnostic: None,
                    });
                }
            }
        }));
        if let Some(entry) = self.relation_transactions.get_mut(&tab_id) {
            entry.cancellation_sender = Some(cancel);
        }
        let _ = generation;
    }

    fn relation_transaction_end(
        &mut self,
        tab_id: Uuid,
        generation: u64,
        connection: ConnectionIdentity,
        commit: bool,
    ) {
        self.relation_transactions
            .retain(|_, entry| !entry.worker_handle.is_finished());
        let Some(entry) = self.relation_transactions.get(&tab_id) else {
            let action = if commit {
                Action::RelationCommitFailed {
                    tab_id,
                    generation,
                    connection,
                    message: "Relation transaction acknowledgement was lost".into(),
                    unknown: true,
                }
            } else {
                Action::RelationRollbackFailed {
                    tab_id,
                    generation,
                    connection,
                    message: "Relation transaction acknowledgement was lost".into(),
                    unknown: true,
                }
            };
            let _ = self.event_sender.send(action);
            self.relation_mutation_blocked
                .lock()
                .expect("relation mutation gate mutex poisoned")
                .insert((tab_id, connection));
            return;
        };
        let (reply, result) = tokio::sync::oneshot::channel();
        let request = if commit {
            TransactionRequest::Commit { reply }
        } else {
            TransactionRequest::Rollback { reply }
        };
        if entry.request_sender.send(request).is_err() {
            let message = "Relation transaction acknowledgement was lost".into();
            let action = if commit {
                Action::RelationCommitFailed {
                    tab_id,
                    generation,
                    connection,
                    message,
                    unknown: true,
                }
            } else {
                Action::RelationRollbackFailed {
                    tab_id,
                    generation,
                    connection,
                    message,
                    unknown: true,
                }
            };
            let _ = self.event_sender.send(action);
            self.relation_mutation_blocked
                .lock()
                .expect("relation mutation gate mutex poisoned")
                .insert((tab_id, connection));
            return;
        }
        let sender = self.event_sender.clone();
        let blocked = Arc::clone(&self.relation_mutation_blocked);
        self.background_tasks.push(tokio::spawn(async move {
            match result.await {
                Ok(Ok(())) => {
                    if let Ok(mut blocked) = blocked.lock() {
                        blocked.remove(&(tab_id, connection));
                    }
                    let _ = sender.send(if commit {
                        Action::RelationCommitted {
                            tab_id,
                            generation,
                            connection,
                        }
                    } else {
                        Action::RelationRolledBack {
                            tab_id,
                            generation,
                            connection,
                        }
                    });
                }
                Ok(Err(error)) => {
                    if let Ok(mut blocked) = blocked.lock() {
                        blocked.insert((tab_id, connection));
                    }
                    let message = error.0;
                    let _ = sender.send(if commit {
                        Action::RelationCommitFailed {
                            tab_id,
                            generation,
                            connection,
                            message,
                            unknown: true,
                        }
                    } else {
                        Action::RelationRollbackFailed {
                            tab_id,
                            generation,
                            connection,
                            message,
                            unknown: true,
                        }
                    });
                }
                Err(_) => {
                    if let Ok(mut blocked) = blocked.lock() {
                        blocked.insert((tab_id, connection));
                    }
                    let message = "Relation transaction acknowledgement was lost".into();
                    let _ = sender.send(if commit {
                        Action::RelationCommitFailed {
                            tab_id,
                            generation,
                            connection,
                            message,
                            unknown: true,
                        }
                    } else {
                        Action::RelationRollbackFailed {
                            tab_id,
                            generation,
                            connection,
                            message,
                            unknown: true,
                        }
                    });
                }
            }
        }));
    }

    fn ensure_relation_worker(
        &mut self,
        request: crate::db::mutation::RelationMutationRequest,
        cancel: tokio::sync::oneshot::Receiver<()>,
        reply: tokio::sync::oneshot::Sender<
            Result<crate::db::mutation::MutationResult, crate::db::transaction::TransactionError>,
        >,
    ) {
        let tab_id = request.tab_id;
        if let Some(entry) = self.relation_transactions.get(&tab_id) {
            let _ = entry
                .request_sender
                .send(TransactionRequest::RelationMutation {
                    request,
                    cancel,
                    reply,
                });
            return;
        }
        let (proxy, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let active = Arc::clone(&self.connection);
        let duckdb_sessions = Arc::clone(&self.duckdb_sessions);
        let sender = self.event_sender.clone();
        let connection = request.connection;
        let transaction_generation = request.edit_generation;
        let target = request.target.clone();
        let worker_target = target.clone();
        let console_id = tab_id;
        let worker_request = request.clone();
        let forced_close = ForcedCloseHandle::new();
        let worker_forced_close = forced_close.clone();
        let worker_handle = tokio::spawn(async move {
            let Some(mut database) =
                active_database_for_target(active.clone(), connection, &worker_target).await
            else {
                let _ = sender.send(Action::RelationTransactionStartFailed {
                    tab_id,
                    generation: request.edit_generation,
                    connection,
                    message: "No active database connection".into(),
                });
                let _ = sender.send(Action::RelationMutationFailed {
                    request: worker_request.clone(),
                    message: "No active database connection".into(),
                    diagnostic: None,
                });
                return crate::db::transaction::WorkerDisposition::Quarantine;
            };
            if database.kind() == crate::profile::DatabaseKind::DuckDb {
                let mut sessions = duckdb_sessions.lock().await;
                match sessions.console_session(
                    connection,
                    worker_target.clone(),
                    console_id,
                    database,
                ) {
                    Ok(session) => database = session,
                    Err(error) => {
                        let message = error.to_string();
                        let _ = sender.send(Action::RelationMutationFailed {
                            request: worker_request.clone(),
                            message: message.clone(),
                            diagnostic: None,
                        });
                        let _ = sender.send(Action::RelationTransactionStartFailed {
                            tab_id,
                            generation: request.edit_generation,
                            connection,
                            message,
                        });
                        return crate::db::transaction::WorkerDisposition::Quarantine;
                    }
                }
            }
            let invalidates = matches!(database, DatabaseConnection::Sqlite(_));
            let worker = match database
                .start_transaction_worker_with_forced_close(worker_forced_close)
                .await
            {
                Ok(worker) => worker,
                Err(error) => {
                    let _ = sender.send(Action::RelationTransactionStartFailed {
                        tab_id,
                        generation: request.edit_generation,
                        connection,
                        message: error.to_string(),
                    });
                    let _ = sender.send(Action::RelationMutationFailed {
                        request: worker_request.clone(),
                        message: error.to_string(),
                        diagnostic: None,
                    });
                    return crate::db::transaction::WorkerDisposition::Quarantine;
                }
            };
            let crate::runtime::transaction::TransactionWorkerHandle {
                requests,
                worker,
                readiness,
                ..
            } = worker;
            if let Ok(Ok(())) = readiness.await {
                let _ = sender.send(Action::RelationTransactionStarted {
                    tab_id,
                    generation: request.edit_generation,
                    connection,
                });
            } else {
                let _ = sender.send(Action::RelationTransactionStartFailed {
                    tab_id,
                    generation: request.edit_generation,
                    connection,
                    message: "Relation transaction could not be started".into(),
                });
                let _ = sender.send(Action::RelationMutationFailed {
                    request: worker_request.clone(),
                    message: "Relation transaction could not be started".into(),
                    diagnostic: None,
                });
                return crate::db::transaction::WorkerDisposition::Quarantine;
            }
            tokio::pin!(worker);
            loop {
                tokio::select! {
                    item = receiver.recv() => { let Some(item) = item else { break }; if requests.send(item).is_err() { break; } }
                    disposition = &mut worker => { let disposition = disposition.unwrap_or(crate::db::transaction::WorkerDisposition::Quarantine); if disposition == crate::db::transaction::WorkerDisposition::Quarantine && invalidates { handle_quarantined_connection(active.clone(), sender.clone(), connection).await; } return disposition; }
                }
            }
            worker
                .await
                .unwrap_or(crate::db::transaction::WorkerDisposition::Quarantine)
        });
        self.relation_transactions.insert(
            tab_id,
            ManualTransactionEntry {
                connection,
                target,
                console_id: tab_id,
                transaction_id: Uuid::new_v4(),
                transaction_generation,
                request_sender: proxy.clone(),
                worker_handle,
                cancellation_sender: None,
                forced_close_handle: forced_close,
            },
        );
        let _ = proxy.send(TransactionRequest::RelationMutation {
            request,
            cancel,
            reply,
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn manual_execute(
        &mut self,
        connection: ConnectionIdentity,
        target: ExecutionTarget,
        tab_id: Uuid,
        console_id: Uuid,
        query_generation: u64,
        transaction_generation: u64,
        sql: String,
    ) {
        self.reap_finished_manual_worker(tab_id);
        let (reply, result) = tokio::sync::oneshot::channel();
        let (cancel, cancel_receiver) = tokio::sync::oneshot::channel();
        let history_sql = sql.clone();
        let history_target = target.clone();
        self.ensure_manual_worker(
            connection,
            target,
            tab_id,
            console_id,
            query_generation,
            transaction_generation,
            None,
        );
        if let Some(entry) = self.manual_transactions.get_mut(&tab_id) {
            let execution_id = Uuid::new_v4();
            let operation_id = Uuid::new_v4();
            let transaction_id = entry.transaction_id;
            let recorder = self.history_recorder.clone();
            let history = crate::model::sql_history::ExecutionHistory {
                execution_id,
                operation_id,
                transaction_id: Some(transaction_id),
                sql: history_sql,
                status: crate::model::sql_history::HistoryExecutionStatus::Running,
                certainty: crate::model::sql_history::HistoryResultCertainty::Confirmed,
                transaction_outcome: crate::model::sql_history::HistoryTransactionOutcome::Pending,
                affected_rows: None,
                returned_rows: None,
                requested_at: chrono::Utc::now().timestamp_millis(),
                elapsed_millis: None,
                profile_id: Some(history_target.profile_id),
                database: Some(history_target.database.clone()),
                schema: history_target.schema.clone(),
                language: crate::model::sql_history::HistoryLanguage::Sql,
                mongo_command: None,
            };
            if let Some(recorder) = &recorder {
                let recorder = recorder.clone();
                let request_sender = entry.request_sender.clone();
                let request_sql = sql;
                self.background_tasks.push(tokio::spawn(async move {
                    let _ = recorder.start(history).await;
                    let _ = request_sender.send(TransactionRequest::Execute {
                        query_generation,
                        sql: request_sql,
                        cancel: cancel_receiver,
                        reply,
                    });
                }));
            } else {
                let _ = entry.request_sender.send(TransactionRequest::Execute {
                    query_generation,
                    sql,
                    cancel: cancel_receiver,
                    reply,
                });
            }
            entry.cancellation_sender = Some(cancel);
            let sender = self.event_sender.clone();
            self.query_tasks.insert(
                (tab_id, query_generation),
                tokio::spawn(async move {
                    match result.await {
                        Ok(Ok(outcome)) => {
                            if let Some(recorder) = &recorder {
                                let _ = recorder
                                    .finish_with_certainty(
                                        execution_id,
                                        crate::model::sql_history::HistoryExecutionStatus::Succeeded,
                                        crate::model::sql_history::HistoryResultCertainty::Confirmed,
                                        Some(outcome.result_sets.iter().map(|set| set.affected_rows).sum()),
                                        Some(outcome.stats.fetched_row_count),
                                        Some(outcome.stats.total().as_millis()),
                                    )
                                    .await;
                            }
                            let _ = sender.send(Action::ManualQueryFinished {
                                tab_id,
                                query_generation,
                                transaction_generation,
                                connection,
                                outcome,
                            });
                        }
                        Ok(Err(error)) => {
                            if let Some(recorder) = &recorder {
                                let status = if error.0 == "cancelled" {
                                    crate::model::sql_history::HistoryExecutionStatus::Cancelled
                                } else {
                                    crate::model::sql_history::HistoryExecutionStatus::Failed
                                };
                                let certainty = if error.0 == "cancelled" {
                                    crate::model::sql_history::HistoryResultCertainty::Unknown
                                } else {
                                    crate::model::sql_history::HistoryResultCertainty::Confirmed
                                };
                                let _ = recorder
                                    .finish_with_certainty(
                                        execution_id,
                                        status,
                                        certainty,
                                        None,
                                        None,
                                        None,
                                    )
                                    .await;
                            }
                            let _ = sender.send(Action::ManualQueryFailed {
                                tab_id,
                                query_generation,
                                transaction_generation,
                                connection,
                                message: error.relation_diagnostic().map_or_else(
                                    || error.0.clone(),
                                    |diagnostic| diagnostic.safe_message(),
                                ),
                            });
                        }
                        Err(_) => {
                            if let Some(recorder) = &recorder {
                                let _ = recorder
                                    .finish_with_certainty(
                                        execution_id,
                                        crate::model::sql_history::HistoryExecutionStatus::Interrupted,
                                        crate::model::sql_history::HistoryResultCertainty::Unknown,
                                        None,
                                        None,
                                        None,
                                    )
                                    .await;
                            }
                            let _ = sender.send(Action::ManualQueryFailed {
                                tab_id,
                                query_generation,
                                transaction_generation,
                                connection,
                                message: "Manual query acknowledgement was lost".to_owned(),
                            });
                        }
                    }
                }),
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn manual_execute_page(
        &mut self,
        connection: ConnectionIdentity,
        target: ExecutionTarget,
        tab_id: Uuid,
        console_id: Uuid,
        query_generation: u64,
        transaction_generation: u64,
        source_sql: String,
        dialect: crate::sql::SqlDialect,
        count_sql: String,
        page: crate::model::pagination::PageRequest,
    ) {
        self.reap_finished_manual_worker(tab_id);
        let (reply, result) = tokio::sync::oneshot::channel();
        self.ensure_manual_worker_page(
            connection,
            target,
            tab_id,
            console_id,
            query_generation,
            transaction_generation,
            source_sql,
            dialect,
            count_sql,
            page,
            reply,
        );
        let sender = self.event_sender.clone();
        self.query_tasks.insert(
            (tab_id, query_generation),
            tokio::spawn(async move {
                match result.await {
                    Ok(Ok((outcome, pagination))) => {
                        let _ = sender.send(Action::ManualQueryPageFinished {
                            tab_id,
                            query_generation,
                            transaction_generation,
                            connection,
                            outcome,
                            pagination,
                        });
                    }
                    Ok(Err(error)) => {
                        let _ = sender.send(Action::ManualQueryPageFailed {
                            tab_id,
                            query_generation,
                            transaction_generation,
                            connection,
                            message: error.relation_diagnostic().map_or_else(
                                || error.0.clone(),
                                |diagnostic| diagnostic.safe_message(),
                            ),
                        });
                    }
                    Err(_) => {
                        let _ = sender.send(Action::ManualQueryPageFailed {
                            tab_id,
                            query_generation,
                            transaction_generation,
                            connection,
                            message: "Manual query acknowledgement was lost".into(),
                        });
                    }
                }
            }),
        );
    }

    fn manual_commit(
        &mut self,
        connection: ConnectionIdentity,
        tab_id: Uuid,
        query_generation: u64,
        transaction_generation: u64,
    ) {
        self.reap_finished_manual_worker(tab_id);
        let Some(entry) = self.manual_transactions.get(&tab_id) else {
            return;
        };
        let (reply, result) = tokio::sync::oneshot::channel();
        if entry
            .request_sender
            .send(TransactionRequest::Commit { reply })
            .is_err()
        {
            let _ = self.event_sender.send(Action::ManualCommitFailed {
                tab_id,
                query_generation,
                transaction_generation,
                connection,
                message: "Commit acknowledgement was lost".to_owned(),
                unknown: true,
            });
            return;
        }
        let sender = self.event_sender.clone();
        let recorder = self.history_recorder.clone();
        let transaction_id = entry.transaction_id;
        self.background_tasks.push(tokio::spawn(async move {
            match result.await {
                Ok(Ok(())) => {
                    if let Some(recorder) = &recorder {
                        let _ = recorder
                            .resolve_transaction(
                                transaction_id,
                                crate::model::sql_history::HistoryTransactionOutcome::Committed,
                            )
                            .await;
                    }
                    let _ = sender.send(Action::ManualCommitted {
                        tab_id,
                        query_generation,
                        transaction_generation,
                        connection,
                    });
                }
                Ok(Err(error)) => {
                    let unknown = error.relation_diagnostic().is_some_and(|diagnostic| {
                        diagnostic.category == crate::db::transaction::RelationMutationCategory::ConnectionUnknown
                    });
                    let _ = sender.send(Action::ManualCommitFailed {
                        tab_id,
                        query_generation,
                        transaction_generation,
                        connection,
                        message: error.relation_diagnostic().map_or_else(
                            || error.0.clone(),
                            |diagnostic| diagnostic.safe_message(),
                        ),
                        unknown,
                    });
                }
                Err(_) => {
                    let _ = sender.send(Action::ManualCommitFailed {
                        tab_id,
                        query_generation,
                        transaction_generation,
                        connection,
                        message: "Commit acknowledgement was lost".to_owned(),
                        unknown: true,
                    });
                }
            }
        }));
    }

    fn manual_rollback(
        &mut self,
        connection: ConnectionIdentity,
        tab_id: Uuid,
        query_generation: u64,
        transaction_generation: u64,
    ) {
        self.reap_finished_manual_worker(tab_id);
        let Some(entry) = self.manual_transactions.get(&tab_id) else {
            return;
        };
        let (reply, result) = tokio::sync::oneshot::channel();
        if entry
            .request_sender
            .send(TransactionRequest::Rollback { reply })
            .is_err()
        {
            let _ = self.event_sender.send(Action::ManualRollbackFailed {
                tab_id,
                query_generation,
                transaction_generation,
                connection,
                message: "Rollback acknowledgement was lost".to_owned(),
                unknown: true,
            });
            return;
        }
        let sender = self.event_sender.clone();
        let recorder = self.history_recorder.clone();
        let transaction_id = entry.transaction_id;
        self.background_tasks.push(tokio::spawn(async move {
            match result.await {
                Ok(Ok(())) => {
                    if let Some(recorder) = &recorder {
                        let _ = recorder
                            .resolve_transaction(
                                transaction_id,
                                crate::model::sql_history::HistoryTransactionOutcome::RolledBack,
                            )
                            .await;
                    }
                    let _ = sender.send(Action::ManualRolledBack {
                        tab_id,
                        query_generation,
                        transaction_generation,
                        connection,
                    });
                }
                Ok(Err(error)) => {
                    let _ = sender.send(Action::ManualRollbackFailed {
                        tab_id,
                        query_generation,
                        transaction_generation,
                        connection,
                        message: error.relation_diagnostic().map_or_else(
                            || error.0.clone(),
                            |diagnostic| diagnostic.safe_message(),
                        ),
                        unknown: false,
                    });
                }
                Err(_) => {
                    let _ = sender.send(Action::ManualRollbackFailed {
                        tab_id,
                        query_generation,
                        transaction_generation,
                        connection,
                        message: "Rollback acknowledgement was lost".to_owned(),
                        unknown: true,
                    });
                }
            }
        }));
    }

    #[allow(clippy::too_many_arguments)]
    fn ensure_manual_worker_page(
        &mut self,
        connection: ConnectionIdentity,
        target: ExecutionTarget,
        tab_id: Uuid,
        console_id: Uuid,
        _query_generation: u64,
        transaction_generation: u64,
        source_sql: String,
        dialect: crate::sql::SqlDialect,
        count_sql: String,
        page: crate::model::pagination::PageRequest,
        reply: tokio::sync::oneshot::Sender<
            Result<
                (
                    crate::db::query::QueryOutcome,
                    crate::model::pagination::ResultPagination,
                ),
                crate::db::transaction::TransactionError,
            >,
        >,
    ) {
        let Some(entry) = self.manual_transactions.get_mut(&tab_id) else {
            let _ = reply.send(Err(crate::db::transaction::TransactionError(
                "Manual transaction worker is not active".into(),
            )));
            return;
        };
        if entry.connection != connection
            || entry.target != target
            || entry.console_id != console_id
            || entry.transaction_generation != transaction_generation
        {
            let _ = reply.send(Err(crate::db::transaction::TransactionError(
                "Manual transaction does not match the execution target".into(),
            )));
            return;
        }
        let (cancel, cancellation) = tokio::sync::oneshot::channel();
        if entry
            .request_sender
            .send(TransactionRequest::Page {
                source_sql,
                dialect,
                count_sql,
                page,
                cancel: cancellation,
                reply,
            })
            .is_ok()
        {
            entry.cancellation_sender = Some(cancel);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn ensure_manual_worker(
        &mut self,
        connection: ConnectionIdentity,
        target: ExecutionTarget,
        tab_id: Uuid,
        console_id: Uuid,
        query_generation: u64,
        transaction_generation: u64,
        request: Option<(
            String,
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<
                Result<crate::db::query::QueryOutcome, crate::db::transaction::TransactionError>,
            >,
        )>,
    ) {
        if let Some(entry) = self.manual_transactions.get(&tab_id) {
            let matches = entry.connection == connection
                && entry.target == target
                && entry.console_id == console_id
                && entry.transaction_generation == transaction_generation;
            match (matches, request) {
                (true, Some((sql, cancel, reply))) => {
                    let _ = entry.request_sender.send(TransactionRequest::Execute {
                        query_generation,
                        sql,
                        cancel,
                        reply,
                    });
                }
                (true, None) => {}
                (false, Some((_sql, _cancel, reply))) => {
                    let message = "Manual transaction does not match the execution target";
                    let _ = reply.send(Err(crate::db::transaction::TransactionError(
                        message.to_owned(),
                    )));
                }
                (false, None) => {
                    let _ = self.event_sender.send(Action::ManualStartFailed {
                        tab_id,
                        query_generation,
                        transaction_generation,
                        connection,
                        message: "Manual transaction does not match the execution target"
                            .to_owned(),
                    });
                }
            }
            return;
        }
        let (proxy, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let active_connection = Arc::clone(&self.connection);
        let duckdb_sessions = Arc::clone(&self.duckdb_sessions);
        let sender = self.event_sender.clone();
        let worker_target = target.clone();
        let forced_close = ForcedCloseHandle::new();
        let transaction_id = Uuid::new_v4();
        let worker_forced_close = forced_close.clone();
        let worker_handle = tokio::spawn(async move {
            let duckdb_owner = duckdb_sessions.lock().await.root(connection);
            let active_database = active_database_for_target(
                Arc::clone(&active_connection),
                connection,
                &worker_target,
            )
            .await;
            let database = if let Some(active_database) = active_database {
                duckdb_sessions
                    .lock()
                    .await
                    .console_session(
                        connection,
                        worker_target.clone(),
                        console_id,
                        active_database,
                    )
                    .ok()
            } else if let Some(owner) = duckdb_owner {
                duckdb_sessions
                    .lock()
                    .await
                    .console_session(connection, worker_target.clone(), console_id, owner)
                    .ok()
            } else {
                None
            };
            let Some(database) = database else {
                let _ = sender.send(Action::ManualStartFailed {
                    tab_id,
                    query_generation,
                    transaction_generation,
                    connection,
                    message: "No active database connection".to_owned(),
                });
                return crate::db::transaction::WorkerDisposition::Quarantine;
            };
            let quarantine_invalidates_connection = match &database {
                DatabaseConnection::Sqlite(_) => true,
                DatabaseConnection::Postgres(_)
                | DatabaseConnection::CockroachDb(_)
                | DatabaseConnection::MySql(_)
                | DatabaseConnection::MariaDb(_)
                | DatabaseConnection::TiDb(_)
                | DatabaseConnection::Oracle(_)
                | DatabaseConnection::SqlServer(_)
                | DatabaseConnection::Redis(_)
                | DatabaseConnection::MongoDb(_) => false,
                DatabaseConnection::ClickHouse(_)
                | DatabaseConnection::Snowflake(_)
                | DatabaseConnection::BigQuery(_)
                | DatabaseConnection::OpenSearch(_)
                | DatabaseConnection::Elasticsearch(_) => false,
                DatabaseConnection::DuckDb(_) => false,
            };
            let worker = match database
                .start_transaction_worker_with_forced_close(worker_forced_close)
                .await
            {
                Ok(worker) => worker,
                Err(error) => {
                    let _ = sender.send(Action::ManualStartFailed {
                        tab_id,
                        query_generation,
                        transaction_generation,
                        connection,
                        message: error.to_string(),
                    });
                    return crate::db::transaction::WorkerDisposition::Quarantine;
                }
            };
            let crate::runtime::transaction::TransactionWorkerHandle {
                requests, worker, ..
            } = worker;
            let _ = sender.send(Action::ManualStarted {
                tab_id,
                query_generation,
                transaction_generation,
                connection,
            });
            tokio::pin!(worker);
            loop {
                tokio::select! {
                    request = receiver.recv() => {
                        let Some(request) = request else { break };
                        if requests.send(request).is_err() { break; }
                    }
                    disposition = &mut worker => {
                        let disposition = disposition.unwrap_or(crate::db::transaction::WorkerDisposition::Quarantine);
                        if disposition == crate::db::transaction::WorkerDisposition::ImplicitlyEnded {
                            let _ = sender.send(Action::ManualImplicitlyEnded { tab_id, query_generation, transaction_generation, connection });
                        }
                        if disposition == crate::db::transaction::WorkerDisposition::Quarantine
                            && quarantine_invalidates_connection
                        {
                            handle_quarantined_connection(
                                Arc::clone(&active_connection),
                                sender.clone(),
                                connection,
                            )
                            .await;
                        }
                        return disposition;
                    }
                }
            }
            let disposition = worker
                .await
                .unwrap_or(crate::db::transaction::WorkerDisposition::Quarantine);
            if disposition == crate::db::transaction::WorkerDisposition::Quarantine
                && quarantine_invalidates_connection
            {
                handle_quarantined_connection(Arc::clone(&active_connection), sender, connection)
                    .await;
            }
            disposition
        });
        self.manual_transactions.insert(
            tab_id,
            ManualTransactionEntry {
                connection,
                target,
                console_id,
                transaction_id,
                transaction_generation,
                request_sender: proxy,
                worker_handle,
                cancellation_sender: None,
                forced_close_handle: forced_close,
            },
        );
        if let Some((sql, cancel, reply)) = request
            && let Some(entry) = self.manual_transactions.get(&tab_id)
        {
            let _ = entry.request_sender.send(TransactionRequest::Execute {
                query_generation,
                sql,
                cancel,
                reply,
            });
        }
    }

    fn reap_finished_manual_worker(&mut self, tab_id: Uuid) {
        reap_finished_manual_worker(&mut self.manual_transactions, tab_id);
    }

    pub async fn shutdown(mut self) {
        self.shutdown_data_operations().await;
        self.profile_test_cancellation.cancel();
        self.profile_discovery_cancellation.cancel();
        self.connection_attempts
            .lock()
            .expect("connection attempt mutex poisoned")
            .cancel_all();
        if let Some(task) = self.update_startup_task.take() {
            task.abort();
            let _ = task.await;
        }
        if let Some(task) = self.update_check_task.take() {
            task.abort();
            let _ = task.await;
        }
        if let Some(task) = self.update_install_task.take() {
            task.abort();
            let _ = task.await;
        }
        for (_, task) in self.relation_tasks.drain() {
            task.abort();
            let _ = task.await;
        }
        for (_, task) in self.principal_tasks.drain() {
            task.abort();
            let _ = task.await;
        }
        for (_, task) in self.principal_details_tasks.drain() {
            task.abort();
            let _ = task.await;
        }
        for (_, (_, operation)) in self
            .duckdb_query_interrupts
            .lock()
            .expect("DuckDB operation registry poisoned")
            .drain()
        {
            operation.cancel();
        }
        for (_, cancel) in self
            .bigquery_cancellations
            .lock()
            .expect("BigQuery cancellation registry poisoned")
            .values()
        {
            cancel.cancel();
        }
        for (key, task) in self.query_tasks.drain() {
            let is_bigquery = self
                .bigquery_cancellations
                .lock()
                .expect("BigQuery cancellation registry poisoned")
                .contains_key(&key);
            if !is_bigquery
                && !self
                    .duckdb_query_generations
                    .lock()
                    .expect("DuckDB query registry poisoned")
                    .contains(&key)
            {
                task.abort();
            }
            let _ = task.await;
        }
        for (_, (_, _, task)) in self.catalog_search_tasks.drain() {
            task.abort();
            let _ = task.await;
        }
        abort_and_await_tasks(self.background_tasks.drain(..)).await;
        let mut database_tasks = Vec::new();
        database_tasks.extend(self.catalog_drop_plan_tasks.drain().map(|(_, task)| task));
        database_tasks.extend(
            self.catalog_drop_execute_tasks
                .drain()
                .map(|(_, task)| task),
        );
        database_tasks.extend(self.catalog_mutation_tasks.drain().map(|(_, task)| task));
        database_tasks.extend(self.redis_mutation_tasks.drain().map(|(_, task)| task));
        database_tasks.extend(self.dashboard_metric_tasks.drain().map(|(_, task)| task));
        database_tasks.extend(self.dashboard_metadata_tasks.drain().map(|(_, task)| task));
        database_tasks.extend(self.dashboard_process_tasks.drain().map(|(_, task)| task));
        database_tasks.extend(self.completion_tasks.drain().map(|(_, task)| task));
        database_tasks.extend(self.diagnostic_tasks.drain().map(|(_, task)| task));
        abort_and_await_tasks(database_tasks).await;
        if let Ok(mut workers) = self.mongo_transaction_workers.lock() {
            // The user has already chosen Abandon in the quit review. Dropping
            // these senders releases local session handles without claiming a
            // confirmed server-side abort or sending a commit.
            workers.clear();
        }
        if let Some(queue) = self.workspace_save.as_mut()
            && let Some(task) = queue.active.take()
        {
            let _ = task.await;
        }
        for task in self.profile_tasks.drain(..) {
            let _ = task.await;
        }
        for (_, entry) in self.manual_transactions.drain() {
            let _ = entry
                .request_sender
                .send(crate::db::transaction::TransactionRequest::Shutdown);
            let forced_close = entry.forced_close_handle.clone();
            let mut worker = entry.worker_handle;
            if timeout(Duration::from_secs(2), &mut worker).await.is_err() {
                worker.abort();
                let _ = worker.await;
                let _ = timeout(Duration::from_secs(2), async {
                    while !forced_close.completed() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await;
            }
        }
        for (_, entry) in self.relation_transactions.drain() {
            shutdown_transaction_entry(entry).await;
        }
        let databases = self
            .connection
            .lock()
            .await
            .drain()
            .map(|(_, connection)| connection.database)
            .collect::<Vec<_>>();
        let mongo_adapters = databases
            .iter()
            .filter_map(|database| match database {
                DatabaseConnection::MongoDb(adapter) => Some(adapter.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        let close_mongo = async move {
            futures_util::future::join_all(
                mongo_adapters
                    .into_iter()
                    .map(|adapter| adapter.close_until(deadline)),
            )
            .await;
        };
        let close_other = async move {
            for database in databases {
                if !matches!(database, DatabaseConnection::MongoDb(_)) {
                    database.close().await;
                }
            }
        };
        tokio::join!(close_mongo, close_other);
        for database in self.duckdb_sessions.lock().await.remove_all() {
            database.close().await;
        }
        let _ = timeout(CONNECTOR_SHUTDOWN_TIMEOUT, self.connector.shutdown()).await;
        if let Some(recorder) = self.history_recorder.take() {
            let _ = recorder.flush().await;
            let _ = recorder.shutdown().await;
        }
    }
}

async fn abort_and_await_tasks(tasks: impl IntoIterator<Item = JoinHandle<()>>) {
    let tasks = tasks.into_iter().collect::<Vec<_>>();
    for task in &tasks {
        task.abort();
    }
    for task in tasks {
        let _ = task.await;
    }
}

fn catalog_drop_requires_cascade(
    database_kind: crate::profile::DatabaseKind,
    plan: &crate::db::catalog_drop::CatalogDropPlan,
    error: &DatabaseError,
) -> bool {
    database_kind == crate::profile::DatabaseKind::Postgres
        && plan.kind == crate::db::catalog::CatalogKind::Schema
        && plan.behavior() == crate::db::catalog_drop::CatalogDropBehavior::Restrict
        && error.code.as_deref() == Some("2BP01")
}

async fn shutdown_transaction_entry(entry: ManualTransactionEntry) {
    let _ = entry
        .request_sender
        .send(crate::db::transaction::TransactionRequest::Shutdown);
    let forced_close = entry.forced_close_handle.clone();
    let mut worker = entry.worker_handle;
    if timeout(Duration::from_secs(2), &mut worker).await.is_err() {
        worker.abort();
        let _ = worker.await;
        let _ = timeout(Duration::from_secs(2), async {
            while !forced_close.completed() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
    }
}

fn reconcile_known_relations(
    known_relations: &StdMutex<HashSet<(ConnectionIdentity, crate::db::catalog::CatalogId)>>,
    known_relation_targets: &StdMutex<
        HashMap<
            (ConnectionIdentity, crate::db::catalog::CatalogId),
            crate::db::catalog::CatalogTarget,
        >,
    >,
    request: &crate::db::catalog::CatalogRequest,
    page: &crate::db::catalog::CatalogPage,
) {
    let Some(relation_target) = relation_target_for(&request.key.target) else {
        return;
    };
    let Some(mut known) = known_relations.lock().ok() else {
        return;
    };
    let Some(mut targets) = known_relation_targets.lock().ok() else {
        return;
    };
    // A relation-children response is only admissible while its owning relation
    // is still known for this connection. This prevents a delayed response for
    // an old OID from re-opening the old identity after a replacement page wins.
    if matches!(
        request.key.target,
        crate::db::catalog::CatalogTarget::RelationChildren { .. }
    ) && !known.contains(&(request.key.connection, relation_target.clone()))
    {
        return;
    }
    if request.key.cursor.is_none() {
        let stale = targets
            .iter()
            .filter(|(key, target)| {
                key.0 == request.key.connection && **target == request.key.target
            })
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        for key in stale {
            known.remove(&key);
            targets.remove(&key);
        }
    }
    for entry in page.entries.iter().filter(|entry| entry.kind.is_relation()) {
        let key = (request.key.connection, entry.id.clone());
        known.insert(key.clone());
        targets.insert(key, request.key.target.clone());
    }
}

fn reconcile_catalog_relation(
    known_relations: &StdMutex<HashSet<(ConnectionIdentity, crate::db::catalog::CatalogId)>>,
    known_relation_targets: &StdMutex<
        HashMap<
            (ConnectionIdentity, crate::db::catalog::CatalogId),
            crate::db::catalog::CatalogTarget,
        >,
    >,
    connection: ConnectionIdentity,
    old_relation: crate::db::catalog::CatalogId,
    new_relation: crate::db::catalog::CatalogId,
) {
    let Ok(mut known) = known_relations.lock() else {
        return;
    };
    let Ok(mut targets) = known_relation_targets.lock() else {
        return;
    };
    let old_key = (connection, old_relation);
    let target = targets.remove(&old_key);
    known.remove(&old_key);
    let new_key = (connection, new_relation);
    known.insert(new_key.clone());
    if let Some(target) = target {
        targets.insert(new_key, target);
    }
}

fn relation_target_for(
    target: &crate::db::catalog::CatalogTarget,
) -> Option<crate::db::catalog::CatalogId> {
    match target {
        crate::db::catalog::CatalogTarget::Objects { schema, group }
            if [
                crate::db::catalog::ObjectGroup::Tables,
                crate::db::catalog::ObjectGroup::Views,
                crate::db::catalog::ObjectGroup::MaterializedViews,
            ]
            .contains(group) =>
        {
            Some(schema.clone())
        }
        crate::db::catalog::CatalogTarget::ProjectionChildren { table } => Some(table.clone()),
        crate::db::catalog::CatalogTarget::RelationChildren { relation } => Some(relation.clone()),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_catalog_drop_on_maintenance(
    plan: crate::db::catalog_drop::CatalogDropPlan,
    maintenance_database: String,
    connector: DatabaseConnector,
    connection: Arc<Mutex<HashMap<ConnectionKey, ActiveConnection>>>,
    registry: Arc<Mutex<ProfileRegistry>>,
    secret_store: Arc<dyn SecretStore>,
    local_credential_store: LocalCredentialStore,
    sender: mpsc::UnboundedSender<Action>,
) {
    if let Err(error) = plan.validate() {
        let _ = sender.send(Action::CatalogDropFailed {
            plan,
            message: error.to_string(),
        });
        return;
    }
    let profile = registry
        .lock()
        .await
        .profiles
        .get(&plan.request.connection.profile_id)
        .cloned();
    let Some(profile) = profile else {
        let _ = sender.send(Action::CatalogDropFailed {
            plan,
            message: "catalog drop profile is no longer active".to_owned(),
        });
        return;
    };
    if profile.read_only {
        let _ = sender.send(Action::CatalogDropFailed {
            plan,
            message: "catalog drop is unavailable on a read-only profile".to_owned(),
        });
        return;
    }
    let target = ExecutionTarget {
        profile_id: profile.id,
        database: maintenance_database,
        schema: None,
    };
    if !target.is_valid(&profile) {
        let _ = sender.send(Action::CatalogDropFailed {
            plan,
            message: "catalog drop maintenance database is invalid for this profile".to_owned(),
        });
        return;
    }
    let password =
        match resolve_profile_password(&registry, &secret_store, &local_credential_store, &profile)
            .await
        {
            Ok(password) => password,
            Err(error) => {
                let _ = sender.send(Action::CatalogDropFailed {
                    plan,
                    message: sanitize_terminal_text(&error.to_string()),
                });
                return;
            }
        };
    let maintenance = match connector
        .connect_target(&profile, password.as_ref(), &target)
        .await
    {
        Ok(database) => database,
        Err(error) => {
            let _ = sender.send(Action::CatalogDropFailed {
                plan,
                message: format!(
                    "unable to connect to PostgreSQL maintenance database: {}",
                    sanitize_terminal_text(&error.to_string())
                ),
            });
            return;
        }
    };
    let expected = plan.request.connection;
    let active = {
        let mut guard = connection.lock().await;
        guard
            .keys()
            .find(|key| key.identity == expected)
            .cloned()
            .and_then(|key| guard.remove(&key))
    };
    let Some(active) = active else {
        maintenance.close().await;
        let _ = sender.send(Action::CatalogDropFailed {
            plan,
            message: "catalog drop connection is no longer active".to_owned(),
        });
        return;
    };
    active.database.close().await;
    match maintenance.execute(plan.sql()).await {
        Ok(outcome) => {
            let _ = sender.send(Action::CatalogDropSucceeded {
                plan: plan.clone(),
                outcome,
            });
        }
        Err(error) => {
            let _ = sender.send(Action::CatalogDropFailed {
                plan: plan.clone(),
                message: sanitize_terminal_text(&error.to_string()),
            });
        }
    }
    let _ = sender.send(Action::DisconnectCompleted {
        connection: expected,
    });
    maintenance.close().await;
}

async fn execute_clickhouse_database_drop(
    plan: crate::db::catalog_drop::CatalogDropPlan,
    maintenance_database: String,
    connector: DatabaseConnector,
    registry: Arc<Mutex<ProfileRegistry>>,
    secret_store: Arc<dyn SecretStore>,
    local_credential_store: LocalCredentialStore,
    sender: mpsc::UnboundedSender<Action>,
) {
    if let Err(error) = plan.validate() {
        let _ = sender.send(Action::CatalogDropFailed {
            plan,
            message: error.to_string(),
        });
        return;
    }
    let profile = registry
        .lock()
        .await
        .profiles
        .get(&plan.request.connection.profile_id)
        .cloned();
    let Some(profile) = profile.filter(|profile| {
        profile.kind == crate::profile::DatabaseKind::ClickHouse && !profile.read_only
    }) else {
        let _ = sender.send(Action::CatalogDropFailed {
            plan,
            message: "ClickHouse drop profile is unavailable or read-only".into(),
        });
        return;
    };
    let target = ExecutionTarget {
        profile_id: profile.id,
        database: maintenance_database.clone(),
        schema: Some(maintenance_database.clone()),
    };
    if !target.is_valid(&profile)
        || maintenance_database == profile.database.as_deref().unwrap_or("default")
            && maintenance_database == plan.object.native_path[0]
    {
        let _ = sender.send(Action::CatalogDropFailed {
            plan,
            message: "ClickHouse database drop requires a distinct valid maintenance database"
                .into(),
        });
        return;
    }
    let password =
        match resolve_profile_password(&registry, &secret_store, &local_credential_store, &profile)
            .await
        {
            Ok(password) => password,
            Err(error) => {
                let _ = sender.send(Action::CatalogDropFailed {
                    plan,
                    message: sanitize_terminal_text(&error.to_string()),
                });
                return;
            }
        };
    let database = match connector
        .connect_target(&profile, password.as_ref(), &target)
        .await
    {
        Ok(database) => database,
        Err(error) => {
            let _ = sender.send(Action::CatalogDropFailed {
                plan,
                message: sanitize_terminal_text(&error.to_string()),
            });
            return;
        }
    };
    match database.execute(plan.sql()).await {
        Ok(outcome) => {
            let _ = sender.send(Action::CatalogDropSucceeded { plan, outcome });
        }
        Err(error) => {
            let _ = sender.send(Action::CatalogDropFailed {
                plan,
                message: format!(
                    "ClickHouse database drop outcome may be unknown: {}",
                    sanitize_terminal_text(&error.to_string())
                ),
            });
        }
    }
    database.close().await;
}

fn count_from_outcome(
    outcome: &crate::db::query::QueryOutcome,
) -> std::result::Result<u64, crate::db::transaction::TransactionError> {
    let value = outcome
        .result_sets
        .first()
        .and_then(|set| set.rows.first())
        .and_then(|row| row.first())
        .ok_or_else(|| {
            crate::db::transaction::TransactionError("count query returned no count value".into())
        })?;
    match value {
        crate::db::value::CellValue::Integer(value) => (*value).try_into().map_err(|_| {
            crate::db::transaction::TransactionError("count query returned a negative value".into())
        }),
        crate::db::value::CellValue::Unsigned(value) => Ok(*value),
        _ => Err(crate::db::transaction::TransactionError(
            "count query returned a non-integer value".into(),
        )),
    }
}

struct SavedProfile {
    profile: ConnectionProfile,
    warning: Option<String>,
    change: ProfileChange,
}

async fn save_profile_transaction(
    registry: Arc<Mutex<ProfileRegistry>>,
    profile_store: ProfileStore,
    secret_store: Arc<dyn SecretStore>,
    local_credential_store: LocalCredentialStore,
    submission: ProfileSubmission,
) -> Result<SavedProfile, String> {
    let lock_store = profile_store.clone();
    let transaction_lock = task::spawn_blocking(move || {
        crate::persistence::profile_transaction::ProfileLock::acquire(lock_store.path())
    })
    .await
    .map_err(|_| "Profile transaction worker failed".to_owned())?
    .map_err(|error| {
        sanitize_terminal_text(&format!("Unable to save connection profiles: {error}"))
    })?;
    let snapshot = registry.lock().await.clone();
    let ProfileSubmission {
        mut profile,
        credential,
        ..
    } = submission;
    let profile_id = profile.id;
    let old_profile = snapshot.profiles.get(&profile_id).cloned();
    let expected_collection = snapshot.ordered_persisted_collection();
    let mut next = snapshot;
    let mut previous_secret = None;
    let mut warning = None;
    let credentials_changed = match &credential {
        CredentialUpdate::Preserve => false,
        CredentialUpdate::Session(_)
        | CredentialUpdate::Remember(_)
        | CredentialUpdate::LocalEncrypted(_)
        | CredentialUpdate::System(_) => true,
        CredentialUpdate::Forget => old_profile
            .as_ref()
            .is_some_and(|old| !matches!(old.credential_policy, CredentialPolicy::None)),
    };

    match credential {
        CredentialUpdate::Preserve => {
            profile.credential_policy = if let Some(old_profile) = old_profile.as_ref() {
                validate_secret_reference(old_profile)?;
                old_profile.credential_policy.clone()
            } else {
                CredentialPolicy::None
            };
        }
        CredentialUpdate::Session(password) => {
            if let Some(old_profile) = old_profile.as_ref()
                && old_profile.credential_policy.keyring_reference().is_some()
            {
                validate_secret_reference(old_profile)?;
                let previous = read_secret(&secret_store, profile_id)
                    .await
                    .map_err(|error| secret_error("Unable to read the previous password", error))?;
                delete_secret(&secret_store, profile_id)
                    .await
                    .map_err(|error| {
                        secret_error("Unable to forget the previous password", error)
                    })?;
                previous_secret = Some(previous);
            }
            profile.credential_policy = CredentialPolicy::Prompt;
            next.session_secrets.insert(profile_id, password);
        }
        CredentialUpdate::LocalEncrypted(password) => {
            let encrypted = local_credential_store
                .encrypt(profile_id, &password)
                .map_err(|error| {
                    sanitize_terminal_text(&format!(
                        "Unable to encrypt the local password: {error}"
                    ))
                })?;
            if let Some(old_profile) = old_profile.as_ref()
                && old_profile.credential_policy.keyring_reference().is_some()
            {
                validate_secret_reference(old_profile)?;
                let previous = read_secret(&secret_store, profile_id)
                    .await
                    .map_err(|error| secret_error("Unable to read the previous password", error))?;
                delete_secret(&secret_store, profile_id)
                    .await
                    .map_err(|error| {
                        secret_error("Unable to forget the previous password", error)
                    })?;
                previous_secret = Some(previous);
            }
            profile.credential_policy = CredentialPolicy::LocalEncrypted(encrypted);
            next.session_secrets.insert(profile_id, password);
        }
        CredentialUpdate::Remember(password) => {
            if let Some(old_profile) = old_profile.as_ref()
                && old_profile.credential_policy.keyring_reference().is_some()
            {
                validate_secret_reference(old_profile)?;
            }
            match remember_secret(&secret_store, profile_id, &password).await? {
                RememberResult::Stored { previous } => {
                    previous_secret = Some(previous);
                    profile.credential_policy = CredentialPolicy::System(keyring_ref(profile_id));
                }
                RememberResult::SessionOnly => {
                    profile.credential_policy = CredentialPolicy::Prompt;
                    warning = Some(
                        if old_profile.as_ref().is_some_and(|profile| {
                            profile.credential_policy.keyring_reference().is_some()
                        }) {
                            "Native password store is unavailable; the password is session-only and the previous stored password could not be removed"
                            .to_owned()
                        } else {
                            "Native password store is unavailable; the password is available for this session only"
                            .to_owned()
                        },
                    );
                }
            }
            next.session_secrets.insert(profile_id, password);
        }
        CredentialUpdate::System(password) => {
            if let Some(old_profile) = old_profile.as_ref()
                && old_profile.credential_policy.keyring_reference().is_some()
            {
                validate_secret_reference(old_profile)?;
            }
            match remember_secret(&secret_store, profile_id, &password).await? {
                RememberResult::Stored { previous } => {
                    previous_secret = Some(previous);
                    profile.credential_policy = CredentialPolicy::System(keyring_ref(profile_id));
                }
                RememberResult::SessionOnly => {
                    profile.credential_policy = CredentialPolicy::LocalEncrypted(
                        local_credential_store
                            .encrypt(profile_id, &password)
                            .map_err(|error| {
                                sanitize_terminal_text(&format!(
                                    "Unable to encrypt the local password after native store failure: {error}"
                                ))
                            })?,
                    );
                    warning = Some(
                        "Native password store is unavailable; the password was saved using local encryption"
                            .to_owned(),
                    );
                }
            }
            next.session_secrets.insert(profile_id, password);
        }
        CredentialUpdate::Forget => {
            if let Some(old_profile) = old_profile.as_ref()
                && old_profile.credential_policy.keyring_reference().is_some()
            {
                validate_secret_reference(old_profile)?;
                let previous = read_secret(&secret_store, profile_id)
                    .await
                    .map_err(|error| secret_error("Unable to read the previous password", error))?;
                delete_secret(&secret_store, profile_id)
                    .await
                    .map_err(|error| secret_error("Unable to forget the password", error))?;
                previous_secret = Some(previous);
            }
            profile.credential_policy = CredentialPolicy::None;
            next.session_secrets.remove(&profile_id);
        }
    }

    let change = ProfileChange {
        connection_settings_changed: old_profile.as_ref().is_none_or(|old| {
            old.kind != profile.kind
                || old.host != profile.host
                || old.port != profile.port
                || old.user != profile.user
                || old.database != profile.database
                || old.default_schema != profile.default_schema
                || old.sqlite_path != profile.sqlite_path
                || old.snowflake_options != profile.snowflake_options
                || old.bigquery_options != profile.bigquery_options
                || (matches!(
                    profile.kind,
                    crate::profile::DatabaseKind::Snowflake
                        | crate::profile::DatabaseKind::BigQuery
                ) && old.catalog_scope != profile.catalog_scope)
                || old.ssl_mode != profile.ssl_mode
                || old.elasticsearch_options != profile.elasticsearch_options
                || old.opensearch_options != profile.opensearch_options
                || old.ssh != profile.ssh
                || ((profile.kind.is_search_rest()
                    || profile.kind == crate::profile::DatabaseKind::BigQuery)
                    && old.read_only != profile.read_only)
                || old.pg_options != profile.pg_options
        }),
        catalog_scope_changed: old_profile
            .as_ref()
            .is_none_or(|old| old.catalog_scope != profile.catalog_scope),
        display_only_changed: old_profile.as_ref().is_none_or(|old| {
            old.name != profile.name
                || (!profile.kind.is_search_rest()
                    && profile.kind != crate::profile::DatabaseKind::BigQuery
                    && old.read_only != profile.read_only)
                || old.environment != profile.environment
        }),
        credentials_changed,
    };

    if !next.order.contains(&profile_id) {
        next.order.push(profile_id);
    }
    next.profiles.insert(profile_id, profile.clone());
    *next.revisions.entry(profile_id).or_default() += 1;
    next.persisted.insert(profile_id);
    let collection = next.ordered_persisted_collection();
    if let Err(primary) = save_profiles_with_lock(
        profile_store,
        expected_collection,
        collection,
        transaction_lock.clone(),
    )
    .await
    {
        return Err(
            rollback_after_failure(&secret_store, profile_id, previous_secret, primary).await,
        );
    }

    *registry.lock().await = next;
    Ok(SavedProfile {
        profile,
        warning,
        change,
    })
}

async fn delete_profile_transaction(
    registry: Arc<Mutex<ProfileRegistry>>,
    profile_store: ProfileStore,
    secret_store: Arc<dyn SecretStore>,
    connection: Arc<Mutex<HashMap<ConnectionKey, ActiveConnection>>>,
    profile_id: Uuid,
) -> Result<Option<ConnectionIdentity>, String> {
    let lock_store = profile_store.clone();
    let transaction_lock = task::spawn_blocking(move || {
        crate::persistence::profile_transaction::ProfileLock::acquire(lock_store.path())
    })
    .await
    .map_err(|_| "Profile transaction worker failed".to_owned())?
    .map_err(|error| {
        sanitize_terminal_text(&format!("Unable to save connection profiles: {error}"))
    })?;
    let snapshot = registry.lock().await.clone();
    let profile = snapshot
        .profiles
        .get(&profile_id)
        .cloned()
        .ok_or_else(|| "Connection profile no longer exists".to_owned())?;
    let expected_collection = snapshot.ordered_persisted_collection();
    let mut previous_secret = None;
    if profile.credential_policy.keyring_reference().is_some() {
        validate_secret_reference(&profile)?;
        let previous = read_secret(&secret_store, profile_id)
            .await
            .map_err(|error| secret_error("Unable to read the stored password", error))?;
        delete_secret(&secret_store, profile_id)
            .await
            .map_err(|error| secret_error("Unable to delete the stored password", error))?;
        previous_secret = Some(previous);
    }

    let mut next = snapshot;
    next.order.retain(|id| *id != profile_id);
    next.profiles.remove(&profile_id);
    next.revisions.remove(&profile_id);
    let was_persisted = next.persisted.remove(&profile_id);
    next.session_secrets.remove(&profile_id);
    if next.startup_password_profile == Some(profile_id) {
        next.startup_password_profile = None;
        next.startup_password = None;
    }

    if was_persisted {
        let collection = next.ordered_persisted_collection();
        if let Err(primary) = save_profiles_with_lock(
            profile_store,
            expected_collection,
            collection,
            transaction_lock.clone(),
        )
        .await
        {
            return Err(rollback_after_failure(
                &secret_store,
                profile_id,
                previous_secret,
                primary,
            )
            .await);
        }
    }

    let active_connection = connection
        .lock()
        .await
        .iter()
        .find(|(key, _)| key.identity.profile_id == profile_id)
        .map(|(key, _)| key.identity);
    *registry.lock().await = next;
    Ok(active_connection)
}

impl ProfileRegistry {
    fn ordered_collection(&self) -> ProfileCollection {
        ProfileCollection {
            groups: self.groups.clone(),
            profiles: self
                .order
                .iter()
                .filter_map(|profile_id| self.profiles.get(profile_id).cloned())
                .collect(),
        }
    }

    fn ordered_persisted_profiles(&self) -> Vec<ConnectionProfile> {
        let mut seen = HashSet::new();
        self.order
            .iter()
            .filter(|profile_id| self.persisted.contains(profile_id))
            .filter(|profile_id| seen.insert(**profile_id))
            .filter_map(|profile_id| self.profiles.get(profile_id).cloned())
            .collect()
    }

    fn ordered_persisted_collection(&self) -> ProfileCollection {
        ProfileCollection {
            groups: self.groups.clone(),
            profiles: self.ordered_persisted_profiles(),
        }
    }
}

enum RememberResult {
    Stored { previous: Option<SecretString> },
    SessionOnly,
}

async fn remember_secret(
    secret_store: &Arc<dyn SecretStore>,
    profile_id: Uuid,
    password: &SecretString,
) -> Result<RememberResult, String> {
    match secret_store.available().await {
        Ok(()) => {}
        Err(error) if secret_store_unavailable(error) => return Ok(RememberResult::SessionOnly),
        Err(error) => {
            return Err(secret_error(
                "Unable to access the native password store",
                error,
            ));
        }
    }
    let previous = match read_secret(secret_store, profile_id).await {
        Ok(previous) => previous,
        Err(error) if secret_store_unavailable(error) => return Ok(RememberResult::SessionOnly),
        Err(error) => return Err(secret_error("Unable to read the previous password", error)),
    };
    match secret_store.set(profile_id, password).await {
        Ok(()) => Ok(RememberResult::Stored { previous }),
        Err(error) if secret_store_unavailable(error) => Ok(RememberResult::SessionOnly),
        Err(error) => Err(secret_error("Unable to remember the password", error)),
    }
}

async fn resolve_submission_password(
    registry: &Arc<Mutex<ProfileRegistry>>,
    secret_store: &Arc<dyn SecretStore>,
    local_credential_store: &LocalCredentialStore,
    profile: &ConnectionProfile,
    credential: CredentialUpdate,
) -> Result<Option<SecretString>, String> {
    match credential {
        CredentialUpdate::Session(password) | CredentialUpdate::Remember(password) => {
            Ok(Some(password))
        }
        CredentialUpdate::LocalEncrypted(password) | CredentialUpdate::System(password) => {
            Ok(Some(password))
        }
        CredentialUpdate::Forget => Ok(None),
        CredentialUpdate::Preserve => {
            resolve_profile_password(registry, secret_store, local_credential_store, profile).await
        }
    }
}

async fn discover_profile_catalog(
    connector: &DatabaseConnector,
    profile: &ConnectionProfile,
    password: Option<&SecretString>,
) -> Result<
    (
        crate::db::ServerInfo,
        crate::db::catalog::CatalogCapabilities,
        CatalogDiscovery,
    ),
    String,
> {
    let connection = connector
        .connect(profile, password)
        .await
        .map_err(|error| sanitize_terminal_text(&error.to_string()))?;
    let server = match connection.probe().await {
        Ok(server) => server,
        Err(error) => {
            connection.close().await;
            return Err(sanitize_terminal_text(&error.to_string()));
        }
    };
    let capabilities = connection.catalog_capabilities();
    let pgwire_databases = match connection.discoverable_pgwire_databases().await {
        Ok(databases) => databases,
        Err(error) => {
            connection.close().await;
            return Err(sanitize_terminal_text(&error.to_string()));
        }
    };
    let discovery = if let Some(databases) = pgwire_databases {
        connection.close().await;
        let profile = profile.clone();
        let password = password.cloned();
        let connector = connector.clone();
        let results = futures_util::stream::iter(databases.into_iter().map(|database| {
            let mut database_profile = profile.clone();
            let password = password.clone();
            let connector = connector.clone();
            async move {
                database_profile.database = Some(database.clone());
                let operation = async {
                    let connection = connector
                        .connect(&database_profile, password.as_ref())
                        .await?;
                    let result = connection.discover_catalog_scope().await;
                    connection.close().await;
                    result
                };
                let result = timeout(Duration::from_secs(15), operation).await;
                (database, result)
            }
        }))
        .buffer_unordered(4)
        .collect::<Vec<_>>()
        .await;
        let mut discovered = Vec::new();
        let mut warnings = Vec::new();
        for (database, result) in results {
            match result {
                Ok(Ok(scope)) => {
                    let schemas = scope
                        .databases
                        .into_iter()
                        .find(|item| item.name == database)
                        .map(|item| item.schemas)
                        .unwrap_or_default();
                    discovered.push(DiscoveredDatabase {
                        name: database,
                        schemas,
                    });
                    warnings.extend(scope.warnings);
                }
                Ok(Err(error)) => {
                    warnings.push(format!(
                        "{database}: {}",
                        sanitize_terminal_text(&error.to_string())
                    ));
                    discovered.push(DiscoveredDatabase {
                        name: database,
                        schemas: Vec::new(),
                    });
                }
                Err(_) => {
                    warnings.push(format!("{database}: discovery timed out after 15 seconds"));
                    discovered.push(DiscoveredDatabase {
                        name: database,
                        schemas: Vec::new(),
                    });
                }
            }
        }
        discovered.sort_by(|left, right| left.name.cmp(&right.name));
        CatalogDiscovery {
            databases: discovered,
            warnings,
        }
    } else {
        let result = connection
            .discover_catalog_scope()
            .await
            .map_err(|error| sanitize_terminal_text(&error.to_string()));
        connection.close().await;
        result?
    };
    Ok((server, capabilities, discovery))
}

async fn resolve_profile_password(
    registry: &Arc<Mutex<ProfileRegistry>>,
    secret_store: &Arc<dyn SecretStore>,
    local_credential_store: &LocalCredentialStore,
    profile: &ConnectionProfile,
) -> Result<Option<SecretString>, String> {
    let (session_password, startup_password) = {
        let registry = registry.lock().await;
        let session_password = registry.session_secrets.get(&profile.id).cloned();
        let startup_password = (registry.startup_password_profile == Some(profile.id))
            .then(|| registry.startup_password.clone())
            .flatten();
        (session_password, startup_password)
    };
    if session_password.is_some() {
        return Ok(session_password);
    }
    if startup_password.is_some() {
        return Ok(startup_password);
    }
    let resolver = CredentialResolver::new(secret_store.clone(), local_credential_store.clone());
    let password = resolver
        .resolve_headless(profile)
        .await
        .map_err(|error| match error {
            crate::persistence::credentials::CredentialResolutionError::InteractionRequired => {
                if profile.kind == crate::profile::DatabaseKind::Snowflake {
                    "Enter an access token to continue".to_owned()
                } else {
                    "Enter a password to continue".to_owned()
                }
            }
            crate::persistence::credentials::CredentialResolutionError::Missing => {
                if profile.kind == crate::profile::DatabaseKind::Snowflake {
                    "Stored access token is missing; enter an access token to continue".to_owned()
                } else {
                    "Stored password is missing; enter a password to continue".to_owned()
                }
            }
            crate::persistence::credentials::CredentialResolutionError::Unavailable => {
                if profile.kind == crate::profile::DatabaseKind::Snowflake {
                    "Stored access token is unavailable; enter an access token to continue"
                        .to_owned()
                } else {
                    "Stored password is unavailable; enter a password to continue".to_owned()
                }
            }
            other => sanitize_terminal_text(&other.to_string()),
        })?;
    if let Some(password) = &password {
        registry
            .lock()
            .await
            .session_secrets
            .insert(profile.id, password.clone());
    }
    Ok(password)
}

fn validate_secret_reference(profile: &ConnectionProfile) -> Result<(), String> {
    let Some(reference) = profile.credential_policy.keyring_reference() else {
        return Ok(());
    };
    let referenced_profile = profile_id_from_ref(reference)
        .map_err(|error| secret_error("Invalid stored password reference", error))?;
    if referenced_profile != profile.id {
        return Err("Invalid stored password reference".to_owned());
    }
    Ok(())
}

async fn read_secret(
    secret_store: &Arc<dyn SecretStore>,
    profile_id: Uuid,
) -> Result<Option<SecretString>, SecretStoreError> {
    match secret_store.get(profile_id).await {
        Err(SecretStoreError::Missing) => Ok(None),
        result => result,
    }
}

async fn delete_secret(
    secret_store: &Arc<dyn SecretStore>,
    profile_id: Uuid,
) -> Result<(), SecretStoreError> {
    match secret_store.delete(profile_id).await {
        Err(SecretStoreError::Missing) => Ok(()),
        result => result,
    }
}

async fn rollback_after_failure(
    secret_store: &Arc<dyn SecretStore>,
    profile_id: Uuid,
    previous_secret: Option<Option<SecretString>>,
    primary: String,
) -> String {
    let Some(previous_secret) = previous_secret else {
        return primary;
    };
    let rollback = match previous_secret {
        Some(password) => secret_store.set(profile_id, &password).await,
        None => delete_secret(secret_store, profile_id).await,
    };
    match rollback {
        Ok(()) => primary,
        Err(error) => format!(
            "{primary}; restoring the previous password also failed: {}",
            sanitize_terminal_text(&error.to_string())
        ),
    }
}

async fn save_profiles(
    profile_store: ProfileStore,
    expected: ProfileCollection,
    collection: ProfileCollection,
) -> Result<(), String> {
    task::spawn_blocking(move || profile_store.reconcile_save(&expected, collection))
        .await
        .map_err(|_| "Profile persistence task failed".to_owned())?
        .map_err(|error| {
            sanitize_terminal_text(&format!("Unable to save connection profiles: {error}"))
        })
}

async fn save_profiles_with_lock(
    profile_store: ProfileStore,
    expected: ProfileCollection,
    collection: ProfileCollection,
    lock: crate::persistence::profile_transaction::ProfileLock,
) -> Result<(), String> {
    task::spawn_blocking(move || {
        profile_store.reconcile_save_with_lock(&lock, &expected, collection)
    })
    .await
    .map_err(|_| "Profile persistence task failed".to_owned())?
    .map_err(|error| {
        sanitize_terminal_text(&format!("Unable to save connection profiles: {error}"))
    })
}

fn secret_store_unavailable(error: SecretStoreError) -> bool {
    matches!(
        error,
        SecretStoreError::Locked | SecretStoreError::Unavailable
    )
}

fn secret_error(context: &str, error: SecretStoreError) -> String {
    sanitize_terminal_text(&format!("{context}: {error}"))
}

fn local_credential_store_for(profile_store: &ProfileStore) -> LocalCredentialStore {
    LocalCredentialStore::new(profile_store.credential_key_path(), "lazydb").with_fallback_key_path(
        profile_store
            .path()
            .parent()
            .map(|parent| parent.join("credential.key"))
            .unwrap_or_else(|| std::path::PathBuf::from("credential.key")),
    )
}

async fn profile_revision_is_current(
    registry: &Arc<Mutex<ProfileRegistry>>,
    profile: &ConnectionProfile,
    profile_revision: u64,
) -> bool {
    let registry = registry.lock().await;
    registry.profiles.get(&profile.id) == Some(profile)
        && registry.revisions.get(&profile.id) == Some(&profile_revision)
}

fn connection_attempt_is_current(
    attempts: &StdMutex<ConnectionAttempts>,
    expected: &ConnectionKey,
) -> bool {
    let attempts = attempts.lock().expect("connection attempt mutex poisoned");
    attempts.is_current(expected)
}

fn relation_replace_outcome_message(
    outcome: &crate::db::mongodb::mutation::MongoMutationOutcome,
) -> Option<&'static str> {
    use crate::db::mongodb::mutation::MongoMutationOutcome;

    match outcome {
        MongoMutationOutcome::Confirmed { affected: 1 } => None,
        MongoMutationOutcome::Confirmed { .. } => {
            Some("the document changed or was deleted since it was loaded; reload before saving")
        }
        MongoMutationOutcome::Partial { .. } | MongoMutationOutcome::Unknown { .. } => {
            Some("MongoDB replacement outcome is unknown; reload the page before retrying")
        }
    }
}

async fn active_database_for_target(
    connection: Arc<Mutex<HashMap<ConnectionKey, ActiveConnection>>>,
    expected: ConnectionIdentity,
    target: &ExecutionTarget,
) -> Option<DatabaseConnection> {
    connection
        .lock()
        .await
        .get(&ConnectionKey::new(expected, target.clone()))
        .map(|active| active.database.clone())
}

async fn active_database(
    connection: Arc<Mutex<HashMap<ConnectionKey, ActiveConnection>>>,
    expected: ConnectionIdentity,
) -> Option<DatabaseConnection> {
    connection
        .lock()
        .await
        .iter()
        .find(|(key, _)| key.identity == expected)
        .map(|(_, active)| active.database.clone())
}

async fn resolve_catalog_mutation_connection(
    connection: Arc<Mutex<HashMap<ConnectionKey, ActiveConnection>>>,
    expected: ConnectionIdentity,
    target: crate::db::catalog_mutation::CatalogMutationTarget,
    connector: DatabaseConnector,
    registry: &Arc<Mutex<ProfileRegistry>>,
    secret_store: &Arc<dyn SecretStore>,
    local_credential_store: &LocalCredentialStore,
) -> Result<CatalogMutationConnection, String> {
    let profile = registry
        .lock()
        .await
        .profiles
        .get(&expected.profile_id)
        .cloned()
        .ok_or_else(|| "Mutation profile no longer exists".to_owned())?;
    let target = target.execution_target(profile.id);
    if !target.is_valid(&profile) {
        return Err("Catalog mutation target is invalid for this profile".to_owned());
    }
    let active_guard = connection.lock().await;
    let active = match active_guard.get(&ConnectionKey::new(expected, target.clone())) {
        None if profile.kind == crate::profile::DatabaseKind::Sqlite => {
            let owner = ConnectionKey::new(expected, ExecutionTarget::from_profile(&profile));
            Some(
                active_guard
                    .get(&owner)
                    .ok_or("SQLite catalog connection is no longer active")?,
            )
        }
        active => active,
    };
    if let Some(active) = active {
        return Ok(CatalogMutationConnection {
            database: active.database.clone(),
            owned: false,
        });
    }
    drop(active_guard);
    let password =
        resolve_profile_password(registry, secret_store, local_credential_store, &profile).await?;
    connector
        .connect_target(&profile, password.as_ref(), &target)
        .await
        .map(|database| CatalogMutationConnection {
            database,
            owned: true,
        })
        .map_err(|error| sanitize_terminal_text(&error.to_string()))
}

fn take_active_connection(
    active: &mut HashMap<ConnectionKey, ActiveConnection>,
    expected: ConnectionIdentity,
) -> Option<ActiveConnection> {
    active
        .keys()
        .find(|key| key.identity == expected)
        .cloned()
        .and_then(|key| active.remove(&key))
}

fn reap_finished_manual_worker(
    manual_transactions: &mut HashMap<Uuid, ManualTransactionEntry>,
    tab_id: Uuid,
) {
    let finished = manual_transactions
        .get(&tab_id)
        .is_some_and(|entry| entry.worker_handle.is_finished());
    if finished {
        manual_transactions.remove(&tab_id);
    }
}

async fn handle_quarantined_connection(
    connection: Arc<Mutex<HashMap<ConnectionKey, ActiveConnection>>>,
    sender: mpsc::UnboundedSender<Action>,
    expected: ConnectionIdentity,
) {
    let active = {
        let mut active = connection.lock().await;
        take_active_connection(&mut active, expected)
    };
    let Some(active) = active else {
        return;
    };
    active.database.close().await;
    let _ = sender.send(Action::ConnectionInvalidated {
        connection: expected,
        message: "The SQLite transaction worker was quarantined and closed this connection. Reconnect before running more queries. The transaction outcome is unknown."
            .to_owned(),
    });
}

pub async fn run_tui(cli: Cli) -> Result<RunOutcome> {
    let project = crate::project::ProjectContext::resolve_current()
        .context("failed to resolve current project")?;
    let startup = load_startup_profiles(&cli)?;
    let paths = AppPaths::discover()?;
    let mut settings = crate::persistence::settings::AppSettings::load(paths.settings_file())
        .context("failed to load application settings")?;
    settings.apply_cli_overrides(
        cli.mouse,
        cli.color,
        cli.icons,
        cli.motion,
        cli.confirm_execution,
    );
    let workspace_store = WorkspaceStore::new(paths.workspace_file(), paths.workspace_sql_dir());
    let (workspace, mongo_workspace) = workspace_store
        .load_session()
        .context("failed to load workspace")?;
    let mut app = App::with_startup_project(
        startup.profiles.clone(),
        startup.persisted.clone(),
        settings.execution.confirmation,
        project,
    );
    if cli.read_only {
        app.set_data_operation_write_policy(crate::agent::policy::WritePolicy::Deny);
    }
    app.set_default_connection_access(settings.connections.default_access);
    app.set_explorer_auto_reveal_active_tab(settings.explorer.auto_reveal_active_tab);
    app.connection_groups = startup.collection.groups.clone();
    app.explorer.normalized.sync_organization(
        startup.collection.groups.clone(),
        app.profiles.iter().map(|profile| profile.id).collect(),
        &app.profiles
            .iter()
            .map(|profile| (profile.id, profile.group_id))
            .collect(),
    );
    app.add_unavailable_profiles(&startup.unavailable);
    if !startup.unavailable.is_empty() {
        app.notify_warning(
            "Profile",
            format!(
                "{} connection profile(s) are not supported by this version",
                startup.unavailable.len()
            ),
        );
    }
    if let Some(workspace) = workspace {
        app.restore_workspace(workspace, startup.selected);
    }
    if let Some(mongo_workspace) = mongo_workspace {
        app.restore_mongo_workspace(mongo_workspace);
    }
    app.set_dashboard_refresh_interval_millis(settings.dashboard_refresh_interval_millis());
    app.set_help_panel_view(settings.ui.help_panel);
    app.set_key_bindings(settings.keybindings.key_bindings()?);
    app.reveal_startup_profile(startup.selected);
    app.focus = crate::model::workspace::Focus::Explorer;
    let (event_sender, mut event_receiver) = mpsc::unbounded_channel();
    let mut runtime = Runtime::new_with_collection(
        startup.collection,
        startup.persisted,
        startup.session_secrets,
        startup.startup_password,
        startup.profile_store,
        Arc::new(NativeSecretStore),
        event_sender,
    );
    runtime.set_data_operation_project_root(app.project.root.clone());
    if cli.read_only {
        runtime.set_data_operation_write_policy(crate::agent::policy::WritePolicy::Deny);
    }
    let history_store = crate::persistence::sql_history::HistoryStore::open(paths.history_file())
        .await
        .context("failed to open SQL history database")?;
    runtime.set_history_recorder(crate::history::HistoryRecorder::default_capacity(
        history_store.clone(),
    ));
    runtime.set_history_store(history_store);
    runtime.install_workspace_store(
        workspace_store,
        WorkspaceSession::new(app.workspace_snapshot(), app.mongo_workspace_snapshot()),
    );
    runtime.set_settings_store(crate::persistence::settings::SettingsStore::new(
        paths.settings_file(),
    ));
    runtime.set_clipboard_config(settings.terminal.clipboard);
    let mut terminal = TerminalSession::enter(settings.terminal.mouse != MouseMode::Off)
        .context("failed to initialize terminal")?;
    let mut terminal_selection_mode = false;
    let icons = crate::ui::icons::IconSet::new(settings.ui.icons);
    let mut theme = crate::ui::theme::Theme::for_color_mode(settings.terminal.color);
    let mut external_theme_source = cli
        .theme_file
        .clone()
        .filter(|_| settings.terminal.color != ColorMode::Never)
        .map(crate::ui::theme::external::ExternalThemeSource::new);
    if let Some(source) = external_theme_source.as_mut() {
        match source.check().await {
            crate::ui::theme::external::SourceOutcome::ThemeChanged(next) => theme = next,
            crate::ui::theme::external::SourceOutcome::Error(error) => {
                app.notify_warning("Theme", error.to_string());
            }
            crate::ui::theme::external::SourceOutcome::Unchanged => {}
        }
    }
    let mut terminal_events = EventStream::new();
    let mut keymap = Keymap::with_sequence_timeout_and_bindings(
        Duration::from_millis(settings.keybindings.sequence_timeout_ms),
        settings
            .keybindings
            .key_bindings()
            .context("failed to parse application keybindings")?,
    );
    keymap.set_sequence_width(terminal.size()?.width);
    let mut ui_state = UiState::with_motion(settings.ui.motion);
    let mut rendered_sequence: Option<crate::input::keymap::KeySequenceState> = None;
    let mut ticker = interval(Duration::from_millis(33));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let (theme_sender, mut theme_receiver) = tokio::sync::watch::channel(ThemeUpdate::Theme(theme));
    let mut theme_task = cli
        .theme_file
        .clone()
        .filter(|_| settings.terminal.color != ColorMode::Never)
        .map(|path| tokio::spawn(poll_external_theme(path, theme_sender)));

    let result: Result<Option<std::path::PathBuf>> = async {
        apply_startup_action_with_runtime(&mut app, &mut runtime, startup.selected);
        runtime.dispatch(Command::CheckSecretStoreAvailability);
        let initial_sequence = keymap.sequence_state(&app, std::time::Instant::now());
        rendered_sequence = initial_sequence.clone();
        draw_with_ddl_viewport_sync(&mut app, &mut runtime, &mut ui_state, |app, state| {
            terminal.draw(|frame| {
                ui::render_with_state_using_icons_sequence_and_theme(
                    frame,
                    app,
                    state,
                    icons,
                    initial_sequence.as_ref(),
                    theme,
                )
            })
        })?;
        let startup_check_due =
            crate::persistence::update_check::UpdateCheckCache::read(&paths.update_check_file())
                .is_none_or(|cache| {
                    !cache.is_fresh(
                        std::time::SystemTime::now(),
                        Duration::from_secs(settings.update_check_interval_hours() * 60 * 60),
                    )
                });
        if settings.updates.check_on_startup && startup_check_due {
            runtime.dispatch(Command::ScheduleUpdateCheck { delay_ms: 1_500 });
        }
        if let Some(cursor) = ui_state.cursor {
            terminal.set_cursor_style(cursor.style)?;
        }
        sync_editor_viewport(&mut app, &mut runtime, &ui_state);
        sync_output_viewport(&mut app, &mut runtime, &ui_state);
        sync_pane_layout(&mut app, &mut runtime, &ui_state);
        sync_grid_viewport(&mut app, &mut runtime, &ui_state);
        sync_record_view_fields(&mut app, &mut runtime, &ui_state);
        sync_explorer_viewport(&mut app, &mut runtime, &ui_state);
        sync_principal_access_viewport(&mut app, &mut runtime, &ui_state);
        sync_panel_viewports(&mut app, &mut runtime, &ui_state);
        sync_redis_keys_viewport(&mut app, &mut runtime, &ui_state);
        sync_redis_preview_viewport(&mut app, &mut runtime, &ui_state);
        sync_ddl_viewport(&mut app, &mut runtime, &ui_state);

        let mut pending_terminal_event: Option<std::io::Result<Event>> = None;
        while !app.should_quit {
            let mut redraw = false;
            tokio::select! {
                terminal_event = async {
                    match pending_terminal_event.take() {
                        Some(event) => Some(event),
                        None => terminal_events.next().await,
                    }
                } => {
                        let Some(terminal_event) = terminal_event else { break; };
                        match terminal_event.context("terminal input failed")? {
                        Event::Key(key) => {
                            let had_text_gesture = ui_state.text_gesture.borrow().is_some();
                            ui_state.cancel_mouse_gesture();
                            if terminal_selection_mode && key.code == crossterm::event::KeyCode::Esc {
                                match terminal.set_mouse_capture(true) {
                                            Ok(()) => {
                                                terminal_selection_mode = false;
                                                ui_state.terminal_selection_mode = false;
                                                redraw = true;
                                    }
                                    Err(error) => app.notify_warning(
                                        "Terminal",
                                        format!("Could not restore mouse capture: {error}"),
                                    ),
                                }
                            } else {
                            let now = std::time::Instant::now();
                            let before = keymap.sequence_state(&app, now);
                            let cancelled_pane_drag = ui_state.pane_resize_drag.borrow_mut().take().is_some();
                            let grid_before = app.active_grid_navigation_state();
                            if let Some(action) = keymap.map(key, &app) {
                                let is_grid_navigation = matches!(
                                    &action,
                                    Action::GridMove { .. }
                                        | Action::GridScrollRows { .. }
                                        | Action::GridScrollColumns { .. }
                                        | Action::GridSelectRow(_)
                                        | Action::GridSelectColumn(_)
                                        | Action::GridAlignSelectedRow(_)
                                );
                                let force_grid_redraw = matches!(&action, Action::GridSelect { .. });
                                  let smart_focus = if let Action::SmartFocusPane(direction) = action {
                                      handle_smart_focus(&mut app, &mut runtime, &terminal, direction).await;
                                      true
                                  } else if let Action::SmartResizePane(direction) = action {
                                      handle_smart_resize(&mut app, &mut runtime, &terminal, direction).await;
                                      true
                                  } else if action == Action::SmartTogglePaneMaximized {
                                      handle_smart_maximize(&mut app).await;
                                      true
                                  } else if action == Action::ToggleTerminalSelection {
                                    if !terminal.mouse_captured() {
                                        app.notify_warning(
                                            "Terminal",
                                            "Mouse capture is disabled (--mouse off)",
                                        );
                                    } else {
                                        match terminal.set_mouse_capture(false) {
                                            Ok(()) => {
                                                terminal_selection_mode = true;
                                                ui_state.terminal_selection_mode = true;
                                                app.notify_info(
                                                    "Terminal selection",
                                                    "Mouse released for terminal selection. Press Esc to return.",
                                                 );
                                             }
                                             Err(error) => app.notify_warning(
                                                "Terminal",
                                                format!("Could not release mouse capture: {error}"),
                                            ),
                                         }
                                     }
                                     false
                                 } else {
                                     apply_action(&mut app, &mut runtime, action);
                                     false
                                 };
                                 redraw = !is_grid_navigation
                                     || grid_before != app.active_grid_navigation_state()
                                     || force_grid_redraw
                                     || smart_focus;
                            }
                            redraw |= cancelled_pane_drag;
                            redraw |= had_text_gesture;
                            let after = keymap.sequence_state(&app, now);
                            redraw |= sequence_redraw_needed(&before, &after);
                            }
                            if redraw && !app.should_quit {
                                redraw |= drain_grid_navigation_events(
                                    &mut terminal_events,
                                    &mut pending_terminal_event,
                                    &mut app,
                                    &mut runtime,
                                    &mut keymap,
                                );
                            }
                        }
                        Event::Mouse(mouse) => {
                            let now = std::time::Instant::now();
                            let before = keymap.sequence_state(&app, now);
                            let is_move = matches!(mouse.kind, MouseEventKind::Moved);
                            if !is_move {
                                keymap.clear_pending();
                                app.cancel_editor_leader();
                            }
                            let was_pane_drag = ui_state.pane_resize_drag.borrow().is_some();
                            let before_text_gesture = *ui_state.text_gesture.borrow();
                            let grid_before = app.active_grid_navigation_state();
                            if let Some(action) = map_mouse(mouse, &ui_state, &app) {
                                let is_grid_navigation = matches!(
                                    &action,
                                    Action::GridMove { .. }
                                        | Action::GridScrollRows { .. }
                                        | Action::GridScrollColumns { .. }
                                        | Action::GridSelectRow(_)
                                        | Action::GridSelectColumn(_)
                                        | Action::GridAlignSelectedRow(_)
                                );
                                let force_grid_redraw = matches!(&action, Action::GridSelect { .. });
                                apply_action(&mut app, &mut runtime, action);
                                redraw = !is_grid_navigation
                                    || grid_before != app.active_grid_navigation_state()
                                    || force_grid_redraw;
                            }
                            redraw |= was_pane_drag
                                != ui_state.pane_resize_drag.borrow().is_some();
                            redraw |= before_text_gesture != *ui_state.text_gesture.borrow();
                            let after = keymap.sequence_state(&app, now);
                            redraw |= sequence_redraw_needed(&before, &after);
                        }
                        Event::Paste(value) => {
                            let now = std::time::Instant::now();
                            let before = keymap.sequence_state(&app, now);
                            keymap.clear_pending();
                            app.cancel_editor_leader();
                            let had_text_gesture = ui_state.text_gesture.borrow().is_some();
                            ui_state.cancel_mouse_gesture();
                            let cancelled_pane_drag = ui_state.pane_resize_drag.borrow_mut().take().is_some();
                            let actions = map_paste(value, &app);
                            if !actions.is_empty() {
                                for action in actions {
                                    apply_action(&mut app, &mut runtime, action);
                                }
                                redraw = true;
                            }
                            redraw |= cancelled_pane_drag;
                            redraw |= had_text_gesture;
                            let after = keymap.sequence_state(&app, now);
                            redraw |= sequence_redraw_needed(&before, &after);
                        }
                        Event::Resize(_, _) | Event::FocusGained | Event::FocusLost => {
                            let now = std::time::Instant::now();
                            let before = keymap.sequence_state(&app, now);
                            keymap.clear_pending();
                            app.cancel_editor_leader();
                            ui_state.cancel_mouse_gesture();
                            ui_state.pane_resize_drag.borrow_mut().take();
                            ui_state.grid_scrollbar_drag.borrow_mut().take();
                            ui_state.relation_resize.borrow_mut().take();
                            redraw = true;
                            let after = keymap.sequence_state(&app, now);
                            redraw |= sequence_redraw_needed(&before, &after);
                        }
                    }
                }
                Some(action) = event_receiver.recv() => {
                    let now = std::time::Instant::now();
                    let before = keymap.sequence_state(&app, now);
                    if let Action::Osc52Clipboard { payload } = action {
                        match terminal.write_osc52(&payload.text, settings.terminal.clipboard.max_bytes) {
                            Ok(()) => app.notify_info(
                                "Clipboard",
                                format!("Sent {} to terminal clipboard", payload.description),
                            ),
                            Err(error) => app.notify_error("Clipboard", error.to_string()),
                        }
                    } else {
                        apply_action(&mut app, &mut runtime, action);
                    }
                    redraw = true;
                    let after = keymap.sequence_state(&app, now);
                    redraw |= sequence_redraw_needed(&before, &after);
                }
                changed = theme_receiver.changed(), if theme_task.is_some() => {
                    if changed.is_ok() {
                        let (theme_changed, error) =
                            apply_theme_update(&mut theme, theme_receiver.borrow_and_update().clone());
                        redraw |= theme_changed;
                        if let Some(error) = error {
                            app.notify_warning("Theme", error);
                        }
                    }
                }
                _ = ticker.tick() => {
                    let now = std::time::Instant::now();
                    let profile_url_changed = app.advance_profile_url_parse(now);
                    let expired = keymap.expire_pending(&app, now);
                    let after = keymap.sequence_state(&app, now);
                    let now_millis = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64;
                    let refresh_commands = app.dashboard_refresh_commands(now_millis);
                    for command in refresh_commands {
                        runtime.dispatch(command);
                    }
                    for command in app.update(Action::RedisPreviewTick) {
                        runtime.dispatch(command);
                    }
                    // A held text-selection drag keeps scrolling after its
                    // pointer, so one gesture can select text off screen.
                    let drag_autoscroll = ui_state.follow_text_drag().filter(|(session_id, rows)| {
                        app.text_drag_can_scroll(*session_id, *rows)
                    });
                    if let Some((session_id, rows)) = drag_autoscroll {
                        apply_action(
                            &mut app,
                            &mut runtime,
                            Action::ReadOnlyEditorScroll {
                                session_id,
                                rows,
                                columns: 0,
                            },
                        );
                    }
                    redraw = profile_url_changed
                        || app.notifications.expire(now)
                        || ui_state.advance_animations(now)
                        || expired
                        || drag_autoscroll.is_some()
                        || sequence_redraw_needed(&rendered_sequence, &after);
                }
            }

            if redraw && !app.should_quit {
                keymap.set_sequence_width(terminal.size()?.width);
                let sequence = keymap.sequence_state(&app, std::time::Instant::now());
                rendered_sequence = sequence.clone();
                draw_with_ddl_viewport_sync(&mut app, &mut runtime, &mut ui_state, |app, state| {
                    terminal.draw(|frame| {
                        ui::render_with_state_using_icons_sequence_and_theme(
                            frame,
                            app,
                            state,
                            icons,
                            sequence.as_ref(),
                            theme,
                        )
                    })
                })?;
                if let Some(cursor) = ui_state.cursor {
                    terminal.set_cursor_style(cursor.style)?;
                }
                sync_editor_viewport(&mut app, &mut runtime, &ui_state);
                sync_output_viewport(&mut app, &mut runtime, &ui_state);
                sync_pane_layout(&mut app, &mut runtime, &ui_state);
                sync_grid_viewport(&mut app, &mut runtime, &ui_state);
                sync_record_view_fields(&mut app, &mut runtime, &ui_state);
                sync_explorer_viewport(&mut app, &mut runtime, &ui_state);
                sync_principal_access_viewport(&mut app, &mut runtime, &ui_state);
                sync_panel_viewports(&mut app, &mut runtime, &ui_state);
                sync_redis_keys_viewport(&mut app, &mut runtime, &ui_state);
                sync_redis_preview_viewport(&mut app, &mut runtime, &ui_state);
                sync_ddl_viewport(&mut app, &mut runtime, &ui_state);
                }
        }

        Ok(app.restart_path.take())
    }
    .await;

    drop(terminal);
    if let Some(theme_task) = theme_task.take() {
        theme_task.abort();
        let _ = theme_task.await;
    }
    runtime.shutdown().await;
    result.map(|restart_path| match restart_path {
        Some(executable) => RunOutcome::Restart { executable },
        None => RunOutcome::Exit,
    })
}

pub fn apply_startup_action(app: &mut App, selected: Option<Uuid>) {
    if let Some(action) = startup_action(selected) {
        app.update(action);
    }
}

fn apply_startup_action_with_runtime(app: &mut App, runtime: &mut Runtime, selected: Option<Uuid>) {
    if let Some(action) = startup_action(selected) {
        apply_action(app, runtime, action);
    }
}

fn startup_action(selected: Option<Uuid>) -> Option<Action> {
    selected.map(|profile_id| Action::RequestProfileConnect { profile_id })
}

#[cfg(test)]
mod startup_console_connection_tests {
    use super::startup_action;
    use crate::action::Action;
    use uuid::Uuid;

    #[test]
    fn startup_without_explicit_profile_does_not_prepare_a_restored_console() {
        assert_eq!(startup_action(None), None);
    }

    #[test]
    fn startup_with_explicit_profile_requests_that_profile() {
        let profile_id = Uuid::new_v4();

        assert_eq!(
            startup_action(Some(profile_id)),
            Some(Action::RequestProfileConnect { profile_id })
        );
    }
}

fn apply_action(app: &mut App, runtime: &mut Runtime, action: Action) {
    let finished_search = match &action {
        Action::CatalogSearchSucceeded { owner, page } => {
            Some((*owner, page.session_id, page.generation))
        }
        Action::CatalogSearchFailed {
            owner,
            session_id,
            generation,
            ..
        } => Some((*owner, *session_id, *generation)),
        _ => None,
    };
    for command in app.update(action) {
        runtime.dispatch(command);
    }
    if let Some((owner, session_id, generation)) = finished_search {
        let key = (owner, session_id);
        if runtime
            .catalog_search_tasks
            .get(&key)
            .is_some_and(|(_, current_generation, _)| *current_generation == generation)
        {
            runtime.catalog_search_tasks.remove(&key);
        }
    }
}

#[cfg(test)]
mod key_sequence_redraw_tests {
    use super::*;

    fn state(display: &str) -> crate::input::keymap::KeySequenceState {
        crate::input::keymap::KeySequenceState {
            prefix: crate::help::ShortcutPrefix::Leader,
            display: display.to_owned(),
            selected: 0,
            candidates: Vec::new(),
        }
    }

    #[test]
    fn sequence_redraw_needed_for_visible_state_transitions_only() {
        assert!(sequence_redraw_needed(&None, &Some(state("Space"))));
        assert!(sequence_redraw_needed(&Some(state("Space")), &None));
        assert!(!sequence_redraw_needed(&None, &None));
        assert!(!sequence_redraw_needed(
            &Some(state("Space")),
            &Some(state("Space"))
        ));
    }

    #[test]
    fn sequence_redraw_needed_is_used_for_completion_and_timeout_clear() {
        let prefix = Some(state("Space"));
        assert!(sequence_redraw_needed(&prefix, &None));
        assert!(!sequence_redraw_needed(&None, &None));
    }
}

#[cfg(test)]
mod theme_update_tests {
    use ratatui::style::Color;

    use super::{ThemeUpdate, apply_theme_update};
    use crate::ui::theme::Theme;

    #[test]
    fn applies_latest_theme_without_resetting_runtime_state() {
        let mut current = Theme::deep_space();
        let mut next = current;
        next.background = Color::Rgb(1, 2, 3);

        assert_eq!(
            apply_theme_update(&mut current, ThemeUpdate::Theme(next)),
            (true, None)
        );
        assert_eq!(current.background, Color::Rgb(1, 2, 3));
        assert_eq!(
            apply_theme_update(&mut current, ThemeUpdate::Theme(next)),
            (false, None)
        );
    }

    #[test]
    fn theme_errors_keep_the_current_theme() {
        let mut current = Theme::deep_space();
        let original = current;

        assert_eq!(
            apply_theme_update(&mut current, ThemeUpdate::Error("invalid".to_owned())),
            (false, Some("invalid".to_owned()))
        );
        assert_eq!(current, original);
    }
}

fn sequence_redraw_needed(
    previous: &Option<crate::input::keymap::KeySequenceState>,
    current: &Option<crate::input::keymap::KeySequenceState>,
) -> bool {
    previous != current
}

#[cfg(test)]
mod workspace_save_tests {
    use super::WorkspaceSaveQueue;
    use crate::action::Action;
    use crate::persistence::workspace::WorkspaceSnapshot;

    fn snapshot() -> WorkspaceSnapshot {
        WorkspaceSnapshot {
            active_profile: None,
            profiles: Vec::new(),
            sql: Vec::new(),
            active_console: uuid::Uuid::nil(),
            consoles: Vec::new(),
            tabs: Vec::new(),
            recent_targets: Vec::new(),
        }
    }

    #[test]
    fn offering_new_snapshots_keeps_only_the_latest_pending_revision() {
        let temp = tempfile::tempdir().unwrap();
        let store = crate::persistence::workspace::WorkspaceStore::new(
            temp.path().join("workspace.toml"),
            temp.path().join("sql"),
        );
        let mut queue = WorkspaceSaveQueue::new(store, Default::default());
        let mongo = || crate::persistence::mongodb_workspace::PersistedMongoWorkspace {
            consoles: Vec::new(),
            commands: Vec::new(),
        };
        queue.offer(1, snapshot(), mongo());
        queue.offer(2, snapshot(), mongo());

        assert_eq!(
            queue.pending.as_ref().map(|(revision, _, _)| *revision),
            Some(2)
        );
        assert_eq!(queue.next_revision, 2);
    }

    #[tokio::test]
    async fn failed_flush_does_not_emit_flushed_until_retry_succeeds() {
        let temp = tempfile::tempdir().unwrap();
        let store = crate::persistence::workspace::WorkspaceStore::new(
            temp.path().join("workspace.toml"),
            temp.path().join("sql"),
        );
        let mut queue = WorkspaceSaveQueue::new(store, Default::default());
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        queue.next_revision = 1;
        queue.failed = Some((
            1,
            snapshot(),
            crate::persistence::mongodb_workspace::PersistedMongoWorkspace {
                consoles: Vec::new(),
                commands: Vec::new(),
            },
        ));
        queue.flushing = Some(1);

        assert!(receiver.try_recv().is_err());

        queue.retry(sender.clone());
        assert!(matches!(
            receiver.recv().await,
            Some(Action::WorkspaceSaveSucceeded { revision: 1 })
        ));
        queue.complete(1, true, sender);
        assert!(matches!(
            receiver.recv().await,
            Some(Action::WorkspaceSaveFlushed { revision: 1 })
        ));
    }
}

fn draw_with_ddl_viewport_sync(
    app: &mut App,
    runtime: &mut Runtime,
    state: &mut UiState,
    mut draw: impl FnMut(&App, &mut UiState) -> std::io::Result<()>,
) -> std::io::Result<()> {
    loop {
        draw(app, state)?;
        // Recording a new viewport can move the cursor's scroll window. Draw
        // again immediately so the screen and mouse targets use that window.
        if !sync_ddl_editor_viewport(app, runtime, state) {
            return Ok(());
        }
    }
}

fn sync_ddl_editor_viewport(app: &mut App, runtime: &mut Runtime, state: &UiState) -> bool {
    let Some((session_id, viewport)) = state.ddl_editor_viewport else {
        return false;
    };
    let current = match app.tabs.get(app.active_tab) {
        Some(crate::model::tab::WorkspaceTab::Relation(tab)) if tab.ddl_editor_id == session_id => {
            app.active_ddl_editor_viewport().ok()
        }
        Some(crate::model::tab::WorkspaceTab::PrincipalDdl(tab)) if tab.editor_id == session_id => {
            app.active_principal_editor_viewport().ok()
        }
        _ => return false,
    };
    if current == Some(viewport) {
        return false;
    }
    apply_action(
        app,
        runtime,
        Action::DdlEditorViewportChanged {
            session_id,
            viewport,
        },
    );
    true
}

#[cfg(test)]
mod ddl_viewport_sync_tests {
    use super::*;
    use crate::{
        db::principal::{PrincipalEntry, PrincipalId, PrincipalKind, PrincipalScope},
        model::{
            editor::EditorViewport,
            principal::{PrincipalDdlLoad, PrincipalDdlSnapshot, PrincipalDdlTab, PrincipalView},
            tab::WorkspaceTab,
            workspace::Focus,
        },
    };
    use crossterm::event::KeyModifiers;
    use ratatui::{Terminal, backend::TestBackend};

    #[tokio::test]
    async fn ddl_resize_redraws_the_synchronized_scroll_window_before_returning() {
        let profile = import_connection_url("sqlite::memory:", Some("viewport-test"))
            .unwrap()
            .profile;
        let mut app = App::new(vec![profile.clone()]);
        let mut tab = PrincipalDdlTab::new(PrincipalEntry {
            id: PrincipalId {
                profile_id: profile.id,
                scope: PrincipalScope::Cluster,
                native_id: "alice".into(),
                host: None,
            },
            kind: PrincipalKind::User,
            name: "alice".into(),
            native_kind: "user".into(),
            system: false,
        });
        tab.view = PrincipalView::Ddl;
        tab.load = PrincipalDdlLoad::Ready(PrincipalDdlSnapshot {
            sql: (1..=100)
                .map(|line| format!("-- LINE {line} {} LAST_COLUMN", "x".repeat(180)))
                .collect::<Vec<_>>()
                .join("\n"),
            connection: ConnectionIdentity {
                profile_id: profile.id,
                generation: 1,
            },
        });
        let session_id = tab.editor_id;
        app.tabs.push(WorkspaceTab::PrincipalDdl(tab));
        app.active_tab = app.tabs.len() - 1;
        app.focus = Focus::Results;
        app.update(Action::DdlEditorViewportChanged {
            session_id,
            viewport: EditorViewport {
                width: 110,
                height: 33,
            },
        });
        let temp = tempfile::tempdir().unwrap();
        let (sender, _receiver) = mpsc::unbounded_channel();
        let mut runtime = Runtime::new(
            vec![profile],
            HashSet::new(),
            HashMap::new(),
            None,
            ProfileStore::new(temp.path().join("connections.toml")),
            Arc::new(NativeSecretStore),
            sender,
        );
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        let mut state = UiState::new();
        draw_with_ddl_viewport_sync(&mut app, &mut runtime, &mut state, |app, state| {
            terminal
                .draw(|frame| ui::render_with_state(frame, app, state))
                .unwrap();
            Ok(())
        })
        .unwrap();
        for character in ['G', '$'] {
            app.update(Action::ReadOnlyEditorKey {
                session_id,
                event: KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
            });
        }

        for (width, height) in [(80, 20), (140, 45)] {
            terminal.backend_mut().resize(width, height);
            let mut frames = Vec::new();
            draw_with_ddl_viewport_sync(&mut app, &mut runtime, &mut state, |app, state| {
                terminal
                    .draw(|frame| ui::render_with_state(frame, app, state))
                    .unwrap();
                frames.push(terminal.backend().buffer().clone());
                Ok(())
            })
            .unwrap();
            assert_eq!(frames.len(), 2, "viewport changes must redraw immediately");
            assert_ne!(
                frames[0], frames[1],
                "resize must update the drawn scroll window"
            );
            let viewport = state.ddl_editor_viewport.unwrap().1;
            assert_eq!(app.active_principal_editor_viewport().unwrap(), viewport);
            let snapshot = app.active_principal_editor_snapshot(viewport).unwrap();
            assert_eq!(snapshot.cursor.line, 99);
            assert!(
                snapshot.cursor_screen_cell.is_some(),
                "resized cursor must be visible"
            );
            let cursor = state.cursor.unwrap().position;
            assert!(cursor.x < width && cursor.y < height);
            terminal
                .draw(|frame| ui::render_with_state(frame, &app, &mut state))
                .unwrap();
            assert_eq!(
                frames.last().unwrap(),
                terminal.backend().buffer(),
                "the final frame must already match the synchronized app state"
            );
        }

        // Relations initialize their read-only editor on the first viewport
        // action. Stabilization must also draw that new session's text geometry.
        let mut tab = crate::model::relation::RelationTab::new("bootstrap");
        tab.view = crate::model::relation::RelationView::Ddl;
        let session_id = tab.ddl_editor_id;
        app.tabs.push(WorkspaceTab::Relation(tab));
        app.active_tab = app.tabs.len() - 1;
        let mut draws = 0;
        draw_with_ddl_viewport_sync(&mut app, &mut runtime, &mut state, |app, state| {
            terminal
                .draw(|frame| ui::render_with_state(frame, app, state))
                .unwrap();
            draws += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(
            draws, 3,
            "initialize the session, then sync its text viewport"
        );
        let (published_id, viewport) = state.ddl_editor_viewport.unwrap();
        assert_eq!(published_id, session_id);
        assert_eq!(app.active_ddl_editor_viewport().unwrap(), viewport);
        let body = state.text_selection_targets.last().unwrap();
        assert_eq!(usize::from(body.hit_maps[0].area.width), viewport.width);
    }
}

fn sync_editor_viewport(app: &mut App, runtime: &mut Runtime, state: &UiState) {
    if let Some((session_id, viewport)) = state.transaction_review_viewport {
        apply_action(
            app,
            runtime,
            Action::TransactionReviewEditorViewportChanged {
                session_id,
                viewport,
            },
        );
        return;
    }
    let Some(viewport) = state.editor_viewport else {
        return;
    };
    if app.focus == crate::model::workspace::Focus::Results
        && app.active_console_opt().is_some_and(|tab| {
            matches!(
                tab.result_view,
                crate::model::tab::ResultView::Output | crate::model::tab::ResultView::Plan
            )
        })
    {
        return;
    }
    let current = if app.focus == crate::model::workspace::Focus::Results
        && app.is_active_relation_tab()
        && app.tabs.get(app.active_tab).is_some_and(|tab| {
            matches!(
                tab,
                crate::model::tab::WorkspaceTab::Relation(relation)
                    if relation.view == crate::model::relation::RelationView::Ddl
            )
        }) {
        app.active_ddl_editor_viewport().ok()
    } else {
        app.active_editor_viewport().ok()
    };
    if current != Some(viewport) {
        apply_action(app, runtime, Action::EditorViewportChanged(viewport));
    }
}

fn sync_output_viewport(app: &mut App, runtime: &mut Runtime, state: &UiState) {
    let Some((session_id, viewport)) = state.output_viewport else {
        return;
    };
    apply_action(
        app,
        runtime,
        Action::OutputViewportChanged {
            session_id,
            viewport,
        },
    );
}

fn sync_pane_layout(app: &mut App, runtime: &mut Runtime, state: &UiState) {
    if app.pane_layout_metrics() != state.pane_layout {
        apply_action(app, runtime, Action::PaneLayoutChanged(state.pane_layout));
    }
}

fn sync_grid_viewport(app: &mut App, runtime: &mut Runtime, state: &UiState) {
    let Some(viewport) = state.grid_viewport else {
        return;
    };
    apply_action(app, runtime, Action::GridViewportChanged(viewport));
}

fn sync_record_view_fields(app: &mut App, runtime: &mut Runtime, state: &UiState) {
    let Some((tab_id, visible_fields)) = state.record_view_fields else {
        return;
    };
    apply_action(
        app,
        runtime,
        Action::RecordViewViewportChanged {
            tab_id,
            visible_fields,
        },
    );
}

fn sync_explorer_viewport(app: &mut App, runtime: &mut Runtime, state: &UiState) {
    let Some(rows) = state.explorer_viewport_rows else {
        return;
    };
    if app.explorer.normalized.viewport_height != rows {
        apply_action(app, runtime, Action::ExplorerViewportChanged(rows));
    }
}

fn sync_principal_access_viewport(app: &mut App, runtime: &mut Runtime, state: &UiState) {
    let Some((tab_id, rows, _)) = state.principal_access_viewport else {
        return;
    };
    let current = app.tabs.iter().find_map(|tab| match tab {
        crate::model::tab::WorkspaceTab::PrincipalDdl(tab) if tab.id == tab_id => {
            Some(tab.access_viewport_rows)
        }
        _ => None,
    });
    if current != Some(rows) {
        apply_action(
            app,
            runtime,
            Action::PrincipalAccessViewportChanged { tab_id, rows },
        );
    }
}

fn sync_panel_viewports(app: &mut App, runtime: &mut Runtime, state: &UiState) {
    if let Some(rows) = state.help_viewport_rows
        && matches!(app.overlay, Some(crate::model::workspace::Overlay::Help(_)))
        && app
            .overlay
            .as_ref()
            .is_some_and(|overlay| matches!(overlay, crate::model::workspace::Overlay::Help(help) if help.viewport_rows != rows))
    {
        apply_action(app, runtime, Action::HelpViewportChanged(rows));
    }
    if let Some(rows) = state.omni_viewport_rows
        && app
            .omni
            .as_ref()
            .is_some_and(|omni| omni.viewport_rows != rows)
    {
        apply_action(app, runtime, Action::OmniViewportChanged(rows));
    }
}

fn sync_redis_keys_viewport(app: &mut App, runtime: &mut Runtime, state: &UiState) {
    let Some((tab_id, rows)) = state.redis_keys_viewport_rows else {
        return;
    };
    if app.tabs.iter().find(|tab| tab.id() == tab_id).is_some_and(|tab| {
        matches!(tab, crate::model::tab::WorkspaceTab::RedisBrowser(tab) if tab.viewport_rows != rows)
    }) {
        apply_action(app, runtime, Action::RedisKeysViewportChanged { tab_id, rows });
    }
}

fn sync_redis_preview_viewport(app: &mut App, runtime: &mut Runtime, state: &UiState) {
    if let Some((session_id, viewport)) = state.redis_editor_viewport {
        apply_action(
            app,
            runtime,
            Action::OutputViewportChanged {
                session_id,
                viewport,
            },
        );
    }
    let Some((tab_id, rows, content_rows)) = state.redis_preview_viewport_rows else {
        return;
    };
    if app
        .tabs
        .iter()
        .find(|tab| tab.id() == tab_id)
        .is_some_and(|tab| {
            matches!(tab, crate::model::tab::WorkspaceTab::RedisBrowser(tab)
            if tab.preview_viewport_rows != rows || tab.preview_content_rows != content_rows)
        })
    {
        apply_action(
            app,
            runtime,
            Action::RedisPreviewViewportChanged {
                tab_id,
                rows,
                content_rows,
            },
        );
    }
}

fn sync_ddl_viewport(app: &mut App, runtime: &mut Runtime, state: &UiState) {
    let Some(metrics) = state.ddl_viewport else {
        return;
    };
    apply_action(
        app,
        runtime,
        Action::SetDdlViewportMetrics {
            visible_rows: metrics.visible_rows,
            visible_columns: metrics.visible_columns,
            total_rows: metrics.total_rows,
            max_line_width: metrics.max_line_width,
        },
    );
}

pub struct StartupProfiles {
    pub collection: ProfileCollection,
    pub unavailable: Vec<crate::profile_compatibility::UnavailableProfile>,
    pub profiles: Vec<ConnectionProfile>,
    pub persisted: HashSet<Uuid>,
    pub session_secrets: HashMap<Uuid, SecretString>,
    pub startup_password: Option<(Uuid, SecretString)>,
    pub selected: Option<Uuid>,
    pub profile_store: ProfileStore,
}

pub fn load_startup_profiles(cli: &Cli) -> Result<StartupProfiles> {
    let profile_path = if let Some(path) = &cli.config {
        path.clone()
    } else {
        AppPaths::discover()?.profiles_file()
    };
    let credential_key_path = AppPaths::discover()?.credential_key_file();
    let store = ProfileStore::new(profile_path).with_credential_key_path(credential_key_path);
    let report = store
        .load_report()
        .context("failed to load connection profiles")?;
    let mut collection = report.collection;
    let mut profiles = collection.profiles.clone();
    let persisted = profiles.iter().map(|profile| profile.id).collect();
    let mut session_secrets = HashMap::new();

    let direct_profile = if let Some(url) = &cli.url {
        let mut imported = import_connection_url(url, cli.profile.as_deref())?;
        if cli.read_only {
            imported.profile.read_only = true;
        }
        if let Some(password) = imported.transient_password {
            session_secrets.insert(imported.profile.id, password);
        }
        let profile_id = imported.profile.id;
        profiles.push(imported.profile);
        Some(profile_id)
    } else {
        None
    };
    collection.profiles = profiles.clone();

    let has_direct_profile = direct_profile.is_some();
    let selected = direct_profile.or_else(|| {
        cli.profile.as_deref().and_then(|name| {
            profiles
                .iter()
                .find(|profile| profile.name == name)
                .map(|profile| profile.id)
        })
    });
    if cli.profile.is_some() && !has_direct_profile && selected.is_none() {
        anyhow::bail!(
            "connection profile not found: {}",
            cli.profile.as_deref().unwrap_or_default()
        );
    }
    let startup_password = if session_secrets
        .keys()
        .copied()
        .any(|profile_id| Some(profile_id) == selected)
    {
        None
    } else {
        std::env::var("LAZYDB_PASSWORD")
            .ok()
            .filter(|password| !password.is_empty())
            .zip(selected)
            .map(|(password, profile_id)| (profile_id, SecretString::from(password)))
    };

    Ok(StartupProfiles {
        collection,
        unavailable: report.unavailable,
        profiles,
        persisted,
        session_secrets,
        startup_password,
        selected,
        profile_store: store,
    })
}

fn catalog_mutation_outcome_unknown(
    database_kind: crate::profile::DatabaseKind,
    error_category: crate::db::ErrorCategory,
    statement_may_have_been_sent: bool,
) -> bool {
    database_kind == crate::profile::DatabaseKind::ClickHouse
        && statement_may_have_been_sent
        && error_category == crate::db::ErrorCategory::Network
}

fn query_error_certainty(
    kind: crate::profile::DatabaseKind,
    request: &str,
    error: &DatabaseError,
) -> crate::model::sql_history::HistoryResultCertainty {
    use crate::model::sql_history::HistoryResultCertainty;
    if kind == crate::profile::DatabaseKind::BigQuery
        && matches!(
            error.code.as_deref(),
            Some("job_outcome_unknown" | "cancel_requested" | "local_wait_stopped")
        )
    {
        return HistoryResultCertainty::Unknown;
    }
    if kind.is_search_rest()
        && (error.category == crate::db::ErrorCategory::Network
            || error.code.as_deref() == Some("search_rest_write_outcome_unknown"))
        && crate::db::elasticsearch::ElasticsearchRequest::parse(request)
            .is_ok_and(|request| !request.is_read_only())
    {
        HistoryResultCertainty::Unknown
    } else {
        HistoryResultCertainty::Confirmed
    }
}

fn authorize_profile_execution(
    profile: Option<&ConnectionProfile>,
    connected_kind: crate::profile::DatabaseKind,
    request: &str,
) -> Result<(), DatabaseError> {
    if connected_kind == crate::profile::DatabaseKind::BigQuery {
        let profile = profile
            .filter(|profile| profile.kind == connected_kind)
            .ok_or_else(|| DatabaseError::configuration(
                "BigQuery connection profile changed or was removed; reconnect before executing",
            ))?;
        return crate::db::bigquery::authorize_statement(request, profile.read_only);
    }
    if !connected_kind.is_search_rest() {
        return Ok(());
    }
    let profile = profile
        .filter(|profile| profile.kind == connected_kind)
        .ok_or_else(|| {
            DatabaseError::configuration(
                "Search REST connection profile changed or was removed; reconnect before executing",
            )
        })?;
    let request = crate::db::elasticsearch::ElasticsearchRequest::parse(request)?;
    if profile.read_only && !request.is_read_only() {
        return Err(DatabaseError::configuration(
            "This connection is read-only; the REST request was not sent",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db::transaction::WorkerDisposition, profile::import_connection_url};

    #[tokio::test]
    async fn sqlite_console_pages_resume_wide_results_without_skipping_rows() {
        use crate::db::value::CellValue;
        use crate::model::pagination::{PageRequest, PageSize};
        use crate::sql::SqlDialect;

        let profile = import_connection_url(":memory:", None).unwrap().profile;
        let owner = ConnectionIdentity {
            profile_id: profile.id,
            generation: 1,
        };
        let target = ExecutionTarget::from_profile(&profile);
        let database = DatabaseConnection::connect(&profile, None).await.unwrap();
        database
            .execute(
                "CREATE TABLE items(id INTEGER PRIMARY KEY);
             WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<20)
             INSERT INTO items SELECT x FROM n",
            )
            .await
            .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let (sender, mut events) = mpsc::unbounded_channel();
        let mut runtime = Runtime::new(
            vec![profile],
            HashSet::new(),
            HashMap::new(),
            None,
            ProfileStore::new(temp.path().join("connections.toml")),
            Arc::new(NativeSecretStore),
            sender,
        );
        runtime.connection.lock().await.insert(
            ConnectionKey::new(owner, target.clone()),
            ActiveConnection {
                database,
                target: target.clone(),
            },
        );
        let tab = Uuid::new_v4();
        let sql = "SELECT id, printf('%01048576d',id) AS payload FROM items ORDER BY id";
        for derived in [false, true] {
            let mut page = PageRequest::first(PageSize::FiveHundred);
            let mut seen = Vec::new();
            loop {
                if derived {
                    runtime.run_derived_query_page(
                        owner,
                        target.clone(),
                        tab,
                        tab,
                        1,
                        1,
                        sql.into(),
                        "id > 0".into(),
                        "id".into(),
                        SqlDialect::Sqlite,
                        page,
                    );
                } else {
                    runtime.run_query_page(
                        owner,
                        target.clone(),
                        tab,
                        1,
                        tab,
                        sql.into(),
                        SqlDialect::Sqlite,
                        page,
                    );
                }
                let (outcome, pagination) = match events.recv().await.unwrap() {
                    Action::QueryPageFinished {
                        outcome,
                        pagination,
                        ..
                    }
                    | Action::DerivedQueryPageFinished {
                        outcome,
                        pagination,
                        ..
                    } => (outcome, pagination),
                    other => panic!("unexpected page result: {other:?}"),
                };
                if page.offset == 0 {
                    assert!(outcome.stats.truncated);
                    assert!(pagination.has_next);
                    assert!(pagination.visible_rows < 20);
                }
                for row in &outcome.result_sets[0].rows {
                    let CellValue::Integer(id) = row[0] else {
                        panic!("expected integer id")
                    };
                    seen.push(id);
                }
                let Some(next) = pagination.next_request() else {
                    break;
                };
                assert!(next.offset > page.offset);
                page = next;
            }
            assert_eq!(seen, (1..=20).collect::<Vec<_>>());
        }
    }

    #[tokio::test]
    async fn sqlite_catalog_apply_keeps_attachments_on_their_owning_connection() {
        use crate::db::catalog_mutation::CatalogMutationTarget;
        use crate::profile::{CatalogScope, CatalogSelection, DatabaseScope};

        let mut profile = import_connection_url(":memory:", None).unwrap().profile;
        profile.catalog_scope = CatalogScope {
            databases: CatalogSelection::Selected(vec![DatabaseScope {
                name: ":memory:".into(),
                schemas: CatalogSelection::Selected(vec!["main".into(), "archive".into()]),
            }]),
        };
        let identity = ConnectionIdentity {
            profile_id: profile.id,
            generation: 1,
        };
        let root = ExecutionTarget::from_profile(&profile);
        let database = DatabaseConnection::connect(&profile, None).await.unwrap();
        database
            .execute(
                "ATTACH DATABASE ':memory:' AS archive; CREATE TABLE archive.marker (id INTEGER)",
            )
            .await
            .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let (sender, _receiver) = mpsc::unbounded_channel();
        let runtime = Runtime::new(
            vec![profile],
            HashSet::new(),
            HashMap::new(),
            None,
            ProfileStore::new(temp.path().join("connections.toml")),
            Arc::new(NativeSecretStore),
            sender,
        );
        runtime.connection.lock().await.insert(
            ConnectionKey::new(identity, root.clone()),
            ActiveConnection {
                database,
                target: root.clone(),
            },
        );
        let resolve = |schema: &str, generation| {
            resolve_catalog_mutation_connection(
                Arc::clone(&runtime.connection),
                ConnectionIdentity {
                    generation,
                    ..identity
                },
                CatalogMutationTarget::Database(ExecutionTarget {
                    schema: Some(schema.to_owned()),
                    ..root.clone()
                }),
                runtime.connector.clone(),
                &runtime.registry,
                &runtime.secret_store,
                &runtime.local_credential_store,
            )
        };
        let attached = resolve("archive", identity.generation).await.unwrap();
        assert!(!attached.owned);
        attached
            .database
            .execute("SELECT id FROM archive.marker")
            .await
            .unwrap();
        assert!(resolve("outside_scope", identity.generation).await.is_err());
        assert!(resolve("archive", identity.generation + 1).await.is_err());
        runtime.shutdown().await;
    }

    #[tokio::test]
    async fn relation_document_deletes_recheck_the_current_profile_before_io() {
        for (change, expected) in [
            (
                "read_only",
                crate::model::relation_edit::MONGODB_READ_ONLY_MESSAGE,
            ),
            ("removed", "MongoDB profile no longer exists"),
            ("driver", "This relation is not a MongoDB collection"),
        ] {
            let profile = import_connection_url("mongodb://localhost:27017/app", None)
                .unwrap()
                .profile;
            let identity = ConnectionIdentity {
                profile_id: profile.id,
                generation: 1,
            };
            let (sender, mut events) = mpsc::unbounded_channel();
            let temp = tempfile::tempdir().unwrap();
            let mut runtime = Runtime::new(
                vec![profile],
                HashSet::new(),
                HashMap::new(),
                None,
                ProfileStore::new(temp.path().join("profiles.toml")),
                Arc::new(crate::persistence::secrets::NativeSecretStore),
                sender,
            );
            let tab_id = Uuid::new_v4();
            let request_id = Uuid::new_v4();
            runtime.delete_mongo_relation_documents(
                tab_id,
                3,
                request_id,
                identity,
                crate::db::mongodb::types::MongoNamespace::collection("app", "items"),
                vec![mongodb::bson::doc! { "_id": 7 }],
            );
            // The single-threaded test has not yielded to the queued worker.
            let mut registry = runtime.registry.lock().await;
            match change {
                "removed" => {
                    registry.profiles.remove(&identity.profile_id);
                }
                "read_only" => {
                    registry
                        .profiles
                        .get_mut(&identity.profile_id)
                        .unwrap()
                        .read_only = true;
                }
                "driver" => {
                    registry
                        .profiles
                        .get_mut(&identity.profile_id)
                        .unwrap()
                        .kind = crate::profile::DatabaseKind::Sqlite;
                }
                _ => unreachable!(),
            }
            drop(registry);
            let action = tokio::time::timeout(Duration::from_secs(1), events.recv())
                .await
                .unwrap()
                .unwrap();
            let Action::MongoRelationDocumentDeleteFailed {
                tab_id: actual_tab,
                tab_generation,
                request_id: actual_request,
                message,
                ..
            } = action
            else {
                panic!("unexpected deletion result: {action:?}")
            };
            assert_eq!(actual_tab, tab_id);
            assert_eq!(tab_generation, 3);
            assert_eq!(actual_request, request_id);
            assert_eq!(message, expected);
            runtime.shutdown().await;
        }
    }

    #[test]
    fn search_rest_write_failures_have_unknown_history_outcomes() {
        use crate::{
            db::ErrorCategory, model::sql_history::HistoryResultCertainty, profile::DatabaseKind,
        };
        for (category, code) in [
            (ErrorCategory::Network, None),
            (
                ErrorCategory::Internal,
                Some("search_rest_write_outcome_unknown"),
            ),
            (
                ErrorCategory::Sql,
                Some("search_rest_write_outcome_unknown"),
            ),
        ] {
            let error = DatabaseError {
                category,
                code: code.map(str::to_owned),
                message: "Response unavailable".into(),
                diagnostic: None,
            };
            for kind in [DatabaseKind::Elasticsearch, DatabaseKind::OpenSearch] {
                assert_eq!(
                    query_error_certainty(kind, "DELETE /books", &error),
                    HistoryResultCertainty::Unknown,
                );
                for request in ["POST /books/_search\n{}", "SELECT 1"] {
                    assert_eq!(
                        query_error_certainty(kind, request, &error),
                        HistoryResultCertainty::Confirmed
                    );
                }
            }
            assert_eq!(
                query_error_certainty(DatabaseKind::Postgres, "DELETE /books", &error),
                HistoryResultCertainty::Confirmed,
            );
        }
        for kind in [DatabaseKind::Elasticsearch, DatabaseKind::OpenSearch] {
            for category in [
                ErrorCategory::Configuration,
                ErrorCategory::Internal,
                ErrorCategory::Sql,
            ] {
                let error = DatabaseError {
                    category,
                    code: None,
                    message: "Request rejected".into(),
                    diagnostic: None,
                };
                assert_eq!(
                    query_error_certainty(kind, "DELETE /books", &error),
                    HistoryResultCertainty::Confirmed,
                );
            }
        }
    }

    #[test]
    fn bigquery_history_preserves_unknown_job_outcomes() {
        use crate::{
            db::ErrorCategory, model::sql_history::HistoryResultCertainty, profile::DatabaseKind,
        };
        for code in [
            "job_outcome_unknown",
            "cancel_requested",
            "local_wait_stopped",
        ] {
            let error = DatabaseError {
                category: ErrorCategory::Cancelled,
                code: Some(code.into()),
                message: "local waiting stopped".into(),
                diagnostic: None,
            };
            assert_eq!(
                query_error_certainty(
                    DatabaseKind::BigQuery,
                    "DELETE FROM fixture.t WHERE TRUE",
                    &error
                ),
                HistoryResultCertainty::Unknown
            );
        }
        for code in ["profile_read_only", "invalidQuery", "403", "stopped"] {
            let error = DatabaseError {
                category: ErrorCategory::Sql,
                code: Some(code.into()),
                message: "definitive failure".into(),
                diagnostic: None,
            };
            assert_eq!(
                query_error_certainty(
                    DatabaseKind::BigQuery,
                    "DELETE FROM fixture.t WHERE TRUE",
                    &error
                ),
                HistoryResultCertainty::Confirmed
            );
        }
    }

    #[test]
    fn bigquery_execution_rechecks_latest_read_only_and_driver() {
        let mut profile = import_connection_url("bigquery://billing-project/fixture", None)
            .unwrap()
            .profile;
        let kind = crate::profile::DatabaseKind::BigQuery;
        let sql = "DELETE FROM fixture.t WHERE TRUE";
        assert!(authorize_profile_execution(Some(&profile), kind, sql).is_ok());
        profile.read_only = true;
        assert_eq!(
            authorize_profile_execution(Some(&profile), kind, sql)
                .unwrap_err()
                .code
                .as_deref(),
            Some("profile_read_only")
        );
        assert!(authorize_profile_execution(Some(&profile), kind, "SELECT 1").is_ok());
        assert!(authorize_profile_execution(None, kind, sql).is_err());
        profile.kind = crate::profile::DatabaseKind::Postgres;
        assert!(authorize_profile_execution(Some(&profile), kind, sql).is_err());
    }

    #[test]
    fn search_rest_execution_rechecks_latest_read_only_and_product_configuration() {
        for (url, kind) in [
            (
                "elasticsearch://localhost",
                crate::profile::DatabaseKind::Elasticsearch,
            ),
            (
                "opensearch://localhost",
                crate::profile::DatabaseKind::OpenSearch,
            ),
        ] {
            let mut profile = import_connection_url(url, None).unwrap().profile;
            assert!(authorize_profile_execution(Some(&profile), kind, "DELETE /books").is_ok());
            profile.read_only = true;
            assert!(authorize_profile_execution(Some(&profile), kind, "DELETE /books").is_err());
            assert!(
                authorize_profile_execution(Some(&profile), kind, "POST /books/_search\n{}")
                    .is_ok()
            );
            assert!(authorize_profile_execution(None, kind, "GET /").is_err());
            profile.kind = crate::profile::DatabaseKind::Postgres;
            assert!(authorize_profile_execution(Some(&profile), kind, "GET /").is_err());
        }
    }

    #[test]
    fn catalog_drop_cascade_escalation_requires_postgres_schema_restrict_sqlstate() {
        let profile_id = uuid::Uuid::new_v4();
        let entry = crate::db::catalog::CatalogEntry::schema(
            crate::db::catalog::CatalogId::new(
                profile_id,
                crate::db::catalog::CatalogKind::Schema,
                ["app", "public"],
            ),
            crate::db::catalog::CatalogId::new(
                profile_id,
                crate::db::catalog::CatalogKind::Database,
                ["app"],
            ),
            crate::db::catalog::QualifiedName {
                database: Some("app".into()),
                schema: Some("public".into()),
                object: "public".into(),
            },
            "schema",
            crate::db::catalog::OptionalMetadata::Supported(None),
            true,
        )
        .unwrap();
        let request = crate::db::catalog_drop::CatalogDropRequest::new(
            ConnectionIdentity {
                profile_id,
                generation: 1,
            },
            entry.id.clone(),
            1,
        )
        .with_entry(entry.clone());
        let plan =
            crate::db::postgres::PostgresAdapter::plan_catalog_drop(request, &entry).unwrap();
        let dependency_error = DatabaseError {
            category: crate::db::ErrorCategory::Constraint,
            code: Some("2BP01".into()),
            message: "dependent objects exist".into(),
            diagnostic: None,
        };
        assert!(catalog_drop_requires_cascade(
            crate::profile::DatabaseKind::Postgres,
            &plan,
            &dependency_error,
        ));
        for (kind, object_kind, code, message) in [
            (
                crate::profile::DatabaseKind::Postgres,
                crate::db::catalog::CatalogKind::Table,
                "2BP01",
                "dependent objects exist",
            ),
            (
                crate::profile::DatabaseKind::DuckDb,
                crate::db::catalog::CatalogKind::Schema,
                "2BP01",
                "dependent objects exist",
            ),
            (
                crate::profile::DatabaseKind::Postgres,
                crate::db::catalog::CatalogKind::Schema,
                "42501",
                "dependent objects exist",
            ),
            (
                crate::profile::DatabaseKind::Postgres,
                crate::db::catalog::CatalogKind::Schema,
                "3F000",
                "dependent objects exist",
            ),
            (
                crate::profile::DatabaseKind::Postgres,
                crate::db::catalog::CatalogKind::Schema,
                "",
                "dependent objects exist",
            ),
        ] {
            let mut other_plan = plan.clone();
            other_plan.kind = object_kind;
            let error = DatabaseError {
                category: crate::db::ErrorCategory::Constraint,
                code: (!code.is_empty()).then(|| code.to_owned()),
                message: message.to_owned(),
                diagnostic: None,
            };
            assert!(!catalog_drop_requires_cascade(kind, &other_plan, &error));
        }
    }

    #[tokio::test]
    async fn pgwire_auto_cancellation_interrupts_postgres_session() {
        assert_pgwire_auto_cancellation("LAZYDB_TEST_POSTGRES_URL", false).await;
    }

    #[tokio::test]
    async fn pgwire_auto_cancellation_interrupts_cockroach_session() {
        assert_pgwire_auto_cancellation("LAZYDB_TEST_COCKROACHDB_URL", true).await;
    }

    async fn assert_pgwire_auto_cancellation(url_variable: &str, cockroach: bool) {
        use sqlx::{AssertSqlSafe, Connection};
        let Ok(url) = std::env::var(url_variable) else {
            assert!(
                std::env::var_os("LAZYDB_REQUIRE_DATABASE_TESTS").is_none(),
                "{url_variable} is required"
            );
            return;
        };
        let imported = import_connection_url(&url, Some("runtime-auto-cancel")).unwrap();
        let profile = imported.profile;
        let identity = ConnectionIdentity {
            profile_id: profile.id,
            generation: 1,
        };
        let root = DatabaseConnection::connect(&profile, imported.transient_password.as_ref())
            .await
            .unwrap();
        let target = ExecutionTarget::from_profile(&profile);
        let key = ConnectionKey::new(identity, target.clone());
        let (event_sender, _events) = mpsc::unbounded_channel();
        let temp = tempfile::tempdir().unwrap();
        let mut runtime = Runtime::new(
            vec![profile],
            HashSet::new(),
            HashMap::new(),
            None,
            ProfileStore::new(temp.path().join("profiles.json")),
            Arc::new(crate::persistence::secrets::NativeSecretStore),
            event_sender,
        );
        runtime.connection.lock().await.insert(
            key,
            ActiveConnection {
                database: root.clone(),
                target: target.clone(),
            },
        );
        let pg_url = if cockroach {
            url.replacen("cockroachdb://", "postgresql://", 1)
        } else {
            url
        };
        let mut observer = sqlx::PgConnection::connect(&pg_url).await.unwrap();
        let mut blocker = sqlx::PgConnection::connect(&pg_url).await.unwrap();
        let table = format!("public.lazydb_auto_cancel_{}", Uuid::new_v4().simple());
        root.execute(&format!(
            "CREATE TABLE {table} (id INT PRIMARY KEY, value INT); INSERT INTO {table} VALUES (1, 0)"
        ))
        .await
        .unwrap();
        sqlx::raw_sql(AssertSqlSafe("BEGIN"))
            .execute(&mut blocker)
            .await
            .unwrap();
        sqlx::raw_sql(AssertSqlSafe(
            format!("UPDATE {table} SET value = 0 WHERE id = 1").as_str(),
        ))
        .execute(&mut blocker)
        .await
        .unwrap();
        let monitor_sql = if cockroach {
            "SELECT count(*)::INT8 FROM crdb_internal.node_queries WHERE query LIKE $1"
        } else {
            "SELECT count(*)::INT8 FROM pg_stat_activity WHERE state = 'active' AND query LIKE $1 AND pid <> pg_backend_pid()"
        };
        let tab_id = Uuid::new_v4();
        let console_id = Uuid::new_v4();
        // More cancellations than the adapters' six pool slots catches abandoned
        // SQLx drain tasks as well as cancellation that only changes local UI state.
        for generation in 1..=8 {
            runtime.dispatch(Command::RunQuery {
                connection: identity,
                target: target.clone(),
                tab_id,
                generation,
                console_id,
                sql: format!("UPDATE {table} SET value = value + 1 WHERE id = 1"),
            });
            for expected_running in [true, false] {
                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    loop {
                        let running: i64 = sqlx::query_scalar(AssertSqlSafe(monitor_sql))
                            .bind(format!("UPDATE {table} SET value = value + 1%"))
                            .fetch_one(&mut observer)
                            .await
                            .unwrap();
                        if (running > 0) == expected_running {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    }
                })
                .await
                .unwrap_or_else(|_| {
                    panic!("server query running={expected_running}, cancellation {generation}")
                });
                if expected_running {
                    runtime.dispatch(Command::CancelQuery { tab_id, generation });
                }
            }
            tokio::time::timeout(std::time::Duration::from_secs(3), root.execute("SELECT 1"))
                .await
                .expect("cancelled sessions must release pool capacity")
                .unwrap();
        }
        sqlx::raw_sql(AssertSqlSafe("ROLLBACK"))
            .execute(&mut blocker)
            .await
            .unwrap();
        let result = root
            .execute(&format!("SELECT value FROM {table}"))
            .await
            .unwrap();
        assert_eq!(
            result.result_sets[0].rows,
            vec![vec![crate::db::value::CellValue::Integer(0)]],
            "cancelled pending mutations must never resume when the row lock is released"
        );
        root.execute(&format!("DROP TABLE {table}")).await.unwrap();
        observer.close().await.unwrap();
        blocker.close().await.unwrap();
        root.close().await;
    }

    #[tokio::test]
    #[ignore = "child process for scripts/ci/test-bigquery-tui.py; needs its isolated PTY fixture"]
    async fn bigquery_pty_fixture_child() {
        use clap::Parser;
        let endpoint = std::env::var("LAZYDB_TEST_BIGQUERY_PTY_ENDPOINT")
            .expect("PTY fixture endpoint must be explicit");
        let endpoint = url::Url::parse(&endpoint).expect("valid fixture URL");
        assert_eq!(endpoint.scheme(), "http");
        assert_eq!(endpoint.host_str(), Some("127.0.0.1"));
        crate::db::bigquery::BigQueryAdapter::install_test_fixture_endpoint(endpoint)
            .expect("valid isolated fixture endpoint");
        let cli = Cli::parse_from(["lazydb", "--mouse", "off", "--color", "never"]);
        super::run_tui(cli)
            .await
            .expect("fixture TUI exits cleanly");
    }

    #[tokio::test]
    async fn query_target_mismatch_removes_bigquery_cancellation_reservation() {
        let profile = import_connection_url("bigquery://billing-project/analytics", None)
            .unwrap()
            .profile;
        let identity = ConnectionIdentity {
            profile_id: profile.id,
            generation: 1,
        };
        let target = ExecutionTarget::from_profile(&profile);
        let (event_sender, mut events) = mpsc::unbounded_channel();
        let temp = tempfile::tempdir().unwrap();
        let mut runtime = Runtime::new(
            vec![profile],
            HashSet::new(),
            HashMap::new(),
            None,
            ProfileStore::new(temp.path().join("profiles.toml")),
            Arc::new(crate::persistence::secrets::NativeSecretStore),
            event_sender,
        );
        let key = (Uuid::new_v4(), 1);
        runtime.run_query(
            identity,
            target,
            key.0,
            key.1,
            Uuid::new_v4(),
            "SELECT 1".into(),
        );
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if matches!(events.recv().await, Some(Action::QueryFailed { .. })) {
                    break;
                }
            }
        })
        .await
        .expect("missing execution target must fail promptly");
        assert!(runtime.bigquery_cancellations.lock().unwrap().is_empty());
        runtime.shutdown().await;
    }

    #[tokio::test]
    async fn bigquery_cancellation_is_awaited_on_cancel_disconnect_and_shutdown() {
        for lifecycle in ["cancel", "disconnect", "shutdown"] {
            let profile = import_connection_url("bigquery://billing-project/analytics", None)
                .unwrap()
                .profile;
            let identity = ConnectionIdentity {
                profile_id: profile.id,
                generation: 1,
            };
            let (event_sender, _events) = mpsc::unbounded_channel();
            let temp = tempfile::tempdir().unwrap();
            let mut runtime = Runtime::new(
                vec![profile],
                HashSet::new(),
                HashMap::new(),
                None,
                ProfileStore::new(temp.path().join("profiles.toml")),
                Arc::new(crate::persistence::secrets::NativeSecretStore),
                event_sender,
            );
            let key = (Uuid::new_v4(), 1);
            let cancel = tokio_util::sync::CancellationToken::new();
            runtime
                .bigquery_cancellations
                .lock()
                .unwrap()
                .insert(key, (identity, cancel.clone()));
            let (cleanup_finished, cleanup) = tokio::sync::oneshot::channel();
            runtime.query_tasks.insert(
                key,
                tokio::spawn(async move {
                    cancel.cancelled().await;
                    // Native jobs.cancel is asynchronous. The task must survive long
                    // enough to finish that awaited adapter cleanup.
                    tokio::task::yield_now().await;
                    let _ = cleanup_finished.send(());
                }),
            );
            if lifecycle == "shutdown" {
                runtime.shutdown().await;
            } else {
                match lifecycle {
                    "cancel" => runtime.dispatch(Command::CancelQuery {
                        tab_id: key.0,
                        generation: key.1,
                    }),
                    "disconnect" => runtime.disconnect(identity),
                    _ => unreachable!(),
                }
                let task = runtime.query_tasks.remove(&key).unwrap();
                tokio::time::timeout(Duration::from_secs(1), task)
                    .await
                    .expect("BigQuery cancellation cleanup must finish promptly")
                    .expect("cooperative query task must finish");
                runtime.shutdown().await;
            }
            cleanup
                .await
                .expect("runtime must not abort cooperative cancellation cleanup");
        }
    }

    #[tokio::test]
    async fn cancel_query_command_interrupts_duckdb_runtime_query() {
        let profile = import_connection_url("duckdb::memory:", Some("runtime-cancel"))
            .unwrap()
            .profile;
        let identity = ConnectionIdentity {
            profile_id: profile.id,
            generation: 1,
        };
        let root = DatabaseConnection::connect(&profile, None).await.unwrap();
        let target = ExecutionTarget::from_profile(&profile);
        let key = ConnectionKey::new(identity, target.clone());
        let (event_sender, mut events) = mpsc::unbounded_channel();
        let temp = tempfile::tempdir().unwrap();
        let mut runtime = Runtime::new(
            vec![profile],
            HashSet::new(),
            HashMap::new(),
            None,
            ProfileStore::new(temp.path().join("profiles.json")),
            Arc::new(crate::persistence::secrets::NativeSecretStore),
            event_sender,
        );
        runtime.connection.lock().await.insert(
            key,
            ActiveConnection {
                database: root.clone(),
                target: target.clone(),
            },
        );
        let tab_id = Uuid::new_v4();
        let console_id = Uuid::new_v4();
        let generation = 17;
        runtime.dispatch(Command::RunQuery {
            connection: identity,
            target: target.clone(),
            tab_id,
            generation,
            console_id,
            sql: "SELECT sum(i) FROM range(1000000000000) t(i)".to_owned(),
        });

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if runtime
                    .duckdb_query_interrupts
                    .lock()
                    .unwrap()
                    .contains_key(&(tab_id, generation))
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("DuckDB operation should register before cancellation");

        runtime.dispatch(Command::CancelQuery { tab_id, generation });
        let failure = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if let Some(Action::QueryFailed {
                    tab_id: failed_tab,
                    generation: failed_generation,
                    message,
                    ..
                }) = events.recv().await
                    && failed_tab == tab_id
                    && failed_generation == generation
                {
                    break message;
                }
            }
        })
        .await
        .expect("cancelled DuckDB query should finish promptly");
        assert!(!failure.is_empty());
        assert!(
            !runtime
                .duckdb_query_interrupts
                .lock()
                .unwrap()
                .contains_key(&(tab_id, generation))
        );
        assert!(
            !runtime
                .duckdb_query_generations
                .lock()
                .unwrap()
                .contains(&(tab_id, generation))
        );

        let session = runtime
            .duckdb_sessions
            .lock()
            .await
            .console_session(identity, target, console_id, root.clone())
            .unwrap();
        assert!(session.execute("SELECT 1").await.is_ok());
        drop(session);

        runtime.dispatch(Command::Disconnect {
            connection: identity,
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if matches!(events.recv().await, Some(Action::DisconnectCompleted { connection }) if connection == identity)
                {
                    break;
                }
            }
        })
        .await
        .expect("generation disconnect should complete");
        assert_eq!(runtime.duckdb_sessions.lock().await.generation_count(), 0);
    }

    #[tokio::test]
    async fn stale_duckdb_relation_mutation_generation_is_rejected_without_session_or_write() {
        use crate::db::mutation::{
            InputValue, InsertRowMutation, MetadataFingerprint, RelationMutation,
            RelationMutationRequest,
        };
        use crate::model::{relation::RelationKey, relation_edit::EditableRowId};

        let profile = import_connection_url("duckdb::memory:", Some("runtime-stale-mutation"))
            .unwrap()
            .profile;
        let active_identity = ConnectionIdentity {
            profile_id: profile.id,
            generation: 9,
        };
        let root = DatabaseConnection::connect(&profile, None).await.unwrap();
        root.execute("CREATE TABLE runtime_rows (id INTEGER PRIMARY KEY, value VARCHAR); INSERT INTO runtime_rows VALUES (1, 'original')")
            .await
            .unwrap();
        let target = ExecutionTarget::from_profile(&profile);
        let (event_sender, mut events) = mpsc::unbounded_channel();
        let temp = tempfile::tempdir().unwrap();
        let mut runtime = Runtime::new(
            vec![profile.clone()],
            HashSet::new(),
            HashMap::new(),
            None,
            ProfileStore::new(temp.path().join("profiles.json")),
            Arc::new(crate::persistence::secrets::NativeSecretStore),
            event_sender,
        );
        runtime.connection.lock().await.insert(
            ConnectionKey::new(active_identity, target.clone()),
            ActiveConnection {
                database: root.clone(),
                target: target.clone(),
            },
        );

        let stale_identity = ConnectionIdentity {
            profile_id: profile.id,
            generation: 8,
        };
        let relation = crate::db::catalog::CatalogId::new(
            profile.id,
            crate::db::catalog::CatalogKind::Table,
            ["memory", "main", "runtime_rows"],
        );
        let tab_id = Uuid::new_v4();
        let request = RelationMutationRequest {
            tab_id,
            tab_generation: 1,
            edit_generation: 1,
            row_id: EditableRowId(2),
            connection: stale_identity,
            target: target.clone(),
            relation: relation.clone(),
            relation_key: RelationKey {
                profile_id: profile.id,
                object_id: relation,
            },
            scope: profile.catalog_scope.clone(),
            metadata: MetadataFingerprint {
                relation: "runtime_rows".into(),
                columns: vec![
                    ("id".into(), "INTEGER".into(), false),
                    ("value".into(), "VARCHAR".into(), true),
                ],
                primary_key: vec!["id".into()],
            },
            operation: RelationMutation::InsertRow(InsertRowMutation {
                columns: vec![0, 1],
                values: vec![
                    InputValue::Value(crate::db::value::CellValue::Integer(2)),
                    InputValue::Value(crate::db::value::CellValue::Text("stale generation".into())),
                ],
            }),
        };
        runtime.dispatch(Command::RelationMutation {
            request: request.clone(),
        });

        let failure = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(Action::RelationMutationFailed {
                    request: failed,
                    message,
                    ..
                }) = events.recv().await
                    && failed == request
                {
                    break message;
                }
            }
        })
        .await
        .expect("stale-generation mutation must fail within its bound");
        assert!(!failure.is_empty());
        assert!(
            !runtime
                .duckdb_sessions
                .lock()
                .await
                .has_session(stale_identity, &target, tab_id)
        );
        let state = root
            .execute("SELECT count(*) FROM runtime_rows WHERE id = 2")
            .await
            .unwrap();
        assert_eq!(
            state.result_sets[0].rows[0][0],
            crate::db::value::CellValue::Integer(0)
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while runtime
                .relation_transactions
                .get(&tab_id)
                .is_some_and(|entry| !entry.worker_handle.is_finished())
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("rejected stale mutation worker must terminate");
        root.close().await;
    }

    #[tokio::test]
    async fn close_and_disconnect_interrupt_in_flight_duckdb_queries() {
        let profile = import_connection_url("duckdb::memory:", Some("runtime-close-race"))
            .unwrap()
            .profile;
        let identity = ConnectionIdentity {
            profile_id: profile.id,
            generation: 3,
        };
        let root = DatabaseConnection::connect(&profile, None).await.unwrap();
        let target = ExecutionTarget::from_profile(&profile);
        let console_id = Uuid::new_v4();
        let (event_sender, mut events) = mpsc::unbounded_channel();
        let temp = tempfile::tempdir().unwrap();
        let mut runtime = Runtime::new(
            vec![profile],
            HashSet::new(),
            HashMap::new(),
            None,
            ProfileStore::new(temp.path().join("profiles.json")),
            Arc::new(crate::persistence::secrets::NativeSecretStore),
            event_sender,
        );
        runtime.connection.lock().await.insert(
            ConnectionKey::new(identity, target.clone()),
            ActiveConnection {
                database: root.clone(),
                target: target.clone(),
            },
        );

        for (generation, release_generation) in [(31, false), (32, true)] {
            runtime.dispatch(Command::RunQuery {
                connection: identity,
                target: target.clone(),
                tab_id: console_id,
                generation,
                console_id,
                sql: "SELECT sum(i) FROM range(5000000000) t(i)".to_owned(),
            });

            let operation = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    if let Some((_, operation)) = runtime
                        .duckdb_query_interrupts
                        .lock()
                        .unwrap()
                        .get(&(console_id, generation))
                        .cloned()
                    {
                        break operation;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await;
            let Some(operation) = operation.ok() else {
                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    while !runtime.query_tasks[&(console_id, generation)].is_finished() {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("query with a missing operation handle must still finish");
                panic!("native operation must be registered before release");
            };

            if release_generation {
                runtime.dispatch(Command::Disconnect {
                    connection: identity,
                });
            } else {
                runtime.dispatch(Command::ReleaseDuckDbConsole {
                    connection: identity,
                    console_id,
                });
            }
            let mut pending_events = Vec::new();
            if release_generation {
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    loop {
                        match events.recv().await {
                            Some(Action::DisconnectCompleted { connection })
                                if connection == identity =>
                            {
                                break;
                            }
                            Some(action) => pending_events.push(action),
                            None => panic!(
                                "runtime event channel closed before generation disconnect completed"
                            ),
                        }
                    }
                })
                .await
                .expect("generation disconnect must finish");
            }

            let query_stopped = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while runtime
                    .query_tasks
                    .get(&(console_id, generation))
                    .is_some_and(|task| !task.is_finished())
                {
                    tokio::task::yield_now().await;
                }
            })
            .await;
            if query_stopped.is_err() {
                // Prevent a regression failure from leaving a native query running.
                operation.cancel();
            }
            query_stopped.expect("released DuckDB query task must stop within its bound");
            let mut query_failed = false;
            for action in pending_events
                .into_iter()
                .chain(std::iter::from_fn(|| events.try_recv().ok()))
            {
                match action {
                    Action::QueryFailed {
                        tab_id,
                        generation: failed_generation,
                        ..
                    } if tab_id == console_id && failed_generation == generation => {
                        query_failed = true;
                    }
                    Action::QueryFinished {
                        tab_id,
                        generation: finished_generation,
                        ..
                    } if tab_id == console_id && finished_generation == generation => {
                        panic!(
                            "release command must cancel rather than finish the in-flight query"
                        );
                    }
                    _ => {}
                }
            }
            assert!(
                query_failed,
                "released DuckDB query must report cancellation"
            );
            assert!(
                !runtime
                    .duckdb_query_interrupts
                    .lock()
                    .unwrap()
                    .contains_key(&(console_id, generation))
            );
            assert!(
                !runtime
                    .duckdb_query_generations
                    .lock()
                    .unwrap()
                    .contains(&(console_id, generation))
            );
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while runtime
                    .query_tasks
                    .get(&(console_id, generation))
                    .is_some_and(|task| !task.is_finished())
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("cancelled query task must exit before the next lifecycle case");

            if release_generation {
                assert_eq!(runtime.duckdb_sessions.lock().await.generation_count(), 0);
            } else {
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    while !runtime.background_tasks.iter().all(JoinHandle::is_finished) {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("console release must finish");
                assert!(
                    !runtime
                        .duckdb_sessions
                        .lock()
                        .await
                        .has_console_session(identity, &target, console_id)
                );

                let reopened = runtime
                    .duckdb_sessions
                    .lock()
                    .await
                    .console_session(identity, target.clone(), console_id, root.clone())
                    .unwrap();
                assert!(reopened.execute("SELECT 42").await.is_ok());
                drop(reopened);
            }
        }
    }

    #[test]
    fn clipboard_failure_feedback_is_not_payload_bearing() {
        let message = clipboard_write_failure_message();

        assert_eq!(message, "Clipboard unavailable");
        assert!(!message.contains("secret"));
    }

    #[test]
    fn clickhouse_mutation_network_failure_is_unknown_only_after_send_boundary() {
        use crate::{db::ErrorCategory, profile::DatabaseKind};

        assert!(catalog_mutation_outcome_unknown(
            DatabaseKind::ClickHouse,
            ErrorCategory::Network,
            true,
        ));
        assert!(!catalog_mutation_outcome_unknown(
            DatabaseKind::ClickHouse,
            ErrorCategory::Permission,
            true,
        ));
        assert!(!catalog_mutation_outcome_unknown(
            DatabaseKind::ClickHouse,
            ErrorCategory::Network,
            false,
        ));
        assert!(!catalog_mutation_outcome_unknown(
            DatabaseKind::Postgres,
            ErrorCategory::Network,
            true,
        ));
    }

    #[test]
    fn catalog_relation_reconciliation_retires_old_and_admits_new_identity() {
        let connection = ConnectionIdentity {
            profile_id: Uuid::new_v4(),
            generation: 1,
        };
        let old = crate::db::catalog::CatalogId::new(
            connection.profile_id,
            crate::db::catalog::CatalogKind::Table,
            ["public", "users", "1"],
        );
        let new = crate::db::catalog::CatalogId::new(
            connection.profile_id,
            crate::db::catalog::CatalogKind::Table,
            ["public", "accounts", "2"],
        );
        let known = StdMutex::new(HashSet::from([(connection, old.clone())]));
        let target = crate::db::catalog::CatalogTarget::objects(
            crate::db::catalog::CatalogId::new(
                connection.profile_id,
                crate::db::catalog::CatalogKind::Schema,
                ["public"],
            ),
            crate::db::catalog::ObjectGroup::Tables,
        )
        .unwrap();
        let targets = StdMutex::new(HashMap::from([((connection, old.clone()), target.clone())]));

        reconcile_catalog_relation(&known, &targets, connection, old.clone(), new.clone());

        assert!(!known.lock().unwrap().contains(&(connection, old)));
        assert!(known.lock().unwrap().contains(&(connection, new.clone())));
        assert_eq!(
            targets.lock().unwrap().get(&(connection, new)),
            Some(&target)
        );
    }

    #[tokio::test]
    async fn quarantine_removal_requires_exact_connection_identity() {
        let profile = import_connection_url("sqlite::memory:", Some("runtime-test"))
            .unwrap()
            .profile;
        let database = DatabaseConnection::connect(&profile, None).await.unwrap();
        let identity = ConnectionIdentity {
            profile_id: profile.id,
            generation: 2,
        };
        let key = ConnectionKey::new(identity, ExecutionTarget::from_profile(&profile));
        let target = key.target.clone();
        let mut active = HashMap::from([(key, ActiveConnection { database, target })]);

        assert!(
            take_active_connection(
                &mut active,
                ConnectionIdentity {
                    profile_id: profile.id,
                    generation: 1,
                }
            )
            .is_none()
        );
        assert_eq!(active.len(), 1);

        let removed = take_active_connection(
            &mut active,
            ConnectionIdentity {
                profile_id: profile.id,
                generation: 2,
            },
        );
        assert!(removed.is_some());
        assert!(active.is_empty());
        removed.unwrap().database.close().await;
    }

    #[tokio::test]
    async fn manual_commit_propagates_structured_unknown_outcome() {
        let profile = import_connection_url("cockroachdb://root@localhost/defaultdb", None)
            .unwrap()
            .profile;
        let connection = ConnectionIdentity {
            profile_id: profile.id,
            generation: 1,
        };
        let target = ExecutionTarget::from_profile(&profile);
        let tab_id = Uuid::new_v4();
        let (event_sender, mut events) = mpsc::unbounded_channel();
        let temp = tempfile::tempdir().unwrap();
        let mut runtime = Runtime::new(
            vec![profile],
            HashSet::new(),
            HashMap::new(),
            None,
            ProfileStore::new(temp.path().join("connections.toml")),
            Arc::new(crate::persistence::secrets::NativeSecretStore),
            event_sender,
        );
        let (request_sender, mut requests) = mpsc::unbounded_channel();
        let worker_handle = tokio::spawn(async move {
            while let Some(request) = requests.recv().await {
                match request {
                    TransactionRequest::Commit { reply } => {
                        let _ = reply.send(Err(crate::db::transaction::TransactionError::relation(
                            crate::db::transaction::RelationMutationDiagnostic {
                                category: crate::db::transaction::RelationMutationCategory::ConnectionUnknown,
                                sqlstate: Some("40003".into()), operation: "commit".into(), relation: "CockroachDB transaction".into(),
                                context: None, message: "commit outcome is unknown".into(),
                            })));
                    }
                    TransactionRequest::Shutdown => break,
                    _ => panic!("unexpected request"),
                }
            }
            WorkerDisposition::Quarantine
        });
        runtime.manual_transactions.insert(
            tab_id,
            ManualTransactionEntry {
                connection,
                target,
                console_id: tab_id,
                transaction_id: Uuid::new_v4(),
                transaction_generation: 4,
                request_sender,
                worker_handle,
                cancellation_sender: None,
                forced_close_handle: ForcedCloseHandle::new(),
            },
        );
        runtime.manual_commit(connection, tab_id, 2, 4);
        let action = timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(action, Action::ManualCommitFailed { unknown: true, message, .. } if message.contains("commit outcome is unknown") && message.contains("SQLSTATE 40003") && !message.contains("lazydb-relation-diagnostic"))
        );
        runtime.shutdown().await;
    }

    #[tokio::test]
    async fn manual_page_cancel_and_rollback_render_structured_diagnostics_safely() {
        use crate::db::transaction::{
            RelationMutationCategory, RelationMutationDiagnostic, TransactionError,
        };
        use crate::model::pagination::{PageRequest, PageSize};

        let profile = import_connection_url("cockroachdb://root@localhost/defaultdb", None)
            .unwrap()
            .profile;
        let connection = ConnectionIdentity {
            profile_id: profile.id,
            generation: 1,
        };
        let target = ExecutionTarget::from_profile(&profile);
        let tab_id = Uuid::new_v4();
        let (event_sender, mut events) = mpsc::unbounded_channel();
        let temp = tempfile::tempdir().unwrap();
        let mut runtime = Runtime::new(
            vec![profile],
            HashSet::new(),
            HashMap::new(),
            None,
            ProfileStore::new(temp.path().join("connections.toml")),
            Arc::new(crate::persistence::secrets::NativeSecretStore),
            event_sender,
        );
        let (request_sender, mut requests) = mpsc::unbounded_channel();
        let worker_handle = tokio::spawn(async move {
            let diagnostic = |operation: &str| {
                TransactionError::relation(RelationMutationDiagnostic {
                    category: RelationMutationCategory::InvalidRequest,
                    sqlstate: Some("40001".into()),
                    operation: operation.into(),
                    relation: "CockroachDB transaction".into(),
                    context: None,
                    message: "ROLLBACK and restart the entire transaction manually".into(),
                })
            };
            while let Some(request) = requests.recv().await {
                match request {
                    TransactionRequest::Page { cancel, reply, .. } => {
                        cancel
                            .await
                            .expect("manual page cancellation must reach its worker");
                        let _ = reply.send(Err(diagnostic("execute")));
                    }
                    TransactionRequest::Rollback { reply } => {
                        let _ = reply.send(Err(diagnostic("rollback")));
                    }
                    TransactionRequest::Shutdown => break,
                    _ => panic!("unexpected request"),
                }
            }
            WorkerDisposition::Quarantine
        });
        runtime.manual_transactions.insert(
            tab_id,
            ManualTransactionEntry {
                connection,
                target: target.clone(),
                console_id: tab_id,
                transaction_id: Uuid::new_v4(),
                transaction_generation: 4,
                request_sender,
                worker_handle,
                cancellation_sender: None,
                forced_close_handle: ForcedCloseHandle::new(),
            },
        );
        runtime.manual_execute_page(
            connection,
            target,
            tab_id,
            tab_id,
            2,
            4,
            "SELECT 1".into(),
            crate::sql::SqlDialect::Postgres,
            "SELECT 1".into(),
            PageRequest::first(PageSize::Ten),
        );
        runtime.dispatch(Command::CancelManual {
            connection,
            tab_id,
            query_generation: 2,
            transaction_generation: 4,
        });
        let action = timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap();
        let Action::ManualQueryPageFailed { message, .. } = action else {
            panic!("unexpected event: {action:?}");
        };
        assert!(message.contains("execute on CockroachDB transaction"));
        assert!(message.contains("SQLSTATE 40001"));
        assert!(message.contains("ROLLBACK and restart"));
        assert!(!message.contains("lazydb-relation-diagnostic"));

        runtime.manual_rollback(connection, tab_id, 2, 4);
        let action = timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap();
        let Action::ManualRollbackFailed {
            message, unknown, ..
        } = action
        else {
            panic!("unexpected event: {action:?}");
        };
        assert!(!unknown);
        assert!(message.contains("rollback on CockroachDB transaction"));
        assert!(message.contains("SQLSTATE 40001"));
        assert!(message.contains("ROLLBACK and restart"));
        assert!(!message.contains("lazydb-relation-diagnostic"));
        runtime.shutdown().await;
    }

    #[tokio::test]
    async fn finished_manual_worker_entry_is_reaped() {
        let tab_id = Uuid::new_v4();
        let profile_id = Uuid::new_v4();
        let (request_sender, _requests) = tokio::sync::mpsc::unbounded_channel();
        let worker_handle = tokio::spawn(async { WorkerDisposition::Committed });
        tokio::task::yield_now().await;
        assert!(worker_handle.is_finished());
        let mut entries = HashMap::from([(
            tab_id,
            ManualTransactionEntry {
                connection: ConnectionIdentity {
                    profile_id,
                    generation: 1,
                },
                target: ExecutionTarget {
                    profile_id,
                    database: ":memory:".to_owned(),
                    schema: Some("main".to_owned()),
                },
                console_id: tab_id,
                transaction_id: Uuid::nil(),
                transaction_generation: 1,
                request_sender,
                worker_handle,
                cancellation_sender: None,
                forced_close_handle: ForcedCloseHandle::new(),
            },
        )]);

        reap_finished_manual_worker(&mut entries, tab_id);

        assert!(!entries.contains_key(&tab_id));
    }
}

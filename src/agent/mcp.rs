use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use rmcp::model::{Implementation, ServerCapabilities, ServerInfo};
use rmcp::schemars;
use rmcp::schemars::JsonSchema;
use rmcp::{
    ServiceExt,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    tool, tool_handler, tool_router,
    transport::stdio,
};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    data_ops::{
        BackupScope, DataEndpoint, DataJobPlan, DataJobService, DataJobSpec, DataOperation,
        NativeToolPaths,
    },
    profile::DatabaseKind,
};

use super::{
    policy::{WriteCapability, WritePolicy, write_capability},
    selection::SelectionReason,
    service::AgentService,
};

mod data_tasks;
mod http;
use data_tasks::McpDataTasks;

/// Archive directories explicitly authorized when the MCP server starts.
#[derive(Clone, Debug, Default, Serialize)]
pub struct DataOperationDirs {
    pub backup: Option<PathBuf>,
    pub restore: Option<PathBuf>,
    pub copy: Option<PathBuf>,
}

impl DataOperationDirs {
    fn resolve(mut self, root: &Path) -> anyhow::Result<Self> {
        for (flag, setting) in [
            ("--backup-dir", &mut self.backup),
            ("--restore-dir", &mut self.restore),
            ("--copy-dir", &mut self.copy),
        ] {
            if let Some(path) = setting {
                *path = project_data_path(root, path, true)
                    .map_err(|error| anyhow::anyhow!("{flag}: {error}"))?;
                anyhow::ensure!(path.is_dir(), "{flag} requires an existing directory.");
            }
        }
        Ok(self)
    }

    fn allows(&self, spec: &DataJobSpec) -> bool {
        let directory = match spec.operation {
            DataOperation::Backup => &self.backup,
            DataOperation::Restore => &self.restore,
            DataOperation::Copy => &self.copy,
        };
        directory
            .as_ref()
            .is_some_and(|dir| spec.artifact.starts_with(dir))
    }
}

#[derive(Clone)]
pub struct AgentMcpServer {
    service: Arc<AgentService>,
    policy: WritePolicy,
    data_dirs: DataOperationDirs,
    data_tasks: Arc<McpDataTasks>,
    tool_router: ToolRouter<Self>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct QueryInput {
    pub connection: Option<String>,
    pub sql: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct MongoQueryInput {
    pub connection: Option<String>,
    pub database: String,
    /// One supported read-only Mongo command encoded as a single JSON object.
    pub command: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct MongoCollectionInput {
    pub connection: Option<String>,
    pub database: String,
    pub collection: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct MongoChangeInput {
    pub connection: Option<String>,
    pub database: String,
    /// One supported Mongo insert, update, or delete command as ordered JSON text.
    pub command: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ContextInput {
    pub connection: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct SchemaSearchInput {
    pub connection: Option<String>,
    pub query: String,
    pub limit: Option<usize>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct DescribeInput {
    pub connection: Option<String>,
    /// Exact table or view name, optionally qualified by schema and database.
    pub name: String,
    /// Include the adapter's DDL in the response.
    #[serde(default)]
    pub include_ddl: bool,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct RelationshipsInput {
    pub connection: Option<String>,
    /// Exact relation name or describe_name from search_schema.
    pub name: String,
    /// Outgoing, incoming or both (default).
    #[serde(default)]
    pub direction: super::catalog::RelationshipDirection,
    /// Maximum number of whole constraints (1–100, default 50).
    pub limit: Option<usize>,
    /// Opaque next_cursor from the previous page for this object and direction.
    pub cursor: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct FileInput {
    pub connection: Option<String>,
    pub path: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DataOperationInput {
    Backup,
    Restore,
    Copy,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DataEndpointInput {
    pub profile_id: String,
    pub database: String,
}

impl TryFrom<DataEndpointInput> for DataEndpoint {
    type Error = String;

    fn try_from(input: DataEndpointInput) -> Result<Self, Self::Error> {
        Ok(Self {
            profile_id: Uuid::parse_str(&input.profile_id)
                .map_err(|_| "The task references an unavailable connection.".to_owned())?,
            database: input.database,
        })
    }
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanDataOperationInput {
    pub operation: DataOperationInput,
    /// Backup only. Omit for a full database. Use exact names, never patterns.
    /// PostgreSQL tables require schema and name. MySQL/MariaDB use name.
    #[serde(default, skip_serializing_if = "BackupScope::is_database")]
    pub scope: BackupScope,
    pub source: Option<DataEndpointInput>,
    pub destination: Option<DataEndpointInput>,
    pub artifact: String,
}

impl TryFrom<PlanDataOperationInput> for DataJobSpec {
    type Error = String;

    fn try_from(input: PlanDataOperationInput) -> Result<Self, Self::Error> {
        Ok(Self {
            scope: input.scope,
            operation: match input.operation {
                DataOperationInput::Backup => DataOperation::Backup,
                DataOperationInput::Restore => DataOperation::Restore,
                DataOperationInput::Copy => DataOperation::Copy,
            },
            source: input.source.map(DataEndpoint::try_from).transpose()?,
            destination: input.destination.map(DataEndpoint::try_from).transpose()?,
            artifact: PathBuf::from(input.artifact),
            tools: NativeToolPaths::default(),
        })
    }
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListDataTasksInput {
    pub limit: Option<usize>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GetDataTaskInput {
    pub id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExecuteBackupInput {
    /// ID of a backup plan reviewed in this MCP session.
    pub plan_id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExecuteDestinationInput {
    pub plan_id: String,
    /// Exact destination from the reviewed plan, including the new database name or SQLite path.
    pub destination: DataEndpointInput,
}

#[derive(Serialize)]
struct McpDataOperationPlan<'a> {
    review_only: bool,
    execution_available: bool,
    message: &'static str,
    plan: &'a DataJobPlan,
}

#[derive(Debug, Serialize)]
struct McpContext<'a> {
    #[serde(flatten)]
    context: crate::agent::types::AgentContext,
    selection_source: &'static str,
    server_write_policy: &'static str,
    write_capability: McpWriteCapability,
    data_operation_dirs: &'a DataOperationDirs,
    backup_capabilities: McpBackupCapabilities,
}

#[derive(Debug, Serialize)]
struct McpBackupCapabilities {
    scopes: &'static [&'static str],
    execution_enabled: bool,
}

#[derive(Debug, Serialize)]
struct McpWriteCapability {
    allowed: bool,
    denial_reason: Option<&'static str>,
    message: Option<String>,
}

impl AgentMcpServer {
    pub fn new(service: AgentService, policy: WritePolicy) -> Self {
        Self::configured(service, policy, DataOperationDirs::default())
    }

    fn configured(
        service: AgentService,
        policy: WritePolicy,
        data_dirs: DataOperationDirs,
    ) -> Self {
        let mut tool_router = Self::tool_router();
        for (tool, directory) in [
            ("execute_backup", &data_dirs.backup),
            ("execute_restore", &data_dirs.restore),
            ("execute_copy", &data_dirs.copy),
        ] {
            if directory.is_none() {
                tool_router.remove_route(tool);
            }
        }
        Self {
            service: Arc::new(service.with_mcp_query_pool()),
            policy,
            data_dirs,
            data_tasks: Arc::new(McpDataTasks::default()),
            tool_router,
        }
    }

    pub async fn serve_stdio(self) -> anyhow::Result<()> {
        let agent_service = self.service.clone();
        let tasks = self.data_tasks.clone();
        let service = match ServiceExt::serve(self, stdio()).await {
            Ok(service) => service,
            Err(error) => {
                agent_service.shutdown().await;
                return Err(error.into());
            }
        };
        let result = service.waiting().await;
        tasks.shutdown().await;
        agent_service.shutdown().await;
        result?;
        Ok(())
    }

    pub fn context_json(&self, connection: Option<&str>) -> Result<String, String> {
        let selected = self
            .service
            .select(connection)
            .map_err(|error| error.message)?;
        let context = self
            .service
            .context(connection)
            .map_err(|error| error.message)?;
        let write_capability = match write_capability(selected.profile, self.policy) {
            WriteCapability::Allowed => McpWriteCapability {
                allowed: true,
                denial_reason: None,
                message: None,
            },
            WriteCapability::Denied(error) => McpWriteCapability {
                allowed: false,
                denial_reason: Some(error.reason()),
                message: Some(error.to_string()),
            },
        };
        serde_json::to_string(&McpContext {
            context,
            selection_source: match selected.reason {
                SelectionReason::SoleProject | SelectionReason::SoleGlobal => "automatic",
                _ if connection.is_some_and(|s| !s.trim().is_empty()) => "explicit",
                _ => "server_default",
            },
            server_write_policy: self.policy.as_str(),
            write_capability,
            data_operation_dirs: &self.data_dirs,
            backup_capabilities: McpBackupCapabilities {
                scopes: BackupScope::supported(selected.profile.kind),
                execution_enabled: self.data_dirs.backup.is_some()
                    && !BackupScope::supported(selected.profile.kind).is_empty(),
            },
        })
        .map_err(|error| error.to_string())
    }

    fn scope_data_paths(
        &self,
        service: &DataJobService,
        spec: &mut DataJobSpec,
        require_inputs: bool,
    ) -> Result<(), String> {
        service
            .check_access(spec)
            .map_err(|error| error.to_string())?;
        spec.artifact = project_data_path(
            self.service.project_root(),
            &spec.artifact,
            require_inputs && spec.operation == DataOperation::Restore,
        )?;
        for (endpoint, source) in [
            (spec.source.as_mut(), true),
            (spec.destination.as_mut(), false),
        ] {
            let Some(endpoint) = endpoint else {
                continue;
            };
            let profile = service
                .profiles()
                .iter()
                .find(|profile| profile.id == endpoint.profile_id)
                .ok_or_else(|| "The task references an unavailable connection.".to_owned())?;
            if profile.kind == DatabaseKind::Sqlite {
                endpoint.database = project_data_path(
                    self.service.project_root(),
                    Path::new(&endpoint.database),
                    require_inputs && source,
                )?
                .to_str()
                .ok_or_else(|| "SQLite data-operation paths must be valid UTF-8.".to_owned())?
                .to_owned();
            }
        }
        Ok(())
    }

    fn data_result_json(&self, result: &impl Serialize) -> Result<String, String> {
        let json = serde_json::to_string(result).map_err(|error| error.to_string())?;
        if json.len() > self.service.max_result_bytes {
            return Err("The data-task result exceeds the server result-size limit.".to_owned());
        }
        Ok(json)
    }

    async fn start_reviewed_task(
        &self,
        operation: DataOperation,
        plan_id: &str,
        destination: Option<DataEndpoint>,
    ) -> Result<String, String> {
        let id = Uuid::parse_str(plan_id).map_err(|_| "Invalid data plan ID.".to_owned())?;
        let service = self.service.data_job_service().map_err(|e| e.to_string())?;
        let response = self.data_result_json(&serde_json::json!({ "task_id": id }))?;
        let validate = |plan: &DataJobPlan, service: &DataJobService| {
            let mut spec = plan.spec.clone();
            self.scope_data_paths(service, &mut spec, true)?;
            if spec != plan.spec || !self.data_dirs.allows(&spec) {
                return Err(
                    "The reviewed paths changed or the archive directory is unauthorized.".into(),
                );
            }
            if spec.destination != destination {
                return Err("The supplied destination must match the reviewed destination.".into());
            }
            Ok(())
        };
        self.data_tasks
            .start(id, operation, service, self.policy, validate)
            .await?;
        Ok(response)
    }
}

#[tool_router(router = tool_router)]
impl AgentMcpServer {
    /// Return the current project and selected LazyDB connection context.
    #[tool(name = "get_context", annotations(read_only_hint = true))]
    async fn get_context(&self, input: Parameters<ContextInput>) -> Result<String, String> {
        let connection = input.0.connection.filter(|value| !value.is_empty());
        self.context_json(connection.as_deref())
    }

    /// List current-project and global connections visible to this server.
    #[tool(name = "list_connections", annotations(read_only_hint = true))]
    async fn list_connections(&self) -> Result<String, String> {
        serde_json::to_string(&self.service.connections()).map_err(|e| e.to_string())
    }

    #[tool(
        name = "plan_data_operation",
        description = "Review a native backup, restore, or same-engine copy. For backup, omit scope for a full database, or select exact tables (PostgreSQL, MySQL, MariaDB) or schemas (PostgreSQL). Check get_context.backup_capabilities, plan.native.selection and external dependencies. Preflight does not create archives or databases. Paths are relative to the project root. See get_context for authorized archive directories. If execution_available is true, call the matching execution tool with plan.id. For restore/copy also pass plan.spec.destination unchanged. Database write policy and profile restrictions apply.",
        annotations(read_only_hint = true, destructive_hint = false)
    )]
    async fn plan_data_operation(
        &self,
        input: Parameters<PlanDataOperationInput>,
    ) -> Result<String, String> {
        let mut spec = DataJobSpec::try_from(input.0)?;
        let service = self
            .service
            .data_job_service()
            .map_err(|error| error.to_string())?;
        service
            .check_access(&spec)
            .map_err(|error| error.to_string())?;
        if let Some(destination) = &spec.destination {
            let profile = service
                .profiles()
                .iter()
                .find(|profile| profile.id == destination.profile_id)
                .ok_or_else(|| "The task references an unavailable connection.".to_owned())?;
            if let WriteCapability::Denied(error) = write_capability(profile, self.policy) {
                return Err(error.to_string());
            }
        }
        self.scope_data_paths(&service, &mut spec, true)?;
        let plan = service
            .plan(spec, self.policy, CancellationToken::new())
            .await
            .map_err(|error| error.to_string())?;
        let execution_available = self.data_dirs.allows(&plan.spec);
        let message = if execution_available {
            "Reviewed only; no output artifact or destination database was created. Use the matching execution tool in this session, then poll get_data_task with the returned task_id."
        } else {
            "Review only: no output artifact or destination database was created. MCP execution requires an authorized archive directory for this operation. See get_context or execute through the LazyDB CLI or TUI."
        };
        let result = self.data_result_json(&McpDataOperationPlan {
            review_only: true,
            execution_available,
            message,
            plan: &plan,
        })?;
        if execution_available {
            self.data_tasks.remember(plan)?;
        }
        Ok(result)
    }

    #[tool(
        name = "execute_backup",
        description = "Start the reviewed backup with its exact scope in the authorized backup directory. Writes an archive and manifest. The returned task_id identifies a started task; poll get_data_task for its outcome.",
        annotations(read_only_hint = false, destructive_hint = false)
    )]
    async fn execute_backup(
        &self,
        input: Parameters<ExecuteBackupInput>,
    ) -> Result<String, String> {
        self.start_reviewed_task(DataOperation::Backup, &input.0.plan_id, None)
            .await
    }

    #[tool(
        name = "execute_restore",
        description = "Start a reviewed restore from the authorized archive directory into the specified new database or SQLite file. Pass the exact destination from plan.spec.destination. Poll get_data_task with the returned task_id.",
        annotations(read_only_hint = false, destructive_hint = true)
    )]
    async fn execute_restore(
        &self,
        input: Parameters<ExecuteDestinationInput>,
    ) -> Result<String, String> {
        self.start_reviewed_task(
            DataOperation::Restore,
            &input.0.plan_id,
            Some(input.0.destination.try_into()?),
        )
        .await
    }

    #[tool(
        name = "execute_copy",
        description = "Start a reviewed same-engine copy into the specified new database or SQLite file and retain the intermediate archive. Pass the exact destination from plan.spec.destination. Poll get_data_task with the returned task_id.",
        annotations(read_only_hint = false, destructive_hint = true)
    )]
    async fn execute_copy(
        &self,
        input: Parameters<ExecuteDestinationInput>,
    ) -> Result<String, String> {
        self.start_reviewed_task(
            DataOperation::Copy,
            &input.0.plan_id,
            Some(input.0.destination.try_into()?),
        )
        .await
    }

    #[tool(
        name = "list_data_tasks",
        description = "List recent native data-task records whose connections and artifact/SQLite paths are visible in the current project. Returns up to 50 tasks by default, at most 100. Does not execute any data operation.",
        annotations(read_only_hint = true, destructive_hint = false)
    )]
    async fn list_data_tasks(
        &self,
        input: Parameters<ListDataTasksInput>,
    ) -> Result<String, String> {
        let service = self
            .service
            .data_job_service()
            .map_err(|_| "Data-task history is unavailable.".to_owned())?;
        let tasks = service
            .store()
            .list()
            .map_err(|_| "Data-task history is unavailable.".to_owned())?;
        let limit = input.0.limit.unwrap_or(50).clamp(1, 100);
        let tasks = tasks
            .into_iter()
            .filter(|task| {
                self.scope_data_paths(&service, &mut task.plan.spec.clone(), false)
                    .is_ok()
            })
            .take(limit)
            .collect::<Vec<_>>();
        self.data_result_json(&tasks)
    }

    #[tool(
        name = "get_data_task",
        description = "Inspect a native data task visible in the current project, including its status and verification. Hidden and missing tasks are unavailable. Does not execute or rerun the task.",
        annotations(read_only_hint = true, destructive_hint = false)
    )]
    async fn get_data_task(&self, input: Parameters<GetDataTaskInput>) -> Result<String, String> {
        let unavailable = || "The data task is unavailable.".to_owned();
        let id = Uuid::parse_str(&input.0.id).map_err(|_| unavailable())?;
        let service = self.service.data_job_service().map_err(|_| unavailable())?;
        let task = service.store().load(id).map_err(|_| unavailable())?;
        self.scope_data_paths(&service, &mut task.plan.spec.clone(), false)
            .map_err(|_| unavailable())?;
        self.data_result_json(&task)
    }

    /// Search the selected connection's schema catalog.
    #[tool(name = "search_schema", annotations(read_only_hint = true))]
    async fn search_schema(&self, input: Parameters<SchemaSearchInput>) -> Result<String, String> {
        let input = input.0;
        let result = self
            .service
            .search_schema(
                input.connection.as_deref(),
                input.query,
                input.limit.unwrap_or(100),
            )
            .await
            .map_err(|error| error.message)?;
        serde_json::to_string(&result).map_err(|e| e.to_string())
    }

    /// Inspect one exact table or view, including columns, constraints and indexes.
    #[tool(name = "describe_object", annotations(read_only_hint = true))]
    async fn describe_object(&self, input: Parameters<DescribeInput>) -> Result<String, String> {
        let input = input.0;
        let result = self
            .service
            .describe_object(input.connection.as_deref(), &input.name, input.include_ddl)
            .await
            .map_err(|error| error.message)?;
        serde_json::to_string(&result).map_err(|error| error.to_string())
    }

    /// List one hop of declared foreign keys without reading table data.
    /// Column pairs are ordered from child to parent. Follow next_cursor for additional pages.
    #[tool(name = "get_relationships", annotations(read_only_hint = true))]
    async fn get_relationships(
        &self,
        input: Parameters<RelationshipsInput>,
    ) -> Result<String, String> {
        let input = input.0;
        let result = self
            .service
            .relationships(
                input.connection.as_deref(),
                &input.name,
                input.direction,
                input.limit.unwrap_or(50),
                input.cursor.as_deref(),
            )
            .await
            .map_err(|error| error.message)?;
        serde_json::to_string(&result).map_err(|error| error.to_string())
    }

    /// Execute a project-local SQL file subject to LazyDB write policy. Client
    /// approval does not override --write-policy, a read-only profile,
    /// production restrictions, or database grants.
    #[tool(
        name = "execute_file",
        description = "Execute a project-local SQL file subject to LazyDB write policy. Client approval does not override --write-policy, a read-only profile, production restrictions, or database grants.",
        annotations(read_only_hint = false, destructive_hint = true)
    )]
    async fn execute_file(&self, input: Parameters<FileInput>) -> Result<String, String> {
        let input = input.0;
        let path = std::path::PathBuf::from(input.path)
            .canonicalize()
            .map_err(|error| error.to_string())?;
        if !path.starts_with(self.service.project_root()) {
            return Err("SQL file is outside the project root".to_owned());
        }
        let sql = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
        let result = self
            .service
            .execute(input.connection.as_deref(), &sql, self.policy)
            .await
            .map_err(|error| error.message)?;
        serde_json::to_string(&result).map_err(|error| error.to_string())
    }

    /// Execute a read-only query against the selected connection.
    #[tool(name = "query", annotations(read_only_hint = true))]
    async fn query(&self, input: Parameters<QueryInput>) -> Result<String, String> {
        let input = input.0;
        let result = self
            .service
            .query(input.connection.as_deref(), &input.sql)
            .await
            .map_err(|error| error.message)?;
        serde_json::to_string(&result).map_err(|e| e.to_string())
    }

    /// Execute a supported read-only Mongo command and return Canonical EJSON.
    #[tool(name = "mongo_query", annotations(read_only_hint = true))]
    async fn mongo_query(&self, input: Parameters<MongoQueryInput>) -> Result<String, String> {
        let input = input.0;
        let result = self
            .service
            .mongo_query(input.connection.as_deref(), &input.database, &input.command)
            .await
            .map_err(|error| error.message)?;
        serde_json::to_string(&result).map_err(|error| error.to_string())
    }

    /// Execute an explicitly authorized MongoDB change. Server write policy and profile restrictions always apply.
    #[tool(
        name = "mongo_execute_change",
        annotations(read_only_hint = false, destructive_hint = true)
    )]
    async fn mongo_execute_change(
        &self,
        input: Parameters<MongoChangeInput>,
    ) -> Result<String, String> {
        let input = input.0;
        let result = self
            .service
            .mongo_execute_change(
                input.connection.as_deref(),
                &input.database,
                &input.command,
                self.policy,
            )
            .await
            .map_err(|error| error.message)?;
        serde_json::to_string(&result).map_err(|error| error.to_string())
    }

    #[tool(name = "mongo_list_collections", annotations(read_only_hint = true))]
    async fn mongo_list_collections(
        &self,
        input: Parameters<MongoCollectionInput>,
    ) -> Result<String, String> {
        let input = input.0;
        let collections = self
            .service
            .mongo_list_collections(input.connection.as_deref(), &input.database)
            .await
            .map_err(|error| error.message)?;
        serde_json::to_string(&collections).map_err(|error| error.to_string())
    }

    #[tool(name = "mongo_describe_collection", annotations(read_only_hint = true))]
    async fn mongo_describe_collection(
        &self,
        input: Parameters<MongoCollectionInput>,
    ) -> Result<String, String> {
        let input = input.0;
        let collection = input
            .collection
            .ok_or_else(|| "collection is required".to_owned())?;
        let description = self
            .service
            .mongo_describe_collection(input.connection.as_deref(), &input.database, &collection)
            .await
            .map_err(|error| error.message)?;
        serde_json::to_string(&description).map_err(|error| error.to_string())
    }

    /// Execute a SQL change subject to LazyDB write policy. Client approval
    /// does not override --write-policy, a read-only profile, production
    /// restrictions, or database grants. Call get_context first to inspect
    /// effective capability.
    #[tool(
        name = "execute_change",
        description = "Execute a SQL change subject to LazyDB write policy. Client approval does not override --write-policy, a read-only profile, production restrictions, or database grants. Call get_context first to inspect effective capability.",
        annotations(read_only_hint = false, destructive_hint = true)
    )]
    async fn execute_change(&self, input: Parameters<QueryInput>) -> Result<String, String> {
        let input = input.0;
        let result = self
            .service
            .execute(input.connection.as_deref(), &input.sql, self.policy)
            .await
            .map_err(|error| error.message)?;
        serde_json::to_string(&result).map_err(|e| e.to_string())
    }
}

fn project_data_path(root: &Path, path: &Path, require_existing: bool) -> Result<PathBuf, String> {
    if path.as_os_str().is_empty() || path.to_string_lossy().chars().any(char::is_control) {
        return Err(
            "A data-operation file path without control characters is required.".to_owned(),
        );
    }
    let absolute = root.join(path);
    let resolved = match std::fs::symlink_metadata(&absolute) {
        Ok(_) => absolute
            .canonicalize()
            .map_err(|_| "Cannot resolve the data-operation file path.".to_owned())?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && !require_existing => {
            let name = absolute
                .file_name()
                .ok_or_else(|| "A data-operation file name is required.".to_owned())?;
            absolute
                .parent()
                .ok_or_else(|| "A data-operation parent directory is required.".to_owned())?
                .canonicalize()
                .map_err(|_| "The data-operation parent directory must already exist.".to_owned())?
                .join(name)
        }
        Err(_) => return Err("The data-operation input file is unavailable.".to_owned()),
    };
    if !resolved.starts_with(root) {
        return Err("The data-operation path is outside the project root.".to_owned());
    }
    Ok(resolved)
}

#[tool_handler(router = self.tool_router)]
impl rmcp::ServerHandler for AgentMcpServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("lazydb", env!("CARGO_PKG_VERSION")))
    }
}

/// Serve an isolated, read-only database. Filter the router itself so clients
/// cannot invoke a hidden tool by name, including tools added in the future.
pub async fn run_http(project: Option<&Path>, listen: std::net::SocketAddr) -> anyhow::Result<()> {
    let token = super::env::read_secret("LAZYDB_MCP_TOKEN")?.ok_or_else(|| {
        anyhow::anyhow!("set LAZYDB_MCP_TOKEN or LAZYDB_MCP_TOKEN_FILE for HTTP MCP")
    })?;
    let service = super::env::load_service(project)?;
    let mut server = AgentMcpServer::new(service, WritePolicy::Deny);
    server.tool_router.map.retain(|name, _| {
        matches!(
            name.as_ref(),
            "get_context"
                | "list_connections"
                | "search_schema"
                | "describe_object"
                | "get_relationships"
                | "query"
        )
    });
    http::serve(server, listen, token).await
}

pub async fn run(
    project: Option<PathBuf>,
    connection: Option<String>,
    policy: WritePolicy,
    config: Option<PathBuf>,
) -> anyhow::Result<()> {
    run_with_data_dirs(
        project,
        connection,
        policy,
        config,
        DataOperationDirs::default(),
    )
    .await
}

pub async fn run_with_data_dirs(
    project: Option<PathBuf>,
    connection: Option<String>,
    policy: WritePolicy,
    config: Option<PathBuf>,
    dirs: DataOperationDirs,
) -> anyhow::Result<()> {
    let project = server_project(
        project,
        std::env::var_os("CLAUDE_PROJECT_DIR").map(PathBuf::from),
    );
    let mut service = AgentService::load(project.as_deref(), config)?;
    if let Some(selector) = connection.as_deref() {
        service.set_default_connection(selector)?;
    }
    let dirs = dirs.resolve(service.project_root())?;
    AgentMcpServer::configured(service, policy, dirs)
        .serve_stdio()
        .await
}

fn server_project(explicit: Option<PathBuf>, client_project: Option<PathBuf>) -> Option<PathBuf> {
    explicit.or_else(|| client_project.filter(|p| p.is_absolute()))
}

#[cfg(test)]
mod project_tests {
    use super::*;

    #[test]
    fn archive_permissions_require_existing_project_directories() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap().join("project");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("file"), b"").unwrap();
        for invalid in ["file", "missing", ".."] {
            let dirs = DataOperationDirs {
                restore: Some(invalid.into()),
                ..Default::default()
            };
            assert!(
                dirs.resolve(&root)
                    .unwrap_err()
                    .to_string()
                    .contains("--restore-dir")
            );
        }
    }

    #[test]
    fn resolves_each_client_project_at_startup_without_pinning_setup_directory() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["project-a", "project-b"] {
            let project = dir.path().join(name);
            std::fs::create_dir_all(&project).unwrap();
            let selected = server_project(None, Some(project.clone()));
            let context =
                crate::agent::context::AgentProjectContext::resolve(selected.as_deref()).unwrap();
            assert_eq!(context.root(), project.canonicalize().unwrap());
        }
        assert_eq!(
            server_project(Some("explicit".into()), Some(dir.path().into())),
            Some("explicit".into())
        );
        assert_eq!(server_project(None, Some("relative".into())), None);
    }
}

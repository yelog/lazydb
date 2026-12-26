use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{
    agent::{
        context::{AgentProfileScope, AgentProjectContext, VisibleAgentProfile},
        query_pool::QueryPool,
        selection::{AgentError, AgentErrorCode, SelectedAgentProfile, select_profile},
        types::{AgentConnection, AgentContext, AgentQueryResult, AgentTarget, QueryOutcomeJson},
    },
    connections::DatabaseConnector,
    data_ops::{DataJobService, DataJobStore},
    db::{DatabaseConnection, query::QueryBudget},
    persistence::{
        credentials::CredentialResolver, local_credentials::LocalCredentialStore, paths::AppPaths,
        profiles::ProfileStore, secrets::NativeSecretStore,
    },
    profile::{ConnectionProfile, DatabaseKind},
};

pub const DEFAULT_MAX_ROWS: usize = 500;
pub const DEFAULT_MAX_RESULT_BYTES: usize = 1024 * 1024;
const CONNECTOR_SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

pub struct AgentService {
    project: AgentProjectContext,
    profiles: Vec<ConnectionProfile>,
    default_connection: Option<String>,
    pub(super) connector: DatabaseConnector,
    pub(super) credential_resolver: CredentialResolver,
    pub(super) max_rows: usize,
    pub(super) max_result_bytes: usize,
    data_job_store: Option<DataJobStore>,
    profile_store: Option<ProfileStore>,
    query_pool: Option<QueryPool>,
}

impl AgentService {
    pub fn load(project: Option<&Path>, config: Option<PathBuf>) -> Result<Self, AgentError> {
        let project = AgentProjectContext::resolve(project).map_err(|error| AgentError {
            code: super::selection::AgentErrorCode::NoVisibleConnections,
            message: error.to_string(),
        })?;
        let paths = AppPaths::discover().map_err(|error| AgentError {
            code: super::selection::AgentErrorCode::NoVisibleConnections,
            message: error.to_string(),
        })?;
        let explicit_config = config.is_some();
        let profile_path = config.unwrap_or_else(|| paths.profiles_file());
        let profile_store =
            ProfileStore::new(profile_path).with_credential_key_path(paths.credential_key_file());
        let data_job_directory = if explicit_config {
            profile_store
                .path()
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join("data-jobs")
        } else {
            paths.state_dir.join("data-jobs")
        };
        let profiles = profile_store.load().map_err(|error| AgentError {
            code: super::selection::AgentErrorCode::NoVisibleConnections,
            message: error.to_string(),
        })?;
        let profiles = profiles.profiles;
        let credentials = CredentialResolver::new(
            Arc::new(NativeSecretStore),
            LocalCredentialStore::new(profile_store.credential_key_path(), "lazydb")
                .with_fallback_key_path(
                    profile_store
                        .path()
                        .parent()
                        .map(|parent| parent.join("credential.key"))
                        .unwrap_or_else(|| PathBuf::from("credential.key")),
                ),
        );
        let ssh = crate::persistence::settings::AppSettings::load(paths.settings_file())
            .map(|settings| settings.connections.ssh)
            .unwrap_or_default();
        let mut service = Self::new(project, profiles, credentials)
            .with_connector(DatabaseConnector::with_ssh_config(ssh))
            .with_data_job_store(DataJobStore::new(data_job_directory));
        service.profile_store = Some(profile_store);
        Ok(service)
    }

    pub fn new(
        project: AgentProjectContext,
        profiles: Vec<ConnectionProfile>,
        credential_resolver: CredentialResolver,
    ) -> Self {
        Self {
            project,
            profiles,
            default_connection: None,
            connector: DatabaseConnector::new(),
            credential_resolver,
            max_rows: DEFAULT_MAX_ROWS,
            max_result_bytes: DEFAULT_MAX_RESULT_BYTES,
            data_job_store: None,
            profile_store: None,
            query_pool: None,
        }
    }

    pub(super) fn with_mcp_query_pool(mut self) -> Self {
        self.query_pool = Some(QueryPool::new());
        self
    }

    pub fn with_connector(mut self, connector: DatabaseConnector) -> Self {
        self.connector = connector;
        self
    }

    pub fn with_limits(mut self, max_rows: usize, max_result_bytes: usize) -> Self {
        self.max_rows = max_rows;
        self.max_result_bytes = max_result_bytes;
        self
    }

    pub fn with_data_job_store(mut self, store: DataJobStore) -> Self {
        self.data_job_store = Some(store);
        self
    }

    /// Planning, execution and history each enforce current project permissions.
    pub fn data_job_service(&self) -> anyhow::Result<DataJobService> {
        let current;
        let profiles = if let Some(store) = &self.profile_store {
            current = store
                .load()
                .map_err(|_| anyhow::anyhow!("Cannot reload saved connections for data tasks."))?;
            &current.profiles
        } else {
            &self.profiles
        };
        let store = match &self.data_job_store {
            Some(store) => store.clone(),
            None => DataJobStore::new(AppPaths::discover()?.state_dir.join("data-jobs")),
        };
        let profiles = self
            .project
            .visible_profiles(profiles)
            .into_iter()
            .map(|entry| {
                let mut profile = entry.profile.clone();
                if let Some(path) = &mut profile.sqlite_path
                    && path.is_relative()
                {
                    *path = self.project_root().join(&*path);
                }
                profile
            })
            .collect();
        Ok(DataJobService::new(
            profiles,
            Arc::new(self.credential_resolver.clone()),
            self.connector.clone(),
            store,
        ))
    }

    pub async fn shutdown(&self) {
        let shutdown = async {
            let pool = async {
                if let Some(pool) = &self.query_pool {
                    pool.shutdown().await;
                }
            };
            tokio::join!(pool, self.connector.shutdown());
        };
        let _ = tokio::time::timeout(CONNECTOR_SHUTDOWN_TIMEOUT, shutdown).await;
    }

    pub fn visible_profiles(&self) -> Vec<VisibleAgentProfile<'_>> {
        self.project.visible_profiles(&self.profiles)
    }

    pub fn project_root(&self) -> &Path {
        self.project.root()
    }

    pub(super) fn set_default_connection(&mut self, selector: &str) -> Result<(), AgentError> {
        // Pin the visible identity, so a later rename cannot redirect the session.
        self.default_connection = Some(self.select(Some(selector))?.profile.id.to_string());
        Ok(())
    }

    fn effective_selector<'a>(&'a self, selector: Option<&'a str>) -> Option<&'a str> {
        selector
            .filter(|s| !s.trim().is_empty())
            .or(self.default_connection.as_deref())
    }

    pub fn select(&self, selector: Option<&str>) -> Result<SelectedAgentProfile<'_>, AgentError> {
        let visible = self.visible_profiles();
        select_profile(&visible, self.effective_selector(selector))
    }

    pub fn connections(&self) -> Vec<AgentConnection> {
        self.visible_profiles()
            .into_iter()
            .map(|entry| project_connection(entry.profile, entry.scope))
            .collect()
    }

    pub fn context(&self, selector: Option<&str>) -> Result<AgentContext, AgentError> {
        let selected = self.select(selector)?;
        Ok(AgentContext {
            project_root: self.project.root().display().to_string(),
            project_name: self.project.project.display_name.clone(),
            connections: self.connections(),
            selected_connection: selected.profile.id.to_string(),
        })
    }

    pub async fn query(
        &self,
        selector: Option<&str>,
        sql: &str,
    ) -> Result<AgentQueryResult, AgentError> {
        let original = self.select(selector)?;
        let current;
        let selected = if let (Some(pool), Some(store)) = (&self.query_pool, &self.profile_store)
            && original.profile.kind == DatabaseKind::Postgres
        {
            // A running MCP process may outlive a saved access grant. Recheck
            // visibility and ambiguity without silently picking a new default.
            current = store.load().map_err(|_| {
                pool.invalidate();
                AgentError {
                    code: AgentErrorCode::NoVisibleConnections,
                    message: "Cannot reload saved connections for this query.".into(),
                }
            })?;
            let visible = self.project.visible_profiles(&current.profiles);
            let latest = select_profile(&visible, self.effective_selector(selector))
                .inspect_err(|_| pool.invalidate())?;
            if latest.profile.id != original.profile.id {
                pool.invalidate();
                return Err(AgentError {
                    code: AgentErrorCode::ConnectionNotFound,
                    message: "The selected connection has changed.".into(),
                });
            }
            latest
        } else {
            original
        };
        super::policy::authorize_query(selected.profile, sql).map_err(|error| AgentError {
            code: AgentErrorCode::PolicyDenied,
            message: format!("query rejected: {}", error.explain(selected.profile, sql)),
        })?;
        let password = self
            .credential_resolver
            .resolve_headless(selected.profile)
            .await
            .map_err(|error| {
                if let Some(pool) = &self.query_pool {
                    pool.invalidate();
                }
                AgentError {
                    code: AgentErrorCode::CredentialFailure,
                    message: error.to_string(),
                }
            })?;
        let budget = QueryBudget {
            max_rows: self.max_rows,
            max_bytes: self.max_result_bytes,
        };
        let db_error = |error: crate::db::DatabaseError| AgentError {
            code: AgentErrorCode::DatabaseFailure,
            message: error.to_string(),
        };
        let outcome = if let (Some(pool), Some(password)) = (&self.query_pool, password.as_ref())
            && QueryPool::eligible(selected.profile)
        {
            pool.query(selected.profile, password, sql, budget).await
        } else {
            if let Some(pool) = &self.query_pool {
                pool.invalidate();
            }
            let connection = self
                .connector
                .connect(selected.profile, password.as_ref())
                .await
                .map_err(db_error)?;
            let outcome = connection.execute_with_budget(sql, budget).await;
            connection.close().await;
            outcome
        }
        .map_err(db_error)?;
        let json = QueryOutcomeJson::from(outcome);
        Ok(AgentQueryResult {
            target: AgentTarget {
                connection: project_connection(selected.profile, selected.scope),
                schema: selected.profile.default_schema.clone(),
            },
            outcome: json,
        })
    }

    pub async fn mongo_query(
        &self,
        selector: Option<&str>,
        database: &str,
        command_text: &str,
    ) -> Result<super::mongodb::MongoAgentResult, AgentError> {
        super::mongodb::execute(self, selector, database, command_text).await
    }

    pub async fn mongo_execute_change(
        &self,
        selector: Option<&str>,
        database: &str,
        command_text: &str,
        write_policy: super::policy::WritePolicy,
    ) -> Result<super::mongodb::MongoAgentChangeResult, AgentError> {
        super::mongodb::execute_change(self, selector, database, command_text, write_policy).await
    }

    pub async fn mongo_list_collections(
        &self,
        selector: Option<&str>,
        database: &str,
    ) -> Result<Vec<crate::db::mongodb::types::MongoCollectionInfo>, AgentError> {
        super::mongodb::collections(self, selector, database).await
    }

    pub async fn mongo_describe_collection(
        &self,
        selector: Option<&str>,
        database: &str,
        collection: &str,
    ) -> Result<serde_json::Value, AgentError> {
        super::mongodb::describe_collection(self, selector, database, collection).await
    }

    async fn catalog_connection(
        &self,
        selector: Option<&str>,
    ) -> Result<(DatabaseConnection, &ConnectionProfile, AgentTarget), AgentError> {
        let selected = self.select(selector)?;
        // MCP may outlive a saved grant. Recheck access and ambiguity before
        // resolving credentials, including on each continuation. Never follow
        // a renamed/replaced target or keep using an old catalog scope.
        if self.query_pool.is_some()
            && let Some(store) = &self.profile_store
        {
            let current = store.load().map_err(|_| AgentError {
                code: AgentErrorCode::NoVisibleConnections,
                message: "Cannot reload saved connections for this catalog request.".into(),
            })?;
            let visible = self.project.visible_profiles(&current.profiles);
            let latest = select_profile(&visible, self.effective_selector(selector))?;
            if latest.profile != selected.profile {
                return Err(AgentError {
                    code: AgentErrorCode::ConnectionNotFound,
                    message: "The selected connection changed. Restart MCP to refresh the catalog."
                        .into(),
                });
            }
        }
        let password = self
            .credential_resolver
            .resolve_headless(selected.profile)
            .await
            .map_err(|error| AgentError {
                code: super::selection::AgentErrorCode::CredentialFailure,
                message: error.to_string(),
            })?;
        let connection = self
            .connector
            .connect(selected.profile, password.as_ref())
            .await
            .map_err(|error| AgentError {
                code: super::selection::AgentErrorCode::DatabaseFailure,
                message: error.to_string(),
            })?;
        let target = AgentTarget {
            connection: project_connection(selected.profile, selected.scope),
            schema: selected.profile.default_schema.clone(),
        };
        Ok((connection, selected.profile, target))
    }

    pub async fn search_schema(
        &self,
        selector: Option<&str>,
        query: String,
        limit: usize,
    ) -> Result<super::catalog::SchemaSearchResult, AgentError> {
        let (connection, profile, target) = self.catalog_connection(selector).await?;
        let result =
            super::catalog::search_schema(&connection, profile, target, query, limit).await;
        connection.close().await;
        result
    }

    pub async fn describe_object(
        &self,
        selector: Option<&str>,
        name: &str,
        include_ddl: bool,
    ) -> Result<super::catalog::ObjectDescription, AgentError> {
        let (connection, profile, target) = self.catalog_connection(selector).await?;
        let result = super::catalog::describe_object(
            &connection,
            profile,
            target,
            name,
            include_ddl,
            self.max_result_bytes,
        )
        .await;
        connection.close().await;
        result
    }

    /// Query direct FK metadata only. Like describe_object, the request
    /// resolves a project-visible connection and never executes user SQL.
    pub async fn relationships(
        &self,
        selector: Option<&str>,
        name: &str,
        direction: super::catalog::RelationshipDirection,
        limit: usize,
        cursor: Option<&str>,
    ) -> Result<super::catalog::RelationshipResult, AgentError> {
        let (connection, profile, target) = self.catalog_connection(selector).await?;
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            super::catalog::relationships(
                &connection,
                profile,
                target,
                super::catalog::Lookup {
                    name,
                    direction,
                    limit,
                    cursor,
                },
                self.max_result_bytes,
            ),
        )
        .await;
        connection.close().await;
        result.map_err(|_| AgentError {
            code: AgentErrorCode::DatabaseFailure,
            message: "Relationship metadata lookup timed out.".into(),
        })?
    }

    pub async fn execute(
        &self,
        selector: Option<&str>,
        sql: &str,
        policy: super::policy::WritePolicy,
    ) -> Result<AgentQueryResult, AgentError> {
        let selected = self.select(selector)?;
        super::policy::authorize_write(selected.profile, policy, sql).map_err(|error| {
            AgentError {
                code: super::selection::AgentErrorCode::PolicyDenied,
                message: format!("write rejected: {}", error.explain(selected.profile, sql)),
            }
        })?;
        let password = self
            .credential_resolver
            .resolve_headless(selected.profile)
            .await
            .map_err(|error| AgentError {
                code: super::selection::AgentErrorCode::CredentialFailure,
                message: error.to_string(),
            })?;
        let connection = self
            .connector
            .connect(selected.profile, password.as_ref())
            .await
            .map_err(|error| AgentError {
                code: super::selection::AgentErrorCode::DatabaseFailure,
                message: error.to_string(),
            })?;
        let result = connection
            .execute_with_budget(
                sql,
                QueryBudget {
                    max_rows: self.max_rows,
                    max_bytes: self.max_result_bytes,
                },
            )
            .await
            .map_err(|error| AgentError {
                code: super::selection::AgentErrorCode::DatabaseFailure,
                message: error.to_string(),
            });
        connection.close().await;
        let outcome = result?;
        Ok(AgentQueryResult {
            target: AgentTarget {
                connection: project_connection(selected.profile, selected.scope),
                schema: selected.profile.default_schema.clone(),
            },
            outcome: QueryOutcomeJson::from(outcome),
        })
    }
}

fn project_connection(profile: &ConnectionProfile, scope: AgentProfileScope) -> AgentConnection {
    AgentConnection {
        id: profile.id.to_string(),
        name: profile.name.clone(),
        scope: match scope {
            AgentProfileScope::CurrentProject => "current_project",
            AgentProfileScope::Global => "global",
        }
        .into(),
        kind: profile.kind,
        environment: profile.environment,
        host: profile.host.clone(),
        port: profile.port,
        database: profile.database.clone(),
        default_schema: profile.default_schema.clone(),
        user: profile.user.clone(),
        read_only: profile.read_only,
    }
}

#[cfg(test)]
mod tests;

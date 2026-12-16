use std::time::Duration;

use secrecy::SecretString;

use crate::{
    config::{AppConfig, SshConfig},
    db::{
        DatabaseConnection, DatabaseError, ErrorCategory, ExplorerLogin, mysql::MySqlAdapter,
        postgres::PostgresAdapter, transport::ConnectionRoute,
    },
    model::execution_target::ExecutionTarget,
    profile::{ConnectionProfile, DatabaseKind},
    ssh::{SshError, TunnelManager},
};

#[derive(Clone, Debug)]
pub struct DatabaseConnector {
    tunnels: TunnelManager,
    config: SshConfig,
}

impl Default for DatabaseConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl DatabaseConnector {
    pub fn new() -> Self {
        Self::with_ssh_config(AppConfig::default().connections.ssh)
    }

    pub fn with_ssh_config(config: SshConfig) -> Self {
        Self {
            tunnels: TunnelManager::new(config),
            config,
        }
    }

    pub fn connect_timeout(&self, profile: &ConnectionProfile) -> Duration {
        Duration::from_secs(if profile.ssh.is_some() {
            self.config.connect_timeout_seconds
        } else {
            10
        })
    }

    pub fn active_tunnel_count(&self) -> usize {
        self.tunnels.active_count()
    }

    pub(crate) async fn native_tcp_route(
        &self,
        profile: &ConnectionProfile,
    ) -> Result<ConnectionRoute, DatabaseError> {
        if profile.ssh.is_none() {
            return Ok(ConnectionRoute::direct());
        }
        profile
            .validate_ssh()
            .map_err(DatabaseError::configuration)?;
        let mut forwarding_profile = profile.clone();
        forwarding_profile.ssl_mode = crate::profile::SslMode::Disable;
        let lease = tokio::time::timeout(
            self.connect_timeout(profile),
            self.tunnels.acquire(&forwarding_profile),
        )
        .await
        .map_err(|_| DatabaseError::configuration("native SSH route acquisition timed out"))?
        .map_err(SshError::into_database_error)?;
        Ok(ConnectionRoute {
            endpoint: lease.endpoint().map_err(SshError::into_database_error)?,
            lease: Some(lease),
        })
    }

    pub async fn connect(
        &self,
        profile: &ConnectionProfile,
        password: Option<&SecretString>,
    ) -> Result<DatabaseConnection, DatabaseError> {
        if profile.ssh.is_none() {
            return DatabaseConnection::connect(profile, password).await;
        }
        let connect = async {
            let route = self.database_route(profile).await?;
            DatabaseConnection::connect_routed(profile, password, route).await
        };
        tokio::time::timeout(self.connect_timeout(profile), connect)
            .await
            .map_err(|_| DatabaseError {
                category: ErrorCategory::Network,
                code: Some("connection_timeout".to_owned()),
                message: "SSH and database connection exceeded the connection timeout".to_owned(),
                diagnostic: None,
            })?
    }

    async fn database_route(
        &self,
        profile: &ConnectionProfile,
    ) -> Result<ConnectionRoute, DatabaseError> {
        if profile.ssh.is_none() {
            return ConnectionRoute::require_direct(profile);
        }
        profile
            .validate_ssh()
            .map_err(DatabaseError::configuration)?;
        let lease = self
            .tunnels
            .acquire(profile)
            .await
            .map_err(SshError::into_database_error)?;
        Ok(ConnectionRoute {
            endpoint: lease.endpoint().map_err(SshError::into_database_error)?,
            lease: Some(lease),
        })
    }

    /// Called under the same connection deadline as connect_target. Other
    /// consumers (queries, CLI, tests of credentials) do not fetch metadata.
    pub(crate) async fn connect_explorer_target(
        &self,
        profile: &ConnectionProfile,
        password: Option<&SecretString>,
        target: &ExecutionTarget,
        schema: &str,
    ) -> Result<(DatabaseConnection, ExplorerLogin), DatabaseError> {
        let profile = target.apply_to_profile(profile).ok_or_else(|| {
            DatabaseError::configuration("execution target is invalid for this profile")
        })?;
        if !profile
            .catalog_scope
            .allows_schema(&target.database, schema)
        {
            return Err(DatabaseError::configuration(
                "schema outside connection scope",
            ));
        }
        let route = self.database_route(&profile).await?;
        route.ensure_alive()?;
        match profile.kind {
            DatabaseKind::Postgres => {
                let (adapter, login) =
                    PostgresAdapter::connect_explorer_routed(&profile, password, route, schema)
                        .await?;
                Ok((DatabaseConnection::Postgres(adapter), login))
            }
            DatabaseKind::MySql | DatabaseKind::MariaDb | DatabaseKind::TiDb => {
                let (adapter, login) =
                    MySqlAdapter::connect_explorer_routed(&profile, password, route, schema)
                        .await?;
                let db = match profile.kind {
                    DatabaseKind::MariaDb => DatabaseConnection::MariaDb(adapter),
                    DatabaseKind::TiDb => DatabaseConnection::TiDb(adapter),
                    _ => DatabaseConnection::MySql(adapter),
                };
                Ok((db, login))
            }
            _ => Err(DatabaseError::configuration("unsupported Explorer login")),
        }
    }

    pub async fn connect_target(
        &self,
        profile: &ConnectionProfile,
        password: Option<&SecretString>,
        target: &ExecutionTarget,
    ) -> Result<DatabaseConnection, DatabaseError> {
        let configured = target.apply_to_profile(profile).ok_or_else(|| {
            DatabaseError::configuration("execution target is invalid for this profile")
        })?;
        self.connect(&configured, password).await
    }

    pub async fn shutdown(&self) {
        self.tunnels.shutdown().await;
    }
}

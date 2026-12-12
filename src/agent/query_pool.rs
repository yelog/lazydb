//! One read-only PostgreSQL pool per long-lived MCP service. The CLI, writes
//! and managed transports continue to use the regular one-shot connector.

use std::{sync::Mutex, time::Duration};

use secrecy::{ExposeSecret, SecretString};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, postgres::PgPoolOptions};
use tokio::sync::Semaphore;
use uuid::Uuid;

use crate::{
    db::{
        DatabaseError, pgwire, postgres,
        query::{QueryBudget, QueryOutcome},
        transport::ConnectionRoute,
    },
    profile::{ConnectionProfile, DatabaseKind},
};

const CAPACITY: u32 = 2;
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(10);

// No Debug or serialization. The password comparison is local to this service,
// salted and separate from the credentials owned by SQLx.
struct Entry {
    profile: ConnectionProfile,
    credential: [u8; 32],
    pool: PgPool,
}

pub(super) struct QueryPool {
    entry: Mutex<Option<Entry>>,
    salt: Uuid,
    permits: Semaphore,
}

impl QueryPool {
    pub(super) fn new() -> Self {
        Self {
            entry: Mutex::new(None),
            salt: Uuid::new_v4(),
            permits: Semaphore::new(CAPACITY as usize),
        }
    }

    pub(super) fn eligible(profile: &ConnectionProfile) -> bool {
        // PgConnectOptions can also import endpoints, startup settings and
        // certificate paths from libpq environment variables.
        Self::eligible_profile(profile)
            && [
                "PGHOSTADDR",
                "PGOPTIONS",
                "PGSSLROOTCERT",
                "PGSSLCERT",
                "PGSSLKEY",
            ]
            .iter()
            .all(|key| std::env::var_os(key).is_none())
    }

    fn eligible_profile(profile: &ConnectionProfile) -> bool {
        // SSH leases, external TLS material and arbitrary startup options have
        // their own lifetimes. Implicit identities can also change externally.
        profile.kind == DatabaseKind::Postgres
            && profile.ssh.is_none()
            && profile.pg_options.is_none()
            && profile.host.as_ref().is_some_and(|name| !name.is_empty())
            && profile.user.as_ref().is_some_and(|name| !name.is_empty())
            && profile
                .database
                .as_ref()
                .is_some_and(|name| !name.is_empty())
    }

    pub(super) fn invalidate(&self) {
        self.entry.lock().unwrap().take();
    }

    pub(super) async fn shutdown(&self) {
        self.permits.close();
        let entry = self.entry.lock().unwrap().take();
        if let Some(entry) = entry {
            entry.pool.close().await;
        }
    }

    pub(super) async fn query(
        &self,
        profile: &ConnectionProfile,
        password: &SecretString,
        sql: &str,
        budget: QueryBudget,
    ) -> Result<QueryOutcome, DatabaseError> {
        // Keep outstanding queries bounded even during profile/credential swaps.
        let _permit = tokio::time::timeout(ACQUIRE_TIMEOUT, self.permits.acquire())
            .await
            .map_err(|_| DatabaseError::configuration("MCP query pool acquisition timed out"))?
            .map_err(|_| DatabaseError::configuration("MCP query pool is closed"))?;
        let pool = self.pool(profile, password).await?;
        // The existing pgwire guard detaches failed sockets, cancels interrupted
        // work and only returns fully drained successful statements to SQLx.
        pgwire::execute_pool(
            &pool,
            pgwire::Server::Postgres,
            sql,
            budget,
            &ConnectionRoute::direct(),
        )
        .await
    }

    async fn pool(
        &self,
        profile: &ConnectionProfile,
        password: &SecretString,
    ) -> Result<PgPool, DatabaseError> {
        let credential: [u8; 32] = Sha256::new()
            .chain_update(self.salt.as_bytes())
            .chain_update(password.expose_secret().as_bytes())
            .finalize()
            .into();
        let matches = |entry: &&Entry| entry.profile == *profile && entry.credential == credential;
        if let Some(entry) = self.entry.lock().unwrap().as_ref().filter(matches) {
            return Ok(entry.pool.clone());
        }

        let options = pgwire::connect_options(profile, Some(password), 5432)
            .await?
            .options([("default_transaction_read_only", "on")])
            // Server-side DISCARD ALL also drops prepared statements.
            .statement_cache_capacity(0);
        let mut current = self.entry.lock().unwrap();
        if self.permits.is_closed() {
            return Err(DatabaseError::configuration("MCP query pool is closed"));
        }
        if let Some(entry) = current.as_ref().filter(matches) {
            return Ok(entry.pool.clone());
        }
        let pool = PgPoolOptions::new()
            .max_connections(CAPACITY)
            .acquire_timeout(ACQUIRE_TIMEOUT)
            .idle_timeout(Duration::from_secs(30))
            .max_lifetime(Duration::from_secs(120))
            .after_connect(|connection, _| {
                Box::pin(async move {
                    if !connection
                        .server_version_num()
                        .and_then(|version| i32::try_from(version).ok())
                        .is_some_and(postgres::supports_server_version)
                    {
                        return Err(sqlx::Error::Protocol(
                            "PostgreSQL 12 or newer is required".into(),
                        ));
                    }
                    Ok(())
                })
            })
            .after_release(|connection, _| {
                Box::pin(async move {
                    // Reset session GUCs, roles, advisory locks, LISTEN and temp
                    // objects. If cleanup fails or hangs, retire the connection.
                    let reset = sqlx::query("DISCARD ALL")
                        .persistent(false)
                        .execute(connection);
                    Ok(matches!(
                        tokio::time::timeout(Duration::from_secs(2), reset).await,
                        Ok(Ok(_))
                    ))
                })
            })
            .connect_lazy_with(options);
        *current = Some(Entry {
            profile: profile.clone(),
            credential,
            pool: pool.clone(),
        });
        Ok(pool)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::{PgConnectionOptions, import_connection_url};
    use std::sync::Arc;

    fn profile() -> ConnectionProfile {
        import_connection_url("postgres://worker@localhost/app", None)
            .unwrap()
            .profile
    }

    #[test]
    fn implicit_identity_and_external_settings_are_not_pooled() {
        let mut connection = profile();
        assert!(QueryPool::eligible_profile(&connection));
        connection.pg_options = Some(PgConnectionOptions {
            options: Some("custom".into()),
            ..Default::default()
        });
        assert!(!QueryPool::eligible_profile(&connection));
        connection = profile();
        connection.user = None;
        assert!(!QueryPool::eligible_profile(&connection));
        connection = profile();
        connection.database = None;
        assert!(!QueryPool::eligible_profile(&connection));
        connection = profile();
        connection.kind = DatabaseKind::CockroachDb;
        assert!(!QueryPool::eligible_profile(&connection));
    }

    #[tokio::test]
    async fn cache_is_bound_to_service_profile_settings_and_resolved_password() {
        // The pool is lazy, so no database is contacted by this identity test.
        let cache = QueryPool::new();
        let mut profile = profile();
        let credential = SecretString::from(Uuid::new_v4().to_string());
        let first = cache
            .pool(&profile, &credential)
            .await
            .unwrap()
            .connect_options();
        let same = cache
            .pool(&profile, &credential)
            .await
            .unwrap()
            .connect_options();
        assert!(Arc::ptr_eq(&first, &same));
        let other = QueryPool::new();
        let isolated = other
            .pool(&profile, &credential)
            .await
            .unwrap()
            .connect_options();
        assert!(!Arc::ptr_eq(&first, &isolated));
        let changed = SecretString::from(Uuid::new_v4().to_string());
        let next = cache
            .pool(&profile, &changed)
            .await
            .unwrap()
            .connect_options();
        assert!(!Arc::ptr_eq(&first, &next));
        profile.default_schema = Some("alternate".into());
        let next_schema = cache
            .pool(&profile, &changed)
            .await
            .unwrap()
            .connect_options();
        assert!(!Arc::ptr_eq(&next, &next_schema));
        profile.id = Uuid::new_v4();
        let new_profile = cache
            .pool(&profile, &changed)
            .await
            .unwrap()
            .connect_options();
        assert!(!Arc::ptr_eq(&next_schema, &new_profile));
        cache.invalidate();
        assert!(cache.entry.lock().unwrap().is_none());
        let last = cache.pool(&profile, &changed).await.unwrap();
        cache.shutdown().await;
        assert!(last.is_closed());
        assert!(cache.pool(&profile, &changed).await.is_err());
        other.shutdown().await;
    }
}

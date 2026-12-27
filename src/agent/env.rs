//! Environment-only configuration for a single, read-only MCP connection.

use std::{env::VarError, fs::File, io::Read, path::Path};

use anyhow::{Context, Result, anyhow, bail, ensure};
use secrecy::SecretString;
use url::Url;

use super::{context::AgentProjectContext, service::AgentService};
use crate::{
    persistence::credentials::CredentialResolver,
    profile::{Environment, import_connection_url},
};

const MAX_SECRET_BYTES: usize = 16 * 1024;

fn setting(key: &str) -> Result<Option<String>> {
    match std::env::var(key) {
        Ok(value) => Ok(Some(value)),
        Err(VarError::NotPresent) => Ok(None),
        Err(VarError::NotUnicode(_)) => bail!("{key} must be valid UTF-8"),
    }
}

pub(crate) fn read_secret(key: &str) -> Result<Option<SecretString>> {
    read_secret_with(key, setting)
}

fn read_secret_with(
    key: &str,
    get: impl Fn(&str) -> Result<Option<String>>,
) -> Result<Option<SecretString>> {
    let file_key = format!("{key}_FILE");
    let value = match (get(key)?, get(&file_key)?) {
        (None, None) => return Ok(None),
        (Some(_), Some(_)) => bail!("Set only one of {key} and {file_key}"),
        (Some(value), None) => value,
        (None, Some(path)) => {
            ensure!(!path.trim().is_empty(), "{file_key} must not be empty");
            let mut value = String::new();
            File::open(path)
                .and_then(|file| {
                    file.take((MAX_SECRET_BYTES + 3) as u64)
                        .read_to_string(&mut value)
                })
                .map_err(|_| anyhow!("Cannot read {file_key} as UTF-8"))?;
            // A secret mounted from a text file may end in a single LF or CRLF.
            if value.ends_with('\n') {
                value.pop();
                if value.ends_with('\r') {
                    value.pop();
                }
            }
            value
        }
    };
    ensure!(
        !value.trim().is_empty()
            && value.len() <= MAX_SECRET_BYTES
            && !value.chars().any(char::is_control),
        "{key} must be a non-empty single line of at most {MAX_SECRET_BYTES} bytes"
    );
    Ok(Some(value.into()))
}

pub(crate) fn load_service(project: Option<&Path>) -> Result<AgentService> {
    load_service_with(project, setting)
}

fn load_service_with(
    project: Option<&Path>,
    get: impl Fn(&str) -> Result<Option<String>>,
) -> Result<AgentService> {
    let raw = get("LAZYDB_DB_URL")?.context("LAZYDB_DB_URL is required")?;
    let url = Url::parse(&raw).map_err(|_| anyhow!("Invalid LAZYDB_DB_URL"))?;
    ensure!(
        matches!(
            url.scheme(),
            "postgres" | "postgresql" | "cockroachdb" | "mysql" | "mariadb" | "tidb"
        ),
        "LAZYDB_DB_URL must select PostgreSQL, CockroachDB, MySQL, MariaDB or TiDB"
    );
    ensure!(
        url.password().is_none(),
        "Remove the password from LAZYDB_DB_URL and use LAZYDB_DB_PASSWORD or LAZYDB_DB_PASSWORD_FILE"
    );
    // Check the supplied URL before import fills in TiDB's root user or CockroachDB's defaultdb.
    ensure!(
        !url.username().is_empty()
            && url.host().is_some()
            && url.port() != Some(0)
            && !url.path().trim_start_matches('/').is_empty()
            && url.fragment().is_none(),
        "LAZYDB_DB_URL requires a user, host and database with no URL fragment"
    );
    let name = get("LAZYDB_DB_NAME")?.unwrap_or_else(|| "db".to_owned());
    ensure!(
        !name.trim().is_empty() && !name.chars().any(char::is_control),
        "LAZYDB_DB_NAME must be a non-empty single line"
    );
    // The general URL parser's errors can contain user-provided URL fragments.
    let mut profile = import_connection_url(&raw, Some(&name))
        .map_err(|_| anyhow!("Invalid LAZYDB_DB_URL or unsupported connection options"))?
        .profile;
    if profile.kind.is_postgres_compatible() {
        // SQLx can inherit additional endpoints, startup options and TLS material.
        for key in [
            "PGHOSTADDR",
            "PGOPTIONS",
            "PGSSLROOTCERT",
            "PGSSLCERT",
            "PGSSLKEY",
        ] {
            ensure!(get(key)?.is_none(), "Unset {key} when using LAZYDB_DB_URL");
        }
    }
    profile.read_only = true;
    profile.environment = match get("LAZYDB_DB_ENVIRONMENT")?.as_deref() {
        None | Some("production") => Environment::Production,
        Some("staging") => Environment::Staging,
        Some("development") => Environment::Development,
        _ => bail!("LAZYDB_DB_ENVIRONMENT must be production, staging or development"),
    };
    let password = read_secret_with("LAZYDB_DB_PASSWORD", get)?
        .context("LAZYDB_DB_PASSWORD or LAZYDB_DB_PASSWORD_FILE is required")?;
    let credentials = CredentialResolver::for_session(profile.id, password);
    Ok(AgentService::new(
        AgentProjectContext::resolve(project)?,
        vec![profile],
        credentials,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{persistence::credentials::CredentialResolutionError, profile::DatabaseKind};
    use secrecy::ExposeSecret;

    fn variables<'a>(entries: &'a [(&str, &str)]) -> impl Fn(&str) -> Result<Option<String>> + 'a {
        move |key| {
            Ok(entries
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.to_string()))
        }
    }

    const URL: &str = "postgresql://reader@pg:5432/app?sslmode=verify-full&readOnly=false";

    #[tokio::test]
    async fn service_is_isolated_and_credentials_are_bound_to_one_profile() {
        let root = tempfile::tempdir().unwrap();
        let service = load_service_with(
            Some(root.path()),
            variables(&[
                ("LAZYDB_DB_URL", URL),
                ("LAZYDB_DB_PASSWORD", "example-secret"),
            ]),
        )
        .unwrap();
        let profile = service.select(None).unwrap().profile;
        assert_eq!(service.connections().len(), 1);
        assert_eq!(profile.name, "db");
        assert_eq!(profile.environment, Environment::Production);
        assert!(profile.read_only);
        assert_eq!(
            service
                .credential_resolver
                .resolve_headless(profile)
                .await
                .unwrap()
                .unwrap()
                .expose_secret(),
            "example-secret"
        );
        let other = import_connection_url(URL, None).unwrap().profile;
        assert_eq!(
            service
                .credential_resolver
                .resolve_headless(&other)
                .await
                .unwrap_err(),
            CredentialResolutionError::InvalidReference
        );
        let context = serde_json::to_string(&service.context(None).unwrap()).unwrap();
        assert!(!context.contains("example-secret"));
        assert!(root.path().read_dir().unwrap().next().is_none());
    }

    #[test]
    fn supports_explicit_server_database_targets() {
        let root = tempfile::tempdir().unwrap();
        for (scheme, kind) in [
            ("postgres", DatabaseKind::Postgres),
            ("cockroachdb", DatabaseKind::CockroachDb),
            ("mysql", DatabaseKind::MySql),
            ("mariadb", DatabaseKind::MariaDb),
            ("tidb", DatabaseKind::TiDb),
        ] {
            let url = format!("{scheme}://reader@host/app");
            let service = load_service_with(
                Some(root.path()),
                variables(&[
                    ("LAZYDB_DB_URL", &url),
                    ("LAZYDB_DB_PASSWORD", "example-secret"),
                    ("LAZYDB_DB_NAME", "test"),
                    ("LAZYDB_DB_ENVIRONMENT", "staging"),
                ]),
            )
            .unwrap();
            let profile = service.select(Some("test")).unwrap().profile;
            assert_eq!(profile.kind, kind);
            assert_eq!(profile.environment, Environment::Staging);
            assert!(profile.read_only);
        }
    }

    #[test]
    fn rejects_ambiguous_configuration_without_disclosing_values() {
        for (key, value) in [
            ("LAZYDB_DB_URL", "postgres://reader:example-secret@pg/app"),
            ("LAZYDB_DB_URL", "postgres://reader@pg/app?example-secret=1"),
            ("LAZYDB_DB_URL", "sqlite:///tmp/example-secret"),
            ("LAZYDB_DB_URL", "tidb://host/app"),
            ("LAZYDB_DB_URL", "cockroachdb://reader@host/"),
            ("LAZYDB_DB_ENVIRONMENT", "example-secret"),
            ("LAZYDB_DB_NAME", " "),
            ("PGHOSTADDR", "example-secret"),
        ] {
            let error = load_service_with(
                None,
                variables(&[
                    (key, value),
                    ("LAZYDB_DB_URL", URL),
                    ("LAZYDB_DB_PASSWORD", "example-secret"),
                ]),
            )
            .err()
            .unwrap();
            assert!(!format!("{error:#}").contains("example-secret"));
        }
        assert!(load_service_with(None, variables(&[])).is_err());
        assert!(load_service_with(None, variables(&[("LAZYDB_DB_URL", URL)])).is_err());
    }

    #[test]
    fn secret_files_preserve_spaces_but_reject_bad_or_conflicting_values() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("example-secret");
        let file = ("TOKEN_FILE", path.to_str().unwrap());
        assert!(read_secret_with("TOKEN", variables(&[])).unwrap().is_none());
        for entries in [
            vec![file],
            vec![file, ("TOKEN", "example-secret")],
            vec![("TOKEN", "")],
            vec![("TOKEN", "example-secret\n")],
            vec![("TOKEN_FILE", " ")],
        ] {
            let error = read_secret_with("TOKEN", variables(&entries)).unwrap_err();
            assert!(!format!("{error:#}").contains("example-secret"));
        }
        for invalid in [
            vec![0xff],
            vec![b'x'; MAX_SECRET_BYTES + 1],
            b"\n".to_vec(),
            b"one\ntwo\n".to_vec(),
        ] {
            std::fs::write(&path, invalid).unwrap();
            assert!(read_secret_with("TOKEN", variables(&[file])).is_err());
        }
        std::fs::write(&path, "  example-secret  \r\n").unwrap();
        let secret = read_secret_with("TOKEN", variables(&[file]))
            .unwrap()
            .unwrap();
        assert_eq!(secret.expose_secret(), "  example-secret  ");
    }
}

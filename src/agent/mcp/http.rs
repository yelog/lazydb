use std::{env, future::IntoFuture, io, net::SocketAddr, sync::Arc, time::Duration};

use anyhow::{Context, ensure};
use axum::{
    Router,
    extract::{Request, State},
    http::{HeaderMap, StatusCode, header, uri::Authority},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::never::NeverSessionManager,
};
use secrecy::{ExposeSecret, SecretString};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::{net::TcpListener, sync::Semaphore, time::timeout};
use tokio_util::sync::CancellationToken;

use super::AgentMcpServer;

const LOCAL_HOSTS: [&str; 3] = ["localhost", "127.0.0.1", "[::1]"];
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(4);

struct Access {
    digest: [u8; 32],
    requests: Semaphore,
}

impl Access {
    fn new(token: SecretString) -> anyhow::Result<Self> {
        let token = token.expose_secret();
        // RFC 6750 b64token, including optional trailing padding.
        let value = token.trim_end_matches('=');
        ensure!(
            !value.is_empty()
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._~+/".contains(&b)),
            "LAZYDB_MCP_TOKEN must be a valid Bearer token"
        );
        Ok(Self {
            digest: Sha256::digest(token).into(),
            requests: Semaphore::new(16),
        })
    }

    fn authorized(&self, headers: &HeaderMap) -> bool {
        let mut values = headers.get_all(header::AUTHORIZATION).iter();
        let Some((scheme, token)) = values
            .next()
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split_once(' '))
        else {
            return false;
        };
        if values.next().is_some() || !scheme.eq_ignore_ascii_case("Bearer") {
            return false;
        }
        let digest = Sha256::digest(token.trim_start_matches(' '));
        self.digest.ct_eq(&digest).into()
    }
}

fn authority(value: &str) -> Option<Authority> {
    let authority: Authority = value.parse().ok()?;
    let host = authority.host();
    if host.starts_with('[') {
        host[1..host.len() - 1].parse::<std::net::Ipv6Addr>().ok()?;
    } else if host.is_empty()
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
    {
        return None;
    }
    // Reject user information and invalid ports instead of accepting a
    // broader rule that would match the host on every port.
    let suffix = value.strip_prefix(host)?;
    if !suffix.is_empty() {
        let port = suffix.strip_prefix(':')?;
        if !port.bytes().all(|b| b.is_ascii_digit()) || authority.port_u16().is_none_or(|p| p == 0)
        {
            return None;
        }
    }
    Some(authority)
}

// rmcp treats an omitted port as a wildcard. Keep browser origins exact by
// spelling out the scheme's default port on both sides of the comparison.
fn origin(value: &str) -> Option<String> {
    let (scheme, host) = value.split_once("://")?;
    let default_port = match scheme {
        "http" => 80,
        "https" => 443,
        _ => return None,
    };
    let host = authority(host)?;
    let port = host.port_u16().unwrap_or(default_port);
    Some(format!("{scheme}://{}:{port}", host.host()))
}

fn allowlist(
    name: &str,
    defaults: Vec<String>,
    parse: impl Fn(&str) -> Option<String>,
) -> anyhow::Result<Vec<String>> {
    let Some(value) = env::var_os(name) else {
        return Ok(defaults);
    };
    value
        .to_str()
        .with_context(|| format!("{name} must be valid UTF-8"))?
        .split(',')
        .map(|entry| parse(entry.trim()).with_context(|| format!("Invalid entry in {name}")))
        .collect()
}

async fn protect(State(access): State<Arc<Access>>, mut request: Request, next: Next) -> Response {
    let headers = request.headers_mut();
    if !access.authorized(headers) {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
        )
            .into_response();
    }
    // rmcp forwards request parts to the tool handler. Drop the credential first.
    headers.remove(header::AUTHORIZATION);
    if headers.get_all(header::HOST).iter().count() != 1
        || headers.get_all(header::ORIGIN).iter().count() > 1
        || headers
            .get(header::HOST)
            .and_then(|value| authority(value.to_str().ok()?))
            .is_none()
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if let Some(value) = headers.get_mut(header::ORIGIN) {
        let Some(normalized) = value
            .to_str()
            .ok()
            .and_then(origin)
            .and_then(|s| s.parse().ok())
        else {
            return StatusCode::FORBIDDEN.into_response();
        };
        *value = normalized;
    }
    let Ok(_permit) = access.requests.try_acquire() else {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    };
    timeout(REQUEST_TIMEOUT, next.run(request))
        .await
        .unwrap_or_else(|_| StatusCode::GATEWAY_TIMEOUT.into_response())
}

async fn shutdown_signal() -> io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = terminate.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}

pub(super) async fn serve(
    server: AgentMcpServer,
    listen: SocketAddr,
    token: SecretString,
) -> anyhow::Result<()> {
    let access = Arc::new(Access::new(token)?);
    let listener = TcpListener::bind(listen)
        .await
        .context("Cannot bind MCP HTTP listener")?;
    let addr = listener.local_addr()?;
    let hosts = allowlist(
        "LAZYDB_MCP_ALLOWED_HOSTS",
        LOCAL_HOSTS.map(String::from).to_vec(),
        |s| authority(s).map(|host| host.to_string()),
    )?;
    let origins = allowlist(
        "LAZYDB_MCP_ALLOWED_ORIGINS",
        LOCAL_HOSTS
            .map(|host| format!("http://{host}:{}", addr.port()))
            .to_vec(),
        origin,
    )?;
    let stop = CancellationToken::new();
    // No per-client state or server-initiated messages. Retain initialization
    // and protocol-header compatibility for older Streamable HTTP clients.
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_allowed_hosts(hosts)
        .with_allowed_origins(origins)
        .with_max_request_body_bytes(1024 * 1024)
        .with_cancellation_token(stop.clone());
    let service = server.service.clone();
    let tasks = server.data_tasks.clone();
    let transport = StreamableHttpService::new(
        move || Ok(server.clone()),
        Arc::new(NeverSessionManager::default()),
        config,
    );
    let app = Router::new()
        .route_service("/mcp", transport)
        .route_layer(middleware::from_fn_with_state(access, protect))
        .route("/healthz", get(|| async { "ok" }));
    let serving = axum::serve(listener, app)
        .with_graceful_shutdown(stop.clone().cancelled_owned())
        .into_future();
    tokio::pin!(serving);
    eprintln!("LazyDB MCP listening on http://{addr}/mcp");
    let result = tokio::select! {
        result = &mut serving => result,
        signal = shutdown_signal() => {
            stop.cancel();
            // A client may hold a partial request open indefinitely.
            match timeout(DRAIN_TIMEOUT, serving).await {
                Ok(result) => signal.and(result),
                Err(_) => signal,
            }
        }
    };
    stop.cancel();
    tasks.shutdown().await;
    service.shutdown().await;
    Ok(result?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bearer_requires_one_header_with_the_exact_token() {
        let access = Access::new("t+o/k.e-n_~==".into()).unwrap();
        let mut headers = HeaderMap::new();
        assert!(!access.authorized(&headers));
        for bad in ["Basic t+o/k.e-n_~==", "Bearer t+o/k.e-n_~", "Bearer wrong"] {
            headers.insert(header::AUTHORIZATION, bad.parse().unwrap());
            assert!(!access.authorized(&headers));
        }
        let valid = "bEaReR t+o/k.e-n_~==";
        headers.insert(header::AUTHORIZATION, valid.parse().unwrap());
        assert!(access.authorized(&headers));
        headers.append(header::AUTHORIZATION, valid.parse().unwrap());
        assert!(!access.authorized(&headers));
    }

    #[test]
    fn malformed_tokens_are_rejected_at_startup() {
        for token in ["", "==", "=foo", "abc=d", "a b", "a\nb", "abc:xyz"] {
            assert!(Access::new(token.into()).is_err());
        }
    }

    #[test]
    fn origin_matching_uses_exact_ports_and_explicit_hosts() {
        assert_eq!(
            origin("https://db.example").unwrap(),
            "https://db.example:443"
        );
        assert_eq!(origin("http://[::1]:8080").unwrap(), "http://[::1]:8080");
        assert_ne!(
            origin("https://db.example"),
            origin("https://db.example:8443")
        );
        for invalid in [
            "",
            "*",
            "host:65536",
            "host:abc",
            "a@host",
            "host/path",
            "[host]",
            "[::1]x:80",
        ] {
            assert!(authority(invalid).is_none());
            assert!(origin(&format!("https://{invalid}")).is_none());
        }
        for invalid in ["null", "localhost", "file://host", "https://host/?query"] {
            assert!(origin(invalid).is_none());
        }
    }
}

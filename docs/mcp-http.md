# Read-only MCP over Streamable HTTP

Run one LazyDB instance per database role. Clients share that role and a
bearer token. The server creates a single connection profile in memory at
startup. It does not load saved LazyDB profiles, create a credential key, or
require a TUI. For local project profiles and write tools, use the
[default stdio server](coding-agent-access.md).

## Docker Compose

Use an existing database account with read access only to the intended tables
or views. Review its function privileges as well. Every token holder can read
the data available to that account. Set a database-side statement timeout.

Save the [Compose file](../docker-compose.mcp.yml) as `docker-compose.mcp.yml`
or run these commands from the repository root. Replace the URL with one
reachable from the container. The following Bash commands prompt for the
password without echoing it and generate a new client token.

```bash
export LAZYDB_DB_URL='postgresql://reader@db.example.com:5432/orders?sslmode=verify-full'
IFS= read -rs -p 'Database password: ' LAZYDB_DB_PASSWORD
echo
export LAZYDB_DB_PASSWORD
export LAZYDB_MCP_TOKEN="$(openssl rand -hex 32)"
```

Compose defaults to `ghcr.io/yelog/lazydb:latest`. To use Docker Hub or
pin a version, [choose a release image](#choose-a-release-image) before
starting the service. If the image is not yet published,
[build it locally](#build-the-image-locally).

```bash
docker compose -f docker-compose.mcp.yml up -d --wait
curl -fsS http://127.0.0.1:8080/healthz
```

Compose starts the LazyDB CLI with
`mcp serve --transport http --listen 0.0.0.0:8080` and checks `/healthz`.
It publishes port 8080 on loopback and passes the two secrets as files under
`/run/secrets`. Use a Compose version supporting environment-sourced secrets.
For a database on the same Compose network, use its service name as the host.
Inside the server container, `localhost` refers to the container itself.

Point a Streamable HTTP client at `http://127.0.0.1:8080/mcp` and configure
`Authorization: Bearer <token>` using the value of `LAZYDB_MCP_TOKEN`.
Keep the token in the client's secret store or environment. Clients must
support a preconfigured bearer token. This server does not issue OAuth tokens.

The public `GET /healthz` checks the HTTP process only. To verify credentials
and database reachability, call `query` with `SELECT 1`. For a quick check
without an MCP client, the stateless endpoint accepts the following request.

```bash
printf 'Authorization: Bearer %s\n' "$LAZYDB_MCP_TOKEN" |
  curl -fsS http://127.0.0.1:8080/mcp -H @- \
    -H 'Content-Type: application/json' \
    -H 'Accept: application/json, text/event-stream' \
    -H 'MCP-Protocol-Version: 2025-06-18' \
    -d '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"query","arguments":{"sql":"SELECT 1"}}}'
```

Check the returned tool result for a row containing `1`. A database error
can arrive in a successful HTTP response with `isError: true`.
Recreate the container after rotating credentials or changing settings.

```bash
docker compose -f docker-compose.mcp.yml up -d --force-recreate --wait
```

To stop the service and remove its container, run

```bash
docker compose -f docker-compose.mcp.yml down
```

## Choose a release image

Set `LAZYDB_MCP_IMAGE` to the full image reference from GitHub Container
Registry (GHCR) or Docker Hub. Both use the same tags. Docker automatically
selects `linux/amd64` or `linux/arm64` for your host.

The Docker Hub repository is `docker.io/${DOCKERHUB_USERNAME}/lazydb`.
The release workflow reads the publisher's Docker ID from the
`DOCKERHUB_USERNAME` GitHub Actions variable. The Docker Hub examples use
`yelog`. Replace it with the publisher's Docker ID if it differs.

Once the stable image is published on Docker Hub, pull and start it in the
shell where you set the database credentials.

```bash
export LAZYDB_MCP_IMAGE=docker.io/yelog/lazydb:latest
docker pull "$LAZYDB_MCP_IMAGE"
docker compose -f docker-compose.mcp.yml up -d --pull never --wait
```

| Selection | GHCR (default registry) | Docker Hub example |
| --- | --- | --- |
| Stable channel | `ghcr.io/yelog/lazydb:latest` | `docker.io/yelog/lazydb:latest` |
| Prerelease channel | `ghcr.io/yelog/lazydb:beta` | `docker.io/yelog/lazydb:beta` |
| Specific release | `ghcr.io/yelog/lazydb:0.4.1` | `docker.io/yelog/lazydb:0.4.1` |
| Specific prerelease | `ghcr.io/yelog/lazydb:0.4.1-beta.1` | `docker.io/yelog/lazydb:0.4.1-beta.1` |

The version numbers illustrate the tag format. Both registries also accept
the leading `v`, as in `v0.4.1`. To pin both platforms to an exact image,
use the index digest from the registry you pull from, for example
`ghcr.io/yelog/lazydb@sha256:<index-digest>`.

These commands switch to the prerelease channel on GHCR and fetch its current image.

```bash
export LAZYDB_MCP_IMAGE=ghcr.io/yelog/lazydb:beta
docker compose -f docker-compose.mcp.yml up -d --pull always --wait
```

Keep the override set when recreating the container. Run
`unset LAZYDB_MCP_IMAGE` to return to the default on the next Compose run.

## Build the image locally

From the repository root, build the [Dockerfile](../Dockerfile) and check
the CLI. The image runs `lazydb --help` by default and exits. Pass a
subcommand after the image name to run it instead.

```bash
docker build -t lazydb:local .
docker run --rm lazydb:local
docker run --rm lazydb:local version --json
```

To start the MCP service, use the same Compose configuration and credentials.
The Compose file defines the HTTP health check. The image has no built-in
health check.

```bash
export LAZYDB_MCP_IMAGE=lazydb:local
docker compose -f docker-compose.mcp.yml up -d --pull never --wait
curl -fsS http://127.0.0.1:8080/healthz
```

## Other launch options

With the same database URL, password and token exported, start the HTTP
server directly by passing the MCP command to the selected image.

```bash
docker run --rm -p 127.0.0.1:8080:8080 \
  -e LAZYDB_DB_URL -e LAZYDB_DB_PASSWORD -e LAZYDB_MCP_TOKEN \
  "${LAZYDB_MCP_IMAGE:-ghcr.io/yelog/lazydb:latest}" \
  mcp serve --transport http --listen 0.0.0.0:8080
```

To run the installed binary on the host, use the loopback address.

```bash
lazydb mcp serve --transport http --listen 127.0.0.1:8080
```

The binary defaults to `127.0.0.1:8080` in HTTP mode. The Docker examples
bind to `0.0.0.0:8080` inside the container as UID 65532. Keep the published port
private. For remote access, put a TLS reverse proxy in front of the service,
forward the original Host and Authorization headers, and configure the allowed
host names and origins below. Avoid logging headers, SQL or query results.

## Configuration

| Variable | Meaning |
| --- | --- |
| `LAZYDB_DB_URL` | Required URL with explicit user, host and database. Supported schemes are `postgres`, `postgresql`, `cockroachdb`, `mysql`, `mariadb` and `tidb`. Supply the password separately. |
| `LAZYDB_DB_PASSWORD` or `LAZYDB_DB_PASSWORD_FILE` | Required database password or path to a readable secret file. |
| `LAZYDB_MCP_TOKEN` or `LAZYDB_MCP_TOKEN_FILE` | Required bearer token or file path. Use a long random value such as 32 random bytes encoded as hex. |
| `LAZYDB_DB_NAME` | Display name of the connection, default `db`. The database name comes from the URL. |
| `LAZYDB_DB_ENVIRONMENT` | Label returned to clients, one of `production` (default), `staging` or `development`. All are read-only. |
| `LAZYDB_MCP_ALLOWED_HOSTS` | Comma-separated hosts with optional ports. Defaults to `localhost,127.0.0.1,[::1]`. A host without a port matches any port. |
| `LAZYDB_MCP_ALLOWED_ORIGINS` | Comma-separated origins, including scheme and optional port. Defaults to HTTP on the three loopback hosts at the listening port. Requests without Origin are accepted. |
| `LAZYDB_MCP_IMAGE` | Compose image reference, default `ghcr.io/yelog/lazydb:latest`. Accepts a tag, digest or local image. |
| `LAZYDB_MCP_PORT` | Compose host port, default `8080`. If clients send Origin, allow the published origin explicitly when changing this port. |

Set exactly one source per secret. Secret files contain one UTF-8 line with
an optional trailing LF or CRLF. Use file mounts for deployments where
container environment variables are inspectable. The Compose example reads
the two direct variables on the host and sets their `_FILE` counterparts
inside the container.

Each allowlist replaces its defaults. For example, a TLS proxy at
`https://mcp.example.com` can use `LAZYDB_MCP_ALLOWED_HOSTS=mcp.example.com`
and `LAZYDB_MCP_ALLOWED_ORIGINS=https://mcp.example.com`. Wildcards are
rejected. A missing or invalid token returns HTTP 401. A disallowed host
or origin returns HTTP 403.

For PostgreSQL and CockroachDB, put TLS options such as `sslmode` and
`sslrootcert` in the URL. Mount any required certificates read-only.
Unset `PGHOSTADDR`, `PGOPTIONS`, `PGSSLROOTCERT`, `PGSSLCERT` and `PGSSLKEY`
to keep the connection independent of implicit client settings.

## Tool and request limits

Only `get_context`, `list_connections`, `search_schema`, `describe_object`,
`get_relationships` and `query` are registered. Queries must pass LazyDB's
single-statement read-only check. Database grants remain the security boundary.
The HTTP server rejects writable policies, data-operation directories and
saved-profile selectors. The service limits request bodies to 1 MiB, admits
up to 16 concurrent requests and times out requests after 60 seconds. Query
results use the existing 500-row and 1 MiB budgets.

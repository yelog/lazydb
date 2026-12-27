#!/usr/bin/env python3
"""Exercise REST queries, write confirmation, and read-only mode in the real TUI."""

import argparse
import base64
import importlib.util
import json
import os
from pathlib import Path
import signal
import ssl
import tempfile
import urllib.error
import urllib.request
from urllib.parse import urlsplit
import uuid

_spec = importlib.util.spec_from_file_location(
    "lazydb_es_profile_pty", Path(__file__).resolve().with_name("test-elasticsearch-profile-tui.py"))
_helpers = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(_helpers)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", default="target/debug/lazydb")
    parser.add_argument("--url", default=os.environ.get("LAZYDB_TEST_ELASTICSEARCH_URL"))
    parser.add_argument("--ca-cert", help="PEM CA for an elasticsearchs:// fixture")
    parser.add_argument("--api-key", action="store_true", help="create a temporary API key for the TUI")
    parser.add_argument("--diagnostics-dir", type=Path, help="save the failed check label without terminal contents")
    args = parser.parse_args()

    def interrupted(signum, frame):
        # The CI deadline sends SIGTERM; unwind finally blocks to stop the PTY
        # child and invalidate the disposable API key before the wrapper exits.
        raise RuntimeError("terminal acceptance interrupted")

    signal.signal(signal.SIGTERM, interrupted)
    if not args.url:
        parser.error("set LAZYDB_TEST_ELASTICSEARCH_URL or --url to an isolated fixture")
    parts = urlsplit(args.url)
    if parts.scheme not in ("elasticsearch", "elasticsearchs") or not parts.username or not parts.password:
        parser.error("this smoke test requires an Elasticsearch URL with test admin credentials")
    host = f"[{parts.hostname}]" if ":" in parts.hostname else parts.hostname
    tls = parts.scheme == "elasticsearchs"
    endpoint = f"{'https' if tls else 'http'}://{host}:{parts.port or 9200}"
    context = ssl.create_default_context(cafile=args.ca_cert) if tls else None
    auth = base64.b64encode(f"{parts.username}:{parts.password}".encode()).decode()

    def api(method, path, body=None):
        request = urllib.request.Request(
            endpoint + path, method=method,
            data=None if body is None else json.dumps(body).encode(),
            headers={"Authorization": "Basic " + auth, "Content-Type": "application/json"},
        )
        try:
            with urllib.request.urlopen(request, timeout=10, context=context) as result:
                return result.status, None if method == "HEAD" else json.load(result)
        except urllib.error.HTTPError as error:
            return error.code, None if method == "HEAD" else json.load(error)

    for read_only in (False, True):
        index = "lazydb-tui-" + uuid.uuid4().hex
        created = False
        key_id = None
        credential = parts.password
        if args.api_key:
            status, key = api("POST", "/_security/api_key", {
                "name": index, "expiration": "5m",
                "role_descriptors": {"tui": {
                    "cluster": ["monitor"],
                    "indices": [{"names": [index, index + "-missing"], "privileges": ["all"]}],
                }},
            })
            assert status == 200, "API key creation failed"
            key_id, credential = key["id"], key["encoded"]
        with tempfile.TemporaryDirectory(prefix="lazydb-es-tui-") as root:
            root = Path(root)
            (root / "settings.toml").write_text("[updates]\ncheck_on_startup = false\n")
            # Keep credentials out of argv and profile metadata; exercise the saved
            # profile options used by the connection form and normal startup.
            profile_lines = [
                "version = 6", "[[profiles]]", f'id = "{uuid.uuid4()}"',
                'name = "tui-search"', 'kind = "elasticsearch"',
                f'url_format = "elasticsearch{"-tls" if tls else ""}"',
                "host = " + json.dumps(parts.hostname), f"port = {parts.port or 9200}",
                'database = "default"', f'read_only = {str(read_only).lower()}',
                f'ssl_mode = "{"verify-full" if tls else "disable"}"',
                "[profiles.credential_policy]", 'policy = "prompt"',
                "[profiles.catalog_scope.databases]", 'mode = "all"',
                "[profiles.elasticsearch_options]", f'auth = "{"api_key" if args.api_key else "basic"}"',
            ]
            if args.ca_cert:
                profile_lines.append("ca_cert_path = " + json.dumps(str(Path(args.ca_cert).resolve())))
            if not args.api_key:
                profile_lines.insert(7, "user = " + json.dumps(parts.username))
            Path(root, "connections.toml").write_text("\n".join(profile_lines) + "\n")
            secrets = [credential, auth, parts.password]
            tui = None
            successful = False
            try:
                tui = _helpers.Tui(args.binary, root, secrets, "tui-search", password=credential)
                tui.ready()
                tui.connect()
                read = "GET /_cluster/health"
                tui.request(read)
                tui.wait(lambda: tui.history_matches(read, "succeeded"), "REST read result and history")
                assert tui.contains("REST CONSOLE")
                print(f"PASS: read_only={read_only}: real REST query and REST history")
                write = f'PUT /{index}/_doc/1?refresh=wait_for\n{{"title":"TUI smoke"}}'
                tui.request(write)
                if read_only:
                    tui.wait(lambda: tui.contains("connection is read-only"), "read-only denial")
                    assert not tui.contains("EXECUTION CONFIRMATION") and not tui.contains("Execute REST request?")
                    assert tui.history_matches(write, None)
                    assert api("HEAD", "/" + index)[0] == 404
                    print("PASS: read-only TUI blocks writes before confirmation or dispatch")
                else:
                    tui.wait(lambda: tui.contains("Execute REST request?"), "REST write confirmation")
                    assert api("HEAD", "/" + index)[0] == 404
                    assert tui.history_matches(write, None)
                    tui.send(b"\t\r")  # Move from Cancel to Execute and confirm.
                    tui.wait(lambda: tui.history_matches(write, "succeeded"), "confirmed write result")
                    created = True
                    assert api("GET", f"/{index}/_doc/1")[1]["_source"]["title"] == "TUI smoke"
                    print("PASS: confirmation precedes mutation; confirmed write reaches Elasticsearch")
                    bulk = (f'POST /{index}/_bulk?refresh=wait_for\n'
                            '{"create":{"_id":"1"}}\n{"title":"conflict"}\n'
                            '{"index":{"_id":"2"}}\n{"title":"partial success"}')
                    tui.request(bulk)
                    tui.wait(lambda: tui.contains("Execute REST request?"), "bulk confirmation")
                    tui.send(b"\t\r")
                    tui.wait(lambda: tui.history_matches(bulk, "failed"), "bulk failed history")
                    tui.wait(lambda: "bulk:1of2" in tui.screen.text().replace(" ", ""), "bulk failure summary")
                    assert api("GET", f"/{index}/_doc/1")[1]["_source"]["title"] == "TUI smoke"
                    assert api("GET", f"/{index}/_doc/2")[1]["_source"]["title"] == "partial success"
                    print("PASS: bulk partial failure keeps successful write and records failed history")
                    multi = (f'POST /{index}/_msearch\n{{}}\n{{"size":0}}\n'
                             f'{{"index":"{index}-missing"}}\n{{"size":0}}')
                    tui.request(multi)
                    tui.wait(lambda: tui.history_matches(multi, "failed"), "msearch failed history")
                    tui.wait(lambda: "msearch:1of2" in tui.screen.text().replace(" ", ""), "msearch failure summary")
                    print("PASS: msearch partial failure shows summary and records failed history")
                successful = True
            except Exception as error:
                if args.diagnostics_dir:
                    args.diagnostics_dir.mkdir(parents=True, exist_ok=True)
                    mode = "api-key" if args.api_key else "basic"
                    path = args.diagnostics_dir / f"console-{mode}-readonly-{read_only}.log"
                    label = str(error) if isinstance(error, _helpers.SmokeFailure) else type(error).__name__
                    path.write_text(label + "\n")
                raise
            finally:
                try:
                    if tui is not None:
                        tui.close(successful)
                    _helpers.check_disk_secrets(root, secrets)
                finally:
                    try:
                        status, _ = api("DELETE", "/" + index)
                        assert status in (200, 404), f"test index cleanup failed: {status}"
                        if created:
                            assert status == 200
                    finally:
                        if key_id is not None:
                            status, result = api("DELETE", "/_security/api_key", {"ids": [key_id]})
                            assert status == 200 and key_id in result["invalidated_api_keys"]
            print("PASS: clean exit restores terminal")


if __name__ == "__main__":
    main()

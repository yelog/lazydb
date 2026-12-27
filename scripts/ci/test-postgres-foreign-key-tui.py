#!/usr/bin/env python3
"""Exercise one gf press while PostgreSQL is still loading the source constraints."""

import argparse
from contextlib import contextmanager
import importlib.util
import json
import os
from pathlib import Path
import secrets
import select
import signal
import subprocess
import sys
import tempfile
import time


SPEC = importlib.util.spec_from_file_location(
    "lazydb_profile_pty", Path(__file__).with_name("test-elasticsearch-profile-tui.py"))
HARNESS = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(HARNESS)
require = HARNESS.require


@contextmanager
def postgres(password):
    # The test takes an exclusive catalog lock. Only ever use our own fresh
    # container, even if the caller has configured LAZYDB_TEST_POSTGRES_URL.
    container = subprocess.check_output(
        ["docker", "run", "--rm", "--detach", "--publish", "127.0.0.1::5432",
         "--env", "POSTGRES_PASSWORD", "--env", "POSTGRES_DB=fk_retry", "postgres:16"],
        env=dict(os.environ, POSTGRES_PASSWORD=password), text=True, timeout=90,
    ).strip()
    try:
        deadline = time.monotonic() + 45
        while subprocess.run(
            ["docker", "exec", container, "pg_isready", "-q", "-h", "127.0.0.1",
             "-U", "postgres", "-d", "fk_retry"], timeout=5,
        ).returncode:
            require(time.monotonic() < deadline, "PostgreSQL startup timed out")
            time.sleep(0.25)
        address = subprocess.check_output(
            ["docker", "port", container, "5432/tcp"], text=True, timeout=5,
        ).strip()
        require(address.startswith("127.0.0.1:"), "loopback PostgreSQL port required")
        with subprocess.Popen(
            ["docker", "exec", "-i", container, "psql", "-XqAt", "-v", "ON_ERROR_STOP=1",
             "-U", "postgres", "-d", "fk_retry"],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
        ) as session:
            # Keep one session open so the test controls exactly when the lock
            # is released. Each command ends in a single, one-line result.
            def query(sql):
                session.stdin.write(sql + "\n")
                session.stdin.flush()
                require(select.select([session.stdout], [], [], 5)[0], "psql timed out")
                result = session.stdout.readline()
                require(result, "psql exited before returning a result")
                return result.strip()

            yield address, query
    finally:
        subprocess.run(["docker", "stop", "--time", "3", container],
                       check=True, stdout=subprocess.DEVNULL, timeout=15)


def follow_while_loading(tui, query):
    tui.ready()
    tui.wait(lambda: tui.contains("Tables") and tui.contains("public"), "public schema")
    tui.send(b"jjj\r")  # Connection -> database -> public -> Tables.
    tui.wait(lambda: tui.contains("fk_child") and tui.contains("fk_parent"), "both tables")

    # Opening a table requests its preview and RelationChildren concurrently.
    # Hold the constraint read while the preview remains usable.
    require(query("""
        BEGIN;
        SET LOCAL lock_timeout = '3s';
        SET LOCAL idle_in_transaction_session_timeout = '25s';
        LOCK TABLE pg_catalog.pg_constraint IN ACCESS EXCLUSIVE MODE;
        SELECT 'locked';
    """) == "locked", "catalog lock")
    tui.send(b"j\r")  # fk_child, with parent_id as the first column.
    tui.wait(lambda: tui.contains("source-row") and tui.contains('SQL: SELECT "public"."fk_child"'),
             "child preview before metadata", timeout=10)
    tui.wait(lambda: query("""
        SELECT EXISTS (
            SELECT FROM pg_locks
            WHERE relation = 'pg_catalog.pg_constraint'::regclass
              AND mode = 'AccessShareLock' AND NOT granted
              AND pg_backend_pid() = ANY(pg_blocking_pids(pid))
        );
    """) == "t", "blocked constraint read", timeout=5)
    tui.send(b"gf")
    tui.wait(lambda: tui.contains("Loading relation metadata"), "pending gf", timeout=5)
    require(tui.contains("source-row") and not tui.contains("matched-row"),
            "gf must stay on the source until metadata arrives")

    require(query("ROLLBACK; SELECT 'released';") == "released", "catalog unlock")
    # No further input. The original keypress must drive the filtered preview.
    def filtered_parent():
        screen = " ".join(tui.screen.text().split())
        # Relationship parameters are bound separately from the editable WHERE.
        # Check the mapping and the actual row even if the SQL footer is clipped.
        matched = any("42" in line and "matched-row" in line
                      for line in tui.screen.text().splitlines())
        return ('SQL: SELECT "public"."fk_parent"' in screen
                and "FK · public.fk_child (parent_id) → (id)" in screen
                and matched and "1-1 of 1" in screen
                and "other-row" not in screen and "source-row" not in screen)

    tui.wait(filtered_parent, "automatic filtered parent preview", timeout=10)


def run(binary):
    require(binary.is_file() and os.access(binary, os.X_OK), "executable lazydb binary required")
    password = secrets.token_hex(24)
    with tempfile.TemporaryDirectory(prefix="lazydb-fk-") as temporary, \
            postgres(password) as (address, query):
        require(query("""
            CREATE TABLE fk_parent (id integer PRIMARY KEY, label text);
            CREATE TABLE fk_child (parent_id integer REFERENCES fk_parent(id), label text);
            INSERT INTO fk_parent VALUES (7, 'other-row'), (42, 'matched-row');
            INSERT INTO fk_child VALUES (42, 'source-row');
            SELECT 'ready';
        """) == "ready", "foreign key fixture")
        root = Path(temporary)
        (root / "settings.toml").write_text(
            '[updates]\ncheck_on_startup = false\n[ui]\nicons = "ascii"\nmotion = "off"\n')
        env = {k: v for k, v in os.environ.items() if not k.startswith("LAZYDB_")}
        env["LAZYDB_CONFIG_HOME"] = temporary
        subprocess.run(
            [binary, "connections", "add", "--name", "fk-test", "--scope", "global",
             "--url", f"postgresql://postgres@{address}/fk_retry", "--password-stdin"],
            input=password, text=True, check=True, timeout=10, stdout=subprocess.DEVNULL,
            env=env,
        )
        tui = HARNESS.Tui(binary, root, [password], profile="fk-test")
        successful = False
        try:
            follow_while_loading(tui, query)
            successful = True
        finally:
            tui.close(successful)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, help="LazyDB executable (defaults to Cargo's debug build)")
    binary = parser.parse_args().binary
    if binary is None:
        metadata = subprocess.check_output(["cargo", "metadata", "--locked", "--no-deps", "--format-version=1"])
        binary = Path(json.loads(metadata)["target_directory"]) / "debug" / "lazydb"
    # Let the fixture's finally blocks run when the CI deadline expires.
    signal.signal(signal.SIGTERM, lambda signum, frame: sys.exit(128 + signum))
    try:
        run(binary.resolve())
    except HARNESS.SmokeFailure as error:
        sys.exit(f"PostgreSQL foreign key TUI failed: {error}")
    print("PASS: one gf press followed the foreign key after the delayed catalog response")

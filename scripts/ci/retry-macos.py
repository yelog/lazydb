"""Retry unassigned hosted macOS jobs in CI and Pages, up to three times."""
from __future__ import annotations

import json
import os
import subprocess
import time
from urllib.parse import quote


MAX_RETRIES = 3
# Only leaf jobs are eligible. GitHub also reruns dependents of failed jobs.
WORKFLOWS = {
    "CI": ("ci.yml", {
        "Rust (macos-15)": "macos-15",
        "DuckDB runtime (macos-15)": "macos-15",
        "DuckDB runtime (macos-15-intel)": "macos-15-intel",
    }),
    "Pages": ("pages.yml", {"Online installation (macos-15)": "macos-15"}),
}


def api(path, *, post=False):
    endpoint = f"repos/{os.environ['GITHUB_REPOSITORY']}/{path}"
    # A lost POST response can still mean a rerun was accepted. Never replay it.
    if post:
        subprocess.run(["gh", "api", "--method", "POST", endpoint], check=True, timeout=60)
        return
    for delay in (2, 5, None):
        try:
            return json.loads(subprocess.check_output(["gh", "api", endpoint], timeout=45))
        except (subprocess.CalledProcessError, subprocess.TimeoutExpired):
            if delay is None:
                raise
            time.sleep(delay)


def capacity_cancelled(job, allowed):
    label = allowed.get(job["name"])
    if not (label and job["labels"] == [label] and job["status"] == "completed"
            and job["conclusion"] == "cancelled" and job.get("steps") == []
            and not job.get("runner_id") and not job.get("runner_name")):
        return False
    check = job["check_run_url"].rsplit("/", 1)[-1]
    if not check.isdecimal():
        return False
    notes = api(f"check-runs/{check}/annotations?per_page=100")
    return any(
        note["annotation_level"] == "failure"
        and "job was not acquired by runner of type hosted" in note["message"].lower()
        for note in notes
    ) and any(
        note["annotation_level"] == "notice"
        and "capacity constraints" in note["message"].lower()
        and "macos" in note["message"].lower()
        for note in notes
    )


def current_failure(run, attempt):
    return (run["run_attempt"] == attempt and run["status"] == "completed"
            and run["conclusion"] == "failure")


def latest_run(run, filename):
    # Pages has one global deployment queue. CI supersedes runs per branch.
    path = f"actions/workflows/{filename}/runs?per_page=1"
    if run["name"] == "CI":
        if not run.get("head_branch"):
            return False
        path += "&branch=" + quote(run["head_branch"], safe="")
    latest = api(path)["workflow_runs"]
    return bool(latest) and latest[0]["id"] == run["id"]


def wait_for_rerun(path, expected):
    # Follow the same run ID instead of relying on another workflow_run event.
    # The workflow timeout bounds the wait for jobs that acquired a runner.
    for poll in range(420):
        time.sleep(30)
        run = api(path)
        if run["run_attempt"] > expected or (
            run["run_attempt"] == expected and run["status"] == "completed"
        ):
            return run
        if run["run_attempt"] < expected and poll >= 5:
            raise TimeoutError("GitHub did not start the requested attempt")
    raise TimeoutError("Timed out waiting for the retried jobs")


def retry(run_id, attempt):
    path = f"actions/runs/{run_id}"
    run = api(path)
    while 1 <= attempt <= MAX_RETRIES and current_failure(run, attempt):
        if run["name"] not in WORKFLOWS:
            return
        filename, allowed = WORKFLOWS[run["name"]]
        if run["id"] != run_id or run["path"] != f".github/workflows/{filename}":
            return
        # Check the whole run, including results carried over by a partial rerun.
        result = api(f"{path}/jobs?filter=latest&per_page=100")
        jobs = result["jobs"]
        # Never issue a batch retry based on an incomplete page or a mixed failure.
        if len(jobs) != result["total_count"]:
            print("Incomplete job list. Skipping retry.")
            return
        failed = [job for job in jobs if job["conclusion"] != "success"]
        if not failed or not all(
            job["run_attempt"] == attempt and capacity_cancelled(job, allowed)
            for job in failed
        ):
            print("No retry. Only unassigned macOS capacity failures qualify.")
            return

        print(f"Run {run_id}, attempt {attempt}: {len(failed)} unassigned macOS job(s). Waiting 60s.")
        time.sleep(60)
        if not latest_run(run, filename) or not current_failure(api(path), attempt):
            print("A newer run or attempt superseded this failure.")
            return
        print(f"Retry {attempt}/{MAX_RETRIES}: " + ", ".join(job["name"] for job in failed))
        api(f"{path}/rerun-failed-jobs", post=True)
        attempt += 1
        run = wait_for_rerun(path, attempt)
    print(f"Run {run_id}, attempt {run['run_attempt']}: {run['conclusion'] or run['status']}.")


if __name__ == "__main__":
    retry(int(os.environ["SOURCE_RUN_ID"]), int(os.environ["SOURCE_ATTEMPT"]))

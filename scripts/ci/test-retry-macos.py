#!/usr/bin/env python3
from __future__ import annotations

import importlib.util
import pathlib
import unittest
from unittest import mock


SCRIPT = pathlib.Path(__file__).with_name("retry-macos.py")
SPEC = importlib.util.spec_from_file_location("retry_macos", SCRIPT)
MODULE = importlib.util.module_from_spec(SPEC)
assert SPEC.loader is not None
SPEC.loader.exec_module(MODULE)


def cancelled(job_id, name, label="macos-15"):
    return {
        "id": job_id, "name": f"{name} ({label})", "labels": [label],
        "status": "completed", "conclusion": "cancelled", "steps": [],
        "runner_id": 0, "runner_name": "", "run_attempt": 1,
        "check_run_url": f"https://api.github.com/repos/yelog/lazydb/check-runs/{job_id}",
    }


class MacOSRetryTests(unittest.TestCase):
    def setUp(self):
        self.run_info = {
            "id": 123, "name": "CI", "path": ".github/workflows/ci.yml",
            "head_branch": "main", "status": "completed", "conclusion": "failure",
            "run_attempt": 1,
        }
        self.jobs = [cancelled(10, "Rust")]
        self.annotations = [
            {"annotation_level": "failure", "message":
             "The job was not acquired by Runner of type hosted even after multiple attempts"},
            {"annotation_level": "notice", "message":
             "Due to capacity constraints, jobs targeting macOS arm64 runners may experience longer queue times."},
        ]
        self.latest = 123
        self.posts = []
        self.succeed_on = 2

    def api(self, path, *, post=False):
        attempt = self.run_info["run_attempt"]
        if post:
            self.assertEqual(path, "actions/runs/123/rerun-failed-jobs")
            self.assertLess(attempt, 4)
            self.posts.append(attempt)
            self.run_info["run_attempt"] += 1
            if attempt + 1 == self.succeed_on:
                self.run_info["conclusion"] = "success"
            return None
        if path == "actions/runs/123":
            return self.run_info.copy()
        if path == "actions/runs/123/jobs?filter=latest&per_page=100":
            jobs = [dict(job, run_attempt=attempt) for job in self.jobs]
            return {"total_count": len(jobs), "jobs": jobs}
        if path in ("check-runs/10/annotations?per_page=100", "check-runs/11/annotations?per_page=100"):
            return self.annotations
        if path in ("actions/workflows/ci.yml/runs?per_page=1&branch=main",
                    "actions/workflows/pages.yml/runs?per_page=1"):
            return {"workflow_runs": [{"id": self.latest}]}
        self.fail(f"unexpected API request: {path}")

    def retry(self, attempt=1, sleep=None):
        with mock.patch.object(MODULE, "api", side_effect=self.api), \
             mock.patch.object(MODULE.time, "sleep", side_effect=sleep):
            MODULE.retry(123, attempt)

    def test_two_ci_jobs_use_one_rerun(self):
        self.jobs.append(cancelled(11, "DuckDB runtime"))
        self.retry()
        self.assertEqual(self.posts, [1])

    def test_pages_retries_only_installation_after_successful_deploy(self):
        self.run_info.update(name="Pages", path=".github/workflows/pages.yml")
        self.jobs = [dict(cancelled(11, "deploy"), name="deploy", conclusion="success"),
                     cancelled(10, "Online installation")]
        self.retry()
        self.assertEqual(self.posts, [1])

    def test_only_unassigned_macos_jobs_are_eligible(self):
        for change in ({"steps": [{"conclusion": "cancelled"}]}, {"runner_id": 9},
                       {"runner_name": "hosted"}, {"labels": ["ubuntu-24.04"]},
                       {"name": "homebrew"}, {"conclusion": "failure"}):
            with self.subTest(change=change):
                self.jobs = [dict(cancelled(10, "Rust"), **change)]
                self.retry()
                self.assertEqual(self.posts, [])

    def test_mixed_failure_never_retries_the_failed_test(self):
        self.jobs.append(dict(cancelled(11, "DuckDB runtime"), conclusion="failure"))
        self.retry()
        self.assertEqual(self.posts, [])

    def test_manual_cancellation_and_missing_capacity_evidence(self):
        self.run_info["conclusion"] = "cancelled"
        self.retry()
        self.run_info["conclusion"] = "failure"
        for annotations in (self.annotations[:1], self.annotations[1:], []):
            self.annotations = annotations
            self.retry()
        self.assertEqual(self.posts, [])

    def test_reject_release_even_with_matching_job(self):
        self.run_info.update(name="Release", path=".github/workflows/release.yml")
        self.retry()
        self.assertEqual(self.posts, [])

    def test_superseded_during_delay(self):
        self.retry(sleep=lambda _: setattr(self, "latest", 124))
        self.assertEqual(self.posts, [])

    def test_duplicate_event_after_manual_rerun(self):
        self.run_info["run_attempt"] = 2
        self.retry(attempt=1)
        self.assertEqual(self.posts, [])

    def test_manual_rerun_during_delay(self):
        self.retry(sleep=lambda _: self.run_info.update(run_attempt=2, status="queued"))
        self.assertEqual(self.posts, [])

    def test_incomplete_job_list_or_previous_failure(self):
        self.run_info["run_attempt"] = 2
        for total, job_attempt in [(2, 2), (1, 1)]:
            result = {"total_count": total, "jobs": [dict(self.jobs[0], run_attempt=job_attempt)]}
            with mock.patch.object(MODULE, "api", side_effect=[self.run_info, result]) as api:
                MODULE.retry(123, 2)
                self.assertEqual(api.call_count, 2)

    def test_poll_waits_for_new_attempt_to_start_and_finish(self):
        stale = self.run_info.copy()
        queued = dict(stale, run_attempt=2, status="queued", conclusion=None)
        running = dict(queued, status="in_progress")
        done = dict(running, status="completed", conclusion="success")
        with mock.patch.object(MODULE, "api", side_effect=[stale, queued, running, done]), \
             mock.patch.object(MODULE.time, "sleep"):
            self.assertEqual(MODULE.wait_for_rerun("actions/runs/123", 2), done)

    def test_three_retries_across_attempts(self):
        self.succeed_on = None
        self.retry()
        self.assertEqual(self.posts, [1, 2, 3])
        self.retry(attempt=4)
        self.assertEqual(self.posts, [1, 2, 3])


if __name__ == "__main__":
    unittest.main()

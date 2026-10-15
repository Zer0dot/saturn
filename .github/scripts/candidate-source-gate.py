#!/usr/bin/env python3
"""Read-only exact-head prerequisite for expensive PR329 candidate builds."""
import json
import re
import sys
import unittest


def source_ci_passed(payload, sha):
    if not re.fullmatch(r"[0-9a-f]{40}", sha):
        return False
    runs = [run for run in payload["workflow_runs"]
            if run["head_sha"] == sha and run["event"] == "pull_request"]
    if not runs:
        return False
    latest = max(runs, key=lambda run: (run["run_number"], run["run_attempt"]))
    return latest["status"] == "completed" and latest["conclusion"] == "success"


class GateTests(unittest.TestCase):
    SHA = "a" * 40

    def run_row(self, **changes):
        return dict(head_sha=self.SHA, event="pull_request", run_number=10,
                    run_attempt=1, status="completed", conclusion="success", **changes)

    def test_only_success_at_the_literal_head(self):
        self.assertTrue(source_ci_passed({"workflow_runs": [self.run_row()]}, self.SHA))
        self.assertFalse(source_ci_passed({"workflow_runs": [self.run_row()]}, "b" * 40))
        self.assertFalse(source_ci_passed({"workflow_runs": []}, self.SHA))
        self.assertFalse(source_ci_passed({"workflow_runs": [self.run_row()]}, "a" * 7))

    def test_pending_or_failure_cannot_reuse_older_success(self):
        for status, conclusion in [("in_progress", None), ("completed", "failure"),
                                   ("completed", "cancelled"), ("completed", "skipped")]:
            latest = self.run_row()
            latest.update(run_attempt=2, status=status, conclusion=conclusion)
            self.assertFalse(source_ci_passed({"workflow_runs": [self.run_row(), latest]}, self.SHA))
            latest.update(run_number=11, run_attempt=1)
            self.assertFalse(source_ci_passed({"workflow_runs": [latest, self.run_row()]}, self.SHA))

    def test_other_events_and_heads_do_not_affect_candidate(self):
        newer = self.run_row()
        newer.update(head_sha="b" * 40, run_number=11, conclusion="failure")
        dispatch = self.run_row()
        dispatch.update(event="workflow_dispatch", run_number=12)
        self.assertTrue(source_ci_passed({"workflow_runs": [newer, self.run_row(), dispatch]}, self.SHA))
        self.assertFalse(source_ci_passed({"workflow_runs": [dispatch]}, self.SHA))


if __name__ == "__main__":
    if sys.argv[1:] == ["--self-test"]:
        unittest.main(argv=[sys.argv[0]])
    else:
        try:
            passed = len(sys.argv) == 3 and source_ci_passed(
                json.load(open(sys.argv[1], encoding="utf-8")), sys.argv[2])
        except (OSError, KeyError, TypeError, ValueError):
            passed = False
        if not passed:
            sys.exit("candidate build refused: latest exact-head normal CI is not successful")
        print("CANDIDATE_SOURCE_CI=PASS")

"""Run from repo root after the two pinned checkouts: python3 -B .github/approvabot/test_review.py"""

from copy import deepcopy
import json
from pathlib import Path
import socket
import unittest
from unittest.mock import patch

import review

BASE = "b" * 40
HEAD = "a" * 40
REPO = {"full_name": review.REPO, "id": 123, "fork": False, "private": False}
PR = {"number": 9, "state": "open", "merged": False, "draft": False,
      "base": {"sha": BASE, "ref": "main", "repo": REPO}, "head": {"sha": HEAD, "repo": REPO},
      "title": "never forward this", "changed_files": 1, "additions": 1, "deletions": 1}
DIFF = {"base_commit": {"sha": BASE}, "commits": [{"sha": HEAD}], "total_commits": 1, "files": [
    {"filename": "example.py", "status": "modified", "additions": 1, "deletions": 1,
     "changes": 2, "patch": "@@ -1 +1 @@\n-value = 1\n+value = 2"}]}
ENV = dict(PR="9", BASE_SHA=BASE, HEAD_SHA=HEAD, CI_RUN="10",
           GITHUB_REPOSITORY=review.REPO, GITHUB_EVENT_NAME="workflow_run",
           GITHUB_RUN_ATTEMPT="1",
           GITHUB_REPOSITORY_ID="123", TRUSTED_ID="123", GITHUB_REF="refs/heads/main",
           GITHUB_REF_PROTECTED="true", GITHUB_WORKFLOW_SHA=BASE, GITHUB_SHA=BASE,
           GITHUB_WORKFLOW_REF=review.REPO + "/.github/workflows/approvabot-pr.yml@refs/heads/main",
           READ_TOKEN="example-only", RULE="fdrl_test", ACCOUNT="svac_test", WORKSPACE="wrkspc_test",
           ORG="00000000-0000-0000-0000-000000000000", ACTIONS_ID_TOKEN_REQUEST_TOKEN="example",
           ACTIONS_ID_TOKEN_REQUEST_URL="https://test.actions.githubusercontent.com/oidc?id=1")


NAMES = ('build / lint / test (ubuntu-latest)', 'build / lint / test (macos-latest)')
RULES = [{'type': 'deletion'}, {'type': 'non_fast_forward'}, {'type': 'required_status_checks', 'parameters': {'strict_required_status_checks_policy': False, 'do_not_enforce_on_create': False, 'required_status_checks': [{'context': 'build / lint / test (ubuntu-latest)'}, {'context': 'build / lint / test (macos-latest)'}]}}]
RUN = dict(id=10, workflow_id=299163900, path=".github/workflows/ci.yml", event="pull_request",
           status="completed", conclusion="success", head_sha=HEAD, head_repository=REPO,
           run_attempt=1, pull_requests=[PR])
JOBS = [dict(name=n, conclusion="success", head_sha=HEAD, run_attempt=1) for n in NAMES]


class TestReview(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        review.verify_engine(Path("engine/src/claude_review_gate"))

    def setUp(self):
        self.enterContext(patch.object(socket, "socket", side_effect=AssertionError("No network")))
        self.enterContext(patch.object(review, "call", side_effect=self.transport))
        self.pr = [deepcopy(PR) for _ in range(3)]
        self.diff = deepcopy(DIFF)
        self.run_info = deepcopy(RUN)
        self.bot_reviews = []
        self.messages = 0
        self.exchanges = 0
        self.bot_comments = []
        self.verdict = dict(schema_version="1.0", defensive_review_only=True, reviewed_head_sha=HEAD,
                            reviewed_base_sha=BASE, verdict="PASS", summary="Looks fine", findings=[])

    def transport(self, host, method, path, headers, body=None, **kwargs):
        if host == "api.github.com":
            self.assertEqual(method, "GET")
            route = path.removeprefix("/repos/alliecatowo/glassy")
            metadata = {
                "/rules/branches/main": RULES,
                "/actions/runs/10": self.run_info,
                "/actions/runs/10/jobs?per_page=100": {"jobs": JOBS},
                "/branches/main": {"protected": True, "commit": {"sha": BASE}},
                "/pulls/9/reviews?per_page=100": self.bot_reviews,
                "/pulls/9/comments?per_page=100&sort=created&direction=desc": self.bot_comments,
                "/contents/.github/workflows/ci.yml?ref=" + HEAD: {"sha": "c" * 40},
                "/contents/.github/workflows/ci.yml?ref=" + BASE: {"sha": "c" * 40},
            }
            if route in metadata:
                return metadata[route]
            if path.endswith("/pulls/9"):
                return self.pr.pop(0)
            self.assertEqual(path, f"/repos/{review.REPO}/compare/{BASE}...{HEAD}")
            return self.diff
        if host == "test.actions.githubusercontent.com":
            self.assertEqual(method, "GET")
            return {"value": "synthetic.not.real"}
        self.assertEqual((host, method), ("api.anthropic.com", "POST"))
        if path == "/v1/oauth/token":
            self.exchanges += 1
            return dict(token_type="Bearer", access_token="sk-ant-oat01-example",
                        scope="workspace:inference", expires_in=60)
        self.assertEqual(path, "/v1/messages")
        self.messages += 1
        self.assertLessEqual(len(body), 24000)
        self.assertIn(b"value = 2", body)
        self.assertNotIn(b"never forward this", body)
        payload = json.loads(body)
        self.assertNotIn("tools", payload)
        self.assertEqual(payload["model"], "claude-sonnet-5-5")
        self.assertEqual(payload["thinking"], {"type": "between_tools"})
        return dict(type="message", role="assistant", model=review.MODEL, stop_reason="end_turn",
                    content=[dict(type="text", text=json.dumps(self.verdict))],
                    usage=dict(input_tokens=800, output_tokens=90))

    def test_clean(self):
        report, clean = review.review(ENV)
        self.assertTrue(clean)
        self.assertEqual((report["body"], report["fallback"], report["comments"]), ("", "", []))
        self.assertEqual((self.messages, self.pr), (1, []))

    def test_finding_requires_changed_line(self):
        finding = dict(file="example.py", line=1, side="RIGHT", evidence="value = 2",
                       severity="high", category="correctness", title="Wrong limit",
                       description="Value is too high", recommendation="Restore the limit")
        finding["suggestion"] = {"original": "value = 2", "replacement": "value = 1"}
        self.verdict["findings"] = [finding]
        report, clean = review.review(ENV)
        self.assertFalse(clean)
        self.assertEqual(report["body"], "")
        self.assertIn(f"https://github.com/{review.REPO}/blob/{HEAD}/example.py#L1", report["fallback"])
        self.assertNotIn("value = 2", report["fallback"])
        inline, = report["comments"]
        self.assertEqual((inline["path"], inline["line"], inline["side"]), ("example.py", 1, "RIGHT"))
        self.assertIn("```suggestion\nvalue = 1\n```", inline["body"])

    def test_invalid_finding(self):
        self.verdict["findings"] = [dict(file="example.py", line=2, side="RIGHT", evidence="fake",
                                         severity="high", category="correctness", title="Unverified",
                                         description="Example", recommendation="Example")]
        self.assertRaises(ValueError, review.review, ENV)

    def test_guards_precede_network(self):
        for key in ("PR", "HEAD_SHA", "BASE_SHA", "GITHUB_EVENT_NAME", "GITHUB_WORKFLOW_REF",
                    "GITHUB_REF_PROTECTED", "GITHUB_RUN_ATTEMPT",
                    "CI_RUN", "GITHUB_REPOSITORY_ID", "GITHUB_SHA"):
            with self.subTest(key=key):
                self.assertRaises(ValueError, review.review, dict(ENV, **{key: "wrong"}))
        review.call.assert_not_called()

    def test_untrusted_or_unsuccessful_run(self):
        for key, value in (("workflow_id", 0), ("path", "another.yml"), ("event", "push"),
                           ("conclusion", "failure"), ("pull_requests", []),
                           ("pull_requests", [PR, PR]), ("head_sha", BASE)):
            self.run_info = dict(RUN, **{key: value})
            self.assertRaises(ValueError, review.review, ENV)
        self.assertEqual(self.messages, 0)

    def test_previously_published_pair_skips_provider(self):
        self.bot_reviews.append(dict(user={"login": "github-actions[bot]"}, commit_id=HEAD,
                                     body=f"<!-- approvabot:9:{BASE}:{HEAD} -->"))
        self.assertIsNone(review.review(ENV))
        self.assertEqual(self.messages, 0)

    def test_no_forks(self):
        self.pr[0]["head"]["repo"] = dict(REPO, fork=True)
        self.assertRaises(ValueError, review.review, ENV)
        self.assertEqual(self.messages, 0)

    def test_stale_before_call(self):
        self.pr[1]["head"]["sha"] = "c" * 40
        self.assertRaises(ValueError, review.review, ENV)
        self.assertEqual(self.messages, 0)

    def test_stale_after_call(self):
        self.pr[2]["base"]["sha"] = "c" * 40
        self.assertRaises(ValueError, review.review, ENV)
        self.assertEqual(self.messages, 1)

    def test_wrong_verdict_base(self):
        self.verdict["reviewed_base_sha"] = "d" * 40
        self.assertRaises(ValueError, review.review, ENV)

    def test_truncated_compare(self):
        self.diff["truncated"] = True
        self.assertRaises(ValueError, review.review, ENV)
        self.assertEqual(self.messages, 0)

    def test_missing_patch(self):
        self.diff["files"][0]["patch"] = None
        self.assertRaises(ValueError, review.review, ENV)
        self.assertEqual(self.messages, 0)

    def test_complete_patch_over_old_raw_limit_reaches_bounded_request(self):
        self.diff["files"][0]["patch"] += "x" * 14000
        report, clean = review.review(ENV)
        self.assertTrue(clean)
        self.assertEqual((self.exchanges, self.messages), (1, 1))
        self.assertEqual(report["comments"], [])

    def test_review_stops_at_verified_phase_before_identity_exchange(self):
        for text in ("x" * 22000, " PRIVATE KEY-----"):
            self.pr = [deepcopy(PR) for _ in range(3)]
            self.diff = deepcopy(DIFF)
            self.diff["files"][0]["patch"] += text
            phases = []
            with self.subTest(size=len(text)), self.assertRaises(ValueError):
                review.review(ENV, phases.append)
            self.assertEqual(phases[-1], "prompt safety and request size")
            self.assertEqual((self.exchanges, self.messages), (0, 0))

    def test_large_patch(self):
        self.diff["files"][0]["patch"] += "x" * review.MAX_PATCH_BYTES
        self.assertRaises(ValueError, review.review, ENV)
        self.assertEqual(self.messages, 0)


if __name__ == "__main__":
    unittest.main()

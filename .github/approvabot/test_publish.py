"""Offline publisher checks. The inline script is tested with every GitHub call replaced."""

import base64
from copy import deepcopy
import json
from pathlib import Path
from textwrap import dedent
import unittest
from unittest.mock import patch

from test_review import BASE, ENV, HEAD, JOBS, PR, RULES, RUN

WORKFLOW = Path(__file__).resolve().parents[1] / "workflows/approvabot-pr.yml"
SCRIPT = dedent(WORKFLOW.read_text().split("        run: |\n")[-1])


class TestPublisher(unittest.TestCase):
    def setUp(self):
        self.enterContext(patch("socket.socket", side_effect=AssertionError("No network")))
        self.script = {"__name__": "test"}
        exec(compile(SCRIPT, "<publisher>", "exec"), self.script)
        self.script["api"] = self.api
        self.reviews = []
        self.jobs = deepcopy(JOBS)
        self.live = dict(deepcopy(PR), mergeable=True, mergeable_state="clean")
        self.rules = deepcopy(RULES)
        self.report = dict(v=1, pr=9, head=HEAD, base=BASE, body="", fallback="", comments=[])
        self.env = self.encoded()

    def encoded(self, *, clean="true", **fields):
        summary = json.dumps(dict(self.report, **fields))
        return dict(ENV, CLEAN=clean, REPORT=base64.b64encode(summary.encode()).decode())

    def api(self, path, data=None):
        if data is not None:
            self.assertEqual(path, "/pulls/9/reviews")
            self.assertEqual(data["commit_id"], HEAD)
            self.assertTrue(data["body"].startswith(f"<!-- approvabot:9:{BASE}:{HEAD} -->"))
            review = dict(data, user={"login": "github-actions[bot]"}, state=data["event"] + "D")
            if data["event"] == "COMMENT":
                review["state"] = "COMMENTED"
            self.reviews.append(review)
            return review
        return {
            "/pulls/9/reviews?per_page=100": self.reviews,
            "/pulls/9": self.live,
            "/rules/branches/main": self.rules,
            "/branches/main": {"commit": {"sha": BASE}, "protected": True, "protection": {"enabled": False}},
            "/actions/runs/10": RUN,
            "/actions/runs/10/jobs?per_page=100": {"jobs": self.jobs},
        }[path]

    def test_review_creation_http_200(self):
        wire = {"__name__": "test"}
        exec(compile(SCRIPT, "<publisher>", "exec"), wire)
        with patch.dict("os.environ", {"PUBLISH_TOKEN": "placeholder"}, clear=True):
            with patch("http.client.HTTPSConnection") as connect:
                response = connect.return_value.getresponse.return_value
                response.status = 200
                response.getheader.return_value = None
                response.read.return_value = b'{"state":"COMMENTED"}'
                self.assertEqual(wire["api"]("/pulls/9/reviews", {"event": "COMMENT"}),
                                 {"state": "COMMENTED"})
                self.assertEqual(connect.return_value.request.call_args.args[0], "POST")
                response.status = 403
                with self.assertRaises(ValueError):
                    wire["api"]("/pulls/9/reviews", {"event": "COMMENT"})

    def test_exact_clean_and_idempotent(self):
        self.script["publish"](self.env)
        self.script["publish"](self.env)
        self.assertEqual([r["event"] for r in self.reviews], ["APPROVE"])

    def test_no_publication_when_stale(self):
        for key, value in (("GITHUB_EVENT_NAME", "other"), ("HEAD_SHA", "f" * 40),
                           ("GITHUB_RUN_ATTEMPT", "2"), ("REPORT", "")):
            self.assertRaises(ValueError, self.script["publish"], dict(self.env, **{key: value}))
        self.live["head"]["sha"] = "d" * 40
        self.assertRaises(ValueError, self.script["publish"], self.env)
        self.assertFalse(self.reviews)

    def test_comment_only_with_native_finding(self):
        comment = dict(id="a" * 16, path="source.rs", line=3, side="RIGHT", body="Fix the boundary.")
        env = self.encoded(clean="false", comments=[comment], fallback="Fix the boundary in `source.rs:3`.")
        self.script["publish"](env)
        self.assertEqual(self.reviews[0]["event"], "COMMENT")
        inline, = self.reviews[0]["comments"]
        self.assertEqual((inline["path"], inline["line"], inline["side"]), ("source.rs", 3, "RIGHT"))
        self.assertIn("Fix the boundary.", inline["body"])
        with self.assertRaises(ValueError):
            self.script["publish"](self.encoded(comments=[comment]))

    def test_inline_rejection_revalidates_before_fallback(self):
        comment = dict(id="a" * 16, path="source.rs", line=3, side="RIGHT", body="Fix the boundary.")
        env = self.encoded(clean="false", comments=[comment], fallback="Fix the boundary in `source.rs:3`.")
        for stale in (False, True):
            with self.subTest(stale=stale):
                self.reviews.clear()
                self.live["head"]["sha"] = HEAD

                def api(path, data=None):
                    if data and data.get("comments"):
                        if stale:
                            self.live["head"]["sha"] = "c" * 40
                        raise self.script["Unattachable"]()
                    return self.api(path, data)

                self.script["api"] = api
                if stale:
                    self.assertRaises(ValueError, self.script["publish"], env)
                    self.assertEqual(self.reviews, [])
                else:
                    self.script["publish"](env)
                    created, = self.reviews
                    self.assertEqual(created["event"], "COMMENT")
                    self.assertIn("`source.rs:3`", created["body"])
                    self.assertNotIn("comments", created)

    def test_never_approve_draft(self):
        self.live["draft"] = True
        self.script["publish"](self.env)
        self.assertEqual(self.reviews, [])

    def test_required_human_rule(self):
        self.rules.append({"type": "pull_request"})
        self.script["publish"](self.env)
        self.assertEqual(self.reviews, [])

    def test_missing_stale_failed_and_pending_ci(self):
        for override in ({"name": "other"}, {"head_sha": BASE}, {"conclusion": "failure"},
                         {"conclusion": None}, {"run_attempt": 2}):
            self.reviews.clear()
            self.jobs[0] = dict(dict(name=JOBS[0]["name"], head_sha=HEAD, conclusion="success", run_attempt=1), **override)
            self.script["publish"](self.env)
            self.assertEqual(self.reviews, [])


if __name__ == "__main__":
    unittest.main()

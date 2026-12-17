"""Trusted post-CI review. Run only from the trusted base with the pinned engine."""

import base64
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import resource
import sys
import urllib.parse

REPO = "alliecatowo/glassy"
MODEL = "claude-sonnet-5-5"
DIGEST = "6bdd563327972511be76340173825ee94fcf5b2fc6271f631693235a31f45986"
OUTPUT_LIMIT = 768
MAX_PATCH_BYTES = 12000
MAX_FILES = 8


def require(ok):
    if not ok:
        raise ValueError("Review constraint failed")


def verify_engine(root):
    """Check the published Python package manifest before importing any engine code."""
    digest = hashlib.sha256()
    for item in sorted(root.rglob("*")):
        require(not item.is_symlink())
        if item.is_file():
            data = item.read_bytes()
            digest.update(item.relative_to(root).as_posix().encode() + b"\0")
            digest.update(str(len(data)).encode() + b"\0" + data)
    require(digest.hexdigest() == DIGEST)
    sys.path.insert(0, str(root.parent.resolve()))


def unique(pairs):
    obj = dict(pairs)
    require(len(obj) == len(pairs))
    return obj


def call(host, method, path, headers, body=None, limit=65536):
    """Direct TLS requests only. No proxies, redirects, retries or response diagnostics."""
    conn = http.client.HTTPSConnection(host, timeout=30)
    try:
        conn.request(method, path, body=body, headers=headers)
        response = conn.getresponse()
        require(response.status == 200)
        data = response.read(limit + 1)
        require(len(data) <= limit)
        return json.loads(data, object_pairs_hook=unique)
    finally:
        conn.close()


def target(e):
    """Bind run, repository, workflow, base, PR and head before any I/O."""
    require(e["GITHUB_EVENT_NAME"] == "workflow_run" and e["GITHUB_RUN_ATTEMPT"] == "1")
    require(e["GITHUB_REPOSITORY"] == REPO and e["GITHUB_REPOSITORY_ID"] == e["TRUSTED_ID"])
    require(e["GITHUB_REF"] == "refs/heads/main" and e["GITHUB_REF_PROTECTED"] == "true")
    require(e["GITHUB_WORKFLOW_REF"] == REPO + "/.github/workflows/approvabot-pr.yml@refs/heads/main")
    number, head, base = e["PR"], e["HEAD_SHA"], e["BASE_SHA"]
    require(re.fullmatch(r"[1-9][0-9]{0,8}", number))
    require(head != base and all(re.fullmatch(r"[0-9a-f]{40}", s) for s in (base, head)))
    require(e["GITHUB_WORKFLOW_SHA"] == e["GITHUB_SHA"] == base)
    require(re.fullmatch(r"[1-9][0-9]{0,18}", e["CI_RUN"]))
    require(e["READ_TOKEN"] and re.fullmatch(r"[0-9]+", e["TRUSTED_ID"]))
    return int(number), head, base


def exchange(e):
    """Use the same GitHub OIDC exchange as the isolated manual smoke. No key fallback."""
    for key, pattern in (("TRUSTED_ID", r"[0-9]+"), ("BASE_SHA", r"[a-f0-9]{40}"),
                         ("ORG", r"[0-9a-fA-F]{8}(?:-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}"),
                         ("RULE", r"fdrl_[a-zA-Z0-9_-]+"), ("ACCOUNT", r"svac_[a-zA-Z0-9_-]+"),
                         ("WORKSPACE", r"wrkspc_[a-zA-Z0-9_-]+")):
        require(re.fullmatch(pattern, e[key]))
    url = urllib.parse.urlsplit(e["ACTIONS_ID_TOKEN_REQUEST_URL"])
    require(url.scheme == "https" and not url.fragment)
    require(re.fullmatch(r"[a-z0-9.-]+\.actions\.githubusercontent\.com", url.netloc))
    require(url.path.startswith("/") and not url.path.startswith("//"))
    require("audience" not in urllib.parse.parse_qs(url.query, keep_blank_values=True))
    path = url.path + "?" + (url.query + "&" if url.query else "")
    path += urllib.parse.urlencode({"audience": "https://api.anthropic.com"})
    jwt = call(url.netloc, "GET", path, {"Authorization": "Bearer " + e["ACTIONS_ID_TOKEN_REQUEST_TOKEN"]})["value"]
    require(isinstance(jwt, str) and jwt.count(".") == 2)
    request = {"grant_type": "urn:ietf:params:oauth:grant-type:jwt-bearer",
               "assertion": jwt, "federation_rule_id": e["RULE"], "organization_id": e["ORG"],
               "service_account_id": e["ACCOUNT"], "workspace_id": e["WORKSPACE"]}
    grant = call("api.anthropic.com", "POST", "/v1/oauth/token",
                 {"Content-Type": "application/json"}, json.dumps(request).encode())
    require(grant["token_type"].lower() == "bearer")
    require(re.fullmatch(r"sk-ant-oat01-[^\s]+", grant["access_token"]))
    require(type(grant["expires_in"]) is int and 0 < grant["expires_in"] <= 3600)
    require(grant["scope"] in ("workspace:developer", "workspace:inference"))
    return grant["access_token"]


def github(e, number, head, base):
    from claude_review_gate.github_api import GitHubReadOnlyClient

    prefix = "/repos/" + REPO
    compare = f"{prefix}/compare/{base}...{head}"

    def get(request, timeout):
        path = request.selector
        require(request.get_method() == "GET" and path in (f"{prefix}/pulls/{number}", compare))
        data = call("api.github.com", "GET", path, dict(request.header_items()), limit=524288)
        if path == compare:
            require(data["base_commit"]["sha"] == base and data["commits"][-1]["sha"] == head)
            require(data["total_commits"] == len(data["commits"]))
        return 200, json.dumps(data).encode()

    return GitHubReadOnlyClient(e["READ_TOKEN"], opener=get)


def snapshot(client, e, number, head, base):
    from claude_review_gate.policy import context_from_github_event

    data = client.get_pull_request(REPO, number)
    require(data["number"] == number and data["state"] == "open" and data["merged"] is False)
    require(data["base"]["ref"] == "main" and data["base"]["sha"] == base)
    require(data["head"]["sha"] == head and type(data["draft"]) is bool)
    for key in ("head", "base"):
        repo = data[key]["repo"]
        require(repo["full_name"] == REPO and str(repo["id"]) == e["TRUSTED_ID"])
        require(repo["fork"] is False and repo["private"] is False)
    for field in ("changed_files", "additions", "deletions"):
        require(type(data[field]) is int and data[field] >= 0)
    require(0 < data["changed_files"] <= MAX_FILES)
    # Minimize data sent to the reviewer. Ignore title, body, labels and comments.
    return context_from_github_event(
        "workflow_run", REPO, {"pull_request": dict(data, title="", body="")}
    )


def green(e, api):
    head = e["HEAD_SHA"]
    # Any unfamiliar policy or classic branch protection leaves approvals to humans.
    rules = api("/rules/branches/main")
    if sorted({r["type"] for r in rules}) != ['deletion', 'non_fast_forward', 'required_status_checks']:
        return False
    if [r.get("parameters") for r in rules if r["type"] == "pull_request"] != []:
        return False
    expected = {'build / lint / test (ubuntu-latest)': None, 'build / lint / test (macos-latest)': None}
    observed = {}
    for rule in rules:
        if rule["type"] == "required_status_checks":
            for check in rule["parameters"]["required_status_checks"]:
                name, app = check["context"], check.get("integration_id")
                if name in observed and observed[name] != app:
                    return False
                observed[name] = app
    if observed != expected:
        return False
    required = set(expected)
    run = api(f"/actions/runs/{int(e['CI_RUN'])}")
    if (run["workflow_id"] != 299163900 or run["path"] != ".github/workflows/ci.yml"
            or run["event"] != "pull_request" or run["status"] != "completed"
            or run["conclusion"] != "success" or run["head_sha"] != head
            or str(run["id"]) != e["CI_RUN"] or len(run["pull_requests"]) != 1
            or run["head_repository"]["full_name"] != "alliecatowo/glassy"
            or str(run["head_repository"]["id"]) != e["GITHUB_REPOSITORY_ID"]):
        return False
    pair = run["pull_requests"][0]
    if str(pair["number"]) != e["PR"] or pair["head"]["sha"] != head or pair["base"]["sha"] != e["BASE_SHA"]:
        return False
    jobs = api(f"/actions/runs/{int(run['id'])}/jobs?per_page=100")["jobs"]
    scoped = [j for j in jobs if j["name"] in required]
    return (len(scoped) == len(required) and {j["name"] for j in scoped} == required
            and all(j["conclusion"] == "success" and j["head_sha"] == head
                    and j["run_attempt"] == run["run_attempt"] for j in scoped))


def eligible(e):
    """Independently verify the CI run and required checks before acquiring any provider token."""
    def get(path):
        return call("api.github.com", "GET", "/repos/" + REPO + path,
                    {"Authorization": "Bearer " + e["READ_TOKEN"], "User-Agent": "ApprovaBot"},
                    limit=2097152)

    require(green(e, get))
    main = get("/branches/main")
    require(main["protected"] is True and main["commit"]["sha"] == e["BASE_SHA"])
    # A proposed workflow replacement cannot certify itself.
    def workflow_sha(sha):
        return get("/contents/.github/workflows/ci.yml?ref=" + sha)["sha"]

    require(workflow_sha(e["BASE_SHA"]) == workflow_sha(e["HEAD_SHA"]))
    pr, head, base = e["PR"], e["HEAD_SHA"], e["BASE_SHA"]
    reviews = get(f"/pulls/{pr}/reviews?per_page=100")
    require(isinstance(reviews, list) and len(reviews) < 100)
    marker = f"<!-- approvabot:{pr}:{base}:{head} -->"
    return not any(r["user"]["login"] == "github-actions[bot]" and r["commit_id"] == head
                   and (r["body"] or "").startswith(marker) for r in reviews)


def review(e):
    from claude_review_gate.prompts import build_system_prompt, build_user_prompt
    from claude_review_gate.sanitize import redact_secrets
    from claude_review_gate.verdict import parse_and_validate_verdict

    number, head, base = target(e)
    if not eligible(e):
        return None
    client = github(e, number, head, base)
    ctx = snapshot(client, e, number, head, base)
    diff, _, _ = client.get_compare_diff(
        REPO, base, head, max_files=MAX_FILES, max_diff_bytes=MAX_PATCH_BYTES,
        expected_changed_files=ctx.changed_files, expected_additions=ctx.additions,
        expected_deletions=ctx.deletions,
    )
    require(diff and diff.coverage_verified)
    prompt = build_user_prompt(ctx, diff)
    require(redact_secrets(prompt) == prompt and "PRIVATE KEY-----" not in prompt)
    system = build_system_prompt() + (
        '\nAlso include "reviewed_base_sha" matching base_sha. Keep all findings concise.'
    )
    payload = {"model": MODEL, "max_tokens": OUTPUT_LIMIT, "service_tier": "standard_only",
               "thinking": {"type": "between_tools"}, "system": system,
               "messages": [{"role": "user", "content": prompt}]}
    body = json.dumps(payload, separators=(",", ":")).encode()
    require(len(body) <= 24000)
    token = exchange(e)
    require(snapshot(client, e, number, head, base) == ctx)
    reply = call("api.anthropic.com", "POST", "/v1/messages",
                 {"Authorization": "Bearer " + token, "anthropic-version": "2026-10-21",
                  "Content-Type": "application/json"}, body)
    require(reply["type"] == "message" and reply["role"] == "assistant" and reply["model"] == MODEL)
    require(reply["stop_reason"] == "end_turn" and len(reply["content"]) == 1)
    block = reply["content"][0]
    require(block["type"] == "text")
    obj = json.loads(block["text"], object_pairs_hook=unique)
    require(obj["reviewed_head_sha"] == head and obj["reviewed_base_sha"] == base)
    result = parse_and_validate_verdict(
        block["text"], expected_head_sha=head, expected_base_sha=base, repository=REPO,
        pr_number=number, provider="anthropic", model=MODEL, diff_bundle=diff,
    )
    require(result.exact_head_verified and not result.rejected_findings_count)
    require(result.reason_code in ("APPROVED", "BLOCKING_FINDINGS", "CHANGES_REQUESTED"))
    n, m = reply["usage"]["input_tokens"], reply["usage"]["output_tokens"]
    require(type(n) is int and type(m) is int and 0 < n <= 32000 and 0 < m <= OUTPUT_LIMIT)
    require(snapshot(client, e, number, head, base) == ctx)
    return result, n, m


def report(result, n, m):
    """No raw source, provider diagnostics, credentials or GitHub review writes."""
    from claude_review_gate.sanitize import sanitize_markdown_text

    def plain(text):
        return sanitize_markdown_text(text, max_chars=250, single_line=True).replace("`", "'")

    state = "Clean" if result.verdict == "PASS" and not result.findings else "Needs attention"
    lines = [f"## ApprovaBot advisory for PR #{result.pr_number} — {state}",
             f"Head `{result.reviewed_head_sha}` on base `{result.base_sha}`",
             f"{MODEL} · {n} input tokens · {m} output tokens",
             f"Summary · `{plain(result.summary)}`"]
    for f in result.findings:
        lines.append(f"- {f.severity} · `{plain(f.file)}:{f.line} {f.side}` · "
                     f"`{plain(f.title)}` · `{plain(f.recommendation)}`")
    return "\n\n".join(lines) + "\n"


if __name__ == "__main__":
    try:
        resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
        verify_engine(Path("engine/src/claude_review_gate"))
        checked = review(os.environ)
        if checked is None:
            print("Already reviewed this exact pair.")
            sys.exit(0)
        result, inputs, outputs = checked
        summary = report(result, inputs, outputs)
        require(len(summary.encode()) <= 12000)
        Path(os.environ["GITHUB_STEP_SUMMARY"]).write_text(summary, encoding="utf-8")
        # Encode the bounded summary as data for the separate publisher.
        clean = result.verdict == "PASS" and not result.findings and not result.blocking_count
        with Path(os.environ["GITHUB_OUTPUT"]).open("a", encoding="utf-8") as stream:
            print("report=" + base64.b64encode(summary.encode()).decode(), file=stream)
            print(f"pr={result.pr_number}", file=stream)
            print(f"head={result.reviewed_head_sha}", file=stream)
            print(f"base={result.base_sha}", file=stream)
            print(f"clean={'true' if clean else 'false'}", file=stream)
    except Exception:
        sys.exit("No verified report. Check approvals, revisions, diff limits and provider status.")

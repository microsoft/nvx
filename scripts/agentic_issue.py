#!/usr/bin/env python3
"""Select, prepare, and check one manually started agentic issue fix."""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import sys
from collections.abc import Mapping
from pathlib import Path
from typing import TypedDict, cast
from urllib.parse import urlencode

from nvx_tools.common import (
    ScriptError,
    require_array,
    require_object,
    require_success,
    run_capture,
)

ROOT = Path(os.environ.get("GITHUB_WORKSPACE", Path(__file__).resolve().parents[1]))
REPOSITORY = "microsoft/nvx"
WORKFLOW = ".github/workflows/agentic-fix-issue.lock.yml"
BRANCH_PREFIX = "agents/agentic-fix-issue/"
ALLOWED_FILES = ("scripts/nvx_tools/", "nvx/src/", "nvx/tests/", "doc/")
CONTEXT = Path("/tmp/gh-aw/agent/nvx-issue.json")
TRIAL_REF_PREFIX = "refs/heads/agentic-test/"
TRIAL_TOOLS = Path("/tmp/gh-aw/agent/nvx-issue-tools")
DUPLICATE_SEARCH_LIMIT = 100


class DuplicateReview(TypedDict):
    query: str
    matches: list[dict[str, object]]


def duplicate_review(root: Path, issue: Mapping[str, object]) -> DuplicateReview:
    title = issue.get("title")
    if not isinstance(title, str) or not title.strip():
        raise ScriptError("duplicate review requires an issue title")
    terms = list(dict.fromkeys(re.findall(r"[A-Za-z0-9_-]{4,}", title)))[:8]
    if not terms:
        raise ScriptError("issue title has no usable duplicate-search terms")
    query = f"repo:{REPOSITORY} in:title " + " OR ".join(f'"{term}"' for term in terms)
    endpoint = "search/issues?" + urlencode(
        {"q": query, "per_page": DUPLICATE_SEARCH_LIMIT}
    )
    response = require_object(
        json.loads(command(root, "gh", "api", endpoint)), "duplicate search"
    )
    total = response.get("total_count")
    items = require_array(response.get("items"), "duplicate search items")
    if (
        response.get("incomplete_results") is not False
        or not isinstance(total, int)
        or isinstance(total, bool)
        or total < 0
        or total > DUPLICATE_SEARCH_LIMIT
        or len(items) != total
    ):
        raise ScriptError("duplicate search is incomplete or exceeds the review limit")
    matches: list[dict[str, object]] = []
    for item in items:
        match = require_object(item, "duplicate search item")
        if match.get("number") == issue.get("number"):
            continue
        matches.append(
            {
                key: match.get(key)
                for key in (
                    "number",
                    "title",
                    "body",
                    "state",
                    "html_url",
                    "pull_request",
                )
            }
        )
    return {"query": query, "matches": matches}


def workflow_mode(environment: Mapping[str, str]) -> bool:
    ref = environment.get("GITHUB_REF", "")
    return (
        environment.get("NVX_AGENTIC_WORKFLOW") == "issue-to-pr"
        and environment.get("GITHUB_ACTIONS") == "true"
        and environment.get("GITHUB_REPOSITORY") == REPOSITORY
        and environment.get("GITHUB_EVENT_NAME") == "workflow_dispatch"
        and (ref == "refs/heads/dev" or is_trial_ref(ref))
        and environment.get("GITHUB_WORKFLOW_REF") == f"{REPOSITORY}/{WORKFLOW}@{ref}"
        and environment.get("NVX_COPILOT_SETUP") == "complete"
    )


def is_trial_ref(ref: str) -> bool:
    return ref.startswith(TRIAL_REF_PREFIX) and len(ref) > len(TRIAL_REF_PREFIX)


def issue_number(value: str) -> int:
    if re.fullmatch(r"[1-9][0-9]*", value) is None:
        raise ScriptError("issue must be a positive issue number")
    return int(value)


def require_workflow(environment: Mapping[str, str]) -> int | None:
    if not workflow_mode(environment):
        raise ScriptError(
            "issue-to-PR mode requires the declared manual issue-fix workflow"
        )
    number = environment.get("NVX_AGENTIC_ISSUE", "")
    if is_trial_ref(environment.get("GITHUB_REF", "")) and not number:
        raise ScriptError("branch trials require an explicit issue number")
    return issue_number(number) if number else None


def command(root: Path, *args: str) -> str:
    result = run_capture(args, cwd=root)
    require_success(result, args[0])
    return result.stdout.decode("utf-8").strip()


def api(root: Path, endpoint: str) -> object:
    return json.loads(command(root, "gh", "api", f"repos/{REPOSITORY}/{endpoint}"))


def pages(root: Path, endpoint: str) -> list[object]:
    result: object = json.loads(
        command(
            root,
            "gh",
            "api",
            "--paginate",
            "--slurp",
            f"repos/{REPOSITORY}/{endpoint}",
        )
    )
    if not isinstance(result, list):
        raise ScriptError("GitHub pagination did not return pages")
    flattened: list[object] = []
    for page in cast(list[object], result):
        if not isinstance(page, list):
            raise ScriptError("GitHub pagination did not return lists")
        flattened.extend(cast(list[object], page))
    return flattened


def eligible_issue(value: object, number: int) -> dict[str, object]:
    issue = require_object(value, "issue")
    if issue.get("number") != number or "pull_request" in issue:
        raise ScriptError("the selected item must be an issue, not a pull request")
    if issue.get("state") != "open":
        raise ScriptError("the selected issue is not open")
    issue_type = require_object(issue.get("type"), "issue type")
    if issue_type.get("name") not in {"Task", "Bug"}:
        raise ScriptError("the selected issue must have type Task or Bug")
    if not isinstance(issue.get("body"), (str, type(None))):
        raise ScriptError("issue body is not text")
    return issue


def check_patch(
    root: Path, base: str = "origin/dev", revision: str | None = None
) -> None:
    comparison = (base,) if revision is None else (base, revision)
    paths = command(root, "git", "diff", "--name-only", "--no-renames", *comparison)
    untracked = command(root, "git", "ls-files", "--others", "--exclude-standard")
    for name in (*paths.splitlines(), *untracked.splitlines()):
        if not (
            name.startswith(ALLOWED_FILES)
            or re.fullmatch(r"scripts/test_[^/]+\.py", name)
        ):
            raise ScriptError(f"change outside the issue-fix allowlist: {name}")
    if command(root, "git", "diff", "--name-only", "--diff-filter=D", *comparison):
        raise ScriptError("file deletions require a maintainer handoff")


def write_context(value: Mapping[str, object]) -> None:
    CONTEXT.parent.mkdir(parents=True, exist_ok=True)
    CONTEXT.write_text(json.dumps(dict(value), indent=2) + "\n", encoding="utf-8")


def has_linked_pr(root: Path, number: int) -> bool:
    for item in pages(root, f"issues/{number}/timeline?per_page=100"):
        event = require_object(item, "timeline event")
        if event.get("event") == "cross-referenced":
            source = require_object(event.get("source"), "cross-reference")
            linked = require_object(source.get("issue"), "linked issue")
            if "pull_request" in linked:
                return True
        elif event.get("event") == "connected":
            node_id = event.get("node_id")
            if not isinstance(node_id, str) or not node_id:
                raise ScriptError("connected event has no node ID")
            query = """
                query($id: ID!) {
                  node(id: $id) {
                    ... on ConnectedEvent {
                      source { __typename }
                      subject { __typename }
                    }
                  }
                }
            """
            response = require_object(
                json.loads(
                    command(
                        root,
                        "gh",
                        "api",
                        "graphql",
                        "-f",
                        f"query={query}",
                        "-f",
                        f"id={node_id}",
                    )
                ),
                "connected event response",
            )
            data = require_object(response.get("data"), "connected event data")
            node = require_object(data.get("node"), "connected event")
            for name in ("source", "subject"):
                linked = require_object(node.get(name), "connected item")
                if linked.get("__typename") == "PullRequest":
                    return True
    return False


def candidates(root: Path) -> list[dict[str, object]]:
    preserved: dict[int, list[dict[str, object]]] = {}
    for item in pages(root, f"git/matching-refs/heads/{BRANCH_PREFIX}?per_page=100"):
        ref = require_object(item, "branch").get("ref")
        if not isinstance(ref, str):
            raise ScriptError("invalid preserved branch reference")
        match = re.fullmatch(
            rf"refs/heads/{re.escape(BRANCH_PREFIX)}issue-([1-9][0-9]*)-[0-9]+-[0-9]+",
            ref,
        )
        if match:
            preserved.setdefault(int(match[1]), []).append(
                require_object(item, "branch")
            )
    result: list[dict[str, object]] = []
    for item in pages(
        root, "issues?state=open&sort=created&direction=asc&per_page=100"
    ):
        issue = require_object(item, "issue")
        if "pull_request" in issue or issue.get("state") != "open":
            continue
        kind = issue.get("type")
        if kind is None or require_object(kind, "issue type").get("name") not in {
            "Task",
            "Bug",
        }:
            continue
        number = issue.get("number")
        if not isinstance(number, int) or isinstance(number, bool) or number <= 0:
            raise ScriptError("invalid candidate issue number")
        if has_linked_pr(root, number):
            continue
        refs = preserved.get(number, [])
        commit: object = None
        if len(refs) == 1:
            tip = require_object(refs[0].get("object"), "branch object").get("sha")
            if not isinstance(tip, str) or re.fullmatch(r"[0-9a-f]{40}", tip) is None:
                raise ScriptError("invalid preserved branch revision")
            commit = api(root, f"commits/{tip}")
        result.append(
            {
                **eligible_issue(issue, number),
                "branches": refs,
                "commit": commit,
                "duplicate_review": duplicate_review(root, issue),
            }
        )
    return sorted(result, key=lambda issue: not issue["branches"])


def prepare_trial(root: Path, environment: Mapping[str, str]) -> None:
    require_workflow(environment)
    if not is_trial_ref(environment.get("GITHUB_REF", "")):
        raise ScriptError("branch trial preparation requires the allowed trial branch")
    if command(root, "git", "remote", "get-url", "origin") not in {
        f"https://github.com/{REPOSITORY}",
        f"https://github.com/{REPOSITORY}.git",
    }:
        raise ScriptError("unexpected origin")
    if command(root, "git", "status", "--porcelain"):
        raise ScriptError("branch trial preparation requires a clean checkout")
    if command(root, "git", "rev-parse", "HEAD") != environment.get("GITHUB_SHA"):
        raise ScriptError(
            "branch trial checkout does not match the dispatched revision"
        )
    if command(root, "git", "rev-parse", "HEAD:openvmm") != command(
        root, "git", "rev-parse", "origin/dev:openvmm"
    ):
        raise ScriptError("branch trials require the same OpenVMM pin as dev")
    shutil.copytree(
        root / "scripts",
        TRIAL_TOOLS / "scripts",
        ignore=shutil.ignore_patterns("__pycache__", "*.pyc"),
    )
    command(root, "git", "switch", "--detach", "origin/dev")
    prepare(root, environment)


def prepare(
    root: Path, environment: Mapping[str, str], selected: int | None = None
) -> None:
    requested = require_workflow(environment)
    candidate: dict[str, object] | None = None
    if selected is not None:
        issue_number(str(selected))
        if requested is not None and selected != requested:
            raise ScriptError("cannot replace the explicitly selected issue")
        if requested is None:
            context = require_object(
                json.loads(CONTEXT.read_text(encoding="utf-8")), "context"
            )
            choices = context.get("candidates")
            if not isinstance(choices, list):
                raise ScriptError("select only an issue from the prepared candidates")
            for item in cast(list[object], choices):
                choice = require_object(item, "candidate")
                if choice.get("number") == selected:
                    candidate = choice
                    break
            if candidate is None:
                raise ScriptError("select only an issue from the prepared candidates")
    number = requested if selected is None else selected
    if command(root, "git", "remote", "get-url", "origin") not in {
        f"https://github.com/{REPOSITORY}",
        f"https://github.com/{REPOSITORY}.git",
    }:
        raise ScriptError("unexpected origin")
    if command(root, "git", "status", "--porcelain"):
        raise ScriptError("issue preparation requires a clean checkout")
    base = command(root, "git", "rev-parse", "origin/dev")
    if command(root, "git", "rev-parse", "HEAD") != base:
        raise ScriptError("dev advanced after dispatch; start a fresh run")
    if number is None:
        choices = candidates(root)
        write_context({"candidates": choices})
        print(
            f"NVX-ISSUE-CANDIDATES: {len(choices)} open Task/Bug candidates; "
            "context prepared without printing their contents"
        )
        return
    issue = eligible_issue(
        candidate if candidate is not None else api(root, f"issues/{number}"), number
    )
    if candidate is None and has_linked_pr(root, number):
        raise ScriptError(
            "a pull request already references this issue; hand off without duplicating it"
        )
    review = (
        require_object(candidate.get("duplicate_review"), "prepared duplicate review")
        if candidate is not None
        else duplicate_review(root, issue)
    )
    prefix = f"{BRANCH_PREFIX}issue-{number}-"
    branch_data = (
        candidate.get("branches")
        if candidate is not None
        else pages(root, f"git/matching-refs/heads/{prefix}?per_page=100")
    )
    if not isinstance(branch_data, list):
        raise ScriptError("prepared branches must be a list")
    refs = [require_object(item, "branch") for item in cast(list[object], branch_data)]
    if len(refs) > 1:
        raise ScriptError("multiple preserved branches need maintainer selection")
    command(root, "git", "switch", "--detach", base)
    resumed: str | None = None
    if refs:
        ref = refs[0].get("ref")
        if not isinstance(ref, str) or not ref.startswith(f"refs/heads/{prefix}"):
            raise ScriptError("unexpected preserved branch")
        tip = require_object(refs[0].get("object"), "branch object").get("sha")
        if not isinstance(tip, str) or re.fullmatch(r"[0-9a-f]{40}", tip) is None:
            raise ScriptError("invalid preserved branch revision")
        commit = require_object(
            candidate.get("commit")
            if candidate is not None
            else api(root, f"commits/{tip}"),
            "preserved commit",
        )
        author = require_object(commit.get("author"), "preserved commit author")
        details = require_object(commit.get("commit"), "preserved commit details")
        verification = require_object(
            details.get("verification"), "commit verification"
        )
        message = details.get("message")
        if (
            author.get("login") != "github-actions[bot]"
            or verification.get("verified") is not True
            or not isinstance(message, str)
            or f"Agentic-Issue: {number}\n" not in message + "\n"
            or "Agentic-Workflow: agentic-fix-issue\n" not in message + "\n"
        ):
            raise ScriptError("preserved branch ownership is not verified; hand off")
        command(root, "git", "fetch", "--no-tags", "origin", tip)
        command(root, "git", "merge", "--ff-only", tip)
        check_patch(root)
        resumed = ref
    run = environment.get("GITHUB_RUN_ID", "")
    attempt = environment.get("GITHUB_RUN_ATTEMPT", "")
    if not run.isdecimal() or not attempt.isdecimal():
        raise ScriptError("missing run identity")
    branch = f"{prefix}{run}-{attempt}"
    command(root, "git", "switch", "-c", branch)
    command(root, "git", "config", "user.name", "github-actions[bot]")
    command(
        root,
        "git",
        "config",
        "user.email",
        "41898282+github-actions[bot]@users.noreply.github.com",
    )
    write_context(
        {
            "number": number,
            "type": require_object(issue["type"], "issue type")["name"],
            "title": issue.get("title"),
            "body": issue.get("body") or "",
            "base": base,
            "branch": branch,
            "resumed": resumed,
            "duplicate_review": review,
            "run_url": f"https://github.com/{REPOSITORY}/actions/runs/{run}",
        }
    )
    print(
        f"NVX-ISSUE-PREFLIGHT-OK: issue {number}; context prepared without printing its contents"
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "operation", choices=("guard", "prepare", "prepare-trial", "check")
    )
    parser.add_argument("--issue", help="prepare a candidate chosen by the agent")
    args = parser.parse_args()
    if args.issue is not None and args.operation != "prepare":
        parser.error("--issue is only valid with prepare")
    try:
        require_workflow(os.environ)
        if args.operation == "prepare-trial":
            prepare_trial(ROOT, os.environ)
        elif args.operation == "prepare":
            prepare(
                ROOT,
                os.environ,
                issue_number(args.issue) if args.issue is not None else None,
            )
        elif args.operation == "check":
            check_patch(ROOT)
    except (OSError, ValueError, ScriptError) as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

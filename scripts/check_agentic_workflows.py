#!/usr/bin/env python3
"""Compile agentic workflows with the pinned gh-aw and check generated files."""

from __future__ import annotations

import json
import re
import shutil
import sys
import tempfile
from pathlib import Path
from typing import TypedDict, cast

import yaml
from nvx_tools.common import ScriptError, require_success, run_capture, run_checked

ROOT = Path(__file__).resolve().parents[1]
WORKFLOWS = Path(".github/workflows")
ACTION_LOCK = Path(".github/aw/actions-lock.json")
COMPILE = (
    "gh",
    "aw",
    "compile",
    "--strict",
    "--no-check-update",
    "--no-logo",
    "--action-mode",
    "action",
    "--schedule-seed",
    "microsoft/nvx",
    "--dir",
    ".github/workflows",
    "--purge",
)
SHARED_OUTPUTS: dict[str, dict[str, tuple[str, ...]]] = {
    "issues.md": {"create_issue": ("labels", "allowed_labels")},
    "assignment.md": {"assign_to_user": ("allowed", "required_labels")},
    "pull-requests.md": {"create_pull_request": ("allowed_files",)},
}
PR_RESTRICTIONS: dict[str, object] = {
    "protected_files_policy": "blocked",
    "max_patch_size": 128,
    "max_patch_files": 20,
    "max": 1,
    "draft": False,
    "auto_merge": False,
    "signed_commits": True,
    "fallback_as_issue": False,
    "base_branch": "dev",
    "allowed_base_branches": ["dev"],
    "stacked": False,
    "auto_close_issue": False,
}


class ImportReference(TypedDict, total=False):
    uses: str
    path: str


class ImportDefinition(TypedDict, total=False):
    imports: list[str | ImportReference]


class CompiledStep(TypedDict, total=False):
    env: dict[str, str]


class CompiledJob(TypedDict, total=False):
    steps: list[CompiledStep]
    permissions: dict[str, str]
    environment: object


class CompiledWorkflow(TypedDict):
    jobs: dict[str, CompiledJob]
    permissions: dict[str, str]


def mapping(value: object, location: str) -> dict[str, object]:
    if not isinstance(value, dict):
        raise ScriptError(f"{location}: expected an object")
    return cast(dict[str, object], value)


def frontmatter(source: str) -> str:
    lines = source.splitlines(keepends=True)
    if not lines or lines[0].strip() != "---":
        return ""
    for index, line in enumerate(lines[1:], 1):
        if line.strip() == "---":
            return "".join(lines[1:index])
    raise ScriptError("unterminated agentic workflow frontmatter")


def shared_outputs(root: Path, source: Path, seen: set[Path] | None = None) -> set[str]:
    """Find policy imports; let the native compiler resolve their input values."""
    if seen is None:
        seen = set()
    source = source.resolve()
    if source in seen:
        return set()
    seen.add(source)
    shared = (root / WORKFLOWS / "shared").resolve()
    outputs: set[str] = (
        set(SHARED_OUTPUTS.get(source.name, {})) if source.parent == shared else set()
    )
    definition: ImportDefinition = (
        yaml.safe_load(frontmatter(source.read_text(encoding="utf-8"))) or {}
    )
    for imported in definition.get("imports", []):
        name = (
            imported
            if isinstance(imported, str)
            else imported.get("uses", imported.get("path"))
        )
        if not isinstance(name, str):
            raise ScriptError(f"{source}: unsupported import path")
        if name.startswith(".github/"):
            path = root / name
        elif name.startswith("shared/"):
            path = root / WORKFLOWS / name
        else:
            path = source.parent / name
        # Remote imports are compiled by gh-aw; local shared policies are checked here.
        if path.is_file():
            outputs.update(shared_outputs(root, path, seen))
    return outputs


def output_configs(
    workflow: CompiledWorkflow, location: Path
) -> list[dict[str, object]]:
    configs: list[dict[str, object]] = []
    for job in workflow.get("jobs", {}).values():
        for step in job.get("steps", []):
            for key, value in step.get("env", {}).items():
                if key in {
                    "GH_AW_SAFE_OUTPUTS_CONFIG",
                    "GH_AW_SAFE_OUTPUTS_HANDLER_CONFIG",
                }:
                    try:
                        config: object = json.loads(value)
                    except (TypeError, ValueError) as error:
                        raise ScriptError(
                            f"{location}: invalid {key}: {error}"
                        ) from error
                    configs.append(mapping(config, f"{location}: {key}"))
    return configs


def check_output_scopes(
    root: Path, source: Path
) -> tuple[CompiledWorkflow, list[dict[str, object]]]:
    lock = source.with_suffix(".lock.yml")
    workflow: CompiledWorkflow = yaml.safe_load(lock.read_text(encoding="utf-8"))
    configs = output_configs(workflow, lock)
    expected = shared_outputs(root, source)
    found: set[str] = set()
    scopes = {
        output: fields
        for policy in SHARED_OUTPUTS.values()
        for output, fields in policy.items()
    }
    for config in configs:
        for output, fields in scopes.items():
            if output not in config:
                continue
            found.add(output)
            # The staged smoke preview intentionally has no issue-label scope.
            if output == "create_issue" and output not in expected:
                continue
            handler = mapping(config[output], f"{source}: {output}")
            if output == "create_pull_request" and (
                any(handler.get(key) != value for key, value in PR_RESTRICTIONS.items())
                or handler.get("excluded_files")
                or handler.get("exclude_lock_yml")
            ):
                raise ScriptError(
                    f"{source}: compiled pull-request restrictions changed"
                )
            for field in fields:
                values = handler.get(field)
                if (
                    not isinstance(values, list)
                    or not values
                    or any(
                        not isinstance(value, str) or not value.strip()
                        for value in cast(list[object], values)
                    )
                ):
                    raise ScriptError(
                        f"{source}: {output}.{field} requires a nonempty string list"
                    )
                if output == "create_pull_request":
                    for pattern in cast(list[str], values):
                        root_path = pattern.split("/", 1)[0]
                        if (
                            re.fullmatch(r"[A-Za-z0-9_.-]+", root_path) is None
                            or root_path in {".", "..", "openvmm", "data"}
                            or ".." in pattern.split("/")
                            or "\\" in pattern
                        ):
                            raise ScriptError(
                                f"{source}: PR allowlist must not match OpenVMM or data"
                            )
    if missing := expected - found:
        raise ScriptError(
            f"{source}: compiled shared outputs missing: {sorted(missing)}"
        )
    return workflow, configs


def check_shared_consumer(root: Path) -> None:
    source = root / WORKFLOWS / "nvx-shared-validation.md"
    if source.exists() or source.with_suffix(".lock.yml").exists():
        raise ScriptError(f"{source}: reserved for compile-only shared validation")
    definition = {
        "name": "Shared configuration validation",
        "on": {"workflow_dispatch": None, "admission": False},
        "if": "github.repository == 'microsoft/nvx' && github.ref == 'refs/heads/dev'",
        "permissions": {"contents": "read", "copilot-requests": "write"},
        "engine": "copilot",
        "timeout-minutes": 10,
        "max-turns": 5,
        "max-ai-credits": 1,
        "concurrency": {
            "group": "nvx-shared-validation",
            "cancel-in-progress": False,
            "job-discriminator": "${{ github.run_id }}",
        },
        "network": {},
        "tools": {"github": False},
        "imports": [
            "shared/environment.md",
            "shared/maintenance.md",
            {"uses": "shared/issues.md", "with": {"labels": ["code-quality"]}},
            {
                "uses": "shared/assignment.md",
                "with": {"labels": ["code-quality"], "users": ["example-maintainer"]},
            },
            {
                "uses": "shared/pull-requests.md",
                "with": {"allowed-files": ["nvx/src/**"]},
            },
        ],
    }
    source.write_text(
        "---\n"
        + yaml.safe_dump(definition, sort_keys=False)
        + "---\nCompile-only validation. Do not execute this workflow.\n",
        encoding="utf-8",
    )
    run_checked((*COMPILE[:-1], "nvx-shared-validation"), cwd=root)
    workflow, configs = check_output_scopes(root, source)
    expected = {
        "create_issue": {
            "labels": ["code-quality"],
            "allowed_labels": ["code-quality"],
            "max": 1,
            "deduplicate_by_title": True,
        },
        "assign_to_user": {
            "allowed": ["example-maintainer"],
            "required_labels": ["code-quality"],
            "max": 1,
        },
        "create_pull_request": {
            **PR_RESTRICTIONS,
            "allowed_files": ["nvx/src/**"],
        },
    }
    for output, restrictions in expected.items():
        handlers = [
            mapping(config[output], f"{source}: {output}")
            for config in configs
            if output in config
        ]
        if not handlers or any(
            handler.get(key) != value
            for handler in handlers
            for key, value in restrictions.items()
        ):
            raise ScriptError(f"{source}: compiled {output} restrictions changed")
    jobs = workflow["jobs"]
    if jobs["agent"].get("permissions") != definition["permissions"]:
        raise ScriptError(f"{source}: AI job permissions changed")
    allowed_writes = {
        "activation": {"id-token", "issues"},
        "conclusion": {"id-token", "contents", "issues", "pull-requests"},
        "safe_outputs": {"contents", "issues", "pull-requests"},
        "agent": {"copilot-requests"},
        "detection": {"copilot-requests"},
    }
    for name, job in jobs.items():
        permissions = job.get("permissions", {})
        if "environment" in job or any(
            permission not in allowed_writes.get(name, set())
            for permission, level in permissions.items()
            if level == "write"
        ):
            raise ScriptError(
                f"{source}: unexpected permissions or environment in {name}"
            )
    if workflow.get("permissions") != {} or any(
        "set_issue_type" in config for config in configs
    ):
        raise ScriptError(f"{source}: unexpected workflow permissions or issue typing")
    print(
        "shared imports compile with expected output restrictions and job permissions"
    )


def pinned_version(root: Path) -> str:
    manifest = root / "scripts/setup/tool-versions.conf"
    match = re.search(
        r"^gh_aw\.version=([0-9]+\.[0-9]+\.[0-9]+)$",
        manifest.read_text(encoding="utf-8"),
        re.MULTILINE,
    )
    if match is None:
        raise ScriptError(f"{manifest}: missing or malformed gh_aw.version")
    return match[1]


def generated_files(root: Path) -> dict[Path, str]:
    paths = [*sorted((root / WORKFLOWS).glob("*.lock.yml"))]
    for name in (
        "agentics-maintenance.yml",
        "agentic_commands.yml",
        "agentic_slash_commands.yml",
        "agentic-workqueue.yml",
    ):
        path = root / WORKFLOWS / name
        if path.exists():
            paths.append(path)
    if (root / ACTION_LOCK).exists():
        paths.append(root / ACTION_LOCK)
    return {path.relative_to(root): path.read_text(encoding="utf-8") for path in paths}


def check(root: Path) -> None:
    version = pinned_version(root)
    result = run_capture(["gh", "aw", "version"], cwd=root)
    require_success(result, "gh aw version")
    if result.stdout.decode("utf-8").strip() != f"gh aw version v{version}":
        raise ScriptError(
            f"gh-aw must match gh_aw.version; install with "
            f"gh extension install github/gh-aw --pin v{version}"
        )

    before = generated_files(root)
    if not any((root / WORKFLOWS).glob("*.md")):
        if before:
            raise ScriptError("generated agentic files exist without workflow sources")
        print("gh-aw version matches the pin; no agentic workflow sources to compile")
        return

    # Compile a snapshot of the working files, including untracked sources, so
    # checking freshness never overwrites a contributor's generated files.
    inventory = run_capture(
        ["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard"],
        cwd=root,
    )
    require_success(inventory, "list agentic compilation inputs")
    with tempfile.TemporaryDirectory(prefix="nvx-gh-aw-") as directory:
        checkout = Path(directory)
        for name in inventory.stdout.decode("utf-8").split("\0"):
            if not name or not (root / name).is_file():
                continue
            destination = checkout / name
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(root / name, destination)
        run_checked(["git", "init", "--quiet"], cwd=checkout)
        run_checked(
            ["git", "remote", "add", "origin", "https://github.com/microsoft/nvx"],
            cwd=checkout,
        )
        run_checked(COMPILE, cwd=checkout)
        for source in sorted((checkout / WORKFLOWS).glob("*.md")):
            check_output_scopes(checkout, source)
        after = generated_files(checkout)
        check_shared_consumer(checkout)

    changed = sorted(
        str(path)
        for path in before.keys() | after.keys()
        if before.get(path) != after.get(path)
    )
    if changed:
        raise ScriptError(
            "agentic generated files differ from a fresh compilation:\n"
            + "\n".join(f"  {path}" for path in changed)
            + "\nRegenerate with: "
            + " ".join(COMPILE)
        )
    print("agentic workflow compilation and generated files are up to date")


def main() -> int:
    try:
        check(ROOT)
    except (OSError, ScriptError, yaml.YAMLError) as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

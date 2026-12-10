#!/usr/bin/env python3
"""Compile agentic workflows with the pinned gh-aw and check generated files."""

from __future__ import annotations

import re
import shutil
import sys
import tempfile
from pathlib import Path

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
        after = generated_files(checkout)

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
    except (OSError, ScriptError) as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

#!/usr/bin/env python3
"""Restore and diagnose an agentic issue candidate on a separate validation runner."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import subprocess
import sys
from pathlib import Path

from agentic_issue import ROOT, check_patch, command, require_workflow
from nvx_tools.common import ScriptError, require_object

MAX_BUNDLE_BYTES = 64 * 1024 * 1024
OBJECT_PACK_MAGIC = b"GH-AW-OBJECT-PACK 1\n"
SNAPSHOT_TEST = (
    "scripts.test_microvm_public_snapshot.PublicSnapshotTests."
    "test_snapshot_probe_reports_each_field_once_in_a_linux_shell"
)


def restore_candidate(root: Path, artifacts: Path) -> tuple[str, str]:
    if command(root, "git", "status", "--porcelain"):
        raise ScriptError("candidate validation requires a clean checkout")
    bundles = list(artifacts.glob("aw-*.bundle"))
    if len(bundles) != 1:
        raise ScriptError("candidate validation requires exactly one native bundle")
    bundle = bundles[0]
    if (
        bundle.is_symlink()
        or not bundle.is_file()
        or bundle.stat().st_size > MAX_BUNDLE_BYTES
    ):
        raise ScriptError(
            "candidate bundle is not a regular file within the size limit"
        )
    payload = bundle.read_bytes()
    if payload.startswith(OBJECT_PACK_MAGIC):
        header, separator, pack = payload[len(OBJECT_PACK_MAGIC) :].partition(b"\n")
        if not separator or len(header) > 16384:
            raise ScriptError("invalid native object-pack header")
        metadata = require_object(json.loads(header), "native object-pack metadata")
        tip = metadata.get("tip")
        preview = bundle.with_suffix(".patch")
        if (
            metadata.get("objectFormat")
            != command(root, "git", "rev-parse", "--show-object-format")
            or not isinstance(tip, str)
            or re.fullmatch(r"[0-9a-f]{40}", tip) is None
            or hashlib.sha256(pack).hexdigest() != metadata.get("packHash")
            or preview.is_symlink()
            or not preview.is_file()
            or preview.stat().st_size > MAX_BUNDLE_BYTES
            or hashlib.sha256(preview.read_bytes()).hexdigest()
            != metadata.get("previewHash")
        ):
            raise ScriptError("native object-pack identity or content hash mismatch")
        subprocess.run(
            [
                "git",
                "index-pack",
                "--stdin",
                "--fsck-objects",
                f"--max-input-size={MAX_BUNDLE_BYTES}",
            ],
            cwd=root,
            input=pack,
            timeout=60,
            check=True,
        )
    else:
        command(root, "git", "bundle", "verify", str(bundle))
        heads = command(root, "git", "bundle", "list-heads", str(bundle)).splitlines()
        if len(heads) != 1:
            raise ScriptError("native bundle must identify exactly one candidate")
        match = re.fullmatch(
            r"([0-9a-f]{40}) refs/heads/(agents/agentic-fix-issue/issue-[1-9][0-9]*-[0-9]+-[0-9]+)",
            heads[0],
        )
        if match is None:
            raise ScriptError("native bundle has an unexpected issue branch")
        tip = match[1]
        command(root, "git", "bundle", "unbundle", str(bundle))
    command(root, "git", "fsck", "--strict", "--no-reflogs", tip)
    base = command(root, "git", "merge-base", "origin/dev", tip)
    if not command(root, "git", "diff", "--name-only", base, tip):
        raise ScriptError("candidate contains no changes")
    check_patch(root, base, tip)
    if command(root, "git", "ls-tree", "HEAD", "--", "openvmm") != command(
        root, "git", "ls-tree", base, "--", "openvmm"
    ):
        raise ScriptError(
            "candidate base and prepared tools have different OpenVMM pins"
        )
    command(
        root, "git", "-c", f"core.hooksPath={os.devnull}", "checkout", "--detach", tip
    )
    print(f"Candidate: {tip}\nBase: {base}")
    print(f"Native bundle SHA-256: {hashlib.sha256(payload).hexdigest()}")
    return base, tip


def diagnose(root: Path, logs: Path) -> None:
    output = (logs / "local-gates.log").read_text(encoding="utf-8", errors="replace")
    tests = list(
        dict.fromkeys(
            re.findall(r"^ERROR: .*?\((scripts\.[A-Za-z0-9_.]+)\)", output, re.M)
        )
    )
    commands: list[tuple[str, list[str]]] = []
    if SNAPSHOT_TEST in tests:
        commands.append(
            (
                "snapshot-probe-trace.log",
                [
                    sys.executable,
                    "-c",
                    "import subprocess, sys; sys.path.insert(0, 'scripts'); "
                    "from nvx_tools.microvm_tests import snapshot_probe_script; "
                    "subprocess.run(['sh', '-x', '-c', snapshot_probe_script('host')], "
                    "timeout=30, check=True)",
                ],
            )
        )
    if tests:
        commands.append(
            (
                "subprocess-errors.log",
                [
                    sys.executable,
                    str(Path(__file__).with_name("unittest_diagnostics.py")),
                    *tests,
                    "-v",
                ],
            )
        )
    failed: list[str] = []
    for name, args in commands:
        with (logs / name).open("w", encoding="utf-8") as stream:
            result = subprocess.run(
                args, cwd=root, stdout=stream, stderr=subprocess.STDOUT, check=False
            )
        print(f"Diagnostic {name}: exit {result.returncode}")
        if result.returncode:
            failed.append(name)
    if failed:
        raise ScriptError("diagnostics failed; retained output in " + ", ".join(failed))


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="operation", required=True)
    subparsers.add_parser("restore").add_argument(
        "--artifacts", type=Path, required=True
    )
    subparsers.add_parser("diagnose").add_argument("--logs", type=Path, required=True)
    args = parser.parse_args()
    try:
        require_workflow(os.environ)
        if args.operation == "restore":
            base, tip = restore_candidate(ROOT, args.artifacts)
            with Path(os.environ["GITHUB_OUTPUT"]).open(
                "a", encoding="utf-8"
            ) as stream:
                stream.write(f"base={base}\ntip={tip}\n")
        else:
            diagnose(ROOT, args.logs)
    except (OSError, ValueError, ScriptError, subprocess.SubprocessError) as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())

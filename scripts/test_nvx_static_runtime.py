#!/usr/bin/env python3
# pyright: reportPrivateUsage=false

import contextlib
import io
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).parent))
import nvx  # noqa: E402
from nvx_tools import ci, common, static_runtime  # noqa: E402
from nvx_tools.build_constants import BuildConstants  # noqa: E402
from nvx_tools_testing import elf_file  # noqa: E402


class StaticRuntimeTests(unittest.TestCase):
    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory(prefix="nvx-static-runtime-")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.binary, self.build = self.root / "openvmm", self.root / "build"
        self.commit, self.revision = "d" * 40, "a" * 40
        for name, data in {
            "openvmm": elf_file(),
            "build/vmlinux": b"kernel",
            "build/vmlinux.config": b"CONFIG_TEST=y\n",
            "build/initramfs.cpio.gz": b"initramfs",
            "kernel/COPYING-LINUX": b"GPL-2.0-only\n",
            "VERSION": b"fixture\n",
        }.items():
            path = self.root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
        self.provenance: dict[str, object] = {
            "format": 1,
            "source_revision": self.revision,
            "source_clean": True,
            "executable_sha256": common.sha256_file(self.binary),
        }
        self._write("openvmm.provenance.json", self.provenance)
        self.helpers = {
            "nvx-snapshot": {"source_sha256": "b" * 64, "binary_sha256": "c" * 64}
        }
        self._write("initramfs.cpio.gz.packages.json", {"helpers": self.helpers})
        self.environment = {
            "GITHUB_ACTIONS": "true",
            "GITHUB_SHA": self.commit,
            "GITHUB_REPOSITORY": "microsoft/nvx",
            "GITHUB_EVENT_NAME": "push",
            "GITHUB_REF": "refs/heads/dev",
            "NVX_DEFAULT_BRANCH": "dev",
            "GITHUB_RUN_ID": "123",
            "GITHUB_RUN_ATTEMPT": "1",
        }
        self.results: dict[str, str] = dict.fromkeys(
            ci.OPTIONAL_CI_STATIC_QUALIFICATION_JOBS[:2], "success"
        )
        self.git_outputs: dict[tuple[str, ...], str] = {
            ("rev-parse", "HEAD"): self.commit,
            ("status", "--porcelain"): "",
        }
        state = patch(
            "nvx_tools.static_runtime.openvmm_git_state",
            return_value=(self.revision, True),
        )
        self.state = state.start()
        self.addCleanup(state.stop)
        for patcher in (
            patch.object(BuildConstants, "REPO_ROOT", self.root),
            patch("nvx_tools.static_runtime.git_output", side_effect=self._git_output),
        ):
            patcher.start()
            self.addCleanup(patcher.stop)

    def _git_output(self, *arguments: str) -> str:
        return self.git_outputs[arguments]

    def _write(self, name: str, document: object) -> None:
        (self.build / name).write_text(json.dumps(document), encoding="utf-8")

    def _record(self, name: str = "record") -> Path:
        with contextlib.redirect_stdout(io.StringIO()):
            return static_runtime.build_static_qualification_sidecar(
                self.binary,
                self.build,
                self.root / name,
                environment=self.environment,
                results=self.results,
            )

    def _verify(self, path: Path) -> None:
        with contextlib.redirect_stdout(io.StringIO()):
            static_runtime.verify_static_qualification_sidecar(
                path,
                self.binary,
                self.build,
                commit=self.commit,
                repository="microsoft/nvx",
                default_branch="dev",
            )

    def test_bindings_follow_bytes_and_helper_metadata(self):
        path = self._record()
        document = json.loads(path.read_text(encoding="utf-8"))
        self.assertEqual(document["openvmm"]["elf"]["machine"], "x86_64")
        self.assertEqual(document["kernel"]["license"], "GPL-2.0-only")
        self.assertEqual(document["initramfs"]["helpers"], self.helpers)
        self._verify(path)
        for artifact in (
            self.binary,
            self.build / "vmlinux",
            self.build / "vmlinux.config",
            self.build / "initramfs.cpio.gz",
            self.build / "initramfs.cpio.gz.packages.json",
            self.root / "kernel" / "COPYING-LINUX",
        ):
            with self.subTest(artifact=artifact.name):
                before = artifact.read_bytes()
                artifact.write_bytes(before + b"\n")
                with self.assertRaises(common.ScriptError):
                    self._verify(path)
                artifact.write_bytes(before)

    def test_provenance_requires_clean_matching_sources(self):
        self.state.return_value = (self.revision, False)
        with self.assertRaises(common.ScriptError):
            self._record()
        self.state.return_value = (self.revision, True)
        for field, value in (
            ("format", True),
            ("source_revision", "0" * 40),
            ("source_clean", False),
            ("executable_sha256", "0" * 64),
        ):
            with self.subTest(field=field):
                self._write(
                    "openvmm.provenance.json", {**self.provenance, field: value}
                )
                with self.assertRaises(common.ScriptError):
                    self._record()
        self._write("openvmm.provenance.json", self.provenance)
        self.git_outputs[("status", "--porcelain")] = " M source.py"
        with self.assertRaises(common.ScriptError):
            self._record()

    def test_producer_context_is_exact_and_default_branch_only(self):
        original = self.environment.copy()
        for changes in (
            {"GITHUB_EVENT_NAME": "pull_request"},
            {"GITHUB_EVENT_NAME": "merge_group"},
            {
                "GITHUB_EVENT_NAME": "workflow_dispatch",
                "GITHUB_REF": "refs/heads/topic",
            },
            {"GITHUB_SHA": "e" * 40},
            {"GITHUB_ACTIONS": "false"},
            {"NVX_DEFAULT_BRANCH": ""},
        ):
            with self.subTest(changes=changes):
                self.environment = {**original, **changes}
                with self.assertRaises(common.ScriptError):
                    self._record()

    def test_dispatch_has_no_package_and_wrong_origin_is_refused(self):
        self.environment["GITHUB_EVENT_NAME"] = "workflow_dispatch"
        path = self._record()
        document = json.loads(path.read_text(encoding="utf-8"))
        self.assertIsNone(document["source_package"])
        self._verify(path)
        document["producer"]["ref"] = "refs/heads/topic"
        path.write_text(json.dumps(document), encoding="utf-8")
        with self.assertRaises(common.ScriptError):
            self._verify(path)

    def test_pending_failure_cancellation_and_forged_pass_are_refused(self):
        job = ci.OPTIONAL_CI_STATIC_QUALIFICATION_JOBS[0]
        for result, verdict in (
            ("skipped", "pending"),
            ("failure", "fail"),
            ("cancelled", "fail"),
        ):
            with self.subTest(result=result):
                self.results[job] = result
                path = self._record(result)
                document = json.loads(path.read_text(encoding="utf-8"))
                self.assertEqual(document["qualification"]["kvm"], verdict)
                with self.assertRaises(common.ScriptError):
                    self._verify(path)
                document["qualification"]["kvm"] = "pass"
                path.write_text(json.dumps(document), encoding="utf-8")
                with self.assertRaises(common.ScriptError):
                    self._verify(path)
        self.results[job] = "unknown"
        with self.assertRaises(common.ScriptError):
            self._record("unknown")

    def test_helper_metadata_is_nonempty_and_strict(self):
        for helpers in (
            {},
            {"nvx-snapshot": {"source_sha256": "bad", "binary_sha256": "c" * 64}},
            {"nvx-snapshot": {"source_sha256": "b" * 64}},
        ):
            with self.subTest(helpers=helpers):
                self._write("initramfs.cpio.gz.packages.json", {"helpers": helpers})
                with self.assertRaises(common.ScriptError):
                    self._record()
        (self.build / "initramfs.cpio.gz.packages.json").write_text(
            '{"helpers":{},"helpers":{}}', encoding="utf-8"
        )
        with self.assertRaisesRegex(common.ScriptError, "duplicate JSON"):
            self._record()

    def test_cli_records_verifies_and_surfaces_errors(self):
        artifacts = ["--binary", str(self.binary), "--build-dir", str(self.build)]
        with (
            patch.dict(os.environ, self.environment, clear=True),
            contextlib.redirect_stdout(io.StringIO()),
            contextlib.redirect_stderr(io.StringIO()) as errors,
        ):
            self.assertEqual(
                nvx.main(
                    [
                        "record-static-qualification",
                        *artifacts,
                        "--output",
                        str(self.root / "cli"),
                        "--kvm-tests",
                        "success",
                        "--kvm-guests",
                        "success",
                    ]
                ),
                0,
            )
            path = (
                self.root
                / "cli"
                / f"nvx-static-runtime-{self.commit[:12]}-x86_64.qualification.json"
            )
            self.assertEqual(
                nvx.main(
                    [
                        "verify-static-qualification",
                        str(path),
                        *artifacts,
                        "--commit",
                        self.commit,
                    ]
                ),
                0,
            )
            self.assertEqual(
                nvx.main(
                    [
                        "verify-static-qualification",
                        str(path),
                        *artifacts,
                        "--commit",
                        "e" * 40,
                    ]
                ),
                1,
            )
        self.assertIn("identity does not match", errors.getvalue())


if __name__ == "__main__":
    unittest.main()

#!/usr/bin/env python3
# pyright: reportPrivateUsage=false

import functools
import json
import os
import re
import subprocess
import sys
import tempfile
import threading
import unittest
from collections.abc import Callable
from contextlib import nullcontext
from pathlib import Path
from typing import Any, cast
from unittest.mock import MagicMock, patch

sys.path.insert(0, str(Path(__file__).parent))
from microvm_testing import FALLBACK_WARNING  # noqa: E402
from microvm_testing import (
    ExitingProcess as _ExitingProcess,
)
from microvm_testing import (
    posix_shell as _posix_shell,
)
from nvx_tools import (  # noqa: E402
    adversarial_executor,
    benchmark,
    common,
    microvm_tests,
    openvmm_process,
    time_abi,
)
from nvx_tools.build_constants import (  # noqa: E402
    BuildConstants,
)


class _ByteChannelGuest:
    """An OpenVMM whose guest ends lifecycle.sh: once it gets its script, it
    writes the byte channel's bytes, which OpenVMM relays to its stderr, and
    prints the marker on the boot console, but stderr delivers only the first
    ``split`` bytes before the marker. In CI run 41973357177, it delivered 5
    (#1290).

    Its stderr shares the console stream, as InteractiveProcess's does by
    default, unless ``separate_stderr`` gives it a pipe of its own.
    """

    containment = None

    def __init__(
        self,
        split: int,
        *_args: object,
        separate_stderr: bool = False,
        **_kwargs: object,
    ) -> None:
        self.process = _ExitingProcess()
        self._split = split
        self._separate_stderr = separate_stderr
        self._stderr: benchmark.ChunkSink | None = None
        self._stderr_ready = threading.Event()
        self._typed = threading.Event()

    def read_stderr(self, chunks: benchmark.ChunkSink) -> None:
        self._stderr = chunks
        self._stderr_ready.set()

    def read_output(self, chunks: benchmark.ChunkSink) -> None:
        stderr = chunks
        if self._separate_stderr:
            self._stderr_ready.wait(5)
            assert self._stderr is not None
            stderr = self._stderr
        chunks.put(b"NVX-GUEST-BOOT-OK: alpine\r\n")
        self._typed.wait(5)
        written = microvm_tests.LIFECYCLE_BYTE_CHANNEL_OUTPUT
        for sink, chunk in (
            (chunks, b"NVX-GUEST-SCRIPT-START\r\n"),
            (stderr, written[: self._split]),
            (chunks, microvm_tests.LIFECYCLE_COMPLETION_MARKER + b"\r\n"),
            (stderr, written[self._split :]),
        ):
            if chunk:
                sink.put(chunk)
        self.process.exited = True
        if stderr is not chunks:
            stderr.put(None)
        chunks.put(None)

    def write_input(self, _data: bytes) -> None:
        self._typed.set()

    def close(self) -> None:
        pass


def _lifecycle_run(
    text: str, stderr: bytes = microvm_tests.LIFECYCLE_BYTE_CHANNEL_OUTPUT
) -> Callable[..., dict[str, str]]:
    """Return a fake of run_guest_script for lifecycle.sh, whose console
    printed ``text`` while OpenVMM wrote ``stderr``."""

    def run(
        *_args: object, on_stderr: Callable[[bytes], None], **_kwargs: object
    ) -> dict[str, str]:
        on_stderr(stderr)
        return {"text": text, "output": "NVX-LIFECYCLE-OK\n"}

    return run


class LifecycleTests(unittest.TestCase):
    @staticmethod
    def _managed_report(backend: str = "kvm") -> dict[str, object]:
        return {
            "schema_version": 1,
            "instance_id": "33" * 16,
            "backend": backend,
            "outcome": {
                "operation": "managed",
                "category": "success",
                "status_code": 0,
            },
            "network_policy": {
                "status": "not-requested",
                "status_code": 0,
                "mode": "none",
                "allow_rule_count": 0,
                "deny_rule_count": 0,
                "host_loopback": False,
            },
            "teardown": {name: True for name in microvm_tests.OUTCOME_TEARDOWN_FIELDS},
        }

    def _run_managed_lifecycle(
        self,
        output_dir: Path,
        *,
        returncode: int = 0,
        console: bytes = b"NVX-GUEST-BOOT-OK: managed\n",
        report: dict[str, object] | None = None,
        rejected: int = 1,
    ) -> list[tuple[list[str], dict[str, str], object]]:
        """Runs the scenario with a stand-in for the nvx test, which leaves
        `console`, `report`, and `returncode` as the real one would."""
        runs: list[tuple[list[str], dict[str, str], object]] = []

        def start_test(
            command: list[str], *, cwd: object, env: dict[str, str]
        ) -> MagicMock:
            runs.append((command, env, cwd))
            openvmm = cast(list[str], json.loads(env["NVX_MANAGED_LIFECYCLE_COMMAND"]))
            # The test copies the guest console into the output directory.
            output_dir = Path(env["NVX_MANAGED_LIFECYCLE_OUTPUT_DIR"])
            (output_dir / "managed-lifecycle-guest.log").write_bytes(console)
            report_path = Path(openvmm[openvmm.index("--microvm-report") + 1])
            report_path.write_text(
                json.dumps(self._managed_report() if report is None else report),
                encoding="utf-8",
            )
            test = MagicMock()
            test.wait.return_value = returncode
            return test

        with (
            patch.object(microvm_tests.shutil, "which", return_value="cargo"),
            patch.object(microvm_tests.subprocess, "Popen", side_effect=start_test),
            patch.object(microvm_tests, "OpenvmmProcess") as process,
        ):
            process.return_value.__enter__.return_value.wait.return_value = (
                openvmm_process.OpenvmmProcessResult(rejected, b"")
            )
            microvm_tests.run_managed_lifecycle(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initramfs.cpio.gz"),
                "kvm",
                memory_mib=256,
                timeout=5,
                output_dir=output_dir,
            )
        return runs

    def test_managed_lifecycle_runs_the_nvx_test_and_checks_what_it_leaves(self):
        # The unit test of nvx's host control session in
        # src/host/session/tests/managed_lifecycle.rs drives the session; the
        # scenario hands it OpenVMM's command, then checks the outcome report
        # and the guest console.
        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary)
            runs = self._run_managed_lifecycle(output_dir)
            preserved = json.loads(
                (output_dir / "managed-outcome.json").read_text(encoding="utf-8")
            )
            # An adversarial campaign requires this report, with its teardown.
            reports, teardown_complete = adversarial_executor._inventory_outcomes(
                output_dir,
                required_names=adversarial_executor._REQUIRED_OUTCOME_REPORTS[
                    "managed-lifecycle"
                ],
            )

        self.assertTrue(teardown_complete, reports)
        self.assertEqual(
            [report["path"] for report in reports], ["managed-outcome.json"]
        )
        self.assertEqual(len(runs), 1)
        command, environment, cwd = runs[0]
        self.assertEqual(
            command,
            [
                "cargo",
                "test",
                "--manifest-path",
                os.fspath(BuildConstants.REPO_ROOT / "nvx" / "Cargo.toml"),
                "--locked",
                "--features",
                "cli",
                "--lib",
                "--",
                "--ignored",
                "--nocapture",
                "--exact",
                "host::session::tests::managed_lifecycle::"
                "a_managed_guest_runs_request_scoped_workloads_until_it_stops",
            ],
        )
        # The repository root selects the pinned Rust release.
        self.assertEqual(cwd, BuildConstants.REPO_ROOT)
        self.assertEqual(environment["OPENVMM_LOG"], "off")
        self.assertEqual(environment["NVX_MANAGED_LIFECYCLE_TIMEOUT"], "5")
        self.assertEqual(
            environment["NVX_MANAGED_LIFECYCLE_OUTPUT_DIR"],
            os.fspath(output_dir.resolve()),
        )
        openvmm = json.loads(environment["NVX_MANAGED_LIFECYCLE_COMMAND"])
        # Cargo runs the test in the nvx directory, so every path is absolute.
        for option in ("--kernel", "--initrd", "--microvm-report"):
            self.assertTrue(Path(openvmm[openvmm.index(option) + 1]).is_absolute())
        self.assertTrue(Path(openvmm[0]).is_absolute())
        # The microVM console listens on a Unix socket beside the control
        # endpoint, or a named pipe of its own, never on TCP, which guests
        # could reach through host loopback (#551), at the endpoint that the
        # test copies it from.
        console = environment["NVX_MANAGED_LIFECYCLE_CONSOLE"]
        self.assertEqual(
            openvmm[openvmm.index("--virtio-console") + 1], f"listen={console}"
        )
        if os.name == "nt":
            self.assertRegex(console, r"\A//\./pipe/openvmm-microvm-[0-9a-f]{32}\Z")
        else:
            report = Path(openvmm[openvmm.index("--microvm-report") + 1])
            self.assertEqual(Path(console), report.parent / "console.sock")
        self.assertNotEqual(console, environment["NVX_MANAGED_LIFECYCLE_ENDPOINT"])
        self.assertEqual(
            openvmm[openvmm.index("--microvm-control-console") + 1],
            f"listen={environment['NVX_MANAGED_LIFECYCLE_ENDPOINT']}",
        )
        for option, value in (
            ("--microvm-workload-identity", "65534:65534"),
            ("--microvm-lifecycle", "managed"),
        ):
            self.assertEqual(openvmm[openvmm.index(option) + 1], value)
        # The guest's init takes the lifecycle and the identity from the CLI's
        # tokens, not from those that OpenVMM's options append.
        self.assertEqual(
            openvmm[openvmm.index("--cmdline") + 1].split()[-2:],
            ["nvx_mode=managed", "nvx_identity=65534:65534"],
        )
        self.assertIn("--microvm-control-auth-stdin", openvmm)
        self.assertEqual(preserved, self._managed_report())

    def test_managed_lifecycle_hands_the_test_an_absolute_pid_journal(self):
        # The nvx test records OpenVMM in an adversarial campaign's journal
        # from the nvx directory, so a relative journal resolves here.
        variable = "NVX_ADVERSARIAL_OPENVMM_PID_JOURNAL"
        relative = os.path.join("journal", "openvmm-pids.jsonl")
        for value, expected in (
            (relative, os.path.abspath(relative)),
            (os.path.abspath(relative), os.path.abspath(relative)),
            (None, None),
        ):
            with (
                self.subTest(value=value),
                tempfile.TemporaryDirectory() as temporary,
                patch.dict(os.environ),
            ):
                os.environ.pop(variable, None)
                if value is not None:
                    os.environ[variable] = value
                runs = self._run_managed_lifecycle(Path(temporary))
                self.assertEqual(runs[0][1].get(variable), expected)

    def test_managed_lifecycle_requires_cargo(self):
        with (
            tempfile.TemporaryDirectory() as temporary,
            patch.object(microvm_tests.shutil, "which", return_value=None),
            patch.object(microvm_tests.subprocess, "Popen") as popen,
            self.assertRaisesRegex(
                common.ScriptError,
                "runs the nvx test host::session::tests::managed_lifecycle::"
                "a_managed_guest_runs_request_scoped_workloads_until_it_stops with "
                "Cargo, which is not on PATH",
            ),
        ):
            microvm_tests.run_managed_lifecycle(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initramfs.cpio.gz"),
                "kvm",
                memory_mib=256,
                timeout=5,
                output_dir=Path(temporary),
            )
        popen.assert_not_called()

    def test_an_interrupted_managed_lifecycle_ends_the_test_and_its_openvmm(self):
        # A SIGINT that reaches nvx.py alone leaves Cargo's descendants, the
        # test and its OpenVMM, running; the scenario ends and reaps the whole
        # tree while the temporary directory that they use still exists.
        test = MagicMock()
        test.wait.side_effect = KeyboardInterrupt
        roots: list[Path] = []

        def start_test(command: list[str], **options: Any) -> MagicMock:
            openvmm = json.loads(options["env"]["NVX_MANAGED_LIFECYCLE_COMMAND"])
            roots.append(Path(openvmm[openvmm.index("--microvm-report") + 1]).parent)
            return test

        def terminate(process: object, *, process_group: bool) -> None:
            self.assertIs(process, test)
            self.assertFalse(process_group)
            self.assertTrue(roots[0].is_dir())

        with (
            tempfile.TemporaryDirectory() as temporary,
            patch.object(microvm_tests.shutil, "which", return_value="cargo"),
            patch.object(microvm_tests.subprocess, "Popen", side_effect=start_test),
            patch.object(
                microvm_tests, "terminate_process_tree", side_effect=terminate
            ) as terminate_tree,
            patch.object(microvm_tests, "OpenvmmProcess") as process,
            self.assertRaises(KeyboardInterrupt),
        ):
            microvm_tests.run_managed_lifecycle(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initramfs.cpio.gz"),
                "kvm",
                memory_mib=256,
                timeout=5,
                output_dir=Path(temporary),
            )
        terminate_tree.assert_called_once()
        self.assertFalse(roots[0].exists())
        # The scenario ended there, before its other boot.
        process.assert_not_called()

    def test_managed_lifecycle_fails_with_the_test_and_with_the_report(self):
        violation = f"{time_abi.VIOLATION_PREFIX}code=bogus\n".encode()
        failures: tuple[tuple[dict[str, Any], type[Exception], str], ...] = (
            (
                {"returncode": 101},
                RuntimeError,
                "the managed lifecycle test host::session::tests::managed_lifecycle::"
                "a_managed_guest_runs_request_scoped_workloads_until_it_stops failed "
                "with exit status 101",
            ),
            # The guest's own explanation comes before the test's failure.
            (
                {"returncode": 101, "console": violation},
                time_abi.TimeAbiFailure,
                "guest reported time ABI violation",
            ),
            (
                {"report": self._managed_report(backend="whp")},
                RuntimeError,
                "managed lifecycle outcome report was invalid",
            ),
            (
                {"report": {**self._managed_report(), "teardown": {}}},
                RuntimeError,
                "structured outcome report has an invalid teardown outcome",
            ),
            (
                {"rejected": 0},
                RuntimeError,
                "managed lifecycle without a control endpoint was not rejected",
            ),
        )
        for options, error, message in failures:
            with (
                self.subTest(message=message),
                tempfile.TemporaryDirectory() as temporary,
                self.assertRaisesRegex(error, re.escape(message)),
            ):
                self._run_managed_lifecycle(Path(temporary), **options)

    @staticmethod
    def _outcome_report(
        backend: str,
        *,
        outcome: dict[str, object],
        policy: dict[str, object],
    ) -> dict[str, object]:
        return {
            "schema_version": 1,
            "instance_id": "11" * 16,
            "backend": backend,
            "outcome": outcome,
            "network_policy": policy,
            "teardown": {name: True for name in microvm_tests.OUTCOME_TEARDOWN_FIELDS},
        }

    # The results of the scenario's first three boots, which run the probe as
    # its identity, refuse an identity that the guest lacks, and reject root.
    WORKLOAD_IDENTITY_CHECKS = (
        openvmm_process.OpenvmmProcessResult(
            0, microvm_tests.WORKLOAD_IDENTITY_MARKER + b"\n"
        ),
        openvmm_process.OpenvmmProcessResult(
            125, b"configured workload UID is unavailable\n"
        ),
        openvmm_process.OpenvmmProcessResult(
            2, b"microVM workload UID must be nonzero\n"
        ),
    )

    WORKLOAD_IDENTITY_REFUSED = openvmm_process.OpenvmmProcessResult(
        125,
        b"NVX-WORKLOAD-ERROR: " + microvm_tests.OPENVMM_IDENTITY_REFUSAL + b"\n",
    )

    def _run_workload_identity(
        self, results: list[openvmm_process.OpenvmmProcessResult]
    ) -> MagicMock:
        with tempfile.TemporaryDirectory() as temporary:
            with patch.object(microvm_tests, "OpenvmmProcess") as process:
                process.return_value.__enter__.return_value.wait.side_effect = results
                microvm_tests.run_workload_identity(
                    Path("openvmm"),
                    Path("kernel"),
                    Path("initrd"),
                    "whp",
                    memory_mib=128,
                    timeout=40,
                    output_dir=Path(temporary),
                )
        return process

    def test_workload_identity_scenario_checks_enforcement_and_rejection(self):
        process = self._run_workload_identity(
            [*self.WORKLOAD_IDENTITY_CHECKS, *[self.WORKLOAD_IDENTITY_REFUSED] * 2]
        )

        self.assertEqual(process.call_count, 5)
        commands = [call.args[0] for call in process.call_args_list]
        self.assertEqual(
            [
                command[command.index("--microvm-workload-identity") + 1]
                for command in commands
            ],
            ["65534:65534", "12345:12345", "0:0", "65534:65534", "12345:12345"],
        )
        self.assertTrue(
            all(
                "nvx_exec=/sbin/nvx-identity-probe"
                in command[command.index("--cmdline") + 1]
                for command in commands
            )
        )
        # The guest's init takes the identity from the CLI's token, which
        # names the identity of OpenVMM's option, but for the last two boots,
        # which must fail closed: one without the CLI's token, and one with
        # another identity.
        self.assertEqual(
            [
                command[command.index("--cmdline") + 1].split()[-1]
                for command in commands
            ],
            [
                "nvx_identity=65534:65534",
                "nvx_identity=12345:12345",
                "nvx_identity=0:0",
                "nvx_exec=/sbin/nvx-identity-probe",
                "nvx_identity=65534:65534",
            ],
        )

    def test_workload_identity_scenario_fails_a_guest_that_does_not_fail_closed(self):
        ran = openvmm_process.OpenvmmProcessResult(
            0, microvm_tests.WORKLOAD_IDENTITY_MARKER + b"\n"
        )
        for results, message in (
            (
                [openvmm_process.OpenvmmProcessResult(80, b"")],
                "a boot with no CLI workload identity did not fail closed",
            ),
            (
                [self.WORKLOAD_IDENTITY_REFUSED, ran],
                "a boot with another CLI workload identity did not fail closed",
            ),
        ):
            with self.subTest(message=message):
                with self.assertRaisesRegex(RuntimeError, message):
                    self._run_workload_identity(
                        [*self.WORKLOAD_IDENTITY_CHECKS, *results]
                    )

    def test_structured_outcome_scenario_covers_exit_policy_and_rejection(self):
        applied = self._outcome_report(
            "whp",
            outcome={
                "operation": "run",
                "category": "guest-exit",
                "status_code": 37,
            },
            policy={
                "status": "applied",
                "status_code": 0,
                "mode": "rules",
                "allow_rule_count": 2,
                "deny_rule_count": 1,
                "host_loopback": "deny",
            },
        )
        rejected = self._outcome_report(
            "whp",
            outcome={
                "operation": "run",
                "category": "vmm-failure",
                "status_code": 1,
            },
            policy={
                "status": "failed",
                "status_code": 1,
                "mode": "rules",
                "allow_rule_count": 1,
                "deny_rule_count": 0,
                "host_loopback": "allow",
            },
        )
        with tempfile.TemporaryDirectory() as temporary:
            with (
                patch.object(microvm_tests, "OpenvmmProcess") as process,
                patch.object(
                    microvm_tests,
                    "_read_outcome_report",
                    side_effect=(applied, rejected),
                ),
            ):
                active = process.return_value.__enter__.return_value
                active.wait.side_effect = (
                    openvmm_process.OpenvmmProcessResult(
                        37, b"sensitive-output-value\n"
                    ),
                    openvmm_process.OpenvmmProcessResult(
                        2, b"--network-egress is required\n"
                    ),
                )
                microvm_tests.run_structured_outcome(
                    Path("openvmm"),
                    Path("kernel"),
                    Path("initrd"),
                    "whp",
                    memory_mib=128,
                    timeout=40,
                    output_dir=Path(temporary),
                )

        self.assertEqual(process.call_count, 2)
        applied_command = process.call_args_list[0].args[0]
        self.assertIn("--microvm-report", applied_command)
        self.assertEqual(
            applied_command.count("--network-egress-allow"),
            2,
        )
        self.assertEqual(
            applied_command.count("--network-egress-deny"),
            1,
        )
        self.assertEqual(
            applied_command[applied_command.index("--host-loopback") + 1],
            "deny",
        )
        rejected_command = process.call_args_list[1].args[0]
        self.assertNotIn("--network-egress", rejected_command)
        self.assertIn("--network-egress-allow", rejected_command)
        active.send_line.assert_called_once_with(
            "printf 'sensitive-output-value\\n'; /sbin/nvx-exit 37"
        )

    def test_structured_outcome_rejects_boolean_schema_version(self):
        report = self._outcome_report(
            "whp",
            outcome={
                "operation": "run",
                "category": "guest-exit",
                "status_code": 0,
            },
            policy={
                "status": "applied",
                "status_code": 0,
                "mode": "rules",
                "allow_rule_count": 0,
                "deny_rule_count": 0,
                "host_loopback": "deny",
            },
        )
        report["schema_version"] = True
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / "outcome.json"
            path.write_text(json.dumps(report), encoding="utf-8")
            with self.assertRaisesRegex(RuntimeError, "unsupported version"):
                microvm_tests._read_outcome_report(path)

    def test_structured_outcome_preserves_invalid_primary_report(self):
        report = self._outcome_report(
            "whp",
            outcome={
                "operation": "run",
                "category": "guest-exit",
                "status_code": 37,
            },
            policy={
                "status": "applied",
                "status_code": 0,
                "mode": "rules",
                "allow_rule_count": 2,
                "deny_rule_count": 1,
                "host_loopback": "deny",
            },
        )
        teardown = cast(dict[str, object], report["teardown"])
        teardown[next(iter(teardown))] = False
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary)
            with (
                patch.object(microvm_tests, "OpenvmmProcess") as process,
                patch.object(
                    microvm_tests,
                    "_read_outcome_report",
                    return_value=report,
                ),
            ):
                active = process.return_value.__enter__.return_value
                active.wait.return_value = openvmm_process.OpenvmmProcessResult(
                    37, b"sensitive-output-value\n"
                )
                with self.assertRaisesRegex(RuntimeError, "incomplete teardown"):
                    microvm_tests.run_structured_outcome(
                        Path("openvmm"),
                        Path("kernel"),
                        Path("initrd"),
                        "whp",
                        memory_mib=128,
                        timeout=40,
                        output_dir=output,
                    )
            preserved = json.loads(
                (output / "structured-outcome.json").read_text(encoding="utf-8")
            )
        self.assertEqual(preserved, report)

    def test_structured_outcome_preserves_invalid_rejection_report(self):
        applied = self._outcome_report(
            "whp",
            outcome={
                "operation": "run",
                "category": "guest-exit",
                "status_code": 37,
            },
            policy={
                "status": "applied",
                "status_code": 0,
                "mode": "rules",
                "allow_rule_count": 2,
                "deny_rule_count": 1,
                "host_loopback": "deny",
            },
        )
        rejected = self._outcome_report(
            "whp",
            outcome={
                "operation": "run",
                "category": "vmm-failure",
                "status_code": 1,
            },
            policy={
                "status": "failed",
                "status_code": 1,
                "mode": "rules",
                "allow_rule_count": 1,
                "deny_rule_count": 0,
                "host_loopback": "allow",
            },
        )
        teardown = cast(dict[str, object], rejected["teardown"])
        teardown[next(iter(teardown))] = False
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary)
            with (
                patch.object(microvm_tests, "OpenvmmProcess") as process,
                patch.object(
                    microvm_tests,
                    "_read_outcome_report",
                    side_effect=(applied, rejected),
                ),
            ):
                active = process.return_value.__enter__.return_value
                active.wait.side_effect = (
                    openvmm_process.OpenvmmProcessResult(
                        37, b"sensitive-output-value\n"
                    ),
                    openvmm_process.OpenvmmProcessResult(
                        2, b"--network-egress is required\n"
                    ),
                )
                with self.assertRaisesRegex(RuntimeError, "leaked host resources"):
                    microvm_tests.run_structured_outcome(
                        Path("openvmm"),
                        Path("kernel"),
                        Path("initrd"),
                        "whp",
                        memory_mib=128,
                        timeout=40,
                        output_dir=output,
                    )
            preserved = json.loads(
                (output / "structured-outcome-rejected.json").read_text(
                    encoding="utf-8"
                )
            )
        self.assertEqual(preserved, rejected)

    def test_lifecycle_uses_one_vcpu_linux_guest(self):
        with (
            patch.object(
                microvm_tests,
                "workload_boot_command",
                return_value=["openvmm", "boot"],
            ) as boot_command,
            patch.object(
                microvm_tests,
                "run_guest_script",
                side_effect=_lifecycle_run(
                    "NVX-GUEST-BOOT-OK: alpine\nNVX-LIFECYCLE-OK\n"
                ),
            ) as run_guest_script,
        ):
            microvm_tests.run_lifecycle(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initrd"),
                "kvm",
                memory_mib=128,
                timeout=45,
                log_path=Path("lifecycle.log"),
            )

        # The builder's default attaches the boot console, whose kernel console
        # must replace the early console.
        boot_command.assert_called_once_with(
            Path("openvmm"),
            "kvm",
            Path("vmlinux"),
            Path("initrd"),
            128,
            "quiet loglevel=0",
        )
        self.assertEqual(run_guest_script.call_args.args[0], ["openvmm", "boot"])
        script = run_guest_script.call_args.args[1]
        self.assertIn("NVX-LIFECYCLE-OK", script)
        self.assertIn('$1 == "LOC:"', script)
        self.assertEqual(
            run_guest_script.call_args.args[2],
            microvm_tests.LIFECYCLE_COMPLETION_MARKER,
        )
        self.assertEqual(run_guest_script.call_args.kwargs["timeout"], 45)
        self.assertEqual(
            run_guest_script.call_args.kwargs["log_path"],
            Path("lifecycle.log"),
        )

    def test_lifecycle_requires_a_quiet_console(self):
        # OpenVMM's log, the guest's markers, and the echo of the staged
        # script, which names a kernel log message but is not one.
        quiet = (
            '   0.000632698s  INFO openvmm_entry:  version="0.4.0"\r\n'
            "NVX-GUEST-BOOT-OK: alpine\r\n"
            "> case \"$log\" in *'bootconsole [earlyxe90] enabled'*) ;; esac\r\n"
            "NVX-LIFECYCLE-OK\r\n"
        )
        microvm_tests.check_quiet_console(quiet)
        printed = "[    0.000000] Linux version 6.18.38 (root@buildkitsandbox)\r\n"
        written = microvm_tests.LIFECYCLE_BYTE_CHANNEL_OUTPUT
        for text, stderr in (
            (printed + quiet, written),
            (quiet.replace("NVX-GUEST", printed + "NVX-GUEST"), written),
            # The early console prints on the byte channel, on OpenVMM's stderr.
            (quiet, printed.encode() + written),
        ):
            with self.subTest(text=text, stderr=stderr):
                with (
                    patch.object(
                        microvm_tests, "workload_boot_command", return_value=["vmm"]
                    ),
                    patch.object(
                        microvm_tests,
                        "run_guest_script",
                        side_effect=_lifecycle_run(text, stderr),
                    ),
                    self.assertRaisesRegex(
                        RuntimeError,
                        r"quiet loglevel=0 printed the kernel log line "
                        r"'\[    0\.000000\] Linux version 6\.18\.38 "
                        r"\(root@buildkitsandbox\)'$",
                    ),
                ):
                    microvm_tests.run_lifecycle(
                        Path("openvmm"),
                        Path("vmlinux"),
                        Path("initrd"),
                        "kvm",
                        memory_mib=128,
                        timeout=45,
                        log_path=Path("lifecycle.log"),
                    )

    def test_lifecycle_finds_its_marker_whatever_order_its_streams_arrive_in(self):
        # OpenVMM relays the byte channel and the boot console with no order
        # between them, so the byte channel's bytes can reach the harness on
        # either side of the marker, which in CI run 41973357177 split them
        # after 5 of 6 (#1290).
        written = microvm_tests.LIFECYCLE_BYTE_CHANNEL_OUTPUT
        for split in range(len(written) + 1):
            with (
                self.subTest(split=split),
                tempfile.TemporaryDirectory() as temporary,
                patch.object(
                    microvm_tests, "workload_boot_command", return_value=["vmm"]
                ),
                patch.object(
                    benchmark,
                    "InteractiveProcess",
                    side_effect=functools.partial(_ByteChannelGuest, split),
                ) as spawn,
                patch.object(benchmark, "_try_peak_rss", return_value=1024),
            ):
                log_path = Path(temporary) / "lifecycle.log"
                microvm_tests.run_lifecycle(
                    Path("openvmm"),
                    Path("vmlinux"),
                    Path("initrd"),
                    "whp",
                    memory_mib=128,
                    timeout=5,
                    log_path=log_path,
                )
                self.assertIs(spawn.call_args.kwargs["separate_stderr"], True)
                # The log holds the byte channel's lines whole, where each
                # one ended.
                before = written[: written.rfind(b"\n", 0, split) + 1]
                self.assertEqual(
                    log_path.read_bytes(),
                    b"NVX-GUEST-BOOT-OK: alpine\r\nNVX-GUEST-SCRIPT-START\r\n"
                    + before
                    + b"NVX-LIFECYCLE-OK\r\n"
                    + written[len(before) :],
                )

    def test_lifecycle_requires_the_byte_channels_bytes_in_order(self):
        written = microvm_tests.LIFECYCLE_BYTE_CHANNEL_OUTPUT
        console = "NVX-GUEST-BOOT-OK: alpine\r\nNVX-LIFECYCLE-OK\r\n"
        for stderr, passes in (
            # OpenVMM writes its own warnings to stderr too.
            (FALLBACK_WARNING + written, True),
            (b"", False),
            # A terminal's output processing ends each line with CR LF.
            (written.replace(b"\n", b"\r\n"), False),
            (written[3:] + written[:3], False),
        ):
            with (
                self.subTest(stderr=stderr),
                patch.object(
                    microvm_tests, "workload_boot_command", return_value=["vmm"]
                ),
                patch.object(
                    microvm_tests,
                    "run_guest_script",
                    side_effect=_lifecycle_run(console, stderr),
                ),
                nullcontext()
                if passes
                else self.assertRaisesRegex(
                    RuntimeError,
                    "^OpenVMM's stderr lacks the byte channel's bytes "
                    "00 0d 0a 7f ff 0a, in order; it ends with ",
                ),
            ):
                microvm_tests.run_lifecycle(
                    Path("openvmm"),
                    Path("vmlinux"),
                    Path("initrd"),
                    "kvm",
                    memory_mib=128,
                    timeout=45,
                    log_path=Path("lifecycle.log"),
                )

    def test_lifecycle_script_exits_on_unexpected_command_failure(self):
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")

        script = microvm_tests._read_script("lifecycle.sh")
        prologue, separator, _ = script.partition("\narchitecture=")
        self.assertTrue(separator)
        prologue = prologue.replace("nvx-exit", "record_exit")
        result = subprocess.run(
            [shell],
            input=(
                "record_exit() { printf 'NVX-EXIT %s\\n' \"$1\"; }\n"
                f"{prologue}\n"
                "false\n"
            ),
            text=True,
            capture_output=True,
            timeout=5,
            check=False,
        )

        self.assertEqual(result.returncode, 1)
        self.assertEqual(
            result.stdout.splitlines(),
            ["NVX-LIFECYCLE-FAIL code=1", "NVX-EXIT 1"],
        )

    def test_lifecycle_script_writes_the_bytes_that_the_scenario_checks(self):
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        script = microvm_tests._read_script("lifecycle.sh")
        tail = script[script.index("for octal in") : script.index("nvx-exit 0")]
        # With dd as cat, the bytes that the script writes to the byte
        # channel reach stdout, before its marker.
        result = subprocess.run(
            [shell],
            input=b"dd() { cat; }\n" + tail.encode(),
            capture_output=True,
            timeout=10,
            check=False,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            result.stdout,
            microvm_tests.LIFECYCLE_BYTE_CHANNEL_OUTPUT
            + microvm_tests.LIFECYCLE_COMPLETION_MARKER
            + b"\n",
        )

    def test_lifecycle_script_checks_the_early_console(self):
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        script = microvm_tests._read_script("lifecycle.sh")
        # The scenario runs the function that this test runs.
        self.assertIn("\ncheck_early_console\n", script)
        start = script.index("check_early_console() {\n")
        end = script.index("\n}\n", start) + len("\n}\n")
        function = script[start:end]

        def unknown(parameters: str) -> str:
            return (
                f'Unknown kernel command line parameters "{parameters}", '
                "will be passed to user space."
            )

        enabled = "printk: legacy bootconsole [earlyxe90] enabled"
        disabled = "printk: legacy bootconsole [earlyxe90] disabled"
        others = unknown("nvx_lifecycle=oneshot")
        passed_on = unknown("earlycon=xe9 nvx_lifecycle=oneshot")
        for lines, code in (
            ((enabled, others, disabled), None),
            ((others, disabled), 44),
            ((enabled, others), 45),
            ((enabled, passed_on, disabled), 46),
        ):
            with self.subTest(code=code):
                log = "".join(f"[    0.000000] {line}\n" for line in lines)
                result = subprocess.run(
                    [shell],
                    input=(
                        "set -eu\n"
                        'fail() { echo "NVX-LIFECYCLE-FAIL code=$1"; exit "$1"; }\n'
                        f"dmesg() {{ cat <<'NVX_LOG'\n{log}NVX_LOG\n}}\n"
                        f"{function}check_early_console\n"
                        "echo NVX-EARLY-CONSOLE-OK\n"
                    ),
                    text=True,
                    capture_output=True,
                    timeout=10,
                    check=False,
                )
                if code is None:
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(
                        result.stdout.splitlines(), ["NVX-EARLY-CONSOLE-OK"]
                    )
                else:
                    self.assertEqual(result.returncode, code, result.stderr)
                    self.assertEqual(
                        result.stdout.splitlines(),
                        [f"NVX-LIFECYCLE-FAIL code={code}"],
                    )

    def test_lifecycle_arm_early_console_checks_do_not_accept_x86_messages(self):
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        script = microvm_tests._read_script("lifecycle.sh")
        start = script.index("check_early_console() {\n")
        end = script.index("\n}\n", start) + len("\n}\n")
        function = script[start:end]
        enabled = "bootconsole [nvx-mmio0] enabled"
        disabled = "bootconsole [nvx-mmio0] disabled"
        for log, code in (
            (f"{enabled}\n{disabled}\n", 0),
            ("bootconsole [earlyxe90] enabled\nbootconsole [earlyxe90] disabled\n", 44),
            (f"{enabled}\n", 45),
            (
                f'{enabled}\n{disabled}\nUnknown kernel command line parameters "earlycon=nvx-mmio"\n',
                46,
            ),
        ):
            with self.subTest(code=code):
                result = subprocess.run(
                    [shell],
                    input=(
                        "set -eu\nearly_console=nvx-mmio0\n"
                        'fail() { exit "$1"; }\n'
                        f"dmesg() {{ cat <<'NVX_LOG'\n{log}NVX_LOG\n}}\n"
                        f"{function}check_early_console\n"
                    ),
                    text=True,
                    capture_output=True,
                    timeout=10,
                    check=False,
                )
                self.assertEqual(result.returncode, code, result.stderr)


if __name__ == "__main__":
    unittest.main()

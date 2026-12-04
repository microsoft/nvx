#!/usr/bin/env python3
# pyright: reportPrivateUsage=false

import os
import shlex
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).parent))
import nvx  # noqa: E402
from microvm_testing import (  # noqa: E402
    FAKE_NVX as _FAKE_NVX,
)
from microvm_testing import (
    FAKE_PUBLIC_RUN as _FAKE_PUBLIC_RUN,
)
from microvm_testing import (
    posix_shell as _posix_shell,
)
from nvx_tools import (  # noqa: E402
    microvm_tests,
    nvx_cli,
    openvmm_process,
)


class FilesystemSharesScenarioTests(unittest.TestCase):
    """The filesystem-shares scenario with OpenVMM and the guest simulated."""

    @staticmethod
    def _children(command: list[str]) -> list[str]:
        return [
            command[index + 1]
            for index, value in enumerate(command)
            if value == "--mount-child"
        ]

    @staticmethod
    def _host(child: str) -> Path:
        value = child.removesuffix(",file")
        return Path(value.split(",", 1)[1].rsplit(",", 1)[0])

    def _run(
        self,
        *,
        guest_writes_toolcache: bool = False,
        guest_links_children: bool = False,
        guest_writes_settings: bool = False,
        cold_only: bool = False,
    ) -> list[list[str]]:
        launched: list[list[str]] = []
        children = self._children
        host = self._host
        captured: dict[str, tuple[int, int]] = {}

        def identity(path: Path) -> tuple[int, int]:
            status = path.stat()
            return status.st_dev, status.st_ino

        def guest(
            command: list[str], script: str, marker: bytes, **_kwargs: object
        ) -> None:
            launched.append(command)
            self.assertEqual(marker, microvm_tests.FILESYSTEM_SHARES_MARKER)
            self.assertIn("touch /run/nvx/shares/1/mutation", script)
            self.assertIn("ln /run/nvx/shares/1/seed /run/nvx/shares/0/linked", script)
            self.assertIn("ls /run/nvx/shares/3/secret.json", script)
            workspace, toolcache, data, settings, output = (
                host(child) for child in children(command)
            )
            (workspace / "from-guest").write_bytes(b"NVX-GUEST-WRITE\n")
            (workspace / "guest-directory").mkdir()
            with (data / "notes one.txt").open("ab") as notes:
                notes.write(b"NVX-GUEST-NOTE\n")
            output.write_bytes(b"NVX-GUEST-OUTPUT\n")
            if guest_writes_toolcache:
                (toolcache / "mutation").write_bytes(b"")
            if guest_links_children:
                (workspace / "linked").write_bytes(b"NVX-TOOLCACHE")
            if guest_writes_settings:
                with settings.open("ab") as file:
                    file.write(b"append\n")

        class FakeProcess:
            def __init__(self, command: list[str], _log_path: Path) -> None:
                launched.append(command)
                self.command = command

            def __enter__(self) -> "FakeProcess":
                return self

            def __exit__(self, *_exception: object) -> None:
                return None

            def wait_for(self, _marker: bytes, _timeout: float) -> None:
                return None

            def send_bytes(self, _data: bytes) -> None:
                return None

            def wait(self, _timeout: float) -> openvmm_process.OpenvmmProcessResult:
                command = self.command
                requested = children(command)
                denied = [
                    command[index + 1]
                    for index, value in enumerate(command)
                    if value == "--mount-deny"
                ]
                if "--snapshot-destination" in command:
                    snapshot = Path(
                        command[command.index("--snapshot-destination") + 1]
                    )
                    snapshot.mkdir()
                    for name in ("manifest.bin", "state.bin", "memory.bin"):
                        (snapshot / name).write_bytes(name.encode())
                    (host(requested[0]) / "journal").write_bytes(b"NVX-BEFORE")
                    host(requested[4]).write_bytes(b"NVX-FILE-BEFORE")
                    captured["settings"] = identity(host(requested[3]))
                    return openvmm_process.OpenvmmProcessResult(
                        0, b"NVX-FILESYSTEM-SHARES-BEFORE\n"
                    )
                if "--restore-snapshot" in command:
                    names = [child.split(",", 1)[0] for child in requested]
                    if "--mount" in command:
                        error = (
                            b"requires the --mount-aggregate and --mount-child options"
                        )
                    elif (
                        len(requested) != 5
                        or host(requested[0]).name != "workspace"
                        or names != ["0", "1", "2", "3", "4"]
                    ):
                        error = b"do not match the snapshot contract"
                    elif identity(host(requested[3])) != captured["settings"]:
                        error = (
                            b"restore-time filesystem root identity does not match "
                            b"the snapshot attachment"
                        )
                    else:
                        with (host(requested[0]) / "journal").open("ab") as journal:
                            journal.write(b"NVX-AFTER")
                        with host(requested[4]).open("ab") as output:
                            output.write(b"NVX-FILE-AFTER")
                        return openvmm_process.OpenvmmProcessResult(
                            0, b"NVX-FILESYSTEM-SHARES-AFTER\n"
                        )
                    return openvmm_process.OpenvmmProcessResult(1, error + b"\n")
                if command.count("--mount") == 2:
                    error = b"the argument '--mount' cannot be used multiple times"
                elif "--mount" in command and "--mount-aggregate" in command:
                    error = b"'--mount-aggregate' cannot be used with '--mount'"
                elif "--mount" in command:
                    error = b"microVM filesystem root is not a plain directory"
                elif any(
                    child.endswith(",file") and host(child).is_dir()
                    for child in requested
                ):
                    error = b"microVM filesystem root is not a regular file"
                elif any(
                    not child.endswith(",file") and host(child).is_file()
                    for child in requested
                ):
                    error = b"microVM filesystem root is not a plain directory"
                elif "secrets" in denied:
                    error = b"--mount-deny requires an absolute host path"
                elif any(Path(path).name == "settings.json" for path in denied):
                    error = b"--mount-child 3 exposes the file settings.json"
                else:
                    error = b"host paths must not overlap"
                return openvmm_process.OpenvmmProcessResult(2, error + b"\n")

        with (
            tempfile.TemporaryDirectory() as temporary,
            patch.object(microvm_tests, "run_guest_script", side_effect=guest),
            patch.object(microvm_tests, "OpenvmmProcess", FakeProcess),
            patch.object(microvm_tests, "assert_guest_symlink") as symlink,
        ):
            microvm_tests.run_filesystem_shares(
                Path("openvmm"),
                Path("kernel"),
                Path("initrd"),
                "kvm",
                memory_mib=128,
                timeout=40,
                output_dir=Path(temporary),
                cold_only=cold_only,
            )
        link, target = symlink.call_args.args
        self.assertEqual(
            (link.name, target), ("toolcache-seed", "/opt/hostedtoolcache/seed")
        )
        return launched

    def test_scenario_attaches_every_share_and_restores_them_in_order(self):
        launched = self._run()
        boot = launched[0]
        self.assertNotIn("--mount", boot)
        self.assertEqual(boot[boot.index("--mount-aggregate") + 1], "/run/nvx/shares")
        workspace, toolcache, data, settings, output = self._children(boot)
        self.assertTrue(workspace.startswith("0,") and workspace.endswith(",rw"))
        self.assertTrue(toolcache.startswith("1,") and toolcache.endswith(",ro"))
        self.assertTrue(data.startswith("2,") and data.endswith(",rw"))
        # The files are children of their own, without their directories,
        # which OpenVMM must find to be regular files.
        self.assertTrue(
            settings.startswith("3,") and settings.endswith("settings.json,ro,file")
        )
        self.assertTrue(
            output.startswith("4,") and output.endswith("output.txt,rw,file")
        )
        cmdline = boot[boot.index("--cmdline") + 1]
        self.assertIn(
            "nvx_share=0,/workspace,rw nvx_share=1,/opt/hostedtoolcache,ro "
            "nvx_share=2,/srv/data,rw nvx_share=3,/config/settings.json,ro,file "
            "nvx_share=4,/results/output.txt,rw,file",
            cmdline,
        )

        def policy(command: list[str], option: str) -> list[str]:
            return [
                Path(command[index + 1]).name
                for index, value in enumerate(command)
                if value == option
            ]

        # The data directory's root hides everything but two paths, one of
        # them writable, and each other share hides its own denied path.
        self.assertEqual(
            policy(boot, "--mount-deny"), ["data", "secrets", "credentials"]
        )
        self.assertEqual(policy(boot, "--mount-allow"), ["public", "notes one.txt"])
        self.assertEqual(policy(boot, "--mount-write"), ["notes one.txt"])

        # Nine invalid sets fail before boot, then a capture with every share,
        # four invalid restores, the restore with every share in order, and a
        # restore after the host replaced the read-only file.
        self.assertEqual(len(launched), 1 + 9 + 1 + 5 + 1)
        self.assertEqual(launched[1].count("--mount"), 2)
        self.assertEqual(len(self._children(launched[2])), 2)
        # A file inside a directory child, a directory with the `file` flag, a
        # file without it, a file as a lone share, and a file child named by a
        # policy path.
        inside = self._children(launched[3])
        self.assertEqual(self._host(inside[1]), self._host(settings))
        self.assertEqual(self._host(inside[0]), self._host(settings).parent)
        self.assertEqual(
            self._children(launched[4]),
            [f"0,{self._host(settings).parent},ro,file"],
        )
        self.assertEqual(self._children(launched[5]), [f"0,{self._host(settings)},ro"])
        self.assertTrue(
            launched[6][launched[6].index("--mount") + 1].endswith("settings.json,ro")
        )
        self.assertEqual(
            policy(launched[9], "--mount-deny")[-1], self._host(settings).name
        )
        capture = launched[10]
        self.assertIn("--snapshot-destination", capture)
        every = [workspace, toolcache, data, settings, output]
        self.assertEqual(self._children(capture), every)
        self.assertEqual(self._children(launched[11]), [workspace, toolcache])
        self.assertEqual(
            [self._host(child).name for child in self._children(launched[12])],
            ["toolcache", "workspace", "data", "settings.json", "output.txt"],
        )
        # Renaming a child, with the same host directory, mode, and order, is
        # enough to fail.
        self.assertEqual(
            self._children(launched[13]),
            [workspace, toolcache, data.replace("2,", "data,", 1), settings, output],
        )
        self.assertIn("--mount", launched[14])
        self.assertEqual(self._children(launched[15]), every)
        self.assertEqual(self._children(launched[16]), every)

    def test_scenario_rejects_a_write_to_the_read_only_share(self):
        with self.assertRaisesRegex(RuntimeError, "modified the read-only share"):
            self._run(guest_writes_toolcache=True)

    def test_scenario_rejects_a_write_to_the_read_only_file(self):
        with self.assertRaisesRegex(RuntimeError, "changed the shared files"):
            self._run(guest_writes_settings=True)

    def test_scenario_rejects_a_hard_link_between_children(self):
        with self.assertRaisesRegex(RuntimeError, "hard link joined two children"):
            self._run(guest_links_children=True)

    def test_scenario_is_a_default_correctness_scenario(self):
        self.assertIn("filesystem-shares", microvm_tests.MICROVM_TEST_SCENARIOS)
        for name in ("filesystem-shares.sh", "filesystem-shares-snapshot.sh"):
            script = microvm_tests._read_script(name)
            self.assertIn("nvx-exit 0", script)

    @unittest.skipUnless(os.name == "posix", "requires POSIX shell and file modes")
    def test_read_only_chmod_attempts_a_real_change_and_requires_its_refusal(self):
        shell = _posix_shell()
        if shell is None:
            self.skipTest("requires a POSIX shell")
        script = microvm_tests._read_script("filesystem-shares.sh")
        expect = script[
            script.index("expect_read_only() {") : script.index("\n\n# One virtio")
        ]
        check = script[
            script.index("readonly_mode=") : script.index(
                "[ ! -e /run/nvx/shares/0/secrets ]"
            )
        ]
        for mode, allows, message, mutates, status in (
            ("777", False, "Read-only file system", False, 0),
            ("444", False, "Read-only file system", False, 0),
            ("4755", False, "Read-only file system", False, 0),
            ("777", True, "", False, 77),
            ("777", False, "Permission denied", False, 78),
            ("777", False, "Read-only file system", True, 107),
        ):
            with self.subTest(
                mode=mode, allows=allows, message=message, mutates=mutates
            ):
                with tempfile.TemporaryDirectory() as temporary:
                    record = Path(temporary) / "requested-mode"
                    quoted = shlex.quote(record.as_posix())
                    controls = (
                        f"record={quoted}\n"
                        "stat() {\n"
                        f'  if [ "{int(mutates)}" = 1 ] && [ -f "$record" ]; then\n'
                        '    cat "$record"\n'
                        f"  else printf '%s\\n' {mode}; fi\n"
                        "}\n"
                        "chmod() {\n"
                        '  printf "%s\\n" "$1" >"$record"\n'
                        f'  if [ "$1" = "{mode}" ] || [ "{int(allows)}" = 1 ]; then return 0; fi\n'
                        f"  printf '%s\\n' {shlex.quote(message)} >&2\n"
                        "  return 1\n"
                        "}\n"
                    )
                    result = subprocess.run(
                        [
                            shell,
                            "-c",
                            'set -eu\nfail() { exit "$1"; }\n'
                            + expect
                            + "\n"
                            + controls
                            + check,
                        ],
                        capture_output=True,
                        text=True,
                        check=False,
                    )
                    self.assertEqual(result.returncode, status, result.stderr)
                    self.assertNotEqual(
                        int(record.read_text(encoding="utf-8").strip(), 8),
                        int(mode, 8),
                    )

    def test_cold_projection_retains_every_share_and_all_nine_preboot_refusals(self):
        launched = self._run(cold_only=True)
        self.assertEqual(len(launched), 10)
        self.assertTrue(
            all("--snapshot-destination" not in command for command in launched)
        )
        self.assertTrue(
            all("--restore-snapshot" not in command for command in launched)
        )
        with self.assertRaisesRegex(RuntimeError, "modified the read-only share"):
            self._run(cold_only=True, guest_writes_toolcache=True)


class FilesystemPolicyScenarioTests(unittest.TestCase):
    """The filesystem-policy scenario with OpenVMM and the guest simulated."""

    @staticmethod
    def _values(command: list[str], option: str) -> list[str]:
        return [
            command[index + 1] for index, value in enumerate(command) if value == option
        ]

    def _run(self, *, guest_writes_outside: bool = False) -> list[list[str]]:
        launched: list[list[str]] = []
        values = self._values

        def share_of(command: list[str]) -> Path:
            return Path(values(command, "--mount")[0].split(",", 2)[1])

        def guest(
            command: list[str], script: str, marker: bytes, **_kwargs: object
        ) -> None:
            launched.append(command)
            self.assertEqual(marker, microvm_tests.FILESYSTEM_POLICY_MARKER)
            self.assertIn("mount -t virtiofs microvm /mnt/second", script)
            share = share_of(command)
            (share / "out" / "from-guest").write_bytes(b"NVX-GUEST-WRITE\n")
            (share / "out" / "renamed").write_bytes(b"nested\n")
            with (share / "build.log").open("ab") as log:
                log.write(b"APPEND")
            if guest_writes_outside:
                (share / "logs" / "payloads" / "mutation").write_bytes(b"")

        class FakeProcess:
            def __init__(self, command: list[str], _log_path: Path) -> None:
                launched.append(command)
                self.command = command

            def __enter__(self) -> "FakeProcess":
                return self

            def __exit__(self, *_exception: object) -> None:
                return None

            def wait_for(self, _marker: bytes, _timeout: float) -> None:
                return None

            def send_bytes(self, _data: bytes) -> None:
                return None

            def wait(self, _timeout: float) -> openvmm_process.OpenvmmProcessResult:
                command = self.command
                share = share_of(command)
                policy = microvm_tests._policy_arguments(share)
                if "--snapshot-destination" in command:
                    snapshot = Path(
                        command[command.index("--snapshot-destination") + 1]
                    )
                    snapshot.mkdir()
                    for name in ("manifest.bin", "state.bin", "memory.bin"):
                        (snapshot / name).write_bytes(name.encode())
                    (share / "out" / "journal").write_bytes(b"NVX-BEFORE")
                    return openvmm_process.OpenvmmProcessResult(
                        0, b"NVX-FILESYSTEM-POLICY-BEFORE\n"
                    )
                if "--restore-snapshot" in command:
                    if tuple(command[-len(policy) :]) != policy:
                        return openvmm_process.OpenvmmProcessResult(
                            1,
                            b"restore-time filesystem access policy does not "
                            b"match the snapshot contract\n",
                        )
                    with (share / "out" / "journal").open("ab") as journal:
                        journal.write(b"NVX-AFTER")
                    return openvmm_process.OpenvmmProcessResult(
                        0, b"NVX-FILESYSTEM-POLICY-AFTER\n"
                    )
                writes = values(command, "--mount-write")
                if values(command, "--mount")[0].endswith(",ro"):
                    error = b"a read-only microVM filesystem cannot have writable paths"
                elif values(command, "--mount-allow"):
                    error = b"allowed path 'out' must be inside a denied path"
                elif values(command, "--mount-deny"):
                    error = b"writable path 'logs/gateway' is hidden by a denied path"
                elif len(writes) == 2:
                    error = b"microVM filesystem writable paths overlap"
                else:
                    error = b"writable path cannot be the complete filesystem export"
                return openvmm_process.OpenvmmProcessResult(2, error + b"\n")

        with (
            tempfile.TemporaryDirectory() as temporary,
            patch.object(microvm_tests, "run_guest_script", side_effect=guest),
            patch.object(microvm_tests, "OpenvmmProcess", FakeProcess),
            patch.object(microvm_tests, "assert_guest_symlink") as symlink,
        ):
            microvm_tests.run_filesystem_policy(
                Path("openvmm"),
                Path("kernel"),
                Path("initrd"),
                "kvm",
                memory_mib=128,
                timeout=40,
                output_dir=Path(temporary),
            )
        link, target = symlink.call_args.args
        self.assertEqual((link.name, target), ("seed-link", "../seed"))
        return launched

    def test_scenario_narrows_writes_and_restores_the_policy(self):
        launched = self._run()
        boot = launched[0]
        (mount,) = self._values(boot, "--mount")
        self.assertTrue(mount.startswith("/workspace,") and mount.endswith(",rw"))
        share = Path(mount.split(",", 2)[1])
        self.assertEqual(
            [
                Path(path).relative_to(share).as_posix()
                for path in self._values(boot, "--mount-deny")
            ],
            ["logs", "logs/payloads/private"],
        )
        self.assertEqual(
            [
                Path(path).relative_to(share).as_posix()
                for path in self._values(boot, "--mount-allow")
            ],
            ["logs/payloads"],
        )
        self.assertEqual(
            [
                Path(path).relative_to(share).as_posix()
                for path in self._values(boot, "--mount-write")
            ],
            ["out", "build.log"],
        )

        # Five invalid policies fail before boot, then a capture with the
        # policy, two restores with another policy, and the restore with it.
        self.assertEqual(len(launched), 1 + 5 + 1 + 3)
        capture = launched[6]
        self.assertIn("--snapshot-destination", capture)
        self.assertEqual(
            self._values(capture, "--mount-write"), self._values(boot, "--mount-write")
        )
        self.assertEqual(self._values(launched[7], "--mount-deny"), [])
        self.assertEqual(len(self._values(launched[8], "--mount-deny")), 1)
        self.assertEqual(
            self._values(launched[9], "--mount-allow"),
            self._values(boot, "--mount-allow"),
        )

    def test_scenario_rejects_a_write_outside_the_writable_paths(self):
        with self.assertRaisesRegex(RuntimeError, "outside its writable paths"):
            self._run(guest_writes_outside=True)

    def test_scenario_is_a_default_correctness_scenario(self):
        self.assertIn("filesystem-policy", microvm_tests.MICROVM_TEST_SCENARIOS)
        for name in ("filesystem-policy.sh", "filesystem-policy-snapshot.sh"):
            script = microvm_tests._read_script(name)
            self.assertIn("nvx-exit 0", script)


class FilesystemCommaPathsScenarioTests(unittest.TestCase):
    """The filesystem-comma-paths scenario with `nvx run` and the guest
    simulated."""

    @staticmethod
    def _values(command: list[str], option: str) -> list[str]:
        return [
            command[index + 1] for index, value in enumerate(command) if value == option
        ]

    def _run(
        self,
        *,
        guest_writes_read_only: bool = False,
        guest_skips_write: bool = False,
    ) -> list[tuple[list[str], str]]:
        launched: list[tuple[list[str], str]] = []

        def guest(
            command: list[str], script: str, marker: bytes, **kwargs: object
        ) -> None:
            launched.append((list(command), script))
            self.assertEqual(marker, microvm_tests.FILESYSTEM_COMMA_PATHS_MARKER)
            self.assertIs(kwargs["contain_process_tree"], True)
            for mount in self._values(command, "--mount"):
                # NVX and OpenVMM read the mode after the last comma.
                host, mode = mount.split(",", 1)[1].rsplit(",", 1)
                if mode == "rw" and not guest_skips_write:
                    (Path(host) / "from-guest").write_bytes(b"NVX-GUEST-WRITE\n")
                if mode == "ro" and guest_writes_read_only:
                    (Path(host) / "from-guest").write_bytes(b"")

        with (
            tempfile.TemporaryDirectory() as temporary,
            patch.object(microvm_tests, "run_guest_script", side_effect=guest),
            patch.object(nvx_cli, "require_binary", return_value=_FAKE_NVX),
        ):
            microvm_tests.run_filesystem_comma_paths(
                "kvm", memory_mib=128, timeout=1.0, output_dir=Path(temporary)
            )
        return launched

    def test_scenario_shares_each_directory_alone_and_both_together(self):
        launched = self._run()
        self.assertEqual(len(launched), 3)
        alpha = ("/mnt/alpha", "projects", "alpha,beta", "rw", "NVX-ALPHA-BETA")
        reports = ("/mnt/reports", "reports", "2026, final", "ro", "NVX-REPORTS")
        for (command, script), shares in zip(
            launched, ((alpha,), (reports,), (alpha, reports)), strict=True
        ):
            self.assertEqual(command[:4], _FAKE_PUBLIC_RUN)
            self.assertEqual(command[command.index("--hypervisor") + 1], "kvm")
            mounts = self._values(command, "--mount")
            denied = self._values(command, "--mount-deny")
            self.assertEqual(len(mounts), len(shares))
            for mount, deny, (target, parent, name, mode, seed) in zip(
                mounts, denied, shares, strict=True
            ):
                # Each value names the exact directory and ends in its mode,
                # beside the directory that the text before the last comma
                # names.
                self.assertTrue(mount.startswith(f"{target},"), mount)
                self.assertTrue(mount.endswith(f",{mode}"), mount)
                host = Path(mount[len(target) + 1 : -len(mode) - 1])
                self.assertEqual((host.parent.name, host.name), (parent, name))
                self.assertEqual(Path(deny), host / "secret")
                self.assertIn(f"{target}:{mode}:{seed}", script)
            export_mode = "rw" if any(share[3] == "rw" for share in shares) else "ro"
            self.assertIn("\naggregate=/run/nvx/hostfs/root\n", script)
            self.assertIn(f"\nexport_mode={export_mode}\n", script)
            self.assertIn('mount -o remount,rw "$aggregate"', script)
            self.assertIn('mount -o remount,bind,rw "$target"', script)
            self.assertNotIn("@", script)

    def test_scenario_rejects_a_write_to_the_read_only_directory(self):
        with self.assertRaisesRegex(RuntimeError, "changed more than"):
            self._run(guest_writes_read_only=True)

    def test_scenario_requires_the_write_to_the_read_write_directory(self):
        with self.assertRaisesRegex(RuntimeError, "changed more than"):
            self._run(guest_skips_write=True)

    def test_runner_dispatches_the_scenario_with_the_guest(self):
        def require(path: Path, _description: str) -> Path:
            return path

        with (
            tempfile.TemporaryDirectory() as temporary,
            patch.object(microvm_tests, "validate_openvmm_test_backend"),
            patch.object(microvm_tests, "require_file", side_effect=require),
            patch.object(microvm_tests, "run_filesystem_comma_paths") as scenario,
        ):
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "whp",
                    "--scenario",
                    "filesystem-comma-paths",
                    "--output-dir",
                    temporary,
                ]
            )
            self.assertEqual(microvm_tests.run(args), 0)
            scenario.assert_called_once_with(
                "whp",
                memory_mib=128,
                timeout=60.0,
                output_dir=Path(temporary),
                guest="alpine",
            )
        self.assertIn("filesystem-comma-paths", microvm_tests.MICROVM_TEST_SCENARIOS)
        script = microvm_tests._read_script("filesystem-comma-paths.sh.in")
        self.assertIn("nvx-exit 0", script)


if __name__ == "__main__":
    unittest.main()

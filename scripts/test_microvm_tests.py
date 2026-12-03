#!/usr/bin/env python3
# pyright: reportPrivateUsage=false

import io
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from contextlib import ExitStack, redirect_stdout
from pathlib import Path
from typing import Any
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
from microvm_testing import (
    read_report as _read_report,
)
from microvm_testing import (
    scenario_runners as _scenario_runners,
)
from nvx_tools import (  # noqa: E402
    common,
    microvm_durations,
    microvm_shards,
    microvm_tests,
    nvx_cli,
    openvmm_process,
)

# When this process loaded the tests, on the monotonic clock.
_LOADED = time.monotonic()


class GuestIdentityScriptTests(unittest.TestCase):
    def test_guest_identity_checks_fail_before_success_markers(self):
        descriptor = microvm_tests.guest_descriptor("ubuntu")
        with (
            patch.object(
                microvm_tests,
                "workload_boot_command",
                return_value=["openvmm"],
            ),
            patch.object(microvm_tests, "run_guest_script") as run_guest_script,
        ):
            for runner in (
                microvm_tests.run_guest_boot,
                microvm_tests.run_guest_identity,
            ):
                with self.subTest(runner=runner.__name__):
                    runner(
                        Path("openvmm"),
                        Path("kernel"),
                        Path("initrd"),
                        "whp",
                        descriptor,
                        memory_mib=256,
                        timeout=60,
                        log_path=Path("guest.log"),
                    )
                    self.assertTrue(
                        run_guest_script.call_args.args[1].startswith("set -e\n")
                    )
                    run_guest_script.reset_mock()


def _create_wsl_symlink(path: Path, target: str) -> None:
    """Create the WSL-style link that OpenVMM stores for a guest on Windows."""
    if sys.platform != "win32":
        raise unittest.SkipTest("WSL-style links exist only on Windows")
    import ctypes
    from ctypes import wintypes

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.CreateFileW.restype = wintypes.HANDLE
    kernel32.CreateFileW.argtypes = [
        wintypes.LPCWSTR,
        wintypes.DWORD,
        wintypes.DWORD,
        wintypes.LPVOID,
        wintypes.DWORD,
        wintypes.DWORD,
        wintypes.HANDLE,
    ]
    kernel32.DeviceIoControl.restype = wintypes.BOOL
    kernel32.DeviceIoControl.argtypes = [
        wintypes.HANDLE,
        wintypes.DWORD,
        wintypes.LPVOID,
        wintypes.DWORD,
        wintypes.LPVOID,
        wintypes.DWORD,
        ctypes.POINTER(wintypes.DWORD),
        wintypes.LPVOID,
    ]
    kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
    generic_write = 0x40000000
    create_new = 1
    open_reparse_point = 0x00200000
    fsctl_set_reparse_point = 0x000900A4
    handle = kernel32.CreateFileW(
        str(path), generic_write, 0, None, create_new, open_reparse_point, None
    )
    if handle in (None, wintypes.HANDLE(-1).value):
        raise ctypes.WinError(ctypes.get_last_error())
    try:
        # Version 2 of the LX link layout stores the UTF-8 target after a
        # 32-bit version field.
        data = (2).to_bytes(4, "little") + target.encode()
        reparse = (
            microvm_tests.IO_REPARSE_TAG_LX_SYMLINK.to_bytes(4, "little")
            + len(data).to_bytes(2, "little")
            + bytes(2)
            + data
        )
        buffer = ctypes.create_string_buffer(reparse, len(reparse))
        returned = wintypes.DWORD()
        if not kernel32.DeviceIoControl(
            handle,
            fsctl_set_reparse_point,
            buffer,
            len(reparse),
            None,
            0,
            ctypes.byref(returned),
            None,
        ):
            raise ctypes.WinError(ctypes.get_last_error())
    finally:
        kernel32.CloseHandle(handle)


class GuestSymlinkTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.target = self.root / "target"
        self.target.write_text("host data\n", encoding="utf-8")

    @unittest.skipIf(sys.platform == "win32", "Windows hosts store WSL-style links")
    def test_posix_link_must_keep_the_exact_target(self):
        link = self.root / "link"
        link.symlink_to("../target")
        microvm_tests.assert_guest_symlink(link, "../target")

        with self.assertRaisesRegex(RuntimeError, "does not point to"):
            microvm_tests.assert_guest_symlink(link, "target")
        with self.assertRaisesRegex(RuntimeError, "does not point to"):
            microvm_tests.assert_guest_symlink(self.target, "target")

    @unittest.skipUnless(sys.platform == "win32", "WSL-style links exist on Windows")
    def test_windows_link_must_be_an_inert_wsl_link(self):
        link = self.root / "link"
        _create_wsl_symlink(link, "../target")
        self.assertEqual(microvm_tests.read_wsl_symlink(link), b"../target")
        microvm_tests.assert_guest_symlink(link, "../target")

        with self.assertRaisesRegex(RuntimeError, "does not point to"):
            microvm_tests.assert_guest_symlink(link, "target")
        with self.assertRaisesRegex(RuntimeError, "not a WSL-style link"):
            microvm_tests.assert_guest_symlink(self.target, "target")
        followable = self.root / "followable"
        try:
            followable.symlink_to(self.target)
        except OSError as error:
            self.skipTest(f"NT symbolic links are unavailable: {error}")
        with self.assertRaisesRegex(RuntimeError, "not a WSL-style link"):
            microvm_tests.assert_guest_symlink(followable, str(self.target))


class FilesystemOwnerTests(unittest.TestCase):
    def test_identity_capabilities_come_from_ambient_or_bounding_sets(self):
        def status(ambient: int, bounding: int) -> str:
            return (
                "Name:\tpython3\nCapInh:\t0000000000000000\n"
                f"CapAmb:\t{ambient:016x}\nCapBnd:\t{bounding:016x}\n"
            )

        both = (1 << 6) | (1 << 7)
        inherited = microvm_tests.identity_capabilities_inherited
        self.assertEqual(inherited(status(both, both), root=False), (True, True))
        self.assertEqual(inherited(status(1 << 7, both), root=False), (True, False))
        self.assertEqual(inherited(status(1 << 6, both), root=False), (False, True))
        self.assertEqual(inherited(status(0, both), root=False), (False, False))
        self.assertEqual(inherited(status(0, both), root=True), (True, True))
        self.assertEqual(inherited(status(both, 1 << 6), root=True), (False, True))
        self.assertEqual(inherited(status(both, 1 << 7), root=True), (True, False))

    def test_other_groups_exclude_the_effective_gid(self):
        with (
            patch.object(microvm_tests.sys, "platform", "linux"),
            patch.object(microvm_tests.os, "getegid", create=True, return_value=1000),
            patch.object(
                microvm_tests.os,
                "getgroups",
                create=True,
                return_value=[27, 1000, 4, 27],
            ),
        ):
            self.assertEqual(microvm_tests.openvmm_other_groups(), [4, 27])

    def _render(
        self,
        owner: str,
        foreign: str,
        root_result: str,
        foreign_result: str,
        other_group: str,
        share: Path,
    ) -> str:
        return (
            microvm_tests._render_script(
                "filesystem-owner.sh.in",
                OWNER=owner,
                FOREIGN=foreign,
                OTHER_GROUP=other_group,
                ROOT_RESULT=root_result,
                FOREIGN_RESULT=foreign_result,
            )
            .replace("share=/mnt/share", f"share={share.as_posix()}")
            .replace("nvx-exit", "nvx_exit")
        )

    def _run_script(self, script: str, stubs: str) -> subprocess.CompletedProcess[str]:
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        return subprocess.run(
            [shell, "-s"],
            input='nvx_exit() { exit "$1"; }\n' + stubs + script,
            text=True,
            capture_output=True,
            timeout=10,
            check=False,
        )

    def _run_in_share(
        self,
        owner: str,
        foreign: str,
        results: tuple[str, str],
        stubs: str,
        *,
        other_group: str = "none",
        read_only: bool = False,
    ) -> tuple[subprocess.CompletedProcess[str], Path]:
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        share = Path(temporary.name)
        if read_only:
            share.chmod(0o500)
            self.addCleanup(share.chmod, 0o700)
        root_result, foreign_result = results
        script = self._render(
            owner, foreign, root_result, foreign_result, other_group, share
        )
        return self._run_script(script, stubs), share

    def test_script_checks_root_squash_and_both_foreign_results(self):
        if sys.platform != "linux":
            self.skipTest("the script uses Linux semantics")
        if os.geteuid() == 0:
            self.skipTest("root may chown and create device nodes")
        identity = f"{os.getuid()}:{os.getgid()}"

        # Without privilege, setpriv itself fails with EPERM, as OpenVMM does.
        denied, share = self._run_in_share(
            identity,
            "4242:4242",
            ("owned", "denied"),
            'setpriv() { echo "setpriv: Operation not permitted" >&2; return 1; }\n',
        )
        self.assertEqual(denied.returncode, 0, denied.stdout + denied.stderr)
        self.assertIn("NVX-FILESYSTEM-OWNER-OK", denied.stdout)
        self.assertTrue((share / "root-file").stat().st_mode & 0o4000)
        self.assertFalse((share / "foreign").exists())

        wrong_error, _ = self._run_in_share(
            identity,
            "4242:4242",
            ("owned", "denied"),
            'setpriv() { echo "Permission denied" >&2; return 1; }\n',
        )
        self.assertNotEqual(wrong_error.returncode, 0)
        self.assertNotIn("NVX-FILESYSTEM-OWNER-OK", wrong_error.stdout)

        wrong_owner, _ = self._run_in_share(
            "4242:4242", "4243:4243", ("owned", "denied"), "setpriv() { return 1; }\n"
        )
        self.assertEqual(wrong_owner.returncode, 100, wrong_owner.stdout)

        # Squashed root must not give a file one of OpenVMM's other groups.
        regrouped, _ = self._run_in_share(
            identity,
            "4242:4242",
            ("owned", "denied"),
            "chgrp() { return 0; }\nsetpriv() { return 1; }\n",
            other_group="4444",
        )
        self.assertEqual(regrouped.returncode, 119, regrouped.stdout)

        # The foreign caller here is this test's own identity, which may chown
        # to itself, so stub chown as the squashed root identity sees it.
        owned, share = self._run_in_share(
            identity,
            identity,
            ("owned", "owned"),
            "chown() { return 1; }\n"
            'setpriv() { while [ "$1" != -- ]; do shift; done; shift; "$@"; }\n',
        )
        self.assertEqual(owned.returncode, 0, owned.stdout + owned.stderr)
        self.assertTrue((share / "foreign" / "nested" / "file").is_file())
        self.assertEqual((share / "foreign").stat().st_mode & 0o777, 0o777)

    def test_script_requires_guest_root_to_fail_closed_when_denied(self):
        if sys.platform != "linux":
            self.skipTest("the script uses Linux semantics")
        if os.geteuid() == 0:
            self.skipTest("root may write to a read-only directory")
        identity = f"{os.getuid()}:{os.getgid()}"
        setpriv = (
            'setpriv() { echo "setpriv: Operation not permitted" >&2; return 1; }\n'
        )

        def stat(message: str) -> str:
            return f'stat() {{ echo "stat: {message}" >&2; return 1; }}\n'

        def run(
            stubs: str, *, read_only: bool = True
        ) -> tuple[subprocess.CompletedProcess[str], Path]:
            return self._run_in_share(
                identity,
                "4242:4242",
                ("denied", "denied"),
                setpriv + stubs,
                read_only=read_only,
            )

        # OpenVMM fails every request with EPERM, so nothing reaches the share.
        denied, share = run(stat("Operation not permitted"))
        self.assertEqual(denied.returncode, 0, denied.stdout + denied.stderr)
        self.assertIn("NVX-FILESYSTEM-OWNER-OK", denied.stdout)
        self.assertEqual(list(share.iterdir()), [])

        wrong_error, _ = run(stat("Permission denied"))
        self.assertEqual(wrong_error.returncode, 121, wrong_error.stdout)
        readable, _ = run("")
        self.assertEqual(readable.returncode, 120, readable.stdout)
        writable, _ = run(stat("Operation not permitted"), read_only=False)
        self.assertEqual(writable.returncode, 122, writable.stdout)

    def test_scenario_runs_as_caller_and_checks_host_ownership(self):
        if sys.platform == "linux":
            if os.geteuid() == 0:
                self.skipTest("root would chown the share to another owner")
        scripts: list[str] = []

        def guest(command: list[str], script: str, *_args: object, **_kwargs: object):
            scripts.append(script)
            mount = command[command.index("--mount") + 1]
            share = Path(mount.split(",")[1])
            (share / "root-file").write_text("root\n", encoding="utf-8")
            (share / "root-file").chmod(0o4755)
            (share / "root-directory").mkdir()

        with (
            tempfile.TemporaryDirectory() as temporary,
            patch.object(microvm_tests, "run_guest_script", side_effect=guest) as run,
            patch.object(microvm_tests, "OpenvmmProcess") as process,
            patch.object(
                microvm_tests,
                "openvmm_inherits_identity_capabilities",
                return_value=(False, False),
            ),
            patch.object(microvm_tests, "openvmm_other_groups", return_value=[]),
        ):
            expected = (
                b"must not be owned by UID 0 or GID 0"
                if sys.platform == "linux"
                else b"--mount-owner caller requires a Linux host"
            )
            process.return_value.__enter__.return_value.wait.return_value = (
                openvmm_process.OpenvmmProcessResult(2, expected + b"\n")
            )
            microvm_tests.run_filesystem_owner(
                Path("openvmm"),
                Path("kernel"),
                Path("initrd"),
                "kvm" if sys.platform == "linux" else "whp",
                memory_mib=128,
                timeout=40,
                output_dir=Path(temporary),
            )

        commands = [call.args[0] for call in run.call_args_list] + [
            call.args[0] for call in process.call_args_list
        ]
        self.assertTrue(commands)
        for command in commands:
            self.assertEqual(command[command.index("--mount-owner") + 1], "caller")
        if sys.platform != "linux":
            run.assert_not_called()
            self.assertEqual(process.call_count, 1)
            return
        self.assertEqual(len(scripts), 1)
        self.assertIn(f"owner={os.getuid()}:{os.getgid()}", scripts[0])
        self.assertIn("case owned in", scripts[0])
        self.assertIn("case denied in", scripts[0])
        self.assertIn("other_group=none", scripts[0])
        rejected = process.call_args_list[-1].args[0]
        self.assertEqual(rejected[rejected.index("--mount") + 1], "/mnt/share,/,ro")

    def test_scenario_requires_every_caller_to_fail_without_dropping_groups(self):
        if sys.platform != "linux":
            self.skipTest("caller ownership requires a Linux host")
        if os.geteuid() == 0:
            self.skipTest("root would chown the share to another owner")
        scripts: list[str] = []

        def run_scenario(*, guest_writes: bool) -> None:
            def guest(
                command: list[str], script: str, *_args: object, **_kwargs: object
            ):
                scripts.append(script)
                if guest_writes:
                    mount = command[command.index("--mount") + 1]
                    share = Path(mount.split(",")[1])
                    (share / "root-file").write_text("root\n", encoding="utf-8")

            with (
                tempfile.TemporaryDirectory() as temporary,
                patch.object(microvm_tests, "run_guest_script", side_effect=guest),
                patch.object(microvm_tests, "OpenvmmProcess") as process,
                patch.object(
                    microvm_tests,
                    "openvmm_inherits_identity_capabilities",
                    return_value=(False, False),
                ),
                patch.object(
                    microvm_tests, "openvmm_other_groups", return_value=[4444]
                ),
            ):
                process.return_value.__enter__.return_value.wait.return_value = (
                    openvmm_process.OpenvmmProcessResult(
                        2, b"must not be owned by UID 0 or GID 0\n"
                    )
                )
                microvm_tests.run_filesystem_owner(
                    Path("openvmm"),
                    Path("kernel"),
                    Path("initrd"),
                    "kvm",
                    memory_mib=128,
                    timeout=40,
                    output_dir=Path(temporary),
                )

        run_scenario(guest_writes=False)
        self.assertNotIn("case owned in", scripts[0])
        self.assertEqual(scripts[0].count("case denied in"), 2)
        self.assertIn("other_group=4444", scripts[0])
        with self.assertRaisesRegex(
            RuntimeError, "cannot drop its supplementary groups"
        ):
            run_scenario(guest_writes=True)

    def test_expectations_derive_guest_root_from_each_capability(self):
        expect = microvm_tests.filesystem_owner_expectations
        cases: list[
            tuple[
                tuple[int, int],
                tuple[int, int],
                tuple[bool, bool],
                list[int],
                tuple[bool, bool],
            ]
        ] = [
            # (export, openvmm, (cap_setuid, cap_setgid), groups, (root, foreign))
            # Export owned by OpenVMM's own identity.
            ((1000, 1000), (1000, 1000), (False, False), [4444], (False, False)),
            ((1000, 1000), (1000, 1000), (False, True), [4444], (True, False)),
            ((1000, 1000), (1000, 1000), (True, False), [4444], (False, False)),
            ((1000, 1000), (1000, 1000), (True, True), [4444], (True, True)),
            ((1000, 1000), (1000, 1000), (False, False), [], (True, False)),
            ((1000, 1000), (1000, 1000), (False, True), [], (True, False)),
            ((1000, 1000), (1000, 1000), (True, False), [], (True, False)),
            ((1000, 1000), (1000, 1000), (True, True), [], (True, True)),
            # Export owned by 65533:65533 while OpenVMM runs as root.
            ((65533, 65533), (0, 0), (False, False), [4444], (False, False)),
            ((65533, 65533), (0, 0), (False, True), [4444], (False, False)),
            ((65533, 65533), (0, 0), (True, False), [4444], (False, False)),
            ((65533, 65533), (0, 0), (True, True), [4444], (True, True)),
            ((65533, 65533), (0, 0), (False, False), [], (False, False)),
            ((65533, 65533), (0, 0), (False, True), [], (False, False)),
            ((65533, 65533), (0, 0), (True, False), [], (False, False)),
            ((65533, 65533), (0, 0), (True, True), [], (True, True)),
            # Only the export UID differs from OpenVMM's.
            ((65533, 1000), (1000, 1000), (False, False), [4444], (False, False)),
            ((65533, 1000), (1000, 1000), (False, True), [4444], (False, False)),
            ((65533, 1000), (1000, 1000), (True, False), [4444], (False, False)),
            ((65533, 1000), (1000, 1000), (True, True), [4444], (True, True)),
            ((65533, 1000), (1000, 1000), (False, False), [], (False, False)),
            ((65533, 1000), (1000, 1000), (False, True), [], (False, False)),
            ((65533, 1000), (1000, 1000), (True, False), [], (True, False)),
            ((65533, 1000), (1000, 1000), (True, True), [], (True, True)),
            # Only the export GID differs from OpenVMM's.
            ((1000, 65533), (1000, 1000), (False, False), [4444], (False, False)),
            ((1000, 65533), (1000, 1000), (False, True), [4444], (True, False)),
            ((1000, 65533), (1000, 1000), (True, False), [4444], (False, False)),
            ((1000, 65533), (1000, 1000), (True, True), [4444], (True, True)),
            ((1000, 65533), (1000, 1000), (False, False), [], (False, False)),
            ((1000, 65533), (1000, 1000), (False, True), [], (True, False)),
            ((1000, 65533), (1000, 1000), (True, False), [], (False, False)),
            ((1000, 65533), (1000, 1000), (True, True), [], (True, True)),
        ]
        for export, openvmm, caps, groups, expected in cases:
            with self.subTest(export=export, openvmm=openvmm, caps=caps, groups=groups):
                self.assertEqual(
                    expect(
                        export_uid=export[0],
                        export_gid=export[1],
                        openvmm_uid=openvmm[0],
                        openvmm_gid=openvmm[1],
                        cap_setuid=caps[0],
                        cap_setgid=caps[1],
                        supplementary_groups=groups,
                    ),
                    expected,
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


class DurationReportTests(unittest.TestCase):
    # 2027-01-15T08:00:00Z on the wall clock, which the tests' monotonic
    # clock reads as 100.
    EPOCH = 1_800_000_000.0
    GITHUB = {
        "GITHUB_ACTIONS": "true",
        "GITHUB_REPOSITORY": "microsoft/nvx",
        "GITHUB_WORKFLOW": "CI",
        "GITHUB_RUN_ID": "39585909588",
        "GITHUB_RUN_ATTEMPT": "2",
        "GITHUB_JOB": "test",
        "GITHUB_EVENT_NAME": "pull_request",
        "GITHUB_REF": "refs/pull/694/merge",
        "GITHUB_SHA": "919a774c6" + "0" * 31,
        "RUNNER_NAME": "azure-kvm-2",
        "RUNNER_OS": "Linux",
    }

    def _report(
        self, path: Path, readings: list[float]
    ) -> microvm_durations.DurationReport:
        """Open a report on a run that started at 100 on a clock that
        returns `readings`, the first when the report opens."""
        return microvm_durations.DurationReport(
            path,
            backend="kvm",
            guest="alpine",
            kernel="debug",
            processors=[1, 8, 1],
            scenarios=("smp", "lifecycle"),
            clock=iter(readings).__next__,
            wall_clock=lambda: self.EPOCH + readings[0] - 100,
            started=100.0,
        )

    def test_spans_cover_the_run_from_the_process_start_without_gaps(self):
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / microvm_durations.REPORT_NAME
            written: list[int] = []
            with (
                patch.dict(os.environ, self.GITHUB),
                redirect_stdout(io.StringIO()) as stdout,
            ):
                with self._report(path, [101.5, 102, 105.25, 110, 110.5]) as report:
                    # Each record is on disk as soon as its span ends.
                    written.append(len(_read_report(path)))
                    report.start("smp", "Running smp", processors=[8, 8])
                    written.append(len(_read_report(path)))
                    report.start("lifecycle", "Running lifecycle")
                    written.append(len(_read_report(path)))
                    report.finish()
                    written.append(len(_read_report(path)))
            records = _read_report(path)
            raw = path.read_bytes()

        self.assertEqual(written, [1, 2, 3, 4])
        self.assertNotIn(b"\r", raw)
        self.assertEqual(stdout.getvalue(), "Running smp\nRunning lifecycle\n")
        dimensions = {"guest": "alpine", "backend": "kvm", "kernel": "debug"}
        passed = {"outcome": "passed", "error": None}
        self.assertEqual(
            records,
            [
                {
                    "record": "run",
                    "schema": "nvx-microvm-durations",
                    "schema_version": 1,
                    "started_at": "2027-01-15T08:00:00.000Z",
                    **dimensions,
                    "processors": [1, 8],
                    "scenarios": ["smp", "lifecycle"],
                    "github": {
                        "repository": "microsoft/nvx",
                        "workflow": "CI",
                        "run_id": "39585909588",
                        "run_attempt": "2",
                        "job": "test",
                        "event_name": "pull_request",
                        "ref": "refs/pull/694/merge",
                        "sha": self.GITHUB["GITHUB_SHA"],
                        "runner_name": "azure-kvm-2",
                        "runner_os": "Linux",
                    },
                },
                {
                    "record": "setup",
                    "started_at": "2027-01-15T08:00:00.000Z",
                    "seconds": 2.0,
                    **passed,
                },
                {
                    "record": "scenario",
                    "scenario": "smp",
                    **dimensions,
                    "processors": [8],
                    "started_at": "2027-01-15T08:00:02.000Z",
                    "seconds": 3.25,
                    **passed,
                },
                {
                    "record": "scenario",
                    "scenario": "lifecycle",
                    **dimensions,
                    "processors": None,
                    "started_at": "2027-01-15T08:00:05.250Z",
                    "seconds": 4.75,
                    **passed,
                },
                {
                    "record": "teardown",
                    "started_at": "2027-01-15T08:00:10.000Z",
                    "seconds": 0.5,
                    **passed,
                },
            ],
        )
        self.assertEqual(sum(record["seconds"] for record in records[1:]), 10.5)

    def test_a_failure_ends_its_scenario_and_the_run(self):
        for error, outcome, message in (
            (RuntimeError("no marker\nin the log"), "failed", None),
            (TimeoutError(), "failed", "TimeoutError"),
            (RuntimeError("x" * 5000), "failed", "RuntimeError: " + "x" * 986),
            (KeyboardInterrupt(), "interrupted", None),
        ):
            with (
                self.subTest(error=type(error).__name__),
                tempfile.TemporaryDirectory() as temporary,
            ):
                path = Path(temporary) / microvm_durations.REPORT_NAME
                with (
                    redirect_stdout(io.StringIO()),
                    self.assertRaises(type(error)) as raised,
                    self._report(path, [101, 102, 103, 104, 105]) as report,
                ):
                    report.start("smp", "Running smp", processors=[1])
                    report.start("lifecycle", "Running lifecycle")
                    raise error
                records = _read_report(path)
                self.assertIs(raised.exception, error)
                if message is None and outcome == "failed":
                    message = f"RuntimeError: {error}"
                self.assertEqual(
                    [
                        (record["record"], record.get("scenario"), record["seconds"])
                        for record in records[1:]
                    ],
                    [
                        ("setup", None, 2),
                        ("scenario", "smp", 1),
                        ("scenario", "lifecycle", 1),
                        ("teardown", None, 1),
                    ],
                )
                self.assertEqual(
                    [(record["outcome"], record["error"]) for record in records[1:]],
                    [
                        ("passed", None),
                        ("passed", None),
                        (outcome, message),
                        (outcome, message),
                    ],
                )
                self.assertLessEqual(
                    len(records[-1]["error"] or ""),
                    microvm_durations.ERROR_CHARACTERS,
                )

    def test_a_failure_before_the_first_scenario_ends_the_setup(self):
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / microvm_durations.REPORT_NAME
            with (
                self.assertRaisesRegex(ValueError, "no counts"),
                self._report(path, [101, 102, 103]),
            ):
                raise ValueError("no counts")
            records = _read_report(path)
        self.assertEqual(
            [
                (record["record"], record["seconds"], record["outcome"])
                for record in records[1:]
            ],
            [("setup", 2, "failed"), ("teardown", 1, "failed")],
        )

    def test_a_run_without_scenarios_has_only_setup_and_teardown(self):
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / microvm_durations.REPORT_NAME
            with self._report(path, [101, 102, 103]) as report:
                report.finish()
            records = _read_report(path)
        self.assertEqual(
            [
                (record["record"], record["seconds"], record["outcome"])
                for record in records[1:]
            ],
            [("setup", 2, "passed"), ("teardown", 1, "passed")],
        )

    def test_a_report_replaces_the_previous_runs_report(self):
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / microvm_durations.REPORT_NAME
            path.write_text('{"record":"stale"}\n' * 3, encoding="utf-8")
            with self._report(path, [101, 102, 103]) as report:
                report.finish()
            records = _read_report(path)
        self.assertEqual(
            [record["record"] for record in records], ["run", "setup", "teardown"]
        )

    def test_a_report_that_cannot_end_keeps_the_runs_own_error(self):
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary) / "logs"
            directory.mkdir()
            path = directory / microvm_durations.REPORT_NAME
            with (
                redirect_stdout(io.StringIO()),
                patch("sys.stderr", new_callable=io.StringIO) as stderr,
                self.assertRaisesRegex(RuntimeError, "no marker"),
                self._report(path, [101, 102, 103, 104]) as report,
            ):
                report.start("smp", "Running smp")
                shutil.rmtree(directory)
                raise RuntimeError("no marker")
            self.assertIn(f"warning: could not complete {path}: ", stderr.getvalue())
            # Without an error of the run's own, the report's error stands.
            directory.mkdir()
            with (
                self.assertRaises(OSError),
                self._report(path, [101, 102]),
            ):
                shutil.rmtree(directory)

    def test_github_identifies_the_job_only_in_github_actions(self):
        self.assertIsNone(microvm_durations.github_job({}))
        self.assertIsNone(
            microvm_durations.github_job({**self.GITHUB, "GITHUB_ACTIONS": "false"})
        )
        self.assertEqual(
            microvm_durations.github_job(
                {"GITHUB_ACTIONS": "true", "GITHUB_RUN_ID": "39585909588"}
            ),
            {
                name: "39585909588" if name == "run_id" else None
                for name, _ in common.GITHUB_VARIABLES
            },
        )

    def test_proc_start_follows_any_command_name(self):
        # The command name may hold spaces and parentheses; starttime is the
        # 22nd field.
        fields = ["S", *map(str, range(4, 22)), "4321", *["0"] * 30]
        stat = "1234 (nvx) (python 3) " + " ".join(fields) + "\n"
        self.assertEqual(microvm_durations.proc_start_seconds(stat, 100), 43.21)

    @unittest.skipUnless(sys.platform in ("linux", "win32"), "needs Linux or Windows")
    def test_process_age_counts_from_the_process_start(self):
        loaded = time.monotonic() - _LOADED
        age = microvm_durations.process_age_seconds()
        assert age is not None
        # The process started before it loaded the tests, and not long ago.
        self.assertGreaterEqual(age, loaded)
        self.assertLess(age, 24 * 3600)


def _write_durations(
    path: Path,
    backend: str,
    executions: list[tuple[str, float, str]],
    *,
    guest: str = "alpine",
    kernel: str = "default",
    processors: list[int] | None = None,
    run: str | None = "39792079980-1",
    teardown: bool = True,
) -> Path:
    """Write a scenario duration report of (scenario, seconds, outcome)
    executions, as test-microvm writes it."""
    run_id, _, attempt = (run or "").partition("-")
    records: list[dict[str, object]] = [
        {
            "record": "run",
            "schema": microvm_durations.SCHEMA,
            "schema_version": microvm_durations.SCHEMA_VERSION,
            "started_at": "2026-10-22T14:10:03.792Z",
            "guest": guest,
            "backend": backend,
            "kernel": kernel,
            "processors": [1, 2, 4, 8] if processors is None else processors,
            "scenarios": list(dict.fromkeys(name for name, _, _ in executions)),
            "github": (
                None
                if run is None
                else {"run_id": run_id, "run_attempt": attempt, "job": "test"}
            ),
        },
        {"record": "setup", "seconds": 0.25, "outcome": "passed", "error": None},
        *(
            {
                "record": "scenario",
                "scenario": name,
                "guest": guest,
                "backend": backend,
                "kernel": kernel,
                "seconds": seconds,
                "outcome": outcome,
                "error": None,
            }
            for name, seconds, outcome in executions
        ),
    ]
    if teardown:
        records.append(
            {"record": "teardown", "seconds": 0.1, "outcome": "passed", "error": None}
        )
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        "".join(json.dumps(record) + "\n" for record in records), encoding="utf-8"
    )
    return path


class MicrovmShardTests(unittest.TestCase):
    """The checked-in partition of the default suite into the shards that CI
    runs in parallel, the planner that writes it, and test-microvm --shard
    (#696)."""

    def _replace(
        self, backend: str, shards: tuple[tuple[str, ...], ...]
    ) -> microvm_shards.Partition:
        """Return the checked-in partition with other shards of a backend."""
        partition = microvm_shards.load_partition()
        old = partition.backends[backend]
        return microvm_shards.Partition(
            partition.runs,
            {
                **partition.backends,
                backend: microvm_shards.BackendShards(old.seconds, shards),
            },
        )

    def _run_shard(
        self,
        output: Path,
        *options: str,
        partition: microvm_shards.Partition | None = None,
    ) -> list[str]:
        """Run test-microvm with every scenario stubbed, and return the
        scenarios that its report times."""
        args = nvx.parse_args(["test-microvm", *options, "--output-dir", str(output)])

        def require(path: Path, _description: str) -> Path:
            return path

        with ExitStack() as stack:
            stack.enter_context(
                patch.object(microvm_tests, "validate_openvmm_test_backend")
            )
            stack.enter_context(
                patch.object(microvm_tests, "require_file", side_effect=require)
            )
            runners = [
                stack.enter_context(patch.object(microvm_tests, name))
                for name in _scenario_runners()
            ]
            if partition is not None:
                stack.enter_context(
                    patch.object(
                        microvm_tests, "load_partition", return_value=partition
                    )
                )
            stack.enter_context(redirect_stdout(io.StringIO()))
            self.assertEqual(microvm_tests.run(args), 0)
            self.assertTrue(any(runner.called for runner in runners))
        records = _read_report(output / microvm_durations.REPORT_NAME)
        executed = {
            record["scenario"] for record in records if record["record"] == "scenario"
        }
        self.assertEqual(executed, set(records[0]["scenarios"]))
        return records[0]["scenarios"]

    def test_partition_puts_each_default_scenario_in_one_shard_of_each_backend(
        self,
    ):
        partition = microvm_shards.load_partition()
        suite = microvm_tests.default_suite()
        self.assertEqual(microvm_shards.partition_problems(partition, suite), [])
        self.assertEqual(tuple(partition.backends), microvm_tests.OPENVMM_TEST_BACKENDS)
        self.assertTrue(partition.runs)
        for backend, shards in partition.backends.items():
            with self.subTest(backend=backend):
                self.assertGreaterEqual(len(shards.shards), 2)
                self.assertTrue(all(shards.shards))
                self.assertEqual(
                    sorted(scenario for shard in shards.shards for scenario in shard),
                    sorted(suite),
                )
                self.assertEqual(set(shards.seconds), set(suite))

    def test_partition_is_the_balanced_plan_of_its_durations(self):
        # The file is the planner's output for its own durations: no move or
        # swap shortens a longest shard by MINIMUM_GAIN_TENTHS, and each
        # shard's duration is the sum of its scenarios'.
        partition = microvm_shards.load_partition()
        self.assertEqual(
            microvm_shards.PARTITION_PATH.read_text(encoding="utf-8"),
            microvm_shards.partition_json(partition),
        )
        self.assertEqual(
            microvm_shards.plan_partition(
                partition,
                microvm_tests.default_suite(),
                samples={},
                runs=(),
                estimates={},
                counts={},
            ),
            partition,
        )

    def test_a_default_run_selects_the_default_suite_and_the_public_scenarios(self):
        # CI runs the public sandbox scenarios beside the Ubuntu artifacts that
        # they read, in its guest and sandbox jobs, and the rest of a default
        # run in the shards of the default suite.
        with tempfile.TemporaryDirectory() as temporary:
            selected = self._run_shard(Path(temporary), "--backend", "kvm")
        self.assertEqual(selected, list(microvm_tests.MICROVM_TEST_SCENARIOS))
        self.assertEqual(
            set(selected) - set(microvm_tests.default_suite()),
            microvm_tests.PUBLIC_SANDBOX_SCENARIOS,
        )
        self.assertIn("managed-exec-config", selected)
        self.assertNotIn("smp-lapic", selected)

    def test_shards_run_each_default_scenario_once_on_each_backend(self):
        partition = microvm_shards.load_partition()
        suite = microvm_tests.default_suite()
        for backend, shards in partition.backends.items():
            ran: list[str] = []
            for index, shard in enumerate(shards.shards, 1):
                spec = f"{index}/{len(shards.shards)}"
                with (
                    self.subTest(backend=backend, shard=spec),
                    tempfile.TemporaryDirectory() as temporary,
                ):
                    selected = self._run_shard(
                        Path(temporary), "--backend", backend, "--shard", spec
                    )
                    # In suite order, as an unsharded run orders them.
                    self.assertEqual(
                        selected, [scenario for scenario in suite if scenario in shard]
                    )
                    ran.extend(selected)
            with self.subTest(backend=backend):
                self.assertEqual(sorted(ran), sorted(suite))

    def test_shard_fails_before_any_scenario_unless_each_is_in_one_shard(self):
        partition = microvm_shards.load_partition()
        first, second, *_ = partition.backends["kvm"].shards
        scenarios = microvm_tests.MICROVM_TEST_SCENARIOS
        cases: list[tuple[str, dict[str, Any], str, str]] = [
            # A new default scenario that no shard runs.
            (
                "new scenario",
                {"scenarios": (*scenarios, "brand-new")},
                "1/2",
                r"kvm: brand-new is in no shard; .*whp: brand-new is in no shard",
            ),
            # A scenario that a change removes but a shard still lists.
            (
                "removed scenario",
                {"scenarios": tuple(s for s in scenarios if s != "lifecycle")},
                "1/2",
                r"kvm: lifecycle is not a default scenario",
            ),
            (
                "scenario in two shards",
                {"partition": self._replace("kvm", (first, (*second, first[0])))},
                "2/2",
                rf"kvm: {first[0]} is in more than one shard: 1, 2",
            ),
            (
                "scenario in no shard",
                {"partition": self._replace("kvm", (first[1:], second))},
                "1/2",
                rf"kvm: {first[0]} is in no shard",
            ),
            (
                "empty shard",
                {"partition": self._replace("kvm", (first, second, ()))},
                "1/3",
                r"kvm shard 3 is empty",
            ),
            # CI runs fewer or more jobs than the backend has shards.
            ("fewer jobs", {}, "1/1", r"splits the kvm suite into 2 shards, but"),
            ("more jobs", {}, "3/3", r"this run is shard 3 of 3"),
        ]

        def require(path: Path, _description: str) -> Path:
            return path

        for name, changes, spec, message in cases:
            with (
                self.subTest(case=name),
                tempfile.TemporaryDirectory() as temporary,
                ExitStack() as stack,
            ):
                if "scenarios" in changes:
                    stack.enter_context(
                        patch.object(
                            microvm_tests,
                            "MICROVM_TEST_SCENARIOS",
                            changes["scenarios"],
                        )
                    )
                if "partition" in changes:
                    stack.enter_context(
                        patch.object(
                            microvm_tests,
                            "load_partition",
                            return_value=changes["partition"],
                        )
                    )
                stack.enter_context(
                    patch.object(microvm_tests, "validate_openvmm_test_backend")
                )
                stack.enter_context(
                    patch.object(microvm_tests, "require_file", side_effect=require)
                )
                runners = [
                    stack.enter_context(patch.object(microvm_tests, runner))
                    for runner in _scenario_runners()
                ]
                args = nvx.parse_args(
                    [
                        "test-microvm",
                        "--backend",
                        "kvm",
                        "--shard",
                        spec,
                        "--output-dir",
                        temporary,
                    ]
                )
                with self.assertRaisesRegex(common.ScriptError, message) as raised:
                    microvm_tests.run(args)
                self.assertFalse(any(runner.called for runner in runners))
                self.assertFalse(
                    (Path(temporary) / microvm_durations.REPORT_NAME).exists()
                )
                if spec != "1/1" and spec != "3/3":
                    self.assertIn("plan-microvm-shards", str(raised.exception))

    def test_shard_takes_only_the_default_alpine_suite(self):
        for options in (
            ("--scenario", "smp"),
            ("--debug-kernel",),
            ("--guest", "ubuntu"),
        ):
            with self.subTest(options=options):
                args = nvx.parse_args(
                    ["test-microvm", "--backend", "kvm", "--shard", "1/2", *options]
                )
                with (
                    patch.object(microvm_tests, "validate_openvmm_test_backend"),
                    patch.object(microvm_tests, "require_file") as require,
                    self.assertRaisesRegex(
                        common.ScriptError, "--shard runs a shard of the default"
                    ),
                ):
                    microvm_tests.run(args)
                require.assert_not_called()
        self.assertEqual(
            nvx.parse_args(
                ["test-microvm", "--backend", "whp", "--shard", "2/2"]
            ).shard,
            (2, 2),
        )
        self.assertIsNone(nvx.parse_args(["test-microvm", "--backend", "whp"]).shard)
        for value in ("0/2", "3/2", "1", "1/0", "a/b", "1/2/3", "", "01/2"):
            with (
                self.subTest(value=value),
                self.assertRaises(SystemExit),
                patch("sys.stderr", new_callable=io.StringIO),
            ):
                nvx.parse_args(["test-microvm", "--backend", "kvm", "--shard", value])

    def test_plan_balances_the_shards_of_the_previous_partition(self):
        seconds = {"a": 10.0, "b": 9.0, "c": 2.0, "d": 1.0}
        # The best change swaps a and c, which ties with swapping b and d.
        self.assertEqual(
            microvm_shards.plan_shards(seconds, 2, [("a", "b"), ("c", "d")]),
            (("b", "c"), ("a", "d")),
        )
        # The order in which durations and shards list scenarios is no input.
        self.assertEqual(
            microvm_shards.plan_shards(
                dict(reversed(seconds.items())), 2, [("b", "a"), ("d", "c")]
            ),
            (("b", "c"), ("a", "d")),
        )

    def test_plan_keeps_shards_that_no_change_shortens_by_a_second(self):
        # Moving c shortens the longest shard by 0.8 s only.
        self.assertEqual(
            microvm_shards.plan_shards(
                {"a": 10.0, "b": 9.0, "c": 0.8}, 2, [("a", "c"), ("b",)]
            ),
            (("a", "c"), ("b",)),
        )
        # By 1 s, it moves; the move comes before the swap of a and b that
        # balances the shards as well.
        self.assertEqual(
            microvm_shards.plan_shards(
                {"a": 10.0, "b": 9.0, "c": 1.2}, 2, [("a", "c"), ("b",)]
            ),
            (("a",), ("b", "c")),
        )

    def test_plan_places_scenarios_without_a_shard_longest_first(self):
        # x is no longer a scenario; c, d, and e have no shard yet.
        self.assertEqual(
            microvm_shards.plan_shards(
                {"a": 5.0, "b": 4.0, "c": 3.0, "d": 3.0, "e": 1.0},
                2,
                [("x", "a"), ("b",)],
            ),
            (("a", "d"), ("b", "c", "e")),
        )
        # A new plan starts from no shards at all.
        self.assertEqual(
            microvm_shards.plan_shards({"a": 5.0, "b": 4.0, "c": 3.0, "d": 2.0}, 2),
            (("a", "d"), ("b", "c")),
        )

    def test_plan_fills_added_shards_and_rejects_more_than_scenarios(self):
        seconds = {"a": 3.0, "b": 3.0, "c": 3.0}
        self.assertEqual(
            microvm_shards.plan_shards(seconds, 3, [("a", "b", "c")]),
            (("c",), ("a",), ("b",)),
        )
        self.assertEqual(
            microvm_shards.plan_shards(seconds, 1, [("a",), ("b",), ("c",)]),
            (("a", "b", "c"),),
        )
        for count in (0, 4):
            with (
                self.subTest(count=count),
                self.assertRaisesRegex(common.ScriptError, "cannot split 3 scenarios"),
            ):
                microvm_shards.plan_shards(seconds, count)

    def test_plan_fills_every_shard_where_no_move_shortens_one_enough(self):
        # No move of a scenario that takes no time, or less than a second,
        # into an empty shard shortens a shard by a second, yet each shard
        # takes one: the longest of the longest shard that has more than one.
        self.assertEqual(
            microvm_shards.plan_shards(
                {"a": 5.0, "b": 0.5, "c": 0.0, "d": 0.3}, 4, [("a", "b", "c", "d")]
            ),
            (("c",), ("a",), ("b",), ("d",)),
        )
        # As many shards as the checked-in partition has scenarios.
        partition = microvm_shards.load_partition()
        suite = microvm_tests.default_suite()
        planned = microvm_shards.plan_partition(
            partition,
            suite,
            samples={},
            runs=(),
            estimates={},
            counts=dict.fromkeys(partition.backends, len(suite)),
        )
        self.assertEqual(microvm_shards.partition_problems(planned, suite), [])
        for backend, shards in planned.backends.items():
            with self.subTest(backend=backend):
                self.assertEqual(
                    [len(shard) for shard in shards.shards], [1] * len(suite)
                )

    def test_reports_give_samples_of_the_default_suite_only(self):
        suite = ("console-exit", "smp", "lifecycle")
        console_exit = [("console-exit", 2.0, "passed")] * 4
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            first = _write_durations(
                root / "1" / microvm_durations.REPORT_NAME,
                "kvm",
                [*console_exit, ("smp", 5.0, "passed"), ("lifecycle", 3.0, "failed")],
                run="1-1",
            )
            _write_durations(
                root / "2" / "shard" / microvm_durations.REPORT_NAME,
                "kvm",
                [
                    ("console-exit", 3.0, "passed"),
                    ("console-exit", 3.0, "passed"),
                    ("console-exit", 3.0, "passed"),
                    ("console-exit", 3.0, "passed"),
                    ("smp", 7.0, "passed"),
                    ("lifecycle", 1.5, "passed"),
                ],
                run="2-1",
            )
            # A console-exit that failed at its second processor count.
            _write_durations(
                root / "3" / microvm_durations.REPORT_NAME,
                "kvm",
                [("console-exit", 2.0, "passed"), ("console-exit", 9.0, "failed")],
                run="3-1",
            )
            # Reports of other runs than the default suite's, and of a run
            # that was killed.
            smp = [("smp", 99.0, "passed")]
            _write_durations(
                root / "debug" / microvm_durations.REPORT_NAME,
                "kvm",
                smp,
                kernel="debug",
            )
            _write_durations(
                root / "ubuntu" / microvm_durations.REPORT_NAME,
                "kvm",
                smp,
                guest="ubuntu",
            )
            _write_durations(
                root / "one-processor" / microvm_durations.REPORT_NAME,
                "kvm",
                smp,
                processors=[1],
            )
            _write_durations(
                root / "killed" / microvm_durations.REPORT_NAME,
                "kvm",
                smp,
                teardown=False,
            )
            _write_durations(
                root / "whp" / microvm_durations.REPORT_NAME,
                "whp",
                [("smp", 9.0, "passed"), ("managed-exec-config", 5.0, "passed")],
                run=None,
            )
            samples, runs = microvm_shards.read_reports(
                # The same report, found twice, counts once.
                [root, first],
                suite=suite,
                processors=(1, 2, 4, 8),
            )
            self.assertEqual(
                {
                    backend: {name: sorted(values) for name, values in found.items()}
                    for backend, found in samples.items()
                },
                {
                    "kvm": {
                        "console-exit": [8.0, 12.0],
                        "smp": [5.0, 7.0],
                        "lifecycle": [1.5],
                    },
                    "whp": {"smp": [9.0]},
                },
            )
            self.assertEqual(runs, {"1-1", "2-1"})

            (root / "other").mkdir()
            (root / "other" / microvm_durations.REPORT_NAME).write_text(
                '{"record":"run","schema":"other","schema_version":1}\n',
                encoding="utf-8",
            )
            with self.assertRaisesRegex(common.ScriptError, "is not a scenario"):
                microvm_shards.read_reports([root], suite=suite, processors=(1,))
            with self.assertRaisesRegex(common.ScriptError, "neither a report"):
                microvm_shards.read_reports(
                    [root / "missing"], suite=suite, processors=(1,)
                )

    def test_plan_command_writes_and_updates_a_partition(self):
        scenarios = ("console-exit", "smp", "lifecycle", "managed-exec-config")

        def plan(*options: str) -> str:
            args = nvx.parse_args(
                ["plan-microvm-shards", "--partition", str(path), *options]
            )
            with redirect_stdout(io.StringIO()) as stdout:
                self.assertEqual(args.handler(args), 0)
            return stdout.getvalue()

        with (
            tempfile.TemporaryDirectory() as temporary,
            patch.object(microvm_tests, "MICROVM_TEST_SCENARIOS", scenarios),
        ):
            root = Path(temporary)
            path = root / "shards.json"
            reports = root / "reports"
            for run, factor in (("7-1", 1.0), ("8-2", 1.5), ("9-1", 2.0)):
                for backend in ("kvm", "mshv", "whp"):
                    _write_durations(
                        reports / run / backend / microvm_durations.REPORT_NAME,
                        backend,
                        [
                            *[("console-exit", 2.0 * factor, "passed")] * 4,
                            ("smp", 6.0 * factor, "passed"),
                            ("lifecycle", 1.0 * factor, "passed"),
                        ],
                        run=run,
                    )
            with self.assertRaisesRegex(
                common.ScriptError, "the partition has no kvm shards"
            ):
                plan("--report", str(reports))
            output = plan(
                "--report",
                str(reports),
                "--shards",
                "kvm=2",
                "--shards",
                "mshv=1",
                "--shards",
                "whp=2",
            )
            self.assertIn("kvm: 2 shards, 22.5 s in all", output)
            text = path.read_text(encoding="utf-8")
            self.assertNotIn("\r", text)
            partition = microvm_shards.load_partition(path)
            self.assertEqual(partition.runs, ("7-1", "8-2", "9-1"))
            for backend, count in (("kvm", 2), ("mshv", 1), ("whp", 2)):
                shards = partition.backends[backend]
                self.assertEqual(
                    dict(shards.seconds),
                    {"console-exit": 12.0, "smp": 9.0, "lifecycle": 1.5},
                )
                self.assertEqual(len(shards.shards), count)
            self.assertEqual(
                partition.backends["kvm"].shards,
                (("console-exit",), ("lifecycle", "smp")),
            )
            self.assertEqual(partition.backends["kvm"].shard_seconds(), (12.0, 10.5))

            # Without reports, the plan keeps the durations, runs, and shards.
            plan()
            self.assertEqual(path.read_text(encoding="utf-8"), text)
            # An estimate replaces a duration on every backend.
            output = plan("--seconds", "smp=20")
            partition = microvm_shards.load_partition(path)
            self.assertEqual(
                {
                    backend: shards.seconds["smp"]
                    for backend, shards in partition.backends.items()
                },
                {"kvm": 20.0, "mshv": 20.0, "whp": 20.0},
            )
            self.assertEqual(
                partition.backends["kvm"].shards,
                (("console-exit", "lifecycle"), ("smp",)),
            )
            self.assertIn("  lifecycle: shard 2 -> shard 1", output)

            # A scenario that nothing measures needs an estimate.
            with patch.object(
                microvm_tests, "MICROVM_TEST_SCENARIOS", (*scenarios, "brand-new")
            ):
                with self.assertRaisesRegex(
                    common.ScriptError,
                    "no report measures, and the partition has no duration of, "
                    "brand-new on kvm, brand-new on mshv, brand-new on whp",
                ):
                    plan()
                output = plan("--seconds", "brand-new=4")
                self.assertIn("  brand-new: new -> shard", output)
            for options, message in (
                (("--seconds", "unknown=1"), "outside the default suite: unknown"),
                (("--report", str(root / "empty")), "neither a report"),
            ):
                with (
                    self.subTest(options=options),
                    self.assertRaisesRegex(common.ScriptError, message),
                ):
                    plan(*options)
            (root / "empty").mkdir()
            with self.assertRaisesRegex(common.ScriptError, "no report of the default"):
                plan("--report", str(root / "empty"))
        for value in ("kvm", "kvm=0", "arm=2", "kvm=x"):
            with (
                self.subTest(shards=value),
                self.assertRaises(SystemExit),
                patch("sys.stderr", new_callable=io.StringIO),
            ):
                nvx.parse_args(["plan-microvm-shards", "--shards", value])
        for value in ("smp", "smp=-1", "=2", "smp=x", "smp=inf", "smp=nan"):
            with (
                self.subTest(seconds=value),
                self.assertRaises(SystemExit),
                patch("sys.stderr", new_callable=io.StringIO),
            ):
                nvx.parse_args(["plan-microvm-shards", "--seconds", value])

    def test_partition_rejects_malformed_files(self):
        valid = json.loads(microvm_shards.PARTITION_PATH.read_text(encoding="utf-8"))
        cases: list[tuple[str, str, str]] = [
            ("not JSON", "{", "is not valid JSON"),
            (
                "duplicate key",
                '{"schema": 1, "schema": 2}',
                "duplicate JSON property: schema",
            ),
            (
                "other schema",
                json.dumps({**valid, "schema_version": 2}),
                "schema version 1",
            ),
            (
                "malformed shard",
                json.dumps(
                    {
                        **valid,
                        "backends": {
                            **valid["backends"],
                            "kvm": {
                                **valid["backends"]["kvm"],
                                "shards": [{"seconds": 1, "scenarios": [1]}],
                            },
                        },
                    }
                ),
                "malformed partition of kvm",
            ),
            (
                "negative duration",
                json.dumps(
                    {
                        **valid,
                        "backends": {
                            **valid["backends"],
                            "whp": {
                                **valid["backends"]["whp"],
                                "seconds": {"smp": -1},
                            },
                        },
                    }
                ),
                "malformed partition of whp",
            ),
        ]
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / "shards.json"
            with self.assertRaisesRegex(common.ScriptError, "does not exist"):
                microvm_shards.load_partition(path)
            for name, text, message in cases:
                with self.subTest(case=name):
                    path.write_text(text, encoding="utf-8")
                    with self.assertRaisesRegex(common.ScriptError, message):
                        microvm_shards.load_partition(path)


if __name__ == "__main__":
    unittest.main()

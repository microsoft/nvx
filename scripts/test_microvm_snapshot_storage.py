#!/usr/bin/env python3
# pyright: reportPrivateUsage=false

import hashlib
import itertools
import re
import subprocess
import sys
import tempfile
import unittest
from collections.abc import Callable, Sequence
from pathlib import Path
from typing import cast
from unittest.mock import MagicMock, patch

sys.path.insert(0, str(Path(__file__).parent))
from microvm_testing import (  # noqa: E402
    posix_shell as _posix_shell,
)
from nvx_tools import (  # noqa: E402
    benchmark,
    microvm_tests,
)


def _bdi_stats(dirty: int, io: int = 0, more_io: int = 0) -> str:
    """Return a backing device's debugfs statistics whose writeback lists hold
    `dirty`, `io`, and `more_io` inodes, in the kernel's layout."""
    return (
        "BdiWriteback:                0 kB\n"
        f"BdiReclaimable:     {4 * (dirty + io + more_io):10d} kB\n"
        f"b_dirty:            {dirty:10d}\n"
        f"b_io:               {io:10d}\n"
        f"b_more_io:          {more_io:10d}\n"
        "b_dirty_time:                0\n"
    )


# A mount table with one host share, bound below its root and mounted whole,
# and a block device's mount, which is no host share.
_ONE_SHARE_MOUNTINFO = (
    "22 1 0:20 / /proc rw,nosuid shared:5 - proc proc rw\n"
    "30 25 0:42 /0 /work\\040space rw,nosuid,nodev - virtiofs microvm rw\n"
    "31 25 0:42 / /mnt/share rw,nosuid,nodev shared:9 - virtiofs microvm rw\n"
    "60 25 8:1 / /data rw - ext4 /dev/vda rw\n"
)


# The debugfs statistics of the share of _ONE_SHARE_MOUNTINFO.
_ONE_SHARE_STATS = "/sys/kernel/debug/bdi/0:42/stats"


class SnapshotStorageTests(unittest.TestCase):
    def _run_host_share_write_back(
        self,
        mountinfo: str,
        stats: Sequence[str | None],
        *,
        failing_sync: int | None = None,
        pass_limit: int | None = None,
        prelude: str = "",
        script: str = "write_back_host_shares\n",
    ) -> tuple[int, str, list[str]]:
        """Run nvx-snapshot's write-back of the host shares that `mountinfo`
        mounts, and return the shell's status, its stderr, and the calls of
        the stand-ins of debugfs and sync(1), which record them in order.

        Pass N reads `stats[N - 1]`, and cannot read a missing or None entry.
        The `failing_sync`th sync fails, and `pass_limit` replaces the limit of
        1,024 passes. `prelude` runs before the functions are defined, and
        `script` after the stand-ins are."""
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        snapshot = (
            Path(__file__).parents[1] / "guest" / "common" / "nvx-snapshot"
        ).read_text(encoding="utf-8")
        start = snapshot.index("list_host_shares() {")
        end = snapshot.index("\n}\n", snapshot.index("write_back_host_shares() {")) + 3
        functions = snapshot[start:end].replace(
            "/proc/self/mountinfo", '"$root/mountinfo"'
        )
        if pass_limit is not None:
            limit = '[ "$passes" -ge 1024 ]'
            self.assertIn(limit, functions)
            functions = functions.replace(limit, f'[ "$passes" -ge {pass_limit} ]')
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / "mountinfo").write_text(mountinfo, encoding="ascii", newline="\n")
            for index, text in enumerate(stats, 1):
                if text is not None:
                    (root / f"stats-{index}").write_text(
                        text, encoding="ascii", newline="\n"
                    )
            if failing_sync is not None:
                (root / f"sync-fail-{failing_sync}").touch()
            result = subprocess.run(
                [shell, "-s", "--", temporary],
                input=(
                    "set -eu\n"
                    'root="$1"\n'
                    'echo 0 >"$root/passes"\n'
                    'echo 0 >"$root/syncs"\n'
                    ': >"$root/calls"\n'
                    f"{prelude}"
                    f"{functions}"
                    "read_writeback_stats() {\n"
                    '    pass=$(($(cat "$root/passes") + 1))\n'
                    '    echo "$pass" >"$root/passes"\n'
                    '    printf \'%s\\n\' "stats $*" >>"$root/calls"\n'
                    '    cat "$root/stats-$pass" 2>/dev/null\n'
                    "}\n"
                    "sync() {\n"
                    '    count=$(($(cat "$root/syncs") + 1))\n'
                    '    echo "$count" >"$root/syncs"\n'
                    '    printf \'%s\\n\' "sync $*" >>"$root/calls"\n'
                    '    [ ! -e "$root/sync-fail-$count" ]\n'
                    "}\n"
                    f"{script}"
                ),
                text=True,
                capture_output=True,
                timeout=30,
                check=False,
            )
            calls = (root / "calls").read_text(encoding="ascii").splitlines()
        return result.returncode, result.stderr, calls

    def test_host_share_write_back_repeats_until_no_inode_is_dirty(self):
        status, stderr, calls = self._run_host_share_write_back(
            _ONE_SHARE_MOUNTINFO,
            [_bdi_stats(2, io=1), _bdi_stats(0, more_io=1), _bdi_stats(0)],
        )
        self.assertEqual((status, stderr), (0, ""))
        # Each pass syncs the share through its whole mount, and so does the
        # pass that counts no dirty inode, whose sync waits for the writes
        # still in flight.
        self.assertEqual(calls, [f"stats {_ONE_SHARE_STATS}", "sync -f /mnt/share"] * 3)

    def test_host_share_write_back_skips_a_guest_without_host_shares(self):
        status, stderr, calls = self._run_host_share_write_back(
            "22 1 0:20 / /proc rw - proc proc rw\n"
            "60 25 8:1 / /data rw - ext4 /dev/vda rw\n",
            [],
        )
        self.assertEqual((status, stderr, calls), (0, "", []))

    def test_host_share_write_back_names_one_mount_of_each_share(self):
        status, stderr, calls = self._run_host_share_write_back(
            # A share mounted whole, and one mounted only below its root, whose
            # mount points mountinfo escapes and one of which holds a newline.
            "31 25 0:42 / /mnt/share rw - virtiofs microvm rw\n"
            "40 25 0:50 /child /bound\\012line rw - virtiofs microvm rw\n"
            "41 25 0:50 /child /srv/my\\040data\\134x rw - virtiofs microvm rw\n"
            "42 25 0:42 /0 /mnt/share/again rw - virtiofs microvm rw\n",
            [_bdi_stats(1) + _bdi_stats(0), _bdi_stats(0) + _bdi_stats(0)],
        )
        self.assertEqual((status, stderr), (0, ""))
        stats = "/sys/kernel/debug/bdi/0:42/stats /sys/kernel/debug/bdi/0:50/stats"
        self.assertEqual(
            calls,
            [f"stats {stats}", "sync -f /mnt/share", "sync -f /srv/my data\\x"] * 2,
        )

        status, stderr, calls = self._run_host_share_write_back(
            "50 25 0:60 /x /only\\012newline rw - virtiofs microvm rw\n",
            [_bdi_stats(0)],
        )
        self.assertEqual(
            (status, stderr, calls),
            (1, "nvx-snapshot: no mount point of host share 0:60 can be named\n", []),
        )

    def test_host_share_write_back_continues_while_passes_make_progress(self):
        counts = [5, 3, 3, 2, 0]
        status, stderr, calls = self._run_host_share_write_back(
            _ONE_SHARE_MOUNTINFO, [_bdi_stats(count) for count in counts]
        )
        self.assertEqual((status, stderr), (0, ""))
        self.assertEqual(
            calls, [f"stats {_ONE_SHARE_STATS}", "sync -f /mnt/share"] * len(counts)
        )

    def test_host_share_write_back_fails_when_passes_stall(self):
        # Three passes in a row that count no fewer dirty inodes than the pass
        # before each fail, however many passes made progress before them.
        for counts in ([4, 4, 4, 4], [1, 2, 3, 4], [2, 1, 1, 1, 1]):
            status, stderr, calls = self._run_host_share_write_back(
                _ONE_SHARE_MOUNTINFO,
                [_bdi_stats(count) for count in counts] + [_bdi_stats(0)],
            )
            self.assertEqual(
                (status, stderr),
                (
                    1,
                    "nvx-snapshot: the host shares kept dirty pages through "
                    f"{len(counts)} write-back passes\n",
                ),
                counts,
            )
            self.assertEqual(
                calls,
                [f"stats {_ONE_SHARE_STATS}", "sync -f /mnt/share"] * len(counts),
                counts,
            )

    def test_host_share_write_back_bounds_its_passes(self):
        # Counts that fall in every other pass never stall three times in a
        # row, so only the limit of passes ends them.
        status, stderr, calls = self._run_host_share_write_back(
            _ONE_SHARE_MOUNTINFO,
            [_bdi_stats(count) for count in [2, 1] * 4],
            pass_limit=6,
        )
        self.assertEqual(
            (status, stderr),
            (
                1,
                "nvx-snapshot: the host shares kept dirty pages through 6 "
                "write-back passes\n",
            ),
        )
        self.assertEqual(calls.count("sync -f /mnt/share"), 6)

    def test_host_share_write_back_refuses_unreadable_or_malformed_lists(self):
        for stats in (
            None,
            "b_dirty: 1\nb_io: 0\n",
            "b_dirty: 1\nb_io: x\nb_more_io: 0\n",
            "b_dirty: -1\nb_io: 0\nb_more_io: 0\n",
            "b_dirty:\nb_io: 0\nb_more_io: 0\n",
            "b_dirty: 1\nb_io: 0\nb_more_io: 0\nb_io: 0\n",
        ):
            status, stderr, calls = self._run_host_share_write_back(
                _ONE_SHARE_MOUNTINFO, [stats, _bdi_stats(0)]
            )
            self.assertEqual(
                (status, stderr, calls),
                (
                    1,
                    "nvx-snapshot: cannot read the writeback lists of the host "
                    "shares\n",
                    [f"stats {_ONE_SHARE_STATS}"],
                ),
                stats,
            )

    def test_host_share_write_back_refuses_a_failed_sync(self):
        # The sync of the pass that counts no dirty inode waits for the
        # writes in flight, so its failure refuses the capture too.
        for failing_sync in (1, 2):
            status, stderr, calls = self._run_host_share_write_back(
                _ONE_SHARE_MOUNTINFO,
                [_bdi_stats(1), _bdi_stats(0)],
                failing_sync=failing_sync,
            )
            self.assertEqual(
                (status, stderr),
                (
                    1,
                    "nvx-snapshot: failed to write back the host share at /mnt/share\n",
                ),
            )
            self.assertEqual(
                calls,
                [f"stats {_ONE_SHARE_STATS}", "sync -f /mnt/share"] * failing_sync,
            )

    def test_failed_host_share_write_back_thaws_and_requests_no_capture(self):
        snapshot = (
            Path(__file__).parents[1] / "guest" / "common" / "nvx-snapshot"
        ).read_text(encoding="utf-8")
        # Every capture writes the shares back after the cleanup trap and the
        # paired barriers are in place, and before the request.
        write_back = snapshot.index("write_back_host_shares || exit 1")
        self.assertLess(snapshot.index("trap cleanup EXIT"), write_back)
        self.assertLess(snapshot.index('fsfreeze -f "$scratch_mount"'), write_back)
        self.assertLess(write_back, snapshot.index("/sbin/nvx-time capture"))

        helpers_start = snapshot.index("console_status() {")
        cleanup_end = snapshot.index("\n}\n", snapshot.index("cleanup() {")) + 3
        helpers = snapshot[helpers_start:cleanup_end]
        self.assertEqual(helpers.count('    exit "$status"'), 1)
        helpers = (
            helpers.replace(">/dev/console", '>>"$root/console"')
            .replace("/sbin/nvx-exit", "nvx_exit")
            .replace("/sbin/nvx-time", "nvx_time")
            # The trap records the workload's freezer as it leaves it.
            .replace(
                '    exit "$status"',
                '    printf \'%s\\n\' "freeze=$(cat "$container_cgroup/cgroup.freeze")" '
                '>>"$root/calls"\n    exit "$status"',
            )
        )
        status, stderr, calls = self._run_host_share_write_back(
            _ONE_SHARE_MOUNTINFO,
            [None],
            prelude=(
                'container_cgroup="$root/cgroup"\n'
                'scratch_mount="$root/scratch"\n'
                'mkdir "$container_cgroup"\n'
                'echo 1 >"$container_cgroup/cgroup.freeze"\n'
                "container_frozen=true\n"
                "scratch_frozen=true\n"
                "post_restore_pending=false\n"
                "fsfreeze() {\n"
                '    printf \'%s\\n\' "fsfreeze $1" >>"$root/calls"\n'
                "}\n"
                "nvx_time() {\n"
                '    freeze=$(cat "$container_cgroup/cgroup.freeze")\n'
                '    printf \'%s\\n\' "nvx-time $* freeze=$freeze" >>"$root/calls"\n'
                "}\n"
                "nvx_exit() {\n"
                '    printf \'%s\\n\' "nvx-exit $*" >>"$root/calls"\n'
                "}\n"
                f"{helpers}"
            ),
            script=(
                "trap cleanup EXIT\n"
                "write_back_host_shares || exit 1\n"
                "nvx_time capture\n"
            ),
        )
        # The guest requests no capture, and thaws the scratch filesystem and
        # then the workload.
        self.assertEqual(
            (status, stderr),
            (1, "nvx-snapshot: cannot read the writeback lists of the host shares\n"),
        )
        self.assertEqual(
            calls, [f"stats {_ONE_SHARE_STATS}", "fsfreeze -u", "freeze=0"]
        )

    def test_platform_zero_fill_script_digests_the_reads_around_the_image_end(self):
        capacity = microvm_tests.PLATFORM_ZERO_FILL_CAPACITY
        sectors = microvm_tests.PLATFORM_ZERO_FILL_IMAGE_SECTORS
        image = microvm_tests._zero_fill_image(sectors)
        # Every sector differs from its neighbors and from zeros.
        self.assertEqual(len(image), sectors * 512)
        self.assertEqual(image[:512], b"\x01" * 512)
        self.assertEqual(image[-512:], bytes((600 % 251 + 1,)) * 512)
        self.assertNotIn(0, image)
        script = microvm_tests.platform_zero_fill_script(
            image, capacity, microvm_tests.PLATFORM_ZERO_FILL_SCRATCH
        )
        self.assertNotRegex(script, r"@[A-Z0-9_]+@")

        # The device that the clone's guest reads: the image, then zeros.
        device = image + bytes(capacity - len(image))

        def digest(data: bytes) -> str:
            return hashlib.sha256(data).hexdigest()

        self.assertIn(f'= {capacity} ] || fail "distro size', script)
        self.assertIn(
            f'digest /dev/vda 512 0 {sectors})" = {digest(device[: sectors * 512])}',
            script,
        )
        # The image ends in the page of sectors 600 to 607.
        self.assertIn(
            f'digest /dev/vda 4096 75 1)" = {digest(device[75 * 4096 : 76 * 4096])}',
            script,
        )
        self.assertIn(
            f'digest /dev/vda 512 {sectors} {capacity // 512 - sectors})" = '
            f"{digest(device[sectors * 512 :])}",
            script,
        )
        scratch = digest(bytes(microvm_tests.PLATFORM_ZERO_FILL_SCRATCH))
        self.assertEqual(script.count(f'digest /dev/vdb 4096 0 256)" = {scratch}'), 2)
        for marker in (
            microvm_tests.PLATFORM_ZERO_FILL_IMAGE_MARKER,
            microvm_tests.PLATFORM_ZERO_FILL_SCRATCH_MARKER,
        ):
            self.assertIn(f"\necho {marker.decode()}\n", script)

        for invalid in (image[:-256], image[:512] * 8, bytes(capacity)):
            with self.assertRaises(ValueError):
                microvm_tests.platform_zero_fill_script(invalid, capacity, 4096)

    def _run_platform_zero_fill(
        self,
        output_dir: Path,
        measure_once: MagicMock,
        *,
        fingerprints: Sequence[tuple[str, str, str, str | None]] | None = None,
        capture: Callable[..., None] | None = None,
        refused: Callable[..., None] | None = None,
    ) -> tuple[MagicMock, MagicMock, MagicMock, MagicMock]:
        fingerprint = ("manifest", "state", "memory", None)
        with (
            patch.object(
                microvm_tests,
                "workload_boot_command",
                return_value=["openvmm", "boot"],
            ) as workload_boot_command,
            patch.object(
                microvm_tests, "capture_snapshot", side_effect=capture
            ) as capture_snapshot,
            patch.object(microvm_tests, "measure_once", measure_once),
            patch.object(
                microvm_tests,
                "_scratch_snapshot_fingerprint",
                side_effect=fingerprints or itertools.repeat(fingerprint),
            ),
            patch.object(
                microvm_tests, "_expect_process_failure", side_effect=refused
            ) as expect_failure,
            patch.object(microvm_tests, "_expect_boot_failure") as expect_boot_failure,
        ):
            microvm_tests.run_platform_zero_fill(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initrd"),
                "kvm",
                memory_mib=128,
                timeout=60,
                output_dir=output_dir,
            )
        return (
            workload_boot_command,
            capture_snapshot,
            expect_failure,
            expect_boot_failure,
        )

    @staticmethod
    def _zero_fill_measure(
        output: bytes | None = None,
        on_restore: Callable[[list[str]], None] | None = None,
    ) -> MagicMock:
        def measure(command: list[str], **kwargs: object) -> None:
            if on_restore is not None:
                on_restore(command)
            log_path = cast(Path, kwargs["log_path"])
            log_path.parent.mkdir(parents=True, exist_ok=True)
            log_path.write_bytes(
                output
                if output is not None
                else microvm_tests.PLATFORM_POST_RESTORE_MARKER
                + b"\r\n"
                + microvm_tests.PLATFORM_ZERO_FILL_IMAGE_MARKER
                + b"\r\n"
                + microvm_tests.PLATFORM_ZERO_FILL_SCRATCH_MARKER
                + b"\r\n"
                + benchmark.RESTORE_MARKER
                + b"\r\n"
            )

        return MagicMock(side_effect=measure)

    def test_platform_zero_fill_restores_a_shorter_image_with_an_absent_scratch(
        self,
    ):
        def blocks(command: list[str]) -> list[str]:
            return [
                command[index + 1]
                for index, argument in enumerate(command)
                if argument == "--microvm-sandbox-block"
            ]

        def block_path(block: str) -> Path:
            return Path(block.split(":file:", 1)[1].removesuffix(",ro"))

        capacity = microvm_tests.PLATFORM_ZERO_FILL_CAPACITY
        image = microvm_tests._zero_fill_image(
            microvm_tests.PLATFORM_ZERO_FILL_IMAGE_SECTORS
        )
        sizes: dict[str, int] = {}
        restore_images: list[bytes] = []

        def capture(command: list[str], *_args: object, **_kwargs: object) -> None:
            distro, scratch = blocks(command)
            sizes["placeholder"] = block_path(distro).stat().st_size
            sizes["capture-scratch"] = block_path(scratch).stat().st_size

        def on_restore(command: list[str]) -> None:
            (distro,) = blocks(command)
            restore_images.append(block_path(distro).read_bytes())

        def refused(command: list[str], *_args: object, **_kwargs: object) -> None:
            # The first refused restore is the longer image's.
            sizes.setdefault(
                "longer-image", block_path(blocks(command)[0]).stat().st_size
            )

        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary) / "logs"
            measure_once = self._zero_fill_measure(on_restore=on_restore)
            (
                workload_boot_command,
                capture_snapshot,
                expect_failure,
                expect_boot_failure,
            ) = self._run_platform_zero_fill(
                output_dir, measure_once, capture=capture, refused=refused
            )
            logs = sorted(path.name for path in output_dir.iterdir())

        self.assertIn("platform-zero-fill", microvm_tests.MICROVM_TEST_SCENARIOS)
        self.assertIn("platform-zero-fill", microvm_tests.SANDBOX_CONTROL_SCENARIOS)
        # A platform command line carries no caller tokens.
        self.assertEqual(workload_boot_command.call_args.args[5], "")
        capture_command = capture_snapshot.call_args.args[0]
        self.assertEqual(
            capture_command[capture_command.index("--snapshot-tier") + 1], "platform"
        )
        capture_blocks = blocks(capture_command)
        self.assertEqual(len(capture_blocks), 2)
        self.assertRegex(capture_blocks[0], r"^distro:file:.+,ro$")
        self.assertRegex(capture_blocks[1], r"^scratch:file:.+(?<!,ro)$")
        self.assertEqual(capture_snapshot.call_args.kwargs["processors"], 1)
        self.assertEqual(
            capture_snapshot.call_args.kwargs["post_restore_script"],
            microvm_tests.platform_zero_fill_script(
                image, capacity, microvm_tests.PLATFORM_ZERO_FILL_SCRATCH
            ),
        )
        # The placeholder fixes the capacity, and the longer image exceeds it.
        self.assertEqual(
            sizes,
            {
                "placeholder": capacity,
                "capture-scratch": microvm_tests.PLATFORM_ZERO_FILL_SCRATCH,
                "longer-image": capacity + 512,
            },
        )

        # One clone restores the shorter image with its scratch absent.
        measure_once.assert_called_once()
        restore = measure_once.call_args.args[0]
        (restore_distro,) = blocks(restore)
        self.assertRegex(restore_distro, r"^distro:file:.+,ro$")
        self.assertNotEqual(restore_distro, capture_blocks[0])
        self.assertIn("--restore-absent-scratch", restore)
        self.assertEqual(restore_images, [image])
        self.assertEqual(
            measure_once.call_args.kwargs["environment"]["OPENVMM_LOG"], "off"
        )
        self.assertTrue(measure_once.call_args.kwargs["guest_exit_prequeued"])
        self.assertEqual(
            measure_once.call_args.kwargs["failure_marker"],
            microvm_tests.PLATFORM_ZERO_FILL_FAILURE_MARKER,
        )
        self.assertEqual(logs, ["platform-zero-fill-restore.log"])

        # OpenVMM refuses the other restores before the guest runs.
        self.assertEqual(
            [entry.args[3] for entry in expect_failure.call_args_list],
            [reason for _, reason in microvm_tests.PLATFORM_ZERO_FILL_REJECTED],
        )
        longer, absent_and_file, no_scratch = (
            entry.args[0] for entry in expect_failure.call_args_list
        )
        self.assertEqual(len(blocks(longer)), 2)
        self.assertNotIn("--restore-absent-scratch", longer)
        self.assertEqual(len(blocks(absent_and_file)), 2)
        self.assertIn("--restore-absent-scratch", absent_and_file)
        self.assertEqual(blocks(no_scratch), [restore_distro])
        self.assertNotIn("--restore-absent-scratch", no_scratch)
        for entry in expect_failure.call_args_list:
            self.assertIn("--restore-snapshot", entry.args[0])
            self.assertEqual(
                entry.kwargs["forbidden_markers"], (benchmark.RESTORE_MARKER,)
            )
        # A cold boot has no captured scratch to declare absent.
        cold_boot = expect_boot_failure.call_args.args[0]
        self.assertEqual(cold_boot[:2], ["openvmm", "boot"])
        self.assertIn("--restore-absent-scratch", cold_boot)
        self.assertNotIn("--restore-snapshot", cold_boot)
        self.assertEqual(expect_boot_failure.call_args.args[3], b"--restore-snapshot")

    def test_platform_zero_fill_requires_both_checks_and_the_platform_repair(self):
        complete = (
            microvm_tests.PLATFORM_POST_RESTORE_MARKER,
            microvm_tests.PLATFORM_ZERO_FILL_IMAGE_MARKER,
            microvm_tests.PLATFORM_ZERO_FILL_SCRATCH_MARKER,
        )
        for missing in complete:
            output = b"".join(
                marker + b"\r\n" for marker in complete if marker != missing
            )
            with (
                self.subTest(missing=missing),
                tempfile.TemporaryDirectory() as temporary,
            ):
                with self.assertRaisesRegex(
                    RuntimeError,
                    "^platform zero-fill restore did not report "
                    + re.escape(repr(missing.decode()))
                    + "$",
                ):
                    self._run_platform_zero_fill(
                        Path(temporary), self._zero_fill_measure(output)
                    )

    def test_platform_zero_fill_reports_guest_failures(self):
        failure = benchmark.GuestFailureReported(
            "NVX-ZERO-FILL-FAIL distro reads past the image's end", "tail"
        )
        with tempfile.TemporaryDirectory() as temporary:
            with self.assertRaises(RuntimeError) as raised:
                self._run_platform_zero_fill(
                    Path(temporary), MagicMock(side_effect=failure)
                )
        self.assertEqual(
            str(raised.exception),
            "platform zero-fill restore: guest reported "
            "NVX-ZERO-FILL-FAIL distro reads past the image's end\n"
            "--- OpenVMM output ---\ntail",
        )

    def test_platform_zero_fill_keeps_the_image_and_the_snapshot_intact(self):
        def overwrite_image(command: list[str]) -> None:
            image = command[command.index("--microvm-sandbox-block") + 1]
            Path(image.split(":file:", 1)[1].removesuffix(",ro")).write_bytes(b"x")

        with tempfile.TemporaryDirectory() as temporary:
            with self.assertRaisesRegex(
                RuntimeError,
                "^platform zero-fill restore changed the distro image$",
            ):
                self._run_platform_zero_fill(
                    Path(temporary),
                    self._zero_fill_measure(on_restore=overwrite_image),
                )

        original = ("manifest", "state", "memory", None)
        changed = ("manifest", "state", "changed", None)
        for fingerprints, message in (
            # The capture, then the clone.
            ([original, changed], "^platform zero-fill restore modified snapshot"),
            # The capture, the clone, then the refused restores.
            (
                [original, original, changed],
                "^a refused platform zero-fill restore modified snapshot",
            ),
        ):
            with (
                self.subTest(message=message),
                tempfile.TemporaryDirectory() as temporary,
            ):
                with self.assertRaisesRegex(RuntimeError, message):
                    self._run_platform_zero_fill(
                        Path(temporary),
                        self._zero_fill_measure(),
                        fingerprints=fingerprints,
                    )

    def test_platform_filesystem_script_uses_the_share_that_the_restore_attaches(
        self,
    ):
        script = microvm_tests._read_script("platform-filesystem.sh")
        self.assertIn("\nmount -t virtiofs microvm /mnt/late ||", script)
        self.assertIn('seed="$(cat /mnt/late/host-seed)"', script)
        self.assertIn(
            f'[ "$seed" = {microvm_tests.PLATFORM_FILESYSTEM_HOST_SEED.decode()} ]',
            script,
        )
        self.assertIn(
            f"\nprintf {microvm_tests.PLATFORM_FILESYSTEM_GUEST_RESULT.decode()} "
            ">/mnt/late/guest-result ||",
            script,
        )
        self.assertIn(
            f'echo "{microvm_tests.PLATFORM_FILESYSTEM_FAILURE_MARKER.decode()} $1"',
            script,
        )
        self.assertTrue(
            script.endswith(
                f"\necho {microvm_tests.PLATFORM_FILESYSTEM_MARKER.decode()}\n"
            )
        )

    def _run_platform_filesystem(
        self,
        output_dir: Path,
        measure_once: MagicMock,
        *,
        fingerprints: Sequence[tuple[str, str, str, str | None]] | None = None,
        capture: Callable[..., None] | None = None,
    ) -> tuple[MagicMock, MagicMock]:
        fingerprint = ("manifest", "state", "memory", None)
        with (
            patch.object(
                microvm_tests,
                "workload_boot_command",
                return_value=["openvmm", "boot"],
            ) as workload_boot_command,
            patch.object(
                microvm_tests, "capture_snapshot", side_effect=capture
            ) as capture_snapshot,
            patch.object(microvm_tests, "measure_once", measure_once),
            patch.object(
                microvm_tests,
                "_scratch_snapshot_fingerprint",
                side_effect=fingerprints or itertools.repeat(fingerprint),
            ),
        ):
            microvm_tests.run_platform_filesystem(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initrd"),
                "kvm",
                memory_mib=128,
                timeout=60,
                output_dir=output_dir,
            )
        return workload_boot_command, capture_snapshot

    @staticmethod
    def _platform_filesystem_share(command: list[str]) -> Path:
        mount = command[command.index("--mount") + 1]
        guest_target, rest = mount.split(",", 1)
        host_path, mode = rest.rsplit(",", 1)
        if (guest_target, mode) != ("/mnt/late", "rw"):
            raise AssertionError(f"unexpected --mount {mount!r}")
        return Path(host_path)

    @classmethod
    def _platform_filesystem_measure(
        cls,
        output: bytes | None = None,
        *,
        result: bytes | None = microvm_tests.PLATFORM_FILESYSTEM_GUEST_RESULT,
        on_restore: Callable[[list[str]], None] | None = None,
    ) -> MagicMock:
        def measure(command: list[str], **kwargs: object) -> None:
            if on_restore is not None:
                on_restore(command)
            if result is not None:
                share = cls._platform_filesystem_share(command)
                (share / "guest-result").write_bytes(result)
            log_path = cast(Path, kwargs["log_path"])
            log_path.parent.mkdir(parents=True, exist_ok=True)
            log_path.write_bytes(
                output
                if output is not None
                else microvm_tests.PLATFORM_POST_RESTORE_MARKER
                + b"\r\n"
                + microvm_tests.PLATFORM_FILESYSTEM_MARKER
                + b"\r\n"
                + benchmark.RESTORE_MARKER
                + b"\r\n"
            )

        return MagicMock(side_effect=measure)

    def test_platform_filesystem_attaches_the_share_at_the_restore(self):
        def blocks(command: list[str]) -> list[str]:
            return [
                command[index + 1]
                for index, argument in enumerate(command)
                if argument == "--microvm-sandbox-block"
            ]

        seeds: list[bytes] = []

        def on_restore(command: list[str]) -> None:
            share = self._platform_filesystem_share(command)
            seeds.append((share / "host-seed").read_bytes())

        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary) / "logs"
            measure_once = self._platform_filesystem_measure(on_restore=on_restore)
            workload_boot_command, capture_snapshot = self._run_platform_filesystem(
                output_dir, measure_once
            )
            logs = sorted(path.name for path in output_dir.iterdir())

        self.assertIn("platform-filesystem", microvm_tests.MICROVM_TEST_SCENARIOS)
        self.assertIn("platform-filesystem", microvm_tests.SANDBOX_CONTROL_SCENARIOS)
        # A platform command line carries no caller tokens.
        self.assertEqual(workload_boot_command.call_args.args[5], "")
        # The capture leaves the filesystem slot dormant.
        capture_command = capture_snapshot.call_args.args[0]
        self.assertNotIn("--mount", capture_command)
        self.assertEqual(
            capture_command[capture_command.index("--snapshot-tier") + 1], "platform"
        )
        capture_blocks = blocks(capture_command)
        self.assertEqual(len(capture_blocks), 2)
        self.assertRegex(capture_blocks[0], r"^distro:file:.+,ro$")
        self.assertRegex(capture_blocks[1], r"^scratch:file:.+(?<!,ro)$")
        self.assertEqual(capture_snapshot.call_args.kwargs["processors"], 1)
        self.assertEqual(
            capture_snapshot.call_args.kwargs["post_restore_script"],
            microvm_tests._read_script("platform-filesystem.sh"),
        )

        # One clone restores the snapshot with a fresh scratch and attaches the
        # share, which holds the host's seed, to the dormant slot.
        measure_once.assert_called_once()
        restore = measure_once.call_args.args[0]
        self.assertIn("--restore-snapshot", restore)
        restore_blocks = blocks(restore)
        self.assertEqual(restore_blocks[0], capture_blocks[0])
        self.assertRegex(restore_blocks[1], r"^scratch:file:.+(?<!,ro)$")
        self.assertNotEqual(restore_blocks[1], capture_blocks[1])
        self.assertEqual(seeds, [microvm_tests.PLATFORM_FILESYSTEM_HOST_SEED])
        self.assertEqual(
            measure_once.call_args.kwargs["environment"]["OPENVMM_LOG"], "off"
        )
        self.assertTrue(measure_once.call_args.kwargs["guest_exit_prequeued"])
        self.assertEqual(
            measure_once.call_args.kwargs["failure_marker"],
            microvm_tests.PLATFORM_FILESYSTEM_FAILURE_MARKER,
        )
        self.assertEqual(logs, ["platform-filesystem-restore.log"])

    def test_platform_filesystem_requires_the_platform_repair_and_the_guest_check(
        self,
    ):
        complete = (
            microvm_tests.PLATFORM_POST_RESTORE_MARKER,
            microvm_tests.PLATFORM_FILESYSTEM_MARKER,
        )
        for missing in complete:
            output = b"".join(
                marker + b"\r\n" for marker in complete if marker != missing
            )
            with (
                self.subTest(missing=missing),
                tempfile.TemporaryDirectory() as temporary,
            ):
                with self.assertRaisesRegex(
                    RuntimeError,
                    "^platform filesystem restore did not report "
                    + re.escape(repr(missing.decode()))
                    + "$",
                ):
                    self._run_platform_filesystem(
                        Path(temporary), self._platform_filesystem_measure(output)
                    )

    def test_platform_filesystem_requires_the_guest_result_on_the_host(self):
        for result in (None, b"NVX-GUEST-TO-HOS"):
            with (
                self.subTest(result=result),
                tempfile.TemporaryDirectory() as temporary,
            ):
                with self.assertRaisesRegex(
                    RuntimeError,
                    "^platform filesystem restore did not write the guest's result$",
                ):
                    self._run_platform_filesystem(
                        Path(temporary),
                        self._platform_filesystem_measure(result=result),
                    )

    def test_platform_filesystem_reports_guest_failures(self):
        failure = benchmark.GuestFailureReported(
            "NVX-PLATFORM-FILESYSTEM-FAIL read", "tail"
        )
        with tempfile.TemporaryDirectory() as temporary:
            with self.assertRaises(RuntimeError) as raised:
                self._run_platform_filesystem(
                    Path(temporary), MagicMock(side_effect=failure)
                )
        self.assertEqual(
            str(raised.exception),
            "platform filesystem restore: guest reported "
            "NVX-PLATFORM-FILESYSTEM-FAIL read\n"
            "--- OpenVMM output ---\ntail",
        )

    def test_platform_filesystem_keeps_the_snapshot_intact(self):
        original = ("manifest", "state", "memory", None)
        changed = ("manifest", "state", "changed", None)
        with tempfile.TemporaryDirectory() as temporary:
            with self.assertRaisesRegex(
                RuntimeError,
                "^platform filesystem restore modified snapshot artifacts$",
            ):
                self._run_platform_filesystem(
                    Path(temporary),
                    self._platform_filesystem_measure(),
                    # The capture, then the clone.
                    fingerprints=[original, changed],
                )

    def test_platform_aggregate_export_script_mounts_and_checks_the_aggregate(self):
        script = microvm_tests._read_script("platform-aggregate-export.sh")
        # The clone keeps its captured command line, which discovers the slot
        # but names no filesystem, so the guest mounts the aggregate itself.
        self.assertIn(
            "\ngrep -q 'virtio_mmio.device=0x1000@0xd0001000:17' /proc/cmdline ||",
            script,
        )
        self.assertIn(
            "\nif grep -Eq '(^| )(virtfs_|nvx_share=)' /proc/cmdline;", script
        )
        self.assertIn('\nmount -t virtiofs microvm "$shares" ||', script)
        self.assertIn(r"""[ "$(ls "$shares" | tr '\n' ' ')" = "0 1 2 3 4 " ]""", script)
        # It checks every child of the aggregate, and binds a directory and a
        # file child where it needs them.
        for child in range(5):
            self.assertIn(f'"$shares/{child}', script)
        self.assertIn('\nmount --bind "$shares/0" /workspace ||', script)
        self.assertIn('\nmount --bind "$shares/3" /config/settings.json ||', script)
        self.assertIn(
            "\n    echo "
            f'"{microvm_tests.PLATFORM_AGGREGATE_FAILURE_MARKER.decode()} $1"\n',
            script,
        )
        self.assertTrue(
            script.endswith(
                f"\necho {microvm_tests.PLATFORM_AGGREGATE_MARKER.decode()}\n"
            )
        )

    def _run_platform_aggregate_export(
        self,
        output_dir: Path,
        measure_once: MagicMock,
        *,
        fingerprints: Sequence[tuple[str, str, str, str | None]] | None = None,
        refused: Callable[..., None] | None = None,
        platform: str = "linux",
    ) -> tuple[MagicMock, MagicMock, MagicMock]:
        fingerprint = ("manifest", "state", "memory", None)
        with (
            patch.object(
                microvm_tests,
                "workload_boot_command",
                return_value=["openvmm", "boot"],
            ) as workload_boot_command,
            patch.object(microvm_tests, "capture_snapshot") as capture_snapshot,
            patch.object(microvm_tests, "measure_once", measure_once),
            patch.object(
                microvm_tests,
                "_scratch_snapshot_fingerprint",
                side_effect=fingerprints or itertools.repeat(fingerprint),
            ),
            patch.object(
                microvm_tests, "_expect_process_failure", side_effect=refused
            ) as expect_failure,
            patch.object(microvm_tests.sys, "platform", platform),
        ):
            microvm_tests.run_platform_aggregate_export(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initrd"),
                "kvm",
                memory_mib=128,
                timeout=60,
                output_dir=output_dir,
            )
        return workload_boot_command, capture_snapshot, expect_failure

    @staticmethod
    def _aggregate_children(command: list[str]) -> list[tuple[str, Path, str]]:
        """Return the name, host path, and flags of each `--mount-child` of
        `command`, in order."""
        children: list[tuple[str, Path, str]] = []
        for index, argument in enumerate(command):
            if argument == "--mount-child":
                name, rest = command[index + 1].split(",", 1)
                host_path, flags = rest.split(",", 1) if "," in rest else (rest, "")
                children.append((name, Path(host_path), flags))
        return children

    @staticmethod
    def _option_values(command: list[str], option: str) -> list[str]:
        return [
            command[index + 1]
            for index, argument in enumerate(command)
            if argument == option
        ]

    @staticmethod
    def _aggregate_guest(children: list[tuple[str, Path, str]]) -> None:
        """Change the host trees as the clone's guest does through the
        aggregate."""
        roots = {name: host_path for name, host_path, _ in children}
        (roots["0"] / "from-guest").write_bytes(b"NVX-GUEST-WRITE\n")
        (roots["0"] / "guest-directory").mkdir()
        with (roots["2"] / "notes one.txt").open("ab") as notes:
            notes.write(b"NVX-GUEST-NOTE\n")
        roots["4"].write_bytes(b"NVX-GUEST-OUTPUT\n")

    @classmethod
    def _platform_aggregate_measure(
        cls,
        output: bytes | None = None,
        *,
        guest: Callable[[list[tuple[str, Path, str]]], None] | None = None,
        on_restore: Callable[[list[str]], None] | None = None,
    ) -> MagicMock:
        def measure(command: list[str], **kwargs: object) -> None:
            if on_restore is not None:
                on_restore(command)
            (guest or cls._aggregate_guest)(cls._aggregate_children(command))
            log_path = cast(Path, kwargs["log_path"])
            log_path.parent.mkdir(parents=True, exist_ok=True)
            log_path.write_bytes(
                output
                if output is not None
                else microvm_tests.PLATFORM_POST_RESTORE_MARKER
                + b"\r\n"
                + microvm_tests.PLATFORM_AGGREGATE_MARKER
                + b"\r\n"
                + benchmark.RESTORE_MARKER
                + b"\r\n"
            )

        return MagicMock(side_effect=measure)

    def test_platform_aggregate_export_attaches_an_aggregate_at_the_restore(self):
        def blocks(command: list[str]) -> list[str]:
            return self._option_values(command, "--microvm-sandbox-block")

        trees: dict[str, dict[str, bytes | None]] = {}

        def on_restore(command: list[str]) -> None:
            for name, host_path, flags in self._aggregate_children(command):
                trees[name] = (
                    {"": host_path.read_bytes()}
                    if flags.endswith("file")
                    else microvm_tests._tree_contents(host_path)
                )

        # Each refused restore requests an aggregate that a cold boot refuses
        # for the reason that the scenario expects.
        refusals: list[str] = []

        def refused(command: list[str], *args: object, **_kwargs: object) -> None:
            reason = cast(bytes, args[2])
            children = self._aggregate_children(command)
            roots = [host_path for _, host_path, _ in children]
            denied = [
                Path(path) for path in self._option_values(command, "--mount-deny")
            ]
            if reason == b"must not overlap":
                (_, first, _), (_, second, _) = children
                self.assertTrue(second.is_relative_to(first))
                refusals.append(
                    "overlap" if first.is_dir() and second.is_dir() else "file"
                )
            elif reason == b"not a regular file":
                ((_, host_path, flags),) = children
                self.assertTrue(host_path.is_dir())
                self.assertEqual(flags, "ro,file")
                refusals.append("directory-as-file")
            elif reason == b"not a plain directory":
                ((_, host_path, flags),) = children
                self.assertTrue(host_path.is_file())
                self.assertEqual(flags, "ro")
                refusals.append("file-as-directory")
            elif reason == b"not unique":
                self.assertEqual([name for name, _, _ in children], ["same", "same"])
                self.assertTrue(all(root.is_dir() for root in roots))
                refusals.append("repeated-name")
            elif reason == b"exposes the file":
                file_children = [
                    host_path
                    for _, host_path, flags in children
                    if flags.endswith("file")
                ]
                self.assertIn(denied[-1], file_children)
                refusals.append("file-policy")
            elif reason == b"outside the filesystem export roots":
                self.assertTrue(denied[-1].is_dir())
                self.assertFalse(any(denied[-1].is_relative_to(root) for root in roots))
                refusals.append("outside-policy")
            elif reason == b"absolute host path":
                self.assertFalse(denied[-1].is_absolute())
                refusals.append("relative-policy")
            else:
                self.fail(f"unexpected refusal {reason!r}")

        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary) / "logs"
            measure_once = self._platform_aggregate_measure(on_restore=on_restore)
            (
                workload_boot_command,
                capture_snapshot,
                expect_failure,
            ) = self._run_platform_aggregate_export(
                output_dir, measure_once, refused=refused
            )
            logs = sorted(path.name for path in output_dir.iterdir())

        self.assertIn("platform-aggregate-export", microvm_tests.MICROVM_TEST_SCENARIOS)
        self.assertIn(
            "platform-aggregate-export", microvm_tests.SANDBOX_CONTROL_SCENARIOS
        )
        # A platform command line carries no caller tokens, and the capture
        # leaves the filesystem slot dormant.
        self.assertEqual(workload_boot_command.call_args.args[5], "")
        capture_command = capture_snapshot.call_args.args[0]
        self.assertNotIn("--mount", capture_command)
        self.assertNotIn("--mount-aggregate", capture_command)
        self.assertEqual(
            capture_command[capture_command.index("--snapshot-tier") + 1], "platform"
        )
        capture_blocks = blocks(capture_command)
        self.assertEqual(len(capture_blocks), 2)
        self.assertRegex(capture_blocks[0], r"^distro:file:.+,ro$")
        self.assertRegex(capture_blocks[1], r"^scratch:file:.+(?<!,ro)$")
        self.assertEqual(capture_snapshot.call_args.kwargs["processors"], 1)
        self.assertEqual(
            capture_snapshot.call_args.kwargs["post_restore_script"],
            microvm_tests._read_script("platform-aggregate-export.sh"),
        )

        # One clone restores the snapshot with a fresh scratch and attaches the
        # aggregate of the filesystem-shares scenario to the dormant slot.
        measure_once.assert_called_once()
        restore = measure_once.call_args.args[0]
        self.assertIn("--restore-snapshot", restore)
        restore_blocks = blocks(restore)
        self.assertEqual(restore_blocks[0], capture_blocks[0])
        self.assertRegex(restore_blocks[1], r"^scratch:file:.+(?<!,ro)$")
        self.assertNotEqual(restore_blocks[1], capture_blocks[1])
        self.assertEqual(
            self._option_values(restore, "--mount-aggregate"), ["/run/nvx/shares"]
        )
        children = self._aggregate_children(restore)
        self.assertEqual(
            [(name, flags) for name, _, flags in children],
            [("0", "rw"), ("1", "ro"), ("2", "rw"), ("3", "ro,file"), ("4", "rw,file")],
        )
        workspace, toolcache, data, settings, output = (
            host_path for _, host_path, _ in children
        )
        self.assertEqual(
            self._option_values(restore, "--mount-deny"),
            [str(data), str(workspace / "secrets"), str(toolcache / "credentials")],
        )
        self.assertEqual(
            self._option_values(restore, "--mount-allow"),
            [str(data / "public"), str(data / "notes one.txt")],
        )
        self.assertEqual(
            self._option_values(restore, "--mount-write"), [str(data / "notes one.txt")]
        )
        self.assertNotIn("--mount-owner", restore)
        self.assertEqual(
            trees,
            {
                "0": {
                    "secrets": None,
                    "secrets/token": b"NVX-SECRET",
                    "seed": b"NVX-WORKSPACE",
                },
                "1": {
                    "credentials": None,
                    "credentials/token": b"NVX-CREDENTIAL",
                    "seed": b"NVX-TOOLCACHE",
                    "tools": None,
                    "tools/node": b"NVX-TOOL",
                },
                "2": {
                    "notes one.txt": b"NVX-NOTES\n",
                    "private.txt": b"NVX-PRIVATE",
                    "public": None,
                    "public/readme": b"NVX-PUBLIC",
                },
                "3": {"": b"NVX-SETTINGS"},
                "4": {"": b"NVX-OUTPUT\n"},
            },
        )
        # Neither file child shares its directory, which holds another file.
        self.assertEqual(settings.name, "settings.json")
        self.assertEqual(output.name, "output.txt")
        self.assertEqual(
            measure_once.call_args.kwargs["environment"]["OPENVMM_LOG"], "off"
        )
        self.assertTrue(measure_once.call_args.kwargs["guest_exit_prequeued"])
        self.assertEqual(
            measure_once.call_args.kwargs["failure_marker"],
            microvm_tests.PLATFORM_AGGREGATE_FAILURE_MARKER,
        )
        self.assertEqual(logs, ["platform-aggregate-export-restore.log"])

        # OpenVMM refuses the other restores before the guest runs.
        self.assertEqual(
            [entry.args[3] for entry in expect_failure.call_args_list],
            [reason for _, reason in microvm_tests.PLATFORM_AGGREGATE_REJECTED],
        )
        self.assertEqual(
            [entry.args[1].name for entry in expect_failure.call_args_list],
            [
                f"platform-aggregate-export-rejected-{name}.log"
                for name, _ in microvm_tests.PLATFORM_AGGREGATE_REJECTED
            ],
        )
        self.assertEqual(
            refusals,
            [
                "overlap",
                "file",
                "directory-as-file",
                "file-as-directory",
                "repeated-name",
                "file-policy",
                "outside-policy",
                "relative-policy",
            ],
        )
        for entry in expect_failure.call_args_list:
            self.assertIn("--restore-snapshot", entry.args[0])
            self.assertEqual(blocks(entry.args[0]), restore_blocks)
            self.assertNotIn("--mount-owner", entry.args[0])
            self.assertEqual(
                entry.kwargs["forbidden_markers"],
                (
                    microvm_tests.PLATFORM_POST_RESTORE_MARKER,
                    microvm_tests.PLATFORM_AGGREGATE_MARKER,
                    benchmark.RESTORE_MARKER,
                ),
            )

    def test_platform_aggregate_export_refuses_caller_ownership_on_windows(self):
        with tempfile.TemporaryDirectory() as temporary:
            _, _, expect_failure = self._run_platform_aggregate_export(
                Path(temporary), self._platform_aggregate_measure(), platform="win32"
            )
        rejected = len(microvm_tests.PLATFORM_AGGREGATE_REJECTED)
        self.assertEqual(len(expect_failure.call_args_list), rejected + 1)
        owner = expect_failure.call_args_list[-1]
        self.assertEqual(
            owner.args[3], microvm_tests.PLATFORM_AGGREGATE_OWNER_REJECTION
        )
        self.assertEqual(
            owner.args[1].name, "platform-aggregate-export-rejected-caller-owner.log"
        )
        # The restore is the clone's, with caller ownership.
        self.assertEqual(owner.args[0][-2:], ["--mount-owner", "caller"])
        self.assertEqual(len(self._aggregate_children(owner.args[0])), 5)

    def test_platform_aggregate_export_requires_the_platform_repair_and_the_check(
        self,
    ):
        complete = (
            microvm_tests.PLATFORM_POST_RESTORE_MARKER,
            microvm_tests.PLATFORM_AGGREGATE_MARKER,
        )
        for missing in complete:
            output = b"".join(
                marker + b"\r\n" for marker in complete if marker != missing
            )
            with (
                self.subTest(missing=missing),
                tempfile.TemporaryDirectory() as temporary,
            ):
                with self.assertRaisesRegex(
                    RuntimeError,
                    "^platform aggregate export restore did not report "
                    + re.escape(repr(missing.decode()))
                    + "$",
                ):
                    self._run_platform_aggregate_export(
                        Path(temporary), self._platform_aggregate_measure(output)
                    )

    def test_platform_aggregate_export_requires_exactly_the_guest_changes(self):
        def guest_then(
            change: Callable[[dict[str, Path]], object],
        ) -> Callable[[list[tuple[str, Path, str]]], None]:
            def guest(children: list[tuple[str, Path, str]]) -> None:
                self._aggregate_guest(children)
                change({name: host_path for name, host_path, _ in children})

            return guest

        def skip_write(children: list[tuple[str, Path, str]]) -> None:
            roots = {name: host_path for name, host_path, _ in children}
            (roots["0"] / "guest-directory").mkdir()

        def skip_directory(children: list[tuple[str, Path, str]]) -> None:
            roots = {name: host_path for name, host_path, _ in children}
            (roots["0"] / "from-guest").write_bytes(b"NVX-GUEST-WRITE\n")

        for name, guest, message in (
            ("missing write", skip_write, "did not write to the read-write directory"),
            (
                "missing directory",
                skip_directory,
                "did not create the guest's directory",
            ),
            (
                "denied path",
                guest_then(
                    lambda roots: (roots["0"] / "secrets" / "token").write_bytes(b"x")
                ),
                "changed a denied path",
            ),
            (
                "read-only directory",
                guest_then(lambda roots: (roots["1"] / "mutation").write_bytes(b"x")),
                "changed the read-only directory",
            ),
            (
                "data beyond the notes",
                guest_then(
                    lambda roots: (roots["2"] / "private.txt").write_bytes(b"x")
                ),
                "changed the data directory beyond its writable path",
            ),
            (
                "read-only file",
                guest_then(lambda roots: roots["3"].write_bytes(b"x")),
                "changed the shared files' directories",
            ),
            (
                "file's directory",
                guest_then(
                    lambda roots: (roots["4"].parent / "added").write_bytes(b"x")
                ),
                "changed the shared files' directories",
            ),
        ):
            with (
                self.subTest(name=name),
                tempfile.TemporaryDirectory() as temporary,
            ):
                with self.assertRaisesRegex(
                    RuntimeError, "^platform aggregate export restore " + message
                ):
                    self._run_platform_aggregate_export(
                        Path(temporary), self._platform_aggregate_measure(guest=guest)
                    )

    def test_platform_aggregate_export_reports_guest_failures(self):
        failure = benchmark.GuestFailureReported(
            "NVX-PLATFORM-AGGREGATE-FAIL mount", "tail"
        )
        with tempfile.TemporaryDirectory() as temporary:
            with self.assertRaises(RuntimeError) as raised:
                self._run_platform_aggregate_export(
                    Path(temporary), MagicMock(side_effect=failure)
                )
        self.assertEqual(
            str(raised.exception),
            "platform aggregate export restore: guest reported "
            "NVX-PLATFORM-AGGREGATE-FAIL mount\n"
            "--- OpenVMM output ---\ntail",
        )

    def test_platform_aggregate_export_keeps_the_snapshot_and_the_trees_intact(self):
        original = ("manifest", "state", "memory", None)
        changed = ("manifest", "state", "changed", None)
        for fingerprints, message in (
            # The capture, then the clone.
            (
                [original, changed],
                "^platform aggregate export restore modified snapshot artifacts$",
            ),
            # The capture, the clone, then the refused restores.
            (
                [original, original, changed],
                "^a refused platform aggregate export restore modified snapshot "
                "artifacts$",
            ),
        ):
            with (
                self.subTest(message=message),
                tempfile.TemporaryDirectory() as temporary,
            ):
                with self.assertRaisesRegex(RuntimeError, message):
                    self._run_platform_aggregate_export(
                        Path(temporary),
                        self._platform_aggregate_measure(),
                        fingerprints=fingerprints,
                    )

        def refused_then(
            change: Callable[[dict[str, Path]], object],
        ) -> Callable[..., None]:
            def refused(command: list[str], *_args: object, **_kwargs: object) -> None:
                # A refused restore of the whole aggregate that reached the
                # guest might write to a share.
                children = self._aggregate_children(command)
                if len(children) == 5:
                    change({name: host_path for name, host_path, _ in children})

            return refused

        changes: tuple[tuple[str, Callable[[dict[str, Path]], object]], ...] = (
            (
                "workspace",
                lambda roots: (roots["0"] / "secrets" / "token").write_bytes(b"x"),
            ),
            ("data", lambda roots: (roots["2"] / "private.txt").write_bytes(b"x")),
        )
        for tree, change in changes:
            with (
                self.subTest(tree=tree),
                tempfile.TemporaryDirectory() as temporary,
            ):
                with self.assertRaisesRegex(
                    RuntimeError,
                    "^a refused platform aggregate export restore changed a shared "
                    "tree$",
                ):
                    self._run_platform_aggregate_export(
                        Path(temporary),
                        self._platform_aggregate_measure(),
                        refused=refused_then(change),
                    )


if __name__ == "__main__":
    unittest.main()

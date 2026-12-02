#!/usr/bin/env python3
# pyright: reportPrivateUsage=false

import re
import subprocess
import sys
import tempfile
import unittest
from collections.abc import Collection, Mapping
from pathlib import Path
from typing import NamedTuple
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).parent))
from microvm_testing import (
    posix_shell as _posix_shell,
)
from nvx_tools import (  # noqa: E402
    microvm_tests,
    openvmm_process,
)
from nvx_tools.build_constants import (  # noqa: E402
    BuildConstants,
)


class _ControlConsoleRun(NamedTuple):
    """What the interrupt-map script's traffic did with a control console."""

    returncode: int
    output: str
    attaches: int
    rebinds: int
    unbound: str | None
    bound: str | None


def _read_optional(path: Path) -> str | None:
    return path.read_text(encoding="ascii") if path.exists() else None


class DeviceTests(unittest.TestCase):
    def test_sandbox_blocks_use_fixed_roles_and_access(self):
        with (
            patch.object(
                microvm_tests,
                "workload_boot_command",
                return_value=["openvmm", "boot"],
            ),
            patch.object(microvm_tests, "run_guest_script") as run_guest_script,
        ):
            microvm_tests.run_sandbox_blocks(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initrd"),
                "whp",
                memory_mib=128,
                timeout=60,
                log_path=Path("sandbox-blocks.log"),
            )

        command = run_guest_script.call_args.args[0]
        values = [
            command[index + 1]
            for index, value in enumerate(command)
            if value == "--microvm-sandbox-block"
        ]
        self.assertEqual(len(values), 2)
        self.assertTrue(values[0].startswith("distro:file:"))
        self.assertTrue(values[0].endswith(",ro"))
        self.assertTrue(values[1].startswith("scratch:file:"))
        self.assertFalse(values[1].endswith(",ro"))
        self.assertEqual(
            run_guest_script.call_args.args[2],
            microvm_tests.SANDBOX_BLOCKS_COMPLETION_MARKER,
        )

    @staticmethod
    def _virtio_report(
        devices: dict[int, tuple[int, Collection[int]]],
    ) -> str:
        """Returns the guest's report of `devices`, by the base of their MMIO
        windows, as the virtio-features scenario's script prints it, with
        128-character feature strings and the console's carriage returns."""
        lines = ["NVX-GUEST-SCRIPT-START echo is not a report"]
        for base, (device_id, features) in devices.items():
            bits = "".join("1" if bit in features else "0" for bit in range(128))
            lines.append(
                f"NVX-VIRTIO-FEATURES base={base:#x} device={device_id:#06x} "
                f"features={bits}\r"
            )
        lines.append("NVX-VIRTIO-FEATURES-OK\r")
        return "\n".join(lines) + "\n"

    @staticmethod
    def _documented_devices() -> dict[int, tuple[int, Collection[int]]]:
        return {
            base: (device.device_id, device.features)
            for base, device in microvm_tests.MICROVM_VIRTIO_DEVICES.items()
        }

    def test_virtio_features_attach_every_fixed_device(self):
        report = self._virtio_report(self._documented_devices())
        with (
            patch.object(
                microvm_tests,
                "workload_boot_command",
                return_value=["openvmm", "boot"],
            ) as boot_command,
            patch.object(
                microvm_tests,
                "run_guest_script",
                return_value={"text": report, "output": report},
            ) as run_guest_script,
        ):
            microvm_tests.run_virtio_features(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initrd"),
                "kvm",
                memory_mib=128,
                timeout=60,
                log_path=Path("virtio-features.log"),
            )

        self.assertEqual(
            boot_command.call_args.kwargs["network"],
            microvm_tests.VIRTIO_FEATURES_NETWORK,
        )
        command = run_guest_script.call_args.args[0]
        self.assertNotIn("boot_console", boot_command.call_args.kwargs)
        self.assertEqual(command[2:4], ["--microvm-control-console", "none"])
        blocks = [
            command[index + 1]
            for index, value in enumerate(command)
            if value == "--microvm-sandbox-block"
        ]
        self.assertEqual(len(blocks), 2)
        self.assertTrue(blocks[0].startswith("distro:file:"))
        self.assertTrue(blocks[0].endswith(",ro"))
        self.assertTrue(blocks[1].startswith("scratch:file:"))
        self.assertFalse(blocks[1].endswith(",ro"))
        self.assertEqual(
            run_guest_script.call_args.args[2],
            microvm_tests.VIRTIO_FEATURES_COMPLETION_MARKER,
        )

    def test_virtio_features_fail_on_the_features_of_microvm_abi_2(self):
        # ABI 2 offered access-platform on every device but the NIC, and the
        # console size on both consoles.
        devices = self._documented_devices()
        for base, (device_id, features) in list(devices.items()):
            if device_id != 1:
                devices[base] = (device_id, {*features, 33})
            if device_id == 3:
                devices[base] = (device_id, {*devices[base][1], 0})
        report = self._virtio_report(devices)
        with (
            patch.object(
                microvm_tests,
                "workload_boot_command",
                return_value=["openvmm", "boot"],
            ),
            patch.object(
                microvm_tests,
                "run_guest_script",
                return_value={"text": report, "output": report},
            ),
            self.assertRaises(RuntimeError) as raised,
        ):
            microvm_tests.run_virtio_features(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initrd"),
                "whp",
                memory_mib=128,
                timeout=60,
                log_path=Path("virtio-features.log"),
            )
        message = str(raised.exception)
        self.assertIn(
            "Host filesystem at 0xd0001000 negotiated feature bits 33 besides its "
            "documented ones",
            message,
        )
        self.assertIn(
            "Boot console at 0xd0002000 negotiated feature bits 0, 33 besides",
            message,
        )
        self.assertIn(
            "Control console at 0xd0007000 negotiated feature bits 0, 33 besides",
            message,
        )
        self.assertIn(
            "`distro` block at 0xd0003000 negotiated feature bits 33", message
        )
        self.assertIn(
            "`scratch` block at 0xd0006000 negotiated feature bits 33", message
        )
        self.assertNotIn("Network", message)

    def test_virtio_features_name_each_departure_from_the_guide(self):
        accepted = self._virtio_report(self._documented_devices())
        microvm_tests.check_virtio_features(accepted)
        cases: list[tuple[str, dict[int, tuple[int, Collection[int]]], str]] = []
        missing = self._documented_devices()
        del missing[0xD000_0000]
        cases.append(("missing", missing, "no Network is reported at 0xd0000000"))
        unknown = self._documented_devices()
        unknown[0xD000_4000] = (2, {28, 29, 32})
        cases.append(
            ("unknown", unknown, "an unexpected virtio device 2 is at 0xd0004000")
        )
        kind = self._documented_devices()
        kind[0xD000_2000] = (2, kind[0xD000_2000][1])
        cases.append(
            (
                "kind",
                kind,
                "Boot console at 0xd0002000 is virtio device 2, not 3",
            )
        )
        lacking = self._documented_devices()
        lacking[0xD000_3000] = (2, {2, 6, 9, 10, 28, 29, 32})
        cases.append(
            (
                "lacking",
                lacking,
                "`distro` block at 0xd0003000 lacks feature bits 5",
            )
        )
        for name, devices, problem in cases:
            with (
                self.subTest(name=name),
                self.assertRaisesRegex(RuntimeError, re.escape(problem)),
            ):
                microvm_tests.check_virtio_features(self._virtio_report(devices))
        with self.assertRaisesRegex(RuntimeError, "is reported twice"):
            microvm_tests.check_virtio_features(accepted + accepted)
        for line in (
            "NVX-VIRTIO-FEATURES base=0xd0000000 device=0x0001",
            "NVX-VIRTIO-FEATURES base=0xd0000000 device=0x0001 features=01x",
            "NVX-VIRTIO-FEATURES base=d0000000z device=0x0001 features=01",
            "NVX-VIRTIO-FEATURES base",
        ):
            with (
                self.subTest(line=line),
                self.assertRaisesRegex(RuntimeError, "malformed virtio device report"),
            ):
                microvm_tests.check_virtio_features(accepted + line + "\n")

    def test_virtio_devices_are_the_architecture_guides(self):
        # Table 2.7 places each fixed device, and Table 2.8 lists its device ID
        # and its feature bits, by number and by name.
        guide = (
            BuildConstants.REPO_ROOT
            / "doc"
            / "design"
            / "2.5-device-topology-transport-and-discovery.md"
        ).read_text(encoding="utf-8")

        def table(number: str) -> list[list[str]]:
            caption = f"**Table {number}.**"
            lines = guide[guide.index(caption) :].splitlines()[2:]
            rows: list[list[str]] = []
            for line in lines[2:]:
                if not line.startswith("|"):
                    break
                rows.append([cell.strip() for cell in line.strip("|").split("|")])
            return rows

        names = {
            "VIRTIO_NET_F_MAC": 5,
            "VIRTIO_BLK_F_SEG_MAX": 2,
            "VIRTIO_BLK_F_RO": 5,
            "VIRTIO_BLK_F_BLK_SIZE": 6,
            "VIRTIO_BLK_F_FLUSH": 9,
            "VIRTIO_BLK_F_TOPOLOGY": 10,
            "VIRTIO_F_INDIRECT_DESC": 28,
            "VIRTIO_F_EVENT_IDX": 29,
            "VIRTIO_F_VERSION_1": 32,
        }
        bases = {
            row[0]: int(row[2].strip("`").split("..")[0], 16) for row in table("2.7")
        }
        irqs = {row[0]: int(row[3]) for row in table("2.7")}
        documented: dict[int, microvm_tests.MicrovmVirtioDevice] = {}
        for device, device_id, bits, features in table("2.8"):
            numbers = frozenset(int(bit) for bit in bits.split(", "))
            self.assertEqual(
                frozenset(names[name.strip("`")] for name in features.split(", ")),
                numbers,
                device,
            )
            documented[bases[device]] = microvm_tests.MicrovmVirtioDevice(
                device, int(device_id), numbers, irqs[device]
            )
        self.assertEqual(documented, microvm_tests.MICROVM_VIRTIO_DEVICES)
        # The device of window n, n windows of 4 KiB past 0xd0000000, has IOAPIC
        # input 16 + n, past the ISA IRQs.
        for base, device in documented.items():
            self.assertEqual(device.irq, 16 + (base - 0xD000_0000) // 0x1000, device)

    @staticmethod
    def _interrupt_report(
        steps: dict[str, dict[int, tuple[str, int, int]]],
        *,
        chip: str = "IO-APIC",
        trigger: str = "edge",
        shared: str = "",
        unhandled: Mapping[int, int] | None = None,
        errors: tuple[int, int, int] | None = (0, 0, 0),
    ) -> str:
        """Returns the interrupt-map scenario's report of `steps`: after each
        step, each device by the base of its window, with its name, interrupt,
        interrupt count, and count of interrupts that found no work, which
        `unhandled` gives by base and is otherwise 0, as the scenario's script
        prints it, with the console's carriage returns."""
        lines = ["NVX-GUEST-SCRIPT-START echo is not a report"]
        for step, devices in steps.items():
            for base, (name, irq, count) in devices.items():
                actions = name + (f",{shared}" if shared else "")
                lines.append(
                    f"NVX-INTERRUPT-MAP step={step} base={base:#x} device={name} "
                    f"irq={irq} chip={chip} hwirq={irq} type={trigger} "
                    f"actions={actions} count={count} "
                    f"unhandled={(unhandled or {}).get(base, 0)}\r"
                )
        if errors is not None:
            lines.append(
                f"NVX-INTERRUPT-MAP-ERRORS err={errors[0]} mis={errors[1]} "
                f"spu={errors[2]}\r"
            )
        lines.append("NVX-INTERRUPT-MAP-OK\r")
        return "\n".join(lines) + "\n"

    @staticmethod
    def _documented_interrupts(
        bases: Collection[int], step: str, count: int
    ) -> dict[str, dict[int, tuple[str, int, int]]]:
        return {
            step: {
                base: (
                    f"virtio{index}",
                    microvm_tests.MICROVM_VIRTIO_DEVICES[base].irq,
                    count,
                )
                for index, base in enumerate(sorted(bases))
            }
        }

    def _check_interrupts(self, report: str) -> None:
        steps, errors = microvm_tests.parse_interrupt_map(report)
        microvm_tests.check_interrupt_map(
            steps, errors, microvm_tests.MICROVM_VIRTIO_DEVICES, before="boot"
        )

    def test_interrupt_map_names_each_departure_from_the_guide(self):
        bases = microvm_tests.MICROVM_VIRTIO_DEVICES
        accepted = {
            **self._documented_interrupts(bases, "boot", 1),
            **self._documented_interrupts(bases, "traffic", 5),
        }
        self._check_interrupts(self._interrupt_report(accepted))
        # Interrupts that found no work are reported, not checked: a console's
        # driver polls for its output, so nearly all of its interrupts find
        # none, and the NIC's polling can leave one too.
        self._check_interrupts(
            self._interrupt_report(
                accepted,
                unhandled={0xD000_0000: 1, 0xD000_2000: 4177, 0xD000_7000: 1},
            )
        )

        # ABI 2 put each device on an ISA IRQ, and the NIC on 10 on KVM.
        isa = {0xD000_0000: 10, 0xD000_1000: 6, 0xD000_2000: 7}
        abi_2 = {
            step: {
                base: (name, isa.get(base, irq), count)
                for base, (name, irq, count) in devices.items()
            }
            for step, devices in accepted.items()
        }
        with self.assertRaises(RuntimeError) as raised:
            self._check_interrupts(self._interrupt_report(abi_2))
        message = str(raised.exception)
        self.assertIn("Network at 0xd0000000 interrupts on IRQ 10, not 16", message)
        self.assertIn(
            "Host filesystem at 0xd0001000 interrupts on IRQ 6, not 17", message
        )
        self.assertIn("Boot console at 0xd0002000 interrupts on IRQ 7, not 18", message)
        self.assertNotIn("`distro` block", message)

        quiet = {
            **accepted,
            "traffic": {
                base: (name, irq, 1 if base == 0xD000_6000 else count)
                for base, (name, irq, count) in accepted["traffic"].items()
            },
        }
        missing = {
            step: {
                base: entry for base, entry in devices.items() if base != 0xD000_3000
            }
            for step, devices in accepted.items()
        }
        unknown = {
            step: {**devices, 0xD000_4000: ("virtio9", 20, 1)}
            for step, devices in accepted.items()
        }
        for name, report, problem in (
            (
                "level",
                self._interrupt_report(accepted, trigger="level"),
                "Network's IRQ 16 is level-triggered",
            ),
            (
                "pic",
                self._interrupt_report(accepted, chip="XT-PIC"),
                "Network's IRQ 16 is input 16 of XT-PIC, not the IOAPIC input of "
                "its number",
            ),
            (
                "shared",
                self._interrupt_report(accepted, shared="rtc0"),
                "Control console shares IRQ 23, whose handlers are virtio5,rtc0",
            ),
            (
                "quiet",
                self._interrupt_report(quiet),
                "`scratch` block's IRQ 22 fired 1 times after step boot and 1 "
                "after step traffic",
            ),
            (
                "missing",
                self._interrupt_report(missing),
                "no `distro` block is reported at 0xd0003000 after step boot",
            ),
            (
                "unknown",
                self._interrupt_report(unknown),
                "an unexpected device virtio9 at 0xd0004000 is reported after step "
                "boot",
            ),
            (
                "errors",
                self._interrupt_report(accepted, errors=(2, 1, 0)),
                "/proc/interrupts counts 2 APIC errors or spurious PIC interrupts "
                "(ERR), 1 misrouted IOAPIC interrupts (MIS), and 0 spurious APIC "
                "interrupts (SPU)",
            ),
            (
                "spurious",
                self._interrupt_report(accepted, errors=(0, 0, 3)),
                "and 3 spurious APIC interrupts (SPU)",
            ),
            (
                "no errors",
                self._interrupt_report(accepted, errors=None),
                "the guest reported no ERR, MIS, and SPU counts",
            ),
            (
                "no traffic",
                self._interrupt_report({"boot": accepted["boot"]}),
                "no device is reported after step traffic",
            ),
        ):
            with (
                self.subTest(name=name),
                self.assertRaisesRegex(RuntimeError, re.escape(problem)),
            ):
                self._check_interrupts(report)
        for line in (
            "NVX-INTERRUPT-MAP step=boot base=0xd0000000 device=virtio0 irq=16",
            "NVX-INTERRUPT-MAP step=boot base=0xd0000000 device=virtio0 irq=x "
            "chip=IO-APIC hwirq=16 type=edge actions=virtio0 count=1 unhandled=0",
            "NVX-INTERRUPT-MAP step=boot base=0xd0000000 device=virtio0 irq=16 "
            "chip=IO-APIC hwirq=16 type=edge actions=virtio0 count=1",
            "NVX-INTERRUPT-MAP-ERRORS err=0 mis=0",
        ):
            with (
                self.subTest(line=line),
                self.assertRaisesRegex(RuntimeError, "malformed interrupt-map report"),
            ):
                microvm_tests.parse_interrupt_map(line + "\n")
        report = self._interrupt_report(accepted)
        with self.assertRaisesRegex(RuntimeError, "is reported twice after step boot"):
            microvm_tests.parse_interrupt_map(report + report)

    def test_interrupt_map_boots_every_device_and_restores_the_nic_share_and_console(
        self,
    ):
        bases = microvm_tests.MICROVM_VIRTIO_DEVICES
        snapshot_bases = microvm_tests.INTERRUPT_MAP_SNAPSHOT_DEVICES
        cold = self._interrupt_report(
            {
                **self._documented_interrupts(bases, "boot", 1),
                **self._documented_interrupts(bases, "traffic", 5),
            }
        )
        captured = self._interrupt_report(
            self._documented_interrupts(snapshot_bases, "boot", 3), errors=None
        ).replace("NVX-INTERRUPT-MAP-OK", "NVX-INTERRUPT-MAP-CAPTURE")
        # The NIC's polling can leave an interrupt without work after a
        # restore, which the comparison with the capture ignores.
        restored = self._interrupt_report(
            {
                **self._documented_interrupts(snapshot_bases, "restore", 3),
                **self._documented_interrupts(snapshot_bases, "traffic", 9),
            },
            unhandled={0xD000_0000: 1},
        )
        launched: list[list[str]] = []
        staged: list[str] = []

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

            def send_bytes(self, data: bytes) -> None:
                staged.append(data.decode())

            def wait(self, _timeout: float) -> openvmm_process.OpenvmmProcessResult:
                output = restored if "--restore-snapshot" in self.command else captured
                return openvmm_process.OpenvmmProcessResult(0, output.encode())

        with (
            tempfile.TemporaryDirectory() as temporary,
            patch.object(
                microvm_tests,
                "run_guest_script",
                return_value={"text": cold, "output": cold},
            ) as run_guest_script,
            patch.object(microvm_tests, "OpenvmmProcess", FakeProcess),
        ):
            microvm_tests.run_interrupt_map(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initrd"),
                "whp",
                memory_mib=128,
                timeout=60,
                output_dir=Path(temporary),
            )

        command, script, marker = run_guest_script.call_args.args
        self.assertEqual(marker, microvm_tests.INTERRUPT_MAP_COMPLETION_MARKER)
        self.assertIn("--net", command)
        self.assertTrue(command[command.index("--mount") + 1].startswith("/mnt/share,"))
        self.assertEqual(
            command[command.index("--virtio-console") + 1 :][:3],
            ["console", "--microvm-control-console", "none"],
        )
        self.assertEqual(command.count("--microvm-sandbox-block"), 2)
        self.assertIn('[ "$(bound_devices)" -eq 6 ]', script)
        self.assertNotIn("nvx-snapshot", script)
        capture, restore = launched
        self.assertIn("--snapshot-destination", capture)
        self.assertNotIn("--microvm-sandbox-block", capture)
        self.assertEqual(capture[capture.index("--virtio-console") + 1], "console")
        self.assertEqual(restore[restore.index("--virtio-console") + 1], "console")
        self.assertEqual(
            restore[restore.index("--mount") + 1], capture[capture.index("--mount") + 1]
        )
        self.assertEqual(restore[restore.index("--network-profile") + 1], "portable")
        self.assertIn('[ "$(bound_devices)" -eq 3 ]', staged[0])
        self.assertIn(
            "echo NVX-INTERRUPT-MAP-CAPTURE\nnvx-snapshot\nreport restore\n", staged[0]
        )

        # A restore whose interrupts differ from those before the capture fails.
        restored = restored.replace("irq=17 ", "irq=21 ").replace(
            "hwirq=17", "hwirq=21"
        )
        with (
            tempfile.TemporaryDirectory() as temporary,
            patch.object(
                microvm_tests,
                "run_guest_script",
                return_value={"text": cold, "output": cold},
            ),
            patch.object(microvm_tests, "OpenvmmProcess", FakeProcess),
            self.assertRaisesRegex(
                RuntimeError, "Host filesystem at 0xd0001000 interrupts on IRQ 21"
            ),
        ):
            microvm_tests.run_interrupt_map(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initrd"),
                "kvm",
                memory_mib=128,
                timeout=60,
                output_dir=Path(temporary),
            )

    def test_interrupt_map_attaches_the_control_console_to_its_broker(self):
        # The control console's driver can take back every buffer of its
        # output before the device reads its used event, which skips the
        # interrupt of every write (#1400). The guest therefore makes the
        # console interrupt with input: the broker's answer to the bootstrap
        # GuestAttach record, whose bytes are OpenVMM's vector.
        vectors = (
            BuildConstants.REPO_ROOT
            / "nvx"
            / "tests"
            / "vectors"
            / "openvmm"
            / "control_session_protocol_vectors.txt"
        )
        (guest_attach,) = (
            bytes.fromhex(line.split("|")[1])
            for line in vectors.read_text(encoding="utf-8").splitlines()
            if line.startswith("GUEST_ATTACH|")
        )
        self.assertEqual(microvm_tests.INTERRUPT_MAP_GUEST_ATTACH, guest_attach)

        for devices in (
            len(microvm_tests.MICROVM_VIRTIO_DEVICES),
            len(microvm_tests.INTERRUPT_MAP_SNAPSHOT_DEVICES),
        ):
            script = microvm_tests._interrupt_map_script(devices, capture="")
            self.assertNotIn("@", script)
            # Each attach of the control console's step writes the record to
            # the console held open, raw, and silent until its interrupt.
            steps = re.findall(
                r"\{ stty raw -echo <&3 && printf '([^']*)' >&3 &&\n"
                r' +await_irq "\$irq" "\$fired" &&\n',
                script,
            )
            self.assertEqual(len(steps), 1)
            self.assertRegex(steps[0], r"^(\\[0-7]{3})+$")
            written = bytes(
                int(escape, 8) for escape in re.findall(r"\\([0-7]{3})", steps[0])
            )
            self.assertEqual(written, guest_attach)
            self.assertEqual(script.count("/dev/hvc2"), 1)

    def _run_control_console_traffic(
        self, interrupting_attach: int | None
    ) -> _ControlConsoleRun:
        """Run the interrupt-map script's traffic through a control console
        whose attach `interrupting_attach` is the first to interrupt, or none
        if None, and return what the guest printed, how many times it
        attached and rebound the console's driver, and its exit status."""
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        script = microvm_tests._interrupt_map_script(
            len(microvm_tests.MICROVM_VIRTIO_DEVICES), capture=""
        )
        functions = script[: script.index("\ntries=0\n")]
        functions = functions.replace(
            "/sys/bus/virtio/devices/virtio*", '"$root"/devices/virtio*'
        )
        functions = functions.replace("/dev/hvc2", '"$root/hvc2"')
        functions = functions.replace("nvx-exit", "nvx_exit")
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            driver = root / "devices" / "virtio5" / "driver"
            driver.mkdir(parents=True)
            for name in ("count", "attaches", "rebinds"):
                (root / name).write_text("0\n", encoding="ascii")
            result = subprocess.run(
                [shell, "-s", "--", temporary, str(interrupting_attach or 0)],
                input=(
                    "root=$1\nfire_at=$2\n"
                    f"{functions}\n"
                    "nvx_exit() { :; }\n"
                    "device_base() { echo d0007000; }\n"
                    "device_irq() { echo 23; }\n"
                    'irq_count() { cat "$root/count"; }\n'
                    # The attach `fire_at` interrupts; await_irq returns at
                    # once.
                    "await_irq() {\n"
                    '    if [ "$fire_at" -gt 0 ] &&\n'
                    '        [ "$(cat "$root/attaches")" -ge "$fire_at" ]; then\n'
                    '        echo 1 >"$root/count"\n'
                    "    fi\n"
                    "}\n"
                    "stty() {\n"
                    '    [ "$*" = "raw -echo" ] || return 0\n'
                    '    echo $(($(cat "$root/attaches") + 1)) >"$root/attaches"\n'
                    "}\n"
                    # Each rebind resets the console, which the bind records.
                    'rebound() { echo $(($(cat "$root/rebinds") + 1)) >"$root/rebinds"; }\n'
                    "traffic\n"
                ).replace(
                    'echo "$name" >"$driver/bind"',
                    'echo "$name" >"$driver/bind" && rebound',
                ),
                text=True,
                capture_output=True,
                timeout=30,
                check=False,
            )
            return _ControlConsoleRun(
                returncode=result.returncode,
                output=result.stdout + result.stderr,
                attaches=int((root / "attaches").read_text(encoding="ascii")),
                rebinds=int((root / "rebinds").read_text(encoding="ascii")),
                unbound=_read_optional(driver / "unbind"),
                bound=_read_optional(driver / "bind"),
            )

    def test_interrupt_map_reattaches_a_control_console_that_did_not_interrupt(self):
        # The driver can take the broker's answer by polling before the
        # device reads the used event, and the device then rightly skips the
        # interrupt (#1825). The broker answers once per device reset, so the
        # guest rebinds the console's driver and attaches again until an
        # attach interrupts.
        run = self._run_control_console_traffic(3)
        self.assertEqual(run.returncode, 0, run.output)
        self.assertEqual((run.attaches, run.rebinds), (3, 2), run.output)
        self.assertEqual((run.unbound, run.bound), ("virtio5\n", "virtio5\n"))
        quiet = re.findall(
            r"^NVX-INTERRUPT-MAP-CONTROL-QUIET attach=(\d+) status=0x\S+ "
            r"answer=\S+$",
            run.output,
            re.MULTILINE,
        )
        self.assertEqual(quiet, ["1", "2"], run.output)
        self.assertNotIn("NVX-INTERRUPT-MAP-FAIL", run.output)

        run = self._run_control_console_traffic(1)
        self.assertEqual(run.returncode, 0, run.output)
        self.assertEqual((run.attaches, run.rebinds), (1, 0), run.output)
        self.assertNotIn("NVX-INTERRUPT-MAP-CONTROL-QUIET", run.output)

    def test_interrupt_map_fails_a_control_console_that_never_interrupts(self):
        # A control console whose interrupt reaches no handler of its own
        # never interrupts, however many times the guest attaches.
        run = self._run_control_console_traffic(None)
        self.assertEqual(run.returncode, 37, run.output)
        self.assertEqual((run.attaches, run.rebinds), (8, 7), run.output)
        self.assertIn(
            "NVX-INTERRUPT-MAP-QUIET base=0xd0007000 device=virtio5 irq=23 count=0\n",
            run.output,
        )
        self.assertIn("NVX-INTERRUPT-MAP-FAIL code=37\n", run.output)


if __name__ == "__main__":
    unittest.main()

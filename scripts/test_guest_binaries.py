#!/usr/bin/env python3
# pyright: reportPrivateUsage=false

import contextlib
import io
import json
import os
import re
import sys
import tempfile
import unittest
from collections.abc import Generator, Sequence
from pathlib import Path
from typing import cast
from unittest.mock import MagicMock, patch

sys.path.insert(0, str(Path(__file__).parent))
import nvx  # noqa: E402
from nvx_tools import build, guest_binaries  # noqa: E402
from nvx_tools.build_constants import (  # noqa: E402
    BuildConstants,
    GuestRustBuildConstants,
)


def _write_build_output(
    output: Path,
    binaries: tuple[str, ...],
    *,
    recorded: tuple[str, ...],
    architecture: str = "x86_64",
) -> None:
    """Write the output of an earlier build whose manifest records ``recorded``."""
    output.mkdir()
    for binary in binaries:
        (output / binary).write_bytes(f"previous {binary}".encode())
    manifest = {
        "domain": GuestRustBuildConstants.BUILD_MANIFEST_DOMAIN,
        "format": GuestRustBuildConstants.BUILD_MANIFEST_FORMAT,
        "target": guest_binaries.guest_binary_architecture(architecture).target,
        "binaries": {binary: "0" * 64 for binary in recorded},
    }
    (output / GuestRustBuildConstants.BUILD_MANIFEST_NAME).write_text(
        json.dumps(manifest), encoding="utf-8"
    )


def _contents(directory: Path) -> dict[str, bytes]:
    """Return the name and contents of every file in a directory."""
    return {path.name: path.read_bytes() for path in directory.iterdir()}


def _write_dep_info(directory: Path, names: list[str], sources: Sequence[Path]) -> None:
    """Write the dep-info rule that Cargo writes beside each executable."""

    def escape(path: Path) -> str:
        return os.fspath(path).replace(" ", "\\ ")

    prerequisites = "".join(f" {escape(path)}" for path in sources)
    for name in names:
        (directory / f"{name}.d").write_text(
            f"{escape(directory / name)}:{prerequisites}\n", encoding="utf-8"
        )


@contextlib.contextmanager
def _fake_guest_build(
    sources: Sequence[Path] = (BuildConstants.REPO_ROOT / "nvx" / "src" / "lib.rs",),
) -> Generator[MagicMock]:
    """Stand for Cargo, which writes each binary's name as its contents.

    The dep-info beside each binary lists ``sources``.
    """

    def run_cargo(
        command: list[str | os.PathLike[str]],
        *,
        cwd: Path,
        env: dict[str, str],
    ) -> None:
        rendered = [os.fspath(part) for part in command]
        destination = (
            Path(env["CARGO_TARGET_DIR"])
            / rendered[rendered.index("--target") + 1]
            / GuestRustBuildConstants.PROFILE
        )
        destination.mkdir(parents=True, exist_ok=True)
        names = [
            rendered[index + 1]
            for index, value in enumerate(rendered)
            if value == "--bin"
        ]
        for name in names:
            (destination / name).write_bytes(name.encode())
        _write_dep_info(destination, names, sources)

    cargo = MagicMock(side_effect=run_cargo)
    with (
        patch.object(guest_binaries.sys, "platform", "linux"),
        patch.object(
            guest_binaries, "guest_binary_source_sha256", return_value="a" * 64
        ),
        patch.object(guest_binaries, "require_tool", return_value="cargo"),
        patch.object(guest_binaries, "run_checked", cargo),
        patch.object(guest_binaries, "check_static_executables"),
    ):
        yield cargo


class GuestBinaryBuildTests(unittest.TestCase):
    def test_arm_build_keeps_target_inventory_manifest_and_elf_check_together(self):
        with tempfile.TemporaryDirectory() as temporary, _fake_guest_build() as cargo:
            output = Path(temporary) / "arm"
            with patch.object(guest_binaries, "check_static_executables") as check:
                result = guest_binaries.build_guest_binaries(
                    output, architecture="aarch64"
                )
                self.assertEqual(
                    guest_binaries.inspect_guest_binaries(
                        output, architecture="aarch64"
                    ),
                    result,
                )
            command = [
                os.fspath(part)
                for part in cast(
                    Sequence[str | os.PathLike[str]], cargo.call_args.args[0]
                )
            ]
            self.assertEqual(
                command[command.index("--target") + 1], "aarch64-unknown-linux-musl"
            )
            self.assertEqual(
                set(result.binaries), set(GuestRustBuildConstants.ARM_BINARIES)
            )
            self.assertNotIn("nvx-mmio-write", result.binaries)
            self.assertIn("nvx-time-probe", result.binaries)
            manifest = json.loads((output / "manifest.json").read_text())
            self.assertEqual(manifest["target"], "aarch64-unknown-linux-musl")
            self.assertEqual(manifest["binaries"], result.binaries)
            self.assertEqual(check.call_count, 2)
            for call in check.call_args_list:
                self.assertEqual(call.kwargs, {"expected_machine": 183})

    def test_arm_output_with_an_x86_manifest_is_refused_without_overwriting(self):
        with tempfile.TemporaryDirectory() as temporary, _fake_guest_build() as cargo:
            output = Path(temporary) / "arm"
            guest_binaries.build_guest_binaries(output, architecture="aarch64")
            manifest_path = output / GuestRustBuildConstants.BUILD_MANIFEST_NAME
            manifest = json.loads(manifest_path.read_text())
            manifest["target"] = GuestRustBuildConstants.TARGET
            manifest_path.write_text(json.dumps(manifest))
            before = _contents(output)
            with self.assertRaisesRegex(guest_binaries.ScriptError, "unrecognized"):
                guest_binaries.inspect_guest_binaries(output, architecture="aarch64")
            with self.assertRaisesRegex(guest_binaries.ScriptError, "unrecognized"):
                guest_binaries.build_guest_binaries(output, architecture="aarch64")
            self.assertEqual(_contents(output), before)
            self.assertEqual(cargo.call_count, 1)

    def test_arm_rebuild_adds_only_the_new_time_probe_to_the_owned_previous_build(self):
        previous = tuple(
            name
            for name in GuestRustBuildConstants.ARM_BINARIES
            if name != "nvx-time-probe"
        )
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary) / "arm"
            _write_build_output(
                output, previous, recorded=previous, architecture="aarch64"
            )
            before = _contents(output)
            with self.assertRaises(guest_binaries.ScriptError):
                guest_binaries.inspect_guest_binaries(output, architecture="aarch64")
            self.assertEqual(_contents(output), before)
            with _fake_guest_build() as cargo:
                result = guest_binaries.build_guest_binaries(
                    output, architecture="aarch64"
                )
                self.assertEqual(
                    guest_binaries.inspect_guest_binaries(
                        output, architecture="aarch64"
                    ),
                    result,
                )
            cargo.assert_called_once()
            self.assertEqual(
                {path.name for path in output.iterdir()},
                {*GuestRustBuildConstants.ARM_BINARIES, "manifest.json"},
            )
            self.assertEqual(
                (output / "nvx-time-probe").read_bytes(), b"nvx-time-probe"
            )
            self.assertEqual(
                json.loads((output / "manifest.json").read_text())["binaries"],
                result.binaries,
            )
            self.assertFalse(any(output.parent.glob(".arm.work-*")))

    def test_arm_upgrade_refuses_partial_or_foreign_previous_outputs(self):
        previous = tuple(
            name
            for name in GuestRustBuildConstants.ARM_BINARIES
            if name != "nvx-time-probe"
        )
        partial = tuple(name for name in previous if name != "nvx-init")
        for case, files, recorded, architecture in (
            ("missing existing executable", partial, previous, "aarch64"),
            ("unrecorded existing executable", previous, partial, "aarch64"),
            (
                "missing probe already recorded",
                previous,
                GuestRustBuildConstants.ARM_BINARIES,
                "aarch64",
            ),
            (
                "foreign recorded executable",
                previous,
                (*previous, "nvx-mmio-write"),
                "aarch64",
            ),
            (
                "foreign output executable",
                (*previous, "nvx-mmio-write"),
                previous,
                "aarch64",
            ),
            ("foreign output file", (*previous, "user-work"), previous, "aarch64"),
            ("foreign manifest target", previous, previous, "x86_64"),
        ):
            with self.subTest(case=case), tempfile.TemporaryDirectory() as temporary:
                output = Path(temporary) / "arm"
                _write_build_output(
                    output, files, recorded=recorded, architecture=architecture
                )
                before = _contents(output)
                with (
                    _fake_guest_build() as cargo,
                    self.assertRaises(guest_binaries.ScriptError),
                ):
                    guest_binaries.build_guest_binaries(output, architecture="aarch64")
                cargo.assert_not_called()
                self.assertEqual(_contents(output), before)
                self.assertFalse(any(output.parent.glob(".arm.work-*")))

    def test_unsupported_architecture_cannot_create_output(self):
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary) / "new-parent" / "output"
            with (
                patch.object(guest_binaries.sys, "platform", "linux"),
                self.assertRaisesRegex(guest_binaries.ScriptError, "architecture"),
            ):
                guest_binaries.build_guest_binaries(output, architecture="unsupported")
            self.assertFalse(output.parent.exists())

    def test_source_identity_covers_the_guest_build_inputs_only(self):
        root = BuildConstants.REPO_ROOT
        relative = {
            path.relative_to(root).as_posix()
            for path in guest_binaries.guest_binary_source_files()
        }
        # The build constants list the inputs that Cargo's dep-info omits.
        self.assertLessEqual(
            {path.as_posix() for path in GuestRustBuildConstants.SOURCE_FILES},
            relative,
        )
        self.assertIn("rust-toolchain.toml", relative)
        self.assertIn("nvx/Cargo.toml", relative)
        self.assertIn("nvx/Cargo.lock", relative)
        self.assertIn("scripts/nvx_tools/build_constants.py", relative)
        self.assertIn("scripts/nvx_tools/guest_binaries.py", relative)
        # The guest build compiles every source file of the crate but the host
        # side, which the host and testing modules and the host binaries hold, and
        # the test modules.
        source = root / GuestRustBuildConstants.SOURCE_DIRECTORY
        guest_roots = {
            f"bin/{binary}.rs" for binary in GuestRustBuildConstants.BINARIES
        }
        compiled: set[str] = set()
        for path in source.rglob("*"):
            name = path.relative_to(source).as_posix()
            parts = path.relative_to(source).parts
            host = parts[0] in ("host", "host.rs", "testing", "testing.rs") or (
                parts[0] == "bin" and name not in guest_roots
            )
            test = "tests" in parts[:-1] or parts[-1] == "tests.rs"
            if path.is_file() and not host and not test:
                compiled.add(f"nvx/src/{name}")
        self.assertEqual(
            {path for path in relative if path.startswith("nvx/src/")}, compiled
        )
        for path in (
            "nvx/src/lib.rs",
            "nvx/src/uuid.rs",
            "nvx/src/protocol/nvxs/host.rs",
            "nvx/src/guest/exit.rs",
            "nvx/src/guest/device_io.rs",
            *(f"nvx/src/{name}" for name in sorted(guest_roots)),
        ):
            with self.subTest(compiled=path):
                self.assertIn(path, relative)
        for path in (
            "nvx/README.md",
            "nvx/tests/guest_tools.rs",
            "nvx/src/host/mod.rs",
            "nvx/src/testing/mod.rs",
            "nvx/src/bin/nvx.rs",
            "nvx/src/bin/nvx-fake-openvmm.rs",
            "nvx/src/protocol/tests.rs",
            "nvx/src/protocol/nvxs/tests/guest.rs",
            "nvx/src/guest/managed_agent/tests/loopback.rs",
        ):
            with self.subTest(omitted=path):
                self.assertTrue((root / path).is_file())
                self.assertNotIn(path, relative)
        self.assertRegex(guest_binaries.guest_binary_source_sha256(), r"^[0-9a-f]{64}$")
        self.assertEqual(
            guest_binaries.pinned_guest_rust_toolchain(),
            GuestRustBuildConstants.TOOLCHAIN,
        )

    def test_source_identity_changes_only_with_the_guest_build_inputs(self):
        # The guest image cache keys end with this identity, so a change to the
        # host side or to a test must leave it as it is, and a change to a file
        # that the guest build reads must change it.
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            inputs = (
                *(path.as_posix() for path in GuestRustBuildConstants.SOURCE_FILES),
                "nvx/src/lib.rs",
                "nvx/src/uuid.rs",
                "nvx/src/net/cidr.rs",
                "nvx/src/protocol/mod.rs",
                "nvx/src/protocol/nvxs/host.rs",
                "nvx/src/guest/managed_agent/exec.rs",
                "nvx/src/bin/nvx-time.rs",
            )
            others = (
                "nvx/README.md",
                "nvx/tests/guest_tools.rs",
                "nvx/src/host/mod.rs",
                "nvx/src/host/cli/args.rs",
                "nvx/src/testing/fake_openvmm.rs",
                "nvx/src/bin/nvx.rs",
                "nvx/src/bin/nvx-fake-openvmm.rs",
                "nvx/src/protocol/tests.rs",
                "nvx/src/protocol/nvxs/tests/host.rs",
                "nvx/src/guest/managed_agent/tests/loopback.rs",
            )
            for name in (*inputs, *others):
                path = root / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(f"{name}\n", encoding="utf-8")
            identity = guest_binaries.guest_binary_source_sha256(root)

            for name in (*others, "nvx/src/host/added.rs", "nvx/tests/added.rs"):
                with self.subTest(unchanged=name):
                    (root / name).write_text("changed\n", encoding="utf-8")
                    self.assertEqual(
                        guest_binaries.guest_binary_source_sha256(root), identity
                    )
            for name in inputs:
                with self.subTest(changed=name):
                    path = root / name
                    original = path.read_bytes()
                    path.write_text("changed\n", encoding="utf-8")
                    self.assertNotEqual(
                        guest_binaries.guest_binary_source_sha256(root), identity
                    )
                    path.write_bytes(original)
            # A new module counts unless it belongs to the host side or tests.
            for name in (
                "nvx/src/guest/added.rs",
                "nvx/src/added.rs",
                "nvx/.cargo/config.toml",
            ):
                with self.subTest(added=name):
                    path = root / name
                    path.parent.mkdir(parents=True, exist_ok=True)
                    path.write_text("added\n", encoding="utf-8")
                    self.assertNotEqual(
                        guest_binaries.guest_binary_source_sha256(root), identity
                    )
                    path.unlink()
            self.assertEqual(guest_binaries.guest_binary_source_sha256(root), identity)

    def test_toolchain_pin_must_match_the_guest_build_constants(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / "rust-toolchain.toml").write_text(
                '[toolchain]\nchannel = "9.9.9"\n',
                encoding="utf-8",
            )
            with self.assertRaisesRegex(
                guest_binaries.ScriptError,
                "Rust guest build toolchain mismatch",
            ):
                guest_binaries.pinned_guest_rust_toolchain(root)

    def test_source_inventory_preserves_the_callers_root_spelling(self):
        with tempfile.TemporaryDirectory(
            prefix=".test-guest-binary-root-",
            dir=BuildConstants.REPO_ROOT,
        ) as temporary:
            root = Path(temporary)
            relative_root = Path(os.path.relpath(root, Path.cwd()))
            crate = root / "nvx"
            source = crate / "src"
            tools = root / "scripts" / "nvx_tools"
            source.mkdir(parents=True)
            tools.mkdir(parents=True)
            for path in (
                crate / "Cargo.toml",
                crate / "Cargo.lock",
                source / "lib.rs",
                tools / "build_constants.py",
                tools / "guest_binaries.py",
                root / "rust-toolchain.toml",
            ):
                path.write_text(f"{path.name}\n", encoding="utf-8")

            inventory = guest_binaries.guest_binary_source_files(relative_root)

            self.assertTrue(all(not path.is_absolute() for path in inventory))
            self.assertEqual(
                guest_binaries.guest_binary_source_sha256(relative_root),
                guest_binaries.guest_binary_source_sha256(root),
            )

    def test_source_identity_follows_a_content_preserving_module_move(self):
        # The guest image cache keys append this identity because hashFiles
        # hashes contents only: moving a module into its own mod.rs keeps every
        # file's bytes but changes the source that guest provenance records.
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            crate = root / "nvx"
            module = crate / "src" / "guest" / "ingress"
            tools = root / "scripts" / "nvx_tools"
            module.mkdir(parents=True)
            tools.mkdir(parents=True)
            for path in (
                crate / "Cargo.toml",
                crate / "Cargo.lock",
                crate / "src" / "lib.rs",
                module / "encode.rs",
                tools / "build_constants.py",
                tools / "guest_binaries.py",
                root / "rust-toolchain.toml",
            ):
                path.write_text(f"{path.name}\n", encoding="utf-8")

            def contents() -> list[bytes]:
                return [
                    path.read_bytes()
                    for path in guest_binaries.guest_binary_source_files(root)
                ]

            original_contents = contents()
            original_identity = guest_binaries.guest_binary_source_sha256(root)
            (module / "encode").mkdir()
            (module / "encode.rs").rename(module / "encode" / "mod.rs")

            self.assertEqual(contents(), original_contents)
            self.assertNotEqual(
                guest_binaries.guest_binary_source_sha256(root), original_identity
            )

    def test_build_uses_fresh_remapped_target_and_writes_manifest(self):
        with tempfile.TemporaryDirectory(
            prefix=".test-guest-binaries-",
            dir=BuildConstants.REPO_ROOT,
        ) as temporary:
            root = Path(temporary)
            crate = root / "nvx"
            source = crate / "src"
            tools = root / "scripts" / "nvx_tools"
            source.mkdir(parents=True)
            tools.mkdir(parents=True)
            recipe_constants = tools / "build_constants.py"
            recipe_builder = tools / "guest_binaries.py"
            files = {
                crate / "Cargo.toml": '[package]\nname = "fixture"\n',
                crate / "Cargo.lock": "# lock\n",
                source / "lib.rs": "pub fn fixture() {}\n",
                recipe_constants: "PROFILE = 'guest'\n",
                recipe_builder: "def build(): pass\n",
                root / "rust-toolchain.toml": (
                    f'[toolchain]\nchannel = "{GuestRustBuildConstants.TOOLCHAIN}"\n'
                ),
            }
            for path, contents in files.items():
                path.write_text(contents, encoding="utf-8")
            output = root / "artifacts"
            stale = root / ".artifacts.work" / "stale"
            stale.parent.mkdir()
            stale.write_text("stale", encoding="utf-8")
            commands: list[list[str]] = []
            environments: list[dict[str, str]] = []

            def run_cargo(
                command: list[str | os.PathLike[str]],
                *,
                cwd: Path,
                env: dict[str, str],
            ) -> None:
                rendered = [os.fspath(part) for part in command]
                commands.append(rendered)
                environments.append(dict(env))
                self.assertEqual(cwd, crate)
                self.assertTrue(stale.exists())
                destination = (
                    Path(env["CARGO_TARGET_DIR"])
                    / GuestRustBuildConstants.TARGET
                    / GuestRustBuildConstants.PROFILE
                )
                destination.mkdir(parents=True, exist_ok=True)
                names = [
                    rendered[index + 1]
                    for index, value in enumerate(rendered)
                    if value == "--bin"
                ]
                for name in names:
                    (destination / name).write_bytes(name.encode())
                # A file that the build generates in its own target directory
                # derives from the inputs that the dep-info lists.
                generated = destination / "build" / "nvx-0" / "out" / "generated.rs"
                _write_dep_info(destination, names, (source / "lib.rs", generated))

            cargo_home = root / "cargo-home"
            with (
                patch.object(guest_binaries.sys, "platform", "linux"),
                patch.object(BuildConstants, "REPO_ROOT", root),
                patch.object(GuestRustBuildConstants, "DIRECTORY", crate),
                patch.object(
                    GuestRustBuildConstants,
                    "TOOLCHAIN_FILE",
                    root / "rust-toolchain.toml",
                ),
                patch.object(guest_binaries, "require_tool", return_value="cargo"),
                patch.object(guest_binaries, "run_checked", side_effect=run_cargo),
                patch.object(
                    guest_binaries, "check_static_executables"
                ) as check_static,
                patch.dict(
                    os.environ,
                    {
                        "CARGO_HOME": str(cargo_home),
                        "RUSTFLAGS": "host flags",
                        "CARGO_PROFILE_GUEST_OPT_LEVEL": "0",
                        "CARGO_PROFILE_GUEST_STRIP": "none",
                        "CARGO_PROFILE_RELEASE_LTO": "false",
                    },
                ),
            ):
                first_source = guest_binaries.guest_binary_source_sha256()
                recipe_constants.write_text(
                    "PROFILE = 'guest'\nLTO = True\n", encoding="utf-8"
                )
                self.assertNotEqual(
                    guest_binaries.guest_binary_source_sha256(), first_source
                )
                result = guest_binaries.build_guest_binaries(output)
                inspected = guest_binaries.inspect_guest_binaries(output)
                (source / "lib.rs").write_bytes(b"pub fn fixture() {}\r\n")
                self.assertEqual(
                    guest_binaries.guest_binary_source_sha256(),
                    result.source_sha256,
                )

            # One Cargo build produces every binary from the canonical recipe.
            self.assertEqual(len(commands), 1)
            self.assertEqual(inspected, result)
            [command] = commands
            self.assertEqual(command[:3], ["cargo", "+1.97.1", "build"])
            self.assertEqual(
                [
                    command[index + 1]
                    for index, value in enumerate(command)
                    if value == "--bin"
                ],
                list(GuestRustBuildConstants.BINARIES),
            )
            self.assertIn("--locked", command)
            self.assertIn(GuestRustBuildConstants.TARGET, command)
            self.assertIn(GuestRustBuildConstants.PROFILE, command)
            self.assertIn("--no-default-features", command)
            self.assertIn(GuestRustBuildConstants.FEATURE, command)
            self.assertNotIn("--", command)
            for environment in environments:
                self.assertEqual(environment["CARGO_INCREMENTAL"], "0")
                self.assertEqual(environment["SOURCE_DATE_EPOCH"], "0")
                self.assertNotIn("RUSTFLAGS", environment)
                self.assertFalse(
                    any(name.startswith("CARGO_PROFILE_") for name in environment)
                )
                encoded = environment["CARGO_ENCODED_RUSTFLAGS"].split("\x1f")
                self.assertIn(
                    f"--remap-path-prefix={root.resolve()}=/nvx-source", encoded
                )
                self.assertIn(
                    f"--remap-path-prefix={cargo_home.resolve()}=/cargo-home",
                    encoded,
                )
                self.assertIn("link-arg=-Wl,--build-id=none", encoded)
            self.assertEqual(
                [path.name for path in check_static.call_args.args[0]],
                list(GuestRustBuildConstants.BINARIES),
            )
            self.assertEqual(check_static.call_count, 2)
            self.assertEqual(
                set(result.binaries), set(GuestRustBuildConstants.BINARIES)
            )
            manifest = json.loads(
                (output / GuestRustBuildConstants.BUILD_MANIFEST_NAME).read_text(
                    encoding="utf-8"
                )
            )
            self.assertEqual(manifest["source_sha256"], result.source_sha256)
            self.assertEqual(manifest["binaries"], result.binaries)
            self.assertEqual(
                manifest["domain"],
                GuestRustBuildConstants.BUILD_MANIFEST_DOMAIN,
            )
            self.assertTrue(stale.exists())
            self.assertFalse(any(root.glob(".artifacts.work-*")))

    def test_build_refuses_inputs_that_the_source_identity_omits(self):
        # The guest image cache keys end with the source identity, so a file that
        # the build reads outside it could change the executables without
        # changing the keys.
        crate = BuildConstants.REPO_ROOT / "nvx"
        with tempfile.TemporaryDirectory() as outside_directory:
            outside = Path(outside_directory).resolve() / "outside.rs"
            outside.write_text("pub fn outside() {}\n", encoding="utf-8")
            for case, dependency, message in (
                (
                    "file in the checkout",
                    crate / "README.md",
                    "source identity omits.*: nvx/README.md$",
                ),
                (
                    "host module",
                    crate / "src" / "host" / "mod.rs",
                    "source identity omits.*: nvx/src/host/mod.rs$",
                ),
                (
                    "test module",
                    crate / "src" / "protocol" / "tests.rs",
                    "source identity omits.*: nvx/src/protocol/tests.rs$",
                ),
                (
                    "directory in the checkout",
                    crate / "tests" / "fixtures",
                    "source identity omits.*nvx/tests/fixtures/root-tokens.json",
                ),
                (
                    "file outside the checkout",
                    outside,
                    f"source identity omits.*: {re.escape(outside.as_posix())}$",
                ),
                (
                    "missing file",
                    crate / "src" / "missing.rs",
                    "source identity omits.*: nvx/src/missing.rs$",
                ),
                ("relative path", Path("src") / "lib.rs", "lists a relative path"),
            ):
                with (
                    self.subTest(case),
                    tempfile.TemporaryDirectory(
                        prefix=".test-guest-binary-omitted-",
                        dir=BuildConstants.REPO_ROOT,
                    ) as temporary,
                ):
                    root = Path(temporary)
                    output = root / "output"
                    with (
                        _fake_guest_build((crate / "src" / "lib.rs", dependency)),
                        self.assertRaisesRegex(guest_binaries.ScriptError, message),
                    ):
                        guest_binaries.build_guest_binaries(output)
                    self.assertFalse(output.exists())
                    self.assertFalse(any(root.glob(".output.work-*")))

    def test_build_requires_the_dep_info_of_every_executable(self):
        with tempfile.TemporaryDirectory(
            prefix=".test-guest-binary-dep-info-",
            dir=BuildConstants.REPO_ROOT,
        ) as temporary:
            output = Path(temporary) / "output"
            with _fake_guest_build() as cargo:
                built = cargo.side_effect

                def run_cargo(
                    command: list[str | os.PathLike[str]],
                    *,
                    cwd: Path,
                    env: dict[str, str],
                ) -> None:
                    built(command, cwd=cwd, env=env)
                    (
                        Path(env["CARGO_TARGET_DIR"])
                        / GuestRustBuildConstants.TARGET
                        / GuestRustBuildConstants.PROFILE
                        / "nvx-time.d"
                    ).unlink()

                cargo.side_effect = run_cargo
                with self.assertRaisesRegex(
                    guest_binaries.ScriptError,
                    "Cargo dep-info of Rust guest binary nvx-time not found",
                ):
                    guest_binaries.build_guest_binaries(output)
            self.assertFalse(output.exists())

    def test_build_refuses_an_empty_watched_directory(self):
        # Cargo reruns the build script when a file appears in a directory that
        # it watches, so an empty one could later hold an input that leaves the
        # source identity, and the guest image cache keys, as they are.
        with tempfile.TemporaryDirectory(
            prefix=".test-guest-binary-empty-",
            dir=BuildConstants.REPO_ROOT,
        ) as temporary:
            root = Path(temporary)
            for path in (
                *GuestRustBuildConstants.SOURCE_FILES,
                Path("nvx") / "src" / "lib.rs",
            ):
                (root / path).parent.mkdir(parents=True, exist_ok=True)
                (root / path).write_text(f"{path.name}\n", encoding="utf-8")
            watched = root / "nvx" / "src" / "guest" / "watched"
            watched.mkdir(parents=True)
            target = root / "target"
            outputs = (
                target
                / GuestRustBuildConstants.TARGET
                / GuestRustBuildConstants.PROFILE
            )
            outputs.mkdir(parents=True)
            _write_dep_info(
                outputs,
                list(GuestRustBuildConstants.BINARIES),
                (root / "nvx" / "src" / "lib.rs", watched),
            )
            with patch.object(BuildConstants, "REPO_ROOT", root):
                with self.assertRaisesRegex(
                    guest_binaries.ScriptError,
                    "source identity omits.*: nvx/src/guest/watched$",
                ):
                    guest_binaries._check_guest_build_inputs(target)
                # Once the directory holds a file that the identity covers, it
                # passes.
                (watched / "module.rs").write_text("pub fn f() {}\n", encoding="utf-8")
                guest_binaries._check_guest_build_inputs(target)

    def test_dep_info_lists_every_escaped_prerequisite(self):
        with tempfile.TemporaryDirectory() as temporary:
            dep_info = Path(temporary) / "nvx-exit.d"
            dep_info.write_text(
                "/out/nvx\\ exit: /repo/a\\ b.rs /repo/c.rs \\\n  /repo/d.rs\n"
                "\n"
                "# env-dep:CARGO_PKG_NAME=nvx\n"
                "/repo/c.rs:\n",
                encoding="utf-8",
            )
            self.assertEqual(
                guest_binaries._dep_info_paths(dep_info),
                ("/repo/a b.rs", "/repo/c.rs", "/repo/d.rs"),
            )
            dep_info.write_text("/out/nvx-exit /repo/a.rs\n", encoding="utf-8")
            with self.assertRaisesRegex(guest_binaries.ScriptError, "malformed"):
                guest_binaries._dep_info_paths(dep_info)

    def test_output_must_not_overlap_sources_or_their_ancestors(self):
        with tempfile.TemporaryDirectory(
            prefix=".test-guest-binary-source-",
            dir=BuildConstants.REPO_ROOT,
        ) as temporary:
            root = Path(temporary)
            crate = root / "nvx"
            source = crate / "src"
            source.mkdir(parents=True)
            sentinel = source / "uncommitted.rs"
            sentinel.write_text("preserve", encoding="utf-8")
            toolchain = root / "rust-toolchain.toml"
            toolchain.write_text('[toolchain]\nchannel = "1.97.1"\n', encoding="utf-8")
            with (
                patch.object(GuestRustBuildConstants, "DIRECTORY", crate),
                patch.object(GuestRustBuildConstants, "TOOLCHAIN_FILE", toolchain),
            ):
                for output in (root, crate, source / "output"):
                    with (
                        self.subTest(output=output),
                        self.assertRaisesRegex(
                            guest_binaries.ScriptError, "overlaps source"
                        ),
                    ):
                        guest_binaries._validate_output_path(output.resolve())
            self.assertEqual(sentinel.read_text(encoding="utf-8"), "preserve")

    def test_unrelated_existing_output_is_never_removed(self):
        with tempfile.TemporaryDirectory(
            prefix=".test-guest-binary-unrelated-",
            dir=BuildConstants.REPO_ROOT,
        ) as temporary:
            root = Path(temporary)
            crate = root / "nvx"
            crate.mkdir()
            toolchain = root / "rust-toolchain.toml"
            toolchain.write_text('[toolchain]\nchannel = "1.97.1"\n', encoding="utf-8")
            output = root / "output"
            output.mkdir()
            sentinel = output / "uncommitted.txt"
            sentinel.write_text("preserve", encoding="utf-8")
            with (
                patch.object(GuestRustBuildConstants, "DIRECTORY", crate),
                patch.object(GuestRustBuildConstants, "TOOLCHAIN_FILE", toolchain),
                self.assertRaisesRegex(
                    guest_binaries.ScriptError, "not owned by this builder"
                ),
            ):
                guest_binaries._validate_output_path(output.resolve())
            self.assertEqual(sentinel.read_text(encoding="utf-8"), "preserve")

    def test_rebuild_removes_a_retired_executable_that_the_manifest_records(self):
        # Otherwise, a build would remove an executable that it has just installed.
        self.assertTrue(
            set(GuestRustBuildConstants.RETIRED_BINARIES).isdisjoint(
                GuestRustBuildConstants.BINARIES
            )
        )
        with tempfile.TemporaryDirectory(
            prefix=".test-guest-binary-retired-",
            dir=BuildConstants.REPO_ROOT,
        ) as temporary:
            root = Path(temporary)
            output = root / "output"
            # The output of a build from before nvx-port-io retired.
            previous = (*GuestRustBuildConstants.BINARIES, "nvx-port-io")
            _write_build_output(output, previous, recorded=previous)
            with _fake_guest_build():
                result = guest_binaries.build_guest_binaries(output)
            self.assertEqual(
                {path.name for path in output.iterdir()},
                {
                    GuestRustBuildConstants.BUILD_MANIFEST_NAME,
                    *GuestRustBuildConstants.BINARIES,
                },
            )
            for binary in GuestRustBuildConstants.BINARIES:
                self.assertEqual((output / binary).read_bytes(), binary.encode())
            manifest = json.loads(
                (output / GuestRustBuildConstants.BUILD_MANIFEST_NAME).read_text(
                    encoding="utf-8"
                )
            )
            self.assertEqual(manifest["binaries"], result.binaries)
            self.assertFalse(any(root.glob(".output.work-*")))

    def test_rebuild_adds_an_executable_that_an_earlier_build_lacked(self):
        # Otherwise, an output could lack an executable that no build installs.
        self.assertTrue(
            set(GuestRustBuildConstants.ADDED_BINARIES).issubset(
                GuestRustBuildConstants.BINARIES
            )
        )
        earlier = tuple(
            binary
            for binary in GuestRustBuildConstants.BINARIES
            if binary not in GuestRustBuildConstants.ADDED_BINARIES
        )
        latest = GuestRustBuildConstants.ADDED_BINARIES[-1:]
        # nvx-init arrived alone, so the immediate predecessor lacks only it.
        self.assertEqual(latest, ("nvx-init",))
        predecessor = tuple(
            binary
            for binary in GuestRustBuildConstants.BINARIES
            if binary not in latest
        )
        # The time tools arrived together before it, so the build before them lacks all three.
        time_tools = ("nvx-time", "nvx-time-probe")
        self.assertEqual(GuestRustBuildConstants.ADDED_BINARIES[-3:-1], time_tools)
        before_time_tools = tuple(
            binary for binary in predecessor if binary not in time_tools
        )
        for case, previous in (
            ("build without the added executables", earlier),
            ("build without the latest added executable", predecessor),
            ("build without the time tools", before_time_tools),
            ("build from before nvx-port-io retired", (*earlier, "nvx-port-io")),
        ):
            with (
                self.subTest(case),
                tempfile.TemporaryDirectory(
                    prefix=".test-guest-binary-added-",
                    dir=BuildConstants.REPO_ROOT,
                ) as temporary,
            ):
                root = Path(temporary)
                output = root / "output"
                _write_build_output(output, previous, recorded=previous)
                with _fake_guest_build():
                    result = guest_binaries.build_guest_binaries(output)
                self.assertEqual(
                    {path.name for path in output.iterdir()},
                    {
                        GuestRustBuildConstants.BUILD_MANIFEST_NAME,
                        *GuestRustBuildConstants.BINARIES,
                    },
                )
                for binary in GuestRustBuildConstants.BINARIES:
                    self.assertEqual((output / binary).read_bytes(), binary.encode())
                manifest = json.loads(
                    (output / GuestRustBuildConstants.BUILD_MANIFEST_NAME).read_text(
                        encoding="utf-8"
                    )
                )
                self.assertEqual(manifest["binaries"], result.binaries)
                self.assertFalse(any(root.glob(".output.work-*")))

    def test_rebuild_refuses_unrecorded_or_unrelated_files(self):
        current = GuestRustBuildConstants.BINARIES
        previous = (*current, "nvx-port-io")
        unrelated = (*previous, "uncommitted.txt")
        earlier = tuple(
            binary
            for binary in current
            if binary not in GuestRustBuildConstants.ADDED_BINARIES
        )
        for case, binaries, recorded in (
            ("unrecorded retired executable", previous, current),
            ("recorded unrelated file", unrelated, unrelated),
            ("recorded missing added executable", earlier, current),
        ):
            with (
                self.subTest(case),
                tempfile.TemporaryDirectory(
                    prefix=".test-guest-binary-unrecorded-",
                    dir=BuildConstants.REPO_ROOT,
                ) as temporary,
            ):
                output = Path(temporary) / "output"
                _write_build_output(output, binaries, recorded=recorded)
                before = _contents(output)
                with (
                    _fake_guest_build() as cargo,
                    self.assertRaisesRegex(
                        guest_binaries.ScriptError, "not owned by this builder"
                    ),
                ):
                    guest_binaries.build_guest_binaries(output)
                cargo.assert_not_called()
                self.assertEqual(_contents(output), before)

    def test_inspection_refuses_an_earlier_build(self):
        # A build upgrades these outputs in place, but none is a current build.
        earlier = tuple(
            binary
            for binary in GuestRustBuildConstants.BINARIES
            if binary not in GuestRustBuildConstants.ADDED_BINARIES
        )
        retired = (*GuestRustBuildConstants.BINARIES, "nvx-port-io")
        for case, binaries in (
            ("build without the added executables", earlier),
            ("build from before nvx-port-io retired", retired),
        ):
            with (
                self.subTest(case),
                tempfile.TemporaryDirectory(
                    prefix=".test-guest-binary-inspect-",
                    dir=BuildConstants.REPO_ROOT,
                ) as temporary,
            ):
                output = Path(temporary) / "output"
                _write_build_output(output, binaries, recorded=binaries)
                before = _contents(output)
                with (
                    _fake_guest_build(),
                    self.assertRaisesRegex(
                        guest_binaries.ScriptError, "not a current build"
                    ),
                ):
                    guest_binaries.inspect_guest_binaries(output)
                self.assertEqual(_contents(output), before)

    def test_initialization_failure_removes_allocated_work_directory(self):
        with tempfile.TemporaryDirectory(
            prefix=".test-guest-binary-initialization-",
            dir=BuildConstants.REPO_ROOT,
        ) as temporary:
            root = Path(temporary)
            output = root / "output"
            with (
                patch.object(guest_binaries.sys, "platform", "linux"),
                patch.object(
                    guest_binaries,
                    "guest_binary_source_sha256",
                    side_effect=guest_binaries.ScriptError("source failure"),
                ),
                self.assertRaisesRegex(guest_binaries.ScriptError, "source failure"),
            ):
                guest_binaries.build_guest_binaries(output)
            self.assertFalse(any(root.glob(".output.work-*")))

    def test_test_command_uses_the_pinned_musl_configuration(self):
        with tempfile.TemporaryDirectory(
            prefix=".test-guest-binary-run-",
            dir=BuildConstants.REPO_ROOT,
        ) as temporary:
            directory = Path(temporary)
            for binary in GuestRustBuildConstants.BINARIES:
                (directory / binary).write_bytes(b"binary")
            (directory / GuestRustBuildConstants.BUILD_MANIFEST_NAME).write_text(
                "{}\n", encoding="utf-8"
            )
            with (
                patch.object(guest_binaries.sys, "platform", "linux"),
                patch.object(guest_binaries, "require_tool", return_value="cargo"),
                patch.object(guest_binaries, "run_checked") as run,
            ):
                guest_binaries.test_guest_binaries(directory)
            raw_command = cast(list[str | os.PathLike[str]], run.call_args.args[0])
            command = [os.fspath(part) for part in raw_command]
            self.assertEqual(command[:3], ["cargo", "+1.97.1", "test"])
            self.assertIn("--locked", command)
            self.assertIn(GuestRustBuildConstants.TARGET, command)
            self.assertIn("--no-default-features", command)
            self.assertIn(GuestRustBuildConstants.FEATURE, command)
            self.assertEqual(
                run.call_args.kwargs["env"]["NVX_GUEST_BINARIES"],
                str(directory.resolve()),
            )


def _tool(name: str) -> str:
    """Stand for require_tool by returning the bare tool name."""
    return name


class GuestBinaryCheckTests(unittest.TestCase):
    def _run_check(
        self, toolchain: str | None = None
    ) -> list[tuple[list[str], Path, dict[str, str]]]:
        """Run the check with an inherited binaries directory, without Cargo."""
        with (
            patch.object(guest_binaries.sys, "platform", "linux"),
            patch.object(guest_binaries, "require_tool", side_effect=_tool),
            patch.object(guest_binaries, "run_checked") as run,
            patch.dict(
                os.environ,
                {GuestRustBuildConstants.BINARIES_VARIABLE: "/elsewhere"},
            ),
        ):
            guest_binaries.check_guest_binaries(toolchain)
        calls: list[tuple[list[str], Path, dict[str, str]]] = []
        for call in run.call_args_list:
            command = cast(list[str | os.PathLike[str]], call.args[0])
            calls.append(
                (
                    [os.fspath(part) for part in command],
                    cast(Path, call.kwargs["cwd"]),
                    cast(dict[str, str], call.kwargs["env"]),
                )
            )
        return calls

    def test_check_lints_and_tests_the_guest_feature_for_musl(self):
        calls = self._run_check()
        toolchain = GuestRustBuildConstants.TOOLCHAIN
        target = GuestRustBuildConstants.TARGET
        cargo = ["cargo", f"+{toolchain}"]
        guest = [
            "--locked",
            "--target",
            target,
            "--no-default-features",
            "--features",
            "guest",
        ]
        self.assertEqual(
            [command for command, _, _ in calls],
            [
                ["rustup", "target", "add", "--toolchain", toolchain, target],
                [*cargo, "clippy", *guest, "--all-targets", "--", "-D", "warnings"],
                [*cargo, "test", *guest],
            ],
        )
        for _, cwd, environment in calls:
            self.assertEqual(cwd, GuestRustBuildConstants.DIRECTORY)
            # The integration tests run the binaries built from the checkout.
            self.assertNotIn(GuestRustBuildConstants.BINARIES_VARIABLE, environment)

    def test_check_uses_the_selected_toolchain_or_the_pin(self):
        pin = GuestRustBuildConstants.TOOLCHAIN
        for requested, expected in ((None, pin), ("", pin), ("1.96.0", "1.96.0")):
            with self.subTest(requested=requested):
                commands = [command for command, _, _ in self._run_check(requested)]
                self.assertEqual(commands[0][3:5], ["--toolchain", expected])
                self.assertEqual(
                    {tuple(command[:2]) for command in commands[1:]},
                    {("cargo", f"+{expected}")},
                )

    def test_check_runs_only_on_linux(self):
        with (
            patch.object(guest_binaries.sys, "platform", "win32"),
            patch.object(guest_binaries, "run_checked") as run,
            self.assertRaisesRegex(guest_binaries.ScriptError, "only on Linux"),
        ):
            guest_binaries.check_guest_binaries()
        run.assert_not_called()


class GuestBinaryCliTests(unittest.TestCase):
    def test_explicit_jobs_reach_native_and_docker_kernel_producers(self):
        for debug in (False, True):
            argv = ["build-kernel", "--jobs", "1"]
            if debug:
                argv.append("--debug")
            args = nvx.parse_args(argv)
            with patch.object(nvx, "build_kernel") as kernel:
                args.handler(args)
            self.assertEqual(kernel.call_args.args[0].jobs, 1)
            self.assertEqual(kernel.call_args.args[0].debug, debug)
        default = nvx._build_config(nvx.parse_args(["build-guest"]))
        self.assertIsNone(default.kernel.jobs)
        self.assertIsNone(default.docker.kernel_jobs)
        config = nvx._build_config(nvx.parse_args(["build-guest", "--jobs", "1"]))
        self.assertEqual(config.kernel.jobs, 1)
        command = build.docker_build_command(
            config.docker, build.DockerBuildConstants.LINUX_SOURCE_TARGET
        )
        self.assertIn("NVX_KERNEL_JOBS=1", command)
        for invalid in ("0", "-1", "many"):
            with self.subTest(invalid=invalid):
                with (
                    contextlib.redirect_stderr(io.StringIO()),
                    self.assertRaises(SystemExit),
                ):
                    nvx.parse_args(["build-kernel", "--jobs", invalid])

    def test_check_command_passes_the_selected_toolchain(self):
        for argv, toolchain in (
            (["check-guest-binaries"], None),
            (["check-guest-binaries", "--toolchain", "1.96.0"], "1.96.0"),
        ):
            with self.subTest(argv=argv):
                args = nvx.parse_args(argv)
                with patch.object(nvx, "check_guest_binaries") as check:
                    args.handler(args)
                check.assert_called_once_with(toolchain, architecture="x86_64")

    def test_build_command_reports_digests(self):
        args = nvx.parse_args(
            ["build-guest-binaries", "--output", "build/guest-binaries"]
        )
        result = guest_binaries.GuestBinaryBuildResult(
            source_sha256="a" * 64,
            binaries={"nvx-exit": "b" * 64},
        )
        stdout = io.StringIO()
        with (
            patch.object(nvx, "build_guest_binaries", return_value=result) as build,
            contextlib.redirect_stdout(stdout),
        ):
            args.handler(args)
        build.assert_called_once_with(
            Path("build/guest-binaries"), architecture="x86_64"
        )
        self.assertEqual(
            json.loads(stdout.getvalue()),
            {
                "source_sha256": result.source_sha256,
                "binaries": result.binaries,
            },
        )

    def test_test_command_uses_the_selected_directory(self):
        args = nvx.parse_args(
            ["test-guest-binaries", "--binaries", "build/guest-binaries"]
        )
        with patch.object(nvx, "test_guest_binaries") as test:
            args.handler(args)
        test.assert_called_once_with(
            Path("build/guest-binaries"), architecture="x86_64"
        )

    def test_arm_architecture_reaches_each_guest_binary_command(self):
        cases: tuple[tuple[str, list[str], str, Path | None], ...] = (
            ("check-guest-binaries", [], "check_guest_binaries", None),
            (
                "build-guest-binaries",
                ["--output", "build/arm"],
                "build_guest_binaries",
                Path("build/arm"),
            ),
            (
                "test-guest-binaries",
                ["--binaries", "build/arm"],
                "test_guest_binaries",
                Path("build/arm"),
            ),
        )
        for command, options, function, argument in cases:
            with self.subTest(command=command):
                args = nvx.parse_args([command, "--architecture", "aarch64", *options])
                with (
                    patch.object(
                        nvx,
                        function,
                        return_value=guest_binaries.GuestBinaryBuildResult(
                            "a" * 64, {}, architecture="aarch64"
                        ),
                    ) as called,
                    contextlib.redirect_stdout(io.StringIO()),
                ):
                    args.handler(args)
                called.assert_called_once_with(argument, architecture="aarch64")

    def test_source_identity_command_prints_the_recorded_source_digest(self):
        # The guest image cache keys end with this output, so it must be the
        # digest that a build records as the binaries' source.
        for argv, root in (
            (["guest-binary-source-identity"], BuildConstants.REPO_ROOT),
            (
                ["guest-binary-source-identity", "--root", "checkout"],
                Path("checkout"),
            ),
        ):
            with self.subTest(argv=argv):
                args = nvx.parse_args(argv)
                stdout = io.StringIO()
                with (
                    patch.object(
                        nvx, "guest_binary_source_sha256", return_value="c" * 64
                    ) as identity,
                    contextlib.redirect_stdout(stdout),
                ):
                    args.handler(args)
                identity.assert_called_once_with(root)
                self.assertEqual(stdout.getvalue(), "c" * 64 + "\n")


if __name__ == "__main__":
    unittest.main()

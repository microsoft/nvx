"""Check that a non-root workload can chmod its own output on a Windows share."""

import subprocess
import tempfile
from pathlib import Path

from . import nvx_cli
from .managed_exec_tests import load_workload_artifacts


def check_windows_share_chmod() -> None:
    artifacts = load_workload_artifacts()
    with tempfile.TemporaryDirectory(prefix="nvx-share-chmod-") as share:
        command = nvx_cli.command_line(
            (
                "sandbox",
                "run",
                "--hypervisor",
                "whp",
                "--layer",
                f"distro,{artifacts.distro},{artifacts.layer_uuid}",
                "--upper",
                "ram",
                "--mount",
                f"/work,{share},rw",
                "--entrypoint",
                "/bin/sh",
                "--arg=-c",
                '--arg=test "$(id -u)" = 65534 && '
                "echo from-guest > /work/output && chmod 0644 /work/output",
            )
        )
        subprocess.run(command, check=True, timeout=120)
        if (Path(share) / "output").read_bytes() != b"from-guest\n":
            raise AssertionError("the file the workload created did not reach the host")


if __name__ == "__main__":
    check_windows_share_chmod()

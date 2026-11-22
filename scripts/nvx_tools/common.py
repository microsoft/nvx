"""Shared process and configuration helpers for nvx scripts."""

from __future__ import annotations

import argparse
import hashlib
import os
import platform
import re
import shutil
import stat
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from http.client import HTTPMessage
from pathlib import Path, PurePosixPath
from typing import IO, TypedDict, cast

from .build_constants import (
    BuildConstants,
    OpenVMMBuildConstants,
)


class ScriptError(RuntimeError):
    """Raised for an actionable command-line workflow failure."""


def is_link_or_junction(path: Path) -> bool:
    """Return whether ``path`` is a symbolic link or, on Windows, a junction.

    ``Path.is_symlink()`` misses junctions, which redirect a path the same way.
    """
    try:
        metadata = path.lstat()
    except (FileNotFoundError, NotADirectoryError):
        return False
    if stat.S_ISLNK(metadata.st_mode):
        return True
    if sys.platform == "win32":
        return metadata.st_reparse_tag == stat.IO_REPARSE_TAG_MOUNT_POINT
    return False


def strict_json_object(pairs: list[tuple[str, object]]) -> dict[str, object]:
    result: dict[str, object] = {}
    for key, value in pairs:
        if key in result:
            raise ScriptError(f"duplicate JSON property: {key}")
        result[key] = value
    return result


def require_object(value: object, context: str) -> dict[str, object]:
    """Require a JSON object with string keys."""
    if not isinstance(value, dict):
        raise ScriptError(f"{context} is not a JSON object")
    result: dict[str, object] = {}
    for key, item in cast(dict[object, object], value).items():
        if not isinstance(key, str):
            raise ScriptError(f"{context} has non-string JSON keys")
        result[key] = item
    return result


def require_array(value: object, context: str) -> list[object]:
    """Require a JSON array."""
    if not isinstance(value, list):
        raise ScriptError(f"{context} is not a JSON array")
    return cast(list[object], value)


def require_repository(value: str) -> str:
    """Require an ASCII GitHub repository name in owner/repo form."""
    if not re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", value):
        raise ScriptError("Repository must have the form owner/repo")
    return value


def positive_int(value: str, *, message: str = "must be greater than zero") -> int:
    parsed = int(value)
    if parsed <= 0:
        raise argparse.ArgumentTypeError(message)
    return parsed


def remaining_timeout(deadline: float) -> float:
    return max(0.0, deadline - time.monotonic())


def bytes_to_mib(value: int | float) -> float:
    return value / (1024 * 1024)


class ArchitectureKwargs(TypedDict, total=False):
    architecture: str


def architecture_kwargs(architecture: str) -> ArchitectureKwargs:
    """Forward explicit ARM context while preserving legacy x86 call shapes."""
    if architecture not in ("x86_64", "aarch64"):
        raise ScriptError(f"unsupported guest architecture: {architecture}")
    return {} if architecture == "x86_64" else {"architecture": architecture}


def artifact_path(name: str, *, architecture: str = "x86_64") -> Path:
    if architecture not in ("x86_64", "aarch64"):
        raise ScriptError(f"unsupported artifact architecture: {architecture}")
    directory = BuildConstants.BUILD_DIR
    if architecture == "aarch64":
        directory /= architecture
    return directory / name


def path_exists(path: Path) -> bool:
    return os.path.lexists(path)


def cache_root() -> Path:
    configured = os.environ.get(BuildConstants.CACHE_ENVIRONMENT_VARIABLE)
    return (
        Path(configured).expanduser().resolve()
        if configured
        else (BuildConstants.REPO_ROOT / BuildConstants.CACHE_DIRECTORY_NAME).resolve()
    )


def openvmm_binary_path() -> Path:
    executable = (
        OpenVMMBuildConstants.WINDOWS_BINARY_NAME
        if os.name == "nt"
        else OpenVMMBuildConstants.BINARY_NAME
    )
    return (
        OpenVMMBuildConstants.DIRECTORY
        / OpenVMMBuildConstants.TARGET_DIRECTORY_NAME
        / OpenVMMBuildConstants.BUILD_PROFILE
        / executable
    )


@dataclass(frozen=True)
class CommandResult:
    args: tuple[str, ...]
    returncode: int
    stdout: bytes
    stderr: bytes

    @property
    def text(self) -> str:
        stderr = self.stderr.decode("utf-8", errors="replace")
        stdout = self.stdout.decode("utf-8", errors="replace")
        return f"{stderr}\n{stdout}"


@dataclass(frozen=True)
class VerifiedChecksumInventory:
    files: tuple[tuple[str, str], ...]
    checksum_sha256: str


def diagnostic_tail(text: str, lines: int = 20) -> str:
    return "\n".join(text.splitlines()[-lines:])


def require_success(result: CommandResult, label: str) -> None:
    if result.returncode == 0:
        return
    diagnostic = diagnostic_tail(result.text)
    suffix = f"\n{diagnostic}" if diagnostic else ""
    raise ScriptError(f"{label} exited {result.returncode}{suffix}")


def _command_start_error(command: Sequence[str], error: OSError) -> ScriptError:
    return ScriptError(f"failed to run command {' '.join(command)}: {error}")


def run_capture(
    args: Sequence[str | os.PathLike[str]],
    *,
    cwd: Path | None = None,
    env: Mapping[str, str] | None = None,
) -> CommandResult:
    command = tuple(os.fspath(arg) for arg in args)
    try:
        result = subprocess.run(
            command,
            cwd=cwd,
            env=env,
            capture_output=True,
        )
    except OSError as error:
        raise _command_start_error(command, error) from error
    return CommandResult(command, result.returncode, result.stdout, result.stderr)


def github_token(
    environment: Mapping[str, str] = os.environ, *, use_gh_login: bool = False
) -> str | None:
    """Read an explicit token, optionally falling back to the local gh login."""
    token = environment.get("GH_TOKEN") or environment.get("GITHUB_TOKEN")
    if token:
        return token
    if not use_gh_login:
        return None
    result = run_capture(["gh", "auth", "token"], env=environment)
    if result.returncode:
        raise ScriptError(
            "GitHub authentication required: run gh auth login or set GH_TOKEN"
        )
    token = result.stdout.decode("utf-8").strip()
    if not token:
        raise ScriptError(
            "GitHub authentication required: run gh auth login or set GH_TOKEN"
        )
    return token


def git_output(*arguments: str) -> str:
    completed = subprocess.run(
        ["git", "-C", str(BuildConstants.REPO_ROOT), *arguments],
        check=True,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="strict",
        timeout=30.0,
    )
    return completed.stdout.strip()


def repository_metadata() -> dict[str, object]:
    def status(*prefix: str) -> list[str]:
        return git_output(
            *prefix, "status", "--porcelain", "--untracked-files=normal"
        ).splitlines()

    directory = str(OpenVMMBuildConstants.DIRECTORY)
    nvx_status = status()
    openvmm_status = status("-C", directory)
    return {
        "nvx_commit": git_output("rev-parse", "HEAD"),
        "nvx_dirty": bool(nvx_status),
        "nvx_status": nvx_status,
        "openvmm_commit": git_output("-C", directory, "rev-parse", "HEAD"),
        "openvmm_dirty": bool(openvmm_status),
        "openvmm_status": openvmm_status,
        "os": platform.system(),
        "os_release": platform.release(),
        "machine": platform.machine(),
        "python": platform.python_version(),
    }


# The GitHub Actions variables that identify the job that wrote a duration
# report, under the names that the report gives them.
GITHUB_VARIABLES = (
    ("repository", "GITHUB_REPOSITORY"),
    ("workflow", "GITHUB_WORKFLOW"),
    ("run_id", "GITHUB_RUN_ID"),
    ("run_attempt", "GITHUB_RUN_ATTEMPT"),
    ("job", "GITHUB_JOB"),
    ("event_name", "GITHUB_EVENT_NAME"),
    ("ref", "GITHUB_REF"),
    ("sha", "GITHUB_SHA"),
    ("runner_name", "RUNNER_NAME"),
    ("runner_os", "RUNNER_OS"),
)


def github_job(environment: Mapping[str, str]) -> dict[str, str | None] | None:
    """Return the GitHub Actions job that an environment describes, or None
    outside GitHub Actions."""
    if environment.get("GITHUB_ACTIONS") != "true":
        return None
    return {name: environment.get(variable) for name, variable in GITHUB_VARIABLES}


def workflow_path(workflow_ref: str, repository: str) -> str:
    """Return the path of the workflow that `workflow_ref`, the
    GITHUB_WORKFLOW_REF of a run of `repository`, names."""
    reference, separator, _ = workflow_ref.partition("@")
    path = reference.removeprefix(f"{repository}/")
    if (
        not separator
        or path == reference
        or PurePosixPath(path).parent != PurePosixPath(".github/workflows")
    ):
        raise ScriptError(f"{workflow_ref!r} names no workflow of {repository}")
    return path


def openvmm_git_state(directory: Path) -> tuple[str, bool]:
    head = run_capture(["git", "-C", directory, "rev-parse", "HEAD"])
    require_success(head, "OpenVMM revision query")
    gitlink = run_capture(
        ["git", "-C", BuildConstants.REPO_ROOT, "rev-parse", ":openvmm"]
    )
    require_success(gitlink, "OpenVMM gitlink query")
    status = run_capture(["git", "-C", directory, "status", "--porcelain"])
    require_success(status, "OpenVMM status query")
    revision = head.stdout.decode("ascii").strip()
    expected_revision = gitlink.stdout.decode("ascii").strip()
    if revision != expected_revision:
        raise ScriptError(
            f"OpenVMM submodule is at {revision}, expected {expected_revision}"
        )
    return revision, not status.stdout.strip()


def require_file(path: Path, description: str) -> Path:
    if not path.is_file():
        raise ScriptError(f"{description} not found: {path}")
    return path


def require_tool(name: str, message: str | None = None) -> str:
    executable = shutil.which(name)
    if executable is None:
        raise ScriptError(message or f"{name} was not found on PATH")
    return executable


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as source:
        while chunk := source.read(1024 * 1024):
            digest.update(chunk)
    return digest.hexdigest()


def _checksummed_tree_files(directory: Path) -> list[Path]:
    files: list[Path] = []
    for path in directory.rglob("*"):
        file_stat = path.lstat()
        relative = path.relative_to(directory).as_posix()
        if stat.S_ISLNK(file_stat.st_mode):
            raise ScriptError(f"symlink is not allowed in checksummed tree: {relative}")
        if stat.S_ISDIR(file_stat.st_mode):
            continue
        if not stat.S_ISREG(file_stat.st_mode):
            raise ScriptError(
                f"special file is not allowed in checksummed tree: {relative}"
            )
        if relative != "SHA256SUMS":
            files.append(path)
    return files


def normalized_sha256_file(path: Path) -> str:
    contents = path.read_bytes().replace(b"\r\n", b"\n")
    if b"\r" in contents:
        raise ScriptError(f"{path} contains unsupported carriage returns")
    return hashlib.sha256(contents).hexdigest()


def write_sha256_sums(directory: Path) -> None:
    lines = [
        f"{sha256_file(path)}  {path.relative_to(directory).as_posix()}"
        for path in sorted(_checksummed_tree_files(directory))
    ]
    (directory / "SHA256SUMS").write_text(
        "\n".join(lines) + "\n",
        encoding="ascii",
        newline="\n",
    )


def verify_sha256_sums(directory: Path) -> VerifiedChecksumInventory:
    checksum_file = require_file(directory / "SHA256SUMS", "source checksums")
    if checksum_file.is_symlink() or not stat.S_ISREG(checksum_file.stat().st_mode):
        raise ScriptError(f"source checksums must be a regular file: {checksum_file}")
    checksum_bytes = checksum_file.read_bytes()
    checksum_sha256 = hashlib.sha256(checksum_bytes).hexdigest()
    try:
        checksum_text = checksum_bytes.decode("ascii")
    except UnicodeDecodeError as error:
        raise ScriptError(
            f"source checksums must contain only ASCII text: {checksum_file}"
        ) from error

    packaged_files = {
        path.relative_to(directory).as_posix()
        for path in _checksummed_tree_files(directory)
    }

    listed_files: dict[str, str] = {}
    for line in checksum_text.splitlines():
        expected, separator, relative = line.partition("  ")
        path = PurePosixPath(relative)
        if (
            not separator
            or re.fullmatch(r"[0-9a-f]{64}", expected) is None
            or not relative
            or "\\" in relative
            or path.is_absolute()
            or "." in path.parts
            or ".." in path.parts
            or path.as_posix() != relative
            or (path.parts and path.parts[0].endswith(":"))
            or relative == "SHA256SUMS"
        ):
            raise ScriptError(f"malformed checksum line in {checksum_file}: {line}")
        if relative in listed_files:
            raise ScriptError(f"duplicate checksum path in {checksum_file}: {relative}")
        listed_files[relative] = expected
        packaged_path = directory.joinpath(*path.parts)
        if relative not in packaged_files:
            raise ScriptError(f"invalid checksum path in {checksum_file}: {relative}")
        actual = sha256_file(packaged_path)
        if actual != expected:
            raise ScriptError(
                f"source checksum mismatch for {relative}: {actual}, "
                f"expected {expected}"
            )
    unlisted = sorted(packaged_files - listed_files.keys())
    if unlisted:
        raise ScriptError(f"unlisted file in checksummed tree: {unlisted[0]}")
    return VerifiedChecksumInventory(
        files=tuple(sorted(listed_files.items())),
        checksum_sha256=checksum_sha256,
    )


def run_checked(
    args: Sequence[str | os.PathLike[str]],
    *,
    cwd: Path | None = None,
    env: Mapping[str, str] | None = None,
    input_bytes: bytes | None = None,
) -> None:
    command = tuple(os.fspath(arg) for arg in args)
    try:
        subprocess.run(
            command,
            cwd=cwd,
            env=env,
            input=input_bytes,
            check=True,
        )
    except subprocess.CalledProcessError as error:
        raise ScriptError(
            f"command failed with exit {error.returncode}: {' '.join(command)}"
        ) from error
    except OSError as error:
        raise _command_start_error(command, error) from error


class _CrossOriginRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Drops credentials when a download leaves its origin."""

    def redirect_request(
        self,
        req: urllib.request.Request,
        fp: IO[bytes],
        code: int,
        msg: str,
        headers: HTTPMessage,
        newurl: str,
    ) -> urllib.request.Request | None:
        redirected = super().redirect_request(req, fp, code, msg, headers, newurl)
        if redirected is None:
            return None
        source_url = urllib.parse.urlsplit(req.full_url)
        redirect_url = urllib.parse.urlsplit(newurl)
        if (
            source_url.scheme.lower() != redirect_url.scheme.lower()
            or source_url.netloc.lower() != redirect_url.netloc.lower()
        ):
            redirected.remove_header("Authorization")
        return redirected


def credential_safe_opener() -> urllib.request.OpenerDirector:
    """Builds an opener that never forwards credentials across origins."""

    return urllib.request.build_opener(_CrossOriginRedirectHandler)


DOWNLOAD_RETRY_SECONDS = 5.0
DOWNLOAD_RETRY_AFTER_LIMIT_SECONDS = 60.0
# archive.ubuntu.com answers 403 to urllib's default User-Agent.
DOWNLOAD_USER_AGENT = "nvx-download"


def _download_retry_delay(error: OSError, attempt: int) -> float:
    """Return how long to wait after a failed request before the next one:
    twice as long after each failure, or as long as a rate limit's
    Retry-After asks, up to a minute."""
    delay = DOWNLOAD_RETRY_SECONDS * 2 ** (attempt - 1)
    if isinstance(error, urllib.error.HTTPError):
        retry_after = (error.headers.get("Retry-After") or "").strip()
        if retry_after.isdigit():
            delay = max(
                delay, min(float(retry_after), DOWNLOAD_RETRY_AFTER_LIMIT_SECONDS)
            )
    return delay


def download(
    url: str,
    destination: Path,
    attempts: int = 3,
    *,
    expected_sha256: str | None = None,
    headers: Mapping[str, str] | None = None,
    opener: urllib.request.OpenerDirector | None = None,
    sleep: Callable[[float], None] = time.sleep,
) -> None:
    if attempts < 1:
        raise ScriptError("download attempts must be positive")
    destination.parent.mkdir(parents=True, exist_ok=True)
    temporary = destination.with_name(f"{destination.name}.part")
    for attempt in range(1, attempts + 1):
        try:
            digest = hashlib.sha256()
            request = urllib.request.Request(
                url, headers={"User-Agent": DOWNLOAD_USER_AGENT, **(headers or {})}
            )
            response_context = (
                opener.open(request)
                if opener is not None
                else urllib.request.urlopen(request)
            )
            with (
                response_context as response,
                temporary.open("wb") as output,
            ):
                while chunk := response.read(1024 * 1024):
                    output.write(chunk)
                    digest.update(chunk)
            actual_sha256 = digest.hexdigest()
            if expected_sha256 is not None and actual_sha256 != expected_sha256:
                temporary.unlink(missing_ok=True)
                error = (
                    f"{destination.name} SHA-256 is {actual_sha256}, "
                    f"expected {expected_sha256}"
                )
                if attempt == attempts:
                    raise ScriptError(error)
                print(f">> download failed ({attempt}/{attempts}); retrying: {error}")
                continue
            temporary.replace(destination)
            return
        except (OSError, urllib.error.URLError) as error:
            temporary.unlink(missing_ok=True)
            if attempt == attempts:
                raise ScriptError(f"failed to download {url}: {error}") from error
            delay = _download_retry_delay(error, attempt)
            print(
                f">> download failed ({attempt}/{attempts}); "
                f"retrying in {delay:g}s: {error}"
            )
            sleep(delay)


def download_verified(url: str, destination: Path, expected_sha256: str) -> None:
    if destination.is_file():
        actual_sha256 = sha256_file(destination)
        if actual_sha256 == expected_sha256:
            return
        print(
            f">> discarding {destination.name}: SHA-256 is {actual_sha256}, "
            f"expected {expected_sha256}"
        )
        destination.unlink()
    print(f">> downloading {destination.name}")
    download(url, destination, expected_sha256=expected_sha256)


def format_size(size: int) -> str:
    units = ("B", "KiB", "MiB", "GiB")
    value = float(size)
    for unit in units:
        if value < 1024 or unit == units[-1]:
            return f"{value:.1f} {unit}" if unit != "B" else f"{size} B"
        value /= 1024
    raise AssertionError("unreachable")

//! `nvx artifacts`: the paths of the NVX artifacts, as JSON, and the artifact root that every
//! command uses.
//!
//! The root is the directory that `--root` names, in the layout that its built artifacts reveal,
//! as [`ArtifactDir::from_dir`] tells a release from a repository checkout. Without `--root`, it
//! is the release whose `bin/` holds the executable, or the repository checkout whose
//! `nvx/target/` holds it, each with its `SOURCE-MANIFEST.json`. On Windows, whose paths ignore
//! case, those directory names match in any case. When the path through which the executable
//! started lies in neither, as that of a link to it on `PATH` may, the root is that of the
//! executable to which the path's links lead. The `NVX_OPENVMM` environment variable names an
//! OpenVMM executable to run instead of the root's, such as a test double.
//!
//! A root or an `NVX_OPENVMM` that cannot be made absolute, such as an empty `--root`, fails as
//! unavailable, naming the path as Rust's debug formatting quotes it and why, as in
//! `cannot resolve "": cannot make an empty path absolute`.

use std::path::{Path, PathBuf};

use super::args::{Parser, Syntax};
use super::json::pretty_serde;
use super::sandbox::error_with_cause;
use super::{Exit, Result, output};
use crate::ErrorCode;
use crate::host::artifacts::{ArtifactDir, ArtifactPaths, MANIFEST_NAME, absolute};
use crate::host::paths::{self, is_named};

/// The environment variable that names the OpenVMM executable to run instead of the root's.
pub(super) const OPENVMM_VARIABLE: &str = "NVX_OPENVMM";

/// The usage and help of the parser.
pub(super) const SYNTAX: Syntax = Syntax {
    command: "artifacts",
    arguments: "[-h]",
    help: "\
Print the paths of the NVX artifacts as a JSON object: the layout and root of
the artifact directory, the OpenVMM executable, the guest kernel, and for each
guest, its name and distribution, its initramfs and package manifest, and its
distro layer and manifest, or null.

options:
  -h, --help  show this help message and exit",
};

/// Parses the arguments of `artifacts`, and returns those that it does not recognize.
pub(super) fn parse(arguments: &[String]) -> Result<Vec<String>> {
    Parser::new(&[], &[])
        .parse(arguments, &mut |_: &'static str, _: Option<&str>| Ok(()))
        .map_err(|stop| Exit::from_stop(stop, &SYNTAX))
}

/// Prints the paths of the artifacts of the root.
pub(super) fn run(root: Option<&str>) -> Result {
    let located = locate(root)?;
    let mut paths: ArtifactPaths = located.dir.paths();
    paths.openvmm = located.openvmm;
    let text = pretty_serde(&paths, "artifact paths")?;
    output::print_stdout(&text).map_err(Exit::from_os_error)
}

/// The artifacts that a command runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Located {
    /// The artifact directory.
    pub(super) dir: ArtifactDir,
    /// The OpenVMM executable: [`OPENVMM_VARIABLE`] if set, or the directory's.
    pub(super) openvmm: PathBuf,
}

/// Returns the artifacts of `--root`, or of the directory that holds the executable. A root or an
/// [`OPENVMM_VARIABLE`] that cannot be made absolute fails with the reason after the message, as
/// [`error_with_cause`] prints it.
pub(super) fn locate(root: Option<&str>) -> Result<Located> {
    let dir = match root {
        Some(root) => ArtifactDir::from_dir(root).map_err(error_with_cause)?,
        None => {
            let executable = std::env::current_exe().map_err(|error| {
                Exit::error(
                    ErrorCode::Io,
                    format!("cannot locate the nvx executable: {error}"),
                )
            })?;
            default_dir(&executable)
                .ok_or_else(|| {
                    Exit::error(
                        ErrorCode::ArtifactMissing,
                        "cannot locate the NVX artifacts: pass --root with an NVX repository \
                         checkout or extracted release, or run the nvx of a release's bin \
                         directory or of a checkout's nvx/target directory",
                    )
                })?
                .map_err(error_with_cause)?
        }
    };
    let openvmm = match std::env::var_os(OPENVMM_VARIABLE).filter(|value| !value.is_empty()) {
        Some(value) => {
            if value.to_str().is_none() {
                return Err(Exit::error(
                    ErrorCode::Unavailable,
                    format!("{OPENVMM_VARIABLE} is not valid Unicode"),
                ));
            }
            absolute(Path::new(&value)).map_err(error_with_cause)?
        }
        None => dir.openvmm(),
    };
    Ok(Located { dir, openvmm })
}

/// Returns the artifact directory that holds `executable`, if any: the release whose `bin/`
/// holds it, or the repository checkout whose `nvx/target/` holds it, at any depth below, as
/// for a build for another target. Either must have its `SOURCE-MANIFEST.json`. On Windows,
/// `bin`, `nvx`, and `target` match in any case, since the path of the executable keeps the case
/// in which its caller spelled it.
///
/// The path as given comes first, so a link whose own path lies in a release or checkout keeps
/// that one. A path that lies in neither, such as a link to the executable, or one through a link
/// to the directory that holds it, is then resolved, as [`paths::resolve`] resolves it, to the
/// executable itself: Windows gives the path of the executable through the links by which its
/// caller started it, which Linux resolves.
fn default_dir(executable: &Path) -> Option<crate::Result<ArtifactDir>> {
    holding_dir(executable).or_else(|| holding_dir(&paths::resolve(executable).ok()?))
}

/// Returns the artifact directory in whose layout the path `executable` lies as it is written,
/// as [`default_dir`] describes, without resolving its links.
fn holding_dir(executable: &Path) -> Option<crate::Result<ArtifactDir>> {
    let directory = executable.parent()?;
    let has_manifest = |root: &Path| root.join(MANIFEST_NAME).is_file();
    if directory
        .file_name()
        .is_some_and(|name| is_named(name, "bin"))
        && let Some(root) = directory.parent()
        && has_manifest(root)
    {
        return Some(ArtifactDir::release(root));
    }
    let target = directory.ancestors().find(|ancestor| {
        ancestor
            .file_name()
            .is_some_and(|name| is_named(name, "target"))
            && ancestor
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|name| is_named(name, "nvx"))
    })?;
    let root = target.parent()?.parent()?;
    has_manifest(root).then(|| ArtifactDir::repository(root))
}

#[cfg(test)]
mod tests;

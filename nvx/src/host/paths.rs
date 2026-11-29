//! Host paths, which `std::path` holds: how the sandbox launch profile and the CLI spell them, make
//! them absolute, resolve their links, and compare the names of their files.
//!
//! - [`normalized`] spells a path with its components alone, as [`Path::components`] reads them:
//!   without repeated separators, without `.` components but a leading one, and without a trailing
//!   separator, with the separator of the host between components, `\` on Windows. Every component
//!   that `components` reads stays, `..` ones included, and on Windows the `.` ones of a path with
//!   a verbatim prefix, `\\?\`, which [`PathBuf::push`] would remove from such a path.
//! - [`absolute`] is the one function that makes a host path absolute. It joins a relative path to
//!   the current directory, as [`absolute_in`] joins it to a directory, without consulting the
//!   filesystem, so it resolves neither links nor `..` components, even below a directory with a
//!   verbatim prefix, and an absolute path stays as it is. On Windows, a path with a drive and no root, such as `D:relative`, names a path below
//!   the directory if the drive is the directory's own, and otherwise below the current directory
//!   of its drive, which the process keeps for each drive, as [`std::path::absolute`] gives it.
//! - [`resolve`] makes a path absolute, resolves the links of its longest existing prefix as
//!   [`std::fs::canonicalize`] resolves them, and resolves the remaining components in order.
//!   A `..` after a missing directory cancels that directory; links encountered afterwards are
//!   still resolved. A dangling link before `..` still fails, as do errors other than a missing
//!   path. On Windows, it drops the
//!   verbatim prefix `\\?\` that `canonicalize` gives, and turns `\\?\UNC\` into `\\`, unless only
//!   the verbatim path names the object, as for a name that ends in a period or a space.
//!   [`resolve_with`] resolves a path in the same way with another canonical form of the existing
//!   paths, as the export planner resolves the host paths of shares and of their policies.
//! - [`resolve_to_create`] resolves a path as [`resolve`] does, for a caller that creates the
//!   missing directories that it names, as `provision` creates a sandbox's state directory. On
//!   Windows, it spells each missing component as Win32 names the directory that a path creates
//!   through it: without the trailing periods and spaces that Win32 drops from the last name of a
//!   path, and not at all if nothing else remains, unless the resolved path keeps the verbatim
//!   prefix, through which Win32 drops nothing. A path below the directory would otherwise keep
//!   them, which Win32 drops from no other name but for a single trailing period, and name no
//!   directory, as `box \config.json` names none once `box ` has created `box`. A `..` after a
//!   component that it leaves out cancels that component, as Win32 cancels it, and not the
//!   directory before it, so that the path differs from the one that [`resolve`] gives only in how
//!   it spells the components that name no object.
//! - [`is_named`] compares a file name with the name that the CLI expects, as the host's file
//!   systems compare names: on Windows, whose file names ignore case, in any case, of letters
//!   beyond ASCII too, and exactly elsewhere.
//!
//! Host paths that are not valid Unicode are refused, as [`text`] refuses them, since the CLI
//! records them as JSON strings and messages name them.

#[cfg(feature = "cli")]
use std::ffi::OsStr;
use std::ffi::OsString;
use std::io;
#[cfg(all(feature = "cli", windows))]
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, MAIN_SEPARATOR_STR, Path, PathBuf, Prefix};

#[cfg(all(feature = "cli", windows))]
use crate::host::platform;

/// Returns the error for an operating-system string, which messages call `what`, that is not
/// valid Unicode.
fn not_unicode(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{what} is not valid Unicode"),
    )
}

/// Returns `path` as text, or fails as [`not_unicode`] does.
pub(crate) fn text(path: &Path) -> io::Result<&str> {
    path.to_str()
        .ok_or_else(|| not_unicode(&format!("the path {}", path.display())))
}

/// Returns `path` spelled with its components alone, as the module describes.
pub(crate) fn normalized(path: &Path) -> PathBuf {
    spelled(path.components())
}

/// Returns the path of `components`, separated as [`PathBuf::push`] separates them, but each of
/// them kept: `push` removes the `.` and `..` components that it appends to a path with a verbatim
/// prefix.
fn spelled<'a>(components: impl IntoIterator<Item = Component<'a>>) -> PathBuf {
    let mut text = OsString::new();
    let mut separated = true;
    for component in components {
        if !separated && component != Component::RootDir {
            text.push(MAIN_SEPARATOR_STR);
        }
        text.push(component.as_os_str());
        separated = match component {
            Component::RootDir => true,
            // A drive's relative path follows the drive at once, as in `C:relative`.
            Component::Prefix(prefix) => matches!(prefix.kind(), Prefix::Disk(_)),
            Component::CurDir | Component::ParentDir | Component::Normal(_) => false,
        };
    }
    PathBuf::from(text)
}

/// Returns the current directory, which must be valid Unicode.
pub(crate) fn current_dir() -> io::Result<PathBuf> {
    let directory = std::env::current_dir()?;
    text(&directory)?;
    Ok(directory)
}

/// Returns `path` absolute, joined to the current directory if it is relative, as the module
/// describes.
pub(crate) fn absolute(path: &Path) -> io::Result<PathBuf> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    absolute_in(&current_dir()?, path)
}

/// Returns `path` absolute, joined to `directory`, an absolute directory, if it is relative, as
/// [`absolute`] joins it to the current directory.
pub(crate) fn absolute_in(directory: &Path, path: &Path) -> io::Result<PathBuf> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut components = path.components();
    // A relative path's only prefix is a drive, as in `D:relative`.
    #[cfg(windows)]
    if let Some(letter) = drive(path) {
        if drive(directory) != Some(letter) {
            return std::path::absolute(path);
        }
        components.next();
    }
    Ok(appended(directory, components))
}

/// Returns `directory` with `components`, the components of a path without a prefix, after it: a
/// root keeps the prefix of `directory` alone, as [`PathBuf::push`] keeps it, and the other
/// components follow as they are, `.` and `..` ones included, as [`spelled`] spells them.
fn appended<'a>(directory: &'a Path, components: impl Iterator<Item = Component<'a>>) -> PathBuf {
    let mut joined: Vec<Component<'a>> = directory.components().collect();
    for component in components {
        if component == Component::RootDir {
            joined.retain(|kept| matches!(kept, Component::Prefix(_)));
        }
        joined.push(component);
    }
    spelled(joined)
}

/// Returns the drive letter of `path`, in uppercase, if `path` starts with a drive, as `C:` or
/// `\\?\C:` do.
#[cfg(windows)]
fn drive(path: &Path) -> Option<u8> {
    match path.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                Some(letter.to_ascii_uppercase())
            }
            _ => None,
        },
        _ => None,
    }
}

/// Returns `path` absolute, with the links of its longest existing prefix resolved, as the module
/// describes.
///
/// Fails as [`std::fs::canonicalize`] fails for a prefix for another reason than that it does not
/// exist, and as [`text`] fails for a resolved path that is not valid Unicode.
#[cfg(feature = "cli")]
pub(crate) fn resolve(path: &Path) -> io::Result<PathBuf> {
    resolve_canonical(path, Missing::Spelled)
}

/// Returns `path` resolved as [`resolve`] resolves it, for a caller that creates the missing
/// directories that it names, each spelled as the host creates it, as the module describes.
///
/// Fails as [`resolve`] fails.
#[cfg(feature = "cli")]
pub(crate) fn resolve_to_create(path: &Path) -> io::Result<PathBuf> {
    resolve_canonical(path, Missing::Created)
}

/// How a resolution spells a component of a path that names no object.
#[cfg(feature = "cli")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Missing {
    /// As the path spells it, as [`resolve`] and [`resolve_with`] keep it.
    Spelled,
    /// As the host names the directory that the path creates, as [`resolve_to_create`] spells it.
    Created,
}

/// Returns `path` resolved with [`std::fs::canonicalize`], as [`resolve`] and
/// [`resolve_to_create`] resolve it, with its missing components spelled as `missing` says.
#[cfg(feature = "cli")]
fn resolve_canonical(path: &Path, missing: Missing) -> io::Result<PathBuf> {
    let resolved = resolve_missing(
        path,
        &|path| std::fs::canonicalize(path).map(without_verbatim_prefix),
        missing,
    )?;
    text(&resolved)?;
    Ok(resolved)
}

/// Returns `path` absolute and resolved as [`resolve`] resolves it, but with `canonicalize` in place
/// of [`std::fs::canonicalize`] for each existing path, and without requiring the result to be
/// valid Unicode: the one resolution of the crate's host paths, for callers, such as the export
/// planner, that give existing paths a canonical form of their own.
///
/// Fails as `canonicalize` fails for a path for another reason than that it does not exist.
#[cfg(feature = "cli")]
pub(in crate::host) fn resolve_with(
    path: &Path,
    canonicalize: &dyn Fn(&Path) -> io::Result<PathBuf>,
) -> io::Result<PathBuf> {
    resolve_missing(path, canonicalize, Missing::Spelled)
}

/// Implements [`resolve_with`], with each component of `path` that names no object spelled as
/// `spelling` says. A `..` cancels the component before it even if `spelling` leaves that
/// component out.
#[cfg(feature = "cli")]
fn resolve_missing(
    path: &Path,
    canonicalize: &dyn Fn(&Path) -> io::Result<PathBuf>,
    spelling: Missing,
) -> io::Result<PathBuf> {
    let absolute = absolute(path)?;
    let mut existing = absolute.as_path();
    let mut missing = Vec::new();
    loop {
        match canonicalize(existing) {
            Ok(mut resolved) => {
                // Whether `spelling` left out each component after `existing` that no `..` has
                // cancelled yet. A left-out component names the directory before it, which a
                // `..` after it must not cancel, as Win32 does not.
                let mut left_out = Vec::new();
                for component in missing.iter().rev() {
                    let parent = *component == Component::ParentDir;
                    if parent && left_out.pop() == Some(true) {
                        continue;
                    }
                    let candidate = appended(&resolved, std::iter::once(*component));
                    let mut kept = true;
                    match canonicalize(&candidate) {
                        Ok(path) => resolved = path,
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {
                            if parent {
                                match std::fs::symlink_metadata(&resolved) {
                                    Ok(metadata) if metadata.is_symlink() => return Err(error),
                                    Err(error) if error.kind() != io::ErrorKind::NotFound => {
                                        return Err(error);
                                    }
                                    _ => {}
                                }
                                resolved.pop();
                            } else {
                                let spelled = match spelling {
                                    Missing::Spelled => Some(candidate),
                                    Missing::Created => created(&resolved, *component),
                                };
                                match spelled {
                                    Some(path) => resolved = path,
                                    None => kept = false,
                                }
                            }
                        }
                        Err(error) => return Err(error),
                    }
                    if !parent {
                        left_out.push(!kept);
                    }
                }
                return Ok(resolved);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let (Some(parent), Some(component)) =
                    (existing.parent(), existing.components().next_back())
                else {
                    return Err(error);
                };
                missing.push(component);
                existing = parent;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Returns `parent` and `component`, a component that names no object below `parent`, spelled as
/// the host names the directory that the path creates, as [`resolve_to_create`] spells it, or
/// `None` if the host leaves the component out, and so creates `parent`. On Windows, Win32
/// normalizes a path without a verbatim prefix, and drops the trailing periods and spaces of its
/// last name, so the component loses them, and is left out if nothing else remains. Through a
/// verbatim path, which Win32 does not normalize, and on other hosts, it stays as it is.
#[cfg(feature = "cli")]
fn created(parent: &Path, component: Component<'_>) -> Option<PathBuf> {
    #[cfg(windows)]
    if let Component::Normal(name) = component
        && !is_verbatim(parent)
    {
        let units: Vec<u16> = name.encode_wide().collect();
        let kept = units
            .iter()
            .rposition(|&unit| unit != u16::from(b'.') && unit != u16::from(b' '))
            .map_or(0, |last| last + 1);
        if kept == 0 {
            return None;
        }
        let name = OsString::from_wide(&units[..kept]);
        return Some(appended(parent, std::iter::once(Component::Normal(&name))));
    }
    Some(appended(parent, std::iter::once(component)))
}

/// Returns whether `path` starts with a verbatim prefix, `\\?\`, through which Win32 takes names as
/// they are.
#[cfg(all(feature = "cli", windows))]
fn is_verbatim(path: &Path) -> bool {
    matches!(
        path.components().next(),
        Some(Component::Prefix(prefix)) if prefix.kind().is_verbatim()
    )
}

/// Returns `path`, which [`std::fs::canonicalize`] gave, without its verbatim prefix, unless only
/// the verbatim path names the object that it names.
#[cfg(all(feature = "cli", windows))]
fn without_verbatim_prefix(path: PathBuf) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path;
    };
    let plain = match text.strip_prefix(r"\\?\") {
        Some(rest) => match rest.strip_prefix(r"UNC\") {
            Some(share) => format!(r"\\{share}"),
            None => rest.to_owned(),
        },
        None => return path,
    };
    if std::fs::canonicalize(&plain).is_ok_and(|again| again == path) {
        PathBuf::from(plain)
    } else {
        path
    }
}

/// Returns `path` as it is: hosts other than Windows have no verbatim prefix.
#[cfg(all(feature = "cli", not(windows)))]
fn without_verbatim_prefix(path: PathBuf) -> PathBuf {
    path
}

/// Returns whether the file name `name` is `expected`, as the host's file systems compare names:
/// on Windows, whose file names ignore case, in any case, of letters beyond ASCII too, through
/// the operating system's uppercase table, and exactly elsewhere.
#[cfg(feature = "cli")]
pub(crate) fn is_named(name: &OsStr, expected: &str) -> bool {
    #[cfg(windows)]
    {
        platform::is_same_file_name(name, expected)
    }
    #[cfg(not(windows))]
    {
        name == expected
    }
}

#[cfg(test)]
mod tests;

//! The guest targets that mappings may take: the form of a target, and the targets that a root
//! reserves for its own system or runtime.

use super::within;
use crate::protocol::share::{RESERVED_EXACT_MOUNT_TARGETS, RESERVED_MOUNT_TARGETS};

/// Longest guest path, without the terminating NUL.
pub(super) const MAX_GUEST_PATH: usize = 4095;

/// Guest directories that a mapping must not cover in the blockless root, because the guest's own
/// system lives there.
pub const RESERVED_TARGETS: [&str; 13] = [
    "/bin", "/boot", "/dev", "/etc", "/lib", "/proc", "/root", "/run", "/sbin", "/sys", "/usr",
    "/var", "/init",
];

/// The guest targets that a root keeps for its own system or runtime, which no mapping may take.
///
/// A mapping may be neither at nor below one of the [`trees`](Self::trees), nor at one of their
/// ancestors, where its bind would shadow the tree, nor at one of the [`exact`](Self::exact)
/// paths, though it may be below them. No mapping is ever at the guest's root, `/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReservedTargets<'a> {
    /// Guest trees that the root owns.
    pub trees: &'a [&'a str],
    /// Guest paths at which the root mounts or creates something, below which mappings may lie.
    pub exact: &'a [&'a str],
}

impl ReservedTargets<'static> {
    /// The blockless root, in which the guest's own system runs: [`RESERVED_TARGETS`].
    pub const BLOCKLESS_ROOT: Self = Self {
        trees: &RESERVED_TARGETS,
        exact: &[],
    };

    /// The container root of a layered sandbox: the trees in which its runtime mounts, binds, or
    /// stages something, [`RESERVED_MOUNT_TARGETS`], and exactly the directories on the way to
    /// them that it creates, [`RESERVED_EXACT_MOUNT_TARGETS`], which the guest checks as well.
    pub const CONTAINER_ROOT: Self = Self {
        trees: &RESERVED_MOUNT_TARGETS,
        exact: &RESERVED_EXACT_MOUNT_TARGETS,
    };
}

impl<'a> ReservedTargets<'a> {
    /// Returns the reserved path that a mapping at `target`, an absolute guest path, would take
    /// or shadow, or `None` if `target` is free.
    pub fn reservation(&self, target: &str) -> Option<&'a str> {
        if target == "/" {
            return Some("/");
        }
        self.exact
            .iter()
            .copied()
            .find(|exact| *exact == target)
            .or_else(|| {
                self.trees
                    .iter()
                    .copied()
                    .find(|tree| within(target, tree) || within(tree, target))
            })
    }
}

/// Explains why `target` cannot be a guest target, or returns `None` if it can: it must be an
/// absolute path other than the root, of at most [`MAX_GUEST_PATH`] bytes, without NUL characters
/// or empty, `.`, or `..` components.
pub(super) fn target_problem(target: &str) -> Option<&'static str> {
    let Some(rest) = target.strip_prefix('/') else {
        return Some("is not absolute");
    };
    if rest.is_empty() {
        return Some("is the guest's root");
    }
    if target.len() > MAX_GUEST_PATH {
        return Some("is longer than a guest path may be");
    }
    if target.contains('\0') {
        return Some("contains a NUL character");
    }
    if rest
        .split('/')
        .any(|component| matches!(component, "" | "." | ".."))
    {
        return Some("has an empty, `.`, or `..` component");
    }
    None
}

#[cfg(test)]
mod tests;

//! The kernel command-line tokens that a layered root's boot needs of its caller to hand the VM to
//! the guest agent.

use crate::Result;
use crate::error::Error;

/// Returns the tokens with which a layered root's boot hands the guest to nvx-init, which serves
/// the guest agent's requests, and runs its workloads as `uid:gid`:
/// `nvx_sandbox=1 nvx_mode=managed nvx_identity=UID:GID`, and `nvx_workload_account=create` when
/// `create_account` is set.
///
/// The account of `uid` and `gid` is usable when `/etc/passwd` in the root holds one well-formed
/// entry for `uid`, whose primary group is `gid` and whose home is an existing absolute directory,
/// and `/etc/group` holds an entry for `gid`. Without `create_account`, nvx-init writes neither
/// database and fails the boot for any other account. With it, nvx-init adds the group `nvx` when
/// no entry has `gid`, keeps a usable account as it is, and replaces any other: it removes every
/// passwd entry of `uid`, adds `nvx` with `/tmp` as its home and `/sbin/nologin` as its shell, and
/// creates `/tmp` when the root has none. A database that is a link, or cannot be read, fails the
/// boot either way.
///
/// The text goes into a [`VmConfig`](crate::host::config::VmConfig)'s command line beside the
/// tokens of the root, the view, and the control console, which the configuration renders. The
/// guest agent runs no workload until its caller sends one, and it needs the control console that
/// the VM's launch gives it, with the control credential.
///
/// Fails with [`ErrorKind::Unsupported`](crate::ErrorKind::Unsupported) for a UID or GID that
/// nvx-init refuses at boot: zero, the superuser's, and `u32::MAX`, the kernel's invalid ID.
pub fn boot_command_line(uid: u32, gid: u32, create_account: bool) -> Result<String> {
    for (name, id) in [("UID", uid), ("GID", gid)] {
        if id == 0 || id == u32::MAX {
            return Err(Error::unsupported(format!(
                "nvx_identity {name} must be between 1 and {}",
                u32::MAX - 1
            )));
        }
    }
    let mut line = format!("nvx_sandbox=1 nvx_mode=managed nvx_identity={uid}:{gid}");
    if create_account {
        line.push_str(" nvx_workload_account=create");
    }
    Ok(line)
}

#[cfg(test)]
mod tests;

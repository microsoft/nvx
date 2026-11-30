use super::*;

#[test]
fn reserved_targets_depend_on_the_root() {
    let container = ReservedTargets::CONTAINER_ROOT;
    for (target, reserved) in [
        ("/", "/"),
        ("/proc", "/proc"),
        ("/proc/self", "/proc"),
        ("/sys/fs", "/sys"),
        ("/dev/shm", "/dev"),
        ("/.nvx-agent/tools", "/.nvx-agent"),
        ("/etc", "/etc"),
        ("/etc/machine-id", "/etc/machine-id"),
        ("/etc/resolv.conf", "/etc/resolv.conf"),
        ("/run", "/run"),
        // The ancestors of the runtime's trees are reserved, as exact paths here.
        ("/run/nvx", "/run/nvx"),
        ("/run/nvx/time/state", "/run/nvx/time"),
    ] {
        assert_eq!(container.reservation(target), Some(reserved), "{target}");
    }
    for target in [
        "/etc/app",
        "/etc/resolvconf",
        "/run/secrets",
        "/run/nvx/other",
        "/usr/local",
        "/workspace",
        "/procfs",
    ] {
        assert_eq!(container.reservation(target), None, "{target}");
    }
    let blockless = ReservedTargets::BLOCKLESS_ROOT;
    for (target, reserved) in [
        ("/", "/"),
        ("/usr/local", "/usr"),
        ("/run", "/run"),
        ("/etc/app", "/etc"),
        ("/init", "/init"),
    ] {
        assert_eq!(blockless.reservation(target), Some(reserved), "{target}");
    }
    for target in ["/workspace", "/mnt/c/work", "/home/me", "/initrd", "/opt"] {
        assert_eq!(blockless.reservation(target), None, "{target}");
    }
    // A mapping at an ancestor of a reserved tree would shadow it.
    let nested = ReservedTargets {
        trees: &["/srv/runtime/state"],
        exact: &[],
    };
    assert_eq!(nested.reservation("/srv"), Some("/srv/runtime/state"));
    assert_eq!(
        nested.reservation("/srv/runtime"),
        Some("/srv/runtime/state")
    );
    assert_eq!(nested.reservation("/srv/other"), None);
    // A root that keeps its whole tree takes no mapping.
    let everything = ReservedTargets {
        trees: &["/"],
        exact: &[],
    };
    for target in ["/", "/workspace", "/srv/runtime/state"] {
        assert_eq!(everything.reservation(target), Some("/"), "{target}");
    }
}

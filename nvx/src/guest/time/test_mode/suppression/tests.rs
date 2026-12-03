use super::*;

#[test]
fn flock_waiter_requires_the_blocked_writer_on_the_exact_device_and_inode() {
    let device = nix::sys::stat::makedev(0, 29);
    let locks = concat!(
        "1: FLOCK ADVISORY WRITE 17 00:1d:42 0 EOF\n",
        "1: -> FLOCK ADVISORY WRITE 18 00:1d:42 0 EOF\n",
        "2: -> FLOCK ADVISORY WRITE 19 00:1e:42 0 EOF\n",
    );
    assert_eq!(lock_waiters(locks, device, 42), [18]);
    assert!(lock_waiters(locks, device, 43).is_empty());
    assert!(lock_waiters("1: FLOCK ADVISORY WRITE 17 00:1d:42 0 EOF\n", device, 42).is_empty());
}

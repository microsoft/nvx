use super::*;
use std::collections::VecDeque;

struct Fake {
    now: Instant,
    reads: VecDeque<Result<Vec<u8>, Errno>>,
    wakes: VecDeque<(Duration, Result<bool, Errno>)>,
    waits: Vec<Duration>,
    read_count: usize,
    read_delay: Duration,
}

impl Fake {
    fn new(reads: impl IntoIterator<Item = Result<Vec<u8>, Errno>>) -> Self {
        Self {
            now: Instant::now(),
            reads: reads.into_iter().collect(),
            wakes: VecDeque::new(),
            waits: Vec::new(),
            read_count: 0,
            read_delay: Duration::ZERO,
        }
    }

    fn run(&mut self) -> Result<(), Errno> {
        let deadline = self.now + WAIT_BUDGET;
        wait_until(self, deadline, &mut |_| {})
    }
}

impl Events for Fake {
    fn read(&mut self) -> Result<Vec<u8>, Errno> {
        self.read_count += 1;
        self.now += self.read_delay;
        self.reads
            .pop_front()
            .unwrap_or_else(|| Ok(b"frozen 0\n".to_vec()))
    }

    fn changed(&mut self, remaining: Duration) -> Result<bool, Errno> {
        self.waits.push(remaining);
        let (elapsed, result) = self.wakes.pop_front().unwrap_or((remaining, Ok(false)));
        self.now += elapsed;
        result
    }

    fn now(&self) -> Instant {
        self.now
    }
}

#[test]
fn notification_success_requires_re_reading_frozen_one() {
    let mut fake = Fake::new([
        Ok(b"populated 1\nfrozen 0\n".to_vec()),
        Ok(b"future 2\nfrozen 1\npopulated 1\n".to_vec()),
    ]);
    fake.wakes.push_back((Duration::from_micros(50), Ok(true)));
    assert_eq!(fake.run(), Ok(()));
    assert_eq!(fake.read_count, 2);
    assert_eq!(fake.waits, [WAIT_BUDGET]);
}

#[test]
fn an_already_frozen_event_needs_no_notification_wait() {
    let mut fake = Fake::new([Ok(b"frozen 1\n".to_vec())]);
    assert_eq!(fake.run(), Ok(()));
    assert!(fake.waits.is_empty());
}

#[test]
fn timeout_uses_one_absolute_budget() {
    let mut fake = Fake::new([]);
    fake.wakes.push_back((Duration::from_secs(2), Ok(true)));
    assert_eq!(fake.run(), Err(Errno::ETIMEDOUT));
    assert_eq!(fake.waits, [WAIT_BUDGET, Duration::from_secs(3)]);
}

#[test]
fn interrupted_reads_and_waits_keep_the_deadline_and_recheck_state() {
    let mut fake = Fake::new([
        Err(Errno::EINTR),
        Ok(b"frozen 0\n".to_vec()),
        Ok(b"frozen 0\n".to_vec()),
        Ok(b"frozen 1\n".to_vec()),
    ]);
    fake.wakes.extend([
        (Duration::from_secs(1), Err(Errno::EINTR)),
        (Duration::from_micros(20), Ok(true)),
    ]);
    assert_eq!(fake.run(), Ok(()));
    assert_eq!(fake.waits, [WAIT_BUDGET, Duration::from_secs(4)]);
}

#[test]
fn coalesced_or_unrelated_notifications_do_not_imply_frozen() {
    let mut fake = Fake::new([
        Ok(b"frozen 0\npopulated 1\n".to_vec()),
        Ok(b"frozen 0\npopulated 0\n".to_vec()),
        Ok(b"frozen 1\n".to_vec()),
    ]);
    fake.wakes.extend([
        (Duration::from_micros(10), Ok(true)),
        (Duration::from_micros(20), Ok(true)),
    ]);
    assert_eq!(fake.run(), Ok(()));
    assert_eq!(fake.read_count, 3);
    assert_eq!(fake.waits.len(), 2);
}

#[test]
fn a_vanished_cgroup_fails_instead_of_waiting_or_claiming_success() {
    for failure in [Errno::ENOENT, Errno::ENODEV] {
        let mut fake = Fake::new([Ok(b"frozen 0\n".to_vec()), Err(failure)]);
        fake.wakes.push_back((Duration::from_micros(10), Ok(true)));
        assert_eq!(fake.run(), Err(failure));
    }
}

#[test]
fn invalid_frozen_records_fail_closed_and_late_success_is_a_timeout() {
    for bytes in [
        b"".as_slice(),
        b"populated 1\n",
        b"frozen 2\n",
        b"frozen 1 extra\n",
        b"frozen 0\nfrozen 1\n",
    ] {
        let mut fake = Fake::new([Ok(bytes.to_vec())]);
        assert_eq!(fake.run(), Err(Errno::EINVAL));
        assert!(fake.waits.is_empty());
    }
    let mut fake = Fake::new([Ok(b"frozen 1\n".to_vec())]);
    fake.read_delay = WAIT_BUDGET;
    assert_eq!(fake.run(), Err(Errno::ETIMEDOUT));
}

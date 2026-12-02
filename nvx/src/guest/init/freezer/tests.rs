use std::collections::VecDeque;

use super::*;

impl WorkloadFreezer {
    pub(crate) fn fixture(path: &std::path::Path) -> Self {
        for (name, bytes) in [
            ("cgroup.procs", b"".as_slice()),
            ("cgroup.freeze", b"0\n"),
            ("cgroup.events", b"populated 0\nfrozen 0\n"),
        ] {
            std::fs::write(path.join(name), bytes).unwrap();
        }
        let directory = || {
            sys::open(
                &sys::path_c_string(path).unwrap(),
                OpenFlags::O_RDONLY | OpenFlags::O_DIRECTORY | OpenFlags::O_CLOEXEC,
                Mode::empty(),
            )
            .unwrap()
        };
        Self {
            _mount: directory(),
            directory: directory(),
            state: State {
                io: Files {
                    freeze: control(&directory(), c"cgroup.freeze", OpenFlags::O_WRONLY).unwrap(),
                    events: control(&directory(), c"cgroup.events", OpenFlags::O_RDONLY).unwrap(),
                },
                admission: Admission::Open,
            },
        }
    }
}

struct Fake {
    now: Instant,
    records: VecDeque<Result<Vec<u8>, Errno>>,
    writes: Vec<bool>,
    requested: bool,
    reads: usize,
    freeze_failure: Option<Errno>,
    thaw_failure: Option<Errno>,
    read_delay: Duration,
}

impl Fake {
    fn new() -> Self {
        Self {
            now: Instant::now(),
            records: VecDeque::new(),
            writes: Vec::new(),
            requested: false,
            reads: 0,
            freeze_failure: None,
            thaw_failure: None,
            read_delay: Duration::ZERO,
        }
    }

    fn state(self) -> State<Self> {
        State {
            io: self,
            admission: Admission::Open,
        }
    }
}

impl Io for Fake {
    fn set_frozen(&mut self, frozen: bool) -> Result<(), Errno> {
        self.writes.push(frozen);
        if let Some(error) = if frozen {
            self.freeze_failure
        } else {
            self.thaw_failure
        } {
            return Err(error);
        }
        self.requested = frozen;
        Ok(())
    }

    fn events(&mut self) -> Result<Vec<u8>, Errno> {
        self.reads += 1;
        self.now += self.read_delay;
        if !self.requested {
            return Ok(b"frozen 0\npopulated 1\n".to_vec());
        }
        self.records
            .pop_front()
            .unwrap_or_else(|| Ok(b"populated 1\nfrozen 0\n".to_vec()))
    }

    fn now(&self) -> Instant {
        self.now
    }

    fn pause(&mut self, deadline: Instant) {
        self.now = deadline.min(self.now + POLL_INTERVAL);
    }
}

#[test]
fn disabled_creates_no_cgroup() {
    let result: Result<Option<WorkloadFreezer>, _> = create_with(false, || {
        panic!("a disabled boot must not mount or create a cgroup")
    });
    assert!(result.unwrap().is_none());
    assert!(WorkloadFreezer::create(false).unwrap().is_none());
    let error = create_with::<WorkloadFreezer>(true, || Err(Errno::ENODEV.into()))
        .err()
        .unwrap();
    assert_eq!(error.cause, Errno::ENODEV);
}

#[test]
fn freeze_waits_for_a_complete_frozen_event_and_then_blocks_admission() {
    let mut fake = Fake::new();
    fake.records.extend([
        Ok(b"populated 1\nfrozen 0\n".to_vec()),
        Ok(b"frozen 0\npopulated 1\nfuture_counter 12\n".to_vec()),
        Ok(b"future_counter 13\npopulated 1\nfrozen 1\n".to_vec()),
    ]);
    let deadline = fake.now + Duration::from_secs(30);
    let mut state = fake.state();
    state.freeze_until(deadline).unwrap();
    assert_eq!(state.io.reads, 3);
    assert_eq!(state.io.writes, [true]);
    assert_eq!(state.admission, Admission::Frozen);
    assert_eq!(state.admit(), Err(Errno::EBUSY));
    assert_eq!(
        state.freeze_until(deadline).unwrap_err().cause,
        Errno::EBUSY
    );
    state.thaw(deadline).unwrap();
    assert_eq!(state.io.writes, [true, false]);
    assert_eq!(state.admit(), Ok(()));
}

#[test]
fn freeze_timeout_thaws_before_reopening() {
    let fake = Fake::new();
    let deadline = fake.now + Duration::from_millis(2);
    let mut state = fake.state();
    let failure = state.freeze_until(deadline).unwrap_err();
    assert_eq!(
        failure,
        FreezeFailure {
            cause: Errno::ETIMEDOUT,
            thaw: None
        }
    );
    assert_eq!(state.io.writes, [true, false]);
    assert!(state.io.now >= deadline);
    assert_eq!(state.admission, Admission::Open);
    assert_eq!(state.admit(), Ok(()));
}

#[test]
fn failed_thaw_is_fatal_and_never_reopens_admission() {
    for freeze_error in [None, Some(Errno::EIO)] {
        let mut fake = Fake::new();
        fake.freeze_failure = freeze_error;
        fake.thaw_failure = Some(Errno::EACCES);
        let deadline = fake.now + Duration::from_millis(2);
        let mut state = fake.state();
        let failure = state.freeze_until(deadline).unwrap_err();
        assert_eq!(failure.thaw, Some(Errno::EACCES));
        assert_eq!(state.io.writes, [true, false]);
        assert_eq!(state.admission, Admission::Failed);
        assert_eq!(state.admit(), Err(Errno::EBUSY));
        state.io.thaw_failure = None;
        assert_eq!(state.thaw(deadline), Err(Errno::EIO));
        assert_eq!(state.admit(), Err(Errno::EBUSY));
    }
}

#[test]
fn full_event_parsing_refuses_malformed_suffixes_duplicates_and_missing_fields() {
    for bytes in [
        b"frozen 1\n".as_slice(),
        b"populated 1\nfrozen 10\n",
        b"populated 1\nfrozen 1\nbroken\n",
        b"populated 1\nfrozen 1\nfrozen 0\n",
        b"populated 1\nfrozen 1\nfuture_counter NaN\n",
        b"populated 1\nfrozen 1 extra\n",
        b"populated 2\nfrozen 1\n",
        b"populated 1\nfrozen 1\nfuture_counter 18446744073709551616\n",
        b"populated 1\nfrozen 1\nfuture_counter 3\nfuture_counter 4\n",
        b"populated 1\nfrozen 1\n\xff 0\n",
    ] {
        let mut fake = Fake::new();
        fake.records.push_back(Ok(bytes.to_vec()));
        let deadline = fake.now + Duration::from_secs(1);
        let mut state = fake.state();
        let failure = state.freeze_until(deadline).unwrap_err();
        assert_eq!(failure.cause, Errno::EPROTO, "{bytes:?}");
        assert_eq!(failure.thaw, None);
        assert_eq!(state.io.writes, [true, false]);
        assert_eq!(state.admit(), Ok(()));
    }
}

#[test]
fn reads_and_writes_fail_with_checked_rollback_and_late_success_is_not_success() {
    let mut fake = Fake::new();
    fake.records.push_back(Err(Errno::EIO));
    let deadline = fake.now + Duration::from_secs(1);
    let mut state = fake.state();
    assert_eq!(state.freeze_until(deadline).unwrap_err().cause, Errno::EIO);
    assert_eq!(state.io.writes, [true, false]);
    assert_eq!(state.admit(), Ok(()));

    let mut fake = Fake::new();
    fake.records
        .push_back(Ok(b"populated 1\nfrozen 1\n".to_vec()));
    fake.read_delay = Duration::from_millis(2);
    let deadline = fake.now + Duration::from_millis(1);
    let mut state = fake.state();
    assert_eq!(
        state.freeze_until(deadline).unwrap_err().cause,
        Errno::ETIMEDOUT
    );
    assert_eq!(state.admit(), Ok(()));
}

#[test]
fn even_expired_thaw_attempts_the_write_but_cannot_advertise_open() {
    let mut state = Fake::new().state();
    state.admission = Admission::Frozen;
    assert_eq!(state.thaw(state.io.now), Err(Errno::ETIMEDOUT));
    assert_eq!(state.io.writes, [false]);
    assert_eq!(state.admission, Admission::Failed);
}

#[test]
fn closing_admission_precedes_freeze_and_only_an_unstarted_capture_can_cancel_it() {
    let directory = tempfile::tempdir().unwrap();
    let mut freezer = WorkloadFreezer::fixture(directory.path());
    freezer.close_admission().unwrap();
    assert_eq!(freezer.admit(), Err(Errno::EBUSY));
    assert_eq!(freezer.prepare_child().err(), Some(Errno::EBUSY));
    assert_eq!(
        std::fs::read(directory.path().join("cgroup.freeze")).unwrap(),
        b"0\n"
    );
    freezer.cancel_admission();
    assert_eq!(freezer.admit(), Ok(()));
    freezer.state.admission = Admission::Failed;
    freezer.cancel_admission();
    assert_eq!(freezer.admit(), Err(Errno::EBUSY));
}

#[test]
fn private_controls_survive_a_rename_and_reject_links_or_closed_admission() {
    let directory = tempfile::tempdir().unwrap();
    let old = directory.path().join("private");
    let new = directory.path().join("moved");
    std::fs::create_dir(&old).unwrap();
    for (name, bytes) in [
        ("cgroup.procs", b"".as_slice()),
        ("cgroup.freeze", b"0\n"),
        ("cgroup.events", b"populated 0\nfrozen 0\n"),
    ] {
        std::fs::write(old.join(name), bytes).unwrap();
    }
    let open = || {
        sys::open(
            &sys::path_c_string(&old).unwrap(),
            OpenFlags::O_RDONLY | OpenFlags::O_DIRECTORY | OpenFlags::O_CLOEXEC,
            Mode::empty(),
        )
        .unwrap()
    };
    let mut freezer = WorkloadFreezer {
        _mount: open(),
        directory: open(),
        state: State {
            io: Files {
                freeze: control(&open(), c"cgroup.freeze", OpenFlags::O_WRONLY).unwrap(),
                events: control(&open(), c"cgroup.events", OpenFlags::O_RDONLY).unwrap(),
            },
            admission: Admission::Open,
        },
    };
    std::fs::rename(&old, &new).unwrap();
    freezer.prepare_child().unwrap().write_all(b"0\n").unwrap();
    assert_eq!(std::fs::read(new.join("cgroup.procs")).unwrap(), b"0\n");
    assert_eq!(
        freezer.state.io.events().unwrap(),
        b"populated 0\nfrozen 0\n"
    );
    freezer.state.admission = Admission::Quiescing;
    assert_eq!(freezer.prepare_child().err(), Some(Errno::EBUSY));
    freezer.state.admission = Admission::Open;
    std::fs::remove_file(new.join("cgroup.procs")).unwrap();
    std::os::unix::fs::symlink(new.join("cgroup.freeze"), new.join("cgroup.procs")).unwrap();
    assert_eq!(freezer.prepare_child().err(), Some(Errno::ELOOP));
}

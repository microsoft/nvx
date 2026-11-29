use super::*;

#[test]
fn deadlines_pass_after_their_seconds() {
    assert!(!Deadline::after(60.0).passed());
    assert!(Deadline::after(1e-300).passed());
    let unbounded = Deadline::after(1e300);
    assert_eq!(unbounded.remaining(), None);
    assert!(!unbounded.passed());
    assert!(unbounded.instant() > Instant::now());
    let short = Deadline::after(0.01);
    thread::sleep(Duration::from_millis(20));
    assert!(!short.pause(RETRY_INTERVAL).unwrap());
    assert_eq!(short.remaining(), Some(Duration::ZERO));
}

#[test]
fn slices_take_the_time_left_up_to_their_interval() {
    assert_eq!(Deadline::after(60.0).slice(RETRY_INTERVAL), RETRY_INTERVAL);
    let hour = Duration::from_secs(3600);
    let deadline = Deadline::after(60.0);
    let before = deadline.remaining().unwrap();
    let left = deadline.slice(hour);
    let after = deadline.remaining().unwrap();
    assert!(
        after <= left && left <= before,
        "{after:?} {left:?} {before:?}"
    );
    assert_eq!(
        Deadline::after(1e-300).slice(RETRY_INTERVAL),
        Duration::ZERO
    );
    assert_eq!(Deadline::after(1e300).slice(hour), hour);
}

#[test]
fn slice_ends_come_at_the_deadline_or_after_their_interval() {
    let hour = Duration::from_secs(3600);
    let within = |deadline: Deadline, interval: Duration| {
        let before = Instant::now() + interval;
        let end = deadline.slice_end(interval);
        let after = Instant::now() + interval;
        assert!(
            before <= end && end <= after,
            "{before:?} {end:?} {after:?}"
        );
    };
    within(Deadline::after(60.0), RETRY_INTERVAL);
    within(Deadline::after(1e300), hour);
    let bounded = Deadline::after(60.0);
    assert_eq!(bounded.slice_end(hour), bounded.instant());
    assert_eq!(bounded.slice_end(Duration::MAX), bounded.instant());
    let passed = Deadline::after(1e-300);
    assert_eq!(passed.slice_end(RETRY_INTERVAL), passed.instant());
    assert!(passed.slice_end(RETRY_INTERVAL) <= Instant::now());
}

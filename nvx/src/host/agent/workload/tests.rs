use super::*;
use crate::host::agent::AgentErrorKind;

/// Returns the encoded request that runs `argv`: `head` is the part of the payload before the
/// arguments, and `after` the part after them.
fn encoded(head: &[u8], argv: &[&str], after: &[u8]) -> Vec<u8> {
    let mut bytes = head.to_vec();
    for argument in argv {
        bytes.extend((argument.len() as u32).to_le_bytes());
        bytes.extend(argument.as_bytes());
    }
    bytes.extend(after);
    bytes
}

/// Returns the workload of `/bin/true` in `environment`.
fn with(environment: Environment) -> Workload {
    let mut workload = Workload::new(["/bin/true"]);
    workload.environment = environment;
    workload
}

/// Returns the variables that `pairs` name.
fn variables(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

/// Returns the message of the failure that `workload` is refused with, after checking its kind.
fn refusal(workload: &Workload) -> String {
    let error = workload.validate().unwrap_err();
    assert_eq!(error.kind(), AgentErrorKind::InvalidRequest);
    assert_eq!(workload.encode().unwrap_err().kind(), error.kind());
    error.to_string()
}

#[test]
fn a_new_workload_runs_in_the_default_environment_without_a_timeout() {
    let workload = Workload::new(["/bin/true", "-x"]);
    assert_eq!(workload.argv, ["/bin/true", "-x"]);
    assert_eq!(workload.cwd, None);
    assert_eq!(workload.environment, Environment::Default);
    assert_eq!(workload.timeout, None);
    workload.validate().unwrap();
}

#[test]
fn a_plain_workload_encodes_as_the_legacy_payload() {
    let workload = Workload::new(["/bin/true", "-x"]);
    // The timeout, the number of arguments, and the extension, which is zero.
    let head = [0, 0, 0, 0, 2, 0, 0, 0];
    assert_eq!(
        workload.encode().unwrap(),
        encoded(&head, &["/bin/true", "-x"], &[])
    );
}

#[test]
fn isolation_alone_requires_the_extended_payload() {
    let mut workload = Workload::new(["/bin/true"]);
    workload.isolate = true;
    let head = [0, 0, 0, 0, 1, 0, 1, 0, 8, 0, 0, 0, 0, 0, 0, 0];
    assert_eq!(
        workload.encode().unwrap(),
        encoded(&head, &["/bin/true"], &[])
    );
}

#[test]
fn limits_encode_independently_and_together_before_the_arguments() {
    let mut workload = Workload::new(["/bin/true"]);
    for (memory, pids, flags, bytes) in [
        (Some(1u64 << 32), None, 16, &[0, 0, 0, 0, 1, 0, 0, 0][..]),
        (None, Some(11u32), 32, &[11, 0, 0, 0][..]),
        (
            Some(1 << 32),
            Some(11),
            48,
            &[0, 0, 0, 0, 1, 0, 0, 0, 11, 0, 0, 0][..],
        ),
    ] {
        workload.limits.memory_max = memory.and_then(std::num::NonZeroU64::new);
        workload.limits.pids_max = pids.and_then(std::num::NonZeroU32::new);
        let mut header = vec![0, 0, 0, 0, 1, 0, 1, 0, flags, 0, 0, 0, 0, 0, 0, 0];
        header.extend_from_slice(bytes);
        assert_eq!(
            workload.encode().unwrap(),
            encoded(&header, &["/bin/true"], &[])
        );
    }
}

#[test]
fn a_workload_with_everything_encodes_as_the_extended_payload() {
    let mut workload = with(Environment::Layered(variables(&[("A", "b=c")])));
    workload.cwd = Some("/tmp".to_owned());
    workload.timeout = Some(Duration::from_millis(1500));
    workload.isolate = true;
    // The timeout, the number of arguments, the extension, the flags (working directory,
    // layered environment, and namespace isolation), the number of environment entries, and
    // the length of the working directory.
    let head = [0xdc, 5, 0, 0, 1, 0, 1, 0, 15, 0, 1, 0, 4, 0, 0, 0];
    let mut after = b"/tmp".to_vec();
    after.extend([5, 0, 0, 0]);
    after.extend(b"A=b=c");
    assert_eq!(
        workload.encode().unwrap(),
        encoded(&head, &["/bin/true"], &after)
    );
}

#[test]
fn an_empty_replaced_environment_differs_from_the_default() {
    let workload = with(Environment::Replaced(Vec::new()));
    // The flags carry an environment of no entries, and no working directory.
    let head = [0, 0, 0, 0, 1, 0, 1, 0, 2, 0, 0, 0, 0, 0, 0, 0];
    assert_eq!(
        workload.encode().unwrap(),
        encoded(&head, &["/bin/true"], &[])
    );
}

#[test]
fn a_variable_may_have_an_empty_value() {
    with(Environment::Replaced(variables(&[("A", "")])))
        .validate()
        .unwrap();
}

#[test]
fn the_timeout_is_a_whole_number_of_milliseconds_that_fits_the_protocol() {
    let mut workload = Workload::new(["/bin/true"]);
    for (timeout, milliseconds) in [
        (Duration::from_nanos(1), 1),
        (Duration::from_micros(1001), 2),
        (Duration::from_secs(2), 2000),
        (Duration::from_millis(u64::from(u32::MAX)), u32::MAX),
    ] {
        workload.timeout = Some(timeout);
        assert_eq!(workload.encode().unwrap()[..4], milliseconds.to_le_bytes());
    }
    workload.timeout = Some(Duration::ZERO);
    assert!(refusal(&workload).contains("must not be zero"));
    workload.timeout = Some(Duration::from_millis(u64::from(u32::MAX) + 1));
    assert!(refusal(&workload).contains("must not exceed 4294967295 milliseconds"));
}

#[test]
fn a_workload_that_the_guest_agent_would_refuse_is_refused_before_anything_is_sent() {
    let mut relative = Workload::new(["/bin/true"]);
    relative.cwd = Some("tmp".to_owned());
    let numbered: Vec<(String, String)> = (0..257)
        .map(|index| (format!("V{index}"), String::new()))
        .collect();
    let cases = [
        (Workload::new(Vec::<String>::new()), "1 to 64 arguments"),
        (Workload::new(vec!["/bin/true"; 65]), "1 to 64 arguments"),
        (Workload::new(["bin/true"]), "absolute guest path"),
        (Workload::new(["/bin/true", ""]), "1 to 4096 bytes"),
        (Workload::new(["/bin/true", "a\0b"]), "without NUL"),
        (
            Workload::new(["/bin/true".to_owned(), "a".repeat(4097)]),
            "1 to 4096 bytes",
        ),
        (
            Workload::new(vec!["/".to_owned() + &"a".repeat(4000); 32]),
            "control protocol limit",
        ),
        (relative, "working directory"),
        (
            with(Environment::Layered(variables(&[("A", "1"), ("A", "2")]))),
            "must be unique",
        ),
        (
            with(Environment::Replaced(variables(&[("", "1")]))),
            "must not be empty or contain '='",
        ),
        (
            with(Environment::Replaced(variables(&[("A=B", "1")]))),
            "must not be empty or contain '='",
        ),
        (
            with(Environment::Replaced(variables(&[("A", "1\0")]))),
            "KEY=VALUE strings",
        ),
        (with(Environment::Layered(numbered)), "256 entries"),
    ];
    for (workload, expected) in cases {
        let message = refusal(&workload);
        assert!(message.contains(expected), "{message:?} lacks {expected:?}");
    }
}

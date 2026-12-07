use super::*;
use crate::guest::sys::Errno;

struct ObservedOutput(std::rc::Rc<std::cell::RefCell<Vec<u8>>>);

impl Write for ObservedOutput {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn folded_command_publishes_generation_before_preparation_can_fail() {
    let bytes = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let mut output = ObservedOutput(bytes.clone());
    let id = GenerationId::from_bytes([0x12; 16]);
    let expected = format!("generation={id}\n");
    let called = std::cell::Cell::new(false);
    let mut error = Vec::new();
    let result = cmd_pre_capture_with(
        TimeAbi::report_only(),
        &[b"--owner-output", b"--generation-output"],
        &mut output,
        &mut error,
        || Ok(id),
        || {
            assert_eq!(bytes.borrow().as_slice(), expected.as_bytes());
            called.set(true);
            Err((PreCaptureError::Pending, None))
        },
    );
    assert!(called.get());
    assert_eq!(result, Err(CommandError::Operation));
    assert_eq!(bytes.borrow().as_slice(), expected.as_bytes());
    assert!(
        String::from_utf8(error)
            .unwrap()
            .contains("a capture is already pending")
    );
}

#[test]
fn folded_preparation_is_explicit_and_keeps_legacy_owner_output() {
    assert_eq!(preparation_output(&[]), Some(PreparationOutput::Silent));
    assert_eq!(
        preparation_output(&[b"--owner-output"]),
        Some(PreparationOutput::Owner)
    );
    assert_eq!(
        preparation_output(&[b"--owner-output", b"--generation-output"]),
        Some(PreparationOutput::OwnerAndGeneration),
    );
    for arguments in [
        vec![b"--generation-output".as_slice()],
        vec![b"--owner-output", b"--owner-output"],
        vec![b"--owner-output", b"--generation-output", b"extra"],
    ] {
        assert_eq!(preparation_output(&arguments), None);
    }
}

#[test]
fn a_failed_preparation_reports_why_the_detectors_stay_unsuppressed() {
    let cases = [
        (
            PreCaptureError::Pending,
            "nvx-time: cannot suppress the stall detectors: a capture is already pending\n"
                .to_owned(),
        ),
        (
            PreCaptureError::Suppression(Errno::EROFS),
            format!(
                "nvx-time: cannot suppress the stall detectors: {}\n",
                Errno::EROFS.desc()
            ),
        ),
        (
            PreCaptureError::Unrestored(Errno::EIO),
            format!(
                "nvx-time: cannot suppress the stall detectors: {}\n",
                Errno::EIO.desc()
            ),
        ),
        // A violation's event is its only report.
        (
            PreCaptureError::BootChecks(TimeError::StateUnavailable),
            String::new(),
        ),
        (
            PreCaptureError::CaptureChecks(TimeError::StateUnavailable),
            String::new(),
        ),
        // `run` reports the permission once, when the command ends.
        (
            PreCaptureError::PortRelease(PortError::Revoke(Errno::ENOMEM).into()),
            String::new(),
        ),
    ];
    for (error, text) in cases {
        let mut err = Vec::new();
        assert_eq!(
            pre_capture_failure(&mut err, error),
            CommandError::Operation
        );
        assert_eq!(String::from_utf8(err).unwrap(), text);
    }
}

#[test]
fn fatal_preparation_preserves_the_original_exit_status_before_rollback() {
    use crate::guest::time::Violation;
    for (error, expected) in [
        (
            PreCaptureError::CaptureChecks(TimeError::Violation(Violation::of_missing_daemon())),
            193,
        ),
        (
            PreCaptureError::BootChecks(TimeError::Violation(Violation::of_repair("fatal repair"))),
            195,
        ),
        (
            PreCaptureError::PortRelease(PortError::Revoke(Errno::ENOMEM).into()),
            195,
        ),
    ] {
        assert_eq!(fatal_preparation_status(&error, false), Some(expected));
        assert_eq!(fatal_preparation_status(&error, true), None);
    }
}

#[test]
fn both_cli_cancellation_paths_use_a_rollback_violations_original_status() {
    use crate::guest::time::Violation;
    use crate::guest::time::events::{CheckId, ViolationCode};
    use crate::guest::time::system::PowerOffStatus;
    for automatic in [false, true] {
        for status in [PowerOffStatus::Conformance, PowerOffStatus::Repair] {
            let violation = Violation::new(
                status,
                ViolationCode::Conformance(CheckId::C7),
                b"rollback check failed",
            );
            let mut err = Vec::new();
            let mut exited = None;
            assert_eq!(
                finish_cancellation(
                    Err(api::CancellationError::Violation(violation)),
                    &mut err,
                    automatic,
                    |code| {
                        exited = Some(code);
                        CommandError::Operation
                    },
                ),
                Err(CommandError::Operation)
            );
            assert_eq!(exited, Some(status.code()));
            assert!(
                err.is_empty(),
                "the worker already emitted the violation event"
            );
        }
    }
}

#[test]
fn capture_requests_are_plain_decimal_zero_or_one() {
    for (text, expected) in [
        (b"0".as_slice(), Some(0)),
        (b"1", Some(1)),
        (b"01", Some(1)),
        (b"2", None),
        (b"", None),
        (b"+1", None),
        (b"-0", None),
        (b" 1", None),
        (b"1x", None),
        (b"999999999999999999999999999999999999", None),
    ] {
        assert_eq!(parse_capture_request(text), expected, "{text:?}");
    }
}

#[test]
fn capture_keeps_the_file_mode_and_its_entropy_file() {
    let id = b"000102030405060708090a0b0c0d0e0f";
    let previous = GenerationId::from_bytes(std::array::from_fn(|index| index as u8));
    let path = b"/run/nvx/restore-entropy";
    let file =
        |scratch| CaptureRequest::new(scratch, previous, PathBuf::from("/run/nvx/restore-entropy"));
    assert_eq!(
        capture_request(&[b"0", id, path]),
        Some(file(ScratchPolicy::Fresh))
    );
    assert_eq!(
        capture_request(&[b"1", id, path, b"--finish"]),
        Some(file(ScratchPolicy::Paired).finish())
    );
    for arguments in [
        &[b"0".as_slice(), id, path, b"--fin"][..],
        &[b"2", id, path],
        &[b"0", &id[1..], path],
        &[b"0", id, b"restore\0entropy"],
        &[b"0", id],
    ] {
        assert_eq!(capture_request(arguments), None, "{arguments:?}");
    }
}

#[test]
fn capture_owner_input_retains_the_exact_preparation_and_rejects_malformed_tokens() {
    let id = b"000102030405060708090a0b0c0d0e0f";
    let token = PreparationToken::fixture();
    let text = token.to_string();
    let request = capture_request(&[
        b"0",
        id,
        b"/run/nvx/entropy",
        b"--owner",
        text.as_bytes(),
        b"--finish",
    ])
    .unwrap();
    assert_eq!(
        request,
        CaptureRequest::new(
            ScratchPolicy::Fresh,
            GenerationId::from_bytes(std::array::from_fn(|i| i as u8)),
            PathBuf::from("/run/nvx/entropy")
        )
        .finish()
        .prepared(token)
    );
    for options in [
        vec![b"--owner".as_slice()],
        vec![b"--owner", b"0:0:capture;-"],
        vec![b"--owner", b"0:1:restore;-"],
        vec![b"--owner", text.as_bytes(), b"--owner", text.as_bytes()],
    ] {
        let mut arguments = vec![b"0".as_slice(), id, b"/run/nvx/entropy"];
        arguments.extend(options);
        assert_eq!(capture_request(&arguments), None, "{arguments:?}");
    }
}

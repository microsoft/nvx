use super::*;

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

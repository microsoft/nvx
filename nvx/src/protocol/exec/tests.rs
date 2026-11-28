use super::{LENGTH_PREFIX_LEN, MAX_ARGUMENT_BYTES, prefixed_string, push_prefixed, truncated};

#[test]
fn prefixed_strings_read_back_as_they_were_pushed() {
    let longest = "x".repeat(MAX_ARGUMENT_BYTES);
    let mut payload = Vec::new();
    push_prefixed(&mut payload, b"/bin/sh");
    push_prefixed(&mut payload, longest.as_bytes());
    assert_eq!(payload[..LENGTH_PREFIX_LEN], 7_u32.to_le_bytes());

    let mut offset = 0;
    let program = prefixed_string::<String>(&payload, &mut offset, "arguments").unwrap();
    assert_eq!(program, "/bin/sh");
    assert_eq!(offset, LENGTH_PREFIX_LEN + program.len());
    let argument = prefixed_string::<String>(&payload, &mut offset, "arguments").unwrap();
    assert_eq!(argument, longest);
    assert_eq!(offset, payload.len());
}

#[test]
fn a_prefixed_string_cut_short_is_truncated() {
    let mut payload = Vec::new();
    push_prefixed(&mut payload, b"/bin/sh");
    for end in 0..payload.len() {
        let mut offset = 0;
        assert_eq!(
            prefixed_string::<String>(&payload[..end], &mut offset, "arguments"),
            Err(truncated()),
            "a payload cut at {end} bytes"
        );
    }
}

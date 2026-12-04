use super::*;
use crate::host::snapshot::tests::Proto;

#[test]
fn root_unit_and_any_framing_are_checked_but_device_bytes_remain_opaque() {
    let unit = Proto::default().text(1, "cpu0").message(
        2,
        Proto::default()
            .text(1, "type.googleapis.com/virt.Cpu")
            .bytes(2, &[0xff, 0x80]),
    );
    let valid = Proto::default()
        .message(1, unit)
        .text(2, "clock")
        .text(2, "cpu0")
        .finish();
    let expected = vec!["clock".into(), "cpu0".into()];
    validate(&valid, &expected).unwrap();
    for bad in [
        vec![0x0a, 0xff], // truncated unit
        Proto::default().text(2, "cpu0").text(2, "clock").finish(),
        Proto::default()
            .message(1, Proto::default().text(1, "cpu0"))
            .text(2, "clock")
            .text(2, "cpu0")
            .finish(),
        Proto::default()
            .message(
                1,
                Proto::default()
                    .text(1, "foreign")
                    .message(2, Proto::default()),
            )
            .text(2, "clock")
            .text(2, "cpu0")
            .finish(),
        Proto::default().some(2, 1).finish(),
    ] {
        assert!(validate(&bad, &expected).is_err(), "{bad:?}");
    }
    assert!(validate(&valid[..valid.len() - 1], &expected).is_err());
}

use super::MacAddress;

#[test]
fn unicast_addresses_round_trip_in_canonical_form() {
    for (text, octets) in [
        ("02:ab:cd:ef:12:34", [2, 0xab, 0xcd, 0xef, 0x12, 0x34]),
        ("00:AB:CD:EF:12:34", [0, 0xab, 0xcd, 0xef, 0x12, 0x34]),
    ] {
        let address = MacAddress::parse(text).unwrap();
        assert_eq!(address, MacAddress::new(octets).unwrap());
        assert_eq!(address.octets(), octets);
        assert_eq!(address.to_string(), text.to_ascii_lowercase());
    }
}

#[test]
fn zero_and_group_addresses_are_not_guest_unicast_addresses() {
    for octets in [[0; 6], [0xff; 6], [1, 0, 0, 0, 0, 1]] {
        assert!(MacAddress::new(octets).is_err(), "{octets:?}");
    }
    for text in [
        "00:00:00:00:00:00",
        "ff:ff:ff:ff:ff:ff",
        "01:00:00:00:00:01",
    ] {
        assert!(MacAddress::parse(text).is_err(), "{text}");
    }
}

#[test]
fn a_mac_needs_exactly_six_two_digit_ascii_hex_octets() {
    for text in [
        "",
        "02:00:00:00:00",
        "02:00:00:00:00:00:00",
        "2:00:00:00:00:01",
        "+2:00:00:00:00:01",
        "02-00-00-00-00-01",
        "02:00:00:00:00:gg",
        "02:00:00:00:00: 1",
        " 2:00:00:00:00:01",
        "02:00:00:00:00:01 ",
        "02:00:00:00:00:\u{e9}1",
    ] {
        assert!(MacAddress::parse(text).is_err(), "{text:?}");
    }
}

#[cfg(feature = "serde")]
#[test]
fn serde_uses_the_canonical_string_and_keeps_validation() {
    let address = MacAddress::parse("02:AB:CD:EF:12:34").unwrap();
    let encoded = serde_json::to_string(&address).unwrap();
    assert_eq!(encoded, r#""02:ab:cd:ef:12:34""#);
    assert_eq!(
        serde_json::from_str::<MacAddress>(&encoded).unwrap(),
        address
    );
    for invalid in [
        r#""00:00:00:00:00:00""#,
        r#""01:00:00:00:00:01""#,
        "[2,0,0,0,0,1]",
    ] {
        assert!(
            serde_json::from_str::<MacAddress>(invalid).is_err(),
            "{invalid}"
        );
    }
}

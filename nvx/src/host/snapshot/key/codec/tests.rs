//! Tests of the canonical encoding of a snapshot key's parts.

use super::*;
use crate::host::snapshot::tests::MIB;

#[test]
fn memory_range_lists_read_back_in_order_and_name_their_truncation() {
    let ranges = [
        MemoryRange {
            start: 0,
            length: 512 * MIB,
        },
        MemoryRange {
            start: 1024 * MIB,
            length: 2 * MIB,
        },
    ];
    let expansion = [MemoryRange {
        start: 512 * MIB,
        length: 512 * MIB,
    }];
    let mut writer = Writer::default();
    write_ranges(&mut writer, &ranges);
    write_ranges(&mut writer, &expansion);
    let bytes = writer.finish();
    let mut reader = Reader::new(&bytes);
    assert_eq!(read_ranges(&mut reader, "the RAM ranges").unwrap(), ranges);
    assert_eq!(
        read_ranges(&mut reader, "the RAM expansion ranges").unwrap(),
        expansion
    );
    reader.finish().unwrap();
    // The count (4 bytes) and the first range (16) fit, but the second range's length does not.
    let mut reader = Reader::new(&bytes[..30]);
    assert_eq!(
        read_ranges(&mut reader, "the RAM ranges")
            .unwrap_err()
            .to_string(),
        "the RAM ranges is truncated"
    );
}

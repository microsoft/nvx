//! The decoders of the resource records of a manifest's machine contract: its memory ranges and
//! memory expansion ranges, its processor topology, its devices and their ranges, and its host
//! attachments, with the check of the devices' order.

use super::{
    AddressSpace, Attachment, Device, DeviceRange, MAX_ATTACHMENT_IDENTITY_LEN, MAX_DEVICE_RANGES,
    Problem, Topology, decode, field_error, invalid, push_bounded,
};

/// Decodes `openvmm.snapshot.SnapshotMemoryRange` into its start, length, and file offset.
pub(super) fn decode_memory_range(data: &[u8]) -> Result<(u64, u64, u64), String> {
    let what = "its memory range";
    let wire = field_error(what);
    let mut range = (0, 0, 0);
    decode(data, what, &[1, 2, 3], &[], |field| {
        let value = field.uint64().map_err(&wire)?;
        match field.number {
            1 => range.0 = value,
            2 => range.1 = value,
            3 => range.2 = value,
            _ => unreachable!("the message refuses unknown fields"),
        }
        Ok(())
    })?;
    Ok(range)
}

/// Decodes `openvmm.snapshot.SnapshotMemoryExpansionRange`, a range that a restore may add, into
/// its start and length: it has no file offset.
pub(super) fn decode_expansion_range(data: &[u8]) -> Result<(u64, u64), String> {
    let what = "its memory expansion range";
    let wire = field_error(what);
    let mut range = (0, 0);
    decode(data, what, &[1, 2], &[], |field| {
        let value = field.uint64().map_err(&wire)?;
        match field.number {
            1 => range.0 = value,
            2 => range.1 = value,
            _ => unreachable!("the message refuses unknown fields"),
        }
        Ok(())
    })?;
    Ok(range)
}

/// Decodes `openvmm.snapshot.SnapshotProcessorTopology`.
pub(super) fn decode_topology(data: &[u8]) -> Result<Topology, String> {
    let what = "its processor topology";
    let wire = field_error(what);
    let mut topology = Topology::default();
    decode(data, what, &[1, 2, 3, 4, 5], &[], |field| {
        match field.number {
            1 => topology.sockets = field.uint32().map_err(&wire)?,
            2 => topology.dies_per_socket = field.uint32().map_err(&wire)?,
            3 => topology.cores_per_die = field.uint32().map_err(&wire)?,
            4 => topology.threads_per_core = field.uint32().map_err(&wire)?,
            5 => topology.apic_ids = field.packed_uint32().map_err(&wire)?,
            _ => unreachable!("the message refuses unknown fields"),
        }
        Ok(())
    })?;
    Ok(topology)
}

/// Decodes `openvmm.snapshot.SnapshotDevice`, the device at `index` of the machine, and returns
/// it with its order.
pub(super) fn decode_device(data: &[u8], index: usize) -> Result<(Device, u32), String> {
    let what = format!("its device {index}");
    let wire = field_error(&what);
    let mut device = Device {
        stable_id: String::new(),
        kind: String::new(),
        state_unit: String::new(),
        transport: String::new(),
        ranges: Vec::new(),
        irq: None,
        feature_banks: Vec::new(),
        queue_count: 0,
        queue_max_sizes: Vec::new(),
    };
    let mut order = 0;
    decode(data, &what, &[1, 2, 3, 4, 6, 7, 8, 9, 10], &[5], |field| {
        match field.number {
            1 => device.stable_id = field.text().map_err(&wire)?.to_owned(),
            2 => device.state_unit = field.text().map_err(&wire)?.to_owned(),
            3 => device.kind = field.text().map_err(&wire)?.to_owned(),
            4 => order = field.uint32().map_err(&wire)?,
            5 => {
                let range = decode_device_range(field.bytes().map_err(&wire)?, index)?;
                push_bounded(
                    &mut device.ranges,
                    range,
                    MAX_DEVICE_RANGES,
                    &format!("the ranges of {what}"),
                )?;
            }
            6 => device.irq = Some(field.uint32().map_err(&wire)?),
            7 => device.transport = field.text().map_err(&wire)?.to_owned(),
            8 => device.feature_banks = field.packed_uint32().map_err(&wire)?,
            9 => device.queue_count = field.uint32().map_err(&wire)?,
            10 => device.queue_max_sizes = field.packed_uint32().map_err(&wire)?,
            _ => unreachable!("the message refuses unknown fields"),
        }
        Ok(())
    })?;
    Ok((device, order))
}

/// Decodes `openvmm.snapshot.SnapshotDeviceRange`, a range of the device at `index`.
pub(super) fn decode_device_range(data: &[u8], index: usize) -> Result<DeviceRange, String> {
    let what = format!("a range of its device {index}");
    let wire = field_error(&what);
    let mut space = String::new();
    let mut range = DeviceRange {
        space: AddressSpace::Mmio,
        start: 0,
        length: 0,
    };
    decode(data, &what, &[1, 2, 3], &[], |field| {
        match field.number {
            1 => space = field.text().map_err(&wire)?.to_owned(),
            2 => range.start = field.uint64().map_err(&wire)?,
            3 => range.length = field.uint64().map_err(&wire)?,
            _ => unreachable!("the message refuses unknown fields"),
        }
        Ok(())
    })?;
    range.space = AddressSpace::parse(&space)
        .ok_or_else(|| format!("{what} is in the unknown address space {space:?}"))?;
    Ok(range)
}

/// Decodes `openvmm.snapshot.SnapshotAttachment`, the host attachment at `index`, which a key does
/// not hold, so that the form of each of its fields is checked, and returns what a restore reads
/// of it.
pub(super) fn decode_attachment(data: &[u8], index: usize) -> Result<Attachment, String> {
    let what = format!("its attachment {index}");
    let wire = field_error(&what);
    let mut attachment = Attachment::default();
    decode(data, &what, &[1, 2, 3, 4, 5, 6, 7, 8], &[], |field| {
        match field.number {
            1 => attachment.stable_id = field.text().map_err(&wire)?.to_owned(),
            4 => attachment.reconnect_policy = field.text().map_err(&wire)?.to_owned(),
            2 => {
                attachment.kind = field.text().map_err(&wire)?.to_owned();
                attachment.is_filesystem = attachment.kind == "virtio-fs";
            }
            5 => attachment.identity_kind = field.text().map_err(&wire)?.to_owned(),
            3 => attachment.required = field.boolean().map_err(&wire)?,
            6 => {
                if field.bytes().map_err(&wire)?.len() > MAX_ATTACHMENT_IDENTITY_LEN {
                    return Err(format!(
                        "{what} has an identity of more than {MAX_ATTACHMENT_IDENTITY_LEN} bytes"
                    ));
                }
                attachment.identity = field.bytes().map_err(&wire)?.to_vec();
            }
            7 => attachment.length = field.uint64().map_err(&wire)?,
            8 => attachment.reconnect_timeout_ms = field.uint64().map_err(&wire)?,
            _ => unreachable!("the message refuses unknown fields"),
        }
        Ok(())
    })?;
    Ok(attachment)
}

/// Checks that the decoded devices `raw` are in their order, and returns them.
pub(super) fn check_order(raw: Vec<(Device, u32)>) -> Result<Vec<Device>, Problem> {
    raw.into_iter()
        .enumerate()
        .map(|(index, (device, order))| {
            if order as usize == index {
                Ok(device)
            } else {
                Err(invalid(format!(
                    "lists device {index} with the order {order}"
                )))
            }
        })
        .collect()
}

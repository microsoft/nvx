//! The canonical encoding of the parts of a [`SnapshotKey`](super::SnapshotKey): its runtime, its
//! machine, and its capture-specific time fields, as [`to_bytes`](super::SnapshotKey::to_bytes)
//! describes them.

use std::net::{Ipv4Addr, Ipv6Addr};

use crate::host::process::BootId;
use crate::host::runtime::{
    ArtifactIdentity, CompatibilityIdentity, Hypervisor, MAX_IDENTITY_LEN, RuntimeIdentity,
};
use crate::host::snapshot::canonical::{CanonicalError, Reader, Writer};
use crate::host::snapshot::manifest::{
    AddressSpace, BlockGeometry, CPUID_ENTRY_LEN, CpuProfile, Device, DeviceRange,
    FILESYSTEM_SLOT_VERSION, HostClock, Interrupts, Ipv6Identity, MAX_COMMAND_LINE_LEN,
    MAX_CPUID_ENTRIES, MAX_DEVICE_RANGES, MAX_DEVICE_WORDS, MAX_DEVICES, MAX_MEMORY_RANGES,
    MAX_PROCESSORS, MAX_TEXT_LEN, Machine, Memory, MemoryRange, Nic, PolicyIdentity, Rates,
    TimeContract, Topology,
};
use crate::host::snapshot::workload::codec as workload_codec;
use crate::host::snapshot::{SnapshotTier, WorkloadSnapshot};

/// Writes the runtime identity `runtime`: its artifacts, then its compatibility.
pub(super) fn write_runtime(writer: &mut Writer, runtime: &RuntimeIdentity) {
    for artifact in [&runtime.openvmm, &runtime.kernel, &runtime.initramfs] {
        writer.text(artifact.as_str());
    }
    writer.text(runtime.compatibility.as_str());
}

/// Reads an artifact identity, which `what` names.
fn read_artifact(reader: &mut Reader<'_>, what: &str) -> Result<ArtifactIdentity, CanonicalError> {
    let text = reader.text(MAX_IDENTITY_LEN, what)?;
    ArtifactIdentity::new(text).map_err(|error| CanonicalError::new(error.message()))
}

/// Reads a runtime identity, as [`write_runtime`] writes it.
pub(super) fn read_runtime(reader: &mut Reader<'_>) -> Result<RuntimeIdentity, CanonicalError> {
    let openvmm = read_artifact(reader, "the OpenVMM identity")?;
    let kernel = read_artifact(reader, "the kernel identity")?;
    let initramfs = read_artifact(reader, "the initramfs identity")?;
    let compatibility = reader.text(MAX_IDENTITY_LEN, "the compatibility identity")?;
    let compatibility = CompatibilityIdentity::new(compatibility)
        .map_err(|error| CanonicalError::new(error.message()))?;
    Ok(RuntimeIdentity::new(
        openvmm,
        kernel,
        initramfs,
        compatibility,
    ))
}

/// Writes a block geometry.
fn write_geometry(writer: &mut Writer, geometry: &BlockGeometry) {
    writer.u64(geometry.length);
    writer.u32(geometry.logical_block_size);
    writer.u32(geometry.physical_block_size);
}

/// Reads a block geometry, which `what` names.
fn read_geometry(reader: &mut Reader<'_>, what: &str) -> Result<BlockGeometry, CanonicalError> {
    Ok(BlockGeometry {
        length: reader.u64(what)?,
        logical_block_size: reader.u32(what)?,
        physical_block_size: reader.u32(what)?,
    })
}

/// Writes a list of memory ranges.
fn write_ranges(writer: &mut Writer, ranges: &[MemoryRange]) {
    writer.list(ranges, |writer, range| {
        writer.u64(range.start);
        writer.u64(range.length);
    });
}

/// Reads a list of memory ranges, which `what` names.
fn read_ranges(reader: &mut Reader<'_>, what: &str) -> Result<Vec<MemoryRange>, CanonicalError> {
    reader.list(MAX_MEMORY_RANGES, what, |reader| {
        Ok(MemoryRange {
            start: reader.u64(what)?,
            length: reader.u64(what)?,
        })
    })
}

/// Appends the capture-specific fields; the complete contract's rates are in the machine prefix.
pub(super) fn write_time(writer: &mut Writer, time: &TimeContract) {
    writer.u64(time.capture_tsc);
    writer.u64(time.capture_utc_ns);
    writer.u64(time.capture_monotonic_ns);
    writer.text(time.host_clock.as_str());
    writer.fixed(&time.host_id);
    writer.fixed(time.boot_id.as_bytes());
    writer.u32(time.lineage);
    writer.option(time.cut_to_anchor_ns.as_ref(), |writer, nanos| {
        writer.u64(*nanos)
    });
}

/// Reads the full capture contract using the compatibility prefix's already-checked rates.
pub(super) fn read_time(
    reader: &mut Reader<'_>,
    rates: Rates,
) -> Result<TimeContract, CanonicalError> {
    let capture_tsc = reader.u64("the capture TSC")?;
    let capture_utc_ns = reader.u64("the capture UTC anchor")?;
    let capture_monotonic_ns = reader.u64("the capture monotonic anchor")?;
    let clock = reader.text(MAX_TEXT_LEN, "the capture host clock")?;
    let host_clock = HostClock::parse(clock).ok_or_else(|| {
        CanonicalError::new(format!("the capture host clock {clock:?} is unknown"))
    })?;
    Ok(TimeContract {
        tsc_frequency_hz: rates.tsc_hz,
        tsc_tolerance_ppm: rates.tolerance_ppm,
        apic_frequency_hz: rates.apic_hz,
        capture_tsc,
        capture_utc_ns,
        capture_monotonic_ns,
        host_clock,
        host_id: reader.fixed("the capturing host identity")?,
        boot_id: BootId::from_bytes(reader.fixed("the capture boot identity")?),
        lineage: reader.u32("the capture lineage")?,
        cut_to_anchor_ns: reader.option("the cut-to-anchor interval", |reader| {
            reader.u64("the cut-to-anchor interval")
        })?,
    })
}

/// Writes the machine `machine`, whose filesystem slot has the tag `tag`, as
/// [`SnapshotKey::to_bytes`](super::SnapshotKey::to_bytes) describes it.
pub(super) fn write_machine(
    writer: &mut Writer,
    machine: &Machine,
    tag: &str,
    workload: Option<&WorkloadSnapshot>,
    complete: bool,
) {
    writer.text(machine.hypervisor.as_str());
    let cpu = &machine.cpu;
    writer.text(&cpu.vendor);
    writer.text(&cpu.generation);
    writer.u32(cpu.revision);
    writer.fixed(&cpu.digest);
    writer.bytes(&cpu.effective_cpuid);
    let topology = &machine.topology;
    for count in [
        topology.sockets,
        topology.dies_per_socket,
        topology.cores_per_die,
        topology.threads_per_core,
    ] {
        writer.u32(count);
    }
    writer.list(&topology.apic_ids, |writer, id| writer.u32(*id));
    writer.u64(machine.rates.tsc_hz);
    writer.u64(machine.rates.apic_hz);
    writer.u32(machine.rates.tolerance_ppm);
    writer.u32(machine.processors);
    writer.u32(machine.boot_processors);
    let memory = &machine.memory;
    writer.u64(memory.boot);
    writer.u64(memory.capacity);
    writer.u64(memory.block_size);
    write_ranges(writer, &memory.ranges);
    write_ranges(writer, &memory.expansion);
    writer.text(&machine.command_line);
    writer.fixed(&machine.command_line_digest);
    write_geometry(writer, &machine.distro);
    if let Some(workload) = workload {
        writer.option(machine.scratch.as_ref(), write_geometry);
        if complete {
            workload_codec::write(writer, workload);
        } else {
            workload_codec::write_header(writer, workload);
        }
    } else if let Some(scratch) = &machine.scratch {
        write_geometry(writer, scratch);
    }
    writer.text(&machine.interrupts.mode);
    writer.u64(machine.interrupts.status_page_start);
    writer.u64(machine.interrupts.status_page_length);
    writer.list(&machine.devices, |writer, device| {
        for text in [
            &device.stable_id,
            &device.kind,
            &device.state_unit,
            &device.transport,
        ] {
            writer.text(text);
        }
        writer.list(&device.ranges, |writer, range| {
            writer.text(range.space.as_str());
            writer.u64(range.start);
            writer.u64(range.length);
        });
        writer.option(device.irq.as_ref(), |writer, irq| writer.u32(*irq));
        writer.list(&device.feature_banks, |writer, bank| writer.u32(*bank));
        writer.u32(device.queue_count);
        writer.list(&device.queue_max_sizes, |writer, size| writer.u32(*size));
    });
    writer.u32(machine.filesystem_slot);
    writer.text(tag);
    writer.option(machine.nic.as_ref(), |writer, nic| {
        writer.text(&nic.profile);
        writer.fixed(&nic.guest_mac);
        writer.fixed(&nic.gateway_mac);
        writer.fixed(&nic.ipv4.octets());
        writer.u8(nic.prefix_length);
        writer.fixed(&nic.gateway.octets());
        writer.option(nic.ipv6.as_ref(), |writer, ipv6| {
            writer.fixed(&ipv6.address.octets());
            writer.u8(ipv6.prefix_length);
            writer.fixed(&ipv6.gateway.octets());
        });
        writer.text(&nic.policy.mode);
        writer.fixed(&nic.policy.digest);
        writer.bool(nic.policy.required);
        writer.u32(nic.policy.encoding_version);
    });
}

/// Reads a machine and the tag of its filesystem slot, as [`write_machine`] writes them, and
/// checks the machine as a manifest's is checked.
pub(super) fn read_machine(
    reader: &mut Reader<'_>,
) -> Result<(Machine, String, Option<WorkloadSnapshot>), CanonicalError> {
    let short = |reader: &mut Reader<'_>, what: &str| -> Result<String, CanonicalError> {
        Ok(reader.text(MAX_TEXT_LEN, what)?.to_owned())
    };
    let backend = short(reader, "the backend")?;
    let hypervisor = backend
        .parse::<Hypervisor>()
        .map_err(|_| CanonicalError::new(format!("the backend {backend:?} is unknown")))?;
    let cpu = CpuProfile {
        vendor: short(reader, "the CPU vendor")?,
        generation: short(reader, "the CPU generation")?,
        revision: reader.u32("the CPU profile revision")?,
        digest: reader.fixed("the CPU profile digest")?,
        effective_cpuid: reader
            .bytes(MAX_CPUID_ENTRIES * CPUID_ENTRY_LEN, "the effective CPUID")?
            .to_vec(),
    };
    let topology = Topology {
        sockets: reader.u32("the sockets")?,
        dies_per_socket: reader.u32("the dies of each socket")?,
        cores_per_die: reader.u32("the cores of each die")?,
        threads_per_core: reader.u32("the threads of each core")?,
        apic_ids: reader.list(MAX_PROCESSORS, "the APIC IDs", |reader| {
            reader.u32("an APIC ID")
        })?,
    };
    let rates = Rates {
        tsc_hz: reader.u64("the TSC rate")?,
        apic_hz: reader.u64("the LAPIC timer rate")?,
        tolerance_ppm: reader.u32("the rate tolerance")?,
    };
    let processors = reader.u32("the processor capacity")?;
    let boot_processors = reader.u32("the processors online at boot")?;
    let boot = reader.u64("the RAM")?;
    let capacity = reader.u64("the RAM capacity")?;
    let block_size = reader.u64("the RAM block size")?;
    let ranges = read_ranges(reader, "the RAM ranges")?;
    let expansion = read_ranges(reader, "the RAM expansion ranges")?;
    let command_line = reader
        .text(MAX_COMMAND_LINE_LEN, "the command line")?
        .to_owned();
    let command_line_digest = reader.fixed("the command line's digest")?;
    let tier = SnapshotTier::command_line(&command_line).map_err(CanonicalError::new)?;
    let distro = read_geometry(reader, "the distro geometry")?;
    let (scratch, workload) = if tier == SnapshotTier::Platform {
        (Some(read_geometry(reader, "the scratch geometry")?), None)
    } else {
        let scratch = reader.option("the scratch geometry", |reader| {
            read_geometry(reader, "the scratch geometry")
        })?;
        (scratch, Some(workload_codec::read(reader, tier)?))
    };
    let interrupts = Interrupts {
        mode: short(reader, "the interrupt delivery mode")?,
        status_page_start: reader.u64("the interrupt-status page")?,
        status_page_length: reader.u64("the interrupt-status page")?,
    };
    let devices = reader.list(MAX_DEVICES, "the devices", |reader| {
        let stable_id = short(reader, "a device ID")?;
        let kind = short(reader, "a device kind")?;
        let state_unit = short(reader, "a device's state unit")?;
        let transport = short(reader, "a device's transport")?;
        let ranges = reader.list(MAX_DEVICE_RANGES, "a device's ranges", |reader| {
            let space = reader.text(MAX_TEXT_LEN, "an address space")?;
            let space = AddressSpace::parse(space).ok_or_else(|| {
                CanonicalError::new(format!("the address space {space:?} is unknown"))
            })?;
            Ok(DeviceRange {
                space,
                start: reader.u64("a device range")?,
                length: reader.u64("a device range")?,
            })
        })?;
        Ok(Device {
            stable_id,
            kind,
            state_unit,
            transport,
            ranges,
            irq: reader.option("a device's interrupt", |reader| {
                reader.u32("a device's interrupt")
            })?,
            feature_banks: reader.list(MAX_DEVICE_WORDS, "a device's features", |reader| {
                reader.u32("a feature bank")
            })?,
            queue_count: reader.u32("a device's queue count")?,
            queue_max_sizes: reader.list(MAX_DEVICE_WORDS, "a device's queue sizes", |reader| {
                reader.u32("a queue size")
            })?,
        })
    })?;
    let filesystem_slot = reader.u32("the filesystem slot version")?;
    let tag = short(reader, "the filesystem tag")?;
    let nic = reader.option("the NIC", |reader| {
        let profile = short(reader, "the network profile")?;
        let guest_mac = reader.fixed("the guest's MAC address")?;
        let gateway_mac = reader.fixed("the gateway's MAC address")?;
        let ipv4 = Ipv4Addr::from(reader.fixed::<4>("the guest's IPv4 address")?);
        let prefix_length = reader.u8("the IPv4 prefix length")?;
        let gateway = Ipv4Addr::from(reader.fixed::<4>("the IPv4 gateway")?);
        let ipv6 = reader.option("the IPv6 identity", |reader| {
            Ok(Ipv6Identity {
                address: Ipv6Addr::from(reader.fixed::<16>("the guest's IPv6 address")?),
                prefix_length: reader.u8("the IPv6 prefix length")?,
                gateway: Ipv6Addr::from(reader.fixed::<16>("the IPv6 gateway")?),
            })
        })?;
        let policy = PolicyIdentity {
            mode: short(reader, "the network policy's mode")?,
            digest: reader.fixed("the network policy's digest")?,
            required: reader.bool("whether the network policy is required")?,
            encoding_version: reader.u32("the network policy's encoding version")?,
        };
        Ok(Nic {
            profile,
            guest_mac,
            gateway_mac,
            ipv4,
            prefix_length,
            gateway,
            ipv6,
            policy,
        })
    })?;
    let machine = Machine {
        hypervisor,
        cpu,
        topology,
        rates,
        processors,
        boot_processors,
        memory: Memory {
            boot,
            capacity,
            block_size,
            ranges,
            expansion,
        },
        command_line,
        command_line_digest,
        distro,
        scratch,
        interrupts,
        devices,
        filesystem_slot,
        nic,
    };
    if let Some(problem) = machine.problem() {
        return Err(CanonicalError::new(format!("the machine {problem}")));
    }
    if machine.filesystem_slot != FILESYSTEM_SLOT_VERSION || tag.is_empty() {
        return Err(CanonicalError::new(
            "the filesystem slot is not the dormant slot of version 1, with a tag",
        ));
    }
    if let Some(workload) = &workload {
        workload
            .projection
            .check_command_line(&machine.command_line)
            .map_err(|error| CanonicalError::new(error.message()))?;
        if workload.projection.network.is_some() != machine.nic.is_some()
            || matches!(
                workload.projection.root.upper,
                crate::host::snapshot::WorkloadUpper::Scratch { .. }
            ) != machine.scratch.is_some()
            || workload.projection.lower.image.length != machine.distro.length
        {
            return Err(CanonicalError::new(
                "the workload projection differs from its machine",
            ));
        }
    }
    Ok((machine, tag, workload))
}

#[cfg(test)]
mod tests;

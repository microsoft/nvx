# The device restore contract

[OpenVMM upstream roadmap](README.md)

microsoft/nvx#1232 asked to agree the contract between a device's restore, its preparation, and its
activation with the authors of microsoft/openvmm#4713 and microsoft/openvmm#4729, drafts since
October 2026, and to record the final architecture here. NVX settled the contract itself, reusing
their designs where they apply. The chain implements it as of position 429, without a new element,
field, or version of any saved state:

- **Restore** runs while the VM is stopped, and is awaited, through upstream's chipset and
  device-worker restore, microsoft/openvmm#4799, after PR09's position 013 checks the exact unit
  inventory. Each device validates its saved state, applies it, and prepares the host resources that
  the state refers to, as virtio-fs reopens the files that the guest held open, so the contract has
  no preparation step apart from the restore. So invalid state, a missing host resource, or a failed
  device worker fails the restore itself, before it reports readiness, even for a VM that stays
  paused. Since positions 428 and 429, a virtio device's validation accepts every queue setting that
  the running transport accepts from the guest, and `DRIVER_OK` refuses the rings that it refuses,
  so the guest's queue settings cannot make the saved state of its devices invalid. A virtio
  device's restore has no effect that the guest sees: it starts no queue, so it admits no host input
  and sends no queue notification, and since position 308 it drives no interrupt line. Position 307
  programs each restored MSI-X vector without delivering, so that a vector delivers to its message
  after the start without the guest programming it again.
- **Start** runs what a restore prepared: each device starts its queues from their restored
  progress, after a legacy virtio-mmio or PCI INTx line goes to its restored level, and the VM
  confirms every device's start, through position 213, before any vCPU runs. The steps that can
  still fail are those that need a live host backend or a running queue, and each fails the start
  instead of being logged and dropped: virtio-net's endpoint creates its queues (position 207), each
  queue builds its wait and its ring, virtio-console checks its restored partial transmission
  against the queue that it starts, and a remote device worker answers the confirmation, which fails
  if the worker has ended (position 310). A failed start stops the devices that started again and
  keeps the state that the stop records: the progress of every queue (position 212), which includes
  the requests that a queue that did start completed before another failed, since the confirmation
  keeps the vCPUs from running but does not undo a device's I/O, and each device's saved private
  state in step with it (positions 306 and 311). It publishes no restore readiness and runs no vCPU,
  so that a later resume retries the start from that state, and a save, where the VM allows one,
  saves it.
- **Stop** releases each queue with its exact progress, which the transport keeps, so that an
  ordinary pause and resume keeps queue progress without a restore, as position 208 tests on both
  transports. A device keeps its host resources across a stop, and releases them as it is removed or
  the VM ends, as after a failed restore; position 208 also tests the removal of a restored device
  before its first start.

Each activation path follows this contract. The first run of a restored VM, paused or not, an
ordinary resume, the resume after a capture, and the start of the units again after a failed save
all go through the confirmed start; a unit that a hot-add adds to a running VM starts through
`start_stopped_units`, which returns the failure; a cold boot starts a device's queues when the
guest sets `DRIVER_OK`, and a queue that cannot start fails `DRIVER_OK`, which resets the device's
status, since the guest already runs; and a microVM refuses a worker restart (PR15's position 058).
Upstream's remote device proxy still panics when its worker ends during a stop, a reset, a poll, or
a teardown; only the TPM uses a remote device worker, and no microVM has one, so the chain leaves
that to upstream.

The chain departs from two upstream drafts, where they would not meet microsoft/nvx#1232 or would
change saved state, and adopts each at the rebase after it lands:

- microsoft/openvmm#4713 reconstructs virtio-net's queues at restore, in a device task parked under
  `TaskControl`, and keeps them across an ordinary pause with a retained pause, separate from the
  stop that releases them. It still creates the host backend's queues at activation, so the chain
  instead validates queue progress at restore and builds the queues at start, where a failure fails
  the confirmed start. The chain has no retained pause: microVM NICs, which have a static identity,
  keep their queue progress through the stop (PR13's position 046). The retained pause of other
  NICs, and the independent ring enable of vhost-user of microsoft/openvmm#4729, stay upstream's.
- microsoft/openvmm#4855 replays the level of every line set after its targets start. The chain
  holds only the virtio transports' level lines until their device starts (position 308).

RestoreVM follows the contract too: microsoft/openvmm#4553's RestoreVM, which the v6.1 rebase took,
restores a standard VM, whose resume callers handle the fallible resume of PR09's position 012, and
refuses a microVM, which restores through CreateVM. microsoft/openvmm#4676, an open upstream pull
request that adds an eager-copy RestoreVM, changes no device contract, so the chain takes it at the
rebase after it lands. No restore-at-start plumbing remains to remove: the v4.0 reorganization
stopped staging device state for activation; see [The v4.0 reorganization](releases/v4.0.md).

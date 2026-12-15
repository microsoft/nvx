# The time-tsc-write scenario's guest (doc/ci.md): writes IA32_TSC, MSR 0x10,
# on CPU 0 through the msr driver, which takes the MSR's index from the file
# offset, 2^40 cycles from zero, and reports the write's exit status and
# errors, and the TSC and boot time read around it. KVM and WHP reject the
# write with #GP, which the driver returns as EIO, and leave the clocks alone;
# on MSHV, whose hypervisor cannot intercept the write, it invalidates the
# reference TSC page, and the kernel panics at its next clock read.
msr=/dev/cpu/0/msr
errors=/tmp/nvx-time-tsc-write.err
tsc() {
    dd if="$msr" bs=8 count=1 skip=2 2>/dev/null | od -An -tu8 | tr -d ' '
}
uptime_before=$(cut -d' ' -f1 /proc/uptime)
tsc_before=$(tsc)
printf '\0\0\0\0\0\1\0\0' | dd of="$msr" bs=8 count=1 seek=2 conv=notrunc 2>"$errors"
status=$?
tsc_after=$(tsc)
uptime_after=$(cut -d' ' -f1 /proc/uptime)
echo "NVX-TIME-TSC-WRITE: status=$status" \
    "error=\"$(tr '\\\n"' '   ' <"$errors")\"" \
    "tsc_before=$tsc_before tsc_after=$tsc_after" \
    "uptime_before=$uptime_before uptime_after=$uptime_after"

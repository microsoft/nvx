# The time-reference-counter scenario's guest (doc/ci.md): reads the Hyper-V
# reference counter, HV_X64_MSR_TIME_REF_COUNT, MSR 0x40000020, which the time
# ABI withholds, on CPU 0 through the msr driver, which takes the MSR's index
# from the file offset and returns a #GP as EIO, and reports the read's exit
# status, errors, and bytes, and the kernel's records of unchecked MSR
# accesses, which the driver's safe read never makes.
errors=/tmp/nvx-time-reference-counter.err
value=/tmp/nvx-time-reference-counter.value
dd if=/dev/cpu/0/msr of="$value" bs=8 count=1 skip=$((0x40000020 / 8)) 2>"$errors"
status=$?
echo "NVX-TIME-REFERENCE-COUNTER: status=$status" \
    "error=\"$(tr '\\\n"' '   ' <"$errors")\"" \
    "bytes=$(wc -c <"$value" | tr -d ' ')" \
    "unchecked=$(dmesg | grep -c 'unchecked MSR access')"

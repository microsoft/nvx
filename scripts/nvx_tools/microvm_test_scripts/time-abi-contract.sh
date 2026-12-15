# The time ABI's contract as the guest's kernel shows it (doc/ci.md): its
# current and available clocksources, whether it marked the TSC unstable for
# running on Hyper-V and read the profile's Hyper-V privileges, and how many
# of its CPUs list the tsc_reliable flag, which the harness checks.
clocksource=/sys/devices/system/clocksource/clocksource0
kernel_log="$(dmesg)"
echo "NVX-TIME-ABI-CONTRACT: current=$(cat "$clocksource/current_clocksource")" \
    "available=\"$(cat "$clocksource/available_clocksource")\"" \
    "tsc_unstable=$(printf '%s\n' "$kernel_log" | grep -c 'Marking TSC unstable due to running on Hyper-V$')" \
    "privileges=$(printf '%s\n' "$kernel_log" | grep -c 'Hyper-V: privilege flags low 0xa60,')" \
    "tsc_reliable=$(grep -cw tsc_reliable /proc/cpuinfo)"

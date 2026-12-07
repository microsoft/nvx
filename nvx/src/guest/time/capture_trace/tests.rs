use super::*;
use crate::guest::time::system::tests::FakeOps;

#[test]
fn disabled_trace_performs_no_log_or_port_operation() {
    let ops = FakeOps::new([]);
    let runtime = super::super::system::Runtime::new(&ops, false);
    runtime.trace("capture.port-write");
    assert!(ops.kernel_log.lock().unwrap().is_empty());
    assert!(ops.console.lock().unwrap().is_empty());
    assert!(ops.output.lock().unwrap().is_empty());
}

#[test]
fn enabled_trace_is_debug_priority_and_keeps_the_console_and_ports_untouched() {
    let ops = FakeOps::new([]);
    Trace {
        enabled: true,
        ..Trace::disabled()
    }
    .record("capture.port-write", 7, &ops);
    let log = ops.kernel_log.lock().unwrap();
    let text = std::str::from_utf8(&log).unwrap();
    assert!(
        text.starts_with("<7>NVX-CAPTURE-PHASE: v=1 component=time phase=capture.port-write pid=")
    );
    assert!(text.ends_with(" generation=7\n"));
    assert!(text.contains(&format!(" utc_ns={}", ops.realtime_ns())));
    assert!(ops.console.lock().unwrap().is_empty());
    assert!(ops.output.lock().unwrap().is_empty());
}

#[test]
fn memory_timing_is_silent_until_finish_and_never_writes_kmsg() {
    let ops = FakeOps::new([]);
    let trace = Trace {
        enabled: true,
        memory: true,
    };
    trace.record("freezer.wait.begin", 3, &ops);
    trace.record("freezer.wait.end", 3, &ops);
    assert!(ops.kernel_log.lock().unwrap().is_empty());
    assert!(ops.console.lock().unwrap().is_empty());
    let mut output = Vec::new();
    flush_records(&mut output);
    let text = String::from_utf8(output).unwrap();
    assert_eq!(text.lines().count(), 2);
    assert!(
        text.lines()
            .next()
            .unwrap()
            .contains("phase=freezer.wait.begin")
    );
    assert!(
        text.lines()
            .last()
            .unwrap()
            .contains("phase=freezer.wait.end")
    );
    assert!(text.contains("timestamp_ns="));
    assert!(text.contains(&format!("utc_ns={}", ops.realtime_ns())));
}
#[test]
fn only_the_explicit_one_value_enables_trace() {
    assert!(requested(Some(OsStr::new("1"))));
    for value in [None, Some(""), Some("0"), Some("true"), Some("01")] {
        assert!(!requested(value.map(OsStr::new)));
    }
}

use super::*;

fn pending_report() -> Value {
    serde_json::json!({
        "schema_version": 1, "instance_id": "ac".repeat(16), "backend": "kvm",
        "outcome": {"operation": "capture", "category": "success", "status_code": 0},
        "network_policy": {
            "status": "not-requested", "status_code": 0, "mode": "none",
            "allow_rule_count": 0, "deny_rule_count": 0, "host_loopback": "none"
        },
        "teardown": TEARDOWN_FIELDS.into_iter().map(|field| (field.to_owned(), Value::Null)).collect::<serde_json::Map<String, Value>>(),
        "retirement": "pending",
        "producer": {"pid": 42, "startTime": 123, "boot": "ac".repeat(16)},
        "a_raw_mono_ns": 1000,
        "raw_directory": {"device": 1, "inode": 2},
        "uppers": {
            "memory.bin": {"device": 1, "inode": 3, "length": 4096},
            "scratch.img": {"device": 1, "inode": 4, "length": 8192}
        }
    })
}

#[test]
fn pending_capture_success_has_unknown_teardown_and_validated_upper_identities() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("outcome.json");
    let report = pending_report();
    fs::write(&path, report.to_string()).unwrap();
    assert_eq!(
        read(&path).unwrap().unwrap(),
        Report {
            category: Some("success".to_owned()),
            status_code: Some(0),
            teardown_complete: None,
        }
    );
    let pending = pending_capture(&report).unwrap().unwrap();
    assert_eq!(pending.producer.pid, 42);
    assert_eq!(pending.a_raw_mono_ns, 1000);
    assert_eq!(pending.raw_directory.pair(), (1, 2));
    assert_eq!(pending.uppers["scratch.img"].pair(), (1, 4));
    assert_eq!(pending.uppers["scratch.img"].length, 8192);
}

#[test]
fn pending_retirement_does_not_depend_on_network_policy_values() {
    for mode in [
        "rules",
        "allow-list",
        "block-list",
        "endpoint",
        "deny-all",
        "allow-all",
        "none",
        "unrelated-policy-mode",
    ] {
        let mut report = pending_report();
        report["network_policy"]["mode"] = Value::String(mode.to_owned());
        report["network_policy"]["status"] = serde_json::json!("informational");
        report["network_policy"]["status_code"] = serde_json::json!(42);
        report["network_policy"]["host_loopback"] = serde_json::json!("informational");
        assert!(pending_capture(&report).unwrap().is_some(), "{mode}");
    }
}

#[test]
fn malformed_pending_reports_cannot_masquerade_as_final_or_sealed_outcomes() {
    for problem in [
        "mixed-teardown",
        "producer",
        "clock",
        "upper",
        "length",
        "field",
        "policy",
    ] {
        let mut report = pending_report();
        match problem {
            "mixed-teardown" => report["teardown"]["vm_stopped"] = Value::Bool(true),
            "producer" => {
                report["producer"]
                    .as_object_mut()
                    .unwrap()
                    .remove("startTime");
            }
            "clock" => report["a_raw_mono_ns"] = serde_json::json!(-1),
            "upper" => {
                report["uppers"]["foreign.img"] = report["uppers"]["memory.bin"].clone();
            }
            "length" => report["uppers"]["memory.bin"]["length"] = serde_json::json!(0),
            "field" => report["log"] = Value::Null,
            "policy" => report["network_policy"]["allow_rule_count"] = Value::Bool(false),
            _ => unreachable!(),
        }
        assert!(pending_capture(&report).is_err(), "{problem}");
    }
}

#[test]
fn reports_are_summarized_without_free_form_fields() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("outcome.json");
    fs::write(
        &path,
        r#"{"schema_version":1,"outcome":{"operation":"managed","category":"success",
               "status_code":0},"teardown":{"workers":true,"memory":true}}"#,
    )
    .unwrap();
    assert_eq!(
        read(&path).unwrap().unwrap(),
        Report {
            category: Some("success".to_owned()),
            status_code: Some(0),
            teardown_complete: Some(true),
        }
    );
    fs::write(&path, r#"{"teardown":{"workers":true,"memory":false}}"#).unwrap();
    assert_eq!(
        read(&path).unwrap().unwrap(),
        Report {
            teardown_complete: Some(false),
            ..Report::default()
        }
    );
}

#[test]
fn missing_reports_are_distinct_from_malformed_or_unreadable_reports() {
    let directory = tempfile::tempdir().unwrap();
    assert!(
        read(&directory.path().join("missing.json"))
            .unwrap()
            .is_none()
    );
    let path = directory.path().join("outcome.json");
    fs::write(&path, b"{ truncated").unwrap();
    let malformed = read(&path).unwrap_err();
    assert_eq!(malformed.kind(), crate::ErrorKind::Io);
    assert!(
        std::error::Error::source(&malformed)
            .unwrap()
            .is::<serde_json::Error>()
    );
    let unreadable = read(directory.path()).unwrap_err();
    assert_eq!(unreadable.kind(), crate::ErrorKind::Io);
    assert!(
        std::error::Error::source(&unreadable)
            .unwrap()
            .is::<std::io::Error>()
    );
}

#[cfg(windows)]
#[test]
fn a_report_opened_without_read_sharing_returns_its_io_error() {
    use std::os::windows::fs::OpenOptionsExt;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("outcome.json");
    fs::write(&path, b"{}").unwrap();
    let held = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&path)
        .unwrap();
    let error = read(&path).unwrap_err();
    assert_eq!(error.kind(), crate::ErrorKind::Io);
    assert!(
        std::error::Error::source(&error)
            .unwrap()
            .is::<std::io::Error>()
    );
    drop(held);
    assert_eq!(read(&path).unwrap(), Some(Report::default()));
}

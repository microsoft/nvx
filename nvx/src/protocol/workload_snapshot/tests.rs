use super::*;

#[test]
fn disabled_and_explicit_empty_hooks_are_distinct() {
    let disabled = WorkloadSnapshotConfig::parse(b"quiet").unwrap();
    assert!(!disabled.enabled);
    assert_eq!(disabled.hook, None);
    assert!(disabled.tokens().unwrap().is_empty());
    let enabled =
        WorkloadSnapshotConfig::parse(b"nvx_workload_snapshots=1 nvx_workload_snapshot_hook=")
            .unwrap();
    assert!(enabled.enabled);
    assert_eq!(enabled.hook.as_deref(), Some(""));
    assert_eq!(
        enabled.tokens().unwrap(),
        ["nvx_workload_snapshots=1", "nvx_workload_snapshot_hook="]
    );
}

#[test]
fn hooks_round_trip_spaces_shell_syntax_and_utf8_without_quoting() {
    for hook in [
        "",
        "printf 'a b\\n'; : \"$HOME\"",
        "echo café",
        &"x".repeat(512),
    ] {
        let config = WorkloadSnapshotConfig {
            enabled: true,
            hook: Some(hook.to_owned()),
        };
        let tokens = config.tokens().unwrap();
        assert!(
            tokens
                .iter()
                .all(|token| !token.contains(char::is_whitespace))
        );
        let command = format!("quiet {} -- {}\n", tokens[1], tokens[0]);
        assert_eq!(
            WorkloadSnapshotConfig::parse(command.as_bytes()).unwrap(),
            config
        );
    }
    assert_eq!(
        WorkloadSnapshotConfig {
            enabled: true,
            hook: Some("true".into()),
        }
        .tokens()
        .unwrap()[1],
        "nvx_workload_snapshot_hook=74727565"
    );
}

#[test]
fn partial_bare_repeated_or_malformed_tokens_are_refused() {
    for line in [
        "nvx_workload_snapshots=1",
        "nvx_workload_snapshot_hook=",
        "nvx_workload_snapshots",
        "nvx_workload_snapshot_hook",
        "nvx_workload_snapshots=0 nvx_workload_snapshot_hook=",
        "nvx_workload_snapshots=true nvx_workload_snapshot_hook=",
        "nvx_workload_snapshots=\"1\" nvx_workload_snapshot_hook=",
        "nvx_workload_snapshots=1 nvx_workload_snapshots=1 nvx_workload_snapshot_hook=",
        "nvx_workload_snapshots=1 nvx_workload_snapshot_hook= nvx_workload_snapshot_hook=",
        "nvx_workload_snapshots=1 nvx_workload_snapshot_hook=abc",
        "nvx_workload_snapshots=1 nvx_workload_snapshot_hook=AB",
        "nvx_workload_snapshots=1 nvx_workload_snapshot_hook=zz",
        "nvx_workload_snapshots=1 nvx_workload_snapshot_hook=00",
        "nvx_workload_snapshots=1 nvx_workload_snapshot_hook=ff",
        "nvx_workload_snapshots=1 nvx_workload_snapshot_hook=true",
        "nvx_workload_snapshots=1 nvx_workload_snapshot_hook=\"\"",
    ] {
        assert!(
            WorkloadSnapshotConfig::parse(line.as_bytes()).is_err(),
            "{line}"
        );
    }
    let oversized = format!(
        "nvx_workload_snapshots=1 nvx_workload_snapshot_hook={}",
        "61".repeat(513),
    );
    assert!(WorkloadSnapshotConfig::parse(oversized.as_bytes()).is_err());
}

#[test]
fn rendering_rejects_missing_or_disabled_hooks_and_invalid_commands() {
    for config in [
        WorkloadSnapshotConfig {
            enabled: true,
            hook: None,
        },
        WorkloadSnapshotConfig {
            enabled: false,
            hook: Some(String::new()),
        },
        WorkloadSnapshotConfig {
            enabled: true,
            hook: Some("a\0b".into()),
        },
        WorkloadSnapshotConfig {
            enabled: true,
            hook: Some("é".repeat(257)),
        },
    ] {
        assert!(config.tokens().is_err(), "{config:?}");
    }
}

//! The scenarios of `nvx download` and of the download that `run` and `sandbox` start
//! themselves, which reach no network: their roots are no Git checkout, or have a `.git` that is
//! no repository, so a download fails before it queries GitHub.

use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use crate::harness::{LAYER, NVX, OPENVMM, Root, SCRATCH, UUID};

/// The files of a test root that a release installs.
const INSTALLED: [&str; 6] = [
    OPENVMM,
    "build/vmlinux",
    "build/initramfs.cpio.gz",
    "build/openvmm.provenance.json",
    "build/vmlinux.provenance.json",
    "build/initramfs.provenance.json",
];

/// Returns a root that is a checkout of NVX, with its `SOURCE-MANIFEST.json` and a `.git` that is
/// no repository, without the files of `removed`.
fn checkout(removed: &[&str]) -> Root {
    let root = Root::new();
    root.write("SOURCE-MANIFEST.json", "{}\n");
    fs::create_dir(root.below(".git")).unwrap();
    for relative in removed {
        root.remove(relative);
    }
    root
}

/// Asserts that no download left its staging directory in the root's `build/`.
fn assert_no_staging(root: &Root) {
    let Ok(entries) = fs::read_dir(root.below("build")) else {
        return;
    };
    for entry in entries {
        let name = entry.unwrap().file_name();
        assert!(
            !name.to_string_lossy().starts_with(".nvx-download-"),
            "{name:?}"
        );
    }
}

#[test]
fn run_downloads_the_release_of_a_checkout_without_artifacts() {
    let root = checkout(&INSTALLED);
    for arguments in [
        vec!["run", "--dry-run"],
        vec!["sandbox", "run", "--layer", LAYER, "--scratch", SCRATCH],
    ] {
        let outcome = root.nvx(&arguments);
        assert_eq!(outcome.status, Some(1), "{}", outcome.describe());
        assert!(outcome.stdout.is_empty(), "{}", outcome.describe());
        let stderr = outcome.stderr();
        let lines: Vec<&str> = stderr.lines().collect();
        assert_eq!(lines.len(), 2, "{}", outcome.describe());
        assert_eq!(
            lines[0],
            format!(
                ">> {} holds no NVX artifacts, so nvx downloads its release; set \
                 NVX_AUTO_DOWNLOAD=0 to skip that",
                root.text()
            ),
        );
        assert!(
            lines[1].starts_with(
                "error[unavailable]: download needs a Git checkout to find its release: "
            ),
            "{}",
            outcome.describe()
        );
        assert_no_staging(&root);
    }
}

#[test]
fn run_downloads_before_checking_mount_sources_that_installation_can_create() {
    for source in ["build", "build/vmlinux"] {
        let root = checkout(&INSTALLED);
        fs::remove_dir(root.below("build")).unwrap();
        let mount = format!("/workspace,{},ro", root.below(source).display());
        let outcome = root.nvx(&["run", "--dry-run", "--mount", &mount]);
        assert_eq!(outcome.status, Some(1), "{}", outcome.describe());
        assert!(outcome.stdout.is_empty(), "{}", outcome.describe());
        let stderr = outcome.stderr();
        assert!(
            stderr.lines().last().unwrap().starts_with(
                "error[unavailable]: download needs a Git checkout to find its release: "
            ),
            "{}",
            outcome.describe()
        );
        assert!(
            outcome.stderr().contains("holds no NVX artifacts"),
            "{}",
            outcome.describe()
        );
        assert_no_staging(&root);
    }
}

#[test]
fn run_downloads_nothing_over_some_artifacts() {
    let root = checkout(&["build/vmlinux"]);
    let before = root.snapshot();
    for arguments in [
        vec!["run", "--dry-run"],
        vec!["sandbox", "run", "--layer", LAYER, "--scratch", SCRATCH],
    ] {
        let outcome = root.nvx(&arguments);
        assert_eq!(outcome.status, Some(1), "{}", outcome.describe());
        assert!(outcome.stdout.is_empty(), "{}", outcome.describe());
        let stderr = outcome.stderr();
        let lines: Vec<&str> = stderr.lines().collect();
        assert_eq!(lines.len(), 2, "{}", outcome.describe());
        let kernel = root.below("build/vmlinux");
        assert!(
            lines[0].starts_with(&format!(
                "warning: {} does not exist, but {} holds other NVX artifacts, such as ",
                kernel.display(),
                root.text()
            )) && lines[0].ends_with("`nvx download`"),
            "{}",
            outcome.describe()
        );
        assert!(
            lines[1].starts_with("error[artifact-missing]: ")
                && lines[1].ends_with(&format!("{}", kernel.display())),
            "{}",
            outcome.describe()
        );
        // The command reads the checkout under the lock of its downloads, whose file it creates.
        let mut after = root.snapshot();
        assert!(after.remove("build/.nvx-download.lock").is_some());
        assert_eq!(after, before, "{arguments:?}");
    }
}

#[cfg(unix)]
#[test]
fn run_warns_on_one_line_of_a_checkout_whose_name_holds_a_line_break() {
    // The warning names the checkout's paths with their line breaks printed as `\n`, as the error
    // after it does, so that no line of the warning reads as an error of its own.
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("checkout\nerror[sandbox-busy]: forged");
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::write(root.join("SOURCE-MANIFEST.json"), "{}\n").unwrap();
    fs::create_dir(root.join("build")).unwrap();
    fs::write(root.join("build/vmlinux"), "").unwrap();
    let output = Command::new(NVX)
        .arg("--root")
        .arg(&root)
        .args(["run", "--dry-run"])
        .current_dir(parent.path())
        .env_remove("NVX_OPENVMM")
        .env_remove("NVX_AUTO_DOWNLOAD")
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    let escaped = |path: &Path| path.display().to_string().replace('\n', "\\n");
    let openvmm = escaped(&root.join("openvmm/target/release/openvmm"));
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(lines.len(), 2, "{stderr}");
    assert!(
        lines[0].starts_with(&format!(
            "warning: {openvmm} does not exist, but {} holds other NVX artifacts, such as ",
            escaped(&root)
        )) && lines[0].ends_with("`nvx download`"),
        "{stderr}"
    );
    assert!(
        lines[1].starts_with("error[artifact-missing]: ") && lines[1].ends_with(&openvmm),
        "{stderr}"
    );
}

#[test]
fn commands_download_nothing_for_options_that_they_refuse() {
    // A command with options that it refuses reports the missing artifact first, as in any other
    // root, without the download that would provide it, and leaves the checkout as it is.
    for arguments in [
        vec!["run", "--dry-run", "--mount-owner", "vmm"],
        vec!["run", "--dry-run", "--cmdline", "nvx_mode=invalid"],
        vec!["run", "--dry-run", "--mount", "/etc,{root/build},ro"],
        vec![
            "run",
            "--dry-run",
            "--mount",
            "/a,{root/build},ro",
            "--mount",
            "/b,{root/build},ro",
            "--mount-deny",
            "relative",
        ],
        vec![
            "sandbox",
            "run",
            "--layer",
            LAYER,
            "--scratch",
            SCRATCH,
            "--cmdline",
            "nvx_sandbox=0",
        ],
        // A balanced quote passes the plan, but not the managed command line of the launch.
        vec![
            "sandbox",
            "run",
            "--layer",
            LAYER,
            "--scratch",
            SCRATCH,
            "--cmdline",
            "a=\"b c\"",
        ],
    ] {
        let root = checkout(&INSTALLED);
        let before = root.snapshot();
        let outcome = root.nvx(&arguments);
        outcome.assert_error("artifact-missing", &["OpenVMM"]);
        // A command reads the checkout under the lock of downloads, whose file it creates.
        let mut after = root.snapshot();
        after.remove("build/.nvx-download.lock");
        assert_eq!(after, before, "{arguments:?}");
    }
}

#[test]
fn a_cold_run_downloads_nothing_for_a_share_of_its_vm_directory() {
    // The VM directory lies in the temporary directory, so a share of that directory is refused
    // before the download that would install the missing artifacts.
    let root = checkout(&INSTALLED);
    fs::create_dir(root.below("temporary")).unwrap();
    let before = root.snapshot();
    let outcome = root.nvx_with(
        &["run", "--dry-run", "--mount", "/data,{root/temporary}"],
        &[
            ("TMPDIR", "{root/temporary}"),
            ("TMP", "{root/temporary}"),
            ("TEMP", "{root/temporary}"),
        ],
    );
    outcome.assert_error("artifact-missing", &["OpenVMM"]);
    let mut after = root.snapshot();
    after.remove("build/.nvx-download.lock");
    assert_eq!(after, before);
}

#[test]
fn restores_download_nothing_for_snapshots_that_they_cannot_open() {
    // A restore refuses a raw OpenVMM snapshot, and opens its snapshot's store, before it reads
    // anything else: one that it cannot open fails it before the download that a provision of
    // its sandbox would make, and leaves the checkout as it was.
    for (arguments, code) in [
        (vec!["run", "--restore-snapshot", "missing"], "unsupported"),
        (
            vec![
                "run",
                "--restore-snapshot",
                "base",
                "--store-dir",
                "store",
                "--state-dir",
                "state",
            ],
            "not-found",
        ),
    ] {
        let root = checkout(&INSTALLED);
        let before = root.snapshot();
        let outcome = root.nvx(&arguments);
        outcome.assert_error(code, &[]);
        assert_eq!(root.snapshot(), before, "{arguments:?}");
    }
}

#[test]
fn provision_and_deprovision_need_no_artifact_root() {
    // A provision runs no artifact, and checks its shares against the artifacts only where it
    // finds them, and a deprovision of a sandbox that records no launch reads none, so both
    // succeed where nvx finds no artifact root: from an executable outside any release or
    // checkout, without --root.
    let root = Root::new();
    let elsewhere = tempfile::tempdir().unwrap();
    let executable = elsewhere.path().join(Path::new(NVX).file_name().unwrap());
    #[cfg(unix)]
    {
        // Concurrent forks of this test process must inherit no writable executable.
        let copied = Command::new("cp")
            .arg("-p")
            .arg(NVX)
            .arg(&executable)
            .output()
            .unwrap();
        assert!(
            copied.status.success(),
            "cannot copy the executable: {}",
            String::from_utf8_lossy(&copied.stderr)
        );
    }
    #[cfg(windows)]
    fs::copy(NVX, &executable).unwrap();
    let nvx = |arguments: &[String]| {
        let output = Command::new(&executable)
            .args(arguments)
            .env_remove("NVX_OPENVMM")
            .env_remove("NVX_AUTO_DOWNLOAD")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{arguments:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let mut provision: Vec<String> = crate::provision(&root, "state", "")
        .iter()
        .map(|argument| root.expand(argument))
        .collect();
    provision.extend(["--mount".to_owned(), root.expand("/data,{root/share}")]);
    nvx(&provision);
    nvx(&crate::lifecycle("deprovision", &root, "state"));
    assert!(!root.below("state").exists());
}

#[test]
fn provision_reads_a_packaged_layer_once_no_download_replaces_it() {
    // A download that holds the lock may be replacing the packaged distro layer, so a provision
    // reads the layer and records the sandbox only once the download is over, and the start that
    // follows finds the layer that the provision recorded.
    let root = checkout(&[]);
    let layer = "build/ubuntu-distro.erofs";
    root.write(layer, "distro\n");
    root.write("build/.nvx-download.lock", "");
    let download = fs::File::open(root.below("build/.nvx-download.lock")).unwrap();
    download.lock().unwrap();
    let arguments = crate::provision_layer(&root, "state", &root.below(layer), "");
    std::thread::scope(|scope| {
        let provision = scope.spawn(|| root.nvx(&arguments));
        std::thread::sleep(Duration::from_secs(1));
        assert!(
            !provision.is_finished(),
            "the provision did not wait for the download"
        );
        let replacement = root.below("build/.ubuntu-distro.erofs.new");
        fs::write(&replacement, "distro\n").unwrap();
        fs::rename(&replacement, root.below(layer)).unwrap();
        drop(download);
        let outcome = provision.join().unwrap();
        assert_eq!(outcome.status, Some(0), "{}", outcome.describe());
    });
    for operation in ["start", "stop", "deprovision"] {
        let outcome = root.nvx(&crate::lifecycle(operation, &root, "state"));
        assert_eq!(outcome.status, Some(0), "{}", outcome.describe());
    }
}

#[test]
fn sandbox_run_reads_a_packaged_layer_once_no_download_replaces_it() {
    // A download that holds the lock may be replacing the packaged distro layer, so a run reads
    // the layer only once the download is over, rather than find, once it is over, that the
    // download replaced the layer that it had read.
    let root = checkout(&[]);
    let layer = "build/ubuntu-distro.erofs";
    root.write(layer, "distro\n");
    root.write("build/.nvx-download.lock", "");
    let download = fs::File::open(root.below("build/.nvx-download.lock")).unwrap();
    download.lock().unwrap();
    let spec = format!("distro,{{root/{layer}}},{UUID}");
    let arguments = [
        "sandbox",
        "run",
        "--layer",
        spec.as_str(),
        "--scratch",
        SCRATCH,
        "--entrypoint",
        "/bin/sh",
        "--arg=-c",
        "--arg",
        "exit 7",
    ];
    std::thread::scope(|scope| {
        let run = scope.spawn(|| root.nvx(&arguments));
        std::thread::sleep(Duration::from_secs(1));
        assert!(!run.is_finished(), "the run did not wait for the download");
        // The download replaces the layer as an installation does: with another file, here of
        // the same content.
        let replacement = root.below("build/.ubuntu-distro.erofs.new");
        fs::write(&replacement, "distro\n").unwrap();
        fs::rename(&replacement, root.below(layer)).unwrap();
        drop(download);
        let outcome = run.join().unwrap();
        assert_eq!(outcome.status, Some(7), "{}", outcome.describe());
    });
}

#[test]
fn stop_reads_the_artifacts_once_no_download_replaces_them() {
    // A stop reads the runtime identity of the artifacts, which a download that holds the lock
    // may be replacing, so it waits for the download, without downloading anything itself.
    let root = checkout(&[]);
    let outcome = root.nvx(&crate::provision(&root, "state", ""));
    assert_eq!(outcome.status, Some(0), "{}", outcome.describe());
    let outcome = root.nvx(&crate::lifecycle("start", &root, "state"));
    assert_eq!(outcome.status, Some(0), "{}", outcome.describe());
    let download = fs::File::open(root.below("build/.nvx-download.lock")).unwrap();
    download.lock().unwrap();
    std::thread::scope(|scope| {
        let stop = scope.spawn(|| root.nvx(&crate::lifecycle("stop", &root, "state")));
        std::thread::sleep(Duration::from_secs(1));
        assert!(
            !stop.is_finished(),
            "the stop did not wait for the download"
        );
        drop(download);
        let outcome = stop.join().unwrap();
        assert_eq!(outcome.status, Some(0), "{}", outcome.describe());
    });
    let outcome = root.nvx(&crate::lifecycle("deprovision", &root, "state"));
    assert_eq!(outcome.status, Some(0), "{}", outcome.describe());
}

#[test]
fn start_downloads_the_release_of_a_checkout_without_artifacts() {
    // A provision runs no artifact, so it needs none.
    let root = checkout(&[]);
    let outcome = root.nvx(&crate::provision(&root, "state", ""));
    assert_eq!(outcome.status, Some(0), "{}", outcome.describe());
    for relative in INSTALLED {
        root.remove(relative);
    }
    let outcome = root.nvx(&crate::lifecycle("start", &root, "state"));
    assert_eq!(outcome.status, Some(1), "{}", outcome.describe());
    let stderr = outcome.stderr();
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(lines.len(), 2, "{}", outcome.describe());
    assert!(
        lines[0].starts_with(&format!(">> {} holds no NVX artifacts", root.text())),
        "{}",
        outcome.describe()
    );
    assert!(
        lines[1]
            .starts_with("error[unavailable]: download needs a Git checkout to find its release: "),
        "{}",
        outcome.describe()
    );
    assert_no_staging(&root);
}

#[test]
fn start_keeps_downloads_out_until_its_vm_is_ready() {
    // A download would take the lock alone, which the start holds shared from the moment it
    // reads the artifacts until the VM that it launched on them is ready, which the fake OpenVMM
    // delays.
    let root = checkout(&[]);
    let outcome = root.nvx(&crate::provision(&root, "state", "fake_boot_delay_ms=3000"));
    assert_eq!(outcome.status, Some(0), "{}", outcome.describe());
    let lock = root.below("build/.nvx-download.lock");
    let held = || {
        fs::File::open(&lock)
            .is_ok_and(|file| matches!(file.try_lock(), Err(fs::TryLockError::WouldBlock)))
    };
    std::thread::scope(|scope| {
        let start = scope.spawn(|| root.nvx(&crate::lifecycle("start", &root, "state")));
        let mut seen = false;
        while !seen && !start.is_finished() {
            seen = held();
            std::thread::sleep(Duration::from_millis(10));
        }
        let outcome = start.join().unwrap();
        assert_eq!(outcome.status, Some(0), "{}", outcome.describe());
        assert!(seen, "the start held no lock of the downloads");
    });
    // The running VM holds none, so a download proceeds once the start has ended.
    let deadline = Instant::now() + Duration::from_secs(30);
    while held() {
        assert!(Instant::now() < deadline, "the lock stayed held");
        std::thread::sleep(Duration::from_millis(10));
    }
    let outcome = root.nvx(&crate::lifecycle("stop", &root, "state"));
    assert_eq!(outcome.status, Some(0), "{}", outcome.describe());
    let outcome = root.nvx(&crate::lifecycle("deprovision", &root, "state"));
    assert_eq!(outcome.status, Some(0), "{}", outcome.describe());
}

#[test]
fn the_variable_turns_downloads_off_with_0() {
    let root = checkout(&INSTALLED);
    let outcome = root.nvx_with(&["run", "--dry-run"], &[("NVX_AUTO_DOWNLOAD", "0")]);
    outcome.assert_error("artifact-missing", &["OpenVMM", root.text()]);
    for value in ["no", "true"] {
        let outcome = root.nvx_with(&["run", "--dry-run"], &[("NVX_AUTO_DOWNLOAD", value)]);
        outcome.assert_error(
            "unsupported",
            &["NVX_AUTO_DOWNLOAD must be 0 or 1", &format!("{value:?}")],
        );
    }
    // A checkout that holds its artifacts never reads the variable.
    let root = checkout(&[]);
    let outcome = root.nvx_with(&["run", "--dry-run"], &[("NVX_AUTO_DOWNLOAD", "no")]);
    assert_eq!(outcome.status, Some(0), "{}", outcome.describe());
}

#[test]
fn roots_that_are_no_git_checkout_download_nothing() {
    let root = Root::new();
    for relative in INSTALLED {
        root.remove(relative);
    }
    root.write("SOURCE-MANIFEST.json", "{}\n");
    let outcome = root.nvx(&["run", "--dry-run"]);
    outcome.assert_error("artifact-missing", &["OpenVMM"]);
    // Nor does `artifacts`, which runs nothing.
    let root = checkout(&INSTALLED);
    let outcome = root.nvx(&["artifacts"]);
    outcome.assert_success();
    assert_no_staging(&root);
}

#[test]
fn download_installs_into_git_checkouts_of_nvx_alone() {
    let root = Root::new();
    let outcome = root.nvx(&["download"]);
    outcome.assert_error(
        "unavailable",
        &["is not an NVX repository checkout", "SOURCE-MANIFEST.json"],
    );
    root.write("SOURCE-MANIFEST.json", "{}\n");
    let outcome = root.nvx(&["download"]);
    outcome.assert_error(
        "unavailable",
        &["download needs a Git checkout to find its release"],
    );
    assert_no_staging(&root);
    root.write("bin/openvmm{exe}", "openvmm\n");
    let outcome = root.nvx(&["download"]);
    outcome.assert_error(
        "unsupported",
        &[
            "download installs a release into a repository checkout",
            "extracted release",
        ],
    );
}

#[test]
fn download_installs_the_packages_of_this_host() {
    let root = checkout(&[]);
    let (other, host) = if cfg!(windows) {
        ("kvm", "windows")
    } else {
        ("whp", "linux")
    };
    let outcome = root.nvx(&["download", "--hypervisor", other]);
    outcome.assert_error(
        "unsupported",
        &[&format!("{other} is not supported on {host}")],
    );
}

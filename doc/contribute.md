# Contributing

NVX takes contributions as pull requests to the `dev` branch of
[microsoft/nvx](https://github.com/microsoft/nvx). This guide covers the
workflow, the conventions that reviewers expect, the quality gates, test
ownership, the layout and expectations of tests, and how OpenVMM changes
reach NVX.
Report a bug with the
[Bug report](https://github.com/microsoft/nvx/issues/new?template=bug-report.yml)
issue form, propose a feature or an enhancement with the
[Feature request](https://github.com/microsoft/nvx/issues/new?template=feature-request.yml)
issue form, and report security vulnerabilities as
[SECURITY.md](../SECURITY.md) describes, never in a public issue. A feature
request needs only the problem and its use case. Agree its scope, and any
design that it needs, with the maintainers before implementing it; they mark
a request `feature-accepted` once its scope and design are agreed.

## Workflow

1. Clone the repository with its OpenVMM submodule and run
   `scripts/nvx.py verify`, as [Setup](setup.md#initialize) describes.
2. Create a topic branch from `dev`.
3. Make the change with its tests and documentation, then run the
   [quality gates](#quality-gates) and [tests](#test-ownership) that cover it.
4. Open a pull request against `dev` as a [draft or ready for
   review](#draft-or-ready).
5. Address the review until the pull request meets the merge rules below.
6. Queue the pull request, or ask a maintainer to, with
   `gh pr merge NUMBER` or **Merge when ready** on its page.

Branch rules on `dev` require a maintainer's approval of the pull request's
most recent push, from someone other than its pusher, every review thread
resolved, and a passing `Required status check`, the CI job that confirms
that every job the change schedules succeeded. Copilot reviews every push,
drafts included. Pull requests merge through GitHub's merge queue, which runs
`Required status check` again on the pull request merged into the latest
`dev` before it merges it (see [Merge queue](ci.md#merge-queue)), and with a
merge commit, so every commit on the branch lands in `dev`; give each one a
subject that follows the [conventions](#commits-and-pull-requests).

CI runs the jobs that need the OpenVMM deploy key or a hypervisor runner,
including the NVX CLI tests, only for pushes, merge groups, scheduled and
manually dispatched full runs, and same-repository pull requests. A pull
request from a fork runs the remaining GitHub-hosted checks, and a maintainer
stages it on a `microsoft/nvx` branch to run the rest; see
[Job graph and runner capacity](ci.md#job-graph-and-runner-capacity). A merge
group runs in `microsoft/nvx` whatever repository its pull requests come from,
though, so queueing a fork's pull request runs its code, its workflow included,
with the deploy key and on the hypervisor runners before it merges; see
[Merge queue](ci.md#merge-queue).

## Commits and pull requests

| Item | Convention |
| --- | --- |
| Commit subject | `area: summary`, where `area` is the component, command, or directory that changes, such as `doc`, `ci`, `guest`, `sandbox`, or `openvmm`. Start the summary with a lowercase imperative verb and omit the trailing period: `ci: run each OpenVMM suite only when its inputs change`. |
| Commit body | What changed and why, when the subject does not say enough. |
| Pull request title | The commit subject of a single-commit pull request; otherwise a summary in the same form. |
| Pull request body | The sections of the [pull request template](../.github/pull_request_template.md): **What does this pull request change?**, **Why is this change needed?**, **How was this change validated?**, with the checks that you ran and the gates that you leave to CI, such as backends that you could not test, and **Checklist**. Add **Changes to existing tests** when `check_test_changes.py` lists any, and **OpenVMM pin** when the `openvmm` gitlink moves. |
| Issue references | Every pull request references an issue of this repository on the first line of its description: `Closes #N` or `Fixes #N` when it completes the issue, and `Part of #N` or `Refs #N` otherwise. When no issue covers the change, open one first. The [Issue link](ci.md#issue-link) workflow labels a pull request that references none `needs-issue`; a maintainer labels one that needs none, such as a release pin of the OpenVMM chain, `no-issue`. |
| Review threads | Reply with the commit that addresses the comment, or with the evidence that no change is needed, then resolve the thread once the pull request's head holds that outcome. `scripts/pr_threads.py` lists the threads, and checks each reply and resolution. |

Leave the performance histories in `data/*.csv` to CI: successful `dev`
pushes record their results, and the nightly full run appends them.

## Dependency updates

[Dependabot](../.github/dependabot.yml) proposes version updates for GitHub
Actions in the workflows and composite actions, Python packages in
`requirements-dev.txt` and `scripts/setup/azure/requirements.txt`, and Rust
dependencies in `nvx/Cargo.lock`. The configuration takes effect when it
reaches `dev`. It checks on Mondays at 09:00 UTC for Actions, 10:00 UTC for
Python, and 11:00 UTC for Rust, and waits seven days after a routine release
before proposing it.

Each ecosystem allows one open version-update pull request, three in total.
Minor and patch updates are grouped within each ecosystem; major updates
remain separate. An open pull request occupies its ecosystem's slot until
it closes or merges. Security updates remain enabled and use GitHub's
separate limits, without the routine-update cooldown. The limit bounds open
version-update pull requests, not CI runs: follow-up pushes and merge groups
can run CI again, and Rust dependency updates can rebuild guest artifacts.

Review a bot's release notes, dependency diff, and CI results rather than
expecting it to fill the [pull request template](../.github/pull_request_template.md).
For Actions, check the release and commit together as
[Action references](ci.md#action-references) describes, including the runner
requirements of a major release. Review references that should move together
without removing intentional differences between workflows. Rust updates
are lockfile-only: direct and indirect dependencies may move within the
existing requirements, but changing those requirements or the minimum
supported Rust or Python version remains a separate decision.

A maintainer supplies any follow-up commits an update needs, such as fixes
for new Ruff or Pyright findings, and reruns the affected checks. Do not
weaken checks merely to accept an update. When a change to CI test wiring
receives `tests-modified`, add **Changes to existing tests** to the pull
request body and explain the listed changes, even when only an action
version changed; see [Changes to existing tests](#changes-to-existing-tests).
The label calls for review, not an exemption for bot updates. Reviewers
approve updates and merge them through the [merge queue](ci.md#merge-queue);
nothing approves or merges them automatically.

A merged change to `nvx/Cargo.lock` can cause the next successful applicable
nightly full run to publish a new preview version of the `nvx` crate, even
without a Rust source change; see [crates.io releases](ci.md#cratesio-releases).
If an update must wait, record the version, reason, and condition for
reconsidering it in the pull request or a linked issue. Close a deferred
pull request when appropriate to free its slot, and use an explicit
Dependabot ignore rule for a deliberate exclusion that must persist.

Dependencies that move with other build inputs stay outside Dependabot:

- Update Rust through the coordinated [Rust toolchain](ci.md#rust-toolchain)
  process, including runner preparation before moving the pin.
- Update OpenVMM through [pin promotion](#pin-promotion).
- Update Docker base images with their related inputs: the Rust builder
  follows the toolchain pin, and an Azure Linux image change also updates
  its package lock and source manifest.
- Update the checksummed setup tools through
  [Tool versions](../scripts/setup/README.md#tool-versions).
- Update the shell-linter image pins explicitly in
  [check-quality](../.github/actions/check-quality/action.yml), with review
  of the resulting lint changes.

## Draft or Ready

CI runs for a pull request, whatever its base, when it is opened, reopened,
pushed to, or marked ready for review, and skips its lint, build, and test
jobs while the pull request is a draft. A pull request stacked on another's
branch gets its own checks and keeps them when GitHub retargets it to `dev`
(see [Stacked pull requests](ci.md#stacked-pull-requests)). A new push cancels
the pull request's run in progress; converting it back to a draft does not. A
ready pull request that changes more than documentation runs the hypervisor
jobs that its changes select on the shared self-hosted KVM, MSHV, and WHP
runner pools, so:

- Open a **Draft** when the change touches more than documentation and has
  not yet passed the [quality gates](#quality-gates) and
  [tests](#test-ownership) that cover it. Mark it ready once it has.
- Open it **Ready** otherwise. A documentation-only change, in which every
  path is under `doc/` or ends in `.md`, skips the guest artifacts, the
  OpenVMM builds, and every hypervisor job; see
  [Change classification](ci.md#change-classification).

## Quality gates

CI runs these checks on GitHub-hosted runners. Run the ones that cover your
change before you push. `python3 scripts/local_gates.py --base origin/dev`
lists the gates that a change selects, with the commands of the actions
below; add `--run` to run them. For individual Python, shell, and
documentation commands, see [Local quality checks](#local-quality-checks).

| Code | Checks | Definition |
| --- | --- | --- |
| Python in `scripts/` and `.github/specula/` | Ruff lint and format with 88-column lines, Pyright in strict mode over `scripts/` against Linux and Windows APIs, and the Specula wiring tests. The code targets Python 3.10. | [check-quality](../.github/actions/check-quality/action.yml), [pyproject.toml](../pyproject.toml) |
| Guest, setup, and CI shell scripts | ShellCheck, and shfmt with four-space indentation and indented `case` branches. Scripts are POSIX `sh` unless check-quality checks them as Bash. | [check-quality](../.github/actions/check-quality/action.yml) |
| `scripts/setup/setup-windows-whp.ps1` and the scripts of `scripts/setup/azure/windows/` | PowerShell syntax | [check-quality](../.github/actions/check-quality/action.yml) |
| Markdown files and `doc/` paths | Every relative link and image in a tracked Markdown file resolves to a tracked file, and every anchor to a heading slug that GitHub generates, ignoring code. Every `doc/` path that a tracked file mentions resolves too, except the test fixtures that `DOC_PATH_FIXTURES` lists. | [check-quality](../.github/actions/check-quality/action.yml), [check_markdown_links.py](../scripts/check_markdown_links.py) |
| Tests | Every test lives in a test file, and production files hold only the test hooks that the allowlist allows; see [Test layout](#test-layout) | [check-quality](../.github/actions/check-quality/action.yml), [check_test_layout.py](../scripts/check_test_layout.py) |
| `kernel/config-microvm` | Every setting of the kernel feature inventory holds, and every other symbol that the configuration sets is recorded in `kernel/config-microvm.derived`; see [Kernel configuration](build.md#kernel-configuration) | [check-quality](../.github/actions/check-quality/action.yml), [`check-kernel-config`](usage.md#check-kernel-config) |
| `nvx/` | rustfmt, Clippy and rustdoc with warnings denied, Clippy also for the `serde`, `agent`, `cli` and `testing` features alone, tests, the minimum supported Rust version, a macOS check, the public API against its snapshots in `nvx/public-api/`, and, through `nvx.py`, the musl lint, tests, build, digest manifest, and static-ELF check of the guest binaries; see [Rust crates](ci.md#rust-crates) | [check-nvx](../.github/actions/check-nvx/action.yml), [public_api.py](../scripts/public_api.py) |
| NVX CLI | Compiles `scripts/`, runs every `scripts/test_*.py` module and the tests of the skills' scripts, and checks command help, on Linux and Windows, and compares the copies of OpenVMM's protocol vectors in `nvx/tests/vectors/openvmm/`, and of the identities of its built-in CPU profiles in `nvx/src/host/cli/cpu_generations.json`, with the submodule's files | [validate-nvx](../.github/actions/validate-nvx/action.yml), [ci.yml](../.github/workflows/ci.yml) |

check-quality names each shell script that it checks, and a CLI test fails
unless validate-nvx runs every `scripts/test_*.py` module on both operating
systems, so add a new script or test module to those lists. On Windows, two
CI jobs share the unit tests in two halves, so add a new test module at the
end of the Linux list and of the second half (see
[Windows CLI test shards](ci.md#windows-cli-test-shards)).

A change to the public API of `nvx` updates its snapshots in
`nvx/public-api/`, which list it on Linux and on Windows, so that the
change shows in the pull request's diff. The first command checks the
snapshots, as the `nvx` job does on Linux, and the second rewrites them:

```bash
python3 scripts/public_api.py
python3 scripts/public_api.py --update
```

The script builds rustdoc's JSON with the Rust release that
`rust-toolchain.toml` pins, and adds the musl and MSVC targets to it. It also
fails unless the API's hidden items are one `main` per binary, the entry point
that the binary's source calls, and the modules that hold it; see
[Rust crates](ci.md#rust-crates).

### Local quality checks

From the checkout root, install the pinned Python development tools:

```bash
python3 -m pip install --requirement requirements-dev.txt
```

With Python 3.11 or later this also installs coverage.py for
[scripts coverage](ci.md#scripts-coverage). Install ShellCheck 0.11.0 and
shfmt 3.12.0 using your platform's package manager to match CI. On Windows,
the install commands in PowerShell are:

```powershell
python -m pip install --requirement requirements-dev.txt
winget install --id koalaman.shellcheck --exact --version 0.11.0
winget install --id mvdan.shfmt --exact --version 3.12.0
```

Run the lint and formatting checks from Bash (on Windows, use `python` in
place of `python3` if that is your launcher):

```bash
python3 -m ruff check scripts .github/specula
shellcheck --shell=sh \
  guest/common/init \
  guest/common/nvx-hostmount guest/common/nvx-identity-probe \
  guest/common/nvx-sandbox-smoke guest/common/nvx-snapshot \
  guest/common/nvx-virtio-restore-probe scripts/setup/setup-linux.sh
shellcheck --shell=bash \
  .github/actions/run-benchmark/forward-signals.sh \
  .github/specula/setup-runner.sh guest/ubuntu/nvx-bashrc
python3 -m pyright --pythonplatform Linux
python3 -m pyright --pythonplatform Windows
python3 -m ruff format --check scripts .github/specula
shfmt -d -ln posix -i 4 -ci \
  guest/common/init \
  guest/common/nvx-hostmount guest/common/nvx-identity-probe \
  guest/common/nvx-sandbox-smoke guest/common/nvx-snapshot \
  guest/common/nvx-virtio-restore-probe scripts/setup/setup-linux.sh
shfmt -d -ln bash -i 4 -ci \
  .github/actions/run-benchmark/forward-signals.sh \
  .github/specula/setup-runner.sh guest/ubuntu/nvx-bashrc
python3 scripts/check_markdown_links.py
python3 scripts/check_test_layout.py
```

Pyright checks both Linux and Windows APIs in strict mode. The link and test
layout checks read files that Git tracks, so stage new files before running
them.

To apply formatting rather than check it, run:

```bash
python3 -m ruff format scripts .github/specula
shfmt -w -ln posix -i 4 -ci \
  guest/common/init \
  guest/common/nvx-hostmount guest/common/nvx-identity-probe \
  guest/common/nvx-sandbox-smoke guest/common/nvx-snapshot \
  guest/common/nvx-virtio-restore-probe scripts/setup/setup-linux.sh
shfmt -w -ln bash -i 4 -ci \
  .github/actions/run-benchmark/forward-signals.sh \
  .github/specula/setup-runner.sh guest/ubuntu/nvx-bashrc
```

## Test ownership

OpenVMM owns control-plane coverage. Its own CI runs its unit,
documentation, and VMM tests on each pull request into the pinned branch that
is ready for review and on the pushes to it, and the `openvmm-ci` job of NVX
CI checks that they passed
the pinned revision instead of running them, with
[`check-openvmm-ci`](usage.md#check-openvmm-ci), which checks a checkout's pin
locally too (see [OpenVMM CI](ci.md#openvmm-ci)). Run its unit and
documentation tests locally with
`scripts/nvx.py test-openvmm-unit` and its VMM tests with
`scripts/nvx.py test-openvmm --backend BACKEND`. The VMM tests boot
OpenVMM's own test guests, except the management-RPC (TTRPC) microVM tests,
which boot NVX's kernel and Alpine initramfs when
[`test-openvmm`](usage.md#test-openvmm) runs them.

NVX owns behavior that depends on its patched Linux kernel, its Alpine,
Ubuntu, and Azure Linux userspaces, guest binaries and scripts, SMP behavior, or virtio
devices. Add those scenarios to
`scripts/nvx_tools/microvm_tests.py` and run them with
`scripts/nvx.py test-microvm --backend BACKEND`. Keep guest workloads in
`scripts/nvx_tools/microvm_test_scripts` and retain complete failure logs.
The scenarios that drive the public `nvx sandbox` commands live in
`scripts/nvx_tools/managed_exec_tests.py`,
`scripts/nvx_tools/sandbox_lifecycle_tests.py`,
`scripts/nvx_tools/sandbox_proxy_tests.py`,
`scripts/nvx_tools/sandbox_ram_upper_tests.py`, and `microvm_tests.py`, which
registers them. `sandbox` and the control protocol belong to `nvx`
([microsoft/nvx#359](https://github.com/microsoft/nvx/issues/359)), so the
scenarios drive them as commands, compile egress policies with
`nvx egress compile`, and leave the control session to `nvx`: the
`managed-lifecycle` scenario builds OpenVMM's command line and runs the ignored
`nvx` unit test `src/host/session/tests/managed_lifecycle.rs`, which drives
the guest, and the
`vm-lifecycle` scenario runs the ignored test `tests/vm_lifecycle.rs`, which
drives a VM through the public API of `nvx`, its guest agent through the
client of the `agent` feature, and the `agent-workload` scenario runs the
example `examples/agent-workload.rs`, which runs a workload in such a VM through
that client. Add no
Python client of the control protocol, lifecycle, or egress logic.

The guest and sandbox jobs of the three backends run the acceptance of the
library and the CLI on real VMs: the smoke tests `vm-lifecycle`, which
creates, spawns, reattaches to, and stops a VM through the public API,
`agent-workload`, which runs a workload in one through its `agent` client, and
`snapshot-core` and `snapshot-tiers`, which capture named snapshots with
nvx-init as the guest and restore them, concurrently too, under the CLI's lock
of the snapshot; and the CLI's twelve cold cells, each image format, an EROFS
layer or a GPT disk, over each upper, a scratch image or RAM, on each of KVM,
MSHV, and WHP. The [case matrix](acceptance-case-matrix.md) names the scenarios
and steps of each smoke test and cell.

Unit tests for the host tooling live in `scripts/test_*.py`, which the NVX CLI
jobs run. The `nvx` crate
keeps the unit tests of each module in the module's `tests` module, in files
of their own beside its source, as [Test layout](#test-layout) describes, and
integration tests in its `tests` directory, among them the
[security checklist](../nvx/tests/security_checklist.rs), which checks
through the public API alone the security requirements that the host's
documentation states for a VM's directory and outputs and for a snapshot's
directory. The `nvx` job runs them as
[check-nvx](../.github/actions/check-nvx/action.yml) defines, and also
runs `tests/guest_tools.rs` against the exact guest-profile binaries;
[Testing](../nvx/README.md#testing) describes them. Tests of the NVX
mechanics, such as the conformance vectors of the control protocol, belong in
`nvx`. [Continuous integration](ci.md) describes how CI checks OpenVMM's own CI
and what the NVX microVM suite covers.

The build-tooling tests are grouped by build step:

- [Build configuration and OpenVMM](../scripts/test_nvx_build.py).
- [Kernel builds and configuration](../scripts/test_nvx_kernel_build.py).
- [Ubuntu image builds](../scripts/test_nvx_ubuntu_build.py).
- [Azure Linux image builds](../scripts/test_nvx_azurelinux_build.py).
- [Shared guest files and scratch templates](../scripts/test_nvx_guest_build.py).
- [Release, Alpine, and Ubuntu source collection and validation](../scripts/test_nvx_source_collection.py).
- [Build CI and Docker wiring](../scripts/test_nvx_build_ci.py).

Run a module independently with, for example,
`python -m unittest scripts.test_nvx_kernel_build`. Shared parsing helpers
live in [nvx_tools_testing.py](../scripts/nvx_tools_testing.py), not in another
test module.

The benchmark-tooling tests are grouped by responsibility:

- [Process handling and measurement](../scripts/test_nvx_benchmark_process.py).
- [Snapshot capture, profiling, and restore](../scripts/test_nvx_benchmark_snapshot.py).
- [Workload commands and configuration](../scripts/test_nvx_benchmark_workloads.py).
- [Results, reporting, and suite orchestration](../scripts/test_nvx_benchmark_results.py).

Each module retains the `BenchmarkTests` class name so that references inside
the relocated tests stay unchanged. [Cleanup-after-kill tests](../scripts/test_nvx_cleanup.py)
cover process teardown and preservation of errors when cleanup fails.

The remaining tooling tests are grouped by responsibility:

- [Running OpenVMM tests](../scripts/test_nvx_ci.py).
- [Guest artifact reuse](../scripts/test_nvx_guest_artifact_reuse.py).
- [Merge queue cancellation](../scripts/test_nvx_merge_queue.py).
- [Checking OpenVMM's upstream CI](../scripts/test_nvx_openvmm_ci.py).
- [Performance result persistence](../scripts/test_nvx_performance_persistence.py).
- [Build constants, source inputs, and licensing](../scripts/test_nvx_build_constants.py).

Workflow and action configuration tests are grouped by responsibility:

- [Workflow policy and required results](../scripts/test_nvx_ci_policy.py).
- [Change detection and suite selection](../scripts/test_nvx_ci_changes.py).
- [Artifact caches, reuse, and handoffs](../scripts/test_nvx_ci_artifacts.py).
- [Runner setup, tool pins, and CLI validation](../scripts/test_nvx_ci_setup.py).
- [Release packaging and publishing](../scripts/test_nvx_ci_release.py).
- [VM acceptance, benchmarks, and diagnostics](../scripts/test_nvx_ci_acceptance.py).

Each module retains the `CiConfigurationTests` class name. Dedicated helpers
stay with their tests; shared workflow and action helpers live in
[nvx_tools_testing.py](../scripts/nvx_tools_testing.py).

The microVM harness tests are grouped by responsibility:

- [Snapshot preparation, cancellation, and rollback](../scripts/test_microvm_snapshot.py).
- [Snapshot storage and shared folders](../scripts/test_microvm_snapshot_storage.py).
- [Processor and memory restoration](../scripts/test_microvm_restore_resources.py).
- [Network settings during restoration](../scripts/test_microvm_restore_network.py).
- [Host connections and incoming traffic](../scripts/test_microvm_network_host.py).
- [Outgoing network rules and port ranges](../scripts/test_microvm_network_egress.py).
- [IPv6 network rules](../scripts/test_microvm_network_ipv6.py).
- [Processors, timers, and processor-profile fallback](../scripts/test_microvm_processors.py).
- [Virtual devices and device notifications](../scripts/test_microvm_devices.py).
- [Clock conformance checks and evidence](../scripts/test_microvm_time_conformance.py).
- [Clocks after long pauses and simulated years](../scripts/test_microvm_time_restore.py).
- [Host clock-rate corrections](../scripts/test_microvm_time_host_correction.py).
- [Managed workloads, lifecycle scripts, and outcomes](../scripts/test_microvm_lifecycle.py).
- [Console input/output and process cleanup](../scripts/test_microvm_console.py).
- [Guest command-line limits](../scripts/test_microvm_command_line.py).
- [Scenario selection, orchestration, and progress](../scripts/test_microvm_runner.py).
- [Public managed execution and workload configuration](../scripts/test_microvm_public_managed_exec.py).
- [Public sandbox lifecycle, networking, and storage](../scripts/test_microvm_public_sandbox.py).
- [Public VM lifecycle, agent workload, and failure cleanup](../scripts/test_microvm_public_vm_lifecycle.py).
- [Public snapshot capture and restoration](../scripts/test_microvm_public_snapshot.py).
- [Guest identity, file ownership, and symbolic links](../scripts/test_microvm_filesystem_identity.py).
- [Shared folders, write policies, and unusual paths](../scripts/test_microvm_filesystem_shares.py).
- [Scenario timing reports and failure recording](../scripts/test_microvm_durations.py).
- [Parallel test groups and duration-based planning](../scripts/test_microvm_shards.py).

Run each module independently with, for example,
`python -m unittest scripts.test_microvm_snapshot`. Dedicated helpers stay
with their tests; shared helpers live in
[microvm_testing.py](../scripts/microvm_testing.py).

## Test layout

Tests live apart from the code that they test, so that a change to one never
hides in a change to the other, and so that the guest images, which carry the
code of `nvx` but not its tests, never rebuild for a test. A Rust crate's
test files are those beneath its `tests` directory and, in its `src/`, the
`tests.rs` files and the files beneath a `tests` directory. Its other files in
`src/` are production files, which declare their unit tests only as an
out-of-line `tests` module that only tests compile:

```rust
#[cfg(test)]
mod tests;
```

`src/a/b.rs` keeps its unit tests in `src/a/b/tests.rs`, or in
`src/a/b/tests/mod.rs` and the files beside it, and `src/a/mod.rs` keeps them
in `src/a/tests.rs`. A test file belongs to a module that the crate's library,
one of its binaries, or one of its integration tests compiles for tests,
through the `mod` declarations from the target's root, since no other test
runs. `Cargo.toml` names the targets, or Cargo discovers them, and a target
with `test = false` runs none; a declaration that a cfg excludes from every
build of tests, such as `#[cfg(any())]` or `#[cfg(not(test))]`, compiles
nothing for them. The Rust files of
`tests/fixtures/` and `tests/vectors/` are data, not modules. The `tests`
module may be `pub(crate)`, so that the tests of other modules use its
fixtures and helpers, and its cfg may add conditions, as
`#[cfg(all(test, unix))]` does. The code that only tests use belongs in it
too: fixtures, helpers, test doubles, and the methods of production types that
only tests call, in an `impl` block of the `tests` module. A production file
holds no other test code: outside its function bodies, no inline module, no
module of another name, and no item that a cfg requiring `test` guards; no
test attribute, such as `#[test]`, `#[should_panic]`, or `#[ignore]`; no
`proptest!` block; and no `#![cfg(test)]`. What remains are test hooks, the
code that cannot move out of the code that it hooks: the attributes and
`cfg!` invocations whose predicates mention `test`, such as a field, a
statement, or a match arm that only tests compile, or a
`#[cfg_attr(test, derive(...))]`. The seams of
[`scripts/test-layout-allowlist.json`](../scripts/test-layout-allowlist.json)
list how many each production file may hold. A change that adds a hook
records it there, and a reviewer checks that the hook cannot move. A change
that removes one runs `--tighten`, which lowers the seams to the hooks that
the files hold; it never raises an entry or adds one.

Python unit tests are the `test_*.py` modules of `scripts/`,
`.github/specula/tests/`, and `.github/skills/*/scripts/`, and the end-to-end
scenario drivers are the `*_tests.py` modules of `scripts/nvx_tools/`, whose
guest workloads live in `scripts/nvx_tools/microvm_test_scripts/`. No other
module imports `unittest`, `pytest`, `doctest`, a `test_*` module, or the
test support of `scripts/powershell_testing.py`, `scripts/nvx_tools_testing.py`,
`scripts/microvm_testing.py`, and `scripts/unittest_diagnostics.py`.

`check_test_layout.py` checks these rules, which check-quality runs. It reads
the package and target tables of each `Cargo.toml`, whose keys it reads when
they hold a string or a boolean on their own lines, and reports a declaration
of a target that it cannot read. It reads the files that Git tracks, so stage
a new file before you run it:

```bash
python3 scripts/check_test_layout.py
python3 scripts/check_test_layout.py --tighten   # after removing a test hook
```

## Test expectations

Tests take their expectations from what NVX specifies, never from output that
an implementation recorded. The documents in `doc/`, the READMEs of the crates
and of their tests, and the interfaces that they name, such as the kernel's
and OpenVMM's, specify option grammars, file and wire formats, error codes,
and the contracts among the host, OpenVMM, and the guest. The `nvx` crate and
its `nvx` CLI are the reference of the behavior that they ported from
`nvx.py`: tests derived from the specification replaced the golden tests that
compared them with what Python did
([microsoft/nvx#722](https://github.com/microsoft/nvx/issues/722)), as the
crate's [Testing](../nvx/README.md#testing) section describes.

- A deliberate change of behavior updates its specification and the tests
  derived from it, in the same change, never recorded output. Fixtures, such
  as the boot-token cases and the records of the store and of sandbox
  configurations in `nvx/tests/fixtures/`, are written by hand from the
  specification, and no change adds one that records what an implementation
  does.
- Callers rely on exit statuses, [error codes](../nvx/README.md#error-codes),
  and stable fragments of messages, such as the names of options and the paths
  of fields, but not on the wording of messages, which a change may revise.
  Tests of what callers observe, such as the CLI's scenario tests, check those.
- A [conformance vector](../nvx/tests/vectors/README.md) holds bytes that
  no codec produced, the only check against peers that share no code with
  `nvx`: change one only with a protocol version, which gets vector files of
  its own.
- Property tests use [`proptest`](https://docs.rs/proptest).
- To show that new tests catch what the tests that they replace caught,
  compare the mutants that each selection catches with
  [nvx mutation testing](ci.md#nvx-mutation-testing).

### Changes to existing tests

A change to an existing test can hide the regression that the test caught,
so the [Test changes](ci.md#test-changes) workflow labels every pull request
that modifies or removes an existing test asset `tests-modified`, and keeps
one comment on it that lists each, with links to it before and after the
change. It compares the pull request's head with its merge base, item by
item: a test, a test helper, the imports and inner attributes of a test
module, and the test hooks of a production item; a fixture, a conformance
vector, a scenario list, or another data file of the tests; an end-to-end
scenario driver, guest workload, or guest probe; the fake OpenVMM; an
allowlist entry that is new or allows more, or a change to the layout check,
the flagging script, or their workflow; and a removed or changed line of the
actions and workflow that run the tests and of the `ci.yml` jobs that run
them, or an added line there that may skip them, and a test job that
`ci.yml` no longer has. New tests flag nothing, and neither does code that
moves unchanged under the same cfg predicates, its own and those that its
module inherits, such as a `tests` module that moves to its own file, nor
formatting, comments, lint attributes, visibility, or imports that a module
only adds. A test whose module no target compiles any more, or compiles under
other predicates, as a changed declaration of an ancestor module, or a
manifest that sets the `test` key of its target to false or roots the target
elsewhere, may make it, counts as removed or modified. Each target that
compiles a module, through each chain of declarations, counts, so a test that
one of them no longer compiles counts as modified. A comma counts in the
token tree of a macro, unless the macro is one of the standard library's that
take expressions and a trailing comma, such as `assert_eq!`.

The label blocks nothing. It asks the reviewers to check each listed change
against the specification that the test derives from: that a modified
assertion still checks what it did, or that the behavior changed on purpose,
and that a removed test's coverage moved elsewhere or is no longer needed.
Explain each such change in the pull request's body. Run the comparison
before you push:

```bash
python3 scripts/check_test_changes.py --base origin/dev
```

## OpenVMM

### Access

`openvmm/` is a Git submodule of the public
[microsoft/openvmm](https://github.com/microsoft/openvmm) repository.
`.gitmodules` records its URL and tracked `feature/microvm/dev` branch, and
each NVX commit pins one exact revision. Clone with `--recurse-submodules`, or
run `scripts/nvx.py init` in an existing checkout, as
[Setup](setup.md#initialize) describes. `scripts/nvx.py verify` fails until the
submodule is checked out at the pinned revision. A checkout that predates the
move from `nanvix/openvmm` keeps fetching from there until
`git submodule sync -- openvmm` adopts the recorded URL.

### Source changes

Change OpenVMM through a pull request to the `feature/microvm/dev` branch of
`microsoft/openvmm` that follows
[its contributor instructions](https://github.com/microsoft/openvmm/blob/feature/microvm/dev/.github/copilot-instructions.md),
including their Clippy, rustdoc, test, and formatting checks, then promote
the reviewed revision into NVX.

`feature/microvm/dev` carries the microVM commits on top of the `main` branch
of `microsoft/openvmm`. The
[OpenVMM upstream roadmap](openvmm-upstream-roadmap/README.md) groups those
commits into planned pull requests to `main`, repacks them by how critical
they are to the microVM in its
[submission plan](openvmm-upstream-roadmap/plan.md), and marks those that
stay fork-only.

### Pin promotion

A pin promotion moves the `openvmm` gitlink to a reviewed OpenVMM revision:

- Make the promotion a two-commit topic branch based directly on the current
  `dev`. The first commit should change only the gitlink unless the revision
  needs coordinated NVX changes, with a subject such as `openvmm: pin auto's
  fallback to host CPU profiles`. The second maps the pinned commits in the
  pages of the [OpenVMM upstream roadmap](openvmm-upstream-roadmap/README.md)
  and changes nothing outside them, with a subject such as `doc: map the VM
  time fixes in the OpenVMM roadmap`. Never merge OpenVMM history into NVX.
- After committing, run `scripts/nvx.py verify`, which checks that the
  submodule checkout matches the recorded pin.
- `nvx` checks copies of OpenVMM's control-session protocol vectors, which
  the NVX CLI jobs compare with the submodule's files. When a revision changes
  them, copy them into `nvx/tests/vectors/openvmm/` unchanged and record the
  revision, in the gitlink commit; see
  [OpenVMM's vectors](../nvx/tests/vectors/README.md#openvmms-vectors).
  `nvx run` also reads a copy of the identities of OpenVMM's built-in CPU
  profiles, `nvx/src/host/cli/cpu_generations.json`, which the NVX CLI jobs
  compare with the pinned profiles; a revision that adds, revises, or removes
  a profile updates it in the gitlink commit.
- In the pull request, name the OpenVMM pull request and the exact pinned
  SHA, the scope and any prerequisite revisions, and the validation you ran.
- A gitlink change is an input of every CI suite, so its pull request runs
  the full matrix, including the [OpenVMM CI](ci.md#openvmm-ci) check of the
  new pin, which waits up to 300 minutes for OpenVMM's CI to pass it.
- When a rebase conflicts on the gitlink, do not pick either side: combining
  both changes usually needs a new OpenVMM revision.

The [nvx-promote-openvmm-pin](../.github/skills/nvx-promote-openvmm-pin/SKILL.md)
skill gives the complete procedure, including how to show that a replacement
revision matches the reviewed one.

### Chain rebases

A rebase moves the microVM chain onto a newer upstream `main` and publishes it
as a new `feature/microvm/release/vX.Y` branch of `microsoft/openvmm`: the next
minor version for a rebase, which replays the commits, or the next major
version for a reorganization, which also folds fixups into the commits that
they fix and drops the commits that the
[upstream plan withdrew](openvmm-upstream-roadmap/plan.md#withdrawn-from-the-upstream-plan)
once the maintainer approves each drop. The release branch's push runs OpenVMM
CI. Once it passes, the previous release branch is fast-forwarded to the head of
`feature/microvm/dev`, so that it keeps every revision of the old line that NVX
pinned, and only then does `feature/microvm/dev` move to the new release, by a
push with a lease. The NVX pull request that pins the release remaps the whole
[OpenVMM upstream roadmap](openvmm-upstream-roadmap/README.md). The
[nvx-rebase-openvmm-chain](../.github/skills/nvx-rebase-openvmm-chain/SKILL.md) skill gives
the complete procedure.

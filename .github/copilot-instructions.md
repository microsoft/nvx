# NVX Repository Instructions

## Repository Boundaries

- The integration repository is `microsoft/nvx`, and its default branch is `dev`.
  The `nanvix/nvx` repository is archived; do not create new branches or pull
  requests there. Verify configured remotes before pushing.
- `openvmm/` is a Git submodule that tracks the `feature/microvm/dev` branch of
  `microsoft/openvmm`. For OpenVMM source changes, work in the nested repository
  and follow [its instructions](../openvmm/.github/copilot-instructions.md). For
  an NVX pin promotion, use the `nvx-promote-openvmm-pin` skill: keep the gitlink
  commit gitlink-only unless the task explicitly requires coordinated NVX
  changes, and map the pinned commits in
  [the OpenVMM upstream roadmap](../doc/openvmm-upstream-roadmap/README.md) in a
  separate commit that changes only its pages. To rebase or reorganize the
  microVM chain onto a newer upstream `main` as a new
  `feature/microvm/release/vX.Y` branch, use the `nvx-rebase-openvmm-chain`
  skill, which fast-forwards the previous release branch to
  `feature/microvm/dev` before it moves that branch to the new release.
- Preserve dirty state in both repositories. Do not reset, clean, switch, update,
  or synchronize the submodule over uncommitted work. Stage files by name, never
  with `git add -A`, which also stages `openvmm/` and unrelated work.
- When a rebase or merge conflicts on the `openvmm` gitlink, stop and ask; never
  pick either side, since combining both usually needs a new OpenVMM revision.

## Validation

- Run `python3 scripts/nvx.py verify` on Linux or `python scripts\nvx.py verify`
  on Windows before build, run, debug, or benchmark work.
- Treat [check-quality](./actions/check-quality/action.yml) and
  [validate-nvx](./actions/validate-nvx/action.yml) as the authoritative local
  quality and CLI test definitions. Start with the narrowest affected test, then
  run the applicable commands from those actions:
  `python3 scripts/local_gates.py --base origin/dev` lists the gates that a
  change selects, with their commands read from the actions, and `--run` runs
  them.
- For changes under `nvx/`, run the commands in
  [check-nvx](./actions/check-nvx/action.yml).
  They need no hypervisor. Its public-API check compares the public API of
  `nvx` with the snapshots in `nvx/public-api/`: a change to the public API
  updates them with `python3 scripts/public_api.py --update` (see
  [Rust crates](../doc/ci.md#rust-crates)).
- OpenVMM source changes also require the package-scoped checks prescribed by the
  nested repository. Do not claim unavailable hardware or cross-platform gates
  passed; report the missing prerequisite and rely on CI when appropriate.

## Tests

- Put a Rust module's unit tests in its `tests` module, in files of their own
  (`src/a/b.rs` declares `#[cfg(test)] mod tests;` and keeps them in
  `src/a/b/tests.rs`), never inline or as test-only items in production files.
  Python unit tests are the `test_*.py` modules of `scripts/`,
  `.github/specula/tests/`, and `.github/skills/*/scripts/`. Run
  `python3 scripts/check_test_layout.py`; a test hook that cannot move needs an
  entry in `scripts/test-layout-allowlist.json`, and moving test code out needs
  `--tighten`. See [Test layout](../doc/contribute.md#test-layout).
- A change to an existing test, its data, or its CI wiring gets the
  `tests-modified` label from the Test changes workflow; explain each such
  change under **Changes to existing tests** in the pull request. Run
  `python3 scripts/check_test_changes.py --base origin/dev` to list them first.

## Documentation

- In [`nvx/README.md`](../nvx/README.md#layout), each row of the module
  table says in one line, of at most 200 characters, what a module is for, and
  links to the module's section after the table, which holds the module's
  details. Put a module's details in its section, wrapped like the rest of the
  README, and change its row only when the module's purpose changes.

## Platforms And Hosts

- Linux supports `kvm` or `mshv`; Windows supports only `whp`. Select one backend
  explicitly for runtime operations.
- A performance platform is `<os>-<backend>-<host-type>`, which CI's AMD series
  suffix with `-amd`. The Azure CI runners are
  `virtual-machine`; configured SSH profiles use the `host_type` returned by
  `scripts/nvx_hosts.py`. For local measurements, ask for the host type when it
  is not explicit. Never default it to `baremetal`.
- Use `nvx-prepare-host` before host work, then `nvx-run-microvm` to run or
  debug NVX, or `nvx-collect-benchmarks` to measure it. Never expose
  `.nvx-hosts.json` or authentication material.
- When the configured hosts are unreachable or absent,
  `scripts/nvx_hosts.py select BACKEND` falls back to the local workstation,
  natively or, for KVM on Windows, in WSL 2. Report such runs as local or WSL,
  never as a configured host's, and never benchmark in them.

## Copilot Cloud Agent Sessions

- The manual `agentic-fix-issue` workflow has a separate, bounded
  [unattended procedure](./workflows/shared/issue-fix.md). Use it instead of
  workstation issue-fixing and reproduction procedures only when
  `python3 scripts/agentic_issue.py guard` succeeds. A mode flag alone grants
  no authority. Other Actions and cloud agent sessions retain the skills'
  refusal; publication belongs only to the workflow's safe-output job.
- Sessions started from GitHub, such as from an issue, a pull request, or the
  agents panel, run on a GitHub-hosted Ubuntu runner that
  [copilot-setup-steps](./workflows/copilot-setup-steps.yml) prepares. It
  initializes `openvmm/`; installs `requirements-dev.txt` into a Python virtual
  environment on `PATH`, the Rust release that `rust-toolchain.toml` pins with
  the OpenVMM test targets and the `x86_64-unknown-linux-musl` target used by
  the Rust guest binaries, the minimum supported Rust version of the `nvx`
  crate, cargo-nextest, and the remaining
  native guest build prerequisites; grants `/dev/kvm` access; pulls the pinned shell linter images;
  and stages the pinned Linux and Ubuntu Base archives in `.cache/downloads`.
  When CI has cached them for the checked-out inputs, it also restores the guest
  artifacts into `build/` and the KVM OpenVMM binary into
  `openvmm/target/release/openvmm`. `NVX_COPILOT_SETUP` is `complete` when every
  setup step succeeded; otherwise it is `incomplete` and `NVX_COPILOT_SETUP_FAILED`
  lists the failed step IDs from that workflow.
- The session ends 59 minutes after it starts, setup included, on 4 vCPUs. Run the
  narrowest affected check first. Rebuild OpenVMM, which takes about 5 minutes and
  4 GB, only when the `openvmm` gitlink changed or the cached binary is missing,
  and guest artifacts only when their inputs changed. Leave `test-openvmm-unit`
  and `test-openvmm` to OpenVMM's own CI, whose results NVX CI checks for the
  pin, and `build-guest --guest all`, `verify-guest-determinism`, and
  `benchmark` to CI.
- `nvx/target/release/nvx run` and `nvx/target/release/nvx sandbox`
  run microVMs and sandboxes. Build `nvx` there, in about a minute, with
  `cargo build --release --locked --features cli --manifest-path nvx/Cargo.toml`,
  and again after changing `nvx/`. The microVM scenarios run it too, and build
  it there the first time that they need it, unless `NVX` names another build
  (see [Usage](../doc/usage.md#nvx)). The `managed-lifecycle` and
  `vm-lifecycle` scenarios run `nvx` tests with Cargo, and `agent-workload` an
  `nvx` example. In a checkout that
  holds no artifacts, `run` and
  `sandbox` first download those of the release of `HEAD` or of its nearest
  released ancestor, as `nvx download` does; build the artifacts that a change
  affects instead of testing a release's.
- Build trees are large. Check `df -h .` before a build, keep one OpenVMM build
  profile at a time, and delete trees you no longer need with `cargo clean` or
  `docker builder prune -af`. The setup disables incremental compilation and
  limits Cargo debug info to line tables to save space.
- The agent firewall allows GitHub, crates.io, rustup, PyPI, npm, Docker Hub, MCR,
  and the Debian, Ubuntu, and Alpine package archives. It blocks other hosts, such
  as `cdn.kernel.org` and `cdimage.ubuntu.com`, even inside containers, so
  Docker-based `build-guest` cannot download Linux. Rebuild guest artifacts
  natively from the staged archives with
  `python3 scripts/nvx.py build-guest --native`, which takes about 5 minutes,
  adding `--guest ubuntu` for the Ubuntu guest. Do not retry blocked downloads;
  rely on CI for inputs that remain blocked.
- With KVM access, run affected microVM scenarios with
  `python3 scripts/nvx.py test-microvm --backend kvm --scenario NAME`, passing only
  the `--processors` counts the change needs.
  MSHV and WHP are never available there. The setup summary names the runner's
  CPU. Built-in CPU profiles serve the runner CPUs met so far, the AMD EPYC
  7763, 9V74, and 9V45 and the Intel Xeon 8370C, 8573C, and 6973P-C, among the
  generations that `doc/usage.md` lists. On a CPU that no built-in profile
  serves, `--cpu-profile auto` falls back to a host CPU profile and OpenVMM
  warns with `NVX-CPU-PROFILE-FALLBACK:` at every cold boot, so the microVM
  scenarios run there on that profile. `doctor` H2 and H3 still fail there,
  and `benchmark` refuses that CPU, so leave qualification and benchmarks to
  CI.

## Pull Requests And CI

- Ask whether a pull request should be Draft or Ready before creating it. Draft
  pull requests skip CI jobs; opening or marking a pull request ready starts the
  matrix. Converting an active pull request to draft does not cancel its existing
  run. Prefer Draft for workload-affecting changes until local deterministic gates
  pass. A pull request stacked on another's branch gets CI too, and keeps its
  checks when GitHub retargets it to `dev`, which starts no run (see
  [Stacked pull requests](../doc/ci.md#stacked-pull-requests)).
- Write commit messages, pull-request titles and bodies, and issue references as
  [Commits and pull requests](../doc/contribute.md#commits-and-pull-requests)
  describes, and fill the [pull request template](./pull_request_template.md).
- Reply to a review thread with `Fixed in <commit URL>. <what changed>` or
  `No change needed here. <evidence>`, and resolve it only once the pull
  request's head holds that outcome, never for a fix that exists only locally.
  `python3 scripts/pr_threads.py` lists threads, reviews, and conversation
  comments, and replies to and resolves threads with those checks.
- A pull request that renames, moves, or splits a file, or edits the code that
  a dismissed CodeQL alert's fingerprint covers, the first 100 characters
  other than spaces and tabs from the start of the flagged line, raises a new,
  open alert in its place, among those that its `CodeQL` check links to.
  Before it merges, have each one whose original review still holds dismissed
  again, with the original reason and issue, as
  [Code scanning](../doc/ci.md#code-scanning) describes; a `codeql[...]`
  comment suppresses nothing.
- Pull-request concurrency cancels superseded runs, while `dev` pushes queue in
  order and never cancel one another. Before debugging a cancelled pull-request
  run, compare its head SHA with the current pull-request head and classify an
  expected supersession separately from a failure;
  `python3 scripts/ci_triage.py RUN` does both. Use `nvx-triage-ci-run` for
  failed or unexpectedly cancelled runs.
- `dev` requires GitHub's merge queue. Merge a pull request by queueing it with
  `gh pr merge NUMBER`, which queues it once it can merge.
  `gh pr merge NUMBER --merge --admin` skips the queue and rebuilds every queued
  group, and bypasses `Required status check` too, so use it only when the
  queue itself is broken and the pull request's `Required status check` passed
  on its current head, and otherwise leave the merge to a maintainer. Remove a
  queued pull request from the queue first, since `gh pr merge` does nothing
  for one. A merge group's run that `Cancel superseded merge group runs`
  cancelled belongs to a group that the queue replaced or that its pull request
  left, so check the pull request's queue outcome before treating it as a
  failure; see [Merge queue](../doc/ci.md#merge-queue).
- Pull-request and merge-group runs must not publish development releases or
  record or persist performance history. Successful `dev` pushes publish their
  releases and record their results, which the nightly full run persists. Do
  not manually edit `data/*.csv` unless the task explicitly concerns baseline
  maintenance, and change an expected benchmark host, `data/*-host.json`, only
  to accept a new host together with a reset of its series' history.
- Full runs of `dev`, scheduled or dispatched, publish the `nvx` crate, the
  only crate that NVX publishes, to crates.io when `nvx/` changed; see
  [crates.io releases](../doc/ci.md#cratesio-releases). Do not publish it by
  hand, and change the version that `nvx/Cargo.toml` declares only to start
  another series, as [The nvx crate](../doc/distribution.md#the-nvx-crate)
  describes.

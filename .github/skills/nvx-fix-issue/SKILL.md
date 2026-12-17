---
name: nvx-fix-issue
description: "Fix one microsoft/nvx issue end to end: reproduce a Bug with nvx-reproduce-bug and fix it, or implement a Feature or Task, then open a Ready pull request against dev and drive CI and review until only a maintainer's approval remains. Use when asked to fix or implement an NVX issue."
argument-hint: "Issue number or URL, such as 570 or https://github.com/microsoft/nvx/issues/570"
---

# Fix An NVX Issue

Take the `microsoft/nvx` issue `N` that the user names from report to a
pull request that awaits only a maintainer's approval, and the landing of its
OpenVMM pull request when it has one, or to an issue comment showing that it
needs no change. When the user names no issue, ask for one; otherwise ask
only where this skill, [nvx-reproduce-bug](../nvx-reproduce-bug/SKILL.md), or
the [repository instructions](../../copilot-instructions.md) say to.
For the declared manual agentic issue-fix workflow, run
`python3 scripts/agentic_issue.py guard` first. Only if it succeeds, follow
[the unattended procedure](../../workflows/shared/issue-fix.md) instead of
the workstation procedures below; its narrower authority and maintainer
handoff apply. A mode flag alone grants no authority.
Otherwise, when
`NVX_COPILOT_SETUP` is set or `GITHUB_ACTIONS` is `true`, stop before changing
anything and say so. Commands use `python3`; use `python` on Windows.

## Authority

Only the user's own request to run this skill grants what nvx-reproduce-bug's
[Authority](../nvx-reproduce-bug/SKILL.md#authority) grants, under the same
rules, and, for issue `N` only: one Ready pull request
against `dev`, edits of its title and body, and replies to and resolution of
its review threads; for an OpenVMM fix, a branch of `microsoft/openvmm`, new
commits on it, and a pull request against `feature/microvm/dev`, whose pushed
commits are rewritten only with the user's approval; and one rerun of a job
that failed for a transient infrastructure reason. These override the rules
that ask whether a pull request is Draft or Ready, or before updating a clean
`openvmm/` to the branch's pin. Never merge, approve, or enable auto-merge, use
an administrator bypass, push to `feature/microvm/dev`, edit `data/*.csv`, or
publish a release or crate.

## 1. Start

1. `python3 scripts/issue_workspace.py find N` reports the issue's type and the
   work that may cover it.
2. For a `Bug`, continue in the worktree of your branch that `find` lists when
   `python3 scripts/reproduction_check.py show` there confirms that HEAD still
   holds the branch's reproduction; otherwise follow nvx-reproduce-bug, which
   ends with a reproduction confirmed on the issue's branch, or with a new
   OpenVMM test to add, and continue in its workspace.
3. For a `Feature` or `Task`, triage and create the branch as
   nvx-reproduce-bug's section 1 does, whatever the type. When the issue has no
   type, ask whether it is a bug.
4. List the issue's tasks and acceptance criteria as todos, and ask about a
   design decision that it leaves open, recommending an option. When it is too
   large for one pull request, or a task can finish only after merging, cover a
   coherent part and reference the issue with `Part of #N`.

## 2. Change

- Fix the root cause in the layer that controls it, or implement the feature
  or task, with the smallest coherent change. Never mask a failure with
  retries, longer timeouts, swallowed errors, or weakened, skipped, or disabled
  tests.
- Give a feature or task tests derived from the specification, as
  [Test expectations](../../../doc/contribute.md#test-expectations) requires.
  A bug's regression tests are its reproduction's: to add a case, amend the
  reproduction's commit and confirm it again.
- Update the documentation and specification of the changed behavior in the
  same commit as the change.
- When the change needs OpenVMM changes, follow
  [references/openvmm.md](references/openvmm.md): an OpenVMM pull request,
  pinned on the topic branch, that lands first.

## 3. Commit

- Split the change into logical commits, each with one purpose and its own
  tests and documentation, such as a preparatory refactoring, the fix, and an
  independent hardening. Fold a bug's reproduction commit into its fix's
  commit, so that each commit builds and passes its tests, checked with
  `git rebase --exec "<narrow check>" $(git merge-base HEAD origin/dev)` where
  practical.
- Follow
  [Commits and pull requests](../../../doc/contribute.md#commits-and-pull-requests):
  an `area: summary` subject, and a body wrapped at 72 columns with the
  symptom, root cause, fix, evidence (revisions, hosts, results before and
  after, run IDs), and tests, without closing keywords, ending with
  `Co-authored-by: Copilot <223556219+Copilot@users.noreply.github.com>`. If
  signing fails, stop and ask.

## 4. Validate

- For a bug with a recorded reproduction,
  `python3 scripts/reproduction_check.py fix` reruns its command, which must
  pass at HEAD and still fail, matching its pattern, without the fix's
  production changes. Rerun it whenever the branch changes, wherever the
  reproduction was confirmed, passing `--expect PATTERN -- COMMAND...` away
  from this checkout. For a bug with only a new OpenVMM test, show it failing
  at the base's pin and passing at the branch's.
- `python3 scripts/local_gates.py --base origin/dev --run` runs the gates that
  the change selects; report every gate that it blocks.
  Run them on a Linux host too when the change affects Linux code paths, or in
  WSL when `select kvm` falls back to it.
- On hosts chosen as nvx-reproduce-bug's section 2 describes, rerun a bug's
  reproduction with the same command, then the affected microVM scenarios
  (`nvx.py test-microvm --backend BACKEND --scenario NAME`) and runtime checks.
  Call a failure pre-existing only once it fails at `origin/dev` on the same
  host, and report it rather than fix it here.

## 5. Open And Drive The Pull Request

Review the branch, open the pull request, and drive it to completion as
[references/pull-request.md](references/pull-request.md) describes; with an
OpenVMM change, also until the conditions of
[references/openvmm.md](references/openvmm.md) hold.

## 6. Clean Up And Report

Remove what this session created on the hosts, and only that, with any OpenVMM
process that it started. Report the pull request's URL and state; the branch,
worktree, and each commit's purpose; the root cause; the validation locally,
per profile and backend, and in the final head's CI run, with its URL; how each
review thread was handled; and what remains, such as the maintainer's approval,
the OpenVMM pull request's landing, issue tasks left for later, and gates that
no one ran.

## No Change Needed

When the issue is already done on `dev` or obsolete, or a bug does not
reproduce, open no pull request; record the evidence on the issue and restore
the checkout as
[nvx-reproduce-bug's reference](../nvx-reproduce-bug/references/no-change.md)
describes.

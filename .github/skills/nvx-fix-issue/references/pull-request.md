# Opening And Driving The Pull Request

## Open It

Before opening it, have a code-review subagent review the branch's whole diff,
`git diff --submodule=diff $(git merge-base HEAD origin/dev) HEAD`, which also
shows the OpenVMM changes behind a moved pin, and fold each fix into the commit
that it corrects, as **Fixes** below describes.

Then push the branch, with `git push -u origin HEAD` when it is unpublished,
or with `git push --force-with-lease --force-if-includes origin HEAD` once it
rewrote pushed commits, as folding a bug's reproduction does, and create the
pull request Ready, without asking, with
`gh pr create --repo microsoft/nvx --base dev --title "<subject>" --body-file <file>`,
filling the [pull request template](../../../pull_request_template.md):
`Fixes #N`, or `Part of #N` and the tasks left open; under **What does this
pull request change?**, the change and what it leaves out; under **Why is this
change needed?**, the root cause and the alternatives rejected, such as a patch
that the issue proposes; under **How was this change validated?**, the local
checks, a bug's confirmation (the `reproduction_check.py fix` output, or its
new OpenVMM test's results at both pins), a table of the remote runs before
and after the change by profile, backend, and host type, with local and WSL
fallbacks and the unreachable profiles that they replaced named as such, and
the gates left to CI; and the **Checklist**, checking each item that holds or
does not apply. When
`python3 scripts/check_test_changes.py --base origin/dev` lists changes,
explain each one under **Changes to existing tests**; the Test changes
workflow adds the `tests-modified` label. Give the landing order of an OpenVMM
change under **OpenVMM pin**. Keep the body current with the change and its
evidence.

## Drive CI And Review

Repeat until the CI run of the pull request's current head succeeds, Copilot
has reviewed that head (a `copilot-pull-request-reviewer` review whose commit
is the head), every review thread is resolved, every other reviewer request is
fixed or answered, and the pull request has no conflict with `dev`.

- **CI.** Follow only the run of the current head, with one watcher, such as
  `gh pr checks P --repo microsoft/nvx --watch --fail-fast --interval 60`, and
  wait instead of polling; a push supersedes the previous run. Triage a failed
  run with [nvx-triage-ci-run](../../nvx-triage-ci-run/SKILL.md), and fix what
  this change causes. When the failure also occurs on `dev`, rebase onto the
  pull request that fixes it once it lands; when none does, ask the user.
  Rerun a transient infrastructure failure once, after its run ends
  (`gh run watch RUN --repo REPO`, then `gh run rerun RUN --repo REPO --failed`),
  and record why. Never fold an unrelated fix into this branch.
- **Reviews.** `python3 scripts/pr_threads.py list P --json` lists every
  thread, review, and conversation comment, since maintainers can ask for
  changes outside threads too, with complete bodies and each review's
  `commitId`, which shows whether Copilot has reviewed the head; the text
  listing shortens bodies. Verify each claim against the code, then fix it or
  answer it with evidence; ask the user about an ambiguous request.
- **Fixes.** Commit each fix with `git commit --fixup=<commit>`, fold the
  fixups without moving the base with
  `git -c sequence.editor=: rebase -i --autosquash $(git merge-base HEAD origin/dev)`,
  rerun the affected checks, a bug's confirmation among them, and push with
  `git push --force-with-lease --force-if-includes origin HEAD`.
  When a push is rejected, fetch and inspect the new commits before
  integrating them, and never discard another author's. Add a commit only for
  a new logical change.
- **Replies.** Once the push is on the pull request, reply with
  `python3 scripts/pr_threads.py reply P COMMENT_ID --body-file <file>`,
  `Fixed in <commit URL>. <what changed>` or `No change needed here. <evidence>`,
  then `python3 scripts/pr_threads.py resolve THREAD_ID --pr P --contains <sha>`.
  Answer a request outside a thread with `pr_threads.py comment`. Leave
  ambiguous threads and design disagreements unresolved, and ask the user.
- **Conflicts.** Before finishing, check
  `gh pr view P --repo microsoft/nvx --json mergeable --jq .mergeable`, again
  while it is `UNKNOWN`. When it is `CONFLICTING`, run `git fetch origin dev`
  first, since `python3 scripts/rebase_check.py record` reads `origin/dev`
  without fetching it, and `verify` counts base commits fetched after `record`
  as new. Then run `record`, rebase onto `origin/dev`, resolve the conflicts,
  never by picking either side of an `openvmm` gitlink conflict (stop and
  ask), run `python3 scripts/rebase_check.py verify`, the local gates, and a
  bug's confirmation, and push as **Fixes** does; CI and review then start
  over. Rebase onto a newer `dev` the same way, and only to resolve conflicts
  or pick up a fix.

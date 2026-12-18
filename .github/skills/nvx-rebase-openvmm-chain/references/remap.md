# Remapping The OpenVMM Roadmap Onto A Release

A release moves every commit of the chain, so the NVX pull request that pins it
remaps the whole [roadmap](../../../../doc/openvmm-upstream-roadmap/README.md).
Derive each number from Git, as `python3 scripts/openvmm_pin.py roadmap` does,
and check every position and SHA against
`git -C openvmm rev-list --reverse NEW_BASE..NEW_HEAD`. Follow each part's
current wording and table headers, and update these parts of the pages of
`doc/openvmm-upstream-roadmap/`:

- **Scope**, in `README.md`: the new fork base, its date, and the base before
  it; the SHAs and positions of the mapped tip and the pin; the pin's distance
  from the mapped tip; and the positions not yet assigned to PRs.
- **The release's summary**: a `VERSION rebase` or `VERSION reorganization`
  section at the top of `releases/README.md`, whose paragraph says which chain
  moved from which base onto which, how many upstream commits later, and what
  the release dropped, resolved, and added, and links to the release's page.
- **Landed upstream**, in `upstream.md`: a row for each drop, with the
  release's version, and the branch that the release started from in the
  sentence after the table.
- **Withdrawn from the upstream plan**, in `plan.md`: remove the row of each
  commit that the release dropped as the row asked, with the commit's entry in
  its PR's page and its other mentions in the plan and the dependency graph,
  and name the drop in the release's page rather than in **Landed upstream**.
- **Open upstream pull requests**, in `upstream.md`: each pull request's state,
  queried again, as of the date.
- **The release's page**, `releases/VERSION.md`: for a rebase,
  `Conflicts of the VERSION rebase`, a table with each conflict's position, its
  commit, the previous release's commit, the upstream pull request, and the
  resolution; for a reorganization, `The VERSION reorganization`, which says
  where each fix went, with that table in its `Conflicts of the VERSION rebase`
  section.
- **Upstream main past the fork base**, in `upstream.md`: upstream's commits
  after the new base, and those that conflict with the chain.
- The dependency graph and the PR summary, in `README.md`; the actual branch
  DAG and the commits after the mapped tip, with each one's position in the
  previous release, in `chain.md`; and the Commits of each PR's page in `prs/`.
  When the remap assigns commits after the mapped tip to PRs, move their
  remarks from `chain.md` to the Remarks of their PRs' pages.

Then run `python3 scripts/openvmm_pin.py check-roadmap --worktree`, which
checks the Scope, the DAG, the table, and the PR pages against Git, and that
each position of the chain is in exactly one place.

---
import-schema:
  allowed-files:
    type: array
    items:
      type: string
    required: true
safe-outputs:
  create-pull-request:
    max: 1
    draft: false
    base-branch: dev
    allowed-base-branches: [dev]
    allowed-files: ${{ github.aw.import-inputs.allowed-files }}
    excluded-files: [openvmm, "openvmm/**", "data/**"]
    protected-files: blocked
    max-patch-size: 128
    max-patch-files: 20
    signed-commits: true
    auto-merge: false
    fallback-as-issue: false
    github-token-for-extra-empty-commit: none
---

Open at most one Ready pull request for the validated change, referencing its
issue and using the repository's pull request template. Keep the patch inside
the workflow's explicit file allowlist; never use a broad allowlist to bypass
protected-file restrictions.
The output strips OpenVMM submodule and baseline-data changes from the patch,
even when the file allowlist would otherwise include them.

Automatic CI triggering is not configured by this import. Do not claim that
opening the pull request starts CI or that its checks have passed. A
maintainer must configure and verify the CI-trigger credential mechanism
before enabling a workflow that uses this output.

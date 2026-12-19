---
import-schema:
  allowed-files:
    type: array
    items:
      type: string
    required: true
  branch-prefix:
    type: string
    default: ""
  allowed-branches:
    type: array
    items:
      type: string
    default: []
  preserve-branch-name:
    type: boolean
    default: false
  body-footer:
    type: string
    default: ""
safe-outputs:
  require-agent-success: true
  create-pull-request:
    max: 1
    draft: false
    base-branch: dev
    allowed-base-branches: [dev]
    allowed-files: ${{ github.aw.import-inputs.allowed-files }}
    protected-files: blocked
    max-patch-size: 128
    max-patch-files: 20
    signed-commits: true
    auto-merge: false
    fallback-as-issue: false
    github-token-for-extra-empty-commit: none
    branch-prefix: ${{ github.aw.import-inputs.branch-prefix }}
    allowed-branches: ${{ github.aw.import-inputs.allowed-branches }}
    preserve-branch-name: ${{ github.aw.import-inputs.preserve-branch-name }}
    recreate-ref: false
    stacked: false
    auto-close-issue: false
    body-footer: ${{ github.aw.import-inputs.body-footer }}
---

Open at most one Ready pull request for the validated change, referencing its
issue and using the repository's pull request template. Keep the patch inside
the workflow's explicit file allowlist; never use a broad allowlist to bypass
protected-file restrictions.
Out-of-scope changes must block publication, not be stripped from a validated
patch. Keep OpenVMM and baseline data outside every consumer's allowlist.
Do not configure file exclusions: the pinned transport replaces commit
messages when filtering. Unfiltered signed publication preserves the local
commit messages and identifying trailers.

Use GitHub's native PR-event approval mechanism with the Actions token.
If checks await approval, maintainers select **Approve workflows to run**,
then verify the normal PR checks on the actual head. Do not use an extra
CI-trigger credential or dispatch a substitute workflow. Opening a PR does
not mean its checks ran or passed; hand missing checks off to maintainers.

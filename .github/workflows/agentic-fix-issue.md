---
name: Agentic issue fix
description: Select or resume one Task or Bug and carry it to a validated Ready pull request
on:
  workflow_dispatch:
    inputs:
      issue:
        description: Open Task or Bug issue number; leave empty for automatic selection
        required: false
        type: string
  admission: false
if: github.repository == 'microsoft/nvx' && (github.ref == 'refs/heads/dev' || startsWith(github.ref, 'refs/heads/agentic-test/'))
permissions:
  contents: read
  issues: read
  pull-requests: read
  copilot-requests: write
engine: copilot
imports:
  - shared/environment.md
  - shared/maintenance.md
  - uses: shared/pull-requests.md
    with:
      branch-prefix: agents/agentic-fix-issue/
      allowed-branches: ["agents/agentic-fix-issue/issue-*"]
      preserve-branch-name: true
      allowed-files:
        - "scripts/nvx_tools/**"
        - "scripts/test_*.py"
        - "nvx/src/**"
        - "nvx/tests/**"
        - "doc/**"
  - shared/issue-fix.md
timeout-minutes: 30
max-ai-credits: -1
concurrency:
  group: agentic-fix-issue
  cancel-in-progress: false
  job-discriminator: ${{ github.run_id }}
network:
  allowed:
    - defaults
    - github
    - python
    - rust
tools:
  github:
    toolsets: [repos, issues, pull_requests]
    read-only: true
  edit:
  bash: [":*"]
post-steps:
  - name: Check final issue patch scope
    run: '/usr/bin/python3 -S "$NVX_AGENTIC_HELPER" check'
  - name: Upload validation logs
    if: always()
    uses: actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9 # v7.0.2
    with:
      name: nvx-validation
      path: ${{ env.NVX_AGENTIC_VALIDATION_DIR }}/
      if-no-files-found: warn
      retention-days: 7
safe-outputs:
  report-issues: false
  report-failure-as-issue: false
  threat-detection:
    max-ai-credits: -1
---

# Manual issue-to-PR trial

Follow the imported unattended issue-to-PR procedure. This workflow has no
schedule or CI/review repair loop. Use the supplied issue number, or select
one suitable issue from the prepared candidates when the input is empty.
Only that issue is eligible. A dispatch is not
permission to broaden its scope or bypass validation.

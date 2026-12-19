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
      body-footer: >-
        Required local gates passed for the saved candidate in the
        [candidate validation job](${{ github.server_url }}/${{ github.repository }}/actions/runs/${{ github.run_id }}).
        Normal pull-request CI and maintainer review are still required.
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
jobs:
  validation:
    name: Validate issue candidate
    needs: [agent, detection]
    if: needs.agent.result == 'success' && needs.detection.result == 'success' && contains(needs.agent.outputs.output_types, 'create_pull_request')
    runs-on: ubuntu-24.04
    timeout-minutes: 60
    permissions:
      contents: read
    env:
      NVX_AGENTIC_WORKFLOW: issue-to-pr
      NVX_AGENTIC_ISSUE: ${{ inputs.issue }}
    steps:
      - name: Checkout validation tooling
        uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1
        with:
          ref: ${{ github.sha }}
          fetch-depth: 0
          persist-credentials: false
      - name: Prepare validation environment
        id: environment
        uses: ./.github/actions/setup-agent-environment
      - name: Preserve validation tooling
        shell: bash
        run: |
          set -euo pipefail
          test "$NVX_COPILOT_SETUP" = complete
          cp -R scripts "${RUNNER_TEMP}/nvx-validation-tools"
          mkdir -p "${RUNNER_TEMP}/nvx-candidate-validation"
      - name: Download native candidate
        uses: actions/download-artifact@9000827ccba6bdab643e8b6fd33ac0654aef8333 # v8.0.2
        with:
          name: agent
          path: ${{ runner.temp }}/nvx-agent-candidate
      - name: Restore exact candidate
        id: candidate
        shell: bash
        env:
          PYTHON: ${{ steps.environment.outputs.python }}
        run: |
          set -euo pipefail
          "$PYTHON" "${RUNNER_TEMP}/nvx-validation-tools/agentic_validation.py" restore \
            --artifacts "${RUNNER_TEMP}/nvx-agent-candidate" 2>&1 |
            tee "${RUNNER_TEMP}/nvx-candidate-validation/candidate.log"
      - name: Run required candidate gates
        id: gates
        shell: bash
        env:
          PYTHON: ${{ steps.environment.outputs.python }}
          BASE: ${{ steps.candidate.outputs.base }}
        run: |
          set -euo pipefail
          export PATH="$(dirname "$PYTHON"):$PATH"
          "$PYTHON" scripts/nvx.py verify 2>&1 |
            tee "${RUNNER_TEMP}/nvx-candidate-validation/verify.log"
          cargo build --release --locked --features cli --manifest-path nvx/Cargo.toml 2>&1 |
            tee "${RUNNER_TEMP}/nvx-candidate-validation/build-nvx.log"
          export NVX="${GITHUB_WORKSPACE}/nvx/target/release/nvx"
          printf 'NVX=%s\n' "$NVX" >> "$GITHUB_ENV"
          "$PYTHON" scripts/local_gates.py --base "$BASE" --run 2>&1 |
            tee "${RUNNER_TEMP}/nvx-candidate-validation/local-gates.log"
      - name: Capture candidate failure diagnostics
        if: failure() && steps.gates.outcome == 'failure'
        shell: bash
        env:
          PYTHON: ${{ steps.environment.outputs.python }}
        run: |
          set -euo pipefail
          if [[ -f "${RUNNER_TEMP}/nvx-candidate-validation/local-gates.log" ]]; then
            "$PYTHON" "${RUNNER_TEMP}/nvx-validation-tools/agentic_validation.py" diagnose \
              --logs "${RUNNER_TEMP}/nvx-candidate-validation"
          fi
      - name: Upload candidate validation logs
        if: always()
        uses: actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9 # v7.0.2
        with:
          name: nvx-candidate-validation
          path: ${{ runner.temp }}/nvx-candidate-validation/
          if-no-files-found: warn
          retention-days: 7
  safe_outputs:
    needs: [validation]
    if: needs.validation.result == 'success' || !contains(needs.agent.outputs.output_types, 'create_pull_request')
  conclusion:
    needs: [validation]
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

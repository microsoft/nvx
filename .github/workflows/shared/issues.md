---
import-schema:
  labels:
    type: array
    items:
      type: string
    required: true
safe-outputs:
  report-failure-as-issue: true
  create-issue:
    max: 1
    labels: ${{ github.aw.import-inputs.labels }}
    allowed-labels: ${{ github.aw.import-inputs.labels }}
    deduplicate-by-title: true
    max-issue-artifacts: 0
---

Create at most one issue for concrete, eligible work. Use the configured
labels. Do not change an existing issue when title deduplication reuses it.
Automatic issue-type changes are deliberately disabled: a temporary output
reference can resolve to an existing issue, not just one created by this run.

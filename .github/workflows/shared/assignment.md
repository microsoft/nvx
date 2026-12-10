---
import-schema:
  users:
    type: array
    items:
      type: string
    required: true
  labels:
    type: array
    items:
      type: string
    required: true
safe-outputs:
  assign-to-user:
    max: 1
    allowed: ${{ github.aw.import-inputs.users }}
    blocked: [copilot, "*[bot]"]
    target: "*"
    required-labels: ${{ github.aw.import-inputs.labels }}
---

Assign only the issue created or explicitly selected for this run, only to a
configured user, and only when assignment is part of the workflow's task.
Do not remove existing assignees or assign a coding agent.

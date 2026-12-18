---
jobs:
  agent:
    timeout-minutes: 60
steps:
  - name: Prepare agent environment
    id: nvx-environment
    uses: ./.github/actions/setup-agent-environment
    with:
      python-environment: /tmp/gh-aw/agent/nvx-python
  - name: Check agent preflight
    shell: bash
    run: |
      set -euo pipefail
      if [[ "${NVX_COPILOT_SETUP:-}" != complete ]]; then
        printf '::error::Agent environment setup did not complete (status=%s; failed=%s)\n' \
          "${NVX_COPILOT_SETUP:-unset}" "${NVX_COPILOT_SETUP_FAILED:-unavailable}" >&2
        exit 1
      fi
      test "$(git remote get-url origin)" = "https://github.com/microsoft/nvx"
      git fetch --no-tags --no-recurse-submodules origin dev
      python3 scripts/nvx.py verify
      test "$(git -C openvmm rev-parse HEAD)" = "$(git rev-parse HEAD:openvmm)"
      python3 - <<'PY'
      import fcntl

      with open("/dev/kvm", "r+b", buffering=0) as kvm:
          version = fcntl.ioctl(kvm.fileno(), 0xAE00)  # KVM_GET_API_VERSION
      if version != 12:
          raise SystemExit(f"Unexpected KVM API version: {version} (expected 12)")
      PY
      mkdir -p /tmp/gh-aw/agent
      printf '%s\n' 'NVX-SMOKE-PREFLIGHT-OK: repository, dev, verification, OpenVMM pin, KVM access' \
        > /tmp/gh-aw/agent/nvx-preflight.txt
      cat /tmp/gh-aw/agent/nvx-preflight.txt >> "${GITHUB_STEP_SUMMARY}"
---

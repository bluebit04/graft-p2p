#!/usr/bin/env bash
# Print the VPS Graft node ticket from the local peer-discovery /status (no token needed).
# Usage: ./deploy/fetch-vps-ticket.sh [ssh-host]
# Uses :5101 (public status); the :7101 control plane needs the control token.
set -euo pipefail

HOST="${1:-vps}"
SSH_BIN="${SSH_BIN:-/usr/bin/ssh}"
STATUS_JSON="$("${SSH_BIN}" -o BatchMode=yes "${HOST}" \
  'curl -sf http://127.0.0.1:5101/status')"
python3 -c 'import json,sys; print(json.load(sys.stdin)["ticket"])' <<<"${STATUS_JSON}"

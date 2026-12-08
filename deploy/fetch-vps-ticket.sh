#!/usr/bin/env bash
# Print the VPS Graft node ticket from loopback /status.
# Usage: ./deploy/fetch-vps-ticket.sh [ssh-host]
# Prefers :7101; falls back to legacy :18080 / :8080 during transition.
set -euo pipefail

HOST="${1:-vps}"
SSH_BIN="${SSH_BIN:-/usr/bin/ssh}"
STATUS_JSON="$("${SSH_BIN}" -o BatchMode=yes "${HOST}" \
  'curl -sf http://127.0.0.1:7101/status || curl -sf http://127.0.0.1:18080/status || curl -sf http://127.0.0.1:8080/status')"
python3 -c 'import json,sys; print(json.load(sys.stdin)["ticket"])' <<<"${STATUS_JSON}"

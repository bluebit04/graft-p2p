#!/usr/bin/env bash
# Install Graft binary + systemd unit on the current host.
# Usage:
#   sudo ./deploy/install-node.sh /path/to/graft [/path/to/graft.env]
set -euo pipefail

BIN_SRC="${1:-}"
ENV_SRC="${2:-}"

if [[ -z "${BIN_SRC}" || ! -x "${BIN_SRC}" ]]; then
  echo "usage: $0 /path/to/graft [graft.env]" >&2
  exit 1
fi

if [[ "$(id -u)" -ne 0 ]]; then
  echo "run as root" >&2
  exit 1
fi

install -d -m 0755 /opt/graft /var/lib/graft /etc/graft
install -m 0755 "${BIN_SRC}" /opt/graft/graft

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
install -m 0644 "${SCRIPT_DIR}/graft.service" /etc/systemd/system/graft.service

if [[ -n "${ENV_SRC}" ]]; then
  install -m 0600 "${ENV_SRC}" /etc/graft/graft.env
elif [[ ! -f /etc/graft/graft.env ]]; then
  install -m 0600 "${SCRIPT_DIR}/graft.env.example" /etc/graft/graft.env
  echo "wrote /etc/graft/graft.env from example — edit GRAFT_ARGS before start" >&2
fi

# ffmpeg required for publish/transcode
if ! command -v ffmpeg >/dev/null 2>&1; then
  if command -v apt-get >/dev/null 2>&1; then
    apt-get update -qq
    DEBIAN_FRONTEND=noninteractive apt-get install -y -qq ffmpeg curl ca-certificates
  elif command -v dnf >/dev/null 2>&1; then
    dnf install -y ffmpeg curl ca-certificates
  else
    echo "warning: ffmpeg not found; install it before publishing video" >&2
  fi
fi

systemctl daemon-reload
systemctl enable graft.service
systemctl restart graft.service
systemctl --no-pager --full status graft.service || true
echo "installed. check: curl -sf http://127.0.0.1:5101/status"
echo "control plane (loopback :7101) token: /var/lib/graft/control.token (owner-only)"

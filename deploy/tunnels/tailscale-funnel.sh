#!/usr/bin/env bash
set -euo pipefail

# SplitFlow Tailscale Funnel Loopback Mapper
# Exposes ONLY loopback 127.0.0.1:${SPLITFLOW_PORT:-8765} via Tailscale Funnel HTTPS.
# Usage:
#   ./deploy/tunnels/tailscale-funnel.sh           # enable background funnel
#   ./deploy/tunnels/tailscale-funnel.sh --status  # inspect funnel status
#   ./deploy/tunnels/tailscale-funnel.sh --off     # disable funnel

SPLITFLOW_HOST="${SPLITFLOW_HOST:-127.0.0.1}"
SPLITFLOW_PORT="${SPLITFLOW_PORT:-8765}"

if [[ "${SPLITFLOW_HOST}" != "127.0.0.1" && "${SPLITFLOW_HOST}" != "::1" ]]; then
  echo "ERROR: SPLITFLOW_HOST must be loopback (127.0.0.1 or ::1), got '${SPLITFLOW_HOST}'" >&2
  exit 1
fi

if ! [[ "${SPLITFLOW_PORT}" =~ ^[0-9]+$ ]] || (( SPLITFLOW_PORT < 1 || SPLITFLOW_PORT > 65535 )); then
  echo "ERROR: SPLITFLOW_PORT must be an integer in 1..65535, got '${SPLITFLOW_PORT}'" >&2
  exit 1
fi

if ! command -v tailscale >/dev/null 2>&1; then
  echo "ERROR: 'tailscale' CLI not found on PATH. Install Tailscale first." >&2
  exit 1
fi

case "${1:-}" in
  --status)
    exec tailscale funnel status
    ;;
  --off)
    exec tailscale funnel --https=443 off
    ;;
  "")
    echo "Mapping Tailscale Funnel HTTPS -> http://127.0.0.1:${SPLITFLOW_PORT}"
    exec tailscale funnel --bg "${SPLITFLOW_PORT}"
    ;;
  *)
    echo "Usage: $0 [--status | --off]" >&2
    exit 2
    ;;
esac

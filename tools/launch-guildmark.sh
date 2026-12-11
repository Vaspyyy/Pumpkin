#!/usr/bin/env bash
# Launch the Guildmark RPG Launcher (`gpui-fast`) with supervised PunyPumpkin sidecar,
# PunyHorizon Vulkan client, and 1-click encrypted Co-Op.
#
# Usage:
#   ./tools/launch-guildmark.sh               # incremental build (if needed) + open Guildmark Launcher
#   ./tools/launch-guildmark.sh --skip-build  # instant launch using existing binaries

set -euo pipefail

PUMPKIN_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
HORIZON_DIR="${HORIZON_DIR:-/home/ransom/Projekte/horizon}"
LAUNCHER_DIR="$HORIZON_DIR/guildmark-launcher"

SKIP_BUILD=0
EXTRA_ARGS=()
while [[ $# -gt 0 ]]; do
  case "$1" in
    --skip-build|-n) SKIP_BUILD=1; shift ;;
    -h|--help)
      sed -n '2,8p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *) EXTRA_ARGS+=("$1"); shift ;;
  esac
done

if [[ "$SKIP_BUILD" -eq 0 ]]; then
  echo "==> Building PunyPumpkin, PunyHorizon, and Guildmark Launcher in parallel..."
  (cd "$PUMPKIN_DIR" && cargo build --profile prof-fast -p pumpkin) &
  PID_PK=$!
  (cd "$HORIZON_DIR" && cargo build --profile fast -p horizon-game) &
  PID_HZ=$!
  (cd "$LAUNCHER_DIR" && cargo build --profile fast) &
  PID_LN=$!
  FAIL=0
  wait "$PID_PK" || FAIL=1
  wait "$PID_HZ" || FAIL=1
  wait "$PID_LN" || FAIL=1
  if [[ "$FAIL" -ne 0 ]]; then
    echo "ERROR: Build failed." >&2
    exit 1
  fi
fi

LAUNCHER_BIN="$LAUNCHER_DIR/target/fast/guildmark-launcher"
if [[ ! -x "$LAUNCHER_BIN" ]]; then
  echo "ERROR: Missing Guildmark Launcher binary at $LAUNCHER_BIN (run without --skip-build)" >&2
  exit 1
fi

exec "$LAUNCHER_BIN" "${EXTRA_ARGS[@]}"

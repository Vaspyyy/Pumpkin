#!/usr/bin/env bash
# One-command build + sidecar PunyPumpkin + PunyHorizon instant-play script for Guildmark Fusion.
#
# Usage:
#   ./tools/play-guildmark.sh                 # incremental rebuild + play EXISTING world on same seed
#   ./tools/play-guildmark.sh --remake        # rebuild + regenerate world chunks & LOD cache on SAME seed
#   ./tools/play-guildmark.sh --skip-build    # instant ~1-2s launch without recompiling
#   ./tools/play-guildmark.sh --seed 12345678 # switch to a specific seed (remakes world cleanly)
#   ./tools/play-guildmark.sh --wonders 1     # preview Era V World-Wonder #0 on the horizon
#   ./tools/play-guildmark.sh --survival      # start in Survival instead of Creative flight
#   ./tools/play-guildmark.sh --setup-only    # prepare dev folders/configs without launching the window
#   ./tools/play-guildmark.sh --install       # also update ~/.local/share/horizon-launcher binary
#   ./tools/play-guildmark.sh --render-distance 32

set -euo pipefail

PUMPKIN_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
HORIZON_DIR="${HORIZON_DIR:-/home/ransom/Projekte/horizon}"
DEV_ROOT="${GUILDMARK_DEV_ROOT:-$HOME/.local/share/guildmark-dev}"
LAUNCHER_RES_DEFAULT="$HOME/.local/share/horizon-launcher/versions/punypumpkin-lod-fe4c662/.local/horizon-client/26.3"
LAUNCHER_BIN_DEFAULT="$HOME/.local/share/horizon-launcher/versions/punypumpkin-lod-fe4c662/horizon-client"
RESOURCES_DIR="${HORIZON_RESOURCES:-$LAUNCHER_RES_DEFAULT}"

PORT="${GUILDMARK_PORT:-25577}"
SEED_EXPLICIT=0
SEED="${GUILDMARK_SEED:-12345678}"
GAMEMODE="Creative"
RENDER_DISTANCE="24"
VIEW_DISTANCE="24"
WONDERS_MASK="${GUILDMARK_WONDERS_MASK:-0}"
FRESH=0
SKIP_BUILD=0
SETUP_ONLY=0
INSTALL_LAUNCHER=0
PLAYER_NAME="${GUILDMARK_PLAYER:-Vaspy}"
EXTRA_CLIENT_ARGS=()

while [[ $# -gt 0 ]]; do
  case "$1" in
    --fresh|--remake) FRESH=1; shift ;;
    --skip-build|-n) SKIP_BUILD=1; shift ;;
    --setup-only) SETUP_ONLY=1; shift ;;
    --seed) SEED="$2"; SEED_EXPLICIT=1; shift 2 ;;
    --port) PORT="$2"; shift 2 ;;
    --survival) GAMEMODE="Survival"; shift ;;
    --creative) GAMEMODE="Creative"; shift ;;
    --render-distance|--rd) RENDER_DISTANCE="$2"; VIEW_DISTANCE="$2"; shift 2 ;;
    --wonders) WONDERS_MASK="$2"; shift 2 ;;
    --name) PLAYER_NAME="$2"; shift 2 ;;
    --dir) DEV_ROOT="$2"; shift 2 ;;
    --install|--install-launcher) INSTALL_LAUNCHER=1; shift ;;
    -h|--help)
      sed -n '2,14p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *) EXTRA_CLIENT_ARGS+=("$1"); shift ;;
  esac
done

if [[ ! -d "$HORIZON_DIR" ]]; then
  echo "ERROR: PunyHorizon repo not found at $HORIZON_DIR (set HORIZON_DIR=...)" >&2
  exit 1
fi
if [[ ! -d "$RESOURCES_DIR" ]]; then
  echo "ERROR: Prepared MC 26.3 resources not found at $RESOURCES_DIR (set HORIZON_RESOURCES=...)" >&2
  exit 1
fi

# 1. Incremental rebuild of PunyPumpkin + PunyHorizon in parallel
if [[ "$SKIP_BUILD" -eq 0 ]]; then
  echo "==> Building PunyPumpkin (prof-fast) and PunyHorizon (-p horizon-game, fast) in parallel..."
  (cd "$PUMPKIN_DIR" && cargo build --profile prof-fast -p pumpkin) &
  PID_PK=$!
  (cd "$HORIZON_DIR" && cargo build --profile fast -p horizon-game) &
  PID_HZ=$!
  FAIL=0
  wait "$PID_PK" || FAIL=1
  wait "$PID_HZ" || FAIL=1
  if [[ "$FAIL" -ne 0 ]]; then
    echo "ERROR: Build failed." >&2
    exit 1
  fi
fi

PUMPKIN_BIN="$PUMPKIN_DIR/target/prof-fast/pumpkin"
HORIZON_BIN="$HORIZON_DIR/target/fast/horizon-client"

if [[ ! -x "$PUMPKIN_BIN" ]]; then
  echo "ERROR: Missing PunyPumpkin binary at $PUMPKIN_BIN (run without --skip-build)" >&2
  exit 1
fi
if [[ ! -x "$HORIZON_BIN" ]]; then
  echo "ERROR: Missing PunyHorizon binary at $HORIZON_BIN (run without --skip-build)" >&2
  exit 1
fi

if [[ "$INSTALL_LAUNCHER" -eq 1 && -d "$(dirname "$LAUNCHER_BIN_DEFAULT")" ]]; then
  echo "==> Atomically updating Horizon Launcher binary: $LAUNCHER_BIN_DEFAULT"
  cp "$HORIZON_BIN" "${LAUNCHER_BIN_DEFAULT}.new"
  mv -f "${LAUNCHER_BIN_DEFAULT}.new" "$LAUNCHER_BIN_DEFAULT"
fi

# 2. Prepare isolated dev sidecar & game directory (never touches main Horizon saves)
SERVER_DIR="$DEV_ROOT/server"
GAME_DIR="$DEV_ROOT/client"
HOME_DIR="$DEV_ROOT/home"
mkdir -p "$SERVER_DIR" "$GAME_DIR" "$HOME_DIR"

# Copy user's graphics/keybind prefs once on first run for instant comfort,
# link shaderpacks/resourcepacks, and ensure 256-chunk far-LOD distance is enabled!
for cfg in options.txt horizon-graphics.txt horizon-extras.txt; do
  if [[ ! -f "$GAME_DIR/$cfg" && -f "$HOME/.local/share/horizon/$cfg" ]]; then
    cp "$HOME/.local/share/horizon/$cfg" "$GAME_DIR/$cfg"
  fi
done
for pack_dir in shaderpacks resourcepacks; do
  if [[ ! -e "$GAME_DIR/$pack_dir" && -d "$HOME/.local/share/horizon/$pack_dir" ]]; then
    ln -s "$HOME/.local/share/horizon/$pack_dir" "$GAME_DIR/$pack_dir"
  fi
done
if [[ -f "$GAME_DIR/horizon-graphics.txt" ]]; then
  sed -i 's/^lodDistance:0$/lodDistance:256/' "$GAME_DIR/horizon-graphics.txt"
else
  printf 'lodDistance:256\nfarDetail:full\n' > "$GAME_DIR/horizon-graphics.txt"
fi

SEED_MARKER="$SERVER_DIR/.last_seed"
if [[ "$SEED_EXPLICIT" -eq 0 && -z "${GUILDMARK_SEED:-}" && -f "$SEED_MARKER" ]]; then
  SEED="$(cat "$SEED_MARKER")"
fi
if [[ -f "$SEED_MARKER" && "$(cat "$SEED_MARKER")" != "$SEED" ]]; then
  echo "==> Seed changed ($(cat "$SEED_MARKER") -> $SEED): resetting dev world & LOD cache"
  FRESH=1
fi

if [[ "$FRESH" -eq 1 ]]; then
  echo "==> Cleaning dev world & stale server-terrain LOD cache..."
  rm -rf "$SERVER_DIR/world" "$GAME_DIR/server-terrain" "$HOME_DIR/server-terrain"
fi
echo "$SEED" > "$SEED_MARKER"

cat > "$SERVER_DIR/pumpkin.toml" <<EOF
seed = "$SEED"
default_difficulty = "Normal"
op_permission_level = 4
allow_nether = true
allow_end = true
hardcore = false
tps = 20.0
default_gamemode = "$GAMEMODE"
force_gamemode = true
scrub_ips = false
use_favicon = false
default_level_name = "world"
allow_chat_reports = false
white_list = false
enforce_whitelist = false
accepts_transfers = true
allow_flight = true
spawn_protection = 0
initial_enabled_packs = ["vanilla"]
initial_disabled_packs = []

[logging]
enabled = true
level = "info"
threads = false
thread_ids = false
target = false
color = true
timestamp = true
timestamp_format = "[hour]:[minute]:[second]"
file = "latest.log"

[world]
lighting = "default"
autosave_ticks = 6000

[world.chunk]
type = "pump"

[networking.java]
enabled = true
address = "127.0.0.1:$PORT"
encryption = false
online_mode = false
max_players = 8
view_distance = $VIEW_DISTANCE
simulation_distance = 12
keep_alive_time = 15
motd = "Guildmark Fusion Local Dev Sidecar"

[networking.java.compression]
enabled = true
threshold = 512
level = 1

[networking.bedrock]
enabled = false
EOF

if [[ "$SETUP_ONLY" -eq 1 ]]; then
  echo "==> Setup complete! Dev Chronicle ready at $DEV_ROOT (seed=$SEED, port=$PORT, lodDistance=256)."
  echo "    PunyPumpkin: $PUMPKIN_BIN"
  echo "    PunyHorizon: $HORIZON_BIN"
  exit 0
fi

# 3. Launch supervised sidecar PunyPumpkin and auto-stop on exit
SERVER_LOG="$SERVER_DIR/sidecar.log"
SERVER_PID=""
cleanup() {
  if [[ -n "$SERVER_PID" ]] && kill -0 "$SERVER_PID" 2>/dev/null; then
    echo "==> Stopping sidecar PunyPumpkin (pid $SERVER_PID)..."
    kill -TERM "$SERVER_PID" 2>/dev/null || true
    for _ in $(seq 1 30); do
      kill -0 "$SERVER_PID" 2>/dev/null || break
      sleep 0.1
    done
    kill -KILL "$SERVER_PID" 2>/dev/null || true
  fi
}
trap cleanup EXIT INT TERM

echo "==> Starting sidecar PunyPumpkin on 127.0.0.1:$PORT (seed=$SEED, gamemode=$GAMEMODE, wonders=$WONDERS_MASK)..."
(cd "$SERVER_DIR" && GUILDMARK_WONDERS_MASK="$WONDERS_MASK" "$PUMPKIN_BIN" > "$SERVER_LOG" 2>&1) &
SERVER_PID=$!

# Wait until TCP port is open (typically 15-60ms!)
READY=0
for _ in $(seq 1 100); do
  if ! kill -0 "$SERVER_PID" 2>/dev/null; then
    echo "ERROR: PunyPumpkin exited early! Last log lines:" >&2
    tail -n 30 "$SERVER_LOG" >&2
    exit 1
  fi
  if python3 -c "import socket,sys; s=socket.socket(); s.settimeout(0.05); sys.exit(0 if s.connect_ex(('127.0.0.1', $PORT))==0 else 1)" 2>/dev/null; then
    READY=1
    break
  fi
  sleep 0.05
done

if [[ "$READY" -ne 1 ]]; then
  echo "ERROR: PunyPumpkin did not open port $PORT in time. Log:" >&2
  tail -n 30 "$SERVER_LOG" >&2
  exit 1
fi

echo "==> Sidecar ready! Launching PunyHorizon straight into 127.0.0.1:$PORT (rd=$RENDER_DISTANCE)..."
HORIZON_HOME="$HOME_DIR" "$HORIZON_BIN" \
  --resources "$RESOURCES_DIR" \
  --game-dir "$GAME_DIR" \
  --home "$HOME_DIR" \
  --render-distance "$RENDER_DISTANCE" \
  --name "$PLAYER_NAME" \
  --quickPlayMultiplayer "127.0.0.1:$PORT" \
  "${EXTRA_CLIENT_ARGS[@]}"

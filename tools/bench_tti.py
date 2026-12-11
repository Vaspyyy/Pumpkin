#!/usr/bin/env python3
"""
Guildmark Fusion Phase B — Automated 3-Tier Time-To-Interactive (TTI) Benchmark
& Functional E2E Suite (Sidecar Watchdog + 2-Client Encrypted Co-Op).

All runs execute inside an isolated temporary directory (`HORIZON_HOME`, `XDG_DATA_HOME`,
`XDG_CONFIG_HOME`, `GUILDMARK_LAUNCHER_HOME`, `HORIZON_NO_AUDIO=1`, `--offscreen`) so
user launcher/client configs are never modified.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

PUMPKIN_BIN = Path(
    os.environ.get(
        "GUILDMARK_PUMPKIN_BIN",
        "/home/ransom/.t3/worktrees/Pumpkin/t3-2eef95f6-812ba19077fe7fda/target/prof-fast/pumpkin",
    )
)
HORIZON_BIN = Path(
    os.environ.get(
        "GUILDMARK_HORIZON_BIN",
        "/home/ransom/Projekte/horizon/target/fast/horizon-client",
    )
)
LAUNCHER_BIN = Path(
    os.environ.get(
        "GUILDMARK_LAUNCHER_BIN",
        "/home/ransom/Projekte/horizon/guildmark-launcher/target/fast/guildmark-launcher",
    )
)
RESOURCES_DIR = Path(
    os.environ.get(
        "GUILDMARK_RESOURCES_DIR",
        "/home/ransom/.local/share/horizon-launcher/versions/punypumpkin-lod-fe4c662/.local/horizon-client/26.3",
    )
)

READY_RE = re.compile(r"GUILDMARK_READY\s+.*port=(\d+)")
LOD_RE = re.compile(r"PunyPumpkin continental LOD")
PHYS_RE = re.compile(r"Guildmark TTI physics_and_rpg_ready\s+chunks=(\d+)")
ACK_RE = re.compile(r"Guildmark TTI input_ack_rtt_done\s+rtt_ms=(\d+)\s+chunks=(\d+)")
COOP_HOST_RE = re.compile(r"COOP_HOST_READY\s+code=(\S+)\s+host_port=(\d+)")
COOP_BRIDGE_RE = re.compile(r"COOP_BRIDGE_READY\s+addr=(\S+)\s+direct=(\S+)")


def write_server_config(server_dir: Path, seed: str, view_distance: int = 16) -> None:
    server_dir.mkdir(parents=True, exist_ok=True)
    cfg = f"""seed = "{seed}"
default_difficulty = "Normal"
op_permission_level = 4
allow_nether = true
allow_end = true
hardcore = false
tps = 20.0
default_gamemode = "Creative"
force_gamemode = false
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
color = false
timestamp = false
file = "latest.log"

[world]
lighting = "default"
autosave_ticks = 6000

[world.chunk]
type = "pump"

[networking.java]
enabled = true
address = "127.0.0.1:0"
encryption = false
online_mode = false
max_players = 8
view_distance = {view_distance}
simulation_distance = 12
keep_alive_time = 15
motd = "Guildmark TTI Bench"

[networking.java.compression]
enabled = true
threshold = 512
level = 1

[networking.bedrock]
enabled = false
"""
    (server_dir / "pumpkin.toml").write_text(cfg)


def isolated_env(base_dir: Path) -> dict[str, str]:
    env = os.environ.copy()
    env["XDG_DATA_HOME"] = str(base_dir / "xdg_data")
    env["XDG_CONFIG_HOME"] = str(base_dir / "xdg_config")
    env["HORIZON_HOME"] = str(base_dir / "horizon_home")
    env["GUILDMARK_LAUNCHER_HOME"] = str(base_dir / "launcher_home")
    env["HORIZON_NO_AUDIO"] = "1"
    env["HORIZON_LAUNCHER_NO_SELF_UPDATE"] = "1"
    env["HORIZON_FRIENDS_UPNP"] = "0"
    env["HORIZON_FRIENDS_LOOPBACK"] = "1"
    env["RUST_LOG"] = "info"
    return env


def prepare_client_dirs(base_dir: Path, lod_distance: int = 128) -> tuple[Path, Path]:
    game_dir = base_dir / "client_game"
    home_dir = base_dir / "horizon_home"
    game_dir.mkdir(parents=True, exist_ok=True)
    home_dir.mkdir(parents=True, exist_ok=True)
    (game_dir / "horizon-graphics.txt").write_text(
        f"lodDistance:{lod_distance}\nfarDetail:full\n"
    )
    return game_dir, home_dir


def spawn_sidecar(
    server_dir: Path,
    seed: str,
    env: dict[str, str],
    parent_pid: int | None = None,
) -> tuple[subprocess.Popen[str], int, float, Path]:
    write_server_config(server_dir, seed)
    ready_file = server_dir / "sidecar_ready.json"
    if ready_file.exists():
        ready_file.unlink()
    cmd = [
        str(PUMPKIN_BIN),
        "--world",
        str(server_dir),
        "--bind",
        "127.0.0.1:0",
        "--offline",
        "--seed",
        seed,
        "--gamemode",
        "Creative",
        "--ready-file",
        str(ready_file),
    ]
    if parent_pid is not None:
        cmd += ["--parent-pid", str(parent_pid)]

    t0 = time.perf_counter()
    proc = subprocess.Popen(
        cmd,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        bufsize=1,
        env=env,
    )
    port = None
    assert proc.stdout is not None
    lines_seen: list[str] = []
    deadline = t0 + 25.0
    for line in proc.stdout:
        lines_seen.append(line.rstrip())
        m = READY_RE.search(line)
        if m:
            port = int(m.group(1))
            break
        if time.perf_counter() > deadline:
            break

    ready_ms = (time.perf_counter() - t0) * 1000.0
    if port is None:
        proc.kill()
        raise RuntimeError(
            "PunyPumpkin did not print GUILDMARK_READY:\n" + "\n".join(lines_seen[-20:])
        )

    # Background stdout drainer so pipe never blocks
    def _drain() -> None:
        assert proc.stdout is not None
        for _ in proc.stdout:
            pass

    threading.Thread(target=_drain, daemon=True).start()
    return proc, port, ready_ms, ready_file


def stop_proc(proc: subprocess.Popen[str] | None, timeout: float = 4.0) -> None:
    if proc is None or proc.poll() is not None:
        return
    try:
        proc.terminate()
        proc.wait(timeout=timeout)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=2.0)


def run_client_until_interactive(
    addr: str,
    base_dir: Path,
    env: dict[str, str],
    player_name: str,
    t_click: float,
    timeout_s: float = 35.0,
) -> dict[str, float | int | bool]:
    game_dir, home_dir = prepare_client_dirs(base_dir)
    cmd = [
        str(HORIZON_BIN),
        "--offscreen",
        "--resources",
        str(RESOURCES_DIR),
        "--game-dir",
        str(game_dir),
        "--home",
        str(home_dir),
        "--render-distance",
        "12",
        "--name",
        player_name,
        "--quickPlayMultiplayer",
        addr,
    ]
    proc = subprocess.Popen(
        cmd,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        bufsize=1,
        env=env,
    )
    assert proc.stdout is not None

    t_lod_ms: float | None = None
    t_phys_ms: float | None = None
    t_interactive_ms: float | None = None
    ack_rtt_ms: int | None = None
    chunks_at_ack: int = 0
    tail_lines: list[str] = []

    def _reader() -> None:
        nonlocal t_lod_ms, t_phys_ms, t_interactive_ms, ack_rtt_ms, chunks_at_ack
        assert proc.stdout is not None
        for raw in proc.stdout:
            line = raw.rstrip()
            tail_lines.append(line)
            if len(tail_lines) > 40:
                tail_lines.pop(0)
            now_ms = (time.perf_counter() - t_click) * 1000.0
            if t_lod_ms is None and LOD_RE.search(line):
                t_lod_ms = now_ms
            if t_phys_ms is None and PHYS_RE.search(line):
                t_phys_ms = now_ms
            m_ack = ACK_RE.search(line)
            if m_ack:
                ack_rtt_ms = int(m_ack.group(1))
                chunks_at_ack = int(m_ack.group(2))
                t_interactive_ms = now_ms
                break

    th = threading.Thread(target=_reader, daemon=True)
    th.start()
    th.join(timeout=timeout_s)
    stop_proc(proc)

    if t_interactive_ms is None:
        raise RuntimeError(
            f"Client {player_name} did not reach input_ack_rtt_done within {timeout_s}s.\n"
            + "\n".join(tail_lines[-25:])
        )

    return {
        "t_lod_ms": round(t_lod_ms or 0.0, 1),
        "t_physics_and_rpg_ready_ms": round(t_phys_ms or t_interactive_ms, 1),
        "t_interactive_ms": round(t_interactive_ms, 1),
        "server_ack_rtt_ms": ack_rtt_ms or 0,
        "chunks_loaded": chunks_at_ack,
    }


def bench_three_tiers() -> dict[str, dict[str, float | int | bool]]:
    results: dict[str, dict[str, float | int | bool]] = {}

    with tempfile.TemporaryDirectory(prefix="guildmark_tti_") as tmp:
        root = Path(tmp)
        env = isolated_env(root)

        # ---- Tier 1: Cold Start (CONTINUE) — brand new world & fresh client cache ----
        server_dir = root / "chronicle_a" / "server"
        t_click = time.perf_counter()
        srv, port, srv_ms, ready_file = spawn_sidecar(server_dir, "12345678", env)
        try:
            ready_json = json.loads(ready_file.read_text())
            assert ready_json["port"] == port and ready_json["worldgen_version"] == 2
            m = run_client_until_interactive(
                f"127.0.0.1:{port}", root, env, "TTICold", t_click
            )
            results["cold_start"] = {
                "t_server_ready_ms": round(srv_ms, 1),
                **m,
                "target_ms": 3500,
                "passed": float(m["t_interactive_ms"]) < 3500.0,
            }
        finally:
            stop_proc(srv)

        # ---- Tier 2A: Warm Start (CONTINUE, on-demand sidecar) ----
        t_click = time.perf_counter()
        srv, port, srv_ms, _ = spawn_sidecar(server_dir, "12345678", env)
        try:
            m = run_client_until_interactive(
                f"127.0.0.1:{port}", root, env, "TTIWarm", t_click
            )
            results["warm_start_ondemand"] = {
                "t_server_ready_ms": round(srv_ms, 1),
                **m,
                "target_ms": 1500,
                "passed": float(m["t_interactive_ms"]) < 1500.0,
            }
        finally:
            stop_proc(srv)

        # ---- Tier 2B: Warm Start (CONTINUE, pre-warmed sidecar already listening!) ----
        srv, port, srv_ms, _ = spawn_sidecar(server_dir, "12345678", env)
        try:
            time.sleep(0.15)  # simulate launcher idle with sidecar pre-warmed
            t_click = time.perf_counter()
            m = run_client_until_interactive(
                f"127.0.0.1:{port}", root, env, "TTIPrewarm", t_click
            )
            results["warm_start_prewarmed"] = {
                "t_server_ready_ms": 0.0,
                "bg_prewarm_ms": round(srv_ms, 1),
                **m,
                "target_ms": 1500,
                "passed": float(m["t_interactive_ms"]) < 1500.0,
            }
        finally:
            stop_proc(srv)

        # ---- Tier 3: New Chronicle Creation (brand-new seed, warm client caches) ----
        new_server_dir = root / "chronicle_new" / "server"
        t_click = time.perf_counter()
        srv, port, srv_ms, _ = spawn_sidecar(new_server_dir, "987654321", env)
        try:
            m = run_client_until_interactive(
                f"127.0.0.1:{port}", root, env, "TTINewChron", t_click
            )
            results["new_chronicle"] = {
                "t_server_ready_ms": round(srv_ms, 1),
                **m,
                "target_ms": 2500,
                "passed": float(m["t_interactive_ms"]) < 2500.0,
            }
        finally:
            stop_proc(srv)

    return results


def test_launcher_assets_and_watchdog() -> dict[str, object]:
    out: dict[str, object] = {}
    with tempfile.TemporaryDirectory(prefix="guildmark_e2e_wd_") as tmp:
        root = Path(tmp)
        env = isolated_env(root)

        # 1. Verify launcher --check-assets decodes all 4 real raster PNGs & initializes store
        res = subprocess.run(
            [str(LAUNCHER_BIN), "--check-assets"],
            capture_output=True,
            text=True,
            env=env,
            check=True,
            timeout=15,
        )
        assert "ASSETS_OK" in res.stdout, f"Unexpected --check-assets output: {res.stdout}"
        out["assets_check"] = res.stdout.strip()

        # 2. Verify --parent-pid watchdog kills PunyPumpkin cleanly when parent disappears
        dummy_parent = subprocess.Popen(["sleep", "60"])
        server_dir = root / "wd_server"
        srv, port, _, _ = spawn_sidecar(
            server_dir, "424242", env, parent_pid=dummy_parent.pid
        )
        try:
            t_kill = time.perf_counter()
            dummy_parent.kill()
            dummy_parent.wait(timeout=2.0)
            srv.wait(timeout=4.0)
            exit_ms = (time.perf_counter() - t_kill) * 1000.0
            out["watchdog"] = {
                "port": port,
                "exit_code": srv.returncode,
                "shutdown_ms": round(exit_ms, 1),
                "passed": True,
            }
        finally:
            stop_proc(srv)
            if dummy_parent.poll() is None:
                dummy_parent.kill()
    return out


def test_two_client_encrypted_coop() -> dict[str, object]:
    with tempfile.TemporaryDirectory(prefix="guildmark_e2e_coop_") as tmp:
        root = Path(tmp)
        env_host = isolated_env(root / "host")
        env_guest = isolated_env(root / "guest")

        server_dir = root / "host" / "server"
        srv, sidecar_port, srv_ms, _ = spawn_sidecar(server_dir, "777888999", env_host)
        host_daemon: subprocess.Popen[str] | None = None
        guest_bridge: subprocess.Popen[str] | None = None
        try:
            # Start encrypted Co-Op host via guildmark-launcher CLI
            host_daemon = subprocess.Popen(
                [
                    str(LAUNCHER_BIN),
                    "--coop-host-daemon",
                    "--sidecar-port",
                    str(sidecar_port),
                    "--direct-port",
                    "0",
                ],
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                bufsize=1,
                env=env_host,
            )
            assert host_daemon.stdout is not None
            invite_code = None
            for line in host_daemon.stdout:
                m = COOP_HOST_RE.search(line)
                if m:
                    invite_code = m.group(1)
                    break
            if not invite_code:
                err = host_daemon.stderr.read() if host_daemon.stderr else ""
                raise RuntimeError(f"Co-Op host daemon failed to emit invite code: {err}")

            # Start encrypted Co-Op guest bridge via guildmark-launcher CLI
            guest_bridge = subprocess.Popen(
                [
                    str(LAUNCHER_BIN),
                    "--coop-guest-bridge",
                    "--code",
                    invite_code,
                ],
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                bufsize=1,
                env=env_guest,
            )
            assert guest_bridge.stdout is not None
            bridge_addr = None
            is_direct = False
            for line in guest_bridge.stdout:
                m = COOP_BRIDGE_RE.search(line)
                if m:
                    bridge_addr = m.group(1)
                    is_direct = m.group(2).lower() == "true"
                    break
            if not bridge_addr:
                err = guest_bridge.stderr.read() if guest_bridge.stderr else ""
                raise RuntimeError(f"Co-Op guest bridge failed: {err}")

            # Connect BOTH Host (direct loopback) and Guest (through encrypted SPAKE2+ChaCha20 tunnel) concurrently!
            host_res: dict[str, object] = {}
            guest_res: dict[str, object] = {}
            errors: list[str] = []

            def _run_host() -> None:
                try:
                    t0 = time.perf_counter()
                    host_res.update(
                        run_client_until_interactive(
                            f"127.0.0.1:{sidecar_port}",
                            root / "host",
                            env_host,
                            "VaspyHost",
                            t0,
                        )
                    )
                except Exception as exc:
                    errors.append(f"host: {exc}")

            def _run_guest() -> None:
                try:
                    t0 = time.perf_counter()
                    guest_res.update(
                        run_client_until_interactive(
                            bridge_addr,
                            root / "guest",
                            env_guest,
                            "FriendGuest",
                            t0,
                        )
                    )
                except Exception as exc:
                    errors.append(f"guest: {exc}")

            t1 = threading.Thread(target=_run_host)
            t2 = threading.Thread(target=_run_guest)
            t1.start()
            t2.start()
            t1.join(timeout=45.0)
            t2.join(timeout=45.0)
            if errors:
                raise RuntimeError("2-Client Co-Op E2E failed:\n" + "\n".join(errors))

            return {
                "sidecar_boot_ms": round(srv_ms, 1),
                "invite_code_len": len(invite_code),
                "direct_tunnel": is_direct,
                "host_client": host_res,
                "guest_client": guest_res,
                "passed": True,
            }
        finally:
            if guest_bridge and guest_bridge.stdin:
                guest_bridge.stdin.close()
            if host_daemon and host_daemon.stdin:
                host_daemon.stdin.close()
            stop_proc(guest_bridge)
            stop_proc(host_daemon)
            stop_proc(srv)


def main() -> int:
    parser = argparse.ArgumentParser(description="Guildmark Phase B TTI & Co-Op E2E Suite")
    parser.add_argument("--skip-tti", action="store_true")
    parser.add_argument("--skip-e2e", action="store_true")
    parser.add_argument("--json-out", type=Path)
    args = parser.parse_args()

    for label, path in [
        ("PunyPumpkin", PUMPKIN_BIN),
        ("PunyHorizon", HORIZON_BIN),
        ("Guildmark Launcher", LAUNCHER_BIN),
    ]:
        if not path.is_file():
            print(f"ERROR: missing {label} binary at {path}", file=sys.stderr)
            return 2

    report: dict[str, object] = {}
    if not args.skip_e2e:
        print("=== [1/3] Launcher Assets & Sidecar Watchdog E2E ===", flush=True)
        report["assets_and_watchdog"] = test_launcher_assets_and_watchdog()
        print(json.dumps(report["assets_and_watchdog"], indent=2), flush=True)

        print("=== [2/3] 2-Client Encrypted Co-Op E2E (SPAKE2 + ChaCha20) ===", flush=True)
        report["coop_2client_e2e"] = test_two_client_encrypted_coop()
        print(json.dumps(report["coop_2client_e2e"], indent=2), flush=True)

    if not args.skip_tti:
        print("=== [3/3] 3-Tier Time-To-Interactive (TTI) Benchmark ===", flush=True)
        report["tti"] = bench_three_tiers()
        print(json.dumps(report["tti"], indent=2), flush=True)

    if args.json_out:
        args.json_out.write_text(json.dumps(report, indent=2) + "\n")

    return 0


if __name__ == "__main__":
    raise SystemExit(main())

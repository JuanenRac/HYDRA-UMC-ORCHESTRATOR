#!/usr/bin/env python3
# =============================================================================
# HYDRA-UMC-ORCHESTRATOR - tools/grasp_camera_sim.py
# Copyright (C) 2026 JuanenRac (Electro Hobby 3D) <electrohobby3d@gmail.com>
# GPL-3.0-or-later - see LICENSE
# =============================================================================
"""A simulated camera for the grasp step, and the check of the whole step against it. No camera, no model.

    python tools/grasp_camera_sim.py serve --scenario held --port 8094
        answers GET /detections like HYDRA-UMC-VISION-NODE does, for trying a configuration by hand

    python tools/grasp_camera_sim.py check --binary PATH/hydra-umc-orchestrator
        starts the orchestrator and the simulated camera on this machine and proves that a mission is completed
        only when the camera clearly sees the part held, in every other scenario it is not
"""
from __future__ import annotations

import argparse
import json
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

HELD = "part_held"
EMPTY = "gripper_empty"


def _seen(label: str, confidence: float, age_ms: int = 20) -> dict:
    return {"label": label, "confidence": confidence, "age_ms": age_ms}


# scenario -> (the list the camera answers, the verdict the orchestrator must give)
SCENARIOS: dict[str, tuple[list[dict], str]] = {
    "held": ([_seen(HELD, 0.95)], "verified"),
    "empty": ([_seen(EMPTY, 0.95)], "failed"),
    "nothing": ([], "unverified"),
    "doubtful": ([_seen(HELD, 0.55)], "unverified"),
    "ambiguous": ([_seen(HELD, 0.9), _seen(EMPTY, 0.7)], "unverified"),
    "stale": ([_seen(HELD, 0.95, 30_000)], "unverified"),
    "garbled": ([{"label": HELD}], "unverified"),
}


class Camera(BaseHTTPRequestHandler):
    def log_message(self, format: str, *args: object) -> None:  # noqa: A002
        pass

    def do_GET(self) -> None:  # noqa: N802
        if self.path != "/detections":
            self.send_response(404)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        body = json.dumps({"detections": SCENARIOS[self.server.scenario][0]}).encode()  # type: ignore[attr-defined]
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def camera_server(scenario: str, port: int) -> ThreadingHTTPServer:
    server = ThreadingHTTPServer(("127.0.0.1", port), Camera)
    server.scenario = scenario  # type: ignore[attr-defined]
    return server


def _free_port() -> int:
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


def _call(port: int, method: str, path: str, body: dict | None = None) -> tuple[int, dict]:
    data = None if body is None else json.dumps(body).encode()
    request = urllib.request.Request(f"http://127.0.0.1:{port}{path}", data=data, method=method, headers={"Content-Type": "application/json"})
    try:
        with urllib.request.urlopen(request, timeout=10) as answer:
            return answer.status, json.loads(answer.read() or b"{}")
    except urllib.error.HTTPError as error:
        return error.code, json.loads(error.read() or b"{}")


def check(binary: Path) -> int:
    camera = camera_server("nothing", 0)
    threading.Thread(target=camera.serve_forever, daemon=True).start()
    failures: list[str] = []
    with tempfile.TemporaryDirectory() as folder:
        config = Path(folder) / "config.json"
        config.write_text(json.dumps({"grasp_verification": {"enabled": True, "max_age_ms": 2000, "camera": {
            "robots": {"arm-1": f"http://127.0.0.1:{camera.server_address[1]}"}, "held_label": HELD, "empty_labels": [EMPTY], "min_confidence": 0.8}}}), encoding="utf-8")
        port = _free_port()
        log = Path(folder) / "orchestrator.log"
        with log.open("wb") as output:
            process = subprocess.Popen([str(binary), "serve", "--addr", "127.0.0.1", "--port", str(port), "--data-dir", str(Path(folder) / "data"), "--config", str(config)],
                                       stdout=output, stderr=subprocess.STDOUT, cwd=folder)
            try:
                for _ in range(100):
                    try:
                        _call(port, "GET", "/missions")
                        break
                    except OSError:
                        time.sleep(0.1)
                for number, (scenario, (_, expected)) in enumerate(SCENARIOS.items()):
                    camera.scenario = scenario  # type: ignore[attr-defined]
                    mission = f"m{number}"
                    _call(port, "POST", "/missions", {"id": mission})
                    _call(port, "POST", f"/missions/{mission}/dispatch", {"node": "arm-1"})
                    _call(port, "POST", f"/missions/{mission}/start")
                    gripped = int(time.time() * 1000) - 200
                    _, answer = _call(port, "POST", f"/missions/{mission}/grasp-verify", {"grippedAtMs": gripped})
                    status, _ = _call(port, "POST", f"/missions/{mission}/complete")
                    right = answer.get("verdict") == expected and (status == 200) == (expected == "verified")
                    print(f"{'PASS' if right else 'FAIL'} {scenario}: verdict {answer.get('verdict')} {answer.get('reasons')}, complete answered {status}")
                    if not right:
                        failures.append(scenario)
            finally:
                process.terminate()
                process.wait(timeout=10)
                camera.shutdown()
    print(f"GRASP_CAMERA={'FAIL ' + ', '.join(failures) if failures else 'PASS'}")
    return 1 if failures else 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    serve = commands.add_parser("serve", help="answer GET /detections with one scenario")
    serve.add_argument("--scenario", choices=sorted(SCENARIOS), default="held")
    serve.add_argument("--port", type=int, default=8094)
    run = commands.add_parser("check", help="prove the whole step with the orchestrator binary")
    run.add_argument("--binary", type=Path, required=True)
    args = parser.parse_args(argv)
    if args.command == "check":
        return check(args.binary.resolve())
    server = camera_server(args.scenario, args.port)
    print(f"simulated camera ({args.scenario}) on 127.0.0.1:{args.port}")
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

#!/usr/bin/env python3
"""Start a throwaway HTTP server on loopback with scans disabled. No real API keys."""
import http.client
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time


def request(port, path, payload=None):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=3)
    try:
        if payload is None:
            conn.request("GET", path)
        else:
            conn.request("POST", path, json.dumps(payload),
                         {"Content-Type": "application/json"})
        res = conn.getresponse()
        return res.status, res.read()
    finally:
        conn.close()


def smoke(exe):
    with tempfile.TemporaryDirectory(prefix="numruster-smoke-") as name:
        root = Path(name)
        with socket.socket() as probe:
            probe.bind(("127.0.0.1", 0))
            port = probe.getsockname()[1]
        config = {
            "host": "http://fixture.invalid",
            "port": str(port),
            "proxy": "",
            "useproxy": False,
            "tmdbtoken": "Bearer test-only",
            "aigkey": "test-only",
        }
        (root / "config.yml").write_text(json.dumps(config), encoding="utf-8")
        env = {k: v for k, v in os.environ.items() if not k.endswith("_RUTOR")}
        proc = subprocess.Popen(
            [str(exe), "--data-dir", str(root), "--bind", "127.0.0.1", "--serve-only"],
            cwd=root, env=env,
        )
        try:
            deadline = time.monotonic() + 10
            while proc.poll() is None and time.monotonic() < deadline:
                try:
                    status, index = request(port, "/")
                    break
                except ConnectionRefusedError:
                    time.sleep(0.05)
            else:
                raise RuntimeError("HTTP server did not start")
            assert status == 200 and b"/search?query=" in index
            assert request(port, "/search")[0] == 400
            assert request(port, "/search?query=smoke") == (200, b"[]")
            assert request(port, "/settings/")[0] == 200
            assert request(port, "/js/jquery.min.js")[0] == 200
            status, payload = request(port, "/api/settings")
            assert status == 200 and json.loads(payload)["settings"] == config
            config["port"] = str(38888 if port != 38888 else 38889)
            status, payload = request(port, "/api/settings", config)
            assert status == 200 and json.loads(payload)["restart_required"]
            assert request(port, "/api/settings", {"port": "0"})[0] == 400
            assert (root / "db/numruster.sqlite3").exists()
        finally:
            if proc.poll() is None:
                proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
                raise
        assert proc.returncode == 0, proc.returncode
        print("NUMRuster loopback smoke test passed")


if __name__ == "__main__":
    smoke(Path(sys.argv[1] if len(sys.argv) > 1 else "target/release/numruster").resolve())

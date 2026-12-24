#!/usr/bin/env python3
"""Start a throwaway HTTP and HTTPS server on loopback with scans disabled. No real API keys."""
import http.client
import json
import os
from pathlib import Path
import re
import socket
import ssl
import subprocess
import sys
import tempfile
import time
from urllib.parse import urlencode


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


def secure(port, path, body=None, headers=None, tls=ssl.TLSVersion.TLSv1_3):
    context = ssl.create_default_context()
    context.check_hostname = False
    context.verify_mode = ssl.CERT_NONE  # self-signed, loopback only
    context.minimum_version = ssl.TLSVersion.TLSv1_2
    context.maximum_version = tls
    conn = http.client.HTTPSConnection("127.0.0.1", port, timeout=5, context=context)
    try:
        conn.request("GET" if body is None else "POST", path, body, headers or {})
        res = conn.getresponse()
        return res.status, res.getheader("Set-Cookie", ""), res.read()
    finally:
        conn.close()


def check_https(port, password):
    assert secure(port, "/api/settings")[0] == 401
    assert secure(port, "/")[0] == 303
    try:
        secure(port, "/login", tls=ssl.TLSVersion.TLSv1_2)
        raise AssertionError("TLS 1.2 accepted")
    except ssl.SSLError:
        pass
    try:
        status = request(port, "/login")[0]
        raise AssertionError(f"plain HTTP accepted: {status}")
    except (http.client.HTTPException, ConnectionError):
        pass
    form = {"Content-Type": "application/x-www-form-urlencoded"}
    assert secure(port, "/login", urlencode({"password": "wrong"}), form)[0] == 401
    status, cookie, _ = secure(port, "/login", urlencode({"password": password}), form)
    assert status == 303 and "Secure; HttpOnly" in cookie
    status, _, payload = secure(port, "/api/settings", headers={"Cookie": cookie.split(";")[0]})
    assert status == 200 and b"test-only" not in payload


def check_migration(exe, env):
    """Write, checkpoint and close a real database. The archive has no fixture, so skip it there."""
    source = Path(__file__).resolve().parent.parent / "tests/fixtures/numparser-le.db"
    if not source.exists():
        return
    with tempfile.TemporaryDirectory(prefix="numruster-smoke-") as root:
        for added in (40, 0):
            result = subprocess.run([str(exe), "--data-dir", root, "--migrate", str(source)],
                                    env=env, check=True, capture_output=True)
            assert f"релизы: {added} из 40".encode() in result.stdout, result.stdout


def smoke(exe):
    with tempfile.TemporaryDirectory(prefix="numruster-smoke-") as name:
        root = Path(name)
        with socket.socket() as probe, socket.socket() as probe_https:
            probe.bind(("127.0.0.1", 0))
            probe_https.bind(("127.0.0.1", 0))
            port = probe.getsockname()[1]
            https_port = probe_https.getsockname()[1]
        config = {
            "host": "http://fixture.invalid",
            "port": str(port),
            "httpsport": str(https_port),
            "domain": "",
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
            saved = (root / "config.yml").read_text(encoding="utf-8")
            password = re.search(r'^httpspassword: "(.+)"$', saved, re.M)[1]
            check_https(https_port, password)
            printed = subprocess.run([str(exe), "--data-dir", str(root), "--new-password"],
                                     env=env, check=True, capture_output=True, text=True)
            check_https(https_port, printed.stdout.strip())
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
        # Windows has no SIGTERM: terminate() ends the process with code 1.
        assert proc.returncode == (1 if os.name == "nt" else 0), proc.returncode
        check_migration(exe, env)
        print("NUMRuster loopback smoke test passed")


if __name__ == "__main__":
    smoke(Path(sys.argv[1] if len(sys.argv) > 1 else "target/release/numruster").resolve())

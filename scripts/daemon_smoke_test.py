#!/usr/bin/env python3
"""serena-rs kalıcı daemon duman testi (stdlib only, Linux/Unix).

Aynı proje için iki ayrı MCP oturumunun tek daemon'u paylaştığını,
activate_project'in paylaşılan modda kapalı olduğunu ve boşta kalınca
daemon'un kapandığını doğrular. rust-analyzer yoksa atlar.
"""

import itertools
import json
import os
import queue
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TIMEOUT = float(os.environ.get("SERENA_RS_SMOKE_TIMEOUT", "60"))


def find_binary():
    env = os.environ.get("SERENA_RS_BIN")
    if env and Path(env).is_file():
        return env
    for candidate in (
        ROOT / "target" / "release" / "serena-rs",
        ROOT / "target" / "debug" / "serena-rs",
    ):
        if candidate.is_file():
            return str(candidate)
    return None


def find_rust_analyzer():
    env = os.environ.get("SERENA_RS_RUST_BIN")
    if env and Path(env).is_file():
        return env
    found = shutil.which("rust-analyzer")
    if found:
        return found
    try:
        out = subprocess.run(
            ["rustup", "which", "rust-analyzer"],
            capture_output=True,
            text=True,
            timeout=20,
        )
        if out.returncode == 0:
            p = out.stdout.strip()
            if p and Path(p).is_file():
                return p
    except Exception:
        pass
    return None


class Client:
    def __init__(self, binary, project, env):
        self.p = subprocess.Popen(
            [binary, "start-mcp-server", "--project", str(project)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            cwd="/tmp",
            env=env,
        )
        self.id = 0
        self.q = queue.Queue()
        threading.Thread(target=self._read_stdout, daemon=True).start()
        threading.Thread(target=self._read_stderr, daemon=True).start()

    def _read_stdout(self):
        for line in self.p.stdout:
            self.q.put(line)

    def _read_stderr(self):
        for _ in self.p.stderr:
            pass

    def send(self, method, params=None, notify=False):
        msg = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            msg["params"] = params
        if not notify:
            self.id += 1
            msg["id"] = self.id
        self.p.stdin.write((json.dumps(msg) + "\n").encode())
        self.p.stdin.flush()
        return self.id

    def wait_response(self, req_id, timeout=TIMEOUT):
        deadline = time.time() + timeout
        while True:
            remaining = deadline - time.time()
            if remaining <= 0:
                raise TimeoutError(f"request {req_id} timed out")
            try:
                line = self.q.get(timeout=remaining)
            except queue.Empty:
                raise TimeoutError(f"request {req_id} timed out") from None
            if not line:
                raise RuntimeError("server closed stdout")
            msg = json.loads(line)
            if msg.get("id") == req_id:
                if "error" in msg:
                    raise RuntimeError(f"JSON-RPC error: {msg['error']}")
                return msg.get("result", {})

    def call(self, method, params=None):
        req_id = self.send(method, params)
        return self.wait_response(req_id)

    def tool(self, name, args):
        res = self.call("tools/call", {"name": name, "arguments": args})
        text = ""
        if res.get("content"):
            text = res["content"][0].get("text", "")
        return res.get("isError", False), text

    def initialize(self):
        self.call(
            "initialize",
            {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "daemon-smoke", "version": "1"},
            },
        )
        self.send("notifications/initialized", {}, notify=True)

    def close(self):
        try:
            self.p.stdin.close()
        except Exception:
            pass
        try:
            self.p.wait(timeout=10)
        except Exception:
            self.p.kill()


def daemon_pids(project):
    target = str(project)
    pids = []
    try:
        entries = os.listdir("/proc")
    except OSError:
        return pids
    for name in entries:
        if not name.isdigit():
            continue
        try:
            raw = Path(f"/proc/{name}/cmdline").read_bytes()
        except OSError:
            continue
        cmd = raw.replace(b"\0", b" ").decode("utf-8", "replace")
        if "__mcp-daemon" in cmd and target in cmd:
            pids.append(int(name))
    return pids


def main():
    if not sys.platform.startswith("linux") and sys.platform != "darwin":
        print("SKIP daemon testi yalnız Unix/Linux'ta çalışır")
        return 0
    binary = find_binary()
    if not binary:
        print("SKIP serena-rs binary bulunamadı (önce cargo build)")
        return 0
    rust_analyzer = find_rust_analyzer()
    if not rust_analyzer:
        print("SKIP rust-analyzer bulunamadı")
        return 0

    tmp = Path(tempfile.mkdtemp(prefix="serena-daemon-smoke-"))
    project = tmp / "proj"
    (project / "src").mkdir(parents=True)
    (project / "Cargo.toml").write_text(
        '[package]\nname = "daemon_probe"\nversion = "0.1.0"\nedition = "2021"\n',
        encoding="utf-8",
    )
    (project / "src" / "main.rs").write_text(
        "pub fn hello_world() -> i32 {\n    1\n}\n\nfn main() {\n    let _ = hello_world();\n}\n",
        encoding="utf-8",
    )
    env = {k: v for k, v in os.environ.items() if k != "SERENA_RS_NO_DAEMON"}
    env["SERENA_RS_RUST_BIN"] = rust_analyzer
    env["SERENA_RS_CACHE_DIR"] = str(tmp / "cache")
    env["SERENA_RS_DAEMON_IDLE_SECS"] = "2"

    passed = 0
    failures = []

    def check(name, fn):
        nonlocal passed
        try:
            fn()
            passed += 1
            print(f"PASS {name}")
        except Exception as e:  # noqa: BLE001
            failures.append((name, repr(e)))
            print(f"FAIL {name} :: {e!r}")

    state = {}

    def t_first_session():
        c = Client(binary, project, env)
        try:
            c.initialize()
            err, text = c.tool("find_symbol", {"name_path_pattern": "hello_world"})
            assert not err and "hello_world" in text, text
            tools = c.call("tools/list")["tools"]
            assert any(t["name"] == "find_symbol" for t in tools)
        finally:
            c.close()
        pids = daemon_pids(project)
        assert len(pids) == 1, f"expected 1 daemon, got {pids}"
        state["pid"] = pids[0]

    def t_second_session_reuses_daemon():
        c = Client(binary, project, env)
        try:
            c.initialize()
            err, text = c.tool("find_symbol", {"name_path_pattern": "hello_world"})
            assert not err and "hello_world" in text, text
            err, text = c.tool("activate_project", {"project": str(tmp)})
            assert err and "disabled" in text.lower(), text
        finally:
            c.close()
        pids = daemon_pids(project)
        assert pids == [state["pid"]], f"daemon not reused: {pids} vs {state['pid']}"

    def t_idle_exit():
        deadline = time.time() + 15
        while time.time() < deadline:
            if not daemon_pids(project):
                return
            time.sleep(0.25)
        raise AssertionError(f"daemon did not exit: {daemon_pids(project)}")

    try:
        check("ilk oturum ve daemon başlangıcı", t_first_session)
        check("ikinci oturum aynı daemon'u kullanır", t_second_session_reuses_daemon)
        if "pid" in state:
            check("boşta kalınca daemon kapanır", t_idle_exit)
    finally:
        # Hata durumunda test daemon'larını bırakma.
        for pid in daemon_pids(project):
            try:
                os.kill(pid, 15)
            except OSError:
                pass
        shutil.rmtree(tmp, ignore_errors=True)

    print(f"\n{passed} passed, {len(failures)} failed")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())

#!/usr/bin/env python3
"""serena-rs Rust duman testi (stdlib only).

Gecici bir cok parcali Cargo workspace uretir, derlenmis binary'yi MCP stdio
ile calistirir ve Rust dil sunucusu uzerinden temel araclari uctan uca dogrular.
rust-analyzer yoksa/calismiyorsa atlar.
"""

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
DIAG_TIMEOUT = float(os.environ.get("SERENA_RS_SMOKE_DIAG_TIMEOUT", "180"))


def find_binary():
    env = os.environ.get("SERENA_RS_BIN")
    if env and Path(env).is_file():
        return env
    for candidate in (
        ROOT / "target" / "debug" / "serena-rs",
        ROOT / "target" / "release" / "serena-rs",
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


def write_fixture(root):
    (root / ".serena").mkdir(parents=True, exist_ok=True)
    (root / ".serena" / "project.yml").write_text(
        'project_name: "rust-smoke"\nlanguage_servers:\n- rust\n', encoding="utf-8"
    )
    (root / "Cargo.toml").write_text(
        '[workspace]\nresolver = "2"\nmembers = ["core", "app"]\n', encoding="utf-8"
    )
    (root / "core" / "src").mkdir(parents=True, exist_ok=True)
    (root / "core" / "Cargo.toml").write_text(
        '[package]\nname = "core"\nversion = "0.1.0"\nedition = "2021"\n',
        encoding="utf-8",
    )
    (root / "core" / "src" / "lib.rs").write_text(
        "pub const MAX_RETRIES: u32 = 3;\n\n"
        "pub struct Counter {\n"
        "    value: i32,\n"
        "}\n\n"
        "impl Counter {\n"
        "    pub fn new(value: i32) -> Self {\n"
        "        Self { value }\n"
        "    }\n\n"
        "    pub fn increment(&mut self) -> i32 {\n"
        "        self.value += 1;\n"
        "        self.value\n"
        "    }\n"
        "}\n\n"
        "pub fn add(a: i32, b: i32) -> i32 {\n"
        "    a + b\n"
        "}\n",
        encoding="utf-8",
    )
    (root / "app" / "src").mkdir(parents=True, exist_ok=True)
    (root / "app" / "Cargo.toml").write_text(
        '[package]\nname = "app"\nversion = "0.1.0"\nedition = "2021"\n\n'
        '[dependencies]\ncore = { path = "../core" }\n',
        encoding="utf-8",
    )
    (root / "app" / "src" / "broken.rs").write_text(
        "pub fn broken_borrow() -> i32 {\n"
        "    let mut x = 1;\n"
        "    let r = &x;\n"
        "    x += 1;\n"
        "    *r\n"
        "}\n",
        encoding="utf-8",
    )
    (root / "app" / "src" / "main.rs").write_text(
        "mod broken;\n\n"
        "use core::{add, Counter};\n\n"
        "fn main() {\n"
        "    let mut c = Counter::new(1);\n"
        "    let total = add(c.increment(), 2);\n"
        '    println!("{total}");\n'
        "    let _ = broken::broken_borrow();\n"
        "}\n",
        encoding="utf-8",
    )
    # Sahte dosya: target/ altindaki semboller sonuclara girmemeli.
    (root / "target" / "ignored").mkdir(parents=True, exist_ok=True)
    (root / "target" / "ignored" / "ghost.rs").write_text(
        "pub fn ghost_symbol_never_found() -> i32 {\n    42\n}\n", encoding="utf-8"
    )


class Client:
    def __init__(self, binary, project, timeout=TIMEOUT):
        self.timeout = timeout
        self.p = subprocess.Popen(
            [binary, "start-mcp-server", "--project", str(project)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            cwd="/tmp",
            env={**os.environ, "SERENA_RS_NO_DAEMON": "1"},
        )
        self.id = 0
        self.q = queue.Queue()
        self.stderr_lines = []
        threading.Thread(target=self._read_stdout, daemon=True).start()
        threading.Thread(target=self._read_stderr, daemon=True).start()

    def _read_stdout(self):
        for line in self.p.stdout:
            self.q.put(line)

    def _read_stderr(self):
        for line in self.p.stderr:
            try:
                self.stderr_lines.append(line.decode("utf-8", "replace"))
            except Exception:
                pass
            if len(self.stderr_lines) > 200:
                del self.stderr_lines[:100]

    def stderr_tail(self):
        return "".join(self.stderr_lines[-20:])

    def send(self, method, params=None, notify=False, timeout=None):
        msg = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            msg["params"] = params
        if not notify:
            self.id += 1
            msg["id"] = self.id
        self.p.stdin.write((json.dumps(msg) + "\n").encode("utf-8"))
        self.p.stdin.flush()
        if notify:
            return None
        want = self.id
        deadline = time.time() + (timeout if timeout is not None else self.timeout)
        while True:
            remaining = deadline - time.time()
            if remaining <= 0:
                raise TimeoutError(
                    f"timeout waiting for {method} ({want}); stderr={self.stderr_tail()}"
                )
            try:
                line = self.q.get(timeout=remaining)
            except queue.Empty:
                raise TimeoutError(
                    f"timeout waiting for {method} ({want}); stderr={self.stderr_tail()}"
                )
            if not line:
                raise RuntimeError(
                    f"EOF waiting for {method}; stderr={self.stderr_tail()}"
                )
            try:
                resp = json.loads(line.decode("utf-8"))
            except Exception:
                continue
            if resp.get("id") == want:
                return resp

    def call(self, name, args=None, expect_error=False, timeout=None):
        t0 = time.time()
        resp = self.send(
            "tools/call",
            {"name": name, "arguments": args or {}},
            timeout=timeout,
        )
        res = resp.get("result", resp.get("error"))
        if isinstance(res, dict) and "content" in res:
            text = res["content"][0]["text"]
            is_error = bool(res.get("isError"))
        else:
            text = json.dumps(res)
            is_error = True
        dt = time.time() - t0
        if is_error and not expect_error:
            raise AssertionError(f"{name} failed: {text}")
        if not is_error and expect_error:
            raise AssertionError(f"{name} unexpectedly succeeded: {text}")
        return text, dt

    def close(self):
        try:
            self.p.stdin.close()
            self.p.wait(timeout=5)
        except Exception:
            try:
                self.p.kill()
            except Exception:
                pass


def flatten_diagnostics(data):
    out = []
    for path, sevs in data.items():
        for sev, syms in sevs.items():
            for np, diags in syms.items():
                for d in diags:
                    out.append((path, sev, np, d))
    return out


def main():
    binary = find_binary()
    if not binary:
        print(
            "serena-rs binary bulunamadi; once 'cargo build' calistirin.",
            file=sys.stderr,
        )
        return 2
    rust_analyzer = find_rust_analyzer()
    if not rust_analyzer:
        print(
            "SKIP: rust-analyzer bulunamadi (SERENA_RS_RUST_BIN ayarlayin veya 'rustup component add rust-analyzer')."
        )
        return 0
    try:
        probe = subprocess.run(
            [rust_analyzer, "--version"],
            capture_output=True,
            text=True,
            timeout=20,
        )
        if probe.returncode != 0:
            print(
                f"SKIP: rust-analyzer calistirilamadi (cikis {probe.returncode}): {probe.stderr.strip()}"
            )
            return 0
    except Exception as e:
        print(f"SKIP: rust-analyzer calistirilamadi: {e}")
        return 0
    os.environ["SERENA_RS_RUST_BIN"] = rust_analyzer

    tmp = Path(tempfile.mkdtemp(prefix="serena-rs-rust-smoke-"))
    proj = tmp / "project"
    write_fixture(proj)
    client = None
    failures = []
    passed = 0

    def check(name, fn):
        nonlocal passed
        try:
            fn()
            passed += 1
            print(f"PASS {name}")
        except Exception as e:
            failures.append((name, str(e)))
            print(f"FAIL {name}: {e}")

    try:
        client = Client(binary, proj)
        init = client.send(
            "initialize",
            {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "rust-smoke-test", "version": "1"},
            },
        )
        client.send("notifications/initialized", {}, notify=True)
        assert "serverInfo" in init.get("result", {}), f"initialize failed: {init}"

        def t_tools():
            tools = client.send("tools/list")["result"]["tools"]
            names = {t["name"] for t in tools}
            for required in (
                "get_symbols_overview",
                "find_symbol",
                "find_referencing_symbols",
                "get_diagnostics_for_file",
                "replace_symbol_body",
                "rename_symbol",
            ):
                assert required in names, f"{required} eksik"
            assert len(tools) == 30, f"expected 30 tools, got {len(tools)}"

        def t_overview():
            text, _ = client.call(
                "get_symbols_overview",
                {"relative_path": "core/src/lib.rs", "depth": 1},
            )
            data = json.loads(text)
            blob = json.dumps(data)
            assert "Counter" in blob, blob
            assert "add" in blob, blob
            assert "increment" in blob, blob

        def t_find_symbol():
            # Tum projede arama
            text, _ = client.call(
                "find_symbol",
                {"name_path_pattern": "increment", "include_body": True},
            )
            data = json.loads(text)
            assert data, "increment bulunamadi"
            hit = [d for d in data if d["relative_path"] == "core/src/lib.rs"]
            assert hit, f"increment core/src/lib.rs'te yok: {text}"
            assert hit[0]["name_path"].endswith("Counter/increment"), hit[0]
            assert hit[0]["kind"] == "Method", hit[0]
            assert "self.value += 1;" in hit[0]["body"], hit[0]["body"]
            assert "core/src/lib.rs" in text
            # relative_path ile daraltma
            text2, _ = client.call(
                "find_symbol",
                {
                    "name_path_pattern": "add",
                    "relative_path": "core/src/lib.rs",
                    "include_body": True,
                },
            )
            data2 = json.loads(text2)
            assert data2 and data2[0]["relative_path"] == "core/src/lib.rs"
            assert "a + b" in data2[0]["body"]
            # Yalniz app'te ararken core sembolu gelmemeli
            text3, _ = client.call(
                "find_symbol",
                {
                    "name_path_pattern": "increment",
                    "relative_path": "app/src/main.rs",
                },
            )
            assert json.loads(text3) == [], text3
            # const sembolu
            text4, _ = client.call("find_symbol", {"name_path_pattern": "MAX_RETRIES"})
            data4 = json.loads(text4)
            assert data4 and data4[0]["kind"] == "Constant", text4

        def t_references():
            end = time.time() + 30
            last = None
            while True:
                try:
                    text, _ = client.call(
                        "find_referencing_symbols",
                        {"name_path": "add", "relative_path": "core/src/lib.rs"},
                    )
                    data = json.loads(text)
                    assert "app/src/main.rs" in data, text
                    refs = data["app/src/main.rs"]
                    flat = json.dumps(refs)
                    assert "add(" in flat or '"name_path": "add"' in flat, text
                    assert "reference_line" in flat, text
                    return
                except Exception as e:
                    last = e
                if time.time() >= end:
                    raise last
                time.sleep(1.5)
                if time.time() >= end:
                    raise last
                time.sleep(1.5)

        def t_diagnostics():
            end = time.time() + DIAG_TIMEOUT
            last = None
            while True:
                remaining = max(5.0, min(TIMEOUT, end - time.time() + 5.0))
                try:
                    text, _ = client.call(
                        "get_diagnostics_for_file",
                        {"relative_path": "app/src/broken.rs"},
                        timeout=remaining,
                    )
                    data = json.loads(text)
                    flat = flatten_diagnostics(data)
                    errors = [
                        (p, s, np, d)
                        for (p, s, np, d) in flat
                        if s == "Error" and d.get("message")
                    ]
                    assert errors, f"hata tanilamasi yok: {text}"
                    assert any(
                        "borrow" in d.get("message", "").lower()
                        or "E0506" in d.get("message", "")
                        for (_, _, _, d) in errors
                    ), f"beklenen borrow hatasi yok: {text}"
                    return
                except Exception as e:
                    last = e
                if time.time() >= end:
                    raise last
                time.sleep(1.0)

        def t_symbol_edits():
            # replace_symbol_body
            client.call(
                "replace_symbol_body",
                {
                    "name_path": "add",
                    "relative_path": "core/src/lib.rs",
                    "body": "pub fn add(a: i32, b: i32) -> i32 {\n    a + b + 0\n}",
                },
                timeout=TIMEOUT,
            )
            content = (proj / "core" / "src" / "lib.rs").read_text(encoding="utf-8")
            assert "a + b + 0" in content, content
            assert "pub fn add" in content, content
            # rename_symbol (capraz dosya); name_path'i sunucudan al
            end = time.time() + 40
            last = None
            while True:
                try:
                    text, _ = client.call(
                        "find_symbol",
                        {
                            "name_path_pattern": "increment",
                            "relative_path": "core/src/lib.rs",
                        },
                    )
                    found = json.loads(text)
                    assert found, f"increment bulunamadi: {text}"
                    name_path = found[0]["name_path"]
                    client.call(
                        "rename_symbol",
                        {
                            "name_path": name_path,
                            "relative_path": "core/src/lib.rs",
                            "new_name": "bump",
                        },
                        timeout=TIMEOUT,
                    )
                    lib = (proj / "core" / "src" / "lib.rs").read_text(encoding="utf-8")
                    main_rs = (proj / "app" / "src" / "main.rs").read_text(
                        encoding="utf-8"
                    )
                    assert "pub fn bump" in lib and "pub fn increment" not in lib, lib
                    assert "c.bump()" in main_rs, main_rs
                    return
                except Exception as e:
                    last = e
                if time.time() >= end:
                    raise last
                time.sleep(1.5)

        def t_target_excluded():
            # Sahte target/ dosyasi sembol sonuclarina girmemeli
            text, _ = client.call(
                "find_symbol",
                {"name_path_pattern": "ghost_symbol_never_found", "include_body": True},
            )
            assert json.loads(text) == [], text
            text2, _ = client.call(
                "search_for_pattern",
                {"substring_pattern": "ghost_symbol_never_found"},
            )
            data2 = json.loads(text2)
            assert "target/ignored/ghost.rs" not in json.dumps(data2), text2
            text3, _ = client.call(
                "find_file",
                {
                    "file_mask": "*.rs",
                    "relative_path": ".",
                    "skip_ignored_files": True,
                },
            )
            files = json.loads(text3)["files"]
            assert not any(f.startswith("target/") for f in files), files
            assert "core/src/lib.rs" in files and "app/src/main.rs" in files, files

        check("tools/list", t_tools)
        check("get_symbols_overview", t_overview)
        check("find_symbol", t_find_symbol)
        check("find_referencing_symbols", t_references)
        check("get_diagnostics_for_file", t_diagnostics)
        check("replace_symbol_body/rename_symbol", t_symbol_edits)
        check("target/ dislama", t_target_excluded)
    finally:
        if client is not None:
            client.close()
        shutil.rmtree(tmp, ignore_errors=True)

    print(f"\n{passed} passed, {len(failures)} failed")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())

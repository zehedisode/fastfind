#!/usr/bin/env python3
"""serena-rs duman testi (stdlib only).

Gecici bir TypeScript projesi uretir, derlenmis binary'yi MCP stdio ile calistirir
ve temel araclari uctan uca dogrular. typescript-language-server yoksa atlar.
"""

import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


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


def find_typescript_server():
    env = os.environ.get("SERENA_RS_TYPESCRIPT_BIN")
    if env and Path(env).is_file():
        return env
    found = shutil.which("typescript-language-server")
    if found:
        return found
    fallback = (
        Path.home()
        / ".serena/language_servers/static/TypeScriptLanguageServer/ts-lsp/node_modules/.bin/typescript-language-server"
    )
    if fallback.is_file():
        return str(fallback)
    return None


def write_fixture(root):
    (root / ".serena").mkdir(parents=True, exist_ok=True)
    (root / "src").mkdir(parents=True, exist_ok=True)
    (root / ".serena" / "project.yml").write_text(
        'project_name: "ts-smoke"\nlanguage_servers:\n- typescript\n', encoding="utf-8"
    )
    (root / "tsconfig.json").write_text(
        '{"compilerOptions":{"target":"ES2020","module":"commonjs","strict":true}}\n',
        encoding="utf-8",
    )
    (root / "package.json").write_text(
        '{"name":"ts-smoke","private":true}\n', encoding="utf-8"
    )
    (root / "src" / "math.ts").write_text(
        "export interface Shape {\n"
        "  area(): number;\n"
        "}\n\n"
        "export class Rectangle implements Shape {\n"
        "  constructor(private width: number, private height: number) {}\n\n"
        "  area(): number {\n"
        "    return this.width * this.height;\n"
        "  }\n"
        "}\n\n"
        "export function add(a: number, b: number): number {\n"
        "  return a + b;\n"
        "}\n",
        encoding="utf-8",
    )
    (root / "src" / "app.ts").write_text(
        'import { add, Rectangle, Shape } from "./math";\n\n'
        "function run(): void {\n"
        "  const rect: Shape = new Rectangle(2, 3);\n"
        "  const total = add(rect.area(), 10);\n"
        "  console.log(total);\n"
        "}\n\n"
        "run();\n",
        encoding="utf-8",
    )


class Client:
    def __init__(self, binary, project):
        self.p = subprocess.Popen(
            [binary, "start-mcp-server", "--project", str(project)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            cwd="/tmp",
            env={**os.environ, "SERENA_RS_NO_DAEMON": "1"},
        )
        self.id = 0

    def send(self, method, params=None, notify=False):
        msg = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            msg["params"] = params
        if not notify:
            self.id += 1
            msg["id"] = self.id
        self.p.stdin.write(json.dumps(msg) + "\n")
        self.p.stdin.flush()
        if notify:
            return None
        want = self.id
        while True:
            line = self.p.stdout.readline()
            if not line:
                err = self.p.stderr.read()
                raise RuntimeError(f"EOF waiting for {method}; stderr={err}")
            resp = json.loads(line)
            if resp.get("id") == want:
                return resp

    def call(self, name, args=None, expect_error=False):
        t0 = time.time()
        resp = self.send("tools/call", {"name": name, "arguments": args or {}})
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
            self.p.kill()


def main():
    binary = find_binary()
    if not binary:
        print(
            "serena-rs binary bulunamadi; once 'cargo build' calistirin.",
            file=sys.stderr,
        )
        return 2
    ts_server = find_typescript_server()
    if not ts_server:
        print(
            "SKIP: typescript-language-server bulunamadi (SERENA_RS_TYPESCRIPT_BIN ayarlayin)."
        )
        return 0
    os.environ["SERENA_RS_TYPESCRIPT_BIN"] = ts_server

    tmp = Path(tempfile.mkdtemp(prefix="serena-rs-smoke-"))
    proj = tmp / "project"
    proj2 = tmp / "project2"
    write_fixture(proj)
    write_fixture(proj2)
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
                "clientInfo": {"name": "smoke-test", "version": "1"},
            },
        )
        client.send("notifications/initialized", {}, notify=True)
        assert "serverInfo" in init.get("result", {}), f"initialize failed: {init}"

        def t_tools():
            tools = client.send("tools/list")["result"]["tools"]
            assert len(tools) == 30, f"expected 30 tools, got {len(tools)}"
            assert any(t["name"] == "get_diagnostics_for_file" for t in tools)

        def t_overview():
            text, _ = client.call(
                "get_symbols_overview", {"relative_path": "src/math.ts", "depth": 1}
            )
            data = json.loads(text)
            assert "Rectangle" in json.dumps(data)
            assert "add" in json.dumps(data)

        def t_find_symbol():
            text, _ = client.call(
                "find_symbol",
                {"name_path_pattern": "Rectangle/area", "include_body": True},
            )
            data = json.loads(text)
            assert data[0]["name_path"] == "Rectangle/area"
            assert data[0]["kind"] == "Method"
            assert "return this.width * this.height;" in data[0]["body"]
            assert data[0]["body_location"]["start_line"] == 7

        def t_references():
            text, _ = client.call(
                "find_referencing_symbols",
                {"name_path": "add", "relative_path": "src/math.ts"},
            )
            data = json.loads(text)
            assert "src/app.ts" in data
            assert data["src/app.ts"]["Constant"][0]["reference_line"] == 4

        def t_implementations():
            text, _ = client.call(
                "find_implementations",
                {"name_path": "Shape", "relative_path": "src/math.ts"},
            )
            data = json.loads(text)
            assert data[0]["name_path"] == "Rectangle"

        def t_type_hierarchy():
            text, _ = client.call(
                "find_type_hierarchy",
                {
                    "name_path": "Shape",
                    "relative_path": "src/math.ts",
                    "direction": "subtypes",
                },
            )
            data = json.loads(text)
            assert data[0]["name_path"] == "Rectangle"

        def t_declaration():
            text, _ = client.call(
                "find_declaration", {"relative_path": "src/app.ts", "regex": r"(add)\("}
            )
            data = json.loads(text)
            assert data["name_path"] == "add"
            assert data["relative_path"] == "src/math.ts"

        def t_files():
            data = json.loads(
                client.call("list_dir", {"relative_path": ".", "recursive": True})[0]
            )
            assert "src/app.ts" in data["files"] and "src" in data["dirs"]
            data = json.loads(
                client.call("find_file", {"file_mask": "*.ts", "relative_path": "."})[0]
            )
            assert data["files"] == ["src/app.ts", "src/math.ts"]
            text, _ = client.call(
                "read_file",
                {"relative_path": "src/math.ts", "start_line": 12, "end_line": 14},
            )
            assert "export function add" in text

        def t_search():
            text, _ = client.call(
                "search_for_pattern",
                {
                    "substring_pattern": r"add\(|area\(",
                    "context_lines_before": 1,
                    "context_lines_after": 1,
                },
            )
            data = json.loads(text)
            assert "src/app.ts" in data and "src/math.ts" in data
            assert any(">   4:" in item for item in data["src/app.ts"])

        def t_symbol_edits():
            client.call(
                "replace_symbol_body",
                {
                    "name_path": "add",
                    "relative_path": "src/math.ts",
                    "body": "export function add(a: number, b: number): number {\n  return a + b + 0;\n}",
                },
            )
            client.call(
                "insert_after_symbol",
                {
                    "name_path": "add",
                    "relative_path": "src/math.ts",
                    "body": "export function sub(a: number, b: number): number {\n  return a - b;\n}",
                },
            )
            client.call(
                "insert_before_symbol",
                {
                    "name_path": "Rectangle",
                    "relative_path": "src/math.ts",
                    "body": "export const PI = 3.14;",
                },
            )
            content = (proj / "src" / "math.ts").read_text(encoding="utf-8")
            assert (
                "a + b + 0" in content
                and "export function sub" in content
                and "export const PI" in content
            )
            client.call(
                "safe_delete_symbol",
                {"name_path_pattern": "sub", "relative_path": "src/math.ts"},
            )
            assert "export function sub" not in (proj / "src" / "math.ts").read_text(
                encoding="utf-8"
            )

        def t_safe_delete_refuses():
            text, _ = client.call(
                "safe_delete_symbol",
                {"name_path_pattern": "add", "relative_path": "src/math.ts"},
            )
            assert "referenced" in text
            assert "export function add" in (proj / "src" / "math.ts").read_text(
                encoding="utf-8"
            )

        def t_rename():
            client.call(
                "rename_symbol",
                {"name_path": "add", "relative_path": "src/math.ts", "new_name": "sum"},
            )
            assert "export function sum" in (proj / "src" / "math.ts").read_text(
                encoding="utf-8"
            )
            app = (proj / "src" / "app.ts").read_text(encoding="utf-8")
            assert "import { sum," in app and "sum(rect.area()" in app

        def t_replace_content():
            text, _ = client.call(
                "replace_content",
                {
                    "relative_path": "src/app.ts",
                    "needle": "console.log",
                    "repl": "console.info",
                    "mode": "literal",
                },
            )
            assert text == "OK"
            assert "console.info" in (proj / "src" / "app.ts").read_text(
                encoding="utf-8"
            )

        def t_replace_in_files():
            dry, _ = client.call(
                "replace_in_files",
                {"needle": r"sum\(", "repl": "add(", "mode": "regex", "dry_run": True},
            )
            ids = re.findall(r"\[([^\]]+)\]", dry)
            assert len(ids) == 2, f"expected 2 occurrence ids, got {ids}"
            client.call(
                "replace_in_files",
                {
                    "needle": r"sum\(",
                    "repl": "add(",
                    "mode": "regex",
                    "occurrence_ids": [ids[0]],
                    "dry_run": False,
                },
            )
            assert "sum(rect.area()" not in (proj / "src" / "app.ts").read_text(
                encoding="utf-8"
            )
            assert "export function sum" in (proj / "src" / "math.ts").read_text(
                encoding="utf-8"
            )
            client.call(
                "replace_in_files",
                {"needle": r"sum\(", "repl": "add(", "mode": "regex", "dry_run": False},
            )
            assert "export function add" in (proj / "src" / "math.ts").read_text(
                encoding="utf-8"
            )

        def t_memories():
            client.call(
                "write_memory",
                {"memory_name": "overview", "content": "# Overview\nSmoke\n"},
            )
            assert (
                client.call("read_memory", {"memory_name": "overview"})[0].strip()
                == "# Overview\nSmoke"
            )
            client.call(
                "edit_memory",
                {
                    "memory_name": "overview",
                    "needle": "Smoke",
                    "repl": "Updated",
                    "mode": "literal",
                },
            )
            assert (
                "Updated" in client.call("read_memory", {"memory_name": "overview"})[0]
            )
            listed = json.loads(client.call("list_memories", {})[0])
            assert "overview" in listed["memories"]
            client.call(
                "rename_memory",
                {"old_name": "overview", "new_name": "project/overview"},
            )
            client.call("delete_memory", {"memory_name": "project/overview"})
            listed = json.loads(client.call("list_memories", {})[0])
            assert (
                "memories" not in listed or "project/overview" not in listed["memories"]
            )

        def t_shell():
            data = json.loads(
                client.call("execute_shell_command", {"command": "echo hello && pwd"})[
                    0
                ]
            )
            assert (
                data["return_code"] == 0
                and data["stdout"].startswith("hello\n")
                and str(proj) in data["stdout"]
            )

        def t_diagnostics():
            client.call(
                "create_text_file",
                {
                    "relative_path": "src/broken.ts",
                    "content": "export const broken: string = 42;\n",
                },
            )
            text, _ = client.call(
                "get_diagnostics_for_file", {"relative_path": "src/broken.ts"}
            )
            data = json.loads(text)
            diags = data["src/broken.ts"]["Error"]["broken"]
            assert diags and diags[0]["range"]["start"]["line"] == 0

        def t_activate():
            client.call("activate_project", {"project": str(proj2)})
            cfg = client.call("get_current_config", {})[0]
            assert str(proj2) in cfg
            client.call("activate_project", {"project": str(proj)})
            cfg = client.call("get_current_config", {})[0]
            assert str(proj) in cfg

        check("tools/list", t_tools)
        check("get_symbols_overview", t_overview)
        check("find_symbol", t_find_symbol)
        check("find_referencing_symbols", t_references)
        check("find_implementations", t_implementations)
        check("find_type_hierarchy", t_type_hierarchy)
        check("find_declaration", t_declaration)
        check("list_dir/find_file/read_file", t_files)
        check("search_for_pattern", t_search)
        check("replace_symbol_body/insert_*", t_symbol_edits)
        check("safe_delete_symbol", t_safe_delete_refuses)
        check("rename_symbol", t_rename)
        check("replace_content", t_replace_content)
        check("replace_in_files", t_replace_in_files)
        check("memory tools", t_memories)
        check("execute_shell_command", t_shell)
        check("get_diagnostics_for_file", t_diagnostics)
        check("activate_project", t_activate)
    finally:
        if client is not None:
            client.close()
        shutil.rmtree(tmp, ignore_errors=True)

    print(f"\n{passed} passed, {len(failures)} failed")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())

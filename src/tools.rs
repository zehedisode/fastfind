use anyhow::{Result, anyhow, bail};
use serde_json::{Map, Value, json};
use std::sync::Arc;

use crate::engine::Engine;
use crate::fsutil::SearchOpts;

type Args = Map<String, Value>;

fn s(desc: &str) -> Value {
    json!({"type": "string", "description": desc})
}
fn i(desc: &str, default: i64) -> Value {
    json!({"type": "integer", "description": desc, "default": default})
}
fn b(desc: &str, default: bool) -> Value {
    json!({"type": "boolean", "description": desc, "default": default})
}
fn arr_i(desc: &str) -> Value {
    json!({"type": "array", "items": {"type": "integer"}, "description": desc, "default": []})
}
fn arr_s(desc: &str) -> Value {
    json!({"type": "array", "items": {"type": "string"}, "description": desc, "default": []})
}
fn tool(name: &str, desc: &str, props: Value, required: &[&str]) -> Value {
    json!({
        "name": name,
        "description": desc,
        "inputSchema": {
            "type": "object",
            "properties": props,
            "required": required
        }
    })
}

/// Tum arac tanimlarinin onceden serilestirilmis JSON dizisi (tools/list sicak yolu).
/// Tanımlar statik oldugu icin ilk cagrida bir kez uretilip sonrasi yeniden kullanilir.
pub fn tool_definitions_json() -> &'static str {
    static CACHE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| {
        serde_json::to_string(&tool_definitions()).unwrap_or_else(|_| "[]".to_string())
    })
}

/// Dislanan arac imzasiyla anahtarlanmis serilestirilmis tanim listesi.
/// Imza sirali+tekilsiz oldugu icin ayni dislama kumesi (siradan bagimsiz)
/// ayni onbellek girdisini kullanir; her farkli kumede bir kez uretilir.
pub fn tool_definitions_json_filtered(excluded: &[String]) -> std::sync::Arc<String> {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<HashMap<Vec<String>, Arc<String>>>> = OnceLock::new();
    let mut key: Vec<String> = excluded.to_vec();
    key.sort();
    key.dedup();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(map) = cache.lock()
        && let Some(hit) = map.get(&key)
    {
        return Arc::clone(hit);
    }
    let filtered: Vec<Value> = tool_definitions()
        .into_iter()
        .filter(|t| {
            let name = t.get("name").and_then(|v| v.as_str()).unwrap_or("");
            !key.iter().any(|e| e == name)
        })
        .collect();
    let built = Arc::new(serde_json::to_string(&filtered).unwrap_or_else(|_| "[]".to_string()));
    if let Ok(mut map) = cache.lock() {
        if let Some(existing) = map.get(&key) {
            return Arc::clone(existing);
        }
        map.insert(key, Arc::clone(&built));
    }
    built
}

pub fn tool_definitions() -> Vec<Value> {
    let mode_prop = || json!({"type": "string", "enum": ["literal", "regex"], "description": "How to interpret needle: 'literal' (exact match) or 'regex' (regular expression with DOTALL and MULTILINE semantics; use $!1, $!2 for group backreferences in repl)."});
    vec![
        tool(
            "activate_project",
            "Activates the project at the given directory path (or the current project name). All relative paths in other tools are resolved against the active project root.",
            json!({
                "project": s("Absolute or relative path to the project directory, or the active project name."),
                "session": s("Optional session id (accepted for compatibility; may be omitted).")
            }),
            &["project"],
        ),
        tool(
            "get_current_config",
            "Returns the current configuration and environment information (active project, language servers, memories, active tools).",
            json!({}),
            &[],
        ),
        tool(
            "initial_instructions",
            "Returns the Serena instructions manual with workflow guidance for using the semantic code tools effectively.",
            json!({}),
            &[],
        ),
        tool(
            "onboarding",
            "Performs onboarding for the active project: returns guidance for exploring the project and writing initial memories (project overview, suggested commands). Call this before starting work if the project has no memories yet.",
            json!({}),
            &[],
        ),
        tool(
            "read_file",
            "Reads a file and returns its content without line numbers. Line numbers are 0-based; start_line and end_line are inclusive (end_line omitted means until end). Negative indices count from the end.",
            json!({
                "relative_path": s("Path of the file relative to the project root."),
                "start_line": i("First 0-based line to read (inclusive).", 0),
                "end_line": i("Last 0-based line to read (inclusive). Omit to read to the end of file.", -1),
                "max_answer_chars": i("Maximum allowed length of the answer; use -1 for the default.", -1)
            }),
            &["relative_path"],
        ),
        tool(
            "create_text_file",
            "Creates a new file or overwrites an existing file with the given content. Parent directories are created if needed.",
            json!({
                "relative_path": s("Path of the file relative to the project root."),
                "content": s("Content to write to the file.")
            }),
            &["relative_path", "content"],
        ),
        tool(
            "list_dir",
            "Lists files and directories in the given directory (optionally recursively). Returns a JSON object with 'dirs' and 'files' arrays of project-relative paths.",
            json!({
                "relative_path": s("Path of the directory relative to the project root; pass '.' for the project root."),
                "recursive": b("Whether to list subdirectories recursively.", false),
                "skip_ignored_files": b("Whether to skip ignored files and directories.", false),
                "max_answer_chars": i("Maximum allowed length of the answer; -1 uses the default.", -1)
            }),
            &["relative_path"],
        ),
        tool(
            "find_file",
            "Finds files whose name or path matches a wildcard mask (* and ?) under the given directory. Returns a JSON object {\"files\": [...]}.",
            json!({
                "file_mask": s("File name or file mask, e.g. '*.py' or 'main.rs'. Wildcards * and ? are supported."),
                "relative_path": s("Directory to search in, relative to the project root; pass '.' for the project root."),
                "skip_ignored_files": b("Whether to skip ignored files and directories.", false)
            }),
            &["file_mask", "relative_path"],
        ),
        tool(
            "replace_content",
            "Replaces one or more occurrences of a pattern in a file. Prefer symbol-level editors when replacing whole methods or classes. In regex mode, the pattern uses DOTALL and MULTILINE semantics and repl can use $!1, $!2 for capture group backreferences. Returns \"OK\" on success. An ambiguous match returns an error.",
            json!({
                "relative_path": s("Path of the file relative to the project root."),
                "needle": s("String or regex to search for."),
                "repl": s("Replacement text (verbatim except $!N backreferences in regex mode)."),
                "mode": mode_prop(),
                "allow_multiple_occurrences": b("Whether to replace all occurrences instead of requiring a unique match.", false)
            }),
            &["relative_path", "needle", "repl", "mode"],
        ),
        tool(
            "replace_in_files",
            "Replaces occurrences of a pattern across multiple files, with an optional dry-run preview and per-occurrence selection by occurrence_ids. Use dry_run=True first to inspect the exact changes and obtain occurrence ids. Returns a summary of replacements.",
            json!({
                "needle": s("String or regex to search for."),
                "repl": s("Replacement text (verbatim except $!N backreferences in regex mode)."),
                "mode": mode_prop(),
                "relative_path": s("Optional file or directory to restrict the search to (default: whole project)."),
                "paths_include_glob": s("Optional glob restricting which files are considered, e.g. 'src/**/*.ts'."),
                "paths_exclude_glob": s("Optional glob excluding files; takes precedence over paths_include_glob."),
                "dry_run": b("Preview changes without writing them (returns occurrence ids for selective application).", false),
                "occurrence_ids": arr_s("Optional list of occurrence ids returned by a previous dry run; only these occurrences are replaced."),
                "expected_count": i("If >= 0, require exactly this many occurrences to be replaced, otherwise no changes are applied.", -1),
                "max_answer_chars": i("Maximum allowed length of the answer; -1 uses the default.", -1)
            }),
            &["needle", "repl", "mode"],
        ),
        tool(
            "search_for_pattern",
            "Searches for a regex pattern across project files and returns matched lines with optional context lines (formatted like '...  12: context' and '  >  13: match'). Returns a JSON object mapping relative file paths to lists of formatted blocks.",
            json!({
                "substring_pattern": s("Regular expression to search for."),
                "context_lines_before": i("Number of context lines to include before each match.", 0),
                "context_lines_after": i("Number of context lines to include after each match.", 0),
                "paths_include_glob": s("Optional glob (relative to project root, e.g. 'src/**/*.ts') restricting which files are searched."),
                "paths_exclude_glob": s("Optional glob of files to exclude; takes precedence over paths_include_glob."),
                "relative_path": s("Optional file or subdirectory of the project root to restrict the search to."),
                "restrict_search_to_code_files": b("Whether to search only files containing analyzable code symbols.", false),
                "skip_ignored_files": b("Whether to skip ignored files and directories.", true),
                "multiline": b("Whether to enable multiline matching (DOTALL and MULTILINE semantics).", true),
                "max_answer_chars": i("Maximum allowed length of the answer; -1 uses the default.", -1)
            }),
            &["substring_pattern"],
        ),
        tool(
            "get_symbols_overview",
            "Gets an overview of the top-level symbols defined in a source file (classes, functions, methods, etc.), grouped by kind in a compact JSON format. This is the cheapest way to understand a file's structure; call it before reading a whole file.",
            json!({
                "relative_path": s("Path of the file relative to the project root."),
                "depth": i("Depth up to which descendants shall be retrieved; -1 uses a language-specific default (1 for Java/Kotlin, 0 otherwise).", -1),
                "max_answer_chars": i("Maximum allowed length of the answer; -1 uses the default.", -1)
            }),
            &["relative_path"],
        ),
        tool(
            "find_symbol",
            "Finds symbols (classes, methods, functions, variables, etc.) based on a name path pattern. A name path is a path in the symbol tree within a source file, e.g. 'MyClass/my_method'. Patterns: 'method' matches any symbol with that name (or substring with substring_matching); 'Class/method' matches a suffix; '/Class/method' requires an exact full name path. Overloads are addressed with [i], e.g. 'MyClass/method[1]'. Returns a JSON list of symbol objects with name_path, kind, relative_path, body_location and optionally body/children/info. Use relative_path to narrow the search; specify depth>0 to retrieve children; include_body=True includes source code (and resets depth to 0).",
            json!({
                "name_path_pattern": s("The name path pattern to search for (e.g. 'my_method', 'MyClass/my_method', '/MyClass/my_method')."),
                "depth": i("Depth up to which descendants shall be retrieved (0 = no children).", 0),
                "relative_path": s("Optional path of the file or directory to restrict the search to."),
                "include_body": b("Whether to include the symbol's source code in the result.", false),
                "include_info": b("Whether to include hover-like information (signature, docstring); ignored when include_body is true.", false),
                "include_kinds": arr_i("Optional list of LSP symbol kind integers to include."),
                "exclude_kinds": arr_i("Optional list of LSP symbol kind integers to exclude."),
                "substring_matching": b("Whether to use substring matching for the last segment (symbol name).", false),
                "max_matches": i("Maximum number of permitted matches; if exceeded an error with a shortened result is returned. -1 means no limit.", -1),
                "max_answer_chars": i("Maximum allowed length of the answer; -1 uses the default.", -1)
            }),
            &["name_path_pattern"],
        ),
        tool(
            "find_referencing_symbols",
            "Finds all symbols that reference the specified symbol (defined by name_path in relative_path). The result is grouped as relative_path -> kind -> list of referencing symbols, each with name_path, kind, relative_path, body_location, reference_line and content_around_reference (surrounding lines with the reference marked by '>').",
            json!({
                "name_path": s("Name path of the symbol whose references to find (usually the full path for uniqueness)."),
                "relative_path": s("Path of the file containing the referenced symbol."),
                "include_kinds": arr_i("Optional list of LSP symbol kind integers to include for referencing symbols."),
                "exclude_kinds": arr_i("Optional list of LSP symbol kind integers to exclude for referencing symbols."),
                "max_answer_chars": i("Maximum allowed length of the answer; -1 uses the default.", -1)
            }),
            &["name_path", "relative_path"],
        ),
        tool(
            "find_implementations",
            "Finds implementations of the symbol at the given name_path (methods overriding/implementing an interface member, or subclasses/implementors of a class/interface), using the language server's implementation/type-hierarchy support.",
            json!({
                "name_path": s("Name path of the symbol to find implementations for."),
                "relative_path": s("Path of the file containing the symbol (must be a file)."),
                "include_info": b("Whether to include hover-like information about implementing symbols.", false),
                "include_kinds": arr_i("Optional list of LSP symbol kind integers to include."),
                "exclude_kinds": arr_i("Optional list of LSP symbol kind integers to exclude."),
                "max_answer_chars": i("Maximum allowed length of the answer; -1 uses the default.", -1)
            }),
            &["name_path", "relative_path"],
        ),
        tool(
            "find_type_hierarchy",
            "Finds the subtypes or supertypes of the type at the given name_path using the language server's type hierarchy support.",
            json!({
                "name_path": s("Name path of the type symbol."),
                "relative_path": s("Path of the file containing the symbol (must be a file)."),
                "direction": json!({"type": "string", "enum": ["subtypes", "supertypes"], "description": "Direction of the type hierarchy to retrieve.", "default": "subtypes"}),
                "include_info": b("Whether to include hover-like information about related types.", false),
                "include_kinds": arr_i("Optional list of LSP symbol kind integers to include."),
                "exclude_kinds": arr_i("Optional list of LSP symbol kind integers to exclude."),
                "max_answer_chars": i("Maximum allowed length of the answer; -1 uses the default.", -1)
            }),
            &["name_path", "relative_path"],
        ),
        tool(
            "find_declaration",
            "Finds the declaration of a symbol from an occurrence in a source file, specified by a regex with exactly one capture group matching the symbol name (e.g. 'obj\\.(process)\\('). The regex uses DOTALL and MULTILINE semantics and must match uniquely. Optionally restrict the search to the body of a containing symbol.",
            json!({
                "relative_path": s("Path of the file containing the symbol occurrence."),
                "regex": s("Regular expression with one capture group matching the symbol to look up."),
                "containing_symbol_name_path": s("Optional name path of a containing symbol whose body shall be searched instead of the whole file."),
                "include_body": b("Whether to include the declaration's source code.", false),
                "include_info": b("Whether to include hover-like information about the declaration.", false)
            }),
            &["relative_path", "regex"],
        ),
        tool(
            "get_diagnostics_for_file",
            "Gets diagnostics (errors, warnings, information, hints) for a file, grouped as relative_path -> severity -> name_path -> diagnostics. Diagnostics that cannot be mapped to a symbol are grouped under '<file>'. Line numbers are 0-based.",
            json!({
                "relative_path": s("Path of the file relative to the project root."),
                "start_line": i("First 0-based line to include.", 0),
                "end_line": i("Last 0-based line to include; -1 means until the end of the file.", -1),
                "min_severity": i("Minimum LSP severity to include (1=Error, 2=Warning, 3=Information, 4=Hint). Diagnostics with lower-or-equal numeric severity are returned.", 4),
                "max_answer_chars": i("Maximum allowed length of the answer; -1 uses the default.", -1)
            }),
            &["relative_path"],
        ),
        tool(
            "replace_symbol_body",
            "Replaces the entire body of the symbol (defined by name_path in relative_path) with the given body. Leading/trailing whitespace in body is stripped; whitespace before and after the symbol is preserved. Returns \"OK\".",
            json!({
                "name_path": s("Name path of the symbol whose body to replace."),
                "relative_path": s("Path of the file containing the symbol."),
                "body": s("New body of the symbol, including its signature (indentation must match the file).")
            }),
            &["name_path", "relative_path", "body"],
        ),
        tool(
            "insert_after_symbol",
            "Inserts code after the end of the symbol (defined by name_path in relative_path), e.g. to add a new method after an existing one. The content must be properly indented; a separating empty line is added automatically for function-like symbols. Returns \"OK\".",
            json!({
                "name_path": s("Name path of the symbol after which to insert."),
                "relative_path": s("Path of the file containing the symbol."),
                "body": s("Content to insert after the symbol.")
            }),
            &["name_path", "relative_path", "body"],
        ),
        tool(
            "insert_before_symbol",
            "Inserts code immediately before the symbol (defined by name_path in relative_path), at the start of the line where the symbol is defined. The content must be properly indented; a separating empty line is added automatically for function-like symbols. Returns \"OK\".",
            json!({
                "name_path": s("Name path of the symbol before which to insert."),
                "relative_path": s("Path of the file containing the symbol."),
                "body": s("Content to insert before the symbol.")
            }),
            &["name_path", "relative_path", "body"],
        ),
        tool(
            "rename_symbol",
            "Renames the symbol with the given name_path throughout the codebase using the language server's rename capability. Returns a status message with the number of changes applied.",
            json!({
                "name_path": s("Name path of the symbol to rename."),
                "relative_path": s("Path of the file containing the symbol."),
                "new_name": s("New name for the symbol.")
            }),
            &["name_path", "relative_path", "new_name"],
        ),
        tool(
            "safe_delete_symbol",
            "Deletes the symbol if and only if it is not referenced anywhere (using the language server's reference search). If references exist, returns a message listing the files and lines referencing the symbol instead of deleting it.",
            json!({
                "name_path_pattern": s("Name path of the symbol to delete."),
                "relative_path": s("Path of the file containing the symbol.")
            }),
            &["name_path_pattern", "relative_path"],
        ),
        tool(
            "write_memory",
            "Writes (creates or overwrites) a memory: a persistent Markdown note stored in .serena/memories/<memory_name>.md. Use hierarchical names with '/' for topics (e.g. 'frontend/auth'). Use for durable project knowledge (commands, architecture, decisions).",
            json!({
                "memory_name": s("Name of the memory (without .md); may include '/' for topics."),
                "content": s("Markdown content of the memory."),
                "max_chars": i("Maximum allowed length of the memory; -1 uses the default.", -1)
            }),
            &["memory_name", "content"],
        ),
        tool(
            "read_memory",
            "Reads a memory by name (as returned by list_memories). Returns the raw Markdown content.",
            json!({
                "memory_name": s("Name of the memory to read.")
            }),
            &["memory_name"],
        ),
        tool(
            "list_memories",
            "Lists available project memories (and global read-only memories), optionally filtered by topic prefix (e.g. 'frontend'). Returns a JSON object with 'memories' and/or 'read_only_memories'.",
            json!({
                "topic": s("Optional topic prefix to filter memories by.")
            }),
            &[],
        ),
        tool(
            "delete_memory",
            "Deletes a project memory. Only use when explicitly instructed or when the user granted permission.",
            json!({
                "memory_name": s("Name of the memory to delete.")
            }),
            &["memory_name"],
        ),
        tool(
            "rename_memory",
            "Renames or moves a memory. Use '/' in names to organize into topics. The 'global' topic is read-only and should only be used when explicitly instructed.",
            json!({
                "old_name": s("Current name of the memory."),
                "new_name": s("New name of the memory.")
            }),
            &["old_name", "new_name"],
        ),
        tool(
            "edit_memory",
            "Edits a memory by replacing a literal string or regex within it. Same semantics as replace_content (regex uses DOTALL/MULTILINE and $!N backreferences).",
            json!({
                "memory_name": s("Name of the memory to edit."),
                "needle": s("String or regex to search for within the memory."),
                "repl": s("Replacement text."),
                "mode": mode_prop(),
                "allow_multiple_occurrences": b("Whether to replace all occurrences instead of requiring a unique match.", false)
            }),
            &["memory_name", "needle", "repl", "mode"],
        ),
        tool(
            "execute_shell_command",
            "Executes a shell command (via sh -c) in the project root or the specified working directory. Returns a JSON object with stdout, stderr (or null), return_code and cwd.",
            json!({
                "command": s("Shell command to execute."),
                "cwd": s("Optional working directory relative to the project root; defaults to the project root."),
                "capture_stderr": b("Whether to capture stderr separately.", true),
                "max_answer_chars": i("Maximum allowed length of the answer; -1 uses the default.", -1)
            }),
            &["command"],
        ),
    ]
}

fn arg_map(args: &Value) -> Args {
    match args {
        Value::Object(m) => m.clone(),
        _ => Map::new(),
    }
}

fn req_string(args: &Args, key: &str) -> Result<String> {
    match args.get(key) {
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => bail!("Parameter '{key}' must be a string"),
        None => bail!("Missing required parameter: {key}"),
    }
}

fn opt_string(args: &Args, key: &str) -> Option<String> {
    match args.get(key) {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
}

fn str_or(args: &Args, key: &str, default: &str) -> String {
    match args.get(key) {
        Some(Value::String(s)) => s.clone(),
        _ => default.to_string(),
    }
}

fn bool_or(args: &Args, key: &str, default: bool) -> bool {
    args.get(key).and_then(|v| v.as_bool()).unwrap_or(default)
}

fn i64_or(args: &Args, key: &str, default: i64) -> i64 {
    match args.get(key) {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(default),
        Some(Value::String(s)) => s.parse::<i64>().unwrap_or(default),
        _ => default,
    }
}

fn u32_list(args: &Args, key: &str) -> Vec<u32> {
    args.get(key)
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| {
                    x.as_u64()
                        .map(|n| n as u32)
                        .or_else(|| x.as_i64().map(|n| n as u32))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn string_list(args: &Args, key: &str) -> Option<Vec<String>> {
    match args.get(key) {
        Some(Value::Array(arr)) => Some(
            arr.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect(),
        ),
        _ => None,
    }
}

fn find_symbol_pattern_arg(args: &Args) -> Result<String> {
    if let Some(v) = opt_string(args, "name_path_pattern") {
        return Ok(v);
    }
    if let Some(v) = opt_string(args, "name_path") {
        return Ok(v);
    }
    bail!("Missing required parameter: name_path_pattern")
}

fn is_mutating_tool(name: &str) -> bool {
    matches!(
        name,
        "create_text_file"
            | "replace_content"
            | "replace_in_files"
            | "replace_symbol_body"
            | "insert_after_symbol"
            | "insert_before_symbol"
            | "rename_symbol"
            | "safe_delete_symbol"
            | "write_memory"
            | "delete_memory"
            | "rename_memory"
            | "edit_memory"
            | "execute_shell_command"
            | "activate_project"
            | "onboarding"
    )
}

pub async fn call_tool(engine: &Arc<Engine>, name: &str, args: &Value) -> Result<String> {
    let st = engine.current().await;
    if st.project.config.excluded_tools.iter().any(|t| t == name) {
        bail!("Tool '{name}' is excluded in the project configuration");
    }
    drop(st);
    if is_mutating_tool(name) {
        let _guard = engine.lock_mutations().await;
        dispatch_tool(engine, name, args).await
    } else {
        let _guard = engine.lock_reads().await;
        dispatch_tool(engine, name, args).await
    }
}

async fn dispatch_tool(engine: &Arc<Engine>, name: &str, args: &Value) -> Result<String> {
    let a = arg_map(args);
    match name {
        "activate_project" => {
            let project = req_string(&a, "project")?;
            engine.activate_project(&project).await
        }
        "get_current_config" => engine.get_current_config().await,
        "initial_instructions" => Ok(engine.initial_instructions().await),
        "onboarding" => engine.onboarding().await,
        "read_file" => {
            let relative_path = req_string(&a, "relative_path")?;
            let start_line = i64_or(&a, "start_line", 0);
            let end_line = a.get("end_line").and_then(|v| v.as_i64());
            let max_answer_chars = i64_or(&a, "max_answer_chars", -1);
            engine
                .read_file(&relative_path, start_line, end_line, max_answer_chars)
                .await
        }
        "create_text_file" => {
            let relative_path = req_string(&a, "relative_path")?;
            let content = req_string(&a, "content")?;
            engine.create_text_file(&relative_path, &content).await
        }
        "list_dir" => {
            let relative_path = {
                let v = str_or(&a, "relative_path", ".");
                if v.is_empty() { ".".to_string() } else { v }
            };
            let recursive = bool_or(&a, "recursive", false);
            let skip_ignored_files = bool_or(&a, "skip_ignored_files", false);
            let max_answer_chars = i64_or(&a, "max_answer_chars", -1);
            engine
                .list_dir(
                    &relative_path,
                    recursive,
                    skip_ignored_files,
                    max_answer_chars,
                )
                .await
        }
        "find_file" => {
            let file_mask = req_string(&a, "file_mask")?;
            let relative_path = str_or(&a, "relative_path", ".");
            let skip_ignored_files = bool_or(&a, "skip_ignored_files", false);
            engine
                .find_file(&file_mask, &relative_path, skip_ignored_files)
                .await
        }
        "replace_content" => {
            let relative_path = req_string(&a, "relative_path")?;
            let needle = req_string(&a, "needle")?;
            let repl = req_string(&a, "repl")?;
            let mode = req_string(&a, "mode")?;
            let allow = bool_or(&a, "allow_multiple_occurrences", false);
            engine
                .replace_content(&relative_path, &needle, &repl, &mode, allow)
                .await
        }
        "replace_in_files" => {
            let needle = req_string(&a, "needle")?;
            let repl = req_string(&a, "repl")?;
            let mode = req_string(&a, "mode")?;
            let relative_path = str_or(&a, "relative_path", "");
            let include = str_or(&a, "paths_include_glob", "");
            let exclude = str_or(&a, "paths_exclude_glob", "");
            let dry_run = bool_or(&a, "dry_run", false);
            let occurrence_ids = string_list(&a, "occurrence_ids");
            let expected_count = i64_or(&a, "expected_count", -1);
            let max_answer_chars = i64_or(&a, "max_answer_chars", -1);
            engine
                .replace_in_files(
                    &needle,
                    &repl,
                    &mode,
                    &relative_path,
                    &include,
                    &exclude,
                    dry_run,
                    occurrence_ids,
                    expected_count,
                    max_answer_chars,
                )
                .await
        }
        "search_for_pattern" => {
            let pattern = req_string(&a, "substring_pattern")?;
            let ctx_before = i64_or(&a, "context_lines_before", 0).max(0) as usize;
            let ctx_after = i64_or(&a, "context_lines_after", 0).max(0) as usize;
            let include = opt_string(&a, "paths_include_glob");
            let exclude = opt_string(&a, "paths_exclude_glob");
            let rel = opt_string(&a, "relative_path");
            let restrict_code = bool_or(&a, "restrict_search_to_code_files", false);
            let skip_ignored_files = bool_or(&a, "skip_ignored_files", true);
            let multiline = bool_or(&a, "multiline", true);
            let max_answer_chars = i64_or(&a, "max_answer_chars", -1);
            let opts = SearchOpts {
                relative_path: rel.as_deref(),
                context_lines_before: ctx_before,
                context_lines_after: ctx_after,
                restrict_search_to_code_files: restrict_code,
                paths_include_glob: include.as_deref(),
                paths_exclude_glob: exclude.as_deref(),
                multiline,
                case_insensitive: false,
                skip_ignored_files,
            };
            engine
                .search_for_pattern(&pattern, opts, max_answer_chars)
                .await
        }
        "get_symbols_overview" => {
            let relative_path = req_string(&a, "relative_path")?;
            let depth = i64_or(&a, "depth", -1) as i32;
            let max_answer_chars = i64_or(&a, "max_answer_chars", -1);
            engine
                .get_symbols_overview(&relative_path, depth, max_answer_chars)
                .await
        }
        "find_symbol" => {
            let pattern = find_symbol_pattern_arg(&a)?;
            let depth = i64_or(&a, "depth", 0) as i32;
            let relative_path = str_or(&a, "relative_path", "");
            let include_body = bool_or(&a, "include_body", false);
            let include_info = bool_or(&a, "include_info", false);
            let include_kinds = u32_list(&a, "include_kinds");
            let exclude_kinds = u32_list(&a, "exclude_kinds");
            let substring_matching = bool_or(&a, "substring_matching", false);
            let max_matches = i64_or(&a, "max_matches", -1);
            let max_answer_chars = i64_or(&a, "max_answer_chars", -1);
            engine
                .find_symbol(
                    &pattern,
                    depth,
                    &relative_path,
                    include_body,
                    include_info,
                    &include_kinds,
                    &exclude_kinds,
                    substring_matching,
                    max_matches,
                    max_answer_chars,
                )
                .await
        }
        "find_referencing_symbols" => {
            let name_path = if let Some(v) = opt_string(&a, "name_path") {
                v
            } else if let Some(v) = opt_string(&a, "name_path_pattern") {
                v
            } else {
                bail!("Missing required parameter: name_path")
            };
            let relative_path = req_string(&a, "relative_path")?;
            let include_kinds = u32_list(&a, "include_kinds");
            let exclude_kinds = u32_list(&a, "exclude_kinds");
            let max_answer_chars = i64_or(&a, "max_answer_chars", -1);
            engine
                .find_referencing_symbols(
                    &name_path,
                    &relative_path,
                    &include_kinds,
                    &exclude_kinds,
                    max_answer_chars,
                )
                .await
        }
        "find_implementations" => {
            let name_path = if let Some(v) = opt_string(&a, "name_path") {
                v
            } else if let Some(v) = opt_string(&a, "name_path_pattern") {
                v
            } else {
                bail!("Missing required parameter: name_path")
            };
            let relative_path = req_string(&a, "relative_path")?;
            let include_info = bool_or(&a, "include_info", false);
            let include_kinds = u32_list(&a, "include_kinds");
            let exclude_kinds = u32_list(&a, "exclude_kinds");
            let max_answer_chars = i64_or(&a, "max_answer_chars", -1);
            engine
                .find_implementations(
                    &name_path,
                    &relative_path,
                    include_info,
                    &include_kinds,
                    &exclude_kinds,
                    max_answer_chars,
                )
                .await
        }
        "find_type_hierarchy" => {
            let name_path = if let Some(v) = opt_string(&a, "name_path") {
                v
            } else if let Some(v) = opt_string(&a, "name_path_pattern") {
                v
            } else {
                bail!("Missing required parameter: name_path")
            };
            let relative_path = req_string(&a, "relative_path")?;
            let direction = str_or(&a, "direction", "subtypes");
            let include_info = bool_or(&a, "include_info", false);
            let include_kinds = u32_list(&a, "include_kinds");
            let exclude_kinds = u32_list(&a, "exclude_kinds");
            let max_answer_chars = i64_or(&a, "max_answer_chars", -1);
            engine
                .find_type_hierarchy(
                    &name_path,
                    &relative_path,
                    &direction,
                    include_info,
                    &include_kinds,
                    &exclude_kinds,
                    max_answer_chars,
                )
                .await
        }
        "find_declaration" => {
            let relative_path = req_string(&a, "relative_path")?;
            let regex = req_string(&a, "regex")?;
            let containing = opt_string(&a, "containing_symbol_name_path");
            let include_body = bool_or(&a, "include_body", false);
            let include_info = bool_or(&a, "include_info", false);
            engine
                .find_declaration(
                    &relative_path,
                    &regex,
                    containing.as_deref(),
                    include_body,
                    include_info,
                )
                .await
        }
        "get_diagnostics_for_file" => {
            let relative_path = req_string(&a, "relative_path")?;
            let start_line = i64_or(&a, "start_line", 0);
            let end_line = i64_or(&a, "end_line", -1);
            let min_severity = i64_or(&a, "min_severity", 4);
            let max_answer_chars = i64_or(&a, "max_answer_chars", -1);
            engine
                .get_diagnostics_for_file(
                    &relative_path,
                    start_line,
                    end_line,
                    min_severity,
                    max_answer_chars,
                )
                .await
        }
        "replace_symbol_body" => {
            let name_path = req_string(&a, "name_path")?;
            let relative_path = req_string(&a, "relative_path")?;
            let body = req_string(&a, "body")?;
            engine
                .replace_symbol_body(&name_path, &relative_path, &body)
                .await
        }
        "insert_after_symbol" => {
            let name_path = req_string(&a, "name_path")?;
            let relative_path = req_string(&a, "relative_path")?;
            let body = req_string(&a, "body")?;
            engine
                .insert_after_symbol(&name_path, &relative_path, &body)
                .await
        }
        "insert_before_symbol" => {
            let name_path = req_string(&a, "name_path")?;
            let relative_path = req_string(&a, "relative_path")?;
            let body = req_string(&a, "body")?;
            engine
                .insert_before_symbol(&name_path, &relative_path, &body)
                .await
        }
        "rename_symbol" => {
            let name_path = req_string(&a, "name_path")?;
            let relative_path = req_string(&a, "relative_path")?;
            let new_name = req_string(&a, "new_name")?;
            engine
                .rename_symbol(&name_path, &relative_path, &new_name)
                .await
        }
        "safe_delete_symbol" => {
            let pattern = if let Some(v) = opt_string(&a, "name_path_pattern") {
                v
            } else if let Some(v) = opt_string(&a, "name_path") {
                v
            } else {
                bail!("Missing required parameter: name_path_pattern")
            };
            let relative_path = req_string(&a, "relative_path")?;
            engine.safe_delete_symbol(&pattern, &relative_path).await
        }
        "write_memory" => {
            let memory_name = req_string(&a, "memory_name")?;
            let content = req_string(&a, "content")?;
            engine.write_memory(&memory_name, &content).await
        }
        "read_memory" => {
            let memory_name = req_string(&a, "memory_name")?;
            engine.read_memory(&memory_name).await
        }
        "list_memories" => {
            let topic = str_or(&a, "topic", "");
            engine.list_memories(&topic).await
        }
        "delete_memory" => {
            let memory_name = req_string(&a, "memory_name")?;
            engine.delete_memory(&memory_name).await
        }
        "rename_memory" => {
            let old_name = req_string(&a, "old_name")?;
            let new_name = req_string(&a, "new_name")?;
            engine.rename_memory(&old_name, &new_name).await
        }
        "edit_memory" => {
            let memory_name = req_string(&a, "memory_name")?;
            let needle = req_string(&a, "needle")?;
            let repl = req_string(&a, "repl")?;
            let mode = req_string(&a, "mode")?;
            let allow = bool_or(&a, "allow_multiple_occurrences", false);
            engine
                .edit_memory(&memory_name, &needle, &repl, &mode, allow)
                .await
        }
        "execute_shell_command" => {
            let command = req_string(&a, "command")?;
            let cwd = opt_string(&a, "cwd");
            let capture_stderr = bool_or(&a, "capture_stderr", true);
            let max_answer_chars = i64_or(&a, "max_answer_chars", -1);
            engine
                .execute_shell_command(&command, cwd.as_deref(), capture_stderr, max_answer_chars)
                .await
        }
        other => Err(anyhow!("Unknown tool: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mutation_tools_are_classified() {
        for name in [
            "create_text_file",
            "replace_content",
            "replace_in_files",
            "replace_symbol_body",
            "insert_after_symbol",
            "insert_before_symbol",
            "rename_symbol",
            "safe_delete_symbol",
            "write_memory",
            "delete_memory",
            "rename_memory",
            "edit_memory",
            "execute_shell_command",
            "activate_project",
        ] {
            assert!(is_mutating_tool(name), "{name} should be serialized");
        }
        for name in [
            "read_file",
            "list_dir",
            "find_file",
            "search_for_pattern",
            "get_symbols_overview",
            "find_symbol",
            "find_referencing_symbols",
            "find_implementations",
            "find_type_hierarchy",
            "find_declaration",
            "get_diagnostics_for_file",
            "read_memory",
            "list_memories",
            "get_current_config",
        ] {
            assert!(!is_mutating_tool(name), "{name} should stay parallel");
        }
    }
    #[test]
    fn tool_definitions_json_matches_definitions() {
        let cached = tool_definitions_json();
        let parsed: Value = serde_json::from_str(cached).expect("cached tools JSON must parse");
        assert_eq!(parsed, Value::Array(tool_definitions()));
        assert_eq!(parsed.as_array().map(|a| a.len()), Some(30));
        // Ikinci cagri ayni bellegi dondurur (yeniden serilestirme yok).
        assert!(std::ptr::eq(
            cached.as_bytes(),
            tool_definitions_json().as_bytes()
        ));
    }
    #[test]
    fn tool_definitions_json_filtered_matches_filtered_definitions() {
        let excl: Vec<String> = ["read_file", "find_symbol"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let filtered = tool_definitions_json_filtered(&excl);
        let parsed: Value =
            serde_json::from_str(&filtered).expect("filtered tools JSON must parse");
        let expect: Vec<Value> = tool_definitions()
            .into_iter()
            .filter(|t| {
                let name = t.get("name").and_then(|v| v.as_str()).unwrap_or("");
                !excl.iter().any(|e| e == name)
            })
            .collect();
        assert_eq!(parsed, Value::Array(expect));
        assert_eq!(parsed.as_array().map(|a| a.len()), Some(28));
        // Ayni kume farkli sira/tekrarla gelirse ayni onbellek girdisi doner.
        let again = tool_definitions_json_filtered(&[
            "find_symbol".to_string(),
            "read_file".to_string(),
            "find_symbol".to_string(),
        ]);
        assert!(Arc::ptr_eq(&filtered, &again));
        // Bos dislama tum listeyle birebir aynidir, bilinmeyen ad sonucu degistirmez.
        assert_eq!(
            tool_definitions_json_filtered(&[]).as_str(),
            tool_definitions_json()
        );
        let unknown: Value =
            serde_json::from_str(&tool_definitions_json_filtered(&["nope_tool".to_string()]))
                .unwrap();
        assert_eq!(unknown.as_array().map(|a| a.len()), Some(30));
    }
}

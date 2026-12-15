use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hasher};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin};
use tokio::sync::{Mutex, oneshot, watch};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const DIAG_WAIT_TIMEOUT: Duration = Duration::from_millis(2000);
/// rust-analyzer ilk açılışta workspace'i yükleyip `experimental/serverStatus`
/// ile `quiescent: true` bildirir; sorguların eksik sonuçla başlamaması için
/// bu sinyal en fazla bu süre beklenir.
const RA_READY_TIMEOUT: Duration = Duration::from_secs(20);

#[cfg(unix)]
unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

fn kill_process_group(pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        // Dil sunucusu kendi süreç grubunda başlatılır; grubun tamamını sonlandır.
        unsafe {
            let _ = kill(-(pid as i32), 9);
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
}

#[derive(Clone, Debug)]
pub struct ServerConfig {
    pub key: String,    // "rust", "typescript", "python", "go", "cpp", "ruby", "bash"
    pub binary: String, // tam yol veya PATH'ten çözülmüş program adı
    pub args: Vec<String>,
    pub language_id: String, // "rust", "python", "typescript", ...
}

/// Dosya uzantısına (ya da bilinen dosya adına) göre LSP languageId.
pub fn language_id_for_path(path: &Path) -> Option<&'static str> {
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        if matches!(name, "Gemfile" | "Rakefile" | "config.ru" | "gems.rb") {
            return Some("ruby");
        }
        if name.starts_with('.') && (name.contains("bash") || name.contains("zsh")) {
            return Some("bash");
        }
    }
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "rs" => "rust",
        "ts" | "mts" | "cts" => "typescript",
        "tsx" => "typescriptreact",
        "js" | "mjs" | "cjs" => "javascript",
        "jsx" => "javascriptreact",
        "py" | "pyi" | "pyw" => "python",
        "go" => "go",
        "c" | "h" => "c",
        "cpp" | "cc" | "cxx" | "c++" | "hpp" | "hh" | "hxx" | "h++" | "ipp" | "tpp" => "cpp",
        "rb" | "rbw" | "rake" | "gemspec" => "ruby",
        "sh" | "bash" | "zsh" | "ksh" => "bash",
        _ => return None,
    })
}

/// languageId -> dil sunucusu anahtarı.
pub fn server_key_for_language(language_id: &str) -> &'static str {
    match language_id {
        "rust" => "rust",
        "typescript" | "typescriptreact" | "javascript" | "javascriptreact" => "typescript",
        "python" => "python",
        "go" => "go",
        "c" | "cpp" => "cpp",
        "ruby" => "ruby",
        "bash" | "shell" | "sh" => "bash",
        _ => "",
    }
}

/// Serena project.yml "language_servers" değerlerini desteklenen anahtarlara çevir.
pub fn normalize_server_ids(ids: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for id in ids {
        let k = id.trim().to_ascii_lowercase().replace('-', "_");
        let mapped = match k.as_str() {
            "rust" | "rust_analyzer" => "rust",
            "typescript" | "typescript_language_server" | "vtsls" => "typescript",
            "python" | "python_jedi" | "jedi" | "jedi_language_server" => "python",
            "python_basedpyright" | "basedpyright" => "python_basedpyright",
            "python_pyright" | "pyright" => "python_pyright",
            "go" | "gopls" => "go",
            "cpp" | "c" | "c++" | "clangd" => "cpp",
            "ruby" | "ruby_lsp" | "solargraph" => "ruby",
            "bash" | "bash_language_server" | "shell" | "sh" => "bash",
            _ => continue,
        };
        if !out.iter().any(|v| v == mapped) {
            out.push(mapped.to_string());
        }
    }
    out
}

#[cfg(unix)]
fn is_executable_file(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p)
        .map(|md| md.is_file() && md.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable_file(p: &Path) -> bool {
    p.is_file()
}

fn which(name: &str) -> Option<PathBuf> {
    if name.contains('/') {
        let p = PathBuf::from(name);
        return is_executable_file(&p).then_some(p);
    }
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let p = dir.join(name);
        if is_executable_file(&p) {
            return Some(p);
        }
    }
    None
}

fn env_override(env_names: &[&str]) -> Option<PathBuf> {
    for n in env_names {
        if let Ok(v) = std::env::var(n) {
            let t = v.trim();
            if !t.is_empty() {
                let p = PathBuf::from(t);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    None
}

fn typescript_static_candidates() -> Vec<PathBuf> {
    let rel = "language_servers/static/TypeScriptLanguageServer/ts-lsp/node_modules/.bin/typescript-language-server";
    let mut homes: Vec<PathBuf> = Vec::new();
    for key in ["FASTFIND_HOME", "GLYPH_HOME", "SERENA_HOME"] {
        if let Ok(h) = std::env::var(key) {
            let t = h.trim();
            if !t.is_empty() {
                let p = PathBuf::from(t);
                if !homes.contains(&p) {
                    homes.push(p);
                }
            }
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let t = home.trim();
        if !t.is_empty() {
            let p = PathBuf::from(t).join(".serena");
            if !homes.contains(&p) {
                homes.push(p);
            }
        }
    }
    homes.into_iter().map(|h| h.join(rel)).collect()
}

fn resolve_typescript_server(env_keys: &[&str]) -> Option<PathBuf> {
    for env_key in env_keys {
        if let Ok(v) = std::env::var(env_key) {
            let t = v.trim();
            if !t.is_empty() {
                let p = PathBuf::from(t);
                if is_executable_file(&p) {
                    return Some(p);
                }
            }
        }
    }
    if let Some(p) = which("typescript-language-server") {
        return Some(p);
    }
    typescript_static_candidates()
        .into_iter()
        .find(|p| is_executable_file(p))
}

fn rustup_which_rust_analyzer() -> Option<PathBuf> {
    let out = std::process::Command::new("rustup")
        .args(["which", "rust-analyzer"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout);
    let p = PathBuf::from(s.trim());
    p.is_file().then_some(p)
}

/// rustup vekili bileşen kurulu değilken mevcut görünür ve çalıştırınca
/// "Unknown binary" hatası verir. Adayı gerçekten çalıştırıp doğrula.
fn rust_analyzer_works(binary: &Path) -> bool {
    std::process::Command::new(binary)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn resolve_rust_analyzer(env_keys: &[&str]) -> Result<PathBuf> {
    if let Some(p) = env_override(env_keys) {
        if rust_analyzer_works(&p) {
            return Ok(p);
        }
        bail!(
            "rust-analyzer at {} is not usable; install with: rustup component add rust-analyzer",
            p.display()
        );
    }
    let mut broken = false;
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(p) = which("rust-analyzer") {
        candidates.push(p);
    }
    if let Some(p) = rustup_which_rust_analyzer()
        && !candidates.contains(&p)
    {
        candidates.push(p);
    }
    for p in candidates {
        if rust_analyzer_works(&p) {
            return Ok(p);
        }
        broken = true;
    }
    if broken {
        bail!(
            "rust-analyzer is installed but does not run correctly (broken rustup proxy?); install with: rustup component add rust-analyzer"
        );
    }
    bail!("rust-analyzer not found; install with: rustup component add rust-analyzer")
}

fn python_args_for(binary: &Path) -> Vec<String> {
    let name = binary
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if name.contains("jedi") {
        Vec::new()
    } else {
        vec!["--stdio".to_string()]
    }
}

/// Sunucu anahtarı için çalıştırılabilir dosya ve argümanları bul.
pub fn resolve_server(server_key: &str) -> Result<ServerConfig> {
    let key = server_key.trim();
    let suffix = key.to_ascii_uppercase();
    let env_key = format!("FASTFIND_{suffix}_BIN");
    let legacy_env_key = format!("GLYPH_{suffix}_BIN");
    let env_keys = [env_key.as_str(), legacy_env_key.as_str()];

    let make = |binary: PathBuf, args: Vec<&str>, language_id: &'static str| ServerConfig {
        key: key.to_string(),
        binary: binary.to_string_lossy().into_owned(),
        args: args.into_iter().map(String::from).collect(),
        language_id: language_id.to_string(),
    };

    match key {
        "rust" => {
            let binary = resolve_rust_analyzer(&env_keys)?;
            Ok(make(binary, vec![], "rust"))
        }
        "typescript" => {
            let binary = resolve_typescript_server(&env_keys).with_context(|| {
                "typescript-language-server not found; install with: npm install -g typescript typescript-language-server"
            })?;
            Ok(make(binary, vec!["--stdio"], "typescript"))
        }
        k if k == "python" || k.starts_with("python_") => {
            if let Some(p) = env_override(&[
                env_key.as_str(),
                legacy_env_key.as_str(),
                "FASTFIND_PYTHON_BIN",
                "GLYPH_PYTHON_BIN",
            ]) {
                let owned = python_args_for(&p);
                let args: Vec<&str> = owned.iter().map(String::as_str).collect();
                return Ok(make(p, args, "python"));
            }
            let candidates: &[(&str, Vec<&str>, &str)] = if k.contains("basedpyright") {
                &[
                    (
                        "basedpyright-langserver",
                        vec!["--stdio"],
                        "pip install basedpyright (or: npm install -g basedpyright)",
                    ),
                    (
                        "jedi-language-server",
                        vec![],
                        "pip install jedi-language-server",
                    ),
                    (
                        "pyright-langserver",
                        vec!["--stdio"],
                        "npm install -g pyright",
                    ),
                ]
            } else if k.contains("pyright") {
                &[
                    (
                        "pyright-langserver",
                        vec!["--stdio"],
                        "npm install -g pyright",
                    ),
                    (
                        "jedi-language-server",
                        vec![],
                        "pip install jedi-language-server",
                    ),
                    (
                        "basedpyright-langserver",
                        vec!["--stdio"],
                        "pip install basedpyright (or: npm install -g basedpyright)",
                    ),
                ]
            } else {
                &[
                    (
                        "jedi-language-server",
                        vec![],
                        "pip install jedi-language-server",
                    ),
                    (
                        "basedpyright-langserver",
                        vec!["--stdio"],
                        "pip install basedpyright (or: npm install -g basedpyright)",
                    ),
                    (
                        "pyright-langserver",
                        vec!["--stdio"],
                        "npm install -g pyright",
                    ),
                ]
            };
            for (name, args, _hint) in candidates {
                if let Some(b) = which(name) {
                    return Ok(make(b, args.clone(), "python"));
                }
            }
            let tried: Vec<&str> = candidates.iter().map(|(n, _, _)| *n).collect();
            let hints: Vec<String> = candidates
                .iter()
                .map(|(n, _, h)| format!("  '{n}': {h}"))
                .collect();
            bail!(
                "no Python language server found in PATH; tried: {}; install one of:\n{}",
                tried.join(", "),
                hints.join("\n")
            )
        }
        "go" => {
            let binary = env_override(&env_keys)
                .or_else(|| which("gopls"))
                .with_context(
                    || "gopls not found; install with: go install golang.org/x/tools/gopls@latest",
                )?;
            Ok(make(binary, vec![], "go"))
        }
        "cpp" => {
            let binary = env_override(&env_keys)
                .or_else(|| which("clangd"))
                .with_context(
                    || "clangd not found; install with: apt install clangd (or brew install llvm)",
                )?;
            Ok(make(binary, vec![], "cpp"))
        }
        "ruby" => {
            if let Some(p) = env_override(&[
                env_key.as_str(),
                legacy_env_key.as_str(),
                "FASTFIND_RUBY_BIN",
                "GLYPH_RUBY_BIN",
            ]) {
                let name = p
                    .file_name()
                    .map(|n| n.to_string_lossy().to_ascii_lowercase())
                    .unwrap_or_default();
                let args = if name.contains("solargraph") {
                    vec!["stdio"]
                } else {
                    vec![]
                };
                return Ok(make(p, args, "ruby"));
            }
            if let Some(b) = which("ruby-lsp") {
                return Ok(make(b, vec![], "ruby"));
            }
            if let Some(b) = which("solargraph") {
                return Ok(make(b, vec!["stdio"], "ruby"));
            }
            bail!(
                "neither 'ruby-lsp' nor 'solargraph' found in PATH; install with: gem install ruby-lsp"
            )
        }
        "bash" => {
            let binary = env_override(&env_keys)
                .or_else(|| which("bash-language-server"))
                .with_context(|| "bash-language-server not found; install with: npm install -g bash-language-server")?;
            Ok(make(binary, vec!["start"], "bash"))
        }
        _ => bail!("unknown language server key: '{server_key}'"),
    }
}

#[derive(Debug, Clone)]
struct DocState {
    version: i64,
    hash: u64,
    #[allow(dead_code)]
    language_id: String,
}

#[derive(Debug, Clone)]
struct DiagnosticEntry {
    version: Option<i64>,
    /// Sürümsüz bildirim geldiği anda istemcinin bildiği doküman sürümü/içerik özeti.
    /// Eski içerik için gecikmiş bildirimler bu anlık görüntüyle elenir.
    doc_version: Option<i64>,
    doc_hash: Option<u64>,
    diagnostics: Vec<Value>,
}

/// Önbellekteki tanılamaların hedef doküman sürümüyle uyumlu olup olmadığı.
/// Sürümlü bildirimlerde hedef sürüm veya sonrası kabul edilir; sürümsüzlerde
/// bildirim anındaki doküman anlık görüntüsü hedef sürüm/özetle birebir eşleşmelidir.
fn diag_is_compatible(
    entry_version: Option<i64>,
    entry_doc_version: Option<i64>,
    entry_doc_hash: Option<u64>,
    target_version: i64,
    target_hash: u64,
) -> bool {
    match entry_version {
        Some(v) => v >= target_version,
        None => entry_doc_version == Some(target_version) && entry_doc_hash == Some(target_hash),
    }
}

fn content_hash(text: &str) -> u64 {
    let mut h = DefaultHasher::new();
    h.write(text.as_bytes());
    h.write_usize(text.len());
    h.finish()
}

/// LSP sunucusu içerik değiştiği/sunucu iptal ettiği için isteği reddettiyse
/// kısa bir gecikmeyle yeniden dene (ör. rust-analyzer arka plan cargo check
/// sırasında references isteğini -32801 ile iptal edebilir).
fn is_retryable_lsp_error(e: &anyhow::Error) -> bool {
    let s = e.to_string().to_ascii_lowercase();
    s.contains("-32801")
        || s.contains("-32802")
        || s.contains("content modified")
        || s.contains("server cancelled")
}

fn file_uri(path: &Path) -> String {
    let p = path.to_string_lossy();
    let mut out = String::from("file://");
    for &b in p.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' | b':' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let start = if rest.starts_with('/') {
        0
    } else {
        rest.find('/')? + 1
    };
    let raw = &rest.as_bytes()[start..];
    let mut bytes = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%'
            && i + 2 < raw.len()
            && let (Some(h), Some(l)) = (hex_val(raw[i + 1]), hex_val(raw[i + 2]))
        {
            bytes.push(h * 16 + l);
            i += 3;
            continue;
        }
        bytes.push(raw[i]);
        i += 1;
    }
    String::from_utf8(bytes).ok().map(PathBuf::from)
}

fn text_document_params(path: &Path) -> Value {
    json!({ "textDocument": { "uri": file_uri(path) } })
}

fn position_params(path: &Path, line: u32, character: u32) -> Value {
    json!({
        "textDocument": { "uri": file_uri(path) },
        "position": { "line": line, "character": character }
    })
}

fn server_request_result(
    method: &str,
    params: Option<&Value>,
    root: &Path,
    root_name: &str,
) -> Option<Value> {
    match method {
        "workspace/configuration" => {
            let n = params
                .and_then(|p| p.pointer("/items"))
                .and_then(Value::as_array)
                .map(|a| a.len())
                .unwrap_or(0);
            Some(Value::Array(vec![Value::Null; n]))
        }
        "window/workDoneProgress/create"
        | "client/registerCapability"
        | "client/unregisterCapability" => Some(Value::Null),
        "workspace/workspaceFolders" => Some(json!([{
            "uri": file_uri(root),
            "name": root_name,
        }])),
        "workspace/applyEdit" => Some(json!({ "applied": false })),
        _ => None,
    }
}

fn server_request_response(
    id: &Value,
    method: &str,
    params: Option<&Value>,
    root: &Path,
    root_name: &str,
) -> Value {
    match server_request_result(method, params, root, root_name) {
        Some(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        None => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32601,
                "message": format!("Method not found: {method}")
            }
        }),
    }
}

async fn write_msg(stdin: &mut ChildStdin, msg: &Value) -> Result<()> {
    let body = serde_json::to_vec(msg)?;
    stdin
        .write_all(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes())
        .await?;
    stdin.write_all(&body).await?;
    stdin.flush().await?;
    Ok(())
}

async fn read_message(
    reader: &mut BufReader<tokio::process::ChildStdout>,
) -> Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    loop {
        let mut line = Vec::new();
        let n = reader.read_until(b'\n', &mut line).await?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = String::from_utf8_lossy(&line);
        let trimmed = trimmed.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        let lower = trimmed.to_ascii_lowercase();
        if let Some(v) = lower.strip_prefix("content-length:") {
            content_length = v.trim().parse::<usize>().ok();
        }
    }
    let len = content_length.ok_or_else(|| anyhow!("LSP message missing Content-Length header"))?;
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).await?;
    Ok(Some(
        serde_json::from_slice(&body).map_err(|e| anyhow!("invalid LSP message body: {e}"))?,
    ))
}

pub struct LspClient {
    key: String,
    capabilities: Value,
    next_id: AtomicI64,
    closed: Arc<AtomicBool>,
    pending: Arc<Mutex<HashMap<i64, oneshot::Sender<Result<Value>>>>>,
    stdin: Arc<Mutex<ChildStdin>>,
    sync_lock: Mutex<()>,
    docs: Arc<Mutex<HashMap<PathBuf, DocState>>>,
    diags: Arc<std::sync::Mutex<HashMap<PathBuf, DiagnosticEntry>>>,
    /// Her publishDiagnostics güncellemesinde artar; tanılama bekleyenler
    /// 10 ms'lik yoklama döngüsü yerine bunu dinler.
    diag_tx: watch::Sender<u64>,
    /// rust-analyzer `experimental/serverStatus` quiescent sinyali gelince true.
    ready_tx: watch::Sender<bool>,
    child: Mutex<Option<Child>>,
    /// Dil sunucusu süreç grubunun lider pid'i; öldürüldüğünde 0'a çekilir.
    pid: AtomicU32,
    /// Son LSP isteğinin zamanı (ms); boşta dil sunucusunu kapatmak için.
    last_used_ms: AtomicU64,
    /// Devam eden istek sayısı; boşta kapatma sırasında yanlışlıkla kesmemek için.
    in_flight: AtomicUsize,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

struct InFlightGuard<'a>(&'a AtomicUsize);

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Drop for LspClient {
    fn drop(&mut self) {
        let pid = self.pid.swap(0, Ordering::Relaxed);
        if pid != 0 {
            kill_process_group(Some(pid));
        }
    }
}

impl LspClient {
    pub async fn spawn(root: &Path, server: &ServerConfig) -> Result<Arc<LspClient>> {
        let mut cmd = tokio::process::Command::new(&server.binary);
        cmd.args(&server.args)
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = cmd.spawn().with_context(|| {
            format!(
                "failed to start language server '{}' ({})",
                server.key, server.binary
            )
        })?;
        let stdout = child
            .stdout
            .take()
            .context("language server stdout not piped")?;
        let stdin = child
            .stdin
            .take()
            .context("language server stdin not piped")?;
        let stderr = child
            .stderr
            .take()
            .context("language server stderr not piped")?;

        let root_name = root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| root.to_string_lossy().into_owned());

        let pid = child.id().unwrap_or(0);
        let mut client = Arc::new(LspClient {
            key: server.key.clone(),
            capabilities: Value::Null,
            next_id: AtomicI64::new(0),
            closed: Arc::new(AtomicBool::new(false)),
            pending: Arc::new(Mutex::new(HashMap::new())),
            stdin: Arc::new(Mutex::new(stdin)),
            sync_lock: Mutex::new(()),
            docs: Arc::new(Mutex::new(HashMap::new())),
            diags: Arc::new(std::sync::Mutex::new(HashMap::new())),
            diag_tx: watch::channel(0u64).0,
            ready_tx: watch::channel(server.key != "rust").0,
            child: Mutex::new(Some(child)),
            pid: AtomicU32::new(pid),
            last_used_ms: AtomicU64::new(now_ms()),
            in_flight: AtomicUsize::new(0),
        });

        // stderr'i tüket; FASTFIND_LOG=1 (veya eski GLYPH_LOG=1) ise stderr'e aktar.
        let log = crate::fsutil::env_compat("LOG").is_some_and(|v| v == "1");
        let skey = server.key.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if log {
                    eprintln!("[lsp:{skey}:stderr] {line}");
                }
            }
        });

        // Reader task: yanıtları pending'e dağıt, sunucu isteklerini yanıtla,
        // publishDiagnostics'i önbelleğe yaz.
        let pending = client.pending.clone();
        let diags = client.diags.clone();
        let diag_tx = client.diag_tx.clone();
        let ready_tx = client.ready_tx.clone();
        let docs = client.docs.clone();
        let closed = client.closed.clone();
        let wstdin = client.stdin.clone();
        let rroot = root.to_path_buf();
        let rroot_name = root_name.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            loop {
                let msg = match read_message(&mut reader).await {
                    Ok(m) => m,
                    Err(_) => break,
                };
                let Some(msg) = msg else { break };

                if msg.get("method").is_none() {
                    // Bizim isteklerimize gelen yanıt.
                    if let Some(id) = msg.get("id").and_then(Value::as_i64) {
                        let tx = pending.lock().await.remove(&id);
                        if let Some(tx) = tx {
                            if let Some(err) = msg.get("error") {
                                let m = err
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or("unknown error");
                                let code = err.get("code").and_then(Value::as_i64).unwrap_or(0);
                                let _ = tx.send(Err(anyhow!("LSP error {code}: {m}")));
                            } else {
                                let _ =
                                    tx.send(Ok(msg.get("result").cloned().unwrap_or(Value::Null)));
                            }
                        }
                    }
                    continue;
                }

                let method = msg
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                match msg.get("id") {
                    Some(id) if !id.is_null() => {
                        // Sunucudan gelen istek.
                        let resp = server_request_response(
                            id,
                            method,
                            msg.get("params"),
                            &rroot,
                            &rroot_name,
                        );
                        let mut w = wstdin.lock().await;
                        if write_msg(&mut w, &resp).await.is_err() {
                            break;
                        }
                    }
                    _ => {
                        // Bildirim.
                        if method == "textDocument/publishDiagnostics" {
                            let mut changed = false;
                            if let Some(uri) = msg.pointer("/params/uri").and_then(Value::as_str)
                                && let Some(p) = uri_to_path(uri)
                            {
                                let items = msg
                                    .pointer("/params/diagnostics")
                                    .and_then(Value::as_array)
                                    .cloned()
                                    .unwrap_or_default();
                                let version =
                                    msg.pointer("/params/version").and_then(Value::as_i64);
                                // Sürümsüz bildirim, geldiği andaki doküman durumuyla eşleştirilir;
                                // didChange gönderimi sırasında gelen eski bildirim böylece elenir.
                                let (doc_version, doc_hash) = {
                                    let docs_guard = docs.lock().await;
                                    docs_guard
                                        .get(&p)
                                        .map(|d| (Some(d.version), Some(d.hash)))
                                        .unwrap_or((None, None))
                                };
                                {
                                    let mut map = diags.lock().unwrap_or_else(|e| e.into_inner());
                                    // Gecikmiş eski sürüm bildirimi daha yeni önbelleği ezmesin.
                                    let stale = match (version, map.get(&p).and_then(|e| e.version))
                                    {
                                        (Some(new_v), Some(old_v)) => new_v < old_v,
                                        _ => false,
                                    };
                                    if !stale {
                                        map.insert(
                                            p,
                                            DiagnosticEntry {
                                                version,
                                                doc_version,
                                                doc_hash,
                                                diagnostics: items,
                                            },
                                        );
                                        changed = true;
                                    }
                                }
                            }
                            if changed {
                                diag_tx.send_modify(|v| *v = v.wrapping_add(1));
                            }
                        } else if method == "experimental/serverStatus" {
                            // rust-analyzer: health/quiescent; quiescent=true iken
                            // workspace yüklemesi ve ilk indeksleme bitmiştir.
                            if msg.pointer("/params/quiescent").and_then(Value::as_bool)
                                == Some(true)
                            {
                                ready_tx.send_replace(true);
                            }
                            if log {
                                eprintln!(
                                    "[lsp] {method} {}",
                                    msg.get("params").cloned().unwrap_or(Value::Null)
                                );
                            }
                        } else if log {
                            eprintln!("[lsp] {method}");
                        }
                    }
                }
            }
            ready_tx.send_replace(true);
            closed.store(true, Ordering::Relaxed);
            let mut pend = pending.lock().await;
            for (id, tx) in pend.drain() {
                let _ = tx.send(Err(anyhow!(
                    "language server exited before responding to request #{id}"
                )));
            }
        });

        // initialize el sıkışması.
        let init_options = match server.key.as_str() {
            "rust" => json!({
                "cargo": {"buildScripts": {"enable": true}},
                "procMacro": {"enable": true},
                // Serena ile uyumlu: tüm hedeflerde kontrol, arka plan
                // indeks ön yüklemesi kapalı ve sunucu tarafı dosya izleme.
                "checkOnSave": true,
                "check": {"allTargets": true},
                "cachePriming": {"enable": false},
                "files": {"watcher": "server"}
            }),
            _ => json!({}),
        };
        let init_params = json!({
            "processId": std::process::id(),
            "clientInfo": {"name": "fastfind", "version": env!("CARGO_PKG_VERSION")},
            "rootUri": file_uri(root),
            "rootPath": root.to_string_lossy(),
            "workspaceFolders": [{"uri": file_uri(root), "name": root_name}],
            "capabilities": {
                "workspace": {
                    "configuration": true,
                    "workspaceFolders": true,
                    "workspaceEdit": {"documentChanges": true}
                },
                "textDocument": {
                    "synchronization": {"didSave": true, "dynamicRegistration": false},
                    "documentSymbol": {"hierarchicalDocumentSymbolSupport": true},
                    "references": {"dynamicRegistration": false},
                    "rename": {"dynamicRegistration": false, "prepareSupport": true},
                    "implementation": {"dynamicRegistration": false},
                    "typeHierarchy": {"dynamicRegistration": false},
                    "diagnostic": {"dynamicRegistration": false, "relatedDocumentSupport": false},
                    "publishDiagnostics": {"relatedInformation": true}
                },
                "general": {"positionEncodings": ["utf-16"]},
                "window": {"workDoneProgress": true},
                // rust-analyzer'ın `experimental/serverStatus` (quiescent) bildirimini göndermesi için gerekli.
                "experimental": {"serverStatusNotification": true}
            },
            "initializationOptions": init_options,
        });
        let result =
            tokio::time::timeout(REQUEST_TIMEOUT, client.request("initialize", init_params))
                .await
                .map_err(|_| {
                    anyhow!(
                        "timed out waiting for 'initialize' response from language server '{}'",
                        server.key
                    )
                })??;
        let caps = result.get("capabilities").cloned().unwrap_or(result);

        // Refcount hâlâ 1 (reader/stderr task'leri alan klonlarını tutar).
        if let Some(c) = Arc::get_mut(&mut client) {
            c.capabilities = caps;
        }

        client.notify("initialized", json!({})).await?;
        if server.key == "rust" {
            let mut rx = client.ready_tx.subscribe();
            let _ = tokio::time::timeout(RA_READY_TIMEOUT, async move {
                loop {
                    if *rx.borrow() {
                        break;
                    }
                    if rx.changed().await.is_err() {
                        break;
                    }
                }
            })
            .await;
        }
        if client.closed.load(Ordering::Relaxed) {
            bail!(
                "language server '{}' exited during startup before it became ready",
                server.key
            );
        }
        Ok(client)
    }

    async fn send(&self, msg: &Value) -> Result<()> {
        let mut w = self.stdin.lock().await;
        let write_res = match tokio::time::timeout(WRITE_TIMEOUT, write_msg(&mut w, msg)).await {
            Ok(r) => r,
            Err(_) => Err(anyhow!(
                "timed out writing to language server '{}' after {}s",
                self.key,
                WRITE_TIMEOUT.as_secs()
            )),
        };
        if let Err(e) = write_res {
            drop(w);
            self.closed.store(true, Ordering::Relaxed);
            let mut child = self.child.lock().await;
            let pid = self.pid.swap(0, Ordering::Relaxed);
            if let Some(c) = child.as_mut() {
                kill_process_group(Some(pid).filter(|p| *p != 0).or_else(|| c.id()));
                let _ = c.kill().await;
            } else if pid != 0 {
                kill_process_group(Some(pid));
            }
            *child = None;
            let mut pending = self.pending.lock().await;
            for (_, tx) in pending.drain() {
                let _ = tx.send(Err(anyhow!("language server write failed")));
            }
            return Err(e);
        }
        Ok(())
    }

    pub async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let mut attempt = 0u32;
        loop {
            match self.request_once(method, params.clone()).await {
                Ok(v) => return Ok(v),
                Err(e) if attempt < 2 && is_retryable_lsp_error(&e) => {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(100 * u64::from(attempt))).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    async fn request_once(&self, method: &str, params: Value) -> Result<Value> {
        if self.closed.load(Ordering::Relaxed) {
            bail!("language server '{}' is no longer running", self.key);
        }
        self.last_used_ms.store(now_ms(), Ordering::Relaxed);
        self.in_flight.fetch_add(1, Ordering::Relaxed);
        let _in_flight_guard = InFlightGuard(&self.in_flight);
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);
        let msg = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        if let Err(e) = self.send(&msg).await {
            self.pending.lock().await.remove(&id);
            return Err(e.context(format!("failed to send '{method}' to '{}'", self.key)));
        }
        match tokio::time::timeout(REQUEST_TIMEOUT, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => {
                self.pending.lock().await.remove(&id);
                bail!(
                    "language server '{}' dropped the response to '{method}' (process exited?)",
                    self.key
                )
            }
            Err(_) => {
                self.pending.lock().await.remove(&id);
                bail!(
                    "request '{method}' to language server '{}' timed out after 60s",
                    self.key
                )
            }
        }
    }

    pub async fn notify(&self, method: &str, params: Value) -> Result<()> {
        if self.closed.load(Ordering::Relaxed) && method != "exit" {
            bail!("language server '{}' is no longer running", self.key);
        }
        let msg = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        self.send(&msg).await
    }

    pub fn capabilities(&self) -> &Value {
        &self.capabilities
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    pub fn pid(&self) -> u32 {
        self.pid.load(Ordering::Relaxed)
    }

    pub fn last_used_ms(&self) -> u64 {
        self.last_used_ms.load(Ordering::Relaxed)
    }

    pub fn has_in_flight(&self) -> bool {
        self.in_flight.load(Ordering::Relaxed) > 0
    }

    pub async fn sync_document(&self, path: &Path, language_id: &str, text: &str) -> Result<bool> {
        let (changed, _) = self.sync_document_state(path, language_id, text).await?;
        Ok(changed)
    }

    /// Senkronizasyon sonrası (değişti mi, yeni/güncel doküman sürümü) döndürür.
    async fn sync_document_state(
        &self,
        path: &Path,
        language_id: &str,
        text: &str,
    ) -> Result<(bool, i64)> {
        let hash = content_hash(text);
        let uri = file_uri(path);
        // Aynı dosya için eşzamanlı çağrıları sıraya koyar. docs kilidi
        // send ve sürüm güncellemesi boyunca tutulur; böylece didChange
        // sırasında gelen sürümsüz publishDiagnostics yeni sürümle damgalanır.
        let _sync_guard = self.sync_lock.lock().await;
        let mut docs = self.docs.lock().await;
        if let Some((version, old_hash)) = docs.get(path).map(|d| (d.version, d.hash)) {
            if old_hash == hash {
                return Ok((false, version));
            }
            let new_version = version + 1;
            let msg = json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didChange",
                "params": {
                    "textDocument": {"uri": uri, "version": new_version},
                    "contentChanges": [{"text": text}]
                }
            });
            self.send(&msg).await?;
            if let Some(doc) = docs.get_mut(path) {
                doc.version = new_version;
                doc.hash = hash;
            }
            return Ok((true, new_version));
        }
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {"uri": uri, "languageId": language_id, "version": 1, "text": text}
            }
        });
        self.send(&msg).await?;
        docs.insert(
            path.to_path_buf(),
            DocState {
                version: 1,
                hash,
                language_id: language_id.to_string(),
            },
        );
        Ok((true, 1))
    }

    pub async fn document_symbols(
        &self,
        path: &Path,
        language_id: &str,
        text: &str,
    ) -> Result<Value> {
        self.sync_document(path, language_id, text).await?;
        self.request("textDocument/documentSymbol", text_document_params(path))
            .await
    }

    pub async fn references(
        &self,
        path: &Path,
        language_id: &str,
        text: &str,
        line: u32,
        character: u32,
    ) -> Result<Value> {
        self.sync_document(path, language_id, text).await?;
        let mut params = position_params(path, line, character);
        params["context"] = json!({ "includeDeclaration": false });
        self.request("textDocument/references", params).await
    }

    pub async fn rename(
        &self,
        path: &Path,
        language_id: &str,
        text: &str,
        line: u32,
        character: u32,
        new_name: &str,
    ) -> Result<Value> {
        self.sync_document(path, language_id, text).await?;
        let mut params = position_params(path, line, character);
        params["newName"] = json!(new_name);
        self.request("textDocument/rename", params).await
    }

    pub async fn implementations(
        &self,
        path: &Path,
        language_id: &str,
        text: &str,
        line: u32,
        character: u32,
    ) -> Result<Value> {
        self.sync_document(path, language_id, text).await?;
        self.request(
            "textDocument/implementation",
            position_params(path, line, character),
        )
        .await
    }

    pub async fn type_hierarchy(
        &self,
        path: &Path,
        language_id: &str,
        text: &str,
        line: u32,
        character: u32,
        direction: &str,
    ) -> Result<Value> {
        self.sync_document(path, language_id, text).await?;
        let prepared = self
            .request(
                "textDocument/prepareTypeHierarchy",
                position_params(path, line, character),
            )
            .await?;
        let Some(items) = prepared.as_array() else {
            return Ok(json!([]));
        };
        let Some(first) = items.first() else {
            return Ok(json!([]));
        };
        let method = type_hierarchy_method(direction)?;
        let params = json!({ "item": first });
        self.request(method, params).await
    }

    async fn wait_for_push(
        &self,
        path: &Path,
        target_version: i64,
        target_hash: u64,
        deadline: tokio::time::Instant,
        mut rx: watch::Receiver<u64>,
    ) -> Option<Vec<Value>> {
        loop {
            if let Some(diags) = self
                .compatible_diagnostics(path, target_version, target_hash)
                .await
            {
                return Some(diags);
            }
            let remaining = deadline.checked_duration_since(tokio::time::Instant::now())?;
            match tokio::time::timeout(remaining, rx.changed()).await {
                Ok(Ok(())) => continue,
                _ => {
                    return self
                        .compatible_diagnostics(path, target_version, target_hash)
                        .await;
                }
            }
        }
    }

    pub async fn diagnostics(
        &self,
        path: &Path,
        language_id: &str,
        text: &str,
    ) -> Result<Vec<Value>> {
        let target_hash = content_hash(text);
        let (_, target_version) = self.sync_document_state(path, language_id, text).await?;
        let pull = !self.capabilities.is_null()
            && self
                .capabilities
                .get("diagnosticProvider")
                .is_some_and(|v| !v.is_null());
        let deadline = tokio::time::Instant::now() + DIAG_WAIT_TIMEOUT;
        let mut rx = self.diag_tx.subscribe();
        if let Some(diags) = self
            .compatible_diagnostics(path, target_version, target_hash)
            .await
        {
            return Ok(diags);
        }
        if pull {
            // Bazı sunucular (ör. rust-analyzer) hem pull hem push kullanır ve
            // pull yanıtı boş dönebilirken gerçek tanılamayı
            // publishDiagnostics ile gönderir. Pull yanıtını push bildirimiyle
            // yarıştır; boş pull gelirse push için süre dolana kadar bekle.
            let req = self.request("textDocument/diagnostic", text_document_params(path));
            tokio::pin!(req);
            let pull_outcome = loop {
                if let Some(diags) = self
                    .compatible_diagnostics(path, target_version, target_hash)
                    .await
                {
                    return Ok(diags);
                }
                if tokio::time::Instant::now() >= deadline {
                    break None;
                }
                tokio::select! {
                    res = &mut req => break Some(res),
                    changed = rx.changed() => {
                        if changed.is_err() {
                            return Ok(Vec::new());
                        }
                    }
                    _ = tokio::time::sleep_until(deadline) => break None,
                }
            };
            match pull_outcome {
                Some(Ok(report)) => {
                    let items = report
                        .get("items")
                        .cloned()
                        .or_else(|| report.get("full").and_then(|f| f.get("items")).cloned())
                        .unwrap_or_else(|| Value::Array(Vec::new()));
                    let items = items.as_array().cloned().unwrap_or_default();
                    if !items.is_empty() {
                        return Ok(items);
                    }
                    return Ok(self
                        .wait_for_push(path, target_version, target_hash, deadline, rx)
                        .await
                        .unwrap_or(items));
                }
                Some(Err(e)) => {
                    if let Some(diags) = self
                        .wait_for_push(path, target_version, target_hash, deadline, rx)
                        .await
                    {
                        return Ok(diags);
                    }
                    return Err(e.context(format!(
                        "failed to get diagnostics from language server '{}'",
                        self.key
                    )));
                }
                None => {
                    if let Some(diags) = self
                        .wait_for_push(path, target_version, target_hash, deadline, rx)
                        .await
                    {
                        return Ok(diags);
                    }
                    bail!(
                        "timed out waiting for diagnostics from language server '{}'",
                        self.key
                    );
                }
            }
        }
        // Push tabanlı sunucunun doğru sürüme ait publishDiagnostics
        // bildirimini en fazla 2 saniye bekle.
        Ok(self
            .wait_for_push(path, target_version, target_hash, deadline, rx)
            .await
            .unwrap_or_default())
    }

    fn diag_entry_for(&self, path: &Path) -> Option<DiagnosticEntry> {
        let map = self.diags.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get(path) {
            return Some(entry.clone());
        }
        if let Ok(canon) = std::fs::canonicalize(path)
            && let Some(entry) = map.get(&canon)
        {
            return Some(entry.clone());
        }
        None
    }

    async fn compatible_diagnostics(
        &self,
        path: &Path,
        target_version: i64,
        target_hash: u64,
    ) -> Option<Vec<Value>> {
        let entry = self.diag_entry_for(path)?;
        if !diag_is_compatible(
            entry.version,
            entry.doc_version,
            entry.doc_hash,
            target_version,
            target_hash,
        ) {
            return None;
        }
        Some(entry.diagnostics)
    }

    pub fn cached_diagnostics(&self, path: &Path) -> Vec<Value> {
        self.diag_entry_for(path)
            .map(|e| e.diagnostics)
            .unwrap_or_default()
    }

    pub async fn shutdown(&self) {
        let _ = tokio::time::timeout(
            Duration::from_secs(5),
            self.request("shutdown", Value::Null),
        )
        .await;
        let _ = self.notify("exit", Value::Null).await;
        self.closed.store(true, Ordering::Relaxed);
        {
            let mut pending = self.pending.lock().await;
            for (_, tx) in pending.drain() {
                let _ = tx.send(Err(anyhow!("language server client shut down")));
            }
        }
        let mut guard = self.child.lock().await;
        if let Some(child) = guard.as_mut() {
            let timed_out = tokio::time::timeout(Duration::from_secs(2), child.wait())
                .await
                .is_err();
            if timed_out {
                kill_process_group(child.id());
                let _ = child.kill().await;
            }
        }
        self.pid.store(0, Ordering::Relaxed);
        *guard = None;
    }
}

fn type_hierarchy_method(direction: &str) -> Result<&'static str> {
    match direction {
        "subtypes" => Ok("typeHierarchy/subtypes"),
        "supertypes" => Ok("typeHierarchy/supertypes"),
        other => bail!("invalid type hierarchy direction: '{other}'"),
    }
}

fn config_matches(configured: &str, base_key: &str) -> bool {
    normalize_server_ids(&[configured.to_string()])
        .iter()
        .any(|n| n == base_key || (base_key == "python" && n.starts_with("python")))
}

pub struct LspManager {
    root: PathBuf,
    configured: Vec<String>,
    clients: Mutex<HashMap<String, Arc<LspClient>>>,
    locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

impl LspManager {
    pub fn new(root: PathBuf, configured_servers: Vec<String>) -> Self {
        LspManager {
            root,
            configured: configured_servers,
            clients: Mutex::new(HashMap::new()),
            locks: Mutex::new(HashMap::new()),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub async fn client_for_path(&self, path: &Path) -> Result<Arc<LspClient>> {
        let Some(lang) = language_id_for_path(path) else {
            bail!(
                "no language server available for file type: {}",
                path.display()
            );
        };
        let base_key = server_key_for_language(lang);
        if base_key.is_empty() {
            bail!("no language server available for language '{lang}'");
        }
        let key: String = if self.configured.is_empty() {
            base_key.to_string()
        } else {
            match self.configured.iter().find(|c| config_matches(c, base_key)) {
                Some(c) => c.clone(),
                None => bail!(
                    "No language server is configured for language '{lang}' ({}); configured servers: {:?}",
                    path.display(),
                    self.configured
                ),
            }
        };
        self.client_for_spawned_key(&key).await
    }

    async fn client_for_spawned_key(&self, key: &str) -> Result<Arc<LspClient>> {
        {
            let clients = self.clients.lock().await;
            if let Some(c) = clients.get(key)
                && !c.is_closed()
            {
                return Ok(c.clone());
            }
        }
        // Spawn sırasında manager kilidi tutulmaz; anahtar başına ayrı kilit
        // eşzamanlı çağrılarda tek süreç başlatılmasını garanti eder.
        let lock = self
            .locks
            .lock()
            .await
            .entry(key.to_string())
            .or_default()
            .clone();
        let _guard = lock.lock().await;
        {
            let mut clients = self.clients.lock().await;
            if let Some(c) = clients.get(key) {
                if !c.is_closed() {
                    return Ok(c.clone());
                }
                // Ölmüş dil sunucusunu at; bir sonraki istekte yeniden başlatılır.
                clients.remove(key);
            }
        }
        let server = resolve_server(key)?;
        let client = LspClient::spawn(&self.root, &server).await?;
        self.clients
            .lock()
            .await
            .insert(key.to_string(), client.clone());
        Ok(client)
    }

    /// Arka plan ısıtma: proje türüne uygun dil sunucusunu (ör. rust-analyzer)
    /// MCP yanıtlarını bekletmeden başlatır. Hatalar sessizce yok sayılır;
    /// gerçek istekler yine anlaşılır hata verecektir. Sunucu çalışıyorsa true.
    pub async fn warm_key(&self, base_key: &str) -> bool {
        let key = if self.configured.is_empty() {
            base_key.to_string()
        } else {
            match self.configured.iter().find(|c| config_matches(c, base_key)) {
                Some(c) => c.clone(),
                None => return false,
            }
        };
        self.client_for_spawned_key(&key).await.is_ok()
    }

    /// Belirli anahtar için kayıtlı client'ı döndürür (test/yardımcı amaçlı).
    pub async fn client_for_key(&self, key: &str) -> Option<Arc<LspClient>> {
        self.clients.lock().await.get(key).cloned()
    }

    pub async fn shutdown_all(&self) {
        let clients: Vec<Arc<LspClient>> = {
            let mut clients = self.clients.lock().await;
            clients.drain().map(|(_, c)| c).collect()
        };
        for c in clients {
            c.shutdown().await;
        }
    }

    /// Uzun süredir istek almamış dil sunucularını kapatıp belleklerini
    /// boşaltır. Devam eden isteği olan istemcilere dokunmaz.
    pub async fn shutdown_idle(&self, idle: Duration) -> bool {
        let idle_ms = idle.as_millis().min(u128::from(u64::MAX)) as u64;
        let to_close: Vec<Arc<LspClient>> = {
            let mut clients = self.clients.lock().await;
            if clients.is_empty() {
                return false;
            }
            let now = now_ms();
            let keys: Vec<String> = clients
                .iter()
                .filter(|(_, c)| {
                    !c.has_in_flight() && now.saturating_sub(c.last_used_ms()) >= idle_ms
                })
                .map(|(k, _)| k.clone())
                .collect();
            keys.into_iter()
                .filter_map(|k| clients.remove(&k))
                .collect()
        };
        if to_close.is_empty() {
            return false;
        }
        for c in to_close {
            c.shutdown().await;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn type_hierarchy_uses_standard_methods_and_item_param() {
        assert_eq!(
            type_hierarchy_method("subtypes").unwrap(),
            "typeHierarchy/subtypes"
        );
        assert_eq!(
            type_hierarchy_method("supertypes").unwrap(),
            "typeHierarchy/supertypes"
        );
        assert!(type_hierarchy_method("bogus").is_err());
        // Parametre yalnızca item içermeli, direction olmamalı.
        let first = json!({"name": "A", "kind": 5, "uri": "file:///a.ts"});
        let params = json!({ "item": first });
        assert!(params.get("item").is_some());
        assert!(params.get("direction").is_none());
    }

    #[test]
    fn server_requests_known_and_unknown() {
        let root = Path::new("/tmp/proj");
        let config = server_request_response(
            &json!(1),
            "workspace/configuration",
            Some(&json!({"items": [{}, {}]})),
            root,
            "proj",
        );
        assert_eq!(config["result"], json!([null, null]));
        assert!(config.get("error").is_none());

        for method in [
            "window/workDoneProgress/create",
            "client/registerCapability",
            "client/unregisterCapability",
        ] {
            let resp = server_request_response(&json!(2), method, None, root, "proj");
            assert_eq!(resp["result"], Value::Null);
            assert!(resp.get("error").is_none());
        }

        let folders =
            server_request_response(&json!(3), "workspace/workspaceFolders", None, root, "proj");
        assert_eq!(folders["result"][0]["name"], "proj");

        let apply = server_request_response(&json!(4), "workspace/applyEdit", None, root, "proj");
        assert_eq!(apply["result"], json!({"applied": false}));

        let unknown = server_request_response(&json!(5), "custom/unknown", None, root, "proj");
        assert_eq!(unknown["jsonrpc"], "2.0");
        assert_eq!(unknown["id"], 5);
        assert_eq!(unknown["error"]["code"], -32601);
        assert_eq!(
            unknown["error"]["message"],
            "Method not found: custom/unknown"
        );
        assert!(unknown.get("result").is_none());
    }

    #[test]
    fn config_matches_normalizes_server_aliases() {
        assert!(config_matches("rust_analyzer", "rust"));
        assert!(config_matches("vtsls", "typescript"));
        assert!(config_matches("basedpyright", "python"));
        assert!(config_matches("rust", "rust"));
        assert!(!config_matches("clangd", "rust"));
        assert!(!config_matches("vtsls", "python"));
    }

    #[test]
    fn rust_analyzer_candidates_must_run() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir()
                .join(format!("serena-ra-probe-{}-{nanos}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let good = dir.join("good-ra");
            let bad = dir.join("bad-ra");
            std::fs::write(&good, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::write(&bad, "#!/bin/sh\nexit 1\n").unwrap();
            for p in [&good, &bad] {
                std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            assert!(rust_analyzer_works(&good));
            assert!(!rust_analyzer_works(&bad));
            assert!(!rust_analyzer_works(&dir.join("missing")));
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn retryable_lsp_error_detection() {
        assert!(is_retryable_lsp_error(&anyhow!(
            "LSP error -32801: content modified"
        )));
        assert!(is_retryable_lsp_error(&anyhow!(
            "LSP error -32802: server cancelled"
        )));
        assert!(!is_retryable_lsp_error(&anyhow!(
            "LSP error -32601: method not found"
        )));
    }

    fn test_root(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("serena-lsp-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    fn test_client_with_pid(stdin: ChildStdin, pid: u32) -> LspClient {
        LspClient {
            key: "test".into(),
            capabilities: Value::Null,
            next_id: AtomicI64::new(0),
            closed: Arc::new(AtomicBool::new(false)),
            pending: Arc::new(Mutex::new(HashMap::new())),
            stdin: Arc::new(Mutex::new(stdin)),
            sync_lock: Mutex::new(()),
            docs: Arc::new(Mutex::new(HashMap::new())),
            diags: Arc::new(std::sync::Mutex::new(HashMap::new())),
            diag_tx: watch::channel(0u64).0,
            ready_tx: watch::channel(true).0,
            child: Mutex::new(None),
            pid: AtomicU32::new(pid),
            last_used_ms: AtomicU64::new(now_ms()),
            in_flight: AtomicUsize::new(0),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn drop_kills_process_group_and_respects_zero_pid() {
        for zero_pid in [false, true] {
            let mut cmd = tokio::process::Command::new("sleep");
            cmd.arg("30")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            cmd.process_group(0);
            let mut child = cmd.spawn().unwrap();
            let pid = child.id().unwrap();
            let stdin = child.stdin.take().unwrap();
            let client = test_client_with_pid(stdin, if zero_pid { 0 } else { pid });
            drop(client);
            if zero_pid {
                tokio::time::sleep(Duration::from_millis(100)).await;
                assert!(
                    child.try_wait().unwrap().is_none(),
                    "pid=0 iken Drop süreci öldürmemeli"
                );
                let _ = child.kill().await;
            } else {
                let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
                    .await
                    .unwrap()
                    .unwrap();
                assert!(!status.success(), "Drop süreç grubunu öldürmeli");
            }
        }
    }

    #[tokio::test]
    async fn versionless_diagnostics_wait_for_did_change_state_update() {
        let Some(python) = which("python3") else {
            return;
        };
        let root = test_root("race");
        let file = root.join("a.txt");
        std::fs::write(&file, "one").unwrap();
        let script = r#"
import json, sys

def read_msg():
    length = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        if line in (b"\r\n", b"\n"):
            break
        if line.lower().startswith(b"content-length:"):
            length = int(line.split(b":", 1)[1].strip())
    body = sys.stdin.buffer.read(length)
    return json.loads(body)

def write_msg(obj):
    body = json.dumps(obj).encode()
    sys.stdout.buffer.write(b"Content-Length: %d\r\n\r\n" % len(body) + body)
    sys.stdout.buffer.flush()

while True:
    m = read_msg()
    if m is None:
        break
    method = m.get("method")
    if method == "initialize":
        write_msg({"jsonrpc": "2.0", "id": m["id"], "result": {"capabilities": {}}})
    elif method == "textDocument/didOpen":
        uri = m["params"]["textDocument"]["uri"]
        write_msg({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
                   "params": {"uri": uri, "diagnostics": [{"message": "open"}]}})
    elif method == "textDocument/didChange":
        uri = m["params"]["textDocument"]["uri"]
        ver = m["params"]["textDocument"]["version"]
        write_msg({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
                   "params": {"uri": uri, "diagnostics": [{"message": "v%d" % ver}]}})
    elif method == "shutdown":
        write_msg({"jsonrpc": "2.0", "id": m["id"], "result": None})
    elif method == "exit":
        break
"#;
        let server = ServerConfig {
            key: "fake".into(),
            binary: python.to_string_lossy().into_owned(),
            args: vec!["-u".into(), "-c".into(), script.to_string()],
            language_id: "plaintext".into(),
        };
        let client = LspClient::spawn(&root, &server).await.unwrap();
        let diags = client.diagnostics(&file, "plaintext", "one").await.unwrap();
        assert_eq!(diags[0]["message"], "open");
        for (i, text) in ["two", "three", "four", "five", "six"].iter().enumerate() {
            let diags = client.diagnostics(&file, "plaintext", text).await.unwrap();
            assert_eq!(diags.len(), 1, "adım {i}: {diags:?}");
            assert_eq!(diags[0]["message"], format!("v{}", i + 2));
            let entry = client.diag_entry_for(&file).unwrap();
            assert_eq!(entry.version, None);
            assert_eq!(entry.doc_version, Some((i + 2) as i64));
            assert_eq!(entry.doc_hash, Some(content_hash(text)));
        }
        client.shutdown().await;
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn diagnostics_compatibility_checks_version_or_snapshot() {
        // Sunucu version gönderiyorsa hedef sürüm veya sonrası kabul edilir.
        assert!(diag_is_compatible(Some(2), Some(9), Some(9), 2, 7));
        assert!(!diag_is_compatible(Some(1), Some(2), Some(7), 2, 7));
        assert!(diag_is_compatible(Some(3), Some(9), Some(9), 2, 7));

        // Version yoksa bildirim anındaki doküman anlık görüntüsü hedefle eşleşmeli.
        assert!(diag_is_compatible(None, Some(2), Some(7), 2, 7));
        assert!(!diag_is_compatible(None, Some(1), Some(7), 2, 7)); // didChange sırasında gelen eski bildirim
        assert!(!diag_is_compatible(None, Some(2), Some(8), 2, 7));
        assert!(!diag_is_compatible(None, None, None, 2, 7));
    }
}

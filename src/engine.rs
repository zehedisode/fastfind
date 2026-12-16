use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::{Mutex, RwLock, Semaphore};
use tokio::task::JoinSet;

#[cfg(unix)]
unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

fn kill_process_group(pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        unsafe {
            let _ = kill(-(pid as i32), 9);
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
}

use crate::edits::{
    self, apply_workspace_edit, byte_to_position, byte_to_position_with_starts, position_to_byte,
    range_to_bytes, replace_text, try_apply_byte_edits,
};
use crate::fsutil::{self, SearchOpts, WalkOpts};
use crate::lsp::{self, LspManager};
use crate::project::Project;
use crate::symbols::{self, FoundSymbol, LspRange, SymbolNode};

#[path = "refs.rs"]
mod refs;

const ALL_SERVERS: &[&str] = &["rust", "typescript", "python", "go", "cpp", "ruby", "bash"];
const DEFAULT_MAX_ANSWER_CHARS: usize = 150_000;
const SYMBOL_CACHE_VERSION: u64 = 1;
const MAX_SYMBOL_CACHE_BYTES: u64 = 32 * 1024 * 1024;

/// Geçici serde_json/önbellek ayrıştırmalarından kalan boş yığın
/// sayfalarını işletim sistemine geri verir (glibc); RSS'in şişkin
/// kalmasını önler.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn trim_heap() {
    unsafe extern "C" {
        fn malloc_trim(pad: usize) -> i32;
    }
    // SAFETY: malloc_trim(0) yalnızca serbest kalan yığın sayfalarını iade eder.
    unsafe {
        let _ = malloc_trim(0);
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn trim_heap() {}
const SHELL_OUTPUT_BYTE_LIMIT: usize = 1024 * 1024;
const SHELL_TIMEOUT: Duration = Duration::from_secs(240);

struct CacheEntry {
    mtime_ns: u128,
    size: u64,
    symbols: Arc<Vec<SymbolNode>>,
}

struct LineCacheEntry {
    mtime_ns: u128,
    size: u64,
    lines: Arc<Vec<String>>,
}

struct LspSyncState {
    pid: u32,
    ptr: usize,
    files: HashMap<PathBuf, (u128, u64)>,
    dir_stamps: refs::DirStamps,
    ignore_stamps: refs::IgnoreStamps,
}

fn add_symbol_counts(nodes: &[SymbolNode], counts: &mut HashMap<(String, u32), u32>, delta: i32) {
    for node in nodes {
        let key = (node.name.clone(), node.kind);
        if delta > 0 {
            *counts.entry(key).or_insert(0) += delta as u32;
        } else if let Some(c) = counts.get_mut(&key) {
            let sub = (-delta) as u32;
            if *c > sub {
                *c -= sub;
            } else {
                counts.remove(&key);
            }
        }
        if !node.children.is_empty() {
            add_symbol_counts(&node.children, counts, delta);
        }
    }
}

fn build_symbol_counts(cache: &HashMap<PathBuf, CacheEntry>) -> HashMap<(String, u32), u32> {
    let mut counts = HashMap::new();
    for entry in cache.values() {
        add_symbol_counts(&entry.symbols, &mut counts, 1);
    }
    counts
}

/// Dosya listesi onbellegi: rel dizin anahtari ("" = tum proje) ->
/// uzanti imzasi + dosyalar + dizin damgalari + ignore dosyasi
/// damgalari (.gitignore icerik duzenlemesi dizin mtime'ini degistirmez).
/// Dosya-listesi onbelleginde tutulacak en fazla anahtar sayisi. Her
/// girdi tam bir dosya listesi + damgalar tutar; sinirsiz buyume
/// uzun omurlu daemon'da bellek sizar (line_cache ile ayni desen:
/// sinir asilinca tumu bosaltilir, sicak yolda yeniden dolar).
const MAX_FILE_LIST_CACHE_ENTRIES: usize = 32;

fn cache_insert_bounded<K: Eq + std::hash::Hash, V>(cache: &mut HashMap<K, V>, key: K, value: V) {
    if cache.len() >= MAX_FILE_LIST_CACHE_ENTRIES && !cache.contains_key(&key) {
        cache.clear();
    }
    cache.insert(key, value);
}

struct SymbolFilesCache {
    extensions: Vec<String>,
    files: Vec<PathBuf>,
    dir_stamps: Vec<(PathBuf, (u128, u64))>,
    ignore_stamps: refs::IgnoreStamps,
}

/// find_file onbellegi: (rel dizin, skip_ignored) anahtari -> tum
/// dosyalar (uzanti filtresiz) + dizin/ignore damgalari. Maske
/// filtresi sicak yolda bellek uzerinde uygulanir; yeni dosya ekleme
/// dizin mtime'ini degistirdiginden, .gitignore duzenlemesi de ignore
/// damgasiyla yakalanir (symbol_files_cache ile ayni dogrulama).
struct FindFilesCache {
    ignored: Vec<String>,
    files: Vec<PathBuf>,
    dir_stamps: Vec<(PathBuf, (u128, u64))>,
    ignore_stamps: refs::IgnoreStamps,
}

/// list_dir onbellegi: (rel dizin, recursive, skip_ignored) anahtari ->
/// fsutil::list_dir ciktisi + tum alt dizin damgalari (gizli dizinler dahil,
/// skip=false dogrulugu icin) + skip=true ise ignore damgalari.
struct ListDirCache {
    ignored: Vec<String>,
    entries: Vec<(String, bool)>,
    dir_stamps: Vec<(PathBuf, (u128, u64))>,
    ignore_stamps: refs::IgnoreStamps,
}

pub struct ProjectState {
    pub project: Project,
    lsp: Arc<LspManager>,
    cache: Mutex<HashMap<PathBuf, CacheEntry>>,
    symbol_counts: Mutex<HashMap<(String, u32), u32>>,
    line_cache: Mutex<HashMap<PathBuf, LineCacheEntry>>,
    in_flight: Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>,
    refs_index: Mutex<Option<refs::RefIndex>>,
    symbol_files_cache: std::sync::Mutex<HashMap<String, SymbolFilesCache>>,
    find_files_cache: std::sync::Mutex<HashMap<(String, bool), FindFilesCache>>,
    list_dir_cache: std::sync::Mutex<HashMap<(String, bool, bool), ListDirCache>>,
    lsp_synced: Mutex<Option<LspSyncState>>,
    dirty: AtomicBool,
}

fn file_stamp(path: &Path) -> (u128, u64) {
    match fs::metadata(path) {
        Ok(md) => {
            let mtime = md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            (mtime, md.len())
        }
        Err(_) => (0, 0),
    }
}

fn cache_base_dir() -> Option<PathBuf> {
    if let Some(d) =
        std::env::var_os("FASTFIND_CACHE_DIR").or_else(|| std::env::var_os("GLYPH_CACHE_DIR"))
        && !d.is_empty()
    {
        return Some(PathBuf::from(d));
    }
    if let Some(d) = std::env::var_os("XDG_CACHE_HOME")
        && !d.is_empty()
    {
        return Some(PathBuf::from(d).join("fastfind"));
    }
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(|h| PathBuf::from(h).join(".cache/fastfind"))
}

#[cfg(unix)]
fn current_uid() -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    fs::metadata("/proc/self").ok().map(|m| m.uid())
}

#[cfg(unix)]
fn check_or_create_cache_dir(base: &Path, create: bool) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    let uid = current_uid().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "cannot determine current user",
        )
    })?;
    match fs::symlink_metadata(base) {
        Ok(md) => {
            if md.file_type().is_symlink() || !md.is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "cache directory is not a real directory",
                ));
            }
            if md.uid() != uid {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "cache directory is owned by another user",
                ));
            }
            if md.mode() & 0o777 != 0o700 {
                fs::set_permissions(base, fs::Permissions::from_mode(0o700))?;
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if !create {
                return Err(e);
            }
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(base)?;
            let md = fs::symlink_metadata(base)?;
            if md.file_type().is_symlink() || !md.is_dir() || md.uid() != uid {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "cache directory is not secure",
                ));
            }
            Ok(())
        }
        Err(e) => Err(e),
    }
}

#[cfg(not(unix))]
fn check_or_create_cache_dir(base: &Path, create: bool) -> std::io::Result<()> {
    match fs::symlink_metadata(base) {
        Ok(md) if md.file_type().is_symlink() || !md.is_dir() => Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "cache directory is not a real directory",
        )),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && create => fs::create_dir_all(base),
        Err(e) => Err(e),
    }
}

fn cache_file_path(root: &Path) -> Option<PathBuf> {
    let base = cache_base_dir()?;
    let canonical = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut hasher = DefaultHasher::new();
    canonical.to_string_lossy().hash(&mut hasher);
    Some(base.join(format!("symbols-{:016x}.json", hasher.finish())))
}

fn range_to_json(r: LspRange) -> Value {
    json!({
        "start": {"line": r.start_line, "character": r.start_char},
        "end": {"line": r.end_line, "character": r.end_char}
    })
}

fn symbol_node_to_json(n: &SymbolNode) -> Value {
    json!({
        "name": n.name,
        "kind": n.kind,
        "range": range_to_json(n.range),
        "selectionRange": range_to_json(n.selection),
        "detail": n.detail,
        "children": n.children.iter().map(symbol_node_to_json).collect::<Vec<_>>()
    })
}

fn load_persisted_symbols(root: &Path) -> HashMap<PathBuf, CacheEntry> {
    let mut out = HashMap::new();
    let Some(path) = cache_file_path(root) else {
        return out;
    };
    let Some(base) = path.parent() else {
        return out;
    };
    if check_or_create_cache_dir(base, false).is_err() {
        return out;
    }
    let Ok(md) = fs::symlink_metadata(&path) else {
        return out;
    };
    if md.file_type().is_symlink() || !md.is_file() || md.len() > MAX_SYMBOL_CACHE_BYTES {
        return out;
    }
    let Ok(data) = fs::read_to_string(&path) else {
        return out;
    };
    let Ok(doc) = serde_json::from_str::<Value>(&data) else {
        return out;
    };
    if doc.get("version").and_then(|v| v.as_u64()) != Some(SYMBOL_CACHE_VERSION)
        || doc.get("app_version").and_then(|v| v.as_str()) != Some(env!("CARGO_PKG_VERSION"))
    {
        return out;
    }
    let Ok(canon_root) = fs::canonicalize(root) else {
        return out;
    };
    let root_str = canon_root.to_string_lossy();
    if doc.get("project_root").and_then(|v| v.as_str()) != Some(root_str.as_ref()) {
        return out;
    }
    let Some(entries) = doc.get("entries").and_then(|v| v.as_object()) else {
        return out;
    };
    for (rel, entry) in entries {
        let rel_path = Path::new(rel);
        let comps = rel_path.components().collect::<Vec<_>>();
        if comps.is_empty()
            || !comps
                .iter()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
        {
            continue;
        }
        let candidate = canon_root.join(rel_path);
        let Ok(canon) = fs::canonicalize(&candidate) else {
            continue;
        };
        if !canon.starts_with(&canon_root) || !canon.is_file() {
            continue;
        }
        let Some(symbols_val) = entry.get("symbols").and_then(|v| v.as_array()) else {
            continue;
        };
        let mtime_ns = entry
            .get("mtime_ns")
            .and_then(|v| {
                v.as_str()
                    .and_then(|s| s.parse::<u128>().ok())
                    .or_else(|| v.as_u64().map(|n| n as u128))
            })
            .unwrap_or(0);
        let Some(size) = entry.get("size").and_then(|v| v.as_u64()) else {
            continue;
        };
        let nodes = symbols::parse_document_symbols(&Value::Array(symbols_val.clone()));
        out.insert(
            canon,
            CacheEntry {
                mtime_ns,
                size,
                symbols: Arc::new(nodes),
            },
        );
    }
    out
}

fn write_persisted_symbols(root: &Path, entries: &HashMap<PathBuf, CacheEntry>) -> Result<()> {
    let Some(path) = cache_file_path(root) else {
        return Ok(());
    };
    let canon_root = fs::canonicalize(root)?;
    let mut map = Map::new();
    for (abs, entry) in entries {
        let Ok(canon) = fs::canonicalize(abs) else {
            continue;
        };
        if !canon.starts_with(&canon_root) || !canon.is_file() {
            continue;
        }
        let Ok(rel) = canon.strip_prefix(&canon_root) else {
            continue;
        };
        let rel = rel.to_string_lossy().replace('\\', "/");
        if rel.is_empty() {
            continue;
        }
        let nodes: Vec<Value> = entry.symbols.iter().map(symbol_node_to_json).collect();
        map.insert(
            rel,
            json!({
                "mtime_ns": entry.mtime_ns.to_string(),
                "size": entry.size,
                "symbols": nodes
            }),
        );
    }
    let doc = json!({
        "version": SYMBOL_CACHE_VERSION,
        "app_version": env!("CARGO_PKG_VERSION"),
        "project_root": canon_root.to_string_lossy(),
        "entries": Value::Object(map)
    });
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    check_or_create_cache_dir(parent, true)?;
    if let Ok(md) = fs::symlink_metadata(&path)
        && md.file_type().is_symlink()
    {
        bail!("refusing to write symbol cache over a symlink");
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = parent.join(format!(".tmp-{}-{nanos}.json", std::process::id()));
    let bytes = serde_json::to_vec(&doc)?;
    if bytes.len() as u64 > MAX_SYMBOL_CACHE_BYTES {
        return Ok(());
    }
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let write_ok = match opts.open(&tmp) {
        Ok(mut f) => {
            use std::io::Write;
            f.write_all(&bytes).is_ok()
        }
        Err(_) => false,
    };
    if !write_ok {
        let _ = fs::remove_file(&tmp);
        bail!("failed to write symbol cache temp file");
    }
    if fs::rename(&tmp, &path).is_err() {
        let _ = fs::remove_file(&tmp);
        bail!("failed to replace symbol cache file");
    }
    if let Ok(md) = fs::symlink_metadata(&path)
        && md.file_type().is_symlink()
    {
        let _ = fs::remove_file(&path);
        bail!("symbol cache path became a symlink");
    }
    Ok(())
}

impl ProjectState {
    fn new(project: Project, lsp: Arc<LspManager>) -> Self {
        let cache = load_persisted_symbols(&project.root);
        let symbol_counts = build_symbol_counts(&cache);
        ProjectState {
            project,
            lsp,
            cache: Mutex::new(cache),
            symbol_counts: Mutex::new(symbol_counts),
            line_cache: Mutex::new(HashMap::new()),
            in_flight: Mutex::new(HashMap::new()),
            refs_index: Mutex::new(None),
            symbol_files_cache: std::sync::Mutex::new(HashMap::new()),
            find_files_cache: std::sync::Mutex::new(HashMap::new()),
            list_dir_cache: std::sync::Mutex::new(HashMap::new()),
            lsp_synced: Mutex::new(None),
            dirty: AtomicBool::new(false),
        }
    }

    async fn cache_lookup(&self, abs: &Path) -> Option<Arc<Vec<SymbolNode>>> {
        let (mtime_ns, size) = file_stamp(abs);
        let cache = self.cache.lock().await;
        let entry = cache.get(abs)?;
        (entry.mtime_ns == mtime_ns && entry.size == size).then(|| entry.symbols.clone())
    }

    /// Yalnızca sembol önbelleğinden okur; LSP başlatmaz.
    async fn cached_symbols(&self, abs: &Path, allow_stale: bool) -> Option<Arc<Vec<SymbolNode>>> {
        if allow_stale {
            let cache = self.cache.lock().await;
            return cache.get(abs).map(|entry| entry.symbols.clone());
        }
        let (mtime_ns, size) = file_stamp(abs);
        let cache = self.cache.lock().await;
        let entry = cache.get(abs)?;
        (entry.mtime_ns == mtime_ns && entry.size == size).then(|| entry.symbols.clone())
    }

    async fn display_lines_file(&self, abs: &Path) -> Arc<Vec<String>> {
        let (mtime_ns, size) = file_stamp(abs);
        {
            let cache = self.line_cache.lock().await;
            if let Some(entry) = cache.get(abs)
                && entry.mtime_ns == mtime_ns
                && entry.size == size
            {
                return entry.lines.clone();
            }
        }
        let text = fs::read_to_string(abs).unwrap_or_default();
        let lines = Arc::new(edits::split_display_lines(&text));
        let mut cache = self.line_cache.lock().await;
        if cache.len() > 512 {
            cache.clear();
        }
        cache.insert(
            abs.to_path_buf(),
            LineCacheEntry {
                mtime_ns,
                size,
                lines: lines.clone(),
            },
        );
        lines
    }

    async fn cache_insert(
        &self,
        abs: &Path,
        mtime_ns: u128,
        size: u64,
        symbols: Arc<Vec<SymbolNode>>,
    ) {
        let mut cache = self.cache.lock().await;
        let old = cache.insert(
            abs.to_path_buf(),
            CacheEntry {
                mtime_ns,
                size,
                symbols: symbols.clone(),
            },
        );
        let mut counts = self.symbol_counts.lock().await;
        if let Some(old) = old {
            add_symbol_counts(&old.symbols, &mut counts, -1);
        }
        add_symbol_counts(&symbols, &mut counts, 1);
        self.dirty.store(true, Ordering::Release);
    }

    async fn persist_if_dirty(&self) {
        if !self.dirty.load(Ordering::Acquire) {
            return;
        }
        let snapshot = {
            let cache = self.cache.lock().await;
            if !self.dirty.swap(false, Ordering::AcqRel) {
                return;
            }
            cache
                .iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        CacheEntry {
                            mtime_ns: v.mtime_ns,
                            size: v.size,
                            symbols: v.symbols.clone(),
                        },
                    )
                })
                .collect::<HashMap<_, _>>()
        };
        if write_persisted_symbols(&self.project.root, &snapshot).is_err() {
            self.dirty.store(true, Ordering::Release);
        }
        trim_heap();
    }

    async fn release_in_flight(&self, abs: &Path, gate: &Arc<Mutex<()>>) {
        let mut map = self.in_flight.lock().await;
        if let Some(existing) = map.get(abs) {
            // Haritadaki kilit + bu çağrının kopyası dışında bekleyen yoksa temizle.
            if Arc::ptr_eq(existing, gate) && Arc::strong_count(existing) == 2 {
                map.remove(abs);
            }
        }
    }

    async fn document_symbols_file(self: &Arc<Self>, abs: &Path) -> Result<Arc<Vec<SymbolNode>>> {
        if let Some(hit) = self.cache_lookup(abs).await {
            return Ok(hit);
        }
        let gate = {
            let mut map = self.in_flight.lock().await;
            map.entry(abs.to_path_buf())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        let gate_guard = gate.lock().await;
        let result: Result<Arc<Vec<SymbolNode>>> = async {
            if let Some(hit) = self.cache_lookup(abs).await {
                return Ok(hit);
            }
            let (mtime_ns, size) = file_stamp(abs);
            let text = fs::read_to_string(abs)
                .with_context(|| format!("Failed to read {}", abs.display()))?;
            let lang = lsp::language_id_for_path(abs)
                .ok_or_else(|| anyhow!("Unsupported file type: {}", abs.display()))?;
            let client = self.lsp.client_for_path(abs).await?;
            let raw = client
                .document_symbols(abs, lang, &text)
                .await
                .with_context(|| format!("Failed to retrieve symbols for {}", abs.display()))?;
            let nodes = Arc::new(symbols::parse_document_symbols(&raw));
            self.cache_insert(abs, mtime_ns, size, nodes.clone()).await;
            Ok(nodes)
        }
        .await;
        drop(gate_guard);
        self.release_in_flight(abs, &gate).await;
        result
    }

    async fn invalidate(&self, abs: &Path) {
        let mut cache = self.cache.lock().await;
        if let Some(old) = cache.remove(abs) {
            self.dirty.store(true, Ordering::Release);
            let mut counts = self.symbol_counts.lock().await;
            add_symbol_counts(&old.symbols, &mut counts, -1);
        }
        drop(cache);
        self.line_cache.lock().await.remove(abs);
    }

    async fn clear_cache(&self) {
        let mut cache = self.cache.lock().await;
        if !cache.is_empty() {
            cache.clear();
            self.dirty.store(true, Ordering::Release);
        }
        self.symbol_counts.lock().await.clear();
        drop(cache);
        self.in_flight.lock().await.clear();
        if let Some(index) = self.refs_index.lock().await.as_mut() {
            *index = refs::RefIndex::new();
        }
        *self.lsp_synced.lock().await = None;
        if let Ok(mut c) = self.symbol_files_cache.lock() {
            c.clear();
        }
        if let Ok(mut c) = self.find_files_cache.lock() {
            c.clear();
        }
        if let Ok(mut c) = self.list_dir_cache.lock() {
            c.clear();
        }
        self.line_cache.lock().await.clear();
    }
}

pub struct Engine {
    state: Mutex<Arc<ProjectState>>,
    mutation_lock: RwLock<()>,
    cwd: PathBuf,
    pub session_id: String,
    shared: bool,
}

#[derive(Clone, Debug)]
struct SymbolTarget {
    name: String,
    name_path: String,
    kind: u32,
    range: LspRange,
    selection: LspRange,
}

fn family(key: &str) -> &str {
    if key.starts_with("python") {
        "python"
    } else if key.starts_with("typescript") {
        "typescript"
    } else {
        key
    }
}

fn active_families(project: &Project) -> Vec<String> {
    let raw = &project.config.language_servers;
    if raw.is_empty() {
        return ALL_SERVERS.iter().map(|s| (*s).to_string()).collect();
    }
    let normalized = lsp::normalize_server_ids(raw);
    let mut out: Vec<String> = Vec::new();
    for k in normalized {
        let f = family(&k).to_string();
        if !out.contains(&f) {
            out.push(f);
        }
    }
    out
}

fn ensure_supported_language_servers(project: &Project) -> Result<()> {
    if active_families(project).is_empty() {
        let raw = project.config.language_servers.join(", ");
        bail!(
            "No supported language server configured for project '{}': configured language_servers [{}] are not supported. Supported servers: {}.",
            project.name(),
            raw,
            ALL_SERVERS.join(", ")
        );
    }
    Ok(())
}

fn extensions_for_families(fams: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for fam in fams {
        let exts: &[&str] = match fam.as_str() {
            "rust" => &["rs"],
            "typescript" => &["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs"],
            "python" => &["py", "pyi", "pyw"],
            "go" => &["go"],
            "cpp" => &[
                "c", "h", "cc", "cpp", "cxx", "hpp", "hh", "hxx", "ipp", "tpp",
            ],
            "ruby" => &["rb", "rake", "gemspec"],
            "bash" => &["sh", "bash", "zsh", "ksh"],
            _ => &[],
        };
        for e in exts {
            if !out.iter().any(|x| x == e) {
                out.push((*e).to_string());
            }
        }
    }
    out
}

fn active_language_servers_label(project: &Project) -> String {
    let raw = &project.config.language_servers;
    if raw.is_empty() {
        ALL_SERVERS
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    } else {
        raw.join(", ")
    }
}

/// Proje kökündeki belirteç dosyalarına göre arka planda ısıtılacak dil.
fn detect_primary_language(project: &Project, fams: &[String]) -> Option<&'static str> {
    let markers: &[(&str, &[&str])] = &[
        ("rust", &["Cargo.toml"]),
        ("typescript", &["tsconfig.json", "package.json"]),
        (
            "python",
            &["pyproject.toml", "requirements.txt", "setup.py"],
        ),
        ("go", &["go.mod"]),
        ("cpp", &["compile_commands.json", "CMakeLists.txt"]),
        ("ruby", &["Gemfile"]),
    ];
    for (lang, files) in markers {
        if fams.iter().any(|f| f == lang)
            && files.iter().any(|name| project.root.join(name).is_file())
        {
            return Some(lang);
        }
    }
    None
}

/// Dil sunucusunu arka planda başlat; MCP yanıtlarını bekletmez.
/// `FASTFIND_NO_WARMUP=1` ile kapatılabilir.
fn spawn_language_warmup(state: Arc<ProjectState>) {
    if crate::fsutil::env_compat("NO_WARMUP").is_some_and(|v| v == "1") {
        return;
    }
    let fams = active_families(&state.project);
    let Some(key) = detect_primary_language(&state.project, &fams) else {
        return;
    };
    tokio::spawn(async move {
        if !state.lsp.warm_key(key).await {
            return;
        }
        const MAX_PREFETCH_FILES: usize = 400;
        let Ok(files) = collect_symbol_files(&state, "") else {
            return;
        };
        if files.is_empty() || files.len() > MAX_PREFETCH_FILES {
            return;
        }
        let _ = symbols_many(state.clone(), files).await;
        state.persist_if_dirty().await;
    });
}

fn is_analyzable(state: &Arc<ProjectState>, path: &Path) -> bool {
    let Some(ext) = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
    else {
        return false;
    };
    let fams = active_families(&state.project);
    extensions_for_families(&fams).contains(&ext) && lsp::language_id_for_path(path).is_some()
}

fn max_chars(value: i64) -> usize {
    if value > 0 {
        value as usize
    } else {
        DEFAULT_MAX_ANSWER_CHARS
    }
}

fn uri_for_path(path: &Path) -> String {
    let bytes = path.as_os_str().to_string_lossy().into_owned().into_bytes();
    let mut out = String::from("file://");
    for b in bytes {
        let c = b as char;
        if c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.' | '~') {
            out.push(c);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

/// Proje kökü içinde kalan yolu canonical haliyle döndürür; dışarı kaçan
/// (symlink veya ".." içeren) yollar için None.
fn canonical_within_root(root: &Path, path: &Path) -> Option<PathBuf> {
    let canon_root = fs::canonicalize(root).ok()?;
    let canon_path = fs::canonicalize(path).ok()?;
    canon_path.starts_with(&canon_root).then_some(canon_path)
}

/// Döngü sürümü: kök kanonik yolu bir kez çözülür (None ise hiçbiri geçmez,
/// tekil sürümle aynı), her farklı ham yol bir kez canonicalize edilir ve
/// sonuç önbellekten döner (önceki yol konum başına iki canonicalize yapıyordu).
fn canonical_within_root_cached(
    canon_root: Option<&Path>,
    cache: &mut HashMap<PathBuf, Option<PathBuf>>,
    path: &Path,
) -> Option<PathBuf> {
    let canon_root = canon_root?;
    if let Some(cached) = cache.get(path) {
        return cached.clone();
    }
    let canon = fs::canonicalize(path)
        .ok()
        .filter(|p| p.starts_with(canon_root));
    cache.insert(path.to_path_buf(), canon.clone());
    canon
}

/// Dosya basina bir kez kurulan ContainingIndex onbellegiyle en icteki
/// kapsayan sembolu bul. Gecersiz agacta (index None) eski tam taramaya
/// duser; sonuc deepest_containing ile birebir aynidir.
fn containing_cached<'a>(
    cache: &'a mut HashMap<PathBuf, Option<symbols::ContainingIndex>>,
    path: &Path,
    nodes: &'a Arc<Vec<SymbolNode>>,
    line: u32,
    character: u32,
) -> Option<FoundSymbol<'a>> {
    let entry = cache
        .entry(path.to_path_buf())
        .or_insert_with(|| symbols::ContainingIndex::new(nodes.clone()));
    match entry {
        Some(index) => index.find(line, character),
        None => symbols::deepest_containing(nodes, line, character),
    }
}

/// Referans konumlarını dosyaya göre grupla (ilk görülen dosya sırası ve
/// dosya-içi satır sırası korunur). Kök bir kez, her farklı dosya bir kez
/// canonicalize edilir; tekrarlayan referanslar HashMap indeksiyle bulunur
/// (önceki yol her referansta iki canonicalize + doğrusal tarama yapıyordu).
/// Kendine ait (self_line/self_char) konum ve kök dışı / var olmayan yollar
/// atlanır.
fn group_reference_lines_by_file(
    locations: Vec<(PathBuf, LspRange)>,
    root: &Path,
    self_path: &Path,
    self_line: u32,
    self_char: u32,
) -> Vec<(String, Vec<u32>)> {
    let Ok(canon_root) = fs::canonicalize(root) else {
        return Vec::new();
    };
    let mut groups: Vec<(String, Vec<u32>)> = Vec::new();
    let mut index: HashMap<PathBuf, usize> = HashMap::new();
    let mut canon_cache: HashMap<PathBuf, Option<PathBuf>> = HashMap::new();
    for (raw_path, rng) in locations {
        let canon = match canon_cache.get(&raw_path) {
            Some(cached) => cached.clone(),
            None => {
                let c = fs::canonicalize(&raw_path)
                    .ok()
                    .filter(|p| p.starts_with(&canon_root));
                canon_cache.insert(raw_path.clone(), c.clone());
                c
            }
        };
        let Some(canon_path) = canon else {
            continue;
        };
        if canon_path == self_path && rng.start_line == self_line && rng.start_char == self_char {
            continue;
        }
        if let Some(&idx) = index.get(&canon_path) {
            groups[idx].1.push(rng.start_line);
        } else {
            let rel = fsutil::rel_string(root, &canon_path);
            index.insert(canon_path, groups.len());
            groups.push((rel, vec![rng.start_line]));
        }
    }
    groups
}

fn normalize_locations(raw: &Value) -> Vec<(PathBuf, LspRange)> {
    let mut out = Vec::new();
    let items: Vec<&Value> = match raw {
        Value::Array(a) => a.iter().collect(),
        Value::Object(_) => vec![raw],
        _ => Vec::new(),
    };
    for item in items {
        let (uri, range_val) = if let Some(uri) = item.get("uri").and_then(|v| v.as_str()) {
            (
                Some(uri),
                item.get("selectionRange").or_else(|| item.get("range")),
            )
        } else {
            (
                item.get("targetUri").and_then(|v| v.as_str()),
                item.get("targetSelectionRange")
                    .or_else(|| item.get("targetRange")),
            )
        };
        let (Some(uri), Some(rv)) = (uri, range_val) else {
            continue;
        };
        let Some(path) = edits::uri_to_path(uri) else {
            continue;
        };
        let range = LspRange {
            start_line: rv
                .pointer("/start/line")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u32,
            start_char: rv
                .pointer("/start/character")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u32,
            end_line: rv
                .pointer("/end/line")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u32,
            end_char: rv
                .pointer("/end/character")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u32,
        };
        out.push((path, range));
    }
    out
}

struct FileSymbols {
    abs: PathBuf,
    rel: String,
    text: Option<String>,
    nodes: Arc<Vec<SymbolNode>>,
}

async fn symbols_many(
    state: Arc<ProjectState>,
    files: Vec<PathBuf>,
) -> Vec<(PathBuf, Result<Arc<Vec<SymbolNode>>>)> {
    // Sıcak yol: dosya damgaları paralel alınır ve önbellek isabetleri tek
    // kilit altında toplanır; görev yalnızca önbellek miss'leri için açılır.
    let stamps = {
        let paths: Vec<&Path> = files.iter().map(|p| p.as_path()).collect();
        refs::file_stamps_parallel(&paths)
    };
    let mut out: Vec<(PathBuf, Result<Arc<Vec<SymbolNode>>>)> = Vec::new();
    let mut misses: Vec<PathBuf> = Vec::new();
    {
        let cache = state.cache.lock().await;
        for (path, stamp) in files.iter().zip(stamps) {
            let hit = stamp.and_then(|(mtime_ns, size)| {
                cache
                    .get(path)
                    .filter(|e| e.mtime_ns == mtime_ns && e.size == size)
                    .map(|e| e.symbols.clone())
            });
            match hit {
                Some(nodes) => out.push((path.clone(), Ok(nodes))),
                None => misses.push(path.clone()),
            }
        }
    }
    if !misses.is_empty() {
        let sem = Arc::new(Semaphore::new(12));
        let mut set = JoinSet::new();
        for file in misses {
            let st = state.clone();
            let sem = sem.clone();
            set.spawn(async move {
                let _permit = sem.acquire_owned().await;
                let res = st.document_symbols_file(&file).await;
                (file, res)
            });
        }
        while let Some(joined) = set.join_next().await {
            if let Ok(item) = joined {
                out.push(item);
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn collect_symbol_files(state: &Arc<ProjectState>, relative_path: &str) -> Result<Vec<PathBuf>> {
    ensure_supported_language_servers(&state.project)?;
    let fams = active_families(&state.project);
    let exts = extensions_for_families(&fams);
    let label = active_language_servers_label(&state.project);
    // Anahtar + baslangic: bos yol tum proje (""), adli dizin rel yolu.
    let (key, start) = if relative_path.trim().is_empty() {
        (String::new(), state.project.root.clone())
    } else {
        let p = state.project.resolve(relative_path)?;
        if !p.exists() {
            bail!("File or directory {relative_path} does not exist in the project.");
        }
        if p.is_file() {
            if !is_analyzable(state, &p) {
                bail!(
                    "Cannot extract symbols from file {relative_path}. Active language servers: [{label}]"
                );
            }
            return Ok(vec![p]);
        }
        (fsutil::rel_string(&state.project.root, &p), p)
    };
    // Sicak yol: onceki yuruyusun dizin damgalari hala tutuyorsa dosya
    // listesi onbelekten doner (refs RefIndex ile ayni dogrulama: dizin
    // mtime'i dosya ekleme/silme/yeniden adlandirmada degisir, icerik
    // degisimi listeyi etkilemez). Tutmazsa tek yuruyus listeyi ve
    // damgalari tazeler. walk_files_and_dirs'in dosya ciktisi
    // walk_files ile ayni olmali (testle sabitli).
    let snapshot = {
        let cache = state
            .symbol_files_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cache.get(&key).and_then(|c| {
            if c.extensions == exts {
                Some((
                    c.files.clone(),
                    c.dir_stamps.clone(),
                    c.ignore_stamps.clone(),
                ))
            } else {
                None
            }
        })
    };
    if let Some((files, dir_stamps, ignore_stamps)) = snapshot
        && refs::ignore_stamps_match(&ignore_stamps)
        && dir_stamps
            .iter()
            .all(|(dp, stamp)| refs::dir_stamp(dp).as_ref() == Some(stamp))
    {
        return Ok(files);
    }
    let (files, dirs, ignore_stamps) =
        refs::walk_files_and_dirs(&state.project.root, &start, state.project.ignored(), &exts)?;
    if let Ok(mut cache) = state.symbol_files_cache.lock() {
        cache_insert_bounded(
            &mut cache,
            key,
            SymbolFilesCache {
                extensions: exts.clone(),
                files: files.clone(),
                dir_stamps: dirs.into_iter().collect(),
                ignore_stamps,
            },
        );
    }
    Ok(files)
}

/// list_dir girdisi: sicak yolda damga dogrulamasi tutarsa onbellekli
/// liste, degilse damgalar once toplanip (yaris guvenli yonde) taze
/// fsutil::list_dir ciktisi onbellege konur. Baslangic dizin degilse /
/// cozulemezse None; cagiran eski dogrudan yola (hata bicimi dahil) duser.
fn collect_list_dir_entries(
    state: &Arc<ProjectState>,
    relative_path: &str,
    recursive: bool,
    skip_ignored: bool,
) -> Option<Vec<(String, bool)>> {
    let root = &state.project.root;
    let rel_arg = if relative_path.trim().is_empty() {
        "."
    } else {
        relative_path
    };
    let start = fsutil::resolve_within_root(root, rel_arg).ok()?;
    if !start.is_dir() {
        return None;
    }
    let key = (fsutil::rel_string(root, &start), recursive, skip_ignored);
    let ignored_sig = state.project.ignored().to_vec();
    let snapshot = {
        let cache = state
            .list_dir_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cache.get(&key).and_then(|c| {
            if c.ignored == ignored_sig && !c.dir_stamps.is_empty() {
                Some((
                    c.entries.clone(),
                    c.dir_stamps.clone(),
                    c.ignore_stamps.clone(),
                ))
            } else {
                None
            }
        })
    };
    if let Some((entries, dir_stamps, ignore_stamps)) = snapshot
        && refs::ignore_stamps_match(&ignore_stamps)
        && dir_stamps
            .iter()
            .all(|(dp, stamp)| refs::dir_stamp(dp).as_ref() == Some(stamp))
    {
        return Some(entries);
    }
    // Damgalar listeden once: arada degisen her sey sonraki dogrulamada
    // yakalanir. Tum alt dizinler damgalanir (budanmis/gizli dahil);
    // symlink halkasi yok: yalniz gercek alt dizinlere inilir.
    let mut dirs: refs::DirStamps = HashMap::new();
    let mut stack = vec![start.clone()];
    while let Some(d) = stack.pop() {
        if let Some(stamp) = refs::dir_stamp(&d) {
            dirs.insert(d.clone(), stamp);
        }
        if let Ok(rd) = fs::read_dir(&d) {
            for entry in rd.flatten() {
                if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    stack.push(entry.path());
                }
            }
        }
    }
    let ignore_stamps = if skip_ignored {
        refs::ignore_file_stamps(root, &start, &dirs)
    } else {
        Vec::new()
    };
    let entries = fsutil::list_dir(
        root,
        relative_path,
        recursive,
        state.project.ignored(),
        skip_ignored,
    )
    .ok()?;
    if let Ok(mut cache) = state.list_dir_cache.lock() {
        cache_insert_bounded(
            &mut cache,
            key,
            ListDirCache {
                ignored: ignored_sig,
                entries: entries.clone(),
                dir_stamps: dirs.into_iter().collect(),
                ignore_stamps,
            },
        );
    }
    Some(entries)
}

/// find_file'in yurudugu dosya listesi (uzanti filtresiz).
/// Baslangic bir dizin degilse (tek dosya / yok) None doner; cagiran
/// eskisi gibi fsutil::find_files'a duser.
fn collect_find_files(
    state: &Arc<ProjectState>,
    relative_path: &str,
    skip_ignored: bool,
) -> Result<Option<(PathBuf, Vec<PathBuf>)>> {
    let root = &state.project.root;
    let start_rel = if relative_path.is_empty() || relative_path.trim() == "." {
        ""
    } else {
        relative_path
    };
    let start = fsutil::resolve_within_root(root, start_rel)?;
    if !start.is_dir() {
        return Ok(None);
    }
    let key = (fsutil::rel_string(root, &start), skip_ignored);
    let ignored_sig = state.project.ignored().to_vec();
    let snapshot = {
        let cache = state
            .find_files_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cache.get(&key).and_then(|c| {
            if c.ignored == ignored_sig && !c.dir_stamps.is_empty() {
                Some((
                    c.files.clone(),
                    c.dir_stamps.clone(),
                    c.ignore_stamps.clone(),
                ))
            } else {
                None
            }
        })
    };
    if let Some((files, dir_stamps, ignore_stamps)) = snapshot
        && refs::ignore_stamps_match(&ignore_stamps)
        && dir_stamps
            .iter()
            .all(|(dp, stamp)| refs::dir_stamp(dp).as_ref() == Some(stamp))
    {
        return Ok(Some((start, files)));
    }
    let (files, dirs, ignore_stamps) =
        refs::walk_find_files_and_dirs(root, &start, state.project.ignored(), skip_ignored)?;
    if let Ok(mut cache) = state.find_files_cache.lock() {
        cache_insert_bounded(
            &mut cache,
            key,
            FindFilesCache {
                ignored: ignored_sig,
                files: files.clone(),
                dir_stamps: dirs.into_iter().collect(),
                ignore_stamps,
            },
        );
    }
    Ok(Some((start, files)))
}

async fn load_symbol_files(
    state: &Arc<ProjectState>,
    files: Vec<PathBuf>,
    include_body: bool,
) -> Result<Vec<FileSymbols>> {
    let fetched = symbols_many(state.clone(), files).await;
    let mut file_symbols: Vec<FileSymbols> = Vec::new();
    let mut first_error: Option<anyhow::Error> = None;
    for (abs, res) in fetched {
        match res {
            Ok(nodes) => {
                let text = if include_body {
                    Some(fs::read_to_string(&abs).unwrap_or_default())
                } else {
                    None
                };
                let rel = state.project.rel(&abs);
                file_symbols.push(FileSymbols {
                    abs,
                    rel,
                    text,
                    nodes,
                });
            }
            Err(e) => {
                if first_error.is_none() {
                    first_error = Some(e);
                }
            }
        }
    }
    state.persist_if_dirty().await;
    if file_symbols.is_empty()
        && let Some(e) = first_error
    {
        return Err(e);
    }
    Ok(file_symbols)
}

fn resolve_unique_in_nodes(
    nodes: &[SymbolNode],
    pattern: &str,
    rel_for_error: &str,
) -> Result<SymbolTarget> {
    let matches = symbols::find_matching(nodes, pattern, false, &[], &[]);
    if matches.is_empty() {
        bail!("No symbol matching '{pattern}' found");
    }
    if matches.len() == 1 {
        return Ok(target_from_found(&matches[0]));
    }
    let exact: Vec<&FoundSymbol> = matches
        .iter()
        .filter(|m| m.name_path == pattern || m.name_path == pattern.trim_start_matches('/'))
        .collect();
    if exact.len() == 1 {
        return Ok(target_from_found(exact[0]));
    }
    let details: Vec<Value> = matches
        .iter()
        .map(|m| {
            json!({
                "name_path": m.name_path,
                "kind": symbols::symbol_kind_name(m.node.kind),
                "relative_path": rel_for_error
            })
        })
        .collect();
    bail!(
        "Found multiple {} symbols matching '{pattern}'. They are: \n{}",
        matches.len(),
        serde_json::to_string_pretty(&details).unwrap_or_default()
    )
}

async fn resolve_unique_symbol(
    state: &Arc<ProjectState>,
    abs: &Path,
    pattern: &str,
    rel_for_error: &str,
) -> Result<SymbolTarget> {
    ensure_supported_language_servers(&state.project)?;
    let nodes = state.document_symbols_file(abs).await?;
    resolve_unique_in_nodes(&nodes, pattern, rel_for_error)
}

/// Yerel backend için hedef sembolü LSP başlatmadan çözer: önce güncel,
/// sonra bayat sembol önbelleği, en son basit metin taraması.
async fn resolve_native_symbol(
    state: &Arc<ProjectState>,
    abs: &Path,
    pattern: &str,
    rel_for_error: &str,
) -> Result<SymbolTarget> {
    ensure_supported_language_servers(&state.project)?;
    if let Some(nodes) = state.cached_symbols(abs, false).await {
        return resolve_unique_in_nodes(&nodes, pattern, rel_for_error);
    }
    if let Some(nodes) = state.cached_symbols(abs, true).await {
        return resolve_unique_in_nodes(&nodes, pattern, rel_for_error);
    }
    let text = fs::read_to_string(abs).unwrap_or_default();
    let raw = pattern
        .trim_start_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(pattern);
    let name = raw.split('[').next().unwrap_or(raw).trim();
    if let Some(pos) = refs::identifier_positions(abs, &text, name)
        .into_iter()
        .next()
    {
        let range = LspRange {
            start_line: pos.line,
            start_char: pos.col,
            end_line: pos.line,
            end_char: pos.col + pos.len,
        };
        return Ok(SymbolTarget {
            name: name.to_string(),
            name_path: pattern.to_string(),
            kind: 0,
            range,
            selection: range,
        });
    }
    bail!("No symbol matching '{pattern}' found")
}

/// Otomatik backend kararı: aynı ad ve türden birden fazla sembol tanımı
/// varsa yerel motorun ayırt edemeyeceği çakışma riski vardır; LSP'ye git.
async fn symbol_name_is_ambiguous(state: &Arc<ProjectState>, name: &str, kind: u32) -> bool {
    if kind == 0 {
        return false;
    }
    let counts = state.symbol_counts.lock().await;
    counts
        .get(&(name.to_string(), kind))
        .is_some_and(|count| *count > 1)
}

async fn lsp_reference_locations(
    state: &Arc<ProjectState>,
    abs: &Path,
    relative_path: &str,
    target: &SymbolTarget,
) -> Result<Vec<(PathBuf, LspRange)>> {
    let text = fs::read_to_string(abs)?;
    let lang = lsp::language_id_for_path(abs)
        .ok_or_else(|| anyhow!("Unsupported file type: {relative_path}"))?;
    let client = state.lsp.client_for_path(abs).await?;
    if matches!(
        lang,
        "typescript" | "typescriptreact" | "javascript" | "javascriptreact"
    ) {
        // TypeScript dil sunucusu yalnızca açıkça bildirilen dosyalar
        // üzerinden güvenilir çapraz dosya referansı verir; proje dosyalarını
        // senkronize et. Değişmeyen dizin/dosyalar tekrar okunmaz.
        ensure_supported_language_servers(&state.project)?;
        let fams = active_families(&state.project);
        let exts = extensions_for_families(&fams);
        let target_key = lsp::server_key_for_language(lang);
        let client_pid = client.pid();
        let client_ptr = Arc::as_ptr(&client) as usize;
        let mut guard = state.lsp_synced.lock().await;
        let sync = guard.get_or_insert_with(|| LspSyncState {
            pid: client_pid,
            ptr: client_ptr,
            files: HashMap::new(),
            dir_stamps: HashMap::new(),
            ignore_stamps: Vec::new(),
        });
        if sync.pid != client_pid || sync.ptr != client_ptr {
            sync.pid = client_pid;
            sync.ptr = client_ptr;
            sync.files.clear();
            sync.dir_stamps.clear();
            sync.ignore_stamps.clear();
        }
        let dirs_dirty = sync.dir_stamps.is_empty()
            || !refs::ignore_stamps_match(&sync.ignore_stamps)
            || sync
                .dir_stamps
                .iter()
                .any(|(p, stamp)| refs::dir_stamp(p).as_ref() != Some(stamp));
        let files = if dirs_dirty {
            match refs::walk_files_and_dirs(
                &state.project.root,
                &state.project.root,
                state.project.ignored(),
                &exts,
            ) {
                Ok((files, dirs, ignore_stamps)) => {
                    sync.dir_stamps = dirs;
                    sync.ignore_stamps = ignore_stamps;
                    files
                }
                Err(_) => Vec::new(),
            }
        } else {
            let mut files: Vec<PathBuf> = sync.files.keys().cloned().collect();
            files.sort();
            files
        };
        if dirs_dirty {
            let current: HashSet<&Path> = files.iter().map(|p| p.as_path()).collect();
            sync.files.retain(|p, _| current.contains(p.as_path()));
        }
        // Dil filtresi saf olduğu için önce uygulanır; damgalar ve değişen
        // dosyaların okuması paralel alınır, LSP'ye gönderim sırayı koruyarak
        // tek tek yapılır.
        let candidates: Vec<(PathBuf, &'static str)> = files
            .into_iter()
            .filter_map(|path| {
                let file_lang = lsp::language_id_for_path(&path)?;
                (lsp::server_key_for_language(file_lang) == target_key).then_some((path, file_lang))
            })
            .collect();
        let cand_refs: Vec<&Path> = candidates.iter().map(|(p, _)| p.as_path()).collect();
        let stamps: Vec<(u128, u64)> = refs::file_stamps_parallel(&cand_refs)
            .into_iter()
            .map(|s| s.unwrap_or((0, 0)))
            .collect();
        let mut deleted: Vec<usize> = Vec::new();
        let mut changed: Vec<usize> = Vec::new();
        for (i, ((path, _), stamp)) in candidates.iter().zip(&stamps).enumerate() {
            if *stamp == (0, 0) && !path.exists() {
                deleted.push(i);
            } else if sync.files.get(path) != Some(stamp) {
                changed.push(i);
            }
        }
        let changed_refs: Vec<&Path> = changed.iter().map(|&i| candidates[i].0.as_path()).collect();
        let texts = fsutil::read_files_parallel(&changed_refs);
        for &i in &deleted {
            sync.files.remove(&candidates[i].0);
        }
        for (pos, &i) in changed.iter().enumerate() {
            if let Some(file_text) = &texts[pos] {
                let (path, file_lang) = &candidates[i];
                let _ = client.sync_document(path, file_lang, file_text).await;
                sync.files.insert(path.clone(), stamps[i]);
            }
        }
        let _ = client.sync_document(abs, lang, &text).await;
    }
    let raw = client
        .references(
            abs,
            lang,
            &text,
            target.selection.start_line,
            target.selection.start_char,
        )
        .await?;
    Ok(normalize_locations(&raw))
}

async fn native_reference_locations(
    state: &Arc<ProjectState>,
    identifier: &str,
    target_abs: &Path,
) -> Result<Vec<(PathBuf, LspRange)>> {
    ensure_supported_language_servers(&state.project)?;
    let fams = active_families(&state.project);
    let exts = extensions_for_families(&fams);
    let target_key = lsp::language_id_for_path(target_abs).map(lsp::server_key_for_language);
    let mut guard = state.refs_index.lock().await;
    let index = guard.get_or_insert_with(refs::RefIndex::new);
    index
        .refresh(&state.project.root, state.project.ignored(), &exts)
        .await?;
    // Yerel indeks belirteç adına göre tüm dilleri tarar; eş adlı başka
    // dildeki tanımlar (ör. Python money) referans sayılmasın.
    let locations = index.locations(identifier);
    let Some(target_key) = target_key else {
        // Hedef uzantısı desteklenmiyorsa dil ailesi bilinmez; filtre uygulama.
        return Ok(locations);
    };
    Ok(locations
        .into_iter()
        .filter(|(path, _)| {
            lsp::language_id_for_path(path).map(lsp::server_key_for_language) == Some(target_key)
        })
        .collect())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RefSymbolSource {
    Lsp,
    Native,
}

/// One accepted reference, kept as plain fields until rendering. The old
/// path built a serde_json::Value per reference, cloned the whole list
/// for grouping, and counted per-file totals with a linear scan per item.
struct RefItem {
    name_path: String,
    kind: &'static str,
    relative_path: String,
    body_start: u32,
    body_end: u32,
    content: String,
    reference_line: u32,
}

async fn format_reference_locations(
    st: &Arc<ProjectState>,
    target_abs: &Path,
    locations: Vec<(PathBuf, LspRange)>,
    include_kinds: &[u32],
    exclude_kinds: &[u32],
    max_answer_chars: i64,
    symbol_source: RefSymbolSource,
) -> Result<String> {
    let p = &st.project;
    let canon_root = fs::canonicalize(&p.root).unwrap_or_else(|_| p.root.clone());
    let ignore_matcher = fsutil::IgnoreMatcher::new(p.ignored());
    let mut canon_cache: HashMap<PathBuf, Option<PathBuf>> = HashMap::new();
    let mut lines_cache: HashMap<PathBuf, Arc<Vec<String>>> = HashMap::new();
    let mut symbol_cache: HashMap<PathBuf, Arc<Vec<SymbolNode>>> = HashMap::new();
    let mut index_cache: HashMap<PathBuf, Option<symbols::ContainingIndex>> = HashMap::new();
    let mut items: Vec<RefItem> = Vec::new();
    let mut seen: HashSet<(String, u32, u32)> = HashSet::new();

    for (loc_path, loc_range) in locations {
        let canon = if symbol_source == RefSymbolSource::Native && loc_path.starts_with(&p.root) {
            Some(loc_path.clone())
        } else if let Some(cached) = canon_cache.get(&loc_path) {
            cached.clone()
        } else {
            let v = fs::canonicalize(&loc_path)
                .ok()
                .filter(|p| p.starts_with(&canon_root));
            canon_cache.insert(loc_path.clone(), v.clone());
            v
        };
        let Some(loc_path) = canon else {
            continue;
        };
        let Ok(rel_path) = loc_path.strip_prefix(&p.root) else {
            continue;
        };
        let rel = rel_path.to_string_lossy().replace('\\', "/");
        if ignore_matcher.is_ignored(&rel) {
            continue;
        }
        if !seen.insert((rel.clone(), loc_range.start_line, loc_range.start_char)) {
            continue;
        }
        let nodes = if let Some(n) = symbol_cache.get(&loc_path) {
            n.clone()
        } else {
            let n = match symbol_source {
                RefSymbolSource::Lsp => st
                    .document_symbols_file(&loc_path)
                    .await
                    .unwrap_or_default(),
                RefSymbolSource::Native => {
                    st.cached_symbols(&loc_path, true).await.unwrap_or_default()
                }
            };
            symbol_cache.insert(loc_path.clone(), n.clone());
            n
        };
        let lines = if let Some(lines) = lines_cache.get(&loc_path) {
            lines.clone()
        } else {
            let lines = st.display_lines_file(&loc_path).await;
            lines_cache.insert(loc_path.clone(), lines.clone());
            lines
        };
        let line_text = lines
            .get(loc_range.start_line as usize)
            .map(|s| s.trim())
            .unwrap_or("");
        if !index_cache.contains_key(&loc_path) {
            let index = symbols::ContainingIndex::new(nodes.clone());
            index_cache.insert(loc_path.clone(), index);
        }
        let owner = match index_cache.get(&loc_path) {
            Some(Some(index)) => index.find(loc_range.start_line, loc_range.start_char),
            _ => symbols::deepest_containing(&nodes, loc_range.start_line, loc_range.start_char),
        };

        let (owner_name_path, owner_kind, owner_range, is_file_fallback) = match &owner {
            Some(f) => (f.name_path.clone(), f.node.kind, f.node.range, false),
            None => {
                if is_import_line(line_text) {
                    continue;
                }
                let last_line = lines.len().saturating_sub(1) as u32;
                let stem = loc_path
                    .file_stem()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| rel.clone());
                (
                    stem,
                    1u32,
                    LspRange {
                        start_line: 0,
                        start_char: 0,
                        end_line: last_line,
                        end_char: 0,
                    },
                    true,
                )
            }
        };
        if !include_kinds_ok(owner_kind, include_kinds, exclude_kinds) {
            continue;
        }
        if let Some(f) = &owner
            && loc_path == target_abs
            && f.node.selection.start_line == loc_range.start_line
            && f.node.selection.start_char == loc_range.start_char
        {
            // self reference (declaration) - skip
            continue;
        }
        if is_file_fallback
            && (line_text.starts_with("import ")
                || line_text.starts_with("from ")
                || line_text.starts_with("use ")
                || line_text.starts_with("#include")
                || line_text.starts_with("require("))
        {
            continue;
        }
        let content = format_reference_context(&lines, loc_range.start_line as usize);
        items.push(RefItem {
            name_path: owner_name_path,
            kind: symbols::symbol_kind_name(owner_kind),
            relative_path: rel,
            body_start: owner_range.start_line,
            body_end: owner_range.end_line,
            content,
            reference_line: loc_range.start_line,
        });
    }
    Ok(format_reference_items(&items, max_chars(max_answer_chars)))
}

fn target_from_found(f: &FoundSymbol) -> SymbolTarget {
    SymbolTarget {
        name: f.node.name.clone(),
        name_path: f.name_path.clone(),
        kind: f.node.kind,
        range: f.node.range,
        selection: f.node.selection,
    }
}

async fn hover_info(
    state: &Arc<ProjectState>,
    abs: &Path,
    text: &str,
    line: u32,
    character: u32,
) -> Option<String> {
    let lang = lsp::language_id_for_path(abs)?;
    let client = state.lsp.client_for_path(abs).await.ok()?;
    client.sync_document(abs, lang, text).await.ok()?;
    let v = client
        .request(
            "textDocument/hover",
            json!({
                "textDocument": {"uri": uri_for_path(abs)},
                "position": {"line": line, "character": character}
            }),
        )
        .await
        .ok()?;
    let contents = v.get("contents")?;
    match contents {
        Value::String(s) => Some(s.clone()),
        Value::Array(items) => {
            let parts: Vec<String> = items
                .iter()
                .filter_map(|it| match it {
                    Value::String(s) => Some(s.clone()),
                    Value::Object(o) => o
                        .get("value")
                        .and_then(|x| x.as_str())
                        .map(|s| s.to_string()),
                    _ => None,
                })
                .collect();
            if parts.is_empty() {
                None
            } else {
                Some(parts.join("\n\n"))
            }
        }
        Value::Object(o) => o
            .get("value")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string()),
        _ => None,
    }
}

fn file_fallback_dict(rel: &str, abs: &Path, text: &str) -> Value {
    let line_count = edits::split_display_lines(text).len().saturating_sub(1) as u32;
    let stem = abs
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| rel.to_string());
    json!({
        "name_path": stem,
        "kind": "File",
        "relative_path": rel,
        "body_location": {"start_line": 0, "end_line": line_count}
    })
}

fn validate_diagnostic_range(start_line: i64, end_line: i64, min_severity: i64) -> Result<()> {
    if start_line < 0 {
        bail!("start_line must be >= 0 (got {start_line})");
    }
    if end_line != -1 && end_line < start_line {
        bail!(
            "end_line must be -1 or >= start_line (got end_line={end_line}, start_line={start_line})"
        );
    }
    if !(1..=4).contains(&min_severity) {
        bail!("min_severity must be between 1 and 4 (got {min_severity})");
    }
    Ok(())
}

fn diagnostic_intersects_range(start_l: i64, end_l: i64, start_line: i64, end_line: i64) -> bool {
    let (d_start, d_end) = if start_l <= end_l {
        (start_l, end_l)
    } else {
        (end_l, start_l)
    };
    let req_end = if end_line < 0 { i64::MAX } else { end_line };
    d_end >= start_line && d_start <= req_end
}

fn diagnostic_owner<'a>(
    nodes: &'a [SymbolNode],
    line: u32,
    character: u32,
) -> Option<FoundSymbol<'a>> {
    let mut best: Option<(u64, FoundSymbol<'a>)> = None;
    for f in symbols::all_symbols(nodes) {
        if !symbols::is_container(f.node.kind) {
            continue;
        }
        let r = f.node.range;
        let after_start = (r.start_line, r.start_char) <= (line, character);
        let before_end = (line, character) <= (r.end_line, r.end_char);
        if !(after_start && before_end) {
            continue;
        }
        let span = r.end_line.saturating_sub(r.start_line) as u64 * 1_000_000
            + r.end_char.saturating_sub(r.start_char) as u64;
        match &best {
            Some((best_span, _)) if *best_span <= span => {}
            _ => best = Some((span, f)),
        }
    }
    best.map(|(_, f)| f)
        .or_else(|| symbols::deepest_containing(nodes, line, character))
}

fn insert_after_symbol_not_allowed(symbol_body: &str, symbol_name: &str) -> bool {
    symbol_body.trim() == symbol_name.trim()
}

async fn read_limited<R: AsyncRead + Unpin>(pipe: Option<R>, limit: usize) -> (Vec<u8>, bool) {
    let Some(pipe) = pipe else {
        return (Vec::new(), false);
    };
    let mut reader = pipe;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut capped = false;
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let room = limit.saturating_sub(buf.len());
                if n <= room {
                    buf.extend_from_slice(&chunk[..n]);
                } else {
                    if room > 0 {
                        buf.extend_from_slice(&chunk[..room]);
                    }
                    capped = true;
                }
            }
        }
    }
    (buf, capped)
}

const SHELL_PRE: &str = "{\"stdout\":";
const SHELL_MID_ERR: &str = ",\"stderr\":";
const SHELL_MID_RC: &str = ",\"return_code\":";
const SHELL_MID_CWD: &str = ",\"cwd\":";
const SHELL_TRUNCATED: &str = ",\"truncated\":true";

fn char_len_fast(s: &str) -> usize {
    if s.is_ascii() {
        s.len()
    } else {
        s.chars().count()
    }
}

/// Borrowed char prefix of `s` (whose char count is already known),
/// so truncation allocates nothing.
fn char_prefix(s: &str, raw_len: usize, max: usize) -> &str {
    if max >= raw_len {
        return s;
    }
    if s.is_ascii() {
        &s[..max]
    } else {
        match s.char_indices().nth(max) {
            Some((i, _)) => &s[..i],
            None => s,
        }
    }
}

fn render_shell_json(
    stdout: &str,
    stderr: Option<&str>,
    return_code: &str,
    cwd: &str,
    truncated: bool,
) -> String {
    let mut out = String::with_capacity(
        stdout.len() + stderr.map_or(4, str::len) + cwd.len() + return_code.len() + 64,
    );
    out.push_str(SHELL_PRE);
    push_json_string(&mut out, stdout);
    out.push_str(SHELL_MID_ERR);
    match stderr {
        Some(s) => push_json_string(&mut out, s),
        None => out.push_str("null"),
    }
    out.push_str(SHELL_MID_RC);
    out.push_str(return_code);
    out.push_str(SHELL_MID_CWD);
    push_json_string(&mut out, cwd);
    if truncated {
        out.push_str(SHELL_TRUNCATED);
    }
    out.push('}');
    out
}

/// Render the shell result in one pass, exactly as the old
/// Value-tree build did: no clone, no full serialization + rescan
/// on the capped path, and no allocated truncations. The fit
/// decision uses cheap raw-char bounds (a JSON string expands a
/// char to at most 6) and only counts exact serialized chars in
/// the borderline band. The truncated budget split (including
/// its raw-char proportionality and base overhead) is unchanged.
fn format_shell_result(
    stdout: &str,
    stderr: Option<&str>,
    return_code: i32,
    work_dir: &Path,
    capped: bool,
    limit: usize,
) -> String {
    let cwd_cow = work_dir.to_string_lossy();
    let cwd: &str = &cwd_cow;
    let rc = return_code.to_string();
    let skeleton = SHELL_PRE.len()
        + SHELL_MID_ERR.len()
        + SHELL_MID_RC.len()
        + rc.len()
        + SHELL_MID_CWD.len()
        + json_string_chars(cwd)
        + 1; // closing brace
    let out_len = char_len_fast(stdout);
    let err_len = stderr.map(char_len_fast).unwrap_or(0);
    let fits = if capped {
        false
    } else {
        let lower = skeleton + 2 + out_len + if stderr.is_some() { 2 + err_len } else { 4 };
        let upper = skeleton
            + 2
            + out_len.saturating_mul(6)
            + if stderr.is_some() {
                2 + err_len.saturating_mul(6)
            } else {
                4
            };
        if upper <= limit {
            true
        } else if lower > limit {
            false
        } else {
            skeleton
                + json_string_chars(stdout)
                + match stderr {
                    Some(s) => json_string_chars(s),
                    None => 4,
                }
                <= limit
        }
    };
    if fits {
        return render_shell_json(stdout, stderr, &rc, cwd, false);
    }
    let overhead = skeleton + SHELL_TRUNCATED.len() + 2 + if stderr.is_some() { 2 } else { 4 };
    let budget = limit.saturating_sub(overhead);
    let total = out_len + err_len;
    let out_budget = budget
        .saturating_mul(out_len)
        .checked_div(total)
        .unwrap_or(0);
    let err_budget = budget.saturating_sub(out_budget);
    let stdout = char_prefix(stdout, out_len, out_budget);
    let stderr = stderr.map(|s| char_prefix(s, err_len, err_budget));
    render_shell_json(stdout, stderr, &rc, cwd, true)
}

/// Render one display-line range of text exactly as the old
/// split_display_lines + join build did, but without allocating
/// a String per line (or the joined result twice): the selected
/// borrowed slices are char-counted first (ASCII fast path), so an
/// over-limit answer bails with the exact total before any result
/// String is built, and a within-limit answer is pushed into one
/// exact-capacity String. Err carries the exact char total.
fn render_read_file_range(
    text: &str,
    start_line: i64,
    end_line: Option<i64>,
    limit: usize,
) -> Result<String, usize> {
    let n = (text.matches('\n').count() + usize::from(!text.ends_with('\n'))) as i64;
    let mut start = start_line;
    if start < 0 {
        start = (n + start).max(0);
    }
    if start > n {
        start = n;
    }
    let end_excl = match end_line {
        None => n,
        Some(e) => {
            if e < 0 {
                (n + e + 1).max(0)
            } else {
                e + 1
            }
        }
    };
    let end_excl = end_excl.clamp(start, n);
    let (start, end_excl) = (start as usize, end_excl as usize);
    // The phantom piece after a trailing newline has index n and is
    // never inside [start, end_excl), matching split_display_lines
    // popping the final empty piece.
    let mut total_chars = 0usize;
    let mut total_bytes = 0usize;
    for (idx, piece) in text.split('\n').enumerate() {
        if idx < start {
            continue;
        }
        if idx >= end_excl {
            break;
        }
        let line = piece.strip_suffix('\r').unwrap_or(piece);
        total_chars += if line.is_ascii() {
            line.len()
        } else {
            line.chars().count()
        } + usize::from(idx > start);
        total_bytes += line.len() + usize::from(idx > start);
    }
    if total_chars > limit {
        return Err(total_chars);
    }
    let mut out = String::with_capacity(total_bytes);
    for (idx, piece) in text.split('\n').enumerate() {
        if idx < start {
            continue;
        }
        if idx >= end_excl {
            break;
        }
        if idx > start {
            out.push('\n');
        }
        out.push_str(piece.strip_suffix('\r').unwrap_or(piece));
    }
    Ok(out)
}

impl Engine {
    pub fn new(root: &Path, cwd: PathBuf) -> Result<Arc<Self>> {
        Self::new_inner(root, cwd, false)
    }

    /// Paylaşılan daemon modu: birden çok MCP oturumu aynı dili ve hafızayı
    /// kullanır; oturuma özel proje değiştirmeyi önlemek için işaretlenir.
    pub fn new_shared(root: &Path, cwd: PathBuf) -> Result<Arc<Self>> {
        Self::new_inner(root, cwd, true)
    }

    pub fn is_shared(&self) -> bool {
        self.shared
    }

    fn new_inner(root: &Path, cwd: PathBuf, shared: bool) -> Result<Arc<Self>> {
        let abs_root = if root.is_absolute() {
            root.to_path_buf()
        } else {
            cwd.join(root)
        };
        let project = Project::load(&abs_root)?;
        let lsp = Arc::new(LspManager::new(
            project.root.clone(),
            project.config.language_servers.clone(),
        ));
        let state = Arc::new(ProjectState::new(project, lsp));
        trim_heap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let session_id = format!("{:x}-{:x}", std::process::id(), now);
        Ok(Arc::new(Engine {
            state: Mutex::new(state),
            mutation_lock: RwLock::new(()),
            cwd,
            session_id,
            shared,
        }))
    }

    /// Dosya yazan araçların tek tek çalışması için yazma kilidini al.
    pub async fn lock_mutations(&self) -> tokio::sync::RwLockWriteGuard<'_, ()> {
        self.mutation_lock.write().await
    }

    /// Okuma araçları için paylaşımlı okuma kilidini al.
    pub async fn lock_reads(&self) -> tokio::sync::RwLockReadGuard<'_, ()> {
        self.mutation_lock.read().await
    }

    pub async fn current(&self) -> Arc<ProjectState> {
        self.state.lock().await.clone()
    }

    /// MCP initialize sonrası çağrılır: dil sunucusunu arka planda ısıtır.
    pub async fn warm_up(&self) {
        spawn_language_warmup(self.current().await);
    }

    /// Dil sunucusu `idle` süresince istek almadıysa kapatıp belleği boşaltır.
    /// Devam eden araç çağrıları bitene kadar bekler; arka plan önbelleği
    /// diskte kalır, ortak sembol sorguları dil sunucusu olmadan çalışır.
    pub async fn shutdown_idle_language_servers(&self, idle: Duration) -> bool {
        let _guard = self.mutation_lock.write().await;
        let st = self.current().await;
        let closed = st.lsp.shutdown_idle(idle).await;
        if closed {
            st.persist_if_dirty().await;
        }
        trim_heap();
        closed
    }

    pub async fn shutdown(&self) {
        let st = self.current().await;
        st.persist_if_dirty().await;
        st.lsp.shutdown_all().await;
    }

    async fn activation_message(st: &Arc<ProjectState>) -> String {
        let p = &st.project;
        let (memories, read_only) = p.list_memories().unwrap_or_default();
        let mut all: Vec<String> = memories;
        all.extend(read_only);
        all.sort();
        let servers = active_language_servers_label(p);
        let mut msg = format!(
            "The project with name '{}' at {} is activated.\nUsing language server(s): {}.\nFile encoding: utf-8.\n{}\nUse read_memory to read these memories later if they are relevant.",
            p.name(),
            p.root.display(),
            servers,
            json!({"memories": all})
        );
        if all.is_empty() {
            msg.push_str(
                "\nNo memories found. Consider performing onboarding via the onboarding tool to create initial memories.",
            );
        }
        if let Some(prompt) = &p.config.initial_prompt {
            msg.push_str(&format!("\n\nInitial prompt:\n{prompt}"));
        }
        msg
    }

    pub async fn activate_project(&self, project: &str) -> Result<String> {
        let current = self.current().await;
        let trimmed = project.trim();
        if trimmed.is_empty() {
            bail!("Project must not be empty");
        }
        let mut candidates: Vec<PathBuf> = Vec::new();
        let given = Path::new(trimmed);
        if given.is_absolute() {
            candidates.push(given.to_path_buf());
        } else {
            candidates.push(self.cwd.join(given));
            candidates.push(current.project.root.join(given));
        }
        let mut found: Option<PathBuf> = None;
        if current.project.name() == trimmed {
            found = Some(current.project.root.clone());
        } else {
            for c in candidates {
                if c.is_dir() {
                    found = Some(c);
                    break;
                }
            }
        }
        let Some(target) = found else {
            bail!(
                "Project '{trimmed}' not found: Not a valid project name or directory. Active project name: '{}'.",
                current.project.name()
            );
        };
        let new_project = Project::load(&target)?;
        if new_project.root == current.project.root {
            return Ok(Self::activation_message(&current).await);
        }
        let lsp = Arc::new(LspManager::new(
            new_project.root.clone(),
            new_project.config.language_servers.clone(),
        ));
        let new_state = Arc::new(ProjectState::new(new_project, lsp));
        current.persist_if_dirty().await;
        {
            let mut guard = self.state.lock().await;
            *guard = new_state.clone();
        }
        current.lsp.shutdown_all().await;
        spawn_language_warmup(new_state.clone());
        Ok(Self::activation_message(&new_state).await)
    }

    pub async fn get_current_config(&self) -> Result<String> {
        let st = self.current().await;
        let p = &st.project;
        let fams = active_families(p);
        let mut available: Vec<String> = Vec::new();
        for fam in &fams {
            match lsp::resolve_server(fam) {
                Ok(cfg) => {
                    available.push(format!("{fam} -> {} {}", cfg.binary, cfg.args.join(" ")))
                }
                Err(_) => available.push(format!("{fam} -> not installed")),
            }
        }
        let (mut memories, ro) = p.list_memories().unwrap_or_default();
        memories.extend(ro);
        memories.sort();
        let mut out = String::new();
        out.push_str("Current configuration:\n");
        out.push_str(&format!(
            "FastFind version: {} (fastfind)\n",
            env!("CARGO_PKG_VERSION")
        ));
        out.push_str(&format!(
            "Active project: {} ({})\n",
            p.name(),
            p.root.display()
        ));
        out.push_str(&format!(
            "Configured language servers: {}\n",
            active_language_servers_label(p)
        ));
        out.push_str("Available language servers:\n");
        for a in available {
            out.push_str(&format!("  {a}\n"));
        }
        out.push_str(&format!("Memories: {}\n", json!(memories)));
        out.push_str(&format!("Session: {}\n", self.session_id));
        let tools = [
            "activate_project",
            "get_current_config",
            "initial_instructions",
            "onboarding",
            "read_file",
            "create_text_file",
            "list_dir",
            "find_file",
            "replace_content",
            "replace_in_files",
            "search_for_pattern",
            "get_symbols_overview",
            "find_symbol",
            "find_referencing_symbols",
            "find_implementations",
            "find_type_hierarchy",
            "find_declaration",
            "get_diagnostics_for_file",
            "replace_symbol_body",
            "insert_after_symbol",
            "insert_before_symbol",
            "rename_symbol",
            "safe_delete_symbol",
            "write_memory",
            "read_memory",
            "list_memories",
            "delete_memory",
            "rename_memory",
            "edit_memory",
            "execute_shell_command",
        ];
        let active: Vec<&str> = tools
            .into_iter()
            .filter(|t| !p.config.excluded_tools.iter().any(|e| e == t))
            .filter(|t| !(self.shared && *t == "activate_project"))
            .collect();
        out.push_str(&format!("Active tools:\n  {}\n", active.join(", ")));
        if self.shared {
            out.push_str("Note: activate_project is disabled in shared daemon mode.\n");
        }
        Ok(out)
    }

    pub async fn initial_instructions(&self) -> String {
        let st = self.current().await;
        let p = &st.project;
        format!(
            "<fastfind>\n# FastFind (FF) Instructions Manual (fastfind)\n\nYou are connected to the FastFind (FF) MCP server, a semantic code toolkit backed by language servers.\n\n<session>{sid}</session>\n<active-project>{name} ({root})</active-project>\n\nCore workflow:\n- If the project has no memories yet, call onboarding before starting substantial work.\n- Read relevant memories (list_memories / read_memory) early; write durable project knowledge with write_memory when you learn something useful.\n- Understand code via symbols before reading whole files: get_symbols_overview for a file, find_symbol for symbols anywhere in the project (use relative_path to narrow the search, include_body only when you need the source).\n- Before editing a symbol, locate it with find_symbol and inspect references with find_referencing_symbols; prefer replace_symbol_body / insert_after_symbol / insert_before_symbol / rename_symbol over raw text replacement.\n- Use search_for_pattern for text/regex searches and find_file / list_dir to navigate files.\n- All line numbers are 0-based, matching LSP. Symbol names are addressed by name paths within a file, e.g. MyClass/my_method (separator '/').\n- relative_path arguments are relative to the project root. Do not use absolute paths.\n- Use max_answer_chars to request shorter outputs when results are large.\n\nTools are listed in the tools list with their parameters. Prefer symbolic operations whenever possible.\n</fastfind>",
            sid = self.session_id,
            name = p.name(),
            root = p.root.display()
        )
    }

    pub async fn onboarding(&self) -> Result<String> {
        let st = self.current().await;
        if !st.project.is_read_only() {
            let maintenance_path = st.project.memories_dir().join("memory_maintenance.md");
            if !maintenance_path.exists() {
                let _ = st.project.write_memory(
                    "memory_maintenance",
                    "# Memory maintenance\n\nKeep project memories concise, accurate and up to date. Update or replace outdated memories, avoid duplication, and reference other memories with the mem: prefix (for example mem:suggested_commands).\n",
                );
            }
        }
        Ok(format!(
            "You have not yet performed onboarding for project '{}'. Please explore the project structure, identify the main components, entry points, and build/test commands, and then write a concise memory with the key facts (for example suggested_commands and project_overview). Only inspect files as needed; use list_dir/find_file/search_for_pattern for a quick overview. Do not write large amounts of code or modify source files during onboarding.\nAfter writing memories, call read_memory to verify them and summarize your findings briefly.",
            st.project.name()
        ))
    }

    // ------------------------------------------------------------------
    // Files and search
    // ------------------------------------------------------------------

    pub async fn read_file(
        &self,
        relative_path: &str,
        start_line: i64,
        end_line: Option<i64>,
        max_answer_chars: i64,
    ) -> Result<String> {
        let st = self.current().await;
        let abs = st.project.resolve(relative_path)?;
        let text = fs::read_to_string(&abs)
            .with_context(|| format!("File not found or unreadable: {relative_path}"))?;
        let limit = max_chars(max_answer_chars);
        match render_read_file_range(&text, start_line, end_line, limit) {
            Ok(result) => Ok(result),
            Err(total) => bail!(
                "Content length {total} exceeds max_answer_chars={limit}. Read fewer lines or increase max_answer_chars."
            ),
        }
    }

    pub async fn create_text_file(&self, relative_path: &str, content: &str) -> Result<String> {
        let st = self.current().await;
        if st.project.is_read_only() {
            bail!("Project is read-only; cannot create or overwrite files");
        }
        let abs = st.project.resolve(relative_path)?;
        if abs.is_dir() {
            bail!("Path is a directory: {relative_path}");
        }
        let existed = abs.exists();
        if let Some(parent) = abs.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&abs, content)?;
        st.invalidate(&abs).await;
        let rel = st.project.rel(&abs);
        if existed {
            Ok(format!("File created: {rel}. Overwrote existing file."))
        } else {
            Ok(format!("File created: {rel}."))
        }
    }

    pub async fn list_dir(
        &self,
        relative_path: &str,
        recursive: bool,
        skip_ignored_files: bool,
        max_answer_chars: i64,
    ) -> Result<String> {
        let st = self.current().await;
        let p = &st.project;
        let entries_result =
            match collect_list_dir_entries(&st, relative_path, recursive, skip_ignored_files) {
                Some(entries) => Ok(entries),
                None => fsutil::list_dir(
                    &p.root,
                    relative_path,
                    recursive,
                    p.ignored(),
                    skip_ignored_files,
                ),
            };
        match entries_result {
            Ok(entries) => {
                let mut dirs = Vec::new();
                let mut files = Vec::new();
                for (path, is_dir) in entries {
                    if is_dir {
                        dirs.push(path);
                    } else {
                        files.push(path);
                    }
                }
                let limit = max_chars(max_answer_chars);
                Ok(format_list_dir(&dirs, &files, limit))
            }
            Err(e) => Ok(json!({"error": e.to_string(), "project_root": p.root}).to_string()),
        }
    }

    pub async fn find_file(
        &self,
        file_mask: &str,
        relative_path: &str,
        skip_ignored_files: bool,
    ) -> Result<String> {
        let st = self.current().await;
        let p = &st.project;
        if file_mask.trim().is_empty() {
            bail!("empty file mask");
        }
        if let Some((start, paths)) = collect_find_files(&st, relative_path, skip_ignored_files)? {
            let files = fsutil::filter_found_files(&p.root, &start, file_mask.trim(), &paths)?;
            return Ok(json!({"files": files}).to_string());
        }
        let rel = if relative_path.trim().is_empty() {
            "."
        } else {
            relative_path
        };
        let files = fsutil::find_files(&p.root, file_mask, rel, skip_ignored_files, p.ignored())?;
        Ok(json!({"files": files}).to_string())
    }

    pub async fn replace_content(
        &self,
        relative_path: &str,
        needle: &str,
        repl: &str,
        mode: &str,
        allow_multiple_occurrences: bool,
    ) -> Result<String> {
        let st = self.current().await;
        if st.project.is_read_only() {
            bail!("Project is read-only; cannot edit files");
        }
        let abs = st.project.resolve(relative_path)?;
        let text = fs::read_to_string(&abs)
            .with_context(|| format!("File not found or unreadable: {relative_path}"))?;
        let new_text = replace_text(&text, needle, repl, mode, allow_multiple_occurrences)?;
        fs::write(&abs, new_text)?;
        st.invalidate(&abs).await;
        Ok("OK".to_string())
    }

    pub async fn search_for_pattern(
        &self,
        pattern: &str,
        opts: SearchOpts<'_>,
        max_answer_chars: i64,
    ) -> Result<String> {
        let st = self.current().await;
        let p = &st.project;
        let hits = fsutil::search_pattern(&p.root, p.ignored(), pattern, &opts)?;
        Ok(format_search_hits(&hits, max_chars(max_answer_chars)))
    }

    // ------------------------------------------------------------------
    // Symbol queries
    // ------------------------------------------------------------------

    pub async fn get_symbols_overview(
        &self,
        relative_path: &str,
        depth: i32,
        max_answer_chars: i64,
    ) -> Result<String> {
        let st = self.current().await;
        ensure_supported_language_servers(&st.project)?;
        let p = &st.project;
        let abs = p.resolve(relative_path)?;
        if !abs.exists() {
            bail!("File or directory {relative_path} does not exist in the project.");
        }
        if abs.is_dir() {
            bail!("Expected a file path, but got a directory path: {relative_path}. ");
        }
        if !is_analyzable(&st, &abs) {
            bail!(
                "Cannot extract symbols from file {relative_path}. Active language servers: [{}]",
                active_language_servers_label(p)
            );
        }
        let nodes = st.document_symbols_file(&abs).await?;
        let effective_depth = if depth == -1 {
            if relative_path.ends_with(".java") || relative_path.ends_with(".kt") {
                1
            } else {
                0
            }
        } else {
            depth.max(0)
        };
        let limit = max_chars(max_answer_chars);
        if effective_depth == 0 {
            // Depth-0 is the default path: stream the grouped names
            // straight from the nodes (no Value tree) and fall back to
            // per-kind counts from the same buckets when over limit.
            // The old code rebuilt the identical depth-0 JSON a second
            // time here, behind a prefix that only made it longer.
            let groups = overview_depth0_buckets(&nodes);
            if let Some(s) = render_overview_depth0(&groups, "", limit) {
                return Ok(s);
            }
            return Ok(render_overview_counts(&groups));
        }
        let full = symbols::overview_json(&nodes, effective_depth);
        if within_limit(&full, limit) {
            return Ok(full);
        }
        let groups = overview_depth0_buckets(&nodes);
        if let Some(s) = render_overview_depth0(&groups, "Depth 0 overview:\n", limit) {
            return Ok(s);
        }
        Ok(render_overview_counts(&groups))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn find_symbol(
        &self,
        name_path_pattern: &str,
        depth: i32,
        relative_path: &str,
        include_body: bool,
        include_info: bool,
        include_kinds: &[u32],
        exclude_kinds: &[u32],
        substring_matching: bool,
        max_matches: i64,
        max_answer_chars: i64,
    ) -> Result<String> {
        let st = self.current().await;
        if name_path_pattern.trim().is_empty() {
            bail!("name_path must not be empty");
        }
        if max_matches == 0 {
            bail!("max_matches must be > 0 or equal to -1.");
        }
        let depth = if include_body { 0 } else { depth.max(0) };
        let files = collect_symbol_files(&st, relative_path)?;
        let file_symbols = load_symbol_files(&st, files, include_body).await?;
        if file_symbols.is_empty() {
            return Ok("[]".to_string());
        }

        let limit = max_chars(max_answer_chars);
        let mut output_items: Vec<Value> = Vec::new();
        let mut summary: Vec<(String, Vec<String>)> = Vec::new();
        let mut summary_index: HashMap<String, usize> = HashMap::new();
        let mut info_targets: Vec<(usize, PathBuf, u32, u32)> = Vec::new();
        // Pre-info serialized size ("[" + items + "," + "]") tracked per
        // item. Once it passes limit the answer is the shortened summary
        // (hover info can only add chars), so dict building — body slices
        // included — and hover lookups stop; the loop only completes
        // summary/match_count, which both fallbacks need.
        let mut full_buf = String::from("[");
        let mut est_chars: usize = 1;
        let mut over_limit = false;
        let mut match_count: i64 = 0;
        for fs in &file_symbols {
            let found = symbols::find_matching(
                &fs.nodes,
                name_path_pattern,
                substring_matching,
                include_kinds,
                exclude_kinds,
            );
            let text = fs.text.as_deref().unwrap_or("");
            // Line starts for body slicing, built once per file on first
            // body (was: a prefix scan per symbol via range_to_bytes).
            let mut starts: Option<Vec<usize>> = None;
            for f in found {
                match_count += 1;
                summary_push(&mut summary, &mut summary_index, &fs.rel, &f.name_path);
                if over_limit {
                    continue;
                }
                let dict = if include_body {
                    let s = starts.get_or_insert_with(|| edits::line_starts(text));
                    symbols::found_to_dict_with_starts(&f, &fs.rel, text, s, depth, include_body)
                } else {
                    symbols::found_to_dict(&f, &fs.rel, text, depth, include_body)
                };
                if include_info && !include_body {
                    info_targets.push((
                        output_items.len(),
                        fs.abs.clone(),
                        f.node.selection.start_line,
                        f.node.selection.start_char,
                    ));
                }
                let piece = dict.to_string();
                est_chars += piece.chars().count() + usize::from(!output_items.is_empty());
                if !output_items.is_empty() {
                    full_buf.push(',');
                }
                full_buf.push_str(&piece);
                output_items.push(dict);
                if est_chars + 1 > limit {
                    over_limit = true;
                }
            }
        }
        if max_matches > 0 && match_count > max_matches {
            let mut m = Map::new();
            for (rel, paths) in &summary {
                m.insert(rel.clone(), json!(paths));
            }
            bail!(
                "Matched {}>max_matches={} symbols.\n{}",
                match_count,
                max_matches,
                Value::Object(m)
            );
        }
        if !over_limit && info_targets.is_empty() {
            full_buf.push(']');
            return Ok(full_buf);
        }
        if !over_limit {
            for (idx, abs, line, ch) in info_targets {
                let text = fs::read_to_string(&abs).unwrap_or_default();
                if let Some(info) = hover_info(&st, &abs, &text, line, ch).await
                    && let Some(obj) = output_items.get_mut(idx).and_then(|v| v.as_object_mut())
                {
                    obj.insert("info".to_string(), json!(info));
                }
            }
            let full = Value::Array(output_items).to_string();
            if full.chars().count() <= limit {
                return Ok(full);
            }
        }
        let mut short_map = Map::new();
        for (rel, paths) in &summary {
            let short_paths: Vec<String> = paths
                .iter()
                .map(|p| p.trim_start_matches('/').to_string())
                .collect();
            short_map.insert(rel.clone(), json!(short_paths));
        }
        Ok(format!("Shortened result:\n{}", Value::Object(short_map)))
    }

    pub async fn find_referencing_symbols(
        &self,
        name_path: &str,
        relative_path: &str,
        include_kinds: &[u32],
        exclude_kinds: &[u32],
        max_answer_chars: i64,
    ) -> Result<String> {
        let st = self.current().await;
        if name_path.trim().is_empty() {
            bail!("name_path must not be empty");
        }
        let p = &st.project;
        let abs = p.resolve(relative_path)?;
        if !abs.exists() {
            bail!("File or directory {relative_path} does not exist in the project.");
        }
        if abs.is_dir() {
            bail!("relative_path must point to a file containing the symbol: {relative_path}");
        }
        let backend = refs::backend_from_env()?;
        let target = match backend {
            refs::RefsBackend::Native => {
                resolve_native_symbol(&st, &abs, name_path, &p.rel(&abs)).await?
            }
            refs::RefsBackend::Lsp => {
                resolve_unique_symbol(&st, &abs, name_path, &p.rel(&abs)).await?
            }
            refs::RefsBackend::Auto => {
                match resolve_native_symbol(&st, &abs, name_path, &p.rel(&abs)).await {
                    Ok(t) => t,
                    Err(e) => match resolve_unique_symbol(&st, &abs, name_path, &p.rel(&abs)).await
                    {
                        Ok(t) => t,
                        Err(_) => return Err(e),
                    },
                }
            }
        };
        let (locations, symbol_source) = match backend {
            refs::RefsBackend::Native => (
                native_reference_locations(&st, &target.name, &abs).await?,
                RefSymbolSource::Native,
            ),
            refs::RefsBackend::Lsp => (
                lsp_reference_locations(&st, &abs, relative_path, &target).await?,
                RefSymbolSource::Lsp,
            ),
            refs::RefsBackend::Auto => {
                if symbol_name_is_ambiguous(&st, &target.name, target.kind).await {
                    match lsp_reference_locations(&st, &abs, relative_path, &target).await {
                        Ok(locs) => (locs, RefSymbolSource::Lsp),
                        Err(_) => (
                            native_reference_locations(&st, &target.name, &abs).await?,
                            RefSymbolSource::Native,
                        ),
                    }
                } else {
                    (
                        native_reference_locations(&st, &target.name, &abs).await?,
                        RefSymbolSource::Native,
                    )
                }
            }
        };
        format_reference_locations(
            &st,
            &abs,
            locations,
            include_kinds,
            exclude_kinds,
            max_answer_chars,
            symbol_source,
        )
        .await
    }

    pub async fn find_implementations(
        &self,
        name_path: &str,
        relative_path: &str,
        include_info: bool,
        include_kinds: &[u32],
        exclude_kinds: &[u32],
        max_answer_chars: i64,
    ) -> Result<String> {
        let st = self.current().await;
        let p = &st.project;
        let abs = p.resolve(relative_path)?;
        if !abs.is_file() {
            bail!("relative_path must point to a file containing the symbol: {relative_path}");
        }
        let target = resolve_unique_symbol(&st, &abs, name_path, &p.rel(&abs)).await?;
        let text = fs::read_to_string(&abs)?;
        let lang = lsp::language_id_for_path(&abs)
            .ok_or_else(|| anyhow!("Unsupported file type: {relative_path}"))?;
        let client = st.lsp.client_for_path(&abs).await?;
        let locations = match client
            .implementations(
                &abs,
                lang,
                &text,
                target.selection.start_line,
                target.selection.start_char,
            )
            .await
        {
            Ok(v) => {
                let locs = normalize_locations(&v);
                if locs.is_empty() && (target.kind == 5 || target.kind == 11) {
                    match client
                        .type_hierarchy(
                            &abs,
                            lang,
                            &text,
                            target.selection.start_line,
                            target.selection.start_char,
                            "subtypes",
                        )
                        .await
                    {
                        Ok(th) => normalize_locations(&th),
                        Err(e) if is_method_not_found(&e) => Vec::new(),
                        Err(e) => {
                            return Err(e.context(format!(
                                "Type hierarchy fallback failed while finding implementations of '{name_path}'"
                            )));
                        }
                    }
                } else {
                    locs
                }
            }
            Err(e) if is_method_not_found(&e) => match client
                .type_hierarchy(
                    &abs,
                    lang,
                    &text,
                    target.selection.start_line,
                    target.selection.start_char,
                    "subtypes",
                )
                .await
            {
                Ok(th) => normalize_locations(&th),
                Err(th_err) => {
                    if is_method_not_found(&th_err) {
                        bail!(
                            "Language server for {lang} supports neither textDocument/implementation nor type hierarchy (prepareTypeHierarchy); cannot find implementations of '{name_path}'."
                        );
                    }
                    return Err(th_err.context(format!(
                        "Type hierarchy fallback failed while finding implementations of '{name_path}'"
                    )));
                }
            },
            Err(e) => return Err(e),
        };
        let limit = max_chars(max_answer_chars);
        let mut items: Vec<Value> = Vec::new();
        let mut seen: HashSet<(String, u32, u32)> = HashSet::new();
        let mut summary: Vec<(String, Vec<String>)> = Vec::new();
        let mut summary_index: HashMap<String, usize> = HashMap::new();
        // Hover info is deferred until the no-info size fits: info only
        // adds chars, so once the tracked size passes limit the answer
        // is the shortened summary and every hover would be discarded.
        // The loop then only completes summary (name paths still need
        // the per-file symbols), skipping object building and hovers.
        // Source text is read only for the no-symbol fallback and the
        // deferred hover pass, not once per location up front.
        let mut info_targets: Vec<(usize, PathBuf, u32, u32)> = Vec::new();
        let mut full_buf = String::from("[");
        let mut est_chars: usize = 1;
        let mut streamed: usize = 0;
        let mut over_limit = false;
        let canon_root = fs::canonicalize(&p.root).ok();
        let mut canon_cache: HashMap<PathBuf, Option<PathBuf>> = HashMap::new();
        let mut containing_cache: HashMap<PathBuf, Option<symbols::ContainingIndex>> =
            HashMap::new();
        for (loc_path, loc_range) in locations {
            let Some(loc_path) =
                canonical_within_root_cached(canon_root.as_deref(), &mut canon_cache, &loc_path)
            else {
                continue;
            };
            let rel = p.rel(&loc_path);
            if !seen.insert((rel.clone(), loc_range.start_line, loc_range.start_char)) {
                continue;
            }
            let nodes = st
                .document_symbols_file(&loc_path)
                .await
                .unwrap_or_default();
            let found = containing_cached(
                &mut containing_cache,
                &loc_path,
                &nodes,
                loc_range.start_line,
                loc_range.start_char,
            );
            let (np, kind, rng) = match found {
                Some(f) => {
                    if !include_kinds_ok(f.node.kind, include_kinds, exclude_kinds) {
                        continue;
                    }
                    (f.name_path.clone(), f.node.kind, f.node.range)
                }
                None => {
                    if !include_kinds_ok(1, include_kinds, exclude_kinds) {
                        continue;
                    }
                    let src_text = fs::read_to_string(&loc_path).unwrap_or_default();
                    let lines = edits::split_display_lines(&src_text);
                    (
                        loc_path
                            .file_stem()
                            .map(|s| s.to_string_lossy().to_string())
                            .unwrap_or_else(|| rel.clone()),
                        1u32,
                        LspRange {
                            start_line: 0,
                            start_char: 0,
                            end_line: lines.len().saturating_sub(1) as u32,
                            end_char: 0,
                        },
                    )
                }
            };
            summary_push(&mut summary, &mut summary_index, &rel, &np);
            if over_limit {
                continue;
            }
            let mut obj = Map::new();
            obj.insert("name_path".to_string(), json!(np));
            obj.insert("kind".to_string(), json!(symbols::symbol_kind_name(kind)));
            obj.insert("relative_path".to_string(), json!(rel));
            obj.insert(
                "body_location".to_string(),
                json!({"start_line": rng.start_line, "end_line": rng.end_line}),
            );
            let dict = Value::Object(obj);
            stream_result_piece(&mut full_buf, &mut est_chars, &mut streamed, &dict);
            if include_info {
                info_targets.push((
                    items.len(),
                    loc_path.clone(),
                    loc_range.start_line,
                    loc_range.start_char,
                ));
                items.push(dict);
            }
            if est_chars + 1 > limit {
                over_limit = true;
            }
        }
        if !over_limit && info_targets.is_empty() {
            full_buf.push(']');
            return Ok(full_buf);
        }
        if !over_limit {
            for (idx, loc_path, line, ch) in info_targets {
                let src_text = fs::read_to_string(&loc_path).unwrap_or_default();
                if let Some(info) = hover_info(&st, &loc_path, &src_text, line, ch).await
                    && let Some(obj) = items.get_mut(idx).and_then(|v| v.as_object_mut())
                {
                    obj.insert("info".to_string(), json!(info));
                }
            }
            let full = Value::Array(items).to_string();
            if full.chars().count() <= limit {
                return Ok(full);
            }
        }
        let mut short_map = Map::new();
        for (rel, paths) in &summary {
            short_map.insert(rel.clone(), json!(paths));
        }
        Ok(format!("Shortened result:\n{}", Value::Object(short_map)))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn find_type_hierarchy(
        &self,
        name_path: &str,
        relative_path: &str,
        direction: &str,
        include_info: bool,
        include_kinds: &[u32],
        exclude_kinds: &[u32],
        max_answer_chars: i64,
    ) -> Result<String> {
        let st = self.current().await;
        let p = &st.project;
        let abs = p.resolve(relative_path)?;
        if !abs.is_file() {
            bail!("relative_path must point to a file containing the symbol: {relative_path}");
        }
        if direction != "subtypes" && direction != "supertypes" {
            bail!("direction must be 'subtypes' or 'supertypes'");
        }
        let target = resolve_unique_symbol(&st, &abs, name_path, &p.rel(&abs)).await?;
        let text = fs::read_to_string(&abs)?;
        let lang = lsp::language_id_for_path(&abs)
            .ok_or_else(|| anyhow!("Unsupported file type: {relative_path}"))?;
        let client = st.lsp.client_for_path(&abs).await?;
        let feed = match client
            .type_hierarchy(
                &abs,
                lang,
                &text,
                target.selection.start_line,
                target.selection.start_char,
                direction,
            )
            .await
        {
            Ok(v) => v.as_array().cloned().unwrap_or_default(),
            Err(e) if is_method_not_found(&e) && direction == "subtypes" => {
                let locs_raw = client
                    .implementations(
                        &abs,
                        lang,
                        &text,
                        target.selection.start_line,
                        target.selection.start_char,
                    )
                    .await?;
                let mut items = Vec::new();
                let canon_root = fs::canonicalize(&p.root).ok();
                let mut canon_cache: HashMap<PathBuf, Option<PathBuf>> = HashMap::new();
                let mut containing_cache: HashMap<PathBuf, Option<symbols::ContainingIndex>> =
                    HashMap::new();
                for (path, rng) in normalize_locations(&locs_raw) {
                    let Some(path) = canonical_within_root_cached(
                        canon_root.as_deref(),
                        &mut canon_cache,
                        &path,
                    ) else {
                        continue;
                    };
                    let nodes = st.document_symbols_file(&path).await.unwrap_or_default();
                    if let Some(f) = containing_cached(
                        &mut containing_cache,
                        &path,
                        &nodes,
                        rng.start_line,
                        rng.start_char,
                    ) {
                        items.push(json!({
                            "uri": uri_for_path(&path),
                            "name": f.node.name,
                            "kind": f.node.kind,
                            "range": {
                                "start": {"line": f.node.range.start_line, "character": f.node.range.start_char},
                                "end": {"line": f.node.range.end_line, "character": f.node.range.end_char}
                            },
                            "selectionRange": {
                                "start": {"line": f.node.selection.start_line, "character": f.node.selection.start_char},
                                "end": {"line": f.node.selection.end_line, "character": f.node.selection.end_char}
                            }
                        }));
                    }
                }
                items
            }
            Err(e) => return Err(e),
        };
        let limit = max_chars(max_answer_chars);
        let mut items: Vec<Value> = Vec::new();
        // Same deferred-hover / early-cutoff pattern as
        // find_implementations: source text is read only in the hover
        // pass, and once the tracked no-info size passes limit the loop
        // only counts kind-passing items for the "Found N" fallback.
        let mut info_targets: Vec<(usize, PathBuf, u32, u32)> = Vec::new();
        let mut full_buf = String::from("[");
        let mut est_chars: usize = 1;
        let mut streamed: usize = 0;
        let mut over_limit = false;
        let mut count: usize = 0;
        let canon_root = fs::canonicalize(&p.root).ok();
        let mut canon_cache: HashMap<PathBuf, Option<PathBuf>> = HashMap::new();
        let mut containing_cache: HashMap<PathBuf, Option<symbols::ContainingIndex>> =
            HashMap::new();
        for item in feed {
            let Some(uri) = item.get("uri").and_then(|u| u.as_str()) else {
                continue;
            };
            let Some(path) = edits::uri_to_path(uri) else {
                continue;
            };
            let Some(path) =
                canonical_within_root_cached(canon_root.as_deref(), &mut canon_cache, &path)
            else {
                continue;
            };
            let rel = p.rel(&path);
            let name = item
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let item_kind = item.get("kind").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            let rng_val = item.get("range").or_else(|| item.get("selectionRange"));
            let rng = rng_val
                .map(|rv| LspRange {
                    start_line: rv
                        .pointer("/start/line")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as u32,
                    start_char: rv
                        .pointer("/start/character")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as u32,
                    end_line: rv
                        .pointer("/end/line")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as u32,
                    end_char: rv
                        .pointer("/end/character")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as u32,
                })
                .unwrap_or_default();
            let sel_start_line = item
                .pointer("/selectionRange/start/line")
                .and_then(|v| v.as_u64())
                .unwrap_or(rng.start_line as u64) as u32;
            let sel_start_char = item
                .pointer("/selectionRange/start/character")
                .and_then(|v| v.as_u64())
                .unwrap_or(rng.start_char as u64) as u32;
            let nodes = st.document_symbols_file(&path).await.unwrap_or_default();
            let found = containing_cached(
                &mut containing_cache,
                &path,
                &nodes,
                sel_start_line,
                sel_start_char,
            );
            let (np, kind, body_range) = match found {
                Some(f) => (f.name_path.clone(), f.node.kind, f.node.range),
                None => (name, item_kind, rng),
            };
            if !include_kinds_ok(kind, include_kinds, exclude_kinds) {
                continue;
            }
            count += 1;
            if over_limit {
                continue;
            }
            let mut obj = Map::new();
            obj.insert("name_path".to_string(), json!(np));
            obj.insert("kind".to_string(), json!(symbols::symbol_kind_name(kind)));
            obj.insert("relative_path".to_string(), json!(rel));
            obj.insert(
                "body_location".to_string(),
                json!({"start_line": body_range.start_line, "end_line": body_range.end_line}),
            );
            let dict = Value::Object(obj);
            stream_result_piece(&mut full_buf, &mut est_chars, &mut streamed, &dict);
            if include_info {
                info_targets.push((items.len(), path.clone(), sel_start_line, sel_start_char));
                items.push(dict);
            }
            if est_chars + 1 > limit {
                over_limit = true;
            }
        }
        if !over_limit && info_targets.is_empty() {
            full_buf.push(']');
            return Ok(full_buf);
        }
        if !over_limit {
            for (idx, path, line, ch) in info_targets {
                let src_text = fs::read_to_string(&path).unwrap_or_default();
                if let Some(info) = hover_info(&st, &path, &src_text, line, ch).await
                    && let Some(obj) = items.get_mut(idx).and_then(|v| v.as_object_mut())
                {
                    obj.insert("info".to_string(), json!(info));
                }
            }
            let full = Value::Array(items).to_string();
            if full.chars().count() <= limit {
                return Ok(full);
            }
        }
        Ok(format!("Found {count} related types."))
    }

    pub async fn find_declaration(
        &self,
        relative_path: &str,
        regex: &str,
        containing_symbol_name_path: Option<&str>,
        include_body: bool,
        include_info: bool,
    ) -> Result<String> {
        let st = self.current().await;
        let p = &st.project;
        let abs = p.resolve(relative_path)?;
        if !abs.is_file() {
            bail!("File not found: {relative_path}");
        }
        let text = fs::read_to_string(&abs)?;
        let pattern = format!("(?s)(?m){regex}");
        let re = Regex::new(&pattern).with_context(|| format!("Invalid regex: {regex}"))?;
        if re.captures_len() != 2 {
            bail!("regex must contain exactly one capture group");
        }
        let (search_text, base_byte) = if let Some(containing) = containing_symbol_name_path {
            let target = resolve_unique_symbol(&st, &abs, containing, &p.rel(&abs)).await?;
            let (s, e) = range_to_bytes(&text, &target.range);
            (text[s..e].to_string(), s)
        } else {
            (text.clone(), 0)
        };
        let caps: Vec<regex::Captures> = re.captures_iter(&search_text).collect();
        if caps.is_empty() {
            bail!("No match found for regex in {relative_path}");
        }
        if caps.len() > 1 {
            bail!(
                "Regex must match exactly once, but matched {} times; provide more context",
                caps.len()
            );
        }
        let cap_pos = caps[0]
            .get(1)
            .map(|m| m.start())
            .unwrap_or_else(|| caps[0].get(0).unwrap().start());
        let abs_byte = base_byte + cap_pos;
        let (line, character) = byte_to_position(&text, abs_byte);
        let lang = lsp::language_id_for_path(&abs)
            .ok_or_else(|| anyhow!("Unsupported file type: {relative_path}"))?;
        let client = st.lsp.client_for_path(&abs).await?;
        client.sync_document(&abs, lang, &text).await?;
        let params = json!({
            "textDocument": {"uri": uri_for_path(&abs)},
            "position": {"line": line, "character": character}
        });
        let has_declaration_provider = client
            .capabilities()
            .get("declarationProvider")
            .is_some_and(|v| !v.is_null() && v != &Value::Bool(false));
        let mut raw = Value::Null;
        if has_declaration_provider
            && let Ok(v) = client
                .request("textDocument/declaration", params.clone())
                .await
        {
            raw = v;
        }
        if normalize_locations(&raw).is_empty() {
            raw = client.request("textDocument/definition", params).await?;
        }
        let locations = normalize_locations(&raw);
        let Some((loc_path, loc_range)) = locations.into_iter().next() else {
            bail!(
                "No symbol declaration found at the location of the regex match. Location: {relative_path}:{line}:{character}."
            );
        };
        let Some(loc_path) = canonical_within_root(&p.root, &loc_path) else {
            bail!("Declaration is outside the project root");
        };
        let rel = p.rel(&loc_path);
        let src_text = fs::read_to_string(&loc_path).unwrap_or_default();
        let nodes = st
            .document_symbols_file(&loc_path)
            .await
            .unwrap_or_default();
        let all = symbols::all_symbols(&nodes);
        let mut chosen = all.iter().find(|f| {
            f.node.selection.start_line == loc_range.start_line
                && f.node.selection.start_char == loc_range.start_char
        });
        if chosen.is_none() {
            chosen = all.iter().find(|f| {
                let s = f.node.selection;
                (s.start_line, s.start_char) <= (loc_range.start_line, loc_range.start_char)
                    && (loc_range.start_line, loc_range.start_char) <= (s.end_line, s.end_char)
            });
        }
        let Some(f) = chosen else {
            bail!(
                "No symbol declaration found at the location of the regex match. Location: {relative_path}:{line}:{character}."
            );
        };
        let mut dict = symbols::found_to_dict(f, &rel, &src_text, 0, include_body);
        if include_info
            && !include_body
            && let Some(info) = hover_info(
                &st,
                &loc_path,
                &src_text,
                loc_range.start_line,
                loc_range.start_char,
            )
            .await
            && let Some(obj) = dict.as_object_mut()
        {
            obj.insert("info".to_string(), json!(info));
        }
        Ok(dict.to_string())
    }

    pub async fn get_diagnostics_for_file(
        &self,
        relative_path: &str,
        start_line: i64,
        end_line: i64,
        min_severity: i64,
        max_answer_chars: i64,
    ) -> Result<String> {
        validate_diagnostic_range(start_line, end_line, min_severity)?;
        let st = self.current().await;
        ensure_supported_language_servers(&st.project)?;
        let p = &st.project;
        let abs = p.resolve(relative_path)?;
        if !abs.is_file() {
            bail!("File not found: {relative_path}");
        }
        if !is_analyzable(&st, &abs) {
            bail!("No configured language server supports this file: {relative_path}");
        }
        let text = fs::read_to_string(&abs)?;
        let lang = lsp::language_id_for_path(&abs)
            .ok_or_else(|| anyhow!("Unsupported file type: {relative_path}"))?;
        let client = st.lsp.client_for_path(&abs).await?;
        let diags = client.diagnostics(&abs, lang, &text).await?;
        let nodes = st.document_symbols_file(&abs).await.unwrap_or_default();
        let owner_index = symbols::ContainingIndex::new(nodes.clone());
        let rel = p.rel(&abs);
        let mut root_map: Map<String, Value> = Map::new();
        for d in diags {
            let severity_num = d.get("severity").and_then(|v| v.as_u64()).unwrap_or(1) as i64;
            if severity_num > min_severity {
                continue;
            }
            let start_l = d
                .pointer("/range/start/line")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as i64;
            let start_c = d
                .pointer("/range/start/character")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u32;
            let end_l = d
                .pointer("/range/end/line")
                .and_then(|v| v.as_u64())
                .map(|v| v as i64)
                .unwrap_or(start_l);
            if !diagnostic_intersects_range(start_l, end_l, start_line, end_line) {
                continue;
            }
            let owner = match &owner_index {
                Some(index) => index.find_preferring_container(start_l.max(0) as u32, start_c),
                None => diagnostic_owner(&nodes, start_l.max(0) as u32, start_c),
            };
            let name_path = owner
                .map(|f| f.name_path)
                .unwrap_or_else(|| "<file>".to_string());
            let sev_name = match severity_num {
                1 => "Error",
                2 => "Warning",
                3 => "Information",
                4 => "Hint",
                _ => "Unknown",
            };
            let mut out = Map::new();
            out.insert(
                "message".to_string(),
                d.get("message").cloned().unwrap_or(json!("")),
            );
            out.insert(
                "range".to_string(),
                d.get("range").cloned().unwrap_or(Value::Null),
            );
            if let Some(code) = d.get("code") {
                out.insert("code".to_string(), code.clone());
            }
            if let Some(source) = d.get("source") {
                out.insert("source".to_string(), source.clone());
            }
            // nested maps: severity -> name_path -> [diagnostics]
            let sev_map = root_map
                .entry(sev_name.to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(sm) = sev_map.as_object_mut() {
                let np_val = sm
                    .entry(name_path)
                    .or_insert_with(|| Value::Array(Vec::new()));
                if let Some(arr) = np_val.as_array_mut() {
                    arr.push(Value::Object(out));
                }
            }
        }
        let mut top = Map::new();
        top.insert(rel, Value::Object(root_map));
        let full = Value::Object(top).to_string();
        let limit = max_chars(max_answer_chars);
        if full.chars().count() <= limit {
            return Ok(full);
        }
        Ok(format!(
            "Diagnostics result is {} characters (limit {limit}); narrow start_line/end_line or raise max_answer_chars.",
            full.chars().count()
        ))
    }

    // ------------------------------------------------------------------
    // Symbol edits
    // ------------------------------------------------------------------

    pub async fn replace_symbol_body(
        &self,
        name_path: &str,
        relative_path: &str,
        body: &str,
    ) -> Result<String> {
        let st = self.current().await;
        if st.project.is_read_only() {
            bail!("Project is read-only; cannot edit files");
        }
        let p = &st.project;
        if name_path.trim().is_empty() {
            bail!("name_path must not be empty");
        }
        let abs = p.resolve(relative_path)?;
        if !abs.is_file() {
            bail!("File not found: {relative_path}");
        }
        let target = resolve_unique_symbol(&st, &abs, name_path, &p.rel(&abs)).await?;
        let text = fs::read_to_string(&abs)?;
        let (s, e) = range_to_bytes(&text, &target.range);
        let new_body = body.trim();
        let new_text = format!("{}{}{}", &text[..s], new_body, &text[e..]);
        fs::write(&abs, new_text)?;
        st.invalidate(&abs).await;
        Ok("OK".to_string())
    }

    pub async fn insert_after_symbol(
        &self,
        name_path: &str,
        relative_path: &str,
        body: &str,
    ) -> Result<String> {
        let st = self.current().await;
        if st.project.is_read_only() {
            bail!("Project is read-only; cannot edit files");
        }
        let p = &st.project;
        if name_path.trim().is_empty() {
            bail!("name_path must not be empty");
        }
        let abs = p.resolve(relative_path)?;
        if !abs.is_file() {
            bail!("File not found: {relative_path}");
        }
        let target = resolve_unique_symbol(&st, &abs, name_path, &p.rel(&abs)).await?;
        let text = fs::read_to_string(&abs)?;
        let (sym_start, sym_end) = range_to_bytes(&text, &target.range);
        let sym_body = &text[sym_start..sym_end];
        if insert_after_symbol_not_allowed(sym_body, &target.name) {
            bail!(
                "Cannot insert after this symbol (not a function, class or method): {}. Consider using insert_before_symbol instead.",
                target.name_path
            );
        }
        let mut insertion = body.to_string();
        if !insertion.ends_with('\n') {
            insertion.push('\n');
        }
        let orig_leading = count_leading_newlines(&insertion);
        let trimmed_start = insertion.trim_start_matches(['\r', '\n']).to_string();
        let min_empty: usize = if is_neighbouring_definition_kind(target.kind) {
            1
        } else {
            0
        };
        let num_leading = min_empty.max(orig_leading);
        let body_trimmed_end = trimmed_start.trim_end_matches(['\r', '\n']).to_string();
        insertion = format!("{}{}\n", "\n".repeat(num_leading), body_trimmed_end);
        let line_after = target.range.end_line.saturating_add(1);
        let mut offset = position_to_byte(&text, line_after, 0);
        if offset > 0
            && offset <= text.len()
            && text.as_bytes().get(offset.wrapping_sub(1)) != Some(&b'\n')
            && offset == text.len()
        {
            insertion.insert(0, '\n');
        }
        if offset > text.len() {
            offset = text.len();
        }
        let new_text = format!("{}{}{}", &text[..offset], insertion, &text[offset..]);
        fs::write(&abs, new_text)?;
        st.invalidate(&abs).await;
        Ok("OK".to_string())
    }

    pub async fn insert_before_symbol(
        &self,
        name_path: &str,
        relative_path: &str,
        body: &str,
    ) -> Result<String> {
        let st = self.current().await;
        if st.project.is_read_only() {
            bail!("Project is read-only; cannot edit files");
        }
        let p = &st.project;
        if name_path.trim().is_empty() {
            bail!("name_path must not be empty");
        }
        let abs = p.resolve(relative_path)?;
        if !abs.is_file() {
            bail!("File not found: {relative_path}");
        }
        let target = resolve_unique_symbol(&st, &abs, name_path, &p.rel(&abs)).await?;
        let text = fs::read_to_string(&abs)?;
        let orig_trailing = count_trailing_newlines(body).saturating_sub(1);
        let mut insertion = format!("{}\n", body.trim_end());
        let min_trailing: usize = if is_neighbouring_definition_kind(target.kind) {
            1
        } else {
            0
        };
        let num_trailing = min_trailing.max(orig_trailing);
        insertion.push_str(&"\n".repeat(num_trailing));
        let offset = position_to_byte(&text, target.range.start_line, 0);
        let new_text = format!("{}{}{}", &text[..offset], insertion, &text[offset..]);
        fs::write(&abs, new_text)?;
        st.invalidate(&abs).await;
        Ok("OK".to_string())
    }

    pub async fn rename_symbol(
        &self,
        name_path: &str,
        relative_path: &str,
        new_name: &str,
    ) -> Result<String> {
        let st = self.current().await;
        if st.project.is_read_only() {
            bail!("Project is read-only; cannot edit files");
        }
        if new_name.trim().is_empty() {
            bail!("new_name must not be empty");
        }
        let p = &st.project;
        let abs = p.resolve(relative_path)?;
        if !abs.is_file() {
            bail!("File not found: {relative_path}");
        }
        let target = resolve_unique_symbol(&st, &abs, name_path, &p.rel(&abs)).await?;
        let text = fs::read_to_string(&abs)?;
        let lang = lsp::language_id_for_path(&abs)
            .ok_or_else(|| anyhow!("Unsupported file type: {relative_path}"))?;
        let client = st.lsp.client_for_path(&abs).await?;
        let edit = client
            .rename(
                &abs,
                lang,
                &text,
                target.selection.start_line,
                target.selection.start_char,
                new_name,
            )
            .await?;
        if edit.is_null() {
            bail!(
                "Language server for {} returned no rename edits for symbol '{name_path}'. The symbol might not support renaming.",
                lang
            );
        }
        let count = apply_workspace_edit(&p.root, &edit)?;
        if count == 0 {
            bail!(
                "Renaming symbol '{name_path}' to '{new_name}' resulted in no changes being applied; renaming may not be supported."
            );
        }
        st.clear_cache().await;
        Ok(format!(
            "Successfully renamed '{}' to '{}' ({} changes applied)",
            target.name_path, new_name, count
        ))
    }

    pub async fn safe_delete_symbol(
        &self,
        name_path_pattern: &str,
        relative_path: &str,
    ) -> Result<String> {
        let st = self.current().await;
        if st.project.is_read_only() {
            bail!("Project is read-only; cannot edit files");
        }
        let p = &st.project;
        let abs = p.resolve(relative_path)?;
        if !abs.is_file() {
            bail!("File not found: {relative_path}");
        }
        let target = resolve_unique_symbol(&st, &abs, name_path_pattern, &p.rel(&abs)).await?;
        let text = fs::read_to_string(&abs)?;
        let lang = lsp::language_id_for_path(&abs)
            .ok_or_else(|| anyhow!("Unsupported file type: {relative_path}"))?;
        let client = st.lsp.client_for_path(&abs).await?;
        let refs_raw = client
            .references(
                &abs,
                lang,
                &text,
                target.selection.start_line,
                target.selection.start_char,
            )
            .await?;
        let locations = normalize_locations(&refs_raw);
        let file_to_lines = group_reference_lines_by_file(
            locations,
            &p.root,
            &abs,
            target.selection.start_line,
            target.selection.start_char,
        );
        if !file_to_lines.is_empty() {
            let mut m = Map::new();
            for (f, lines) in file_to_lines {
                m.insert(f, json!(lines));
            }
            return Ok(format!(
                "Cannot delete, the symbol {} is referenced in: {}",
                target.name_path,
                Value::Object(m)
            ));
        }
        let (s, e) = range_to_bytes(&text, &target.range);
        let mut new_text = format!("{}{}", &text[..s], &text[e..]);
        // Remove empty lines immediately following the deleted range.
        let (line_start_byte, _) = {
            let line_idx = target.range.start_line as usize;
            let starts = edits::line_starts(&new_text);
            let st_byte = starts.get(line_idx).copied().unwrap_or(new_text.len());
            (st_byte, line_idx)
        };
        let mut offset = line_start_byte;
        loop {
            let rest = &new_text[offset..];
            if rest.is_empty() {
                break;
            }
            let Some(nl) = rest.find('\n') else {
                if rest.trim().is_empty() {
                    new_text.truncate(offset);
                }
                break;
            };
            let line = &rest[..nl];
            if line.trim().is_empty() {
                offset += nl + 1;
            } else {
                break;
            }
        }
        if offset > line_start_byte {
            new_text.replace_range(line_start_byte..offset, "");
        }
        fs::write(&abs, new_text)?;
        st.invalidate(&abs).await;
        Ok("OK".to_string())
    }

    // ------------------------------------------------------------------
    // replace_in_files
    // ------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub async fn replace_in_files(
        &self,
        needle: &str,
        repl: &str,
        mode: &str,
        relative_path: &str,
        paths_include_glob: &str,
        paths_exclude_glob: &str,
        dry_run: bool,
        occurrence_ids: Option<Vec<String>>,
        expected_count: i64,
        max_answer_chars: i64,
    ) -> Result<String> {
        let st = self.current().await;
        let p = &st.project;
        if mode != "literal" && mode != "regex" {
            bail!("Invalid mode '{mode}': expected 'literal' or 'regex'");
        }
        if needle.is_empty() {
            bail!("needle must not be empty");
        }
        if !dry_run && p.is_read_only() {
            bail!("Project is read-only; cannot edit files");
        }
        let regex = if mode == "regex" {
            Some(
                Regex::new(&format!("(?s)(?m){needle}"))
                    .with_context(|| format!("Invalid regex: {needle}"))?,
            )
        } else {
            None
        };
        let start_rel = if relative_path.trim().is_empty() {
            None
        } else {
            Some(relative_path.trim())
        };
        let include = if paths_include_glob.trim().is_empty() {
            None
        } else {
            Some(paths_include_glob.trim())
        };
        let exclude = if paths_exclude_glob.trim().is_empty() {
            None
        } else {
            Some(paths_exclude_glob.trim())
        };
        let walk_opts = WalkOpts {
            ignored_paths: p.ignored(),
            extensions: None,
            include_glob: include,
            exclude_glob: exclude,
        };
        let files = fsutil::walk_files(&p.root, start_rel, &walk_opts)?;
        let mut occurrences: Vec<Occurrence> = Vec::new();
        let mut contents: HashMap<String, String> = HashMap::new();
        for abs in files {
            let Ok(text) = fs::read_to_string(&abs) else {
                continue;
            };
            if text.contains('\0') {
                continue;
            }
            let rel = p.rel(&abs);
            let mut idx = 0usize;
            let content_digest = hash_text(&text);
            // Line starts shared by every occurrence position in this file,
            // built lazily on the first match (was: byte_to_position rescanned
            // the text prefix twice per occurrence).
            let mut starts: Option<Vec<usize>> = None;
            let mut byte_pos = |b: usize| {
                let s = starts.get_or_insert_with(|| edits::line_starts(&text));
                byte_to_position_with_starts(&text, s, b)
            };
            if let Some(re) = &regex {
                for caps in re.captures_iter(&text) {
                    let Some(m) = caps.get(0) else { continue };
                    let replacement = edits::expand_dollar_bang_repl(repl, &caps)?;
                    let id = format!(
                        "{rel}:{idx}@{:x}",
                        occurrence_digest(content_digest, m.start(), m.end())
                    );
                    let (sl, sc) = byte_pos(m.start());
                    let (el, ec) = byte_pos(m.end());
                    occurrences.push(Occurrence {
                        id,
                        rel: rel.clone(),
                        start: m.start(),
                        end: m.end(),
                        start_line: sl,
                        start_char: sc,
                        end_line: el,
                        end_char: ec,
                        matched: m.as_str().to_string(),
                        replacement,
                    });
                    idx += 1;
                }
            } else {
                for (start, matched) in text.match_indices(needle) {
                    let end = start + matched.len();
                    let id = format!(
                        "{rel}:{idx}@{:x}",
                        occurrence_digest(content_digest, start, end)
                    );
                    let (sl, sc) = byte_pos(start);
                    let (el, ec) = byte_pos(end);
                    occurrences.push(Occurrence {
                        id,
                        rel: rel.clone(),
                        start,
                        end,
                        start_line: sl,
                        start_char: sc,
                        end_line: el,
                        end_char: ec,
                        matched: matched.to_string(),
                        replacement: repl.to_string(),
                    });
                    idx += 1;
                }
            }
            if idx > 0 {
                contents.insert(rel, text);
            }
        }
        let selected: Vec<&Occurrence> = if let Some(ids) = &occurrence_ids {
            select_occurrences(&occurrences, ids)?
        } else {
            occurrences.iter().collect()
        };
        if expected_count >= 0 && selected.len() as i64 != expected_count {
            bail!(
                "Expected {expected_count} occurrence(s), but found {}. NO changes were applied.",
                selected.len()
            );
        }
        let affected_files: Vec<String> = {
            let mut v: Vec<String> = selected.iter().map(|o| o.rel.clone()).collect();
            v.sort();
            v.dedup();
            v
        };
        let header = format!(
            "Found {} occurrence(s) in {} file(s).",
            selected.len(),
            affected_files.len()
        );
        let limit = max_chars(max_answer_chars);
        let by_file = group_occurrences_by_file(&selected, &affected_files);
        if dry_run {
            // Stop building the preview (and the compact fallback) as
            // soon as they pass the limit instead of allocating the
            // whole text only to throw it away.
            if let Some(preview) = build_dry_run_preview(&header, &by_file, limit) {
                return Ok(preview);
            }
            if let Some(candidate) = build_compact_occurrence_list(&header, &selected, limit) {
                return Ok(candidate);
            }
            let mut counts = Map::new();
            for (path, occs) in &by_file {
                counts.insert(path.clone(), json!(occs.len()));
            }
            let candidate = format!(
                "{header}\nOccurrence counts per file:\n{}",
                Value::Object(counts)
            );
            if candidate.chars().count() <= limit {
                return Ok(candidate);
            }
            return Ok(header);
        }
        // Tüm dosyaların yeni içeriğini önce doğrula, sonra yaz.
        let mut prepared: Vec<(String, PathBuf, String, usize)> = Vec::new();
        for (path, occs) in &by_file {
            let abs = p.root.join(path);
            let Some(orig) = contents.get(path) else {
                continue;
            };
            let mut edits_bytes: Vec<(usize, usize, String)> = Vec::new();
            for o in occs {
                edits_bytes.push((o.start, o.end, o.replacement.clone()));
            }
            let updated = try_apply_byte_edits(orig, &edits_bytes).with_context(|| {
                format!("Invalid occurrence ranges for {path}; NO changes were applied")
            })?;
            prepared.push((path.clone(), abs, updated, occs.len()));
        }
        let mut replaced_counts: Vec<(String, usize)> = Vec::new();
        for (path, abs, new_contents, count) in prepared {
            fs::write(&abs, new_contents).with_context(|| format!("Failed to write {path}"))?;
            st.invalidate(&abs).await;
            replaced_counts.push((path, count));
        }
        let mut summary = format!(
            "Replaced {} occurrence(s) in {} file(s):",
            selected.len(),
            replaced_counts.len()
        );
        for (path, c) in replaced_counts {
            summary.push_str(&format!("\n  {path}: {c}"));
        }
        Ok(summary)
    }

    // ------------------------------------------------------------------
    // Memories
    // ------------------------------------------------------------------

    pub async fn write_memory(&self, memory_name: &str, content: &str) -> Result<String> {
        let st = self.current().await;
        st.project.write_memory(memory_name, content)?;
        let clean = Project::sanitize_memory_name(memory_name)?;
        Ok(format!("Memory {clean} written."))
    }

    pub async fn read_memory(&self, memory_name: &str) -> Result<String> {
        let st = self.current().await;
        st.project.read_memory(memory_name)
    }

    pub async fn list_memories(&self, topic: &str) -> Result<String> {
        let st = self.current().await;
        let (memories, read_only) = st.project.list_memories()?;
        let topic = topic.trim().trim_end_matches('/');
        let filter = |names: Vec<String>| -> Vec<String> {
            if topic.is_empty() {
                names
            } else {
                let prefix = format!("{topic}/");
                names
                    .into_iter()
                    .filter(|n| n == topic || n.starts_with(&prefix))
                    .collect()
            }
        };
        let memories = filter(memories);
        let read_only = filter(read_only);
        let mut m = Map::new();
        if !memories.is_empty() {
            m.insert("memories".to_string(), json!(memories));
        }
        if !read_only.is_empty() {
            m.insert("read_only_memories".to_string(), json!(read_only));
        }
        Ok(Value::Object(m).to_string())
    }

    pub async fn delete_memory(&self, memory_name: &str) -> Result<String> {
        let st = self.current().await;
        st.project.delete_memory(memory_name)?;
        let clean = Project::sanitize_memory_name(memory_name)?;
        Ok(format!("Memory {clean} deleted."))
    }

    pub async fn rename_memory(&self, old_name: &str, new_name: &str) -> Result<String> {
        let st = self.current().await;
        let old_clean = Project::sanitize_memory_name(old_name)?;
        let new_clean = Project::sanitize_memory_name(new_name)?;
        st.project.rename_memory(old_name, new_name)?;
        Ok(format!("Memory renamed from {old_clean} to {new_clean}."))
    }

    pub async fn edit_memory(
        &self,
        memory_name: &str,
        needle: &str,
        repl: &str,
        mode: &str,
        allow_multiple_occurrences: bool,
    ) -> Result<String> {
        let st = self.current().await;
        st.project
            .edit_memory(memory_name, needle, repl, mode, allow_multiple_occurrences)?;
        let clean = Project::sanitize_memory_name(memory_name)?;
        Ok(format!("Memory {clean} edited successfully."))
    }

    // ------------------------------------------------------------------
    // Shell
    // ------------------------------------------------------------------

    pub async fn execute_shell_command(
        &self,
        command: &str,
        cwd: Option<&str>,
        capture_stderr: bool,
        max_answer_chars: i64,
    ) -> Result<String> {
        self.execute_shell_command_timeout(
            command,
            cwd,
            capture_stderr,
            max_answer_chars,
            SHELL_TIMEOUT,
        )
        .await
    }

    async fn execute_shell_command_timeout(
        &self,
        command: &str,
        cwd: Option<&str>,
        capture_stderr: bool,
        max_answer_chars: i64,
        timeout: Duration,
    ) -> Result<String> {
        let st = self.current().await;
        let p = &st.project;
        if p.is_read_only() {
            bail!("Project is read-only; cannot execute shell commands");
        }
        let work_dir = match cwd {
            Some(c) if !c.trim().is_empty() => p.resolve(c.trim())?,
            _ => p.root.clone(),
        };
        if !work_dir.is_dir() {
            bail!("Working directory does not exist: {}", work_dir.display());
        }
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(command);
        cmd.current_dir(&work_dir);
        cmd.stdin(std::process::Stdio::null());
        cmd.stdout(std::process::Stdio::piped());
        if capture_stderr {
            cmd.stderr(std::process::Stdio::piped());
        } else {
            cmd.stderr(std::process::Stdio::null());
        }
        cmd.kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = cmd.spawn().context("Failed to execute shell command")?;
        let pid = child.id();
        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let run = async {
            let out_fut = read_limited(stdout_pipe, SHELL_OUTPUT_BYTE_LIMIT);
            let err_fut = read_limited(stderr_pipe, SHELL_OUTPUT_BYTE_LIMIT);
            let (out, err, status) = tokio::join!(out_fut, err_fut, child.wait());
            (out, err, status)
        };
        let ((out_bytes, out_capped), (err_bytes, err_capped), status) =
            match tokio::time::timeout(timeout, run).await {
                Ok(v) => v,
                Err(_) => {
                    kill_process_group(pid);
                    let _ = child.start_kill();
                    let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
                    bail!(
                        "Shell command timed out after {} seconds",
                        timeout.as_secs()
                    );
                }
            };
        let status = status.context("Failed to execute shell command")?;
        let stdout = String::from_utf8_lossy(&out_bytes).to_string();
        let stderr = if capture_stderr {
            Some(String::from_utf8_lossy(&err_bytes).to_string())
        } else {
            None
        };
        let return_code = status.code().unwrap_or(-1);
        Ok(format_shell_result(
            &stdout,
            stderr.as_deref(),
            return_code,
            &work_dir,
            out_capped || err_capped,
            max_chars(max_answer_chars),
        ))
    }
}

struct Occurrence {
    id: String,
    rel: String,
    start: usize,
    end: usize,
    start_line: u32,
    start_char: u32,
    end_line: u32,
    end_char: u32,
    matched: String,
    replacement: String,
}

/// Append `chunk` only while the running char count stays within
/// `limit`; returns false (without appending) when it would exceed.
fn push_limited(out: &mut String, chars: &mut usize, chunk: &str, limit: usize) -> bool {
    let n = if chunk.is_ascii() {
        chunk.len()
    } else {
        chunk.chars().count()
    };
    if *chars + n > limit {
        return false;
    }
    out.push_str(chunk);
    *chars += n;
    true
}

/// Full dry-run preview, or None as soon as it would exceed `limit`
/// chars. Building the whole preview first and discarding it past the
/// limit wasted most of the dry-run time on large match sets.
fn build_dry_run_preview(
    header: &str,
    by_file: &[(String, Vec<&Occurrence>)],
    limit: usize,
) -> Option<String> {
    let mut preview = format!(
        "{header} DRY RUN - no changes were applied.\nRe-issue with dry_run=False to replace all of them, or additionally pass occurrence_ids with the ids of the occurrences to replace."
    );
    let mut chars = preview.chars().count();
    if chars > limit {
        return None;
    }
    for (path, occs) in by_file {
        if !push_limited(
            &mut preview,
            &mut chars,
            &format!("\n\n{path} ({} occurrence(s)):", occs.len()),
            limit,
        ) {
            return None;
        }
        for o in occs {
            let location = if o.start_line == o.end_line {
                format!("line {}", o.start_line)
            } else {
                format!("lines {}-{}", o.start_line, o.end_line)
            };
            if !push_limited(
                &mut preview,
                &mut chars,
                &format!("\n  [{}] {location}", o.id),
                limit,
            ) {
                return None;
            }
            for l in o.matched.split('\n') {
                if !push_limited(&mut preview, &mut chars, "\n- ", limit)
                    || !push_limited(&mut preview, &mut chars, l, limit)
                {
                    return None;
                }
            }
            for l in o.replacement.split('\n') {
                if !push_limited(&mut preview, &mut chars, "\n+ ", limit)
                    || !push_limited(&mut preview, &mut chars, l, limit)
                {
                    return None;
                }
            }
        }
    }
    Some(preview)
}

/// Compact one-line-per-occurrence fallback; None as soon as it would
/// exceed `limit` chars (the caller then falls back to per-file counts).
fn build_compact_occurrence_list(
    header: &str,
    selected: &[&Occurrence],
    limit: usize,
) -> Option<String> {
    let mut out = header.to_string();
    let mut chars = out.chars().count();
    if chars > limit {
        return None;
    }
    for o in selected {
        if !push_limited(
            &mut out,
            &mut chars,
            &format!("\n  [{}] line {}", o.id, o.start_line),
            limit,
        ) {
            return None;
        }
    }
    Some(out)
}

fn group_occurrences_by_file<'a>(
    selected: &[&'a Occurrence],
    affected_files: &[String],
) -> Vec<(String, Vec<&'a Occurrence>)> {
    // One hash-indexed pass keeps the sorted file order and the in-file
    // occurrence order. Per-file filter scans were O(files x occurrences)
    // rescans of every large Occurrence struct.
    let mut groups: Vec<(String, Vec<&'a Occurrence>)> = affected_files
        .iter()
        .map(|p| (p.clone(), Vec::new()))
        .collect();
    let mut index: HashMap<&str, usize> = HashMap::with_capacity(groups.len());
    for (i, p) in affected_files.iter().enumerate() {
        index.insert(p.as_str(), i);
    }
    for o in selected {
        if let Some(&i) = index.get(o.rel.as_str()) {
            groups[i].1.push(o);
        }
    }
    groups
}

fn select_occurrences<'a>(
    occurrences: &'a [Occurrence],
    ids: &[String],
) -> Result<Vec<&'a Occurrence>> {
    // One hash index for all lookups: ids arrive in dry-run order, so a
    // per-id linear scan is O(ids x occurrences) string compares.
    let mut by_id: HashMap<&str, &Occurrence> = HashMap::with_capacity(occurrences.len());
    for o in occurrences {
        by_id.entry(o.id.as_str()).or_insert(o);
    }
    let mut chosen: Vec<&Occurrence> = Vec::new();
    let mut problems: Vec<String> = Vec::new();
    let mut seen_ids: HashSet<&str> = HashSet::new();
    for id in ids {
        if !seen_ids.insert(id.as_str()) {
            continue;
        }
        match by_id.get(id.as_str()) {
            Some(o) => chosen.push(o),
            None => problems.push(format!("{id}: unknown occurrence id")),
        }
    }
    if !problems.is_empty() {
        bail!(
            "{} of the given occurrence_ids could not be resolved - NO changes were applied:\n{}\nRe-run with dry_run=True to obtain current occurrence ids.",
            problems.len(),
            problems.join("\n")
        );
    }
    if chosen.is_empty() {
        bail!("No occurrences selected");
    }
    Ok(chosen)
}

fn hash_text(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

fn occurrence_digest(content_digest: u64, start: usize, end: usize) -> u64 {
    let mut hasher = DefaultHasher::new();
    content_digest.hash(&mut hasher);
    start.hash(&mut hasher);
    end.hash(&mut hasher);
    hasher.finish()
}

fn is_import_line(line: &str) -> bool {
    line.starts_with("import ")
        || line.starts_with("from ")
        || line.starts_with("use ")
        || line.starts_with("#include")
        || line.starts_with("require(")
}

fn include_kinds_ok(kind: u32, include_kinds: &[u32], exclude_kinds: &[u32]) -> bool {
    if !include_kinds.is_empty() && !include_kinds.contains(&kind) {
        return false;
    }
    if exclude_kinds.contains(&kind) {
        return false;
    }
    true
}

fn format_reference_context(lines: &[String], line: usize) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let start = line.saturating_sub(1);
    let end = (line + 1).min(lines.len().saturating_sub(1));
    let mut out = Vec::new();
    for i in start..=end {
        let prefix = if i == line { "  >" } else { "..." };
        out.push(format!(
            "{}{:>4}:{}",
            prefix,
            i,
            lines.get(i).map(|s| s.as_str()).unwrap_or("")
        ));
    }
    out.join("\n")
}

fn format_hit(hit: &fsutil::SearchHit) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let mut sep = "";
    for (ln, text) in &hit.context_before {
        let _ = write!(out, "{sep}...{ln:>4}:{text}");
        sep = "\n";
    }
    for (i, text) in hit.matched_lines.iter().enumerate() {
        let _ = write!(out, "{sep}  >{:>4}:{text}", hit.line + i);
        sep = "\n";
    }
    for (ln, text) in &hit.context_after {
        let _ = write!(out, "{sep}...{ln:>4}:{text}");
        sep = "\n";
    }
    out
}

/// Char count of `s` serialized as a JSON string (quotes included and
/// escapes expanded), matching serde_json exactly.
fn json_string_chars(s: &str) -> usize {
    if s.is_ascii() {
        let mut n = 2;
        for &b in s.as_bytes() {
            n += match b {
                b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 0x08 | 0x0c => 2,
                0x00..=0x1f => 6,
                _ => 1,
            };
        }
        return n;
    }
    let mut n = 2;
    for c in s.chars() {
        n += match c {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
            c if (c as u32) < 0x20 => 6,
            _ => 1,
        };
    }
    n
}

/// Append one result object to the streaming JSON array buffer,
/// tracking the exact serialized char count (est_chars starts at 1
/// for "["; the caller adds 1 for the closing "]") so the limit
/// cutoff decision is exact without serializing the whole array.
fn stream_result_piece(
    full_buf: &mut String,
    est_chars: &mut usize,
    streamed: &mut usize,
    dict: &Value,
) {
    let piece = dict.to_string();
    if *streamed > 0 {
        full_buf.push(',');
    }
    full_buf.push_str(&piece);
    *streamed += 1;
    *est_chars += piece.chars().count() + usize::from(*streamed > 1);
}

/// Append to the per-file summary (first-seen file order) via a hash
/// index instead of a linear scan per match.
fn summary_push(
    summary: &mut Vec<(String, Vec<String>)>,
    index: &mut HashMap<String, usize>,
    rel: &str,
    name_path: &str,
) {
    if let Some(&i) = index.get(rel) {
        summary[i].1.push(name_path.to_string());
    } else {
        index.insert(rel.to_string(), summary.len());
        summary.push((rel.to_string(), vec![name_path.to_string()]));
    }
}

fn within_limit(s: &str, limit: usize) -> bool {
    s.len() <= limit || s.chars().take(limit + 1).count() <= limit
}

fn push_json_string(out: &mut String, s: &str) {
    // Direct chunked escaping (same bytes as serde_json for a
    // string: quote/backslash and the named controls, \u00XX for
    // the other controls, multibyte UTF-8 copied raw) without an
    // intermediate serialized String per value.
    out.push('"');
    let mut start = 0usize;
    for (i, &b) in s.as_bytes().iter().enumerate() {
        let esc: &str = match b {
            b'"' => "\\\"",
            b'\\' => "\\\\",
            b'\n' => "\\n",
            b'\r' => "\\r",
            b'\t' => "\\t",
            0x08 => "\\b",
            0x0c => "\\f",
            0x00..=0x1f => {
                out.push_str(&s[start..i]);
                out.push_str(&format!("\\u{:04x}", b));
                start = i + 1;
                continue;
            }
            _ => continue,
        };
        out.push_str(&s[start..i]);
        out.push_str(esc);
        start = i + 1;
    }
    out.push_str(&s[start..]);
    out.push('"');
}

/// Render a list_dir result exactly as the old serde_json::Value build
/// did, but in one pass: per-entry serialized char counts are summed
/// once into prefix sums, the halving loop is simulated arithmetically
/// (each candidate's exact char count is O(1)), and only the winning
/// candidate is streamed into a single String.
fn format_list_dir(dirs: &[String], files: &[String], limit: usize) -> String {
    fn prefix_sums(items: &[String]) -> Vec<usize> {
        let mut pref = Vec::with_capacity(items.len() + 1);
        pref.push(0);
        for (i, s) in items.iter().enumerate() {
            let prev = pref[i];
            pref.push(prev + json_string_chars(s) + usize::from(i > 0));
        }
        pref
    }
    let dirs_pref = prefix_sums(dirs);
    let files_pref = prefix_sums(files);
    let total_dirs = dirs.len();
    let total_files = files.len();
    // ASCII skeletons; byte length == char count.
    const OPEN: &str = "{\"dirs\":[";
    const MID: &str = "],\"files\":[";
    let message = format!(
        "list_dir result truncated to fit max_answer_chars={limit} ({total_dirs} dirs, {total_files} files total). Use a narrower relative_path or raise max_answer_chars."
    );
    let truncated_tail = format!(
        "],\"truncated\":true,\"total_dirs\":{total_dirs},\"total_files\":{total_files},\"message\":"
    );
    let candidate_chars = |d_take: usize, f_take: usize, truncated: bool| -> usize {
        let mut n = OPEN.len() + dirs_pref[d_take] + MID.len() + files_pref[f_take];
        if truncated {
            n += truncated_tail.len() + json_string_chars(&message) + 1; // closing }
        } else {
            n += 2; // ]}
        }
        n
    };
    let total = total_dirs + total_files;
    let mut allow = total;
    let (d_take, f_take, truncated) = loop {
        let d_take = total_dirs.min(allow);
        let f_take = total_files.min(allow.saturating_sub(d_take));
        let truncated = d_take < total_dirs || f_take < total_files;
        if allow == 0 || candidate_chars(d_take, f_take, truncated) <= limit {
            break (d_take, f_take, truncated);
        }
        allow = if allow == 1 { 0 } else { allow / 2 };
    };
    let mut out = String::with_capacity(candidate_chars(d_take, f_take, truncated));
    out.push_str(OPEN);
    for (i, s) in dirs[..d_take].iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        push_json_string(&mut out, s);
    }
    out.push_str(MID);
    for (i, s) in files[..f_take].iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        push_json_string(&mut out, s);
    }
    if truncated {
        out.push_str(&truncated_tail);
        push_json_string(&mut out, &message);
        out.push('}');
    } else {
        out.push_str("]}");
    }
    out
}

/// Render search hits grouped by file (first-seen order), exactly as the
/// old serde_json::Value object did, but in one linear pass: a hash index
/// replaces per-hit linear scans, the JSON text is streamed into a single
/// String (no Value tree or clones), and the full text's char count is
/// tracked incrementally so formatting stops as soon as it exceeds
/// `limit` — only per-file counts and first lines are kept afterwards,
/// which is all the fallback renderings need.
fn format_search_hits(hits: &[fsutil::SearchHit], limit: usize) -> String {
    struct Group {
        path: String,
        blocks: Vec<String>,
        first: String,
        count: usize,
    }
    let mut groups: Vec<Group> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut full_chars = 2usize; // "{}"
    let mut overflow = false;
    for hit in hits {
        let idx = match index.get(&hit.path) {
            Some(&i) => i,
            None => {
                let i = groups.len();
                index.insert(hit.path.clone(), i);
                groups.push(Group {
                    path: hit.path.clone(),
                    blocks: Vec::new(),
                    first: format!(
                        "{:>4}:{}",
                        hit.line,
                        hit.matched_lines.first().map_or("", String::as_str)
                    ),
                    count: 0,
                });
                i
            }
        };
        let is_new_file = groups[idx].count == 0;
        groups[idx].count += 1;
        if overflow {
            continue;
        }
        let block = format_hit(hit);
        let block_chars = json_string_chars(&block);
        if is_new_file {
            full_chars += json_string_chars(&groups[idx].path) + 2 + block_chars;
            if groups.len() > 1 {
                full_chars += 1; // comma before this file's entry
            }
        } else {
            full_chars += 1 + block_chars; // comma before this block
        }
        groups[idx].blocks.push(block);
        if full_chars > limit {
            overflow = true;
            for g in &mut groups {
                g.blocks.clear();
            }
        }
    }
    if !overflow && full_chars <= limit {
        let mut out = String::with_capacity(full_chars);
        out.push('{');
        for (fi, g) in groups.iter().enumerate() {
            if fi > 0 {
                out.push(',');
            }
            push_json_string(&mut out, &g.path);
            out.push_str(":[");
            for (bi, b) in g.blocks.iter().enumerate() {
                if bi > 0 {
                    out.push(',');
                }
                push_json_string(&mut out, b);
            }
            out.push(']');
        }
        out.push('}');
        return out;
    }
    let mut candidate = String::from("Matched lines per file:\n{");
    for (fi, g) in groups.iter().enumerate() {
        if fi > 0 {
            candidate.push(',');
        }
        push_json_string(&mut candidate, &g.path);
        candidate.push(':');
        push_json_string(&mut candidate, &g.first);
    }
    candidate.push('}');
    if within_limit(&candidate, limit) {
        return candidate;
    }
    let mut candidate = String::from("Match counts per file:\n{");
    for (fi, g) in groups.iter().enumerate() {
        if fi > 0 {
            candidate.push(',');
        }
        push_json_string(&mut candidate, &g.path);
        candidate.push(':');
        candidate.push_str(&g.count.to_string());
    }
    candidate.push('}');
    if within_limit(&candidate, limit) {
        return candidate;
    }
    format!("Found {} matches in {} files.", hits.len(), groups.len())
}

struct RefKindGroup {
    kind: &'static str,
    items: Vec<usize>,
}

struct RefGroup {
    path: String,
    kinds: Vec<RefKindGroup>,
    kind_index: HashMap<&'static str, usize>,
    count: usize,
}

/// Accumulates one fallback tier while tracking its exact char count
/// (JSON escapes expanded) so rendering stops as soon as the tier
/// exceeds the limit instead of building it fully and rescanning it.
struct TierWriter {
    out: String,
    chars: usize,
    limit: usize,
    over: bool,
}

impl TierWriter {
    fn new(prefix: &str, limit: usize) -> Self {
        Self {
            out: String::from(prefix),
            chars: prefix.len(),
            limit,
            over: prefix.len() > limit,
        }
    }

    fn lit(&mut self, s: &str) -> bool {
        if self.over {
            return false;
        }
        self.chars += s.len();
        if self.chars > self.limit {
            self.over = true;
            return false;
        }
        self.out.push_str(s);
        true
    }

    fn json_str(&mut self, s: &str) -> bool {
        if self.over {
            return false;
        }
        self.chars += json_string_chars(s);
        if self.chars > self.limit {
            self.over = true;
            return false;
        }
        push_json_string(&mut self.out, s);
        true
    }

    fn num(&mut self, n: u64) -> bool {
        if self.over {
            return false;
        }
        let mut buf = [0u8; 20];
        let mut i = buf.len();
        let mut v = n;
        loop {
            i -= 1;
            buf[i] = b'0' + (v % 10) as u8;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        let digits = &buf[i..];
        self.chars += digits.len();
        if self.chars > self.limit {
            self.over = true;
            return false;
        }
        self.out.push_str(std::str::from_utf8(digits).unwrap());
        true
    }

    fn finish(self) -> Option<String> {
        if self.over { None } else { Some(self.out) }
    }
}

fn render_ref_tier(
    groups: &[RefGroup],
    items: &[RefItem],
    with_content: bool,
    prefix: &str,
    limit: usize,
) -> Option<String> {
    macro_rules! wtry {
        ($e:expr) => {
            if !$e {
                return None;
            }
        };
    }
    let mut w = TierWriter::new(prefix, limit);
    wtry!(w.lit("{"));
    for (fi, g) in groups.iter().enumerate() {
        if fi > 0 {
            wtry!(w.lit(","));
        }
        wtry!(w.json_str(&g.path));
        wtry!(w.lit(":{"));
        for (ki, kg) in g.kinds.iter().enumerate() {
            if ki > 0 {
                wtry!(w.lit(","));
            }
            wtry!(w.json_str(kg.kind));
            wtry!(w.lit(":["));
            for (ii, &idx) in kg.items.iter().enumerate() {
                let it = &items[idx];
                if ii > 0 {
                    wtry!(w.lit(","));
                }
                wtry!(w.lit("{\"name_path\":"));
                wtry!(w.json_str(&it.name_path));
                if with_content {
                    wtry!(w.lit(",\"body_location\":{\"start_line\":"));
                    wtry!(w.num(it.body_start as u64));
                    wtry!(w.lit(",\"end_line\":"));
                    wtry!(w.num(it.body_end as u64));
                    wtry!(w.lit("},\"content_around_reference\":"));
                    wtry!(w.json_str(&it.content));
                }
                wtry!(w.lit(",\"reference_line\":"));
                wtry!(w.num(it.reference_line as u64));
                wtry!(w.lit("}"));
            }
            wtry!(w.lit("]"));
        }
        wtry!(w.lit("}"));
    }
    wtry!(w.lit("}"));
    w.finish()
}

fn render_ref_counts(groups: &[RefGroup], prefix: &str, limit: usize) -> Option<String> {
    macro_rules! wtry {
        ($e:expr) => {
            if !$e {
                return None;
            }
        };
    }
    let mut w = TierWriter::new(prefix, limit);
    wtry!(w.lit("{"));
    for (fi, g) in groups.iter().enumerate() {
        if fi > 0 {
            wtry!(w.lit(","));
        }
        wtry!(w.json_str(&g.path));
        wtry!(w.lit(":"));
        wtry!(w.num(g.count as u64));
    }
    wtry!(w.lit("}"));
    w.finish()
}

/// Depth-0 overview buckets: non-low-level root names grouped by kind
/// name in first-seen order, borrowed from the nodes (no allocation per
/// symbol beyond the name lists themselves).
fn overview_depth0_buckets<'a>(
    roots: &'a [symbols::SymbolNode],
) -> Vec<(&'static str, Vec<&'a str>)> {
    let mut groups: Vec<(&'static str, Vec<&'a str>)> = Vec::new();
    let mut index: HashMap<&'static str, usize> = HashMap::new();
    for n in roots.iter().filter(|n| symbols::is_overview_root(n.kind)) {
        let kind = symbols::symbol_kind_name(n.kind);
        let i = match index.get(kind) {
            Some(&i) => i,
            None => {
                let i = groups.len();
                index.insert(kind, i);
                groups.push((kind, Vec::new()));
                i
            }
        };
        groups[i].1.push(&n.name);
    }
    groups
}

/// Render depth-0 overview buckets exactly as
/// `symbols::overview_json(roots, 0)` did (kind -> [names], first-seen
/// kind order), but streamed into one String with char counts tracked
/// during rendering: returns None as soon as `prefix` + JSON would
/// exceed `limit`, abandoning the rest instead of building a Value
/// tree, serializing it, and rescanning it with chars().count().
fn render_overview_depth0(
    groups: &[(&'static str, Vec<&str>)],
    prefix: &str,
    limit: usize,
) -> Option<String> {
    macro_rules! wtry {
        ($e:expr) => {
            if !$e {
                return None;
            }
        };
    }
    let mut w = TierWriter::new(prefix, limit);
    wtry!(w.lit("{"));
    for (gi, (kind, names)) in groups.iter().enumerate() {
        if gi > 0 {
            wtry!(w.lit(","));
        }
        wtry!(w.json_str(kind));
        wtry!(w.lit(":["));
        for (ni, name) in names.iter().enumerate() {
            if ni > 0 {
                wtry!(w.lit(","));
            }
            wtry!(w.json_str(name));
        }
        wtry!(w.lit("]"));
    }
    wtry!(w.lit("}"));
    w.finish()
}

/// "Symbol counts by kind" fallback rendered from the depth-0 buckets
/// (same first-seen kind order and JSON shape as the old Value build),
/// with no per-symbol key allocation.
fn render_overview_counts(groups: &[(&'static str, Vec<&str>)]) -> String {
    macro_rules! wtry {
        ($e:expr) => {
            if !$e {
                return String::new();
            }
        };
    }
    let mut w = TierWriter::new("Symbol counts by kind:\n", usize::MAX);
    wtry!(w.lit("{"));
    for (gi, (kind, names)) in groups.iter().enumerate() {
        if gi > 0 {
            wtry!(w.lit(","));
        }
        wtry!(w.json_str(kind));
        wtry!(w.lit(":"));
        wtry!(w.num(names.len() as u64));
    }
    wtry!(w.lit("}"));
    w.finish().unwrap_or_default()
}

/// Render reference items grouped by file then kind (first-seen order
/// at both levels), exactly as the old serde_json::Value pipeline did,
/// but in linear time with hash indexes, a single streamed String, and
/// char counts tracked during rendering so an over-limit tier is
/// abandoned early and only the next tier is rendered.
fn format_reference_items(items: &[RefItem], limit: usize) -> String {
    let mut groups: Vec<RefGroup> = Vec::new();
    let mut file_index: HashMap<&str, usize> = HashMap::new();
    for (i, it) in items.iter().enumerate() {
        let fi = match file_index.get(it.relative_path.as_str()) {
            Some(&x) => x,
            None => {
                let x = groups.len();
                file_index.insert(it.relative_path.as_str(), x);
                groups.push(RefGroup {
                    path: it.relative_path.clone(),
                    kinds: Vec::new(),
                    kind_index: HashMap::new(),
                    count: 0,
                });
                x
            }
        };
        groups[fi].count += 1;
        let ki = match groups[fi].kind_index.get(&it.kind) {
            Some(&x) => x,
            None => {
                let x = groups[fi].kinds.len();
                groups[fi].kind_index.insert(it.kind, x);
                groups[fi].kinds.push(RefKindGroup {
                    kind: it.kind,
                    items: Vec::new(),
                });
                x
            }
        };
        groups[fi].kinds[ki].items.push(i);
    }
    if let Some(s) = render_ref_tier(&groups, items, true, "", limit) {
        return s;
    }
    let prefix = "References without surrounding lines:\n";
    if let Some(s) = render_ref_tier(&groups, items, false, prefix, limit) {
        return s;
    }
    let prefix = "Reference counts per file:\n";
    if let Some(s) = render_ref_counts(&groups, prefix, limit) {
        return s;
    }
    format!("Found {} references.", items.len())
}
fn count_leading_newlines(text: &str) -> usize {
    let mut count = 0usize;
    for ch in text.chars() {
        match ch {
            '\n' => count += 1,
            '\r' => continue,
            _ => break,
        }
    }
    count
}

fn count_trailing_newlines(text: &str) -> usize {
    count_leading_newlines(&text.chars().rev().collect::<String>())
}

fn is_neighbouring_definition_kind(kind: u32) -> bool {
    matches!(kind, 5 | 6 | 11 | 12 | 23)
}

fn is_method_not_found(err: &anyhow::Error) -> bool {
    let msg = format!("{err:#}").to_lowercase();
    msg.contains("-32601") || msg.contains("unhandled method") || msg.contains("method not found")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::await_holding_lock)]
    use super::*;

    fn test_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "serena-engine-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn canonical_within_root_rejects_escapes() {
        let base = test_temp_dir("contain");
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        let inside = root.join("ok.txt");
        let outside = base.join("outside.txt");
        fs::write(&inside, "x").unwrap();
        fs::write(&outside, "y").unwrap();
        assert_eq!(
            canonical_within_root(&root, &inside),
            Some(fs::canonicalize(&inside).unwrap())
        );
        assert!(canonical_within_root(&root, &outside).is_none());
        assert!(canonical_within_root(&root, &root.join("../outside.txt")).is_none());
        #[cfg(unix)]
        {
            let link = root.join("link.txt");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            assert!(canonical_within_root(&root, &link).is_none());
        }
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn canonical_within_root_cached_matches_single_and_caches() {
        let base = test_temp_dir("containcached");
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        let inside = root.join("ok.txt");
        let inside2 = root.join("ok2.txt");
        let outside = base.join("outside.txt");
        fs::write(&inside, "x").unwrap();
        fs::write(&inside2, "y").unwrap();
        fs::write(&outside, "z").unwrap();
        #[cfg(unix)]
        let link = {
            let l = root.join("link.txt");
            std::os::unix::fs::symlink(&outside, &l).unwrap();
            l
        };
        let missing = root.join("missing.txt");
        let seq: Vec<PathBuf> = vec![
            inside.clone(),
            outside.clone(),
            inside.clone(),
            missing.clone(),
            inside2.clone(),
            root.join("../outside.txt"),
        ];
        #[cfg(unix)]
        let seq: Vec<PathBuf> = seq
            .into_iter()
            .chain([link.clone(), inside.clone()])
            .collect();
        let canon_root = fs::canonicalize(&root).ok();
        let mut cache: HashMap<PathBuf, Option<PathBuf>> = HashMap::new();
        for path in &seq {
            assert_eq!(
                canonical_within_root_cached(canon_root.as_deref(), &mut cache, path),
                canonical_within_root(&root, path),
                "cached yol tekil yolla ayni olmali: {path:?}"
            );
        }
        // Her farkli ham yol bir kez onbellekte; tekrarlar yeni girdi acmaz.
        let distinct: std::collections::HashSet<&PathBuf> = seq.iter().collect();
        assert_eq!(cache.len(), distinct.len());
        assert!(canonical_within_root_cached(None, &mut cache, &inside).is_none());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn normalize_locations_prefers_selection_range() {
        let raw = json!([{
            "uri": "file:///tmp/x.ts",
            "range": {"start": {"line": 1, "character": 0}, "end": {"line": 5, "character": 1}},
            "selectionRange": {"start": {"line": 1, "character": 10}, "end": {"line": 1, "character": 15}}
        }]);
        let locs = normalize_locations(&raw);
        assert_eq!(locs.len(), 1);
        assert_eq!(locs[0].1.start_line, 1);
        assert_eq!(locs[0].1.start_char, 10);
        assert_eq!(locs[0].1.end_char, 15);
    }

    #[test]
    fn diagnostic_owner_prefers_container_symbols() {
        let nodes = symbols::parse_document_symbols(&json!([
            {
                "name": "Foo",
                "kind": 5,
                "range": {"start": {"line": 0, "character": 0}, "end": {"line": 9, "character": 1}},
                "selectionRange": {"start": {"line": 0, "character": 6}, "end": {"line": 0, "character": 9}},
                "children": [
                    {
                        "name": "v",
                        "kind": 13,
                        "range": {"start": {"line": 2, "character": 4}, "end": {"line": 2, "character": 10}},
                        "selectionRange": {"start": {"line": 2, "character": 4}, "end": {"line": 2, "character": 5}}
                    }
                ]
            },
            {
                "name": "top_var",
                "kind": 13,
                "range": {"start": {"line": 12, "character": 0}, "end": {"line": 12, "character": 7}},
                "selectionRange": {"start": {"line": 12, "character": 0}, "end": {"line": 12, "character": 7}}
            }
        ]));
        assert_eq!(diagnostic_owner(&nodes, 2, 5).unwrap().name_path, "Foo");
        assert_eq!(
            diagnostic_owner(&nodes, 12, 2).unwrap().name_path,
            "top_var"
        );
        assert!(diagnostic_owner(&nodes, 20, 0).is_none());
    }

    #[test]
    fn diagnostic_range_validation_and_intersection() {
        assert!(validate_diagnostic_range(0, -1, 4).is_ok());
        assert!(validate_diagnostic_range(0, 3, 1).is_ok());
        assert!(validate_diagnostic_range(-1, -1, 4).is_err());
        assert!(validate_diagnostic_range(5, 4, 4).is_err());
        assert!(validate_diagnostic_range(0, -1, 0).is_err());
        assert!(validate_diagnostic_range(0, -1, 5).is_err());

        // Değişkenin aralığı istenen satır aralığıyla kesişiyorsa dâhil edilir.
        assert!(diagnostic_intersects_range(5, 6, 4, 5));
        assert!(diagnostic_intersects_range(5, 8, 6, 6));
        assert!(!diagnostic_intersects_range(3, 4, 5, 6));
        assert!(!diagnostic_intersects_range(7, 8, 5, 6));
        // Ters tanılama aralığı normalize edilir.
        assert!(diagnostic_intersects_range(6, 5, 5, 5));
        assert!(diagnostic_intersects_range(0, 1, 0, -1));
    }

    #[tokio::test]
    async fn native_references_are_limited_to_target_language_family() {
        let root = test_temp_dir("native-ref-lang");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("test")).unwrap();
        fs::create_dir_all(root.join("server")).unwrap();
        fs::write(
            root.join("src/format.ts"),
            "export function money(v: number): number {\n  return v;\n}\nexport const alias = money(1);\n",
        )
        .unwrap();
        fs::write(
            root.join("test/format.test.cjs"),
            "const { money } = require(\"../src/format.ts\");\nmoney(2);\n",
        )
        .unwrap();
        fs::write(
            root.join("server/pdf.py"),
            "def money(v):\n    return v\nmoney(3)\n",
        )
        .unwrap();
        let engine = Engine::new(&root, root.clone()).unwrap();
        let st = engine.current().await;
        let target = root.join("src/format.ts");
        let locs = native_reference_locations(&st, "money", &target)
            .await
            .unwrap();
        assert!(locs.iter().any(|(p, _)| p.ends_with("format.ts")));
        assert!(locs.iter().any(|(p, _)| p.ends_with("format.test.cjs")));
        assert!(
            locs.iter()
                .all(|(p, _)| p.extension().and_then(|e| e.to_str()) != Some("py")),
            "Python eş adlı fonksiyon referans sayılmamalı: {locs:?}"
        );
        engine.shutdown().await;
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn native_references_keep_unsupported_extension_target() {
        let root = test_temp_dir("native-ref-unsupported-target");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("server")).unwrap();
        fs::write(
            root.join("src/format.ts"),
            "export function money(v: number): number {\n  return v;\n}\n",
        )
        .unwrap();
        fs::write(
            root.join("server/pdf.py"),
            "def money(v):\n    return v\nmoney(3)\n",
        )
        .unwrap();
        let engine = Engine::new(&root, root.clone()).unwrap();
        let st = engine.current().await;
        let target = root.join("docs/notes.md");
        let locs = native_reference_locations(&st, "money", &target)
            .await
            .unwrap();
        assert!(
            locs.iter().any(|(p, _)| p.ends_with("format.ts")),
            "desteklenmeyen hedefte referanslar boşalmamalı: {locs:?}"
        );
        assert!(locs.iter().any(|(p, _)| p.ends_with("pdf.py")), "{locs:?}");
        engine.shutdown().await;
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn diagnostics_rejects_invalid_arguments() {
        let root = test_temp_dir("diagargs");
        let engine = Engine::new(&root, root.clone()).unwrap();
        let err = engine
            .get_diagnostics_for_file("x.ts", -1, -1, 4, -1)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("start_line"), "{err:#}");
        let err = engine
            .get_diagnostics_for_file("x.ts", 5, 4, 4, -1)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("end_line"), "{err:#}");
        let err = engine
            .get_diagnostics_for_file("x.ts", 0, -1, 0, -1)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("min_severity"), "{err:#}");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn insert_after_rejects_non_definition_symbols() {
        assert!(insert_after_symbol_not_allowed("x", "x"));
        assert!(insert_after_symbol_not_allowed(" x \n", "x"));
        assert!(!insert_after_symbol_not_allowed("fn foo() {}", "foo"));
        assert!(!insert_after_symbol_not_allowed("class Foo {}", "Foo"));
    }

    #[tokio::test]
    async fn unsupported_configured_language_servers_do_not_enable_all_languages() {
        let root = test_temp_dir("unsupported");
        fs::create_dir_all(root.join(".serena")).unwrap();
        fs::write(
            root.join(".serena/project.yml"),
            "project_name: test\nlanguage_servers:\n  - php\n",
        )
        .unwrap();
        fs::write(root.join("main.rs"), "fn main() {}\n").unwrap();
        let project = Project::load(&root).unwrap();
        assert!(active_families(&project).is_empty());
        let engine = Engine::new(&root, root.clone()).unwrap();
        let err = engine
            .find_symbol("main", 0, "", false, false, &[], &[], false, -1, -1)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("No supported language server configured"),
            "{err:#}"
        );
        let config = engine.get_current_config().await.unwrap();
        assert!(
            config.contains("Configured language servers: php"),
            "{config}"
        );
        assert!(!config.contains("rust ->"), "{config}");
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn list_dir_truncates_to_max_answer_chars() {
        let root = test_temp_dir("listdir-limit");
        for i in 0..30 {
            fs::write(root.join(format!("file_{i:02}.txt")), "x").unwrap();
        }
        let engine = Engine::new(&root, root.clone()).unwrap();
        let full = engine.list_dir(".", false, true, -1).await.unwrap();
        assert!(full.contains("file_00.txt"), "{full}");
        let short = engine.list_dir(".", false, true, 160).await.unwrap();
        assert!(short.chars().count() <= 400, "{short}");
        assert!(short.contains("truncated"), "{short}");
        let v: Value = serde_json::from_str(&short).unwrap();
        assert_eq!(v["total_files"], 30);
        assert_eq!(v["files"].as_array().unwrap().len(), 0);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn format_list_dir_matches_old_serde_build() {
        fn old(dirs: &[String], files: &[String], limit: usize) -> String {
            let total_dirs = dirs.len();
            let total_files = files.len();
            let build = |allow: usize| -> String {
                let d_take = total_dirs.min(allow);
                let f_take = total_files.min(allow.saturating_sub(d_take));
                let truncated = d_take < total_dirs || f_take < total_files;
                let mut obj = Map::new();
                obj.insert("dirs".to_string(), json!(dirs[..d_take]));
                obj.insert("files".to_string(), json!(files[..f_take]));
                if truncated {
                    obj.insert("truncated".to_string(), json!(true));
                    obj.insert("total_dirs".to_string(), json!(total_dirs));
                    obj.insert("total_files".to_string(), json!(total_files));
                    obj.insert(
                        "message".to_string(),
                        json!(format!(
                            "list_dir result truncated to fit max_answer_chars={limit} ({total_dirs} dirs, {total_files} files total). Use a narrower relative_path or raise max_answer_chars."
                        )),
                    );
                }
                Value::Object(obj).to_string()
            };
            let mut allow = total_dirs + total_files;
            loop {
                let candidate = build(allow);
                if allow == 0 || candidate.chars().count() <= limit {
                    return candidate;
                }
                allow = if allow == 1 { 0 } else { allow / 2 };
            }
        }
        let many_files: Vec<String> = (0..300).map(|i| format!("file_{i:03}.txt")).collect();
        let many_dirs: Vec<String> = (0..40).map(|i| format!("dir_{i:02}")).collect();
        let cases: Vec<(Vec<String>, Vec<String>)> = vec![
            (vec![], vec![]),
            (vec![], vec!["a.txt".to_string()]),
            (vec!["onlydir".to_string()], vec![]),
            (
                vec!["d1".to_string(), "d2".to_string()],
                vec!["f1.txt".to_string()],
            ),
            (
                vec!["Türkçe-dizin".to_string(), "emoji-\u{1f600}".to_string()],
                vec![
                    "quote\"file.txt".to_string(),
                    "back\\slash.txt".to_string(),
                    "ctl\u{1}char.txt".to_string(),
                    "new\nline.txt".to_string(),
                ],
            ),
            (many_dirs.clone(), many_files.clone()),
            (vec![], many_files.clone()),
            (many_dirs, vec![]),
        ];
        for (dirs, files) in &cases {
            let full_chars = old(dirs, files, usize::MAX).chars().count();
            for limit in [
                0usize,
                1,
                10,
                160,
                200,
                500,
                2000,
                full_chars.saturating_sub(1),
                full_chars,
                full_chars + 1,
                usize::MAX,
            ] {
                assert_eq!(
                    format_list_dir(dirs, files, limit),
                    old(dirs, files, limit),
                    "dirs={} files={} limit={limit}",
                    dirs.len(),
                    files.len()
                );
            }
        }
    }

    #[tokio::test]
    async fn replace_in_files_rejects_unknown_regex_group() {
        let root = test_temp_dir("rif-group");
        let file = root.join("a.txt");
        fs::write(&file, "foo bar\n").unwrap();
        let engine = Engine::new(&root, root.clone()).unwrap();
        let err = engine
            .replace_in_files("(foo)", "$!2", "regex", "", "", "", false, None, -1, -1)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("$!2"), "{err:#}");
        assert_eq!(fs::read_to_string(&file).unwrap(), "foo bar\n");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn dry_run_preview_limits_by_chars_not_bytes() {
        let mk = |id: &str, sl: u32, el: u32, matched: &str, repl: &str| Occurrence {
            id: id.to_string(),
            rel: "a.ts".to_string(),
            start: 0,
            end: 3,
            start_line: sl,
            start_char: 0,
            end_line: el,
            end_char: 3,
            matched: matched.to_string(),
            replacement: repl.to_string(),
        };
        // é is 2 bytes but 1 char: limits count chars, so a preview
        // whose byte length exceeds the limit still fits.
        let occs = [
            mk("a:0@1", 0, 0, "éé", "x\ny"),
            mk("a:1@2", 2, 4, "foo", "bar"),
        ];
        let by_file = vec![("a.ts".to_string(), occs.iter().collect::<Vec<_>>())];
        let header = "Found 2 occurrence(s) in 1 file(s).";
        let full = build_dry_run_preview(header, &by_file, usize::MAX).unwrap();
        let expected = format!(
            "{header} DRY RUN - no changes were applied.\nRe-issue with dry_run=False to replace all of them, or additionally pass occurrence_ids with the ids of the occurrences to replace.\n\na.ts (2 occurrence(s)):\n  [a:0@1] line 0\n- éé\n+ x\n+ y\n  [a:1@2] lines 2-4\n- foo\n+ bar"
        );
        assert_eq!(full, expected);
        let nchars = full.chars().count();
        assert!(
            full.len() > nchars,
            "unicode fixture must differ in bytes/chars"
        );
        assert_eq!(
            build_dry_run_preview(header, &by_file, nchars).as_deref(),
            Some(expected.as_str())
        );
        assert_eq!(build_dry_run_preview(header, &by_file, nchars - 1), None);
        // Compact fallback: exact boundary behaviour too.
        let refs: Vec<&Occurrence> = occs.iter().collect();
        let compact = build_compact_occurrence_list(header, &refs, usize::MAX).unwrap();
        assert_eq!(
            compact,
            format!("{header}\n  [a:0@1] line 0\n  [a:1@2] line 2")
        );
        let cn = compact.chars().count();
        assert_eq!(
            build_compact_occurrence_list(header, &refs, cn).as_deref(),
            Some(compact.as_str())
        );
        assert_eq!(build_compact_occurrence_list(header, &refs, cn - 1), None);
        // Header alone over the limit: both degrade to None immediately.
        assert_eq!(build_dry_run_preview(header, &by_file, 1), None);
        assert_eq!(build_compact_occurrence_list(header, &refs, 1), None);
    }

    #[tokio::test]
    async fn replace_in_files_dry_run_tiny_limit_returns_header_only() {
        let root = test_temp_dir("rifdrylimit");
        fs::write(root.join("a.txt"), "foo foo foo\n").unwrap();
        let engine = Engine::new(&root, root.clone()).unwrap();
        let out = engine
            .replace_in_files("foo", "bar", "literal", "", "", "", true, None, -1, 5)
            .await
            .unwrap();
        assert_eq!(out, "Found 3 occurrence(s) in 1 file(s).");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn group_occurrences_by_file_preserves_sorted_file_and_in_file_order() {
        let mk = |id: &str, rel: &str| Occurrence {
            id: id.to_string(),
            rel: rel.to_string(),
            start: 0,
            end: 3,
            start_line: 0,
            start_char: 0,
            end_line: 0,
            end_char: 3,
            matched: "foo".to_string(),
            replacement: "bar".to_string(),
        };
        let occs: Vec<Occurrence> = [
            mk("b0", "b.ts"),
            mk("a0", "a.ts"),
            mk("b1", "b.ts"),
            mk("c0", "c.ts"),
            mk("a1", "a.ts"),
        ]
        .into_iter()
        .collect();
        let selected: Vec<&Occurrence> = occs.iter().collect();
        let affected: Vec<String> = ["a.ts", "b.ts", "c.ts", "d.ts"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let groups = group_occurrences_by_file(&selected, &affected);
        let got: Vec<(&str, Vec<&str>)> = groups
            .iter()
            .map(|(p, os)| (p.as_str(), os.iter().map(|o| o.id.as_str()).collect()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("a.ts", vec!["a0", "a1"]),
                ("b.ts", vec!["b0", "b1"]),
                ("c.ts", vec!["c0"]),
                ("d.ts", Vec::new()),
            ]
        );
        // Bos secimde tum gruplar bos kalir (eski filter yolu ile ayni).
        let empty = group_occurrences_by_file(&[], &affected);
        assert_eq!(empty.len(), 4);
        assert!(empty.iter().all(|(_, os)| os.is_empty()));
    }

    #[test]
    fn select_occurrences_order_dedupe_and_unknown() {
        let mk = |id: &str, start: usize| Occurrence {
            id: id.to_string(),
            rel: "a.ts".to_string(),
            start,
            end: start + 3,
            start_line: 0,
            start_char: 0,
            end_line: 0,
            end_char: 3,
            matched: "foo".to_string(),
            replacement: "bar".to_string(),
        };
        // Duplicate occurrence id in the list: first match wins (old scan semantics).
        let occs = vec![mk("a:0@1", 30), mk("b:0@2", 40), mk("a:0@1", 99)];
        let ids: Vec<String> = ["b:0@2", "a:0@1", "b:0@2"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let chosen = select_occurrences(&occs, &ids).unwrap();
        let got: Vec<(&str, usize)> = chosen.iter().map(|o| (o.id.as_str(), o.start)).collect();
        assert_eq!(got, vec![("b:0@2", 40), ("a:0@1", 30)]);
        let ids: Vec<String> = ["x:0@9", "a:0@1", "y:0@8", "x:0@9"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let err = select_occurrences(&occs, &ids).err().unwrap().to_string();
        assert!(
            err.contains("2 of the given occurrence_ids could not be resolved"),
            "{err}"
        );
        assert!(err.contains("x:0@9: unknown occurrence id"), "{err}");
        assert!(err.contains("y:0@8: unknown occurrence id"), "{err}");
        assert!(
            err.find("x:0@9").unwrap() < err.find("y:0@8").unwrap(),
            "{err}"
        );
        let err = select_occurrences(&occs, &[]).err().unwrap().to_string();
        assert_eq!(err, "No occurrences selected");
    }

    #[tokio::test]
    async fn replace_in_files_deduplicates_occurrence_ids() {
        let root = test_temp_dir("rif");
        let file = root.join("a.txt");
        fs::write(&file, "foo foo\n").unwrap();
        let engine = Engine::new(&root, root.clone()).unwrap();
        let dry = engine
            .replace_in_files("foo", "bar", "literal", "", "", "", true, None, -1, -1)
            .await
            .unwrap();
        let id_re = Regex::new(r"\[([^\]]+)\]").unwrap();
        let ids: Vec<String> = id_re
            .captures_iter(&dry)
            .map(|c| c[1].to_string())
            .collect();
        assert_eq!(ids.len(), 2, "dry run: {dry}");
        // Aynı id iki kez verilse bile yalnızca bir kez uygulanır.
        let summary = engine
            .replace_in_files(
                "foo",
                "bar",
                "literal",
                "",
                "",
                "",
                false,
                Some(vec![ids[0].clone(), ids[0].clone()]),
                1,
                -1,
            )
            .await
            .unwrap();
        assert!(summary.contains("Replaced 1 occurrence"), "{summary}");
        assert_eq!(fs::read_to_string(&file).unwrap(), "bar foo\n");
        fs::remove_dir_all(&root).unwrap();
    }

    static CACHE_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct CacheEnvGuard {
        prev: Option<std::ffi::OsString>,
        dir: PathBuf,
    }

    impl CacheEnvGuard {
        fn new(tag: &str) -> Self {
            Self::at(test_temp_dir(tag))
        }

        fn at(dir: PathBuf) -> Self {
            let prev = std::env::var_os("FASTFIND_CACHE_DIR");
            unsafe {
                std::env::set_var("FASTFIND_CACHE_DIR", &dir);
            }
            CacheEnvGuard { prev, dir }
        }
    }

    impl Drop for CacheEnvGuard {
        fn drop(&mut self) {
            match &self.prev {
                Some(v) => unsafe { std::env::set_var("FASTFIND_CACHE_DIR", v) },
                None => unsafe { std::env::remove_var("FASTFIND_CACHE_DIR") },
            }
        }
    }

    fn sample_symbol_nodes() -> Vec<SymbolNode> {
        vec![SymbolNode {
            name: "foo".into(),
            kind: 12,
            range: LspRange {
                start_line: 0,
                start_char: 0,
                end_line: 2,
                end_char: 1,
            },
            selection: LspRange {
                start_line: 0,
                start_char: 3,
                end_line: 0,
                end_char: 6,
            },
            children: vec![SymbolNode {
                name: "bar".into(),
                kind: 13,
                range: LspRange::default(),
                selection: LspRange::default(),
                children: vec![],
                detail: None,
            }],
            detail: Some("fn".into()),
        }]
    }

    #[tokio::test]
    async fn persistent_symbol_cache_roundtrip_second_state_reads_disk() {
        let _lock = CACHE_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let guard = CacheEnvGuard::new("persist");
        let root = test_temp_dir("persist-root");
        fs::write(root.join("a.rs"), "fn foo() {}\n").unwrap();
        let canonical = fs::canonicalize(root.join("a.rs")).unwrap();

        let engine = Engine::new(&root, root.clone()).unwrap();
        let st = engine.current().await;
        let (mtime, size) = file_stamp(&canonical);
        st.cache_insert(&canonical, mtime, size, Arc::new(sample_symbol_nodes()))
            .await;
        st.persist_if_dirty().await;
        let cache_file = cache_file_path(&root).unwrap();
        assert!(cache_file.exists());

        let engine2 = Engine::new(&root, root.clone()).unwrap();
        let st2 = engine2.current().await;
        let nodes = st2.document_symbols_file(&canonical).await.unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].name, "foo");
        assert_eq!(nodes[0].detail.as_deref(), Some("fn"));
        assert_eq!(nodes[0].children.len(), 1);
        assert_eq!(nodes[0].children[0].name, "bar");

        engine.shutdown().await;
        engine2.shutdown().await;
        fs::remove_dir_all(&root).unwrap();
        fs::remove_dir_all(&guard.dir).unwrap();
    }

    #[tokio::test]
    async fn persistent_symbol_cache_ignores_corrupt_file() {
        let _lock = CACHE_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let guard = CacheEnvGuard::new("corrupt");
        let root = test_temp_dir("corrupt-root");
        fs::write(root.join("a.rs"), "fn foo() {}\n").unwrap();
        let cache_file = cache_file_path(&root).unwrap();
        fs::create_dir_all(cache_file.parent().unwrap()).unwrap();
        fs::write(&cache_file, "{ this is not json").unwrap();

        let engine = Engine::new(&root, root.clone()).unwrap();
        let st = engine.current().await;
        assert!(st.cache.lock().await.is_empty());

        // Wrong version is also ignored silently.
        fs::write(
            &cache_file,
            r#"{"version":999,"app_version":"x","entries":{}}"#,
        )
        .unwrap();
        let engine2 = Engine::new(&root, root.clone()).unwrap();
        let st2 = engine2.current().await;
        assert!(st2.cache.lock().await.is_empty());

        fs::remove_dir_all(&root).unwrap();
        fs::remove_dir_all(&guard.dir).unwrap();
    }

    #[tokio::test]
    async fn persistent_symbol_cache_invalidates_on_size_and_mtime_change() {
        let _lock = CACHE_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let guard = CacheEnvGuard::new("stale");
        let root = test_temp_dir("stale-root");
        fs::write(root.join("size.rs"), "fn a() {}\n").unwrap();
        fs::write(root.join("mtime.rs"), "fn b() {}\n").unwrap();
        let size_path = fs::canonicalize(root.join("size.rs")).unwrap();
        let mtime_path = fs::canonicalize(root.join("mtime.rs")).unwrap();

        let engine = Engine::new(&root, root.clone()).unwrap();
        let st = engine.current().await;
        for path in [&size_path, &mtime_path] {
            let (m, sz) = file_stamp(path);
            st.cache_insert(path, m, sz, Arc::new(sample_symbol_nodes()))
                .await;
        }
        st.persist_if_dirty().await;

        // Size change.
        fs::write(&size_path, "fn a() { let x = 1; }\n").unwrap();
        // mtime-only change: same content/size, different modification time.
        let f = fs::OpenOptions::new()
            .write(true)
            .open(&mtime_path)
            .unwrap();
        f.set_modified(SystemTime::now() + Duration::from_secs(120))
            .unwrap();

        let engine2 = Engine::new(&root, root.clone()).unwrap();
        let st2 = engine2.current().await;
        assert!(st2.cache_lookup(&size_path).await.is_none());
        assert!(st2.cache_lookup(&mtime_path).await.is_none());

        fs::remove_dir_all(&root).unwrap();
        fs::remove_dir_all(&guard.dir).unwrap();
    }

    #[tokio::test]
    async fn persistent_symbol_cache_rejects_path_escapes() {
        let _lock = CACHE_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let guard = CacheEnvGuard::new("escape");
        let base = test_temp_dir("escape-base");
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        let inside = root.join("a.rs");
        fs::write(&inside, "fn foo() {}\n").unwrap();
        let outside = base.join("outside.rs");
        fs::write(&outside, "fn secret() {}\n").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, root.join("link.rs")).unwrap();
        }
        let canon_root = fs::canonicalize(&root).unwrap();
        let symbols_val: Vec<Value> = sample_symbol_nodes()
            .iter()
            .map(symbol_node_to_json)
            .collect();
        let entry = json!({
            "mtime_ns": "0",
            "size": 1,
            "symbols": symbols_val
        });
        let doc = json!({
            "version": SYMBOL_CACHE_VERSION,
            "app_version": env!("CARGO_PKG_VERSION"),
            "project_root": canon_root.to_string_lossy(),
            "entries": {
                "../outside.rs": entry.clone(),
                outside.to_string_lossy(): entry.clone(),
                "link.rs": entry.clone(),
                "a.rs": entry
            }
        });
        let cache_file = cache_file_path(&root).unwrap();
        fs::create_dir_all(cache_file.parent().unwrap()).unwrap();
        fs::write(&cache_file, serde_json::to_vec(&doc).unwrap()).unwrap();

        let engine = Engine::new(&root, root.clone()).unwrap();
        let st = engine.current().await;
        let cache = st.cache.lock().await;
        assert_eq!(cache.len(), 1);
        assert!(cache.contains_key(&fs::canonicalize(&inside).unwrap()));
        drop(cache);

        // Writing also skips entries outside the project root.
        let mut map = HashMap::new();
        let (m, sz) = file_stamp(&outside);
        map.insert(
            outside.clone(),
            CacheEntry {
                mtime_ns: m,
                size: sz,
                symbols: Arc::new(sample_symbol_nodes()),
            },
        );
        write_persisted_symbols(&root, &map).unwrap();
        let written: Value =
            serde_json::from_str(&fs::read_to_string(&cache_file).unwrap()).unwrap();
        assert_eq!(written["entries"].as_object().unwrap().len(), 0);

        fs::remove_dir_all(&base).unwrap();
        fs::remove_dir_all(&guard.dir).unwrap();
    }

    #[tokio::test]
    async fn shell_command_blocked_in_read_only_project() {
        let root = test_temp_dir("shell-ro");
        fs::create_dir_all(root.join(".serena")).unwrap();
        fs::write(root.join(".serena/project.yml"), "read_only: true\n").unwrap();
        let engine = Engine::new(&root, root.clone()).unwrap();
        let err = engine
            .execute_shell_command("echo hi", None, true, -1)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("read-only"), "{err:#}");
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn shell_command_truncates_to_max_answer_chars() {
        let root = test_temp_dir("shell-limit");
        let engine = Engine::new(&root, root.clone()).unwrap();
        let out = engine
            .execute_shell_command("printf 'a%.0s' $(seq 1 5000)", None, true, 300)
            .await
            .unwrap();
        assert!(
            out.chars().count() <= 300,
            "len={} {out}",
            out.chars().count()
        );
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["return_code"], 0);
        assert_eq!(v["truncated"], true);
        assert!(v["cwd"].is_string());
        assert!(v["stdout"].as_str().unwrap().len() < 5000);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn format_shell_result_matches_serde_oracle() {
        // The direct string writer and the ASCII char counter must
        // match serde byte-for-byte / char-for-char on all bytes.
        let all_ascii: String = (0u8..128).map(char::from).collect();
        let mut rendered = String::new();
        push_json_string(&mut rendered, &all_ascii);
        assert_eq!(rendered, serde_json::to_string(&all_ascii).unwrap());
        assert_eq!(
            json_string_chars(&all_ascii),
            serde_json::to_string(&all_ascii).unwrap().chars().count()
        );
        let uni = "\u{80}éş😀\u{2028} \u{7f}";
        let mut rendered = String::new();
        push_json_string(&mut rendered, uni);
        assert_eq!(rendered, serde_json::to_string(uni).unwrap());
        assert_eq!(
            json_string_chars(uni),
            serde_json::to_string(uni).unwrap().chars().count()
        );
        fn trunc(s: &str, max: usize) -> String {
            if s.chars().count() <= max {
                s.to_string()
            } else {
                s.chars().take(max).collect()
            }
        }
        fn old(
            stdout: &str,
            stderr: Option<&str>,
            return_code: i32,
            cwd: &Path,
            capped: bool,
            limit: usize,
        ) -> String {
            let stderr_val = match stderr {
                Some(s) => Value::String(s.to_string()),
                None => Value::Null,
            };
            let full = json!({
                "stdout": stdout,
                "stderr": stderr_val,
                "return_code": return_code,
                "cwd": cwd
            });
            let full_str = full.to_string();
            if !capped && full_str.chars().count() <= limit {
                return full_str;
            }
            let empty_err = match stderr {
                Some(_) => Value::String(String::new()),
                None => Value::Null,
            };
            let base = json!({
                "stdout": "",
                "stderr": empty_err,
                "return_code": return_code,
                "cwd": cwd,
                "truncated": true
            });
            let overhead = base.to_string().chars().count();
            let budget = limit.saturating_sub(overhead);
            let out_len = stdout.chars().count();
            let err_len = stderr.map(|s| s.chars().count()).unwrap_or(0);
            let total = out_len + err_len;
            let out_budget = budget
                .saturating_mul(out_len)
                .checked_div(total)
                .unwrap_or(0);
            let err_budget = budget.saturating_sub(out_budget);
            let stderr_val = match stderr {
                Some(s) => Value::String(trunc(s, err_budget)),
                None => Value::Null,
            };
            json!({
                "stdout": trunc(stdout, out_budget),
                "stderr": stderr_val,
                "return_code": return_code,
                "cwd": cwd,
                "truncated": true
            })
            .to_string()
        }
        let cwd = Path::new("/tmp/pr oj/üñï");
        let outputs: Vec<String> = vec![
            String::new(),
            "hello".to_string(),
            "a".repeat(500),
            "\"\\\n\t\r\u{8}\u{c}\u{0}\u{1}\u{1f}é ş😀".repeat(20),
            "ş😀x".repeat(200),
            "line\n".repeat(200),
        ];
        let stderrs: Vec<Option<String>> = vec![
            None,
            Some(String::new()),
            Some("oops \"x\"\n".to_string()),
            Some("e".repeat(400)),
        ];
        let limits = [
            0usize,
            1,
            40,
            60,
            70,
            80,
            90,
            100,
            120,
            300,
            1000,
            150_000,
            usize::MAX,
        ];
        for stdout in &outputs {
            for stderr in &stderrs {
                for capped in [false, true] {
                    for limit in limits {
                        for rc in [0, -1, 123] {
                            let new = format_shell_result(
                                stdout,
                                stderr.as_deref(),
                                rc,
                                cwd,
                                capped,
                                limit,
                            );
                            let expected = old(stdout, stderr.as_deref(), rc, cwd, capped, limit);
                            assert_eq!(
                                new, expected,
                                "stdout={stdout:?} stderr={stderr:?} rc={rc} capped={capped} limit={limit}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_command_timeout_kills_process_group() {
        let root = test_temp_dir("shell-timeout");
        let engine = Engine::new(&root, root.clone()).unwrap();
        let err = engine
            .execute_shell_command_timeout(
                "sleep 30 & echo $! > child.pid; wait",
                None,
                true,
                -1,
                Duration::from_millis(300),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err:#}");
        let pid: i32 = fs::read_to_string(root.join("child.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let mut gone = false;
        for _ in 0..40 {
            if !Path::new(&format!("/proc/{pid}")).exists() {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(gone, "grandchild process {pid} still alive after timeout");
        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn persistent_symbol_cache_rejects_symlink_dir_and_file() {
        use std::os::unix::fs::MetadataExt;
        let _lock = CACHE_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = test_temp_dir("symlink-cache-root");
        fs::write(root.join("a.rs"), "fn foo() {}\n").unwrap();
        let canonical = fs::canonicalize(root.join("a.rs")).unwrap();

        // Symlink cache directory is rejected; nothing is written to the target.
        let target = test_temp_dir("symlink-cache-target");
        let holder = test_temp_dir("symlink-cache-holder");
        let link = holder.join("cache");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let guard = CacheEnvGuard::at(link.clone());
        let engine = Engine::new(&root, root.clone()).unwrap();
        let st = engine.current().await;
        let (m, sz) = file_stamp(&canonical);
        st.cache_insert(&canonical, m, sz, Arc::new(sample_symbol_nodes()))
            .await;
        st.persist_if_dirty().await;
        let leaked = cache_file_path(&root).unwrap();
        let leaked_name = leaked.file_name().unwrap().to_owned();
        assert!(!target.join(&leaked_name).exists());
        drop(guard);

        // Regular cache dir: dir 0700 and file 0600.
        let guard = CacheEnvGuard::new("perms");
        let engine = Engine::new(&root, root.clone()).unwrap();
        let st = engine.current().await;
        let (m, sz) = file_stamp(&canonical);
        st.cache_insert(&canonical, m, sz, Arc::new(sample_symbol_nodes()))
            .await;
        st.persist_if_dirty().await;
        let cache_file = cache_file_path(&root).unwrap();
        let dir_md = fs::symlink_metadata(&guard.dir).unwrap();
        assert_eq!(dir_md.mode() & 0o777, 0o700);
        let file_md = fs::symlink_metadata(&cache_file).unwrap();
        assert_eq!(file_md.mode() & 0o777, 0o600);
        assert!(!file_md.file_type().is_symlink());

        // Symlink cache file is ignored on load.
        fs::remove_file(&cache_file).unwrap();
        let real = guard.dir.join("real.json");
        // Put a valid cache document behind a symlink.
        let canon_root = fs::canonicalize(&root).unwrap();
        let symbols_val: Vec<Value> = sample_symbol_nodes()
            .iter()
            .map(symbol_node_to_json)
            .collect();
        let doc = json!({
            "version": SYMBOL_CACHE_VERSION,
            "app_version": env!("CARGO_PKG_VERSION"),
            "project_root": canon_root.to_string_lossy(),
            "entries": {
                "a.rs": {"mtime_ns": "0", "size": 1, "symbols": symbols_val}
            }
        });
        fs::write(&real, serde_json::to_vec(&doc).unwrap()).unwrap();
        std::os::unix::fs::symlink(&real, &cache_file).unwrap();
        let engine2 = Engine::new(&root, root.clone()).unwrap();
        let st2 = engine2.current().await;
        assert!(st2.cache.lock().await.is_empty());

        drop(guard);
        fs::remove_dir_all(&root).unwrap();
        fs::remove_dir_all(&target).unwrap();
        fs::remove_dir_all(&holder).unwrap();
    }

    #[tokio::test]
    async fn current_config_filters_excluded_and_shared_activate_project() {
        let root = test_temp_dir("config-tools");
        fs::create_dir_all(root.join(".serena")).unwrap();
        fs::write(
            root.join(".serena/project.yml"),
            "excluded_tools:\n  - read_file\n  - find_symbol\n",
        )
        .unwrap();
        let engine = Engine::new(&root, root.clone()).unwrap();
        let cfg = engine.get_current_config().await.unwrap();
        let line = cfg
            .lines()
            .find(|l| l.starts_with("  activate_project"))
            .unwrap();
        assert!(!line.contains("read_file"), "{line}");
        assert!(!line.contains("find_symbol"), "{line}");
        assert!(line.contains("list_dir"), "{line}");

        let shared_root = test_temp_dir("config-shared");
        let shared = Engine::new_shared(&shared_root, shared_root.clone()).unwrap();
        let cfg = shared.get_current_config().await.unwrap();
        let line = cfg
            .lines()
            .find(|l| l.starts_with("  get_current_config"))
            .unwrap();
        assert!(!line.contains("activate_project"), "{line}");
        assert!(cfg.contains("activate_project is disabled"), "{cfg}");
        fs::remove_dir_all(&root).unwrap();
        fs::remove_dir_all(&shared_root).unwrap();
    }

    fn search_hit(
        path: &str,
        line: usize,
        matched: &[&str],
        before: &[(usize, &str)],
        after: &[(usize, &str)],
    ) -> fsutil::SearchHit {
        fsutil::SearchHit {
            path: path.to_string(),
            line,
            matched_lines: matched.iter().map(|s| s.to_string()).collect(),
            context_before: before.iter().map(|(n, s)| (*n, s.to_string())).collect(),
            context_after: after.iter().map(|(n, s)| (*n, s.to_string())).collect(),
        }
    }

    #[test]
    fn format_search_hits_matches_serde_grouping() {
        // Non-consecutive hits for the same file merge into one entry, in
        // first-seen file order, with JSON escaping identical to serde_json.
        let hits = vec![
            search_hit("a.ts", 0, &["say \"hi\" \\ path\tend"], &[], &[(1, "next")]),
            search_hit("b.ts", 2, &["needlé→"], &[(1, "prev")], &[]),
            search_hit("a.ts", 5, &["second"], &[(4, "before")], &[]),
        ];
        let mut map = Map::new();
        map.insert(
            "a.ts".to_string(),
            json!([format_hit(&hits[0]), format_hit(&hits[2])]),
        );
        map.insert("b.ts".to_string(), json!([format_hit(&hits[1])]));
        let expected = Value::Object(map).to_string();
        assert_eq!(format_search_hits(&hits, 1_000_000), expected);
        // Exact char-count boundary with multibyte text (bytes > chars):
        // the full text fits exactly at its char count.
        let limit = expected.chars().count();
        assert_eq!(format_search_hits(&hits, limit), expected);
    }

    #[test]
    fn json_string_chars_matches_serde() {
        let s = "\"\\\n\r\t\u{8}\u{c}\u{1}\u{1f}é\u{7f}";
        assert_eq!(
            json_string_chars(s),
            serde_json::to_string(s).unwrap().chars().count()
        );
    }

    #[test]
    fn format_search_hits_fallbacks() {
        assert_eq!(format_search_hits(&[], 100), "{}");
        assert_eq!(format_search_hits(&[], 1), "Found 0 matches in 0 files.");
        let long = "x".repeat(200);
        let mut hits = Vec::new();
        for i in 0..3 {
            hits.push(search_hit("a.ts", i * 10, &[&long], &[], &[]));
            hits.push(search_hit("b.ts", i * 10 + 1, &[&long], &[], &[]));
        }
        let first = format!(
            "Matched lines per file:\n{{\"a.ts\":\"{:>4}:{}\",\"b.ts\":\"{:>4}:{}\"}}",
            0, long, 1, long
        );
        assert_eq!(format_search_hits(&hits, first.chars().count()), first);
        let counts = "Match counts per file:\n{\"a.ts\":3,\"b.ts\":3}".to_string();
        assert_eq!(format_search_hits(&hits, counts.chars().count()), counts);
        assert_eq!(format_search_hits(&hits, 10), "Found 6 matches in 2 files.");
    }

    fn ref_item(
        name_path: &str,
        kind: &'static str,
        rel: &str,
        start: u32,
        end: u32,
        content: &str,
        line: u32,
    ) -> RefItem {
        RefItem {
            name_path: name_path.to_string(),
            kind,
            relative_path: rel.to_string(),
            body_start: start,
            body_end: end,
            content: content.to_string(),
            reference_line: line,
        }
    }

    fn oracle_refs(items: &[RefItem], with_content: bool) -> String {
        let dicts: Vec<Value> = items
            .iter()
            .map(|it| {
                if with_content {
                    json!({
                        "name_path": it.name_path,
                        "kind": it.kind,
                        "relative_path": it.relative_path,
                        "body_location": {"start_line": it.body_start, "end_line": it.body_end},
                        "content_around_reference": it.content,
                        "reference_line": it.reference_line,
                    })
                } else {
                    json!({
                        "name_path": it.name_path,
                        "kind": it.kind,
                        "relative_path": it.relative_path,
                        "reference_line": it.reference_line,
                    })
                }
            })
            .collect();
        symbols::group_symbol_dicts(dicts, &["relative_path", "kind"], &["kind"], true).to_string()
    }

    #[test]
    fn format_reference_items_matches_grouped_serde() {
        // Interleaved files/kinds keep first-seen order at both levels;
        // escaping matches serde_json exactly.
        let items = vec![
            ref_item("A/run", "method", "b.ts", 1, 9, "say \"hi\" \\ é→\nnext", 3),
            ref_item("B", "function", "a.ts", 0, 4, "needle\té", 2),
            ref_item("A/other", "function", "b.ts", 20, 25, "again", 22),
            ref_item("A/run", "method", "b.ts", 1, 9, "second ref", 5),
            ref_item("C", "method", "a.ts", 7, 8, "late", 7),
        ];
        let expected = oracle_refs(&items, true);
        assert_eq!(format_reference_items(&items, 1_000_000), expected);
        // Exact char-count boundary (multibyte text: bytes exceed chars).
        let limit = expected.chars().count();
        assert_eq!(format_reference_items(&items, limit), expected);
        // Summary tier at its exact boundary.
        let summary = oracle_refs(&items, false);
        let cand = format!("References without surrounding lines:\n{summary}");
        assert_eq!(format_reference_items(&items, cand.chars().count()), cand);
        // Counts tier, then the final fallback.
        let counts = "Reference counts per file:\n{\"b.ts\":3,\"a.ts\":2}";
        assert_eq!(
            format_reference_items(&items, counts.chars().count()),
            counts
        );
        assert_eq!(format_reference_items(&items, 10), "Found 5 references.");
    }

    #[test]
    fn stream_result_piece_matches_array_serialization() {
        let dicts = vec![
            json!({"name_path": "A", "kind": "Class", "relative_path": "src/a.ts", "body_location": {"start_line": 1, "end_line": 3}}),
            json!({"name_path": "B/çç", "kind": "Method", "relative_path": "src/b.ts", "body_location": {"start_line": 4, "end_line": 9}}),
            json!({"name_path": "C", "kind": "Function", "relative_path": "src/c.ts", "body_location": {"start_line": 0, "end_line": 0}}),
        ];
        let mut full_buf = String::from("[");
        let mut est_chars: usize = 1;
        let mut streamed: usize = 0;
        for (i, dict) in dicts.iter().enumerate() {
            stream_result_piece(&mut full_buf, &mut est_chars, &mut streamed, dict);
            // The caller-side cutoff test is est_chars + 1 > limit, so
            // the estimate must be exact at every prefix, not just total.
            let expected = Value::Array(dicts[..=i].to_vec()).to_string();
            assert_eq!(est_chars + 1, expected.chars().count(), "prefix {i}");
        }
        full_buf.push(']');
        assert_eq!(full_buf, Value::Array(dicts).to_string());
    }

    #[test]
    fn summary_push_groups_interleaved_files_in_first_seen_order() {
        let mut summary: Vec<(String, Vec<String>)> = Vec::new();
        let mut index: HashMap<String, usize> = HashMap::new();
        for (rel, np) in [
            ("b.ts", "B/run"),
            ("a.ts", "A"),
            ("b.ts", "B/other"),
            ("c.ts", "C"),
            ("a.ts", "A/second"),
            ("b.ts", "B/run"),
        ] {
            summary_push(&mut summary, &mut index, rel, np);
        }
        assert_eq!(
            summary,
            vec![
                (
                    "b.ts".to_string(),
                    vec![
                        "B/run".to_string(),
                        "B/other".to_string(),
                        "B/run".to_string()
                    ]
                ),
                (
                    "a.ts".to_string(),
                    vec!["A".to_string(), "A/second".to_string()]
                ),
                ("c.ts".to_string(), vec!["C".to_string()]),
            ]
        );
        assert_eq!(index.len(), 3);
    }

    #[test]
    fn format_reference_items_fallbacks() {
        assert_eq!(format_reference_items(&[], 100), "{}");
        assert_eq!(format_reference_items(&[], 1), "Found 0 references.");
        let items = vec![ref_item("A", "function", "a.ts", 0, 1, "x", 0)];
        assert_eq!(
            format_reference_items(&items, 1_000_000),
            "{\"a.ts\":{\"function\":[{\"name_path\":\"A\",\"body_location\":{\"start_line\":0,\"end_line\":1},\"content_around_reference\":\"x\",\"reference_line\":0}]}}"
        );
    }
    #[test]
    fn group_reference_lines_by_file_preserves_order_and_skips() {
        let base = test_temp_dir("delgroup");
        let root = base.join("root");
        fs::create_dir_all(root.join("sub")).unwrap();
        let a = root.join("a.ts");
        let b = root.join("sub/b.ts");
        fs::write(&a, "x").unwrap();
        fs::write(&b, "y").unwrap();
        let outside = base.join("outside.ts");
        fs::write(&outside, "z").unwrap();
        let canon_root = fs::canonicalize(&root).unwrap();
        let canon_a = fs::canonicalize(&a).unwrap();
        let rng = |line: u32, ch: u32| LspRange {
            start_line: line,
            start_char: ch,
            end_line: line,
            end_char: ch + 1,
        };
        let locs = vec![
            (b.clone(), rng(5, 0)),
            (a.clone(), rng(0, 0)),
            (a.clone(), rng(2, 3)),
            (outside.clone(), rng(1, 0)),
            (root.join("missing.ts"), rng(1, 0)),
            (b.clone(), rng(9, 1)),
            (a.clone(), rng(7, 0)),
        ];
        let groups = group_reference_lines_by_file(locs, &canon_root, &canon_a, 0, 0);
        assert_eq!(
            groups,
            vec![
                ("sub/b.ts".to_string(), vec![5, 9]),
                ("a.ts".to_string(), vec![2, 7]),
            ]
        );
        #[cfg(unix)]
        {
            let blink = root.join("blink.ts");
            let olink = root.join("olink.ts");
            std::os::unix::fs::symlink(&b, &blink).unwrap();
            std::os::unix::fs::symlink(&outside, &olink).unwrap();
            let groups2 = group_reference_lines_by_file(
                vec![
                    (blink, rng(11, 0)),
                    (olink, rng(3, 0)),
                    (b.clone(), rng(12, 0)),
                ],
                &canon_root,
                &canon_a,
                0,
                0,
            );
            assert_eq!(
                groups2,
                vec![("sub/b.ts".to_string(), vec![11, 12])],
                "ic symlink ayni dosyaya birlesmeli, dis symlink atlanmali"
            );
        }
        assert!(
            group_reference_lines_by_file(
                vec![(outside.clone(), rng(1, 0))],
                &canon_root,
                &canon_a,
                0,
                0
            )
            .is_empty()
        );
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn containing_cached_matches_scan_and_falls_back() {
        fn nd(
            name: &str,
            kind: u32,
            sl: u32,
            sc: u32,
            el: u32,
            ec: u32,
            children: Vec<SymbolNode>,
        ) -> SymbolNode {
            SymbolNode {
                name: name.to_string(),
                kind,
                range: LspRange {
                    start_line: sl,
                    start_char: sc,
                    end_line: el,
                    end_char: ec,
                },
                selection: LspRange {
                    start_line: sl,
                    start_char: sc,
                    end_line: sl,
                    end_char: sc + 1,
                },
                children,
                detail: None,
            }
        }
        fn assert_matches(
            cache: &mut HashMap<PathBuf, Option<symbols::ContainingIndex>>,
            path: &Path,
            nodes: &Arc<Vec<SymbolNode>>,
        ) {
            for line in 0..=32u32 {
                for ch in [0u32, 1, 4, 5, 10] {
                    let fast = containing_cached(cache, path, nodes, line, ch);
                    let slow = symbols::deepest_containing(nodes, line, ch);
                    match (&fast, &slow) {
                        (None, None) => {}
                        (Some(f), Some(s)) => {
                            assert!(std::ptr::eq(f.node, s.node), "node {line}:{ch}");
                            assert_eq!(f.name_path, s.name_path, "path {line}:{ch}");
                            assert_eq!(f.components, s.components, "comp {line}:{ch}");
                        }
                        _ => panic!("existence {line}:{ch}"),
                    }
                }
            }
        }
        let valid = Arc::new(vec![
            nd(
                "Foo",
                5,
                0,
                0,
                20,
                1,
                vec![
                    nd(
                        "bar",
                        6,
                        1,
                        2,
                        5,
                        1,
                        vec![nd("deep", 6, 2, 4, 3, 1, vec![])],
                    ),
                    nd("bar", 6, 6, 2, 9, 1, vec![]),
                    nd("baz", 6, 10, 2, 14, 1, vec![]),
                ],
            ),
            nd("Wide", 5, 21, 0, 30, 1, vec![]),
        ]);
        let pa = PathBuf::from("a.rs");
        let mut cache: HashMap<PathBuf, Option<symbols::ContainingIndex>> = HashMap::new();
        assert_matches(&mut cache, &pa, &valid);
        assert_eq!(cache.len(), 1);
        assert!(cache[&pa].is_some());
        // Gecersiz agac (sirali olmayan kardesler): indeks kurulamaz,
        // eski taramaya dusulur ve sonuc yine birebir aynidir.
        let bad = Arc::new(vec![
            nd("B", 5, 20, 0, 30, 1, vec![]),
            nd("A", 5, 0, 0, 10, 1, vec![]),
        ]);
        let pb = PathBuf::from("b.rs");
        assert_matches(&mut cache, &pb, &bad);
        assert!(cache[&pb].is_none());
        assert_eq!(cache.len(), 2);
    }

    #[tokio::test]
    async fn symbol_files_cache_matches_walk_and_detects_changes() {
        // Sicak yol (damga tutar) + her degisiklikte taze yuruyus,
        // ikisi de dogrudan walk_files ciktisiyla birebir olmali.
        let root = test_temp_dir("symfiles-cache");
        let write = |rel: &str, text: &str| {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
        };
        write("a.ts", "export const a = 1;\n");
        write("sub/b.ts", "export const b = 1;\n");
        write("sub/c.txt", "text\n");
        fs::create_dir_all(root.join("empty")).unwrap();
        let engine = Engine::new(&root, root.clone()).unwrap();
        let st = engine.current().await;
        let fresh = |st: &Arc<ProjectState>| {
            let exts = extensions_for_families(&active_families(&st.project));
            let opts = WalkOpts {
                ignored_paths: st.project.ignored(),
                extensions: Some(&exts),
                include_glob: None,
                exclude_glob: None,
            };
            fsutil::walk_files(&st.project.root, None, &opts).unwrap()
        };
        let first = collect_symbol_files(&st, "").unwrap();
        assert_eq!(first, fresh(&st));
        {
            let cache = st.symbol_files_cache.lock().unwrap();
            let c = cache.get("").expect("onbellek dolu olmali");
            assert_eq!(c.files, first);
            assert!(c.dir_stamps.iter().any(|(dp, _)| dp == &root));
            assert!(c.dir_stamps.iter().any(|(dp, _)| dp.ends_with("empty")));
        }
        // Degisiklik yokken sicak yol ayni listeyi doner.
        assert_eq!(collect_symbol_files(&st, "").unwrap(), first);
        // Mevcut dizine ekleme, bos dizine ekleme, yeni alt dizin ve
        // silme: dizin damgasi degistigi icin her biri yeniden yurur.
        write("sub/d.ts", "export const d = 1;\n");
        assert_eq!(collect_symbol_files(&st, "").unwrap(), fresh(&st));
        write("empty/e.ts", "export const e = 1;\n");
        assert_eq!(collect_symbol_files(&st, "").unwrap(), fresh(&st));
        write("newdir/f.ts", "export const f = 1;\n");
        assert_eq!(collect_symbol_files(&st, "").unwrap(), fresh(&st));
        fs::remove_file(root.join("a.ts")).unwrap();
        assert_eq!(collect_symbol_files(&st, "").unwrap(), fresh(&st));
        engine.shutdown().await;
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn symbol_files_cache_detects_gitignore_edit() {
        // .gitignore icerik duzenlemesi dizin mtime'ini degistirmez;
        // onbellek yine de taze yuruyusle birebir olmali.
        let root = test_temp_dir("symfiles-gitignore");
        let write = |rel: &str, text: &str| {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
        };
        write("a.ts", "export const a = 1;\n");
        write("b.ts", "export const b = 1;\n");
        write(".gitignore", "b.ts\n");
        let engine = Engine::new(&root, root.clone()).unwrap();
        let st = engine.current().await;
        let fresh = |st: &Arc<ProjectState>| {
            let exts = extensions_for_families(&active_families(&st.project));
            let opts = WalkOpts {
                ignored_paths: st.project.ignored(),
                extensions: Some(&exts),
                include_glob: None,
                exclude_glob: None,
            };
            fsutil::walk_files(&st.project.root, None, &opts).unwrap()
        };
        assert_eq!(collect_symbol_files(&st, "").unwrap(), fresh(&st));
        write(".gitignore", "# nothing ignored\n");
        assert_eq!(collect_symbol_files(&st, "").unwrap(), fresh(&st));
        write(".gitignore", "a.ts\n");
        assert_eq!(collect_symbol_files(&st, "").unwrap(), fresh(&st));
        engine.shutdown().await;
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn named_dir_symbol_files_cache_matches_walk_and_detects_changes() {
        // Adli dizin kolu da onbellekli olmali: her adimda taze
        // walk_files(Some(dizin)) ile birebir ayni liste donmeli.
        let root = test_temp_dir("symfiles-nameddir");
        let write = |rel: &str, text: &str| {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
        };
        write("src/lib/a.ts", "export const a = 1;\n");
        write("src/lib/b.ts", "export const b = 1;\n");
        write("src/other.ts", "export const o = 1;\n");
        write("top.ts", "export const t = 1;\n");
        fs::create_dir_all(root.join("src/lib/empty")).unwrap();
        let engine = Engine::new(&root, root.clone()).unwrap();
        let st = engine.current().await;
        let fresh_dir = |st: &Arc<ProjectState>, rel: &str| {
            let exts = extensions_for_families(&active_families(&st.project));
            let opts = WalkOpts {
                ignored_paths: st.project.ignored(),
                extensions: Some(&exts),
                include_glob: None,
                exclude_glob: None,
            };
            fsutil::walk_files(&st.project.root, Some(rel), &opts).unwrap()
        };
        let first = collect_symbol_files(&st, "src/lib").unwrap();
        assert_eq!(first, fresh_dir(&st, "src/lib"));
        assert_eq!(first.len(), 2);
        {
            // Sicak yol onbellegi: ikinci cagri ayni anahtari kullanmali.
            let cache = st.symbol_files_cache.lock().unwrap();
            let c = cache
                .get("src/lib")
                .expect("adli dizin onbellegi dolu olmali");
            assert_eq!(c.files, first);
            assert!(c.dir_stamps.iter().any(|(dp, _)| dp.ends_with("empty")));
        }
        assert_eq!(collect_symbol_files(&st, "src/lib").unwrap(), first);
        // Ekleme / bos dizine ekleme / yeni alt dizin / silme.
        write("src/lib/c.ts", "export const c = 1;\n");
        assert_eq!(
            collect_symbol_files(&st, "src/lib").unwrap(),
            fresh_dir(&st, "src/lib")
        );
        write("src/lib/empty/d.ts", "export const d = 1;\n");
        assert_eq!(
            collect_symbol_files(&st, "src/lib").unwrap(),
            fresh_dir(&st, "src/lib")
        );
        write("src/lib/newsub/e.ts", "export const e = 1;\n");
        assert_eq!(
            collect_symbol_files(&st, "src/lib").unwrap(),
            fresh_dir(&st, "src/lib")
        );
        fs::remove_file(root.join("src/lib/a.ts")).unwrap();
        assert_eq!(
            collect_symbol_files(&st, "src/lib").unwrap(),
            fresh_dir(&st, "src/lib")
        );
        // Ara dizin (src) .gitignore icerik duzenlemesi.
        write("src/.gitignore", "b.ts\n");
        assert_eq!(
            collect_symbol_files(&st, "src/lib").unwrap(),
            fresh_dir(&st, "src/lib")
        );
        write("src/.gitignore", "# nothing ignored\n");
        assert_eq!(
            collect_symbol_files(&st, "src/lib").unwrap(),
            fresh_dir(&st, "src/lib")
        );
        // Kok .gitignore icerik duzenlemesi (dizin damgasi degismez).
        write(".gitignore", "c.ts\n");
        assert_eq!(
            collect_symbol_files(&st, "src/lib").unwrap(),
            fresh_dir(&st, "src/lib")
        );
        engine.shutdown().await;
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn file_list_caches_stay_bounded_and_stay_correct() {
        // Uzun omurlu daemon'da cok sayida farkli dizin sorgulanirsa
        // dosya-listesi onbellegleri sinirsiz buyumemeli; bosalma
        // sonrasi sonuclar taze yuruyusle birebir kalmali.
        let root = test_temp_dir("filelist-bounds");
        for i in 0..40 {
            let dir = root.join(format!("d{i:02}"));
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("a.ts"), "export const a = 1;\n").unwrap();
        }
        let engine = Engine::new(&root, root.clone()).unwrap();
        let st = engine.current().await;
        for i in 0..40 {
            let rel = format!("d{i:02}");
            assert!(collect_list_dir_entries(&st, &rel, false, true).is_some());
            assert!(collect_find_files(&st, &rel, true).unwrap().is_some());
            assert!(!collect_symbol_files(&st, &rel).unwrap().is_empty());
        }
        assert!(st.symbol_files_cache.lock().unwrap().len() <= MAX_FILE_LIST_CACHE_ENTRIES);
        assert!(st.find_files_cache.lock().unwrap().len() <= MAX_FILE_LIST_CACHE_ENTRIES);
        assert!(st.list_dir_cache.lock().unwrap().len() <= MAX_FILE_LIST_CACHE_ENTRIES);
        // Bosalma sonrasi da sonuclar dogru (sicak yol yeniden dolar).
        let fresh = fsutil::find_files(&st.project.root, "*.ts", "d00", true, &[]).unwrap();
        let out = engine.find_file("*.ts", "d00", true).await.unwrap();
        let got: Vec<String> = serde_json::from_str::<Value>(&out).unwrap()["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert_eq!(got, fresh);
        engine.shutdown().await;
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn find_file_cache_matches_fresh_walk_and_detects_changes() {
        // Sicak yol (damga tutar) + her degisiklikte taze yuruyus,
        // ikisi de dogrudan fsutil::find_files ciktisiyla birebir olmali.
        let root = test_temp_dir("findfile-cache");
        let write = |rel: &str, text: &str| {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
        };
        write("a.ts", "export const a = 1;\n");
        write("b.txt", "text\n");
        write("sub/c.ts", "export const c = 1;\n");
        write("sub/d.txt", "text\n");
        write(".gitignore", "# nothing ignored\n");
        fs::create_dir_all(root.join("empty")).unwrap();
        let engine = Engine::new(&root, root.clone()).unwrap();
        let st = engine.current().await;
        let check = |mask: &'static str, rel: &'static str, skip: bool| {
            let engine = &engine;
            let proot = st.project.root.clone();
            async move {
                let fresh = fsutil::find_files(&proot, mask, rel, skip, &[]).unwrap();
                let out = engine.find_file(mask, rel, skip).await.unwrap();
                let got: Vec<String> = serde_json::from_str::<Value>(&out).unwrap()["files"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v.as_str().unwrap().to_string())
                    .collect();
                assert_eq!(got, fresh, "mask={mask} rel={rel} skip={skip}");
            }
        };
        check("*.ts", "", true).await;
        check("*.ts", "", false).await;
        check("sub/*.ts", "", true).await;
        check("*.txt", "sub", true).await;
        check("*", "", true).await;
        {
            let cache = st.find_files_cache.lock().unwrap();
            assert!(
                cache.len() >= 2,
                "iki mod da onbelleklenmeli: {:?}",
                cache.keys().collect::<Vec<_>>()
            );
            assert!(
                cache
                    .values()
                    .any(|c| c.files.iter().any(|f| f.ends_with("sub/c.ts")))
            );
        }
        // Sicak yol ayni listeyi doner.
        check("*.ts", "", true).await;
        // Ekleme / bos dizine ekleme / yeni alt dizin / silme.
        write("sub/new.ts", "export const n = 1;\n");
        check("*.ts", "", true).await;
        write("empty/f.ts", "export const f = 1;\n");
        check("*.ts", "", true).await;
        write("newdir/g.ts", "export const g = 1;\n");
        check("*.ts", "", true).await;
        fs::remove_file(root.join("a.ts")).unwrap();
        check("*.ts", "", true).await;
        // .gitignore icerik duzenlemesi: dizin damgasi degismez ama
        // ignore damgasi bayat listeyi yakalar; skip=false etkilenmez.
        write(".gitignore", "sub/c.ts\n");
        check("*.ts", "", true).await;
        check("*.ts", "", false).await;
        write(".gitignore", "# nothing ignored\n");
        check("*.ts", "", true).await;
        // Adli dizin ve tek-dosya/yok baslangic (eski dogrudan yol).
        check("*.ts", "sub", true).await;
        check("*.ts", "sub/c.ts", true).await;
        check("*.txt", "sub/c.ts", true).await;
        check("*.ts", "no/such", true).await;
        // Bos maske hata metni ayni kalmali.
        let err = engine.find_file("", "", true).await.unwrap_err();
        assert!(format!("{err}").contains("empty file mask"), "{err}");
        engine.shutdown().await;
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn list_dir_cache_matches_fresh_walk_and_detects_changes() {
        // Sicak yol (damga tutar) + her degisiklikte taze yuruyus, ikisi de
        // dogrudan fsutil::list_dir ciktisiyla (tam bicim) birebir olmali.
        let root = test_temp_dir("listdir-cache");
        let write = |rel: &str, text: &str| {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
        };
        write("root.txt", "x\n");
        write("a/x.ts", "export const x = 1;\n");
        write("a/b/y.ts", "export const y = 1;\n");
        write(".hidden", "gizli\n");
        write(".gitignore", "# nothing ignored\n");
        fs::create_dir_all(root.join("empty")).unwrap();
        let engine = Engine::new(&root, root.clone()).unwrap();
        let st = engine.current().await;
        let check = |rel: &'static str, rec: bool, skip: bool| {
            let engine = &engine;
            let proot = st.project.root.clone();
            let ignored = st.project.ignored().to_vec();
            async move {
                let fresh = fsutil::list_dir(&proot, rel, rec, &ignored, skip).unwrap();
                let mut dirs = Vec::new();
                let mut files = Vec::new();
                for (path, is_dir) in fresh {
                    if is_dir {
                        dirs.push(path);
                    } else {
                        files.push(path);
                    }
                }
                let expected = json!({"dirs": dirs, "files": files}).to_string();
                let out = engine.list_dir(rel, rec, skip, -1).await.unwrap();
                assert_eq!(out, expected, "rel={rel} rec={rec} skip={skip}");
            }
        };
        check(".", true, true).await;
        check(".", true, false).await;
        check(".", false, true).await;
        check("a", true, true).await;
        check("a", false, false).await;
        {
            let cache = st.list_dir_cache.lock().unwrap();
            assert!(
                cache.len() >= 4,
                "anahtarlar onbelleklenmeli: {:?}",
                cache.keys().collect::<Vec<_>>()
            );
        }
        // Sicak yol ayni listeyi doner (kisaltilmis bicim de ayni).
        check(".", true, true).await;
        // Ekleme / bos dizine ekleme / yeni alt dizin / silme.
        write("empty/f.ts", "export const f = 1;\n");
        check(".", true, true).await;
        write("newdir/g.ts", "export const g = 1;\n");
        check(".", true, true).await;
        check(".", false, true).await;
        fs::remove_file(root.join("root.txt")).unwrap();
        check(".", true, true).await;
        // Gizli dosya: skip=true listeyi degistirmez, skip=false degistirir.
        write("a/.sekret", "s\n");
        check(".", true, true).await;
        check(".", true, false).await;
        // .gitignore icerik duzenlemesi: dizin damgasi degismez ama ignore
        // damgasi bayat listeyi yakalar; skip=false etkilenmez.
        write(".gitignore", "a/x.ts\n");
        check(".", true, true).await;
        check(".", true, false).await;
        write(".gitignore", "# nothing ignored\n");
        check(".", true, true).await;
        // Kisaltilmis bicim sicak yolda da calisir.
        let short = engine.list_dir(".", true, true, 60).await.unwrap();
        assert!(short.contains("truncated"), "{short}");
        // Tek dosya / yok yol: eski dogrudan yolun hata bicimi.
        let out = engine.list_dir("a/x.ts", false, true, -1).await.unwrap();
        assert!(out.contains("error"), "{out}");
        let out = engine.list_dir("yok-boyle", false, true, -1).await.unwrap();
        assert!(out.contains("error"), "{out}");
        engine.shutdown().await;
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn overview_depth0_render_matches_overview_json() {
        fn node(name: &str, kind: u32, children: Vec<symbols::SymbolNode>) -> symbols::SymbolNode {
            symbols::SymbolNode {
                name: name.to_string(),
                kind,
                range: Default::default(),
                selection: Default::default(),
                children,
                detail: None,
            }
        }
        let cases: Vec<Vec<symbols::SymbolNode>> = vec![
            vec![],
            vec![node("only-low-level", 7, vec![])],
            vec![
                node("run", 6, vec![]),
                node("Widget", 5, vec![node("child", 6, vec![])]),
                node("main", 12, vec![]),
                node("run2", 6, vec![]),
                node("türkçe-\u{1f600}", 12, vec![]),
                node("quote\"back\\slash\nnew\u{1}ctl", 13, vec![]),
                node("skipme", 7, vec![]),
                node("Struct1", 23, vec![]),
            ],
        ];
        for roots in &cases {
            let groups = overview_depth0_buckets(roots);
            let expected = symbols::overview_json(roots, 0);
            assert_eq!(
                render_overview_depth0(&groups, "", usize::MAX),
                Some(expected.clone())
            );
            let n = expected.chars().count();
            assert_eq!(
                render_overview_depth0(&groups, "", n),
                Some(expected.clone()),
                "exact boundary must fit"
            );
            if n > 0 {
                assert_eq!(render_overview_depth0(&groups, "", n - 1), None);
            }
            let prefix = "Depth 0 overview:\n";
            assert_eq!(
                render_overview_depth0(&groups, prefix, n + prefix.len()),
                Some(format!("{prefix}{expected}"))
            );
            assert_eq!(
                render_overview_depth0(&groups, prefix, n + prefix.len() - 1),
                None
            );
        }
    }

    #[test]
    fn overview_counts_render_matches_value_build() {
        fn node(name: &str, kind: u32) -> symbols::SymbolNode {
            symbols::SymbolNode {
                name: name.to_string(),
                kind,
                range: Default::default(),
                selection: Default::default(),
                children: Vec::new(),
                detail: None,
            }
        }
        let roots = vec![
            node("run", 6),
            node("Widget", 5),
            node("main", 12),
            node("run2", 6),
            node("skipme", 7),
            node("run3", 6),
        ];
        let mut counts: Map<String, Value> = Map::new();
        for n in roots.iter().filter(|n| symbols::is_overview_root(n.kind)) {
            let k = symbols::symbol_kind_name(n.kind).to_string();
            let cur = counts.get(&k).and_then(|v| v.as_u64()).unwrap_or(0);
            counts.insert(k, json!(cur + 1));
        }
        let expected = format!("Symbol counts by kind:\n{}", Value::Object(counts));
        assert_eq!(
            render_overview_counts(&overview_depth0_buckets(&roots)),
            expected
        );
        assert_eq!(
            render_overview_counts(&overview_depth0_buckets(&[])),
            "Symbol counts by kind:\n{}"
        );
    }
    #[test]
    fn read_file_range_matches_split_join_oracle() {
        fn old_oracle(
            text: &str,
            start_line: i64,
            end_line: Option<i64>,
            limit: usize,
        ) -> Result<String, usize> {
            let lines = edits::split_display_lines(text);
            let n = lines.len() as i64;
            let mut start = start_line;
            if start < 0 {
                start = (n + start).max(0);
            }
            if start > n {
                start = n;
            }
            let end_excl = match end_line {
                None => n,
                Some(e) => {
                    if e < 0 {
                        (n + e + 1).max(0)
                    } else {
                        e + 1
                    }
                }
            };
            let end_excl = end_excl.clamp(start, n);
            let result = lines[start as usize..end_excl as usize].join("\n");
            let total = result.chars().count();
            if total > limit {
                Err(total)
            } else {
                Ok(result)
            }
        }
        let texts: Vec<&str> = vec![
            "",
            "a",
            "a\n",
            "a\nb\n",
            "a\nb",
            "\n",
            "\n\n",
            "a\r\nb\r\nc",
            "a\rb\nc\r\r\nd",
            "café\n😀 satır\nson\n",
            "bir\niki\nüç\ndört\nbeş",
        ];
        let ranges: Vec<(i64, Option<i64>)> = vec![
            (0, None),
            (0, Some(0)),
            (1, Some(2)),
            (2, Some(100)),
            (-1, None),
            (-100, Some(-1)),
            (0, Some(-2)),
            (100, None),
            (2, Some(1)),
            (-2, Some(-1)),
        ];
        for text in &texts {
            for (start, end) in &ranges {
                let full = old_oracle(text, *start, *end, usize::MAX).unwrap();
                let total = full.chars().count();
                let mut limits = vec![usize::MAX, total, total + 1];
                if total > 0 {
                    limits.push(total - 1);
                }
                limits.push(0);
                for limit in limits {
                    assert_eq!(
                        render_read_file_range(text, *start, *end, limit),
                        old_oracle(text, *start, *end, limit),
                        "text={text:?} start={start} end={end:?} limit={limit}"
                    );
                }
            }
        }
    }
}

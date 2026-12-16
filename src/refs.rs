use anyhow::{Result, bail};
use ignore::WalkBuilder;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::{BuildHasherDefault, Hasher};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;
use tokio::task::JoinSet;

use crate::fsutil::{self, IgnoreMatcher};
use crate::symbols::LspRange;

pub const MAX_INDEX_BYTES: u64 = 32 * 1024 * 1024;
pub(super) type DirStamps = HashMap<PathBuf, (u128, u64)>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefsBackend {
    Auto,
    Lsp,
    Native,
}

pub fn backend_from_env() -> Result<RefsBackend> {
    let raw = crate::fsutil::env_compat("REFS_BACKEND").unwrap_or_default();
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "auto" => Ok(RefsBackend::Auto),
        "lsp" => Ok(RefsBackend::Lsp),
        "native" => Ok(RefsBackend::Native),
        other => bail!(
            "Invalid FASTFIND_REFS_BACKEND (or GLYPH_REFS_BACKEND)='{other}'; expected auto, lsp, or native"
        ),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TokenPos {
    pub line: u32,
    pub col: u32,
    pub len: u32,
}

#[derive(Default)]
struct FastHasher(u64);

impl Hasher for FastHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        const MUL: u64 = 0x517cc1b727220a95;
        let mut h = self.0;
        let (chunks, rem) = bytes.as_chunks::<8>();
        for c in chunks {
            let v = u64::from_ne_bytes(*c);
            h = (h.rotate_left(5) ^ v).wrapping_mul(MUL);
        }
        if !rem.is_empty() {
            let mut v = 0u64;
            for (i, &b) in rem.iter().enumerate() {
                v |= (b as u64) << (i * 8);
            }
            h = (h.rotate_left(5) ^ v).wrapping_mul(MUL);
        }
        self.0 = h;
    }
}

type FastBuildHasher = BuildHasherDefault<FastHasher>;
type TokenMap = HashMap<String, Vec<TokenPos>, FastBuildHasher>;

struct FileEntry {
    path: PathBuf,
    mtime_ns: u128,
    size: u64,
    tokens: TokenMap,
}

pub struct RefIndex {
    files: HashMap<u32, FileEntry>,
    path_to_id: HashMap<PathBuf, u32>,
    dir_stamps: DirStamps,
    ignore_stamps: IgnoreStamps,
    next_id: u32,
    total_bytes: u64,
}

impl Default for RefIndex {
    fn default() -> Self {
        Self::new()
    }
}

fn file_stamp(path: &Path) -> Option<(u128, u64)> {
    let md = fs::metadata(path).ok()?;
    let mtime = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some((mtime, md.len()))
}

/// Dosya damgalarını (mtime_ns, boyut) toplu alır; çok dosyada işi
/// iş parçacıklarına böler, az dosyada tek iş parçacığında kalır. Sıra korunur.
pub(crate) fn file_stamps_parallel(paths: &[&Path]) -> Vec<Option<(u128, u64)>> {
    const PARALLEL_THRESHOLD: usize = 128;
    let sequential = |paths: &[&Path]| paths.iter().map(|p| file_stamp(p)).collect::<Vec<_>>();
    if paths.len() < PARALLEL_THRESHOLD {
        return sequential(paths);
    }
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(8)
        .min(paths.len());
    if workers <= 1 {
        return sequential(paths);
    }
    let chunk = paths.len().div_ceil(workers);
    let mut out = Vec::with_capacity(paths.len());
    std::thread::scope(|scope| {
        let handles: Vec<_> = paths
            .chunks(chunk)
            .map(|c| scope.spawn(move || c.iter().map(|p| file_stamp(p)).collect::<Vec<_>>()))
            .collect();
        for h in handles {
            out.extend(h.join().expect("stamp worker panicked"));
        }
    });
    out
}

pub(super) type IgnoreStamps = Vec<(PathBuf, Option<(u128, u64)>)>;

/// ignore kurallarini belirleyen dosyalarin damgalari. Dizin damgasi
/// dosya icerik duzenlemesinde degismez; bu yuzden .gitignore/.ignore
/// (izlenen dizinlerde var olanlar, atalarda ve standart global
/// konumlardaki sabit adaylar), .git/info/exclude izlenir. Sabit
/// adaylar yokken de saklanir ki sonradan olusmalari yakalansin;
/// izlenen dizinlerde olusma dizin mtime'i ile zaten yakalanir.
pub(super) fn ignore_file_stamps(root: &Path, start: &Path, dirs: &DirStamps) -> IgnoreStamps {
    let mut out: IgnoreStamps = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let push_existing = |p: PathBuf, out: &mut IgnoreStamps, seen: &mut HashSet<PathBuf>| {
        if seen.insert(p.clone())
            && let Some(s) = file_stamp(&p)
        {
            out.push((p, Some(s)));
        }
    };
    let push_always = |p: PathBuf, out: &mut IgnoreStamps, seen: &mut HashSet<PathBuf>| {
        if seen.insert(p.clone()) {
            let s = file_stamp(&p);
            out.push((p, s));
        }
    };
    for d in dirs.keys() {
        push_existing(d.join(".gitignore"), &mut out, &mut seen);
        push_existing(d.join(".ignore"), &mut out, &mut seen);
    }
    // Yuruus kokunden proje kokune kadarki ara dizinlerin ignore
    // dosyalari (adli-dizin yuruyusunde): icerik duzenlemeleri yakalanmali.
    for a in start.ancestors() {
        push_always(a.join(".gitignore"), &mut out, &mut seen);
        push_always(a.join(".ignore"), &mut out, &mut seen);
        if a == root {
            break;
        }
    }
    for a in root.ancestors().skip(1) {
        push_always(a.join(".gitignore"), &mut out, &mut seen);
        push_always(a.join(".ignore"), &mut out, &mut seen);
    }
    push_always(
        root.join(".git").join("info").join("exclude"),
        &mut out,
        &mut seen,
    );
    if let Some(x) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        push_always(
            PathBuf::from(x).join("git").join("ignore"),
            &mut out,
            &mut seen,
        );
    }
    if let Some(h) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        push_always(
            PathBuf::from(h).join(".config").join("git").join("ignore"),
            &mut out,
            &mut seen,
        );
    }
    out
}

pub(super) fn ignore_stamps_match(stamps: &IgnoreStamps) -> bool {
    stamps.iter().all(|(p, s)| &file_stamp(p) == s)
}

pub(super) fn dir_stamp(path: &Path) -> Option<(u128, u64)> {
    let md = fs::metadata(path).ok()?;
    if !md.is_dir() {
        return None;
    }
    let mtime = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some((mtime, md.len()))
}

pub(super) fn walk_files_and_dirs(
    root: &Path,
    start: &Path,
    ignored: &[String],
    extensions: &[String],
) -> Result<(Vec<PathBuf>, DirStamps, IgnoreStamps)> {
    walk_files_and_dirs_impl(root, start, ignored, Some(extensions), true)
}

/// find_file dosya listesi: uzanti filtresi yok; respect_ignore=false
/// fsutil::walk_unfiltered ile ayni kurulumu kullanir (yalniz gizli
/// atlanir), ignore damgasi tutulmaz.
pub(super) fn walk_find_files_and_dirs(
    root: &Path,
    start: &Path,
    ignored: &[String],
    respect_ignore: bool,
) -> Result<(Vec<PathBuf>, DirStamps, IgnoreStamps)> {
    walk_files_and_dirs_impl(root, start, ignored, None, respect_ignore)
}

fn walk_files_and_dirs_impl(
    root: &Path,
    start: &Path,
    ignored: &[String],
    extensions: Option<&[String]>,
    respect_ignore: bool,
) -> Result<(Vec<PathBuf>, DirStamps, IgnoreStamps)> {
    let ignore_matcher = IgnoreMatcher::new(ignored);
    let ext_set: Option<HashSet<String>> =
        extensions.map(|exts| exts.iter().map(|e| e.to_ascii_lowercase()).collect());
    let root_b = root.to_path_buf();
    let mut builder = WalkBuilder::new(start);
    if respect_ignore {
        builder
            .hidden(true)
            .git_ignore(true)
            .git_global(true)
            .require_git(false);
    } else {
        builder
            .hidden(true)
            .parents(false)
            .git_ignore(false)
            .git_global(false)
            .git_exclude(false)
            .ignore(false);
    }
    builder.filter_entry(move |entry| {
        if entry.depth() == 0 || !respect_ignore {
            return true;
        }
        if let Some(exts) = &ext_set
            && entry.file_type().is_some_and(|t| t.is_file())
        {
            let ext = entry
                .path()
                .extension()
                .map(|e| e.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            if !exts.contains(&ext) {
                return false;
            }
        }
        let rel = fsutil::rel_string(&root_b, entry.path());
        !ignore_matcher.is_ignored(&rel)
    });
    // Uzantı filtresi yukarıdaki filter_entry'de zaten uygulandı.
    let mut files = Vec::new();
    let mut dirs = HashMap::new();
    for entry in builder.build() {
        let Ok(entry) = entry else {
            continue;
        };
        let path = entry.path().to_path_buf();
        if entry.file_type().is_some_and(|t| t.is_dir()) {
            if let Some(stamp) = dir_stamp(&path) {
                dirs.insert(path, stamp);
            }
            continue;
        }
        if entry.file_type().is_some_and(|t| t.is_file()) {
            files.push(path);
        }
    }
    files.sort();
    let ignore_stamps = if respect_ignore {
        ignore_file_stamps(root, start, &dirs)
    } else {
        Vec::new()
    };
    Ok((files, dirs, ignore_stamps))
}

impl RefIndex {
    pub fn new() -> Self {
        RefIndex {
            files: HashMap::new(),
            path_to_id: HashMap::new(),
            dir_stamps: HashMap::new(),
            ignore_stamps: Vec::new(),
            next_id: 1,
            total_bytes: 0,
        }
    }

    pub fn indexed_files(&self) -> usize {
        self.files.len()
    }

    pub fn indexed_bytes(&self) -> u64 {
        self.total_bytes
    }

    fn remove_file(&mut self, id: u32) {
        let Some(entry) = self.files.remove(&id) else {
            return;
        };
        if self.path_to_id.get(&entry.path) == Some(&id) {
            self.path_to_id.remove(&entry.path);
        }
        self.total_bytes = self.total_bytes.saturating_sub(entry.size);
    }

    fn insert_file(&mut self, path: PathBuf, mtime_ns: u128, size: u64, tokens: TokenMap) {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.files.insert(
            id,
            FileEntry {
                path: path.clone(),
                mtime_ns,
                size,
                tokens,
            },
        );
        self.path_to_id.insert(path, id);
        self.total_bytes += size;
    }

    /// Incrementally refreshes the in-memory index: removed files are dropped,
    /// unchanged files are skipped by (mtime, size), and changed/new files are
    /// re-tokenized in parallel up to the total byte budget.
    pub async fn refresh(
        &mut self,
        root: &Path,
        ignored: &[String],
        extensions: &[String],
    ) -> Result<()> {
        let dirs_dirty = self.dir_stamps.is_empty()
            || !ignore_stamps_match(&self.ignore_stamps)
            || self
                .dir_stamps
                .iter()
                .any(|(p, stamp)| dir_stamp(p).as_ref() != Some(stamp));
        let mut changed: Vec<(PathBuf, Option<u32>, u128, u64)> = Vec::new();
        if dirs_dirty {
            let (files, dirs, ignore_stamps) =
                walk_files_and_dirs(root, root, ignored, extensions)?;
            self.dir_stamps = dirs;
            self.ignore_stamps = ignore_stamps;
            let current: HashSet<&Path> = files.iter().map(|p| p.as_path()).collect();
            let stale_ids: Vec<u32> = self
                .files
                .iter()
                .filter(|(_, entry)| !current.contains(entry.path.as_path()))
                .map(|(id, _)| *id)
                .collect();
            for id in stale_ids {
                self.remove_file(id);
            }
            let paths: Vec<&Path> = files.iter().map(|p| p.as_path()).collect();
            let stamps = file_stamps_parallel(&paths);
            let mut remove_ids = Vec::new();
            for (path, stamp) in files.into_iter().zip(stamps) {
                let Some((mtime_ns, size)) = stamp else {
                    if let Some(id) = self.path_to_id.get(&path).copied() {
                        remove_ids.push(id);
                    }
                    continue;
                };
                if let Some(id) = self.path_to_id.get(&path).copied() {
                    if let Some(entry) = self.files.get(&id)
                        && entry.mtime_ns == mtime_ns
                        && entry.size == size
                    {
                        continue;
                    }
                    changed.push((path, Some(id), mtime_ns, size));
                } else {
                    changed.push((path, None, mtime_ns, size));
                }
            }
            for id in remove_ids {
                self.remove_file(id);
            }
        } else {
            let items: Vec<(u32, &Path)> = self
                .files
                .iter()
                .map(|(id, entry)| (*id, entry.path.as_path()))
                .collect();
            let paths: Vec<&Path> = items.iter().map(|(_, p)| *p).collect();
            let stamps = file_stamps_parallel(&paths);
            let mut missing = Vec::new();
            for ((id, path), stamp) in items.into_iter().zip(stamps) {
                match stamp {
                    Some((mtime_ns, size)) => {
                        let entry = self.files.get(&id).expect("indexed entry");
                        if entry.mtime_ns != mtime_ns || entry.size != size {
                            changed.push((path.to_path_buf(), Some(id), mtime_ns, size));
                        }
                    }
                    None => missing.push(id),
                }
            }
            for id in missing {
                self.remove_file(id);
            }
        }
        if changed.is_empty() {
            return Ok(());
        }

        // Keep the total indexed source size bounded. Existing versions of
        // changed files are removed first, so their old bytes do not count.
        let mut base_bytes = self.total_bytes;
        let mut changed_ids: HashSet<u32> = HashSet::new();
        for (_, old_id, _, _) in &changed {
            if let Some(id) = old_id
                && let Some(entry) = self.files.get(id)
                && changed_ids.insert(*id)
            {
                base_bytes = base_bytes.saturating_sub(entry.size);
            }
        }

        let mut to_scan: Vec<(PathBuf, Option<u32>, u128, u64)> = Vec::new(); // drained below
        let mut drop_ids: Vec<u32> = Vec::new();
        let mut projected = base_bytes;
        for (path, old_id, mtime_ns, size) in changed {
            if projected.saturating_add(size) > MAX_INDEX_BYTES {
                if let Some(id) = old_id {
                    drop_ids.push(id);
                }
                continue;
            }
            projected += size;
            to_scan.push((path, old_id, mtime_ns, size));
        }
        for id in drop_ids {
            self.remove_file(id);
        }
        if to_scan.is_empty() {
            return Ok(());
        }

        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(1, 16);
        let chunk_size = to_scan.len().div_ceil(workers).max(1);
        let mut set = JoinSet::new();
        while !to_scan.is_empty() {
            let take = chunk_size.min(to_scan.len());
            let chunk: Vec<_> = to_scan.drain(..take).collect();
            set.spawn(async move {
                let mut out = Vec::with_capacity(chunk.len());
                for (path, old_id, mtime_ns, size) in chunk {
                    let tokens = fs::read_to_string(&path)
                        .ok()
                        .map(|text| tokenize_text(&path, &text));
                    out.push((path, old_id, mtime_ns, size, tokens));
                }
                out
            });
        }
        while let Some(joined) = set.join_next().await {
            let Ok(items) = joined else {
                continue;
            };
            for (path, old_id, mtime_ns, size, tokens) in items {
                if let Some(id) = old_id {
                    self.remove_file(id);
                }
                if let Some(tokens) = tokens {
                    self.insert_file(path, mtime_ns, size, tokens);
                }
            }
        }
        Ok(())
    }

    pub fn locations(&self, identifier: &str) -> Vec<(PathBuf, LspRange)> {
        let mut out = Vec::new();
        for entry in self.files.values() {
            if let Some(positions) = entry.tokens.get(identifier) {
                for p in positions {
                    out.push((
                        entry.path.clone(),
                        LspRange {
                            start_line: p.line,
                            start_char: p.col,
                            end_line: p.line,
                            end_char: p.col + p.len,
                        },
                    ));
                }
            }
        }
        out.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then(a.1.start_line.cmp(&b.1.start_line))
                .then(a.1.start_char.cmp(&b.1.start_char))
        });
        out
    }
}

pub fn identifier_positions(path: &Path, text: &str, name: &str) -> Vec<TokenPos> {
    tokenize_text(path, text).remove(name).unwrap_or_default()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Syntax {
    Rust,
    Js,
    Python,
    Ruby,
    Bash,
    C,
    Go,
}

fn syntax_for_path(path: &Path) -> Syntax {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "rs" => Syntax::Rust,
        "ts" | "tsx" | "js" | "jsx" | "mts" | "cts" | "mjs" | "cjs" => Syntax::Js,
        "py" | "pyi" | "pyw" => Syntax::Python,
        "rb" | "rbw" | "rake" | "gemspec" => Syntax::Ruby,
        "sh" | "bash" | "zsh" | "ksh" => Syntax::Bash,
        "go" => Syntax::Go,
        _ => Syntax::C,
    }
}

fn is_keyword(syntax: Syntax, name: &str) -> bool {
    match syntax {
        Syntax::Js => matches!(
            name,
            "as" | "async"
                | "await"
                | "break"
                | "case"
                | "catch"
                | "class"
                | "const"
                | "continue"
                | "debugger"
                | "default"
                | "delete"
                | "do"
                | "else"
                | "enum"
                | "export"
                | "extends"
                | "false"
                | "finally"
                | "for"
                | "from"
                | "function"
                | "if"
                | "implements"
                | "import"
                | "in"
                | "instanceof"
                | "interface"
                | "let"
                | "new"
                | "null"
                | "of"
                | "private"
                | "protected"
                | "public"
                | "readonly"
                | "return"
                | "static"
                | "super"
                | "switch"
                | "this"
                | "throw"
                | "true"
                | "try"
                | "type"
                | "typeof"
                | "var"
                | "void"
                | "while"
                | "with"
                | "yield"
        ),
        Syntax::Rust => matches!(
            name,
            "Self"
                | "as"
                | "async"
                | "await"
                | "break"
                | "const"
                | "continue"
                | "crate"
                | "dyn"
                | "else"
                | "enum"
                | "extern"
                | "false"
                | "fn"
                | "for"
                | "if"
                | "impl"
                | "in"
                | "let"
                | "loop"
                | "match"
                | "mod"
                | "move"
                | "mut"
                | "pub"
                | "ref"
                | "return"
                | "self"
                | "static"
                | "struct"
                | "super"
                | "trait"
                | "true"
                | "type"
                | "unsafe"
                | "use"
                | "where"
                | "while"
        ),
        Syntax::Python => matches!(
            name,
            "False"
                | "None"
                | "True"
                | "and"
                | "as"
                | "assert"
                | "async"
                | "await"
                | "break"
                | "class"
                | "continue"
                | "def"
                | "del"
                | "elif"
                | "else"
                | "except"
                | "finally"
                | "for"
                | "from"
                | "global"
                | "if"
                | "import"
                | "in"
                | "is"
                | "lambda"
                | "nonlocal"
                | "not"
                | "or"
                | "pass"
                | "raise"
                | "return"
                | "try"
                | "while"
                | "with"
                | "yield"
        ),
        Syntax::Ruby => matches!(
            name,
            "BEGIN"
                | "END"
                | "alias"
                | "and"
                | "begin"
                | "break"
                | "case"
                | "class"
                | "def"
                | "defined?"
                | "do"
                | "else"
                | "elsif"
                | "end"
                | "ensure"
                | "false"
                | "for"
                | "if"
                | "in"
                | "module"
                | "next"
                | "nil"
                | "not"
                | "or"
                | "redo"
                | "rescue"
                | "retry"
                | "return"
                | "self"
                | "super"
                | "then"
                | "true"
                | "undef"
                | "unless"
                | "until"
                | "when"
                | "while"
                | "yield"
        ),
        Syntax::Bash => matches!(
            name,
            "case"
                | "do"
                | "done"
                | "elif"
                | "else"
                | "esac"
                | "fi"
                | "for"
                | "function"
                | "if"
                | "in"
                | "select"
                | "then"
                | "time"
                | "until"
                | "while"
        ),
        Syntax::Go => matches!(
            name,
            "break"
                | "case"
                | "chan"
                | "const"
                | "continue"
                | "default"
                | "defer"
                | "else"
                | "fallthrough"
                | "false"
                | "for"
                | "func"
                | "go"
                | "goto"
                | "if"
                | "import"
                | "interface"
                | "map"
                | "nil"
                | "package"
                | "range"
                | "return"
                | "select"
                | "struct"
                | "switch"
                | "true"
                | "type"
                | "var"
        ),
        Syntax::C => matches!(
            name,
            "auto"
                | "bool"
                | "break"
                | "case"
                | "catch"
                | "char"
                | "class"
                | "const"
                | "constexpr"
                | "continue"
                | "default"
                | "delete"
                | "do"
                | "double"
                | "else"
                | "enum"
                | "explicit"
                | "extern"
                | "false"
                | "float"
                | "for"
                | "friend"
                | "goto"
                | "if"
                | "inline"
                | "int"
                | "long"
                | "mutable"
                | "namespace"
                | "new"
                | "noexcept"
                | "nullptr"
                | "operator"
                | "override"
                | "private"
                | "protected"
                | "public"
                | "register"
                | "return"
                | "short"
                | "signed"
                | "sizeof"
                | "static"
                | "struct"
                | "switch"
                | "template"
                | "this"
                | "throw"
                | "true"
                | "try"
                | "typedef"
                | "typename"
                | "union"
                | "unsigned"
                | "using"
                | "virtual"
                | "void"
                | "volatile"
                | "while"
        ),
    }
}

struct Lexer<'a> {
    syntax: Syntax,
    text: &'a str,
    bytes: &'a [u8],
    i: usize,
    line: u32,
    col: u32,
    out: TokenMap,
}

impl<'a> Lexer<'a> {
    fn new(syntax: Syntax, text: &'a str) -> Self {
        let cap = (text.len() / 24).clamp(8, 32_768);
        Lexer {
            syntax,
            text,
            bytes: text.as_bytes(),
            i: 0,
            line: 0,
            col: 0,
            out: TokenMap::with_capacity_and_hasher(cap, FastBuildHasher::default()),
        }
    }

    fn peek_char(&self) -> Option<char> {
        self.text[self.i..].chars().next()
    }

    #[inline]
    fn bump_ascii(&mut self) {
        let b = self.bytes[self.i];
        self.i += 1;
        if b == b'\n' {
            self.line += 1;
            self.col = 0;
        } else {
            self.col += 1;
        }
    }

    #[inline]
    fn bump(&mut self) -> Option<char> {
        let b = *self.bytes.get(self.i)?;
        if b < 0x80 {
            self.i += 1;
            if b == b'\n' {
                self.line += 1;
                self.col = 0;
            } else {
                self.col += 1;
            }
            return Some(b as char);
        }
        let ch = self.text[self.i..].chars().next()?;
        self.i += ch.len_utf8();
        self.col += ch.len_utf16() as u32;
        Some(ch)
    }

    fn skip_line(&mut self) {
        while self.i < self.bytes.len() {
            let b = self.bytes[self.i];
            if b == b'\n' {
                break;
            }
            if b < 0x80 {
                self.bump_ascii();
            } else {
                self.bump();
            }
        }
    }

    fn skip_block(&mut self, nested: bool) {
        self.bump_ascii();
        self.bump_ascii();
        let mut depth = 1usize;
        while self.i < self.bytes.len() {
            let b = self.bytes[self.i];
            if nested && b == b'/' && self.bytes.get(self.i + 1) == Some(&b'*') {
                self.bump_ascii();
                self.bump_ascii();
                depth += 1;
            } else if b == b'*' && self.bytes.get(self.i + 1) == Some(&b'/') {
                self.bump_ascii();
                self.bump_ascii();
                depth -= 1;
                if depth == 0 {
                    break;
                }
            } else if b < 0x80 {
                self.bump_ascii();
            } else {
                self.bump();
            }
        }
    }

    fn skip_quoted(&mut self, quote: u8, allow_newline: bool) {
        self.bump_ascii();
        while self.i < self.bytes.len() {
            let b = self.bytes[self.i];
            if b == b'\\' {
                self.bump_ascii();
                if self.i < self.bytes.len() {
                    if self.bytes[self.i] < 0x80 {
                        self.bump_ascii();
                    } else {
                        self.bump();
                    }
                }
                continue;
            }
            if b == quote {
                self.bump_ascii();
                break;
            }
            if b == b'\n' && !allow_newline {
                self.bump_ascii();
                break;
            }
            if b < 0x80 {
                self.bump_ascii();
            } else {
                self.bump();
            }
        }
    }

    fn skip_triple(&mut self, quote: u8) {
        for _ in 0..3 {
            self.bump_ascii();
        }
        while self.i < self.bytes.len() {
            if self.bytes[self.i] == quote
                && self.bytes.get(self.i + 1) == Some(&quote)
                && self.bytes.get(self.i + 2) == Some(&quote)
            {
                for _ in 0..3 {
                    self.bump_ascii();
                }
                return;
            }
            let b = self.bytes[self.i];
            if b == b'\\' {
                self.bump_ascii();
                if self.i < self.bytes.len() {
                    if self.bytes[self.i] < 0x80 {
                        self.bump_ascii();
                    } else {
                        self.bump();
                    }
                }
            } else if b < 0x80 {
                self.bump_ascii();
            } else {
                self.bump();
            }
        }
    }

    fn rust_raw_prefix(&self) -> Option<(usize, usize)> {
        let rest = &self.bytes[self.i..];
        let prefix_bytes =
            if rest.starts_with(b"br") || rest.starts_with(b"rb") || rest.starts_with(b"cr") {
                2
            } else if rest.first() == Some(&b'r') {
                1
            } else {
                return None;
            };
        let after = &rest[prefix_bytes..];
        let hashes = after.iter().take_while(|&&b| b == b'#').count();
        if after.get(hashes) == Some(&b'"') {
            Some((prefix_bytes + hashes + 1, hashes))
        } else {
            None
        }
    }

    fn skip_rust_raw(&mut self) {
        let Some((open_len, hashes)) = self.rust_raw_prefix() else {
            self.bump();
            return;
        };
        for _ in 0..open_len {
            self.bump_ascii();
        }
        let close_len = 1 + hashes;
        while self.i < self.bytes.len() {
            if self.bytes[self.i] == b'"' {
                let after = self.i + 1;
                if after + hashes <= self.bytes.len()
                    && self.bytes[after..after + hashes].iter().all(|&b| b == b'#')
                {
                    for _ in 0..close_len {
                        self.bump_ascii();
                    }
                    return;
                }
            }
            if self.bytes[self.i] < 0x80 {
                self.bump_ascii();
            } else {
                self.bump();
            }
        }
    }

    fn skip_rust_lifetime(&mut self) {
        self.bump_ascii(); // '
        while self.i < self.bytes.len() {
            let b = self.bytes[self.i];
            if b == b'_' || b.is_ascii_alphanumeric() {
                self.bump_ascii();
            } else if b >= 0x80 {
                let ch = self.peek_char().unwrap();
                if ch == '_' || ch.is_alphanumeric() {
                    self.bump();
                } else {
                    break;
                }
            } else {
                break;
            }
        }
    }

    fn scan_ident(&mut self) {
        let start_i = self.i;
        let start_line = self.line;
        let start_col = self.col;
        let js = self.syntax == Syntax::Js;
        let mut ascii_only = true;
        while self.i < self.bytes.len() {
            let b = self.bytes[self.i];
            if b == b'_' || b.is_ascii_alphanumeric() || (js && b == b'$') {
                self.i += 1;
                self.col += 1;
            } else if b < 0x80 {
                break;
            } else {
                let ch = self.peek_char().unwrap();
                if ch == '_' || ch.is_alphanumeric() || (js && ch == '$') {
                    ascii_only = false;
                    self.bump();
                } else {
                    break;
                }
            }
        }
        let name = &self.text[start_i..self.i];
        if is_keyword(self.syntax, name) {
            return;
        }
        let len = if ascii_only {
            (self.i - start_i) as u32
        } else {
            name.encode_utf16().count() as u32
        };
        let pos = TokenPos {
            line: start_line,
            col: start_col,
            len,
        };
        if let Some(vec) = self.out.get_mut(name) {
            vec.push(pos);
        } else {
            self.out.insert(name.to_string(), vec![pos]);
        }
    }

    fn scan_number(&mut self) {
        while self.i < self.bytes.len() {
            let b = self.bytes[self.i];
            if b.is_ascii_alphanumeric() || b == b'_' {
                self.i += 1;
                self.col += 1;
            } else {
                break;
            }
        }
    }

    fn js_template(&mut self) {
        self.bump_ascii(); // `
        while self.i < self.bytes.len() {
            let b = self.bytes[self.i];
            if b == b'\\' {
                self.bump_ascii();
                if self.i < self.bytes.len() {
                    if self.bytes[self.i] < 0x80 {
                        self.bump_ascii();
                    } else {
                        self.bump();
                    }
                }
                continue;
            }
            if b == b'`' {
                self.bump_ascii();
                return;
            }
            if b == b'$' && self.bytes.get(self.i + 1) == Some(&b'{') {
                self.bump_ascii();
                self.bump_ascii();
                self.scan_code(Some(1));
                continue;
            }
            if b < 0x80 {
                self.bump_ascii();
            } else {
                self.bump();
            }
        }
    }

    fn scan_code(&mut self, mut expr_depth: Option<u32>) {
        let slash_comments = !matches!(self.syntax, Syntax::Python | Syntax::Ruby | Syntax::Bash);
        let hash_comments = matches!(self.syntax, Syntax::Python | Syntax::Ruby | Syntax::Bash);
        let js = self.syntax == Syntax::Js;
        while self.i < self.bytes.len() {
            let b = self.bytes[self.i];
            // Sıcak yol: harf, rakam ve boşluk çoğunlukta; diğer
            // denetimlere girmeden doğrudan ilerle.
            if b.is_ascii_alphabetic() || b == b'_' || (js && b == b'$') {
                if self.syntax == Syntax::Rust && matches!(b, b'r' | b'b' | b'c') {
                    if (b == b'b' || b == b'c') && self.bytes.get(self.i + 1) == Some(&b'\'') {
                        self.bump_ascii();
                        self.skip_quoted(b'\'', false);
                        continue;
                    }
                    if self.rust_raw_prefix().is_some() {
                        self.skip_rust_raw();
                        continue;
                    }
                }
                if self.syntax == Syntax::Python
                    && matches!(b, b'r' | b'R' | b'b' | b'B' | b'u' | b'U' | b'f' | b'F')
                {
                    let rest = &self.bytes[self.i..];
                    let mut plen = 1usize;
                    if rest.len() >= 2 && matches!(rest[1], b'r' | b'R' | b'b' | b'B' | b'f' | b'F')
                    {
                        plen = 2;
                    }
                    if let Some(&quote) = rest.get(plen)
                        && (quote == b'"' || quote == b'\'')
                    {
                        for _ in 0..plen {
                            self.bump_ascii();
                        }
                        if self.bytes.get(self.i + 1) == Some(&quote)
                            && self.bytes.get(self.i + 2) == Some(&quote)
                        {
                            self.skip_triple(quote);
                        } else {
                            self.skip_quoted(quote, false);
                        }
                        continue;
                    }
                }
                self.scan_ident();
                continue;
            }
            if b.is_ascii_digit() {
                self.scan_number();
                continue;
            }
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.bump_ascii();
                continue;
            }
            if b == b'"' || b == b'\'' || b == b'`' {
                if self.syntax == Syntax::Python
                    && (b == b'"' || b == b'\'')
                    && self.bytes.get(self.i + 1) == Some(&b)
                    && self.bytes.get(self.i + 2) == Some(&b)
                {
                    self.skip_triple(b);
                    continue;
                }
                match self.syntax {
                    Syntax::Js if b == b'`' => {
                        self.js_template();
                        continue;
                    }
                    Syntax::Go if b == b'`' => {
                        self.skip_quoted(b, true);
                        continue;
                    }
                    Syntax::Rust if b == b'\'' => {
                        let rest = &self.bytes[self.i + 1..];
                        let is_char = if rest.first() == Some(&b'\\') {
                            true
                        } else {
                            let s = &self.text[self.i + 1..];
                            let mut chars = s.chars();
                            match (chars.next(), chars.next()) {
                                (Some(_), Some(next)) => next == '\'',
                                _ => false,
                            }
                        };
                        if is_char {
                            self.skip_quoted(b'\'', false);
                        } else {
                            self.skip_rust_lifetime();
                        }
                        continue;
                    }
                    _ => {
                        self.skip_quoted(b, false);
                        continue;
                    }
                }
            }
            if slash_comments && b == b'/' {
                let next = self.bytes.get(self.i + 1).copied();
                if next == Some(b'/') {
                    self.skip_line();
                    continue;
                }
                if next == Some(b'*') {
                    self.skip_block(self.syntax == Syntax::Rust);
                    continue;
                }
            }
            if hash_comments && b == b'#' {
                self.skip_line();
                continue;
            }
            if expr_depth.is_some() {
                if b == b'{' {
                    self.bump_ascii();
                    if let Some(d) = expr_depth.as_mut() {
                        *d += 1;
                    }
                    continue;
                }
                if b == b'}' {
                    self.bump_ascii();
                    if let Some(d) = expr_depth.as_mut() {
                        *d = d.saturating_sub(1);
                        if *d == 0 {
                            return;
                        }
                    }
                    continue;
                }
            }
            if b < 0x80 {
                self.bump_ascii();
                continue;
            }
            let Some(ch) = self.peek_char() else {
                break;
            };
            if ch == '_' || ch.is_alphabetic() || (js && ch == '$') {
                self.scan_ident();
            } else {
                self.bump();
            }
        }
    }
}

fn tokenize_text(path: &Path, text: &str) -> TokenMap {
    let syntax = syntax_for_path(path);
    let mut lexer = Lexer::new(syntax, text);
    lexer.scan_code(None);
    lexer.out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "fastfind-refs-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn identifier_boundary_is_exact() {
        let tokens = tokenize_text(
            Path::new("a.ts"),
            "const foobar = 1;\nconst foo = foobar + foo_bar + $foo;\n",
        );
        let foo = tokens.get("foo").unwrap();
        assert_eq!(foo.len(), 1);
        assert_eq!(foo[0].line, 1);
        assert!(tokens.contains_key("foobar"));
        assert!(tokens.contains_key("foo_bar"));
        assert!(tokens.contains_key("$foo"));
    }

    #[test]
    fn comments_and_strings_are_excluded() {
        let tokens = tokenize_text(
            Path::new("a.ts"),
            "// foo comment\n/* foo block */\nconst s = \"foo ${foo}\";\nconst t = `foo`;\nconst foo = 1;\n",
        );
        let foo = tokens.get("foo").unwrap();
        assert_eq!(foo.len(), 1);
        assert_eq!(foo[0].line, 4);
    }

    #[test]
    fn template_expressions_are_scanned() {
        let tokens = tokenize_text(Path::new("a.ts"), "const s = `x ${foo(bar)} y`;\n");
        assert_eq!(tokens.get("foo").unwrap()[0].line, 0);
        assert_eq!(tokens.get("bar").unwrap()[0].line, 0);
    }

    #[tokio::test]
    async fn incremental_refresh_and_deleted_file() {
        let root = temp_dir("inc");
        let a = root.join("a.ts");
        let b = root.join("b.ts");
        fs::write(&a, "const alpha = 1;\nconst x = alpha;\n").unwrap();
        fs::write(&b, "const alpha = 2;\n").unwrap();
        let exts = vec!["ts".to_string()];
        let mut idx = RefIndex::new();
        idx.refresh(&root, &[], &exts).await.unwrap();
        assert_eq!(idx.indexed_files(), 2);
        assert_eq!(idx.locations("alpha").len(), 3);

        fs::write(&b, "const beta = alpha;\n").unwrap();
        idx.refresh(&root, &[], &exts).await.unwrap();
        let locs = idx.locations("alpha");
        assert_eq!(locs.len(), 3);

        fs::remove_file(&a).unwrap();
        idx.refresh(&root, &[], &exts).await.unwrap();
        assert_eq!(idx.indexed_files(), 1);
        let locs = idx.locations("alpha");
        assert_eq!(locs.len(), 1);
        assert!(locs[0].0.ends_with("b.ts"));

        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn parallel_stamp_refresh_many_files() {
        // 200 dosya paralel damga yolunu (>128 esik) kullanir; yerinde
        // degisiklik (dirty olmayan dal), silme ve yeni dosya (yuruyus
        // dali) dogru islenmeli.
        let root = temp_dir("many");
        let exts = vec!["ts".to_string()];
        for i in 0..200 {
            fs::write(
                root.join(format!("f{i}.ts")),
                format!("const alpha = {i};\nconst u{i} = alpha;\n"),
            )
            .unwrap();
        }
        let mut idx = RefIndex::new();
        idx.refresh(&root, &[], &exts).await.unwrap();
        assert_eq!(idx.indexed_files(), 200);
        assert_eq!(idx.locations("alpha").len(), 400);
        assert_eq!(idx.locations("missing_token_xyz").len(), 0);

        // Yerinde degisiklik: dizin damgasi degismez, dosya damgasi degisir.
        fs::write(root.join("f77.ts"), "const beta = alpha;\n").unwrap();
        idx.refresh(&root, &[], &exts).await.unwrap();
        assert_eq!(idx.locations("alpha").len(), 399);
        assert_eq!(idx.locations("beta").len(), 1);

        // Silme ve yeni dosya: dizin damgasi degisir, tam yuruyus dali calisir.
        fs::remove_file(root.join("f78.ts")).unwrap();
        fs::write(root.join("new.ts"), "const alpha = 1;\nalpha;\n").unwrap();
        idx.refresh(&root, &[], &exts).await.unwrap();
        assert_eq!(idx.indexed_files(), 200);
        assert_eq!(idx.locations("alpha").len(), 399);
        assert!(idx.locations("alpha")[0].0.ends_with("f0.ts"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn ignored_paths_and_extensions_are_honored() {
        let root = temp_dir("ignored");
        fs::create_dir_all(root.join("gen")).unwrap();
        fs::write(root.join("a.ts"), "const alpha = 1;\n").unwrap();
        fs::write(root.join("gen").join("b.ts"), "const alpha = 2;\n").unwrap();
        fs::write(root.join("c.py"), "alpha = 1\n").unwrap();
        let mut idx = RefIndex::new();
        idx.refresh(&root, &["gen/**".to_string()], &["ts".to_string()])
            .await
            .unwrap();
        assert_eq!(idx.indexed_files(), 1);
        assert_eq!(idx.locations("alpha").len(), 1);
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn gitignore_content_edit_refreshes_index() {
        // .gitignore icerik duzenlemesi dizin mtime'ini degistirmez;
        // indeks yine de iki yonde de guncellenmeli.
        let root = temp_dir("gitignore-edit");
        fs::write(root.join("a.ts"), "const alpha = 1;\n").unwrap();
        fs::write(root.join("b.ts"), "const alpha = 2;\n").unwrap();
        fs::write(root.join(".gitignore"), "b.ts\n").unwrap();
        let exts = vec!["ts".to_string()];
        let mut idx = RefIndex::new();
        idx.refresh(&root, &[], &exts).await.unwrap();
        assert_eq!(idx.indexed_files(), 1);
        fs::write(root.join(".gitignore"), "# nothing ignored\n").unwrap();
        idx.refresh(&root, &[], &exts).await.unwrap();
        assert_eq!(idx.indexed_files(), 2);
        fs::write(root.join(".gitignore"), "a.ts\n").unwrap();
        idx.refresh(&root, &[], &exts).await.unwrap();
        assert_eq!(idx.indexed_files(), 1);
        assert!(idx.locations("alpha")[0].0.ends_with("b.ts"));
        fs::remove_dir_all(&root).unwrap();
    }
}

//! Filesystem helpers for the fastfind toolkit: root-scoped path resolution,
//! ignore-aware project walking, fnmatch/glob matching, directory listing and
//! regex-based pattern search. Mirrors the Serena (Python) tool semantics.

use anyhow::{Context, Result, bail};
use globset::GlobMatcher;
use ignore::WalkBuilder;
use regex::Regex;
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Yeni `FASTFIND_*` değişkenini okur; tanımlı değilse eski `GLYPH_*` adına düşer.
pub fn env_compat(name: &str) -> Option<String> {
    std::env::var(format!("FASTFIND_{name}"))
        .ok()
        .or_else(|| std::env::var(format!("GLYPH_{name}")).ok())
}

/// Directories that are always skipped by every tool, in addition to any
/// user-provided ignore patterns.
pub const DEFAULT_IGNORED_DIRS: &[&str] = &[
    ".git",
    ".serena",
    "node_modules",
    "__pycache__",
    ".venv",
    "venv",
    "target",
    "dist",
    "build",
    ".next",
    ".mypy_cache",
    ".pytest_cache",
    ".idea",
    ".vscode",
];

/// Common source-code extensions used by code-file filtering.
pub const CODE_EXTENSIONS: &[&str] = &[
    "rs", "py", "pyi", "ts", "tsx", "js", "jsx", "mjs", "cjs", "go", "java", "c", "h", "cc", "cpp",
    "hpp", "cxx", "cs", "rb", "php", "swift", "kt", "kts", "scala", "sh", "bash", "zsh", "lua",
    "pl", "r", "m", "ex", "exs", "erl", "hs", "ml", "clj", "sql", "vue", "svelte", "html", "css",
    "scss", "json", "yaml", "yml", "toml", "md", "tex",
];

// ---------------------------------------------------------------------------
// Path resolution
// ---------------------------------------------------------------------------

/// Resolve a user-provided relative path against the project root.
///
/// Empty strings and "." resolve to the root itself. Absolute paths are
/// rejected, as are paths whose ".." components escape the root or whose
/// symlinks lead outside the canonical root. For paths that do not exist yet,
/// the nearest existing ancestor is canonicalized and the remaining components
/// are appended, so new files inside the root still resolve.
pub fn resolve_within_root(root: &Path, rel: &str) -> Result<PathBuf> {
    let canonical_root = fs::canonicalize(root)
        .with_context(|| format!("cannot resolve project root: {}", root.display()))?;
    let p = Path::new(rel);
    if p.is_absolute() {
        bail!("absolute path is not allowed: {rel}");
    }

    let mut comps: Vec<std::ffi::OsString> = Vec::new();
    for comp in p.components() {
        match comp {
            Component::Normal(c) => comps.push(c.to_os_string()),
            Component::CurDir => {}
            Component::ParentDir => {
                if comps.pop().is_none() {
                    bail!("path escapes the project root: {rel}");
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                bail!("absolute path is not allowed: {rel}");
            }
        }
    }

    let mut lexical = canonical_root.clone();
    for c in &comps {
        lexical.push(c);
    }

    // Find the deepest existing ancestor (including broken symlinks, which
    // must not be treated as nonexistent) and canonicalize it.
    let mut ancestor = lexical.as_path();
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if fs::symlink_metadata(ancestor).is_ok() {
            break;
        }
        let Some(name) = ancestor.file_name() else {
            bail!("path escapes the project root: {rel}");
        };
        suffix.push(name.to_os_string());
        let Some(parent) = ancestor.parent() else {
            bail!("path escapes the project root: {rel}");
        };
        ancestor = parent;
    }
    let mut resolved =
        fs::canonicalize(ancestor).with_context(|| format!("cannot resolve path: {rel}"))?;
    for c in suffix.into_iter().rev() {
        resolved.push(c);
    }

    if !resolved.starts_with(&canonical_root) {
        bail!("path escapes the project root: {rel}");
    }
    Ok(resolved)
}

/// Convert an absolute path into a "/"-separated string relative to root.
/// Paths outside root are returned as-is.
pub fn rel_string(root: &Path, path: &Path) -> String {
    let s = match path.strip_prefix(root) {
        Ok(r) => r.to_string_lossy().into_owned(),
        Err(_) => path.to_string_lossy().into_owned(),
    };
    let s = s.replace('\\', "/");
    if s.is_empty() { ".".to_string() } else { s }
}

/// Relative path of "path" under "start" ("" when not under it).
fn rel_to(start: &Path, path: &Path) -> String {
    path.strip_prefix(start)
        .map(|r| r.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Ignore handling
// ---------------------------------------------------------------------------

/// True when "rel" (relative to root, "/"-separated) should be ignored.
///
/// "ignored" patterns work like gitignore-ish globs:
/// - a pattern containing glob characters ("*", "?", "[") is matched with
///   globset against the full rel path, its ancestor prefixes and its basename;
/// - a plain pattern is matched as a path component / prefix (e.g. "generated"
///   matches "generated/x.rs" and "a/generated/b.rs" but not "generated2/x");
/// - a trailing "/" marks a directory pattern (matched like a plain name).
///
/// The default ignored directories (node_modules, target, .git, ...) always
/// apply.
pub fn is_ignored_path(root: &Path, rel: &str, ignored: &[String]) -> bool {
    let _ = root;
    IgnoreMatcher::new(ignored).is_ignored(rel)
}

fn has_glob_chars(s: &str) -> bool {
    s.contains('*') || s.contains('?') || s.contains('[')
}

enum CompiledPattern {
    Plain {
        anchored: bool,
        name: String,
        middle: String,
        suffix: String,
    },
    Glob {
        matcher: Option<GlobMatcher>,
        anchored: bool,
    },
}

impl CompiledPattern {
    fn compile(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        let anchored = trimmed.starts_with('/');
        let pat = trimmed.trim_start_matches('/');
        if pat.is_empty() {
            return None;
        }
        let p = pat.trim_end_matches('/');
        if p.is_empty() {
            return None;
        }
        if has_glob_chars(p) {
            let matcher = if anchored {
                // Baştaki "/" yalnızca kökü hedefler: "*" yol ayırıcısını geçmez.
                globset::GlobBuilder::new(p)
                    .literal_separator(true)
                    .build()
                    .ok()
                    .map(|g| g.compile_matcher())
            } else {
                globset::Glob::new(p).ok().map(|g| g.compile_matcher())
            };
            Some(CompiledPattern::Glob { matcher, anchored })
        } else {
            Some(CompiledPattern::Plain {
                anchored,
                name: p.to_string(),
                middle: format!("/{p}/"),
                suffix: format!("/{p}"),
            })
        }
    }

    fn matches(&self, rel: &str) -> bool {
        let root_match = |name: &str| {
            rel == name || (rel.starts_with(name) && rel.as_bytes().get(name.len()) == Some(&b'/'))
        };
        match self {
            CompiledPattern::Plain {
                anchored,
                name,
                middle,
                suffix,
            } => {
                root_match(name)
                    || (!*anchored
                        && (rel.contains(middle.as_str()) || rel.ends_with(suffix.as_str())))
            }
            CompiledPattern::Glob { matcher, anchored } => {
                let Some(m) = matcher else {
                    return false;
                };
                if *anchored {
                    return m.is_match(rel);
                }
                if m.is_match(rel) {
                    return true;
                }
                let mut idx = 0;
                while let Some(pos) = rel[idx..].find('/') {
                    let end = idx + pos;
                    if m.is_match(&rel[..end]) {
                        return true;
                    }
                    idx = end + 1;
                }
                let base = rel.rsplit('/').next().unwrap_or(rel);
                m.is_match(base)
            }
        }
    }
}

/// Precompiled matcher for "ignored_paths" so walking does not recompile globs
/// for every entry.
pub struct IgnoreMatcher {
    patterns: Vec<CompiledPattern>,
}

impl IgnoreMatcher {
    pub fn new(ignored: &[String]) -> Self {
        let patterns = ignored
            .iter()
            .filter_map(|p| CompiledPattern::compile(p))
            .collect();
        IgnoreMatcher { patterns }
    }

    pub fn is_ignored(&self, rel: &str) -> bool {
        let rel = rel.replace('\\', "/");
        let rel = rel.trim_start_matches("./");
        if rel.is_empty() || rel == "." {
            return false;
        }
        if rel.split('/').any(|c| DEFAULT_IGNORED_DIRS.contains(&c)) {
            return true;
        }
        self.patterns.iter().any(|p| p.matches(rel))
    }
}

// ---------------------------------------------------------------------------
// Walking
// ---------------------------------------------------------------------------

/// Options for walk_files.
#[derive(Default)]
pub struct WalkOpts<'a> {
    /// Extra ignored paths (in addition to the defaults and .gitignore).
    pub ignored_paths: &'a [String],
    /// When set, only files with one of these extensions (case-insensitive,
    /// without a leading dot) are returned.
    pub extensions: Option<&'a [String]>,
    /// Rel-path glob that kept files must match ("" = no filter).
    pub include_glob: Option<&'a str>,
    /// Rel-path glob that kept files must not match ("" = no filter).
    pub exclude_glob: Option<&'a str>,
}

fn build_matcher(glob: Option<&str>) -> Result<Option<GlobMatcher>> {
    match glob {
        Some(g) if !g.trim().is_empty() => {
            let g = g.replace('\\', "/");
            let matcher = globset::Glob::new(&g)
                .with_context(|| format!("invalid glob: {g}"))?
                .compile_matcher();
            Ok(Some(matcher))
        }
        _ => Ok(None),
    }
}

/// Walk project files under "root" (or under "start_rel", which may be a
/// directory or a single file and cannot escape the root), honoring
/// .gitignore/ignore rules, skipping hidden files, the default ignored
/// directories and "ignored_paths". Returns absolute paths, sorted.
pub fn walk_files(root: &Path, start_rel: Option<&str>, opts: &WalkOpts) -> Result<Vec<PathBuf>> {
    let start = resolve_within_root(root, start_rel.unwrap_or(""))?;
    let include = build_matcher(opts.include_glob)?;
    let exclude = build_matcher(opts.exclude_glob)?;
    let ignore_matcher = IgnoreMatcher::new(opts.ignored_paths);
    let ext_set: Option<std::collections::HashSet<String>> = opts
        .extensions
        .map(|exts| exts.iter().map(|e| e.to_ascii_lowercase()).collect());
    let root_b = root.to_path_buf();

    let mut builder = WalkBuilder::new(&start);
    builder
        .hidden(true)
        .git_ignore(true)
        .git_global(true)
        .require_git(false);
    builder.filter_entry(move |entry| {
        if entry.depth() == 0 {
            return true; // never filter the walk root itself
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
        let rel = rel_string(&root_b, entry.path());
        !ignore_matcher.is_ignored(&rel)
    });

    // Uzantı filtresi yukarıdaki filter_entry'de zaten uygulandı; burada
    // yalnızca include/exclude globları denetlenir (rel yolu yalnızca
    // glob varken üretilir).
    let mut out = Vec::new();
    for entry in builder.build() {
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        // Kok tek dosya ise (depth 0) filter_entry atlandi; uzanti filtresi burada uygulanir.
        if entry.depth() == 0
            && let Some(exts) = opts.extensions
        {
            let ext = entry
                .path()
                .extension()
                .map(|e| e.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            if !exts.iter().any(|x| x.eq_ignore_ascii_case(&ext)) {
                continue;
            }
        }
        let path = entry.path().to_path_buf();
        if include.is_some() || exclude.is_some() {
            let rel = rel_string(root, &path);
            if let Some(inc) = &include
                && !inc.is_match(&rel)
            {
                continue;
            }
            if let Some(exc) = &exclude
                && exc.is_match(&rel)
            {
                continue;
            }
        }
        out.push(path);
    }
    out.sort();
    Ok(out)
}

/// Walk without ignore rules: only hidden files/dirs are skipped.
fn walk_unfiltered(root: &Path, start_rel: Option<&str>) -> Result<Vec<PathBuf>> {
    let start = resolve_within_root(root, start_rel.unwrap_or(""))?;
    let mut builder = WalkBuilder::new(&start);
    builder
        .hidden(true)
        .parents(false)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .ignore(false);
    let mut out = Vec::new();
    for entry in builder.build() {
        let Ok(entry) = entry else { continue };
        if entry.file_type().is_some_and(|t| t.is_file()) {
            out.push(entry.path().to_path_buf());
        }
    }
    out.sort();
    Ok(out)
}

// ---------------------------------------------------------------------------
// fnmatch
// ---------------------------------------------------------------------------

/// Translate a shell-style fnmatch mask ("*", "?") into an anchored regex.
/// Like Python's fnmatch, "*" also crosses "/" (so "**" behaves the same).
pub fn fnmatch_regex(mask: &str) -> Result<Regex> {
    let mut pat = String::from("^");
    for c in mask.chars() {
        match c {
            '*' => pat.push_str(".*"),
            '?' => pat.push('.'),
            other => pat.push_str(&regex::escape(&other.to_string())),
        }
    }
    pat.push('$');
    Regex::new(&pat).with_context(|| format!("invalid file mask: {mask}"))
}

/// Serena find_file: search for files whose name matches "file_mask"
/// (fnmatch-style, "*" / "?" wildcards) under "relative_path" ("" or "." =
/// root; may be a directory).
///
/// A mask containing "/" is matched against the "/"-separated rel path
/// (relative to the project root, or to "relative_path"); otherwise against
/// the file's basename. When "skip_ignored" is false, all non-hidden files are
/// considered (node_modules included); when true, ignore rules apply.
/// Returns "/"-separated root-relative paths, sorted.
pub fn find_files(
    root: &Path,
    file_mask: &str,
    relative_path: &str,
    skip_ignored: bool,
    ignored_paths: &[String],
) -> Result<Vec<String>> {
    let mask = file_mask.trim();
    if mask.is_empty() {
        bail!("empty file mask");
    }
    let start_rel = if relative_path.is_empty() || relative_path.trim() == "." {
        None
    } else {
        Some(relative_path)
    };
    let start = resolve_within_root(root, start_rel.unwrap_or(""))?;

    let paths = if skip_ignored {
        walk_files(
            root,
            start_rel,
            &WalkOpts {
                ignored_paths,
                ..Default::default()
            },
        )?
    } else {
        walk_unfiltered(root, start_rel)?
    };
    filter_found_files(root, &start, mask, &paths)
}

/// find_files'in maske filtresi: yurumus dosya listesine uygulanir
/// (onbellekli liste ile taze yuruyus ayni sonucu vermeli).
pub fn filter_found_files(
    root: &Path,
    start: &Path,
    mask: &str,
    paths: &[PathBuf],
) -> Result<Vec<String>> {
    let re = fnmatch_regex(mask)?;
    let mut out = Vec::new();
    for path in paths {
        let path = path.as_path();
        let matched = if mask.contains('/') {
            let rel = rel_string(root, path);
            if re.is_match(&rel) {
                true
            } else {
                let under_start = rel_to(start, path);
                !under_start.is_empty() && re.is_match(&under_start)
            }
        } else {
            let base = path
                .file_name()
                .map(|b| b.to_string_lossy().into_owned())
                .unwrap_or_default();
            re.is_match(&base)
        };
        if matched {
            out.push(rel_string(root, path));
        }
    }
    out.sort();
    Ok(out)
}

// ---------------------------------------------------------------------------
// list_dir
// ---------------------------------------------------------------------------

/// Serena list_dir: direct children of "relative_path" ("" or "." = root).
/// Returns (root-relative path, is_dir) pairs sorted by path. With
/// "recursive", descends into subdirectories. When skip_ignored_files is true
/// hidden entries, .gitignore matches, the default ignored directories and
/// "ignored_paths" are skipped; when false all entries are listed.
pub fn list_dir(
    root: &Path,
    relative_path: &str,
    recursive: bool,
    ignored_paths: &[String],
    skip_ignored_files: bool,
) -> Result<Vec<(String, bool)>> {
    let dir = resolve_within_root(
        root,
        if relative_path.trim().is_empty() {
            "."
        } else {
            relative_path
        },
    )?;
    let meta =
        fs::metadata(&dir).with_context(|| format!("path does not exist: {}", dir.display()))?;
    if !meta.is_dir() {
        bail!("not a directory: {}", dir.display());
    }

    let ignore_matcher = IgnoreMatcher::new(ignored_paths);
    let root_b = root.to_path_buf();
    let mut builder = WalkBuilder::new(&dir);
    builder.require_git(false);
    if skip_ignored_files {
        builder
            .hidden(true)
            .git_ignore(true)
            .git_global(true)
            .git_exclude(true)
            .ignore(true);
        builder.filter_entry(move |entry| {
            if entry.depth() == 0 {
                return true;
            }
            let rel = rel_string(&root_b, entry.path());
            !ignore_matcher.is_ignored(&rel)
        });
    } else {
        builder
            .hidden(false)
            .parents(false)
            .git_ignore(false)
            .git_global(false)
            .git_exclude(false)
            .ignore(false);
    }
    if !recursive {
        builder.max_depth(Some(1));
    }
    let mut out: Vec<(String, bool)> = Vec::new();
    for entry in builder.build() {
        let Ok(entry) = entry else { continue };
        if entry.depth() == 0 {
            continue;
        }
        let is_dir = entry.file_type().is_some_and(|t| t.is_dir());
        out.push((rel_string(root, entry.path()), is_dir));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

/// Options for search_pattern.
#[derive(Clone)]
pub struct SearchOpts<'a> {
    /// Directory or single file to search (None/"" = whole project).
    pub relative_path: Option<&'a str>,
    pub context_lines_before: usize,
    pub context_lines_after: usize,
    /// Restrict walked files to CODE_EXTENSIONS.
    pub restrict_search_to_code_files: bool,
    pub paths_include_glob: Option<&'a str>,
    pub paths_exclude_glob: Option<&'a str>,
    /// Match across the whole file content (spanning multiple lines) instead
    /// of line by line.
    pub multiline: bool,
    pub case_insensitive: bool,
    /// Whether to apply ignore rules and skip hidden files (default true).
    pub skip_ignored_files: bool,
}

impl Default for SearchOpts<'_> {
    fn default() -> Self {
        Self {
            relative_path: None,
            context_lines_before: 0,
            context_lines_after: 0,
            restrict_search_to_code_files: false,
            paths_include_glob: None,
            paths_exclude_glob: None,
            multiline: false,
            case_insensitive: false,
            skip_ignored_files: true,
        }
    }
}

/// One search match.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchHit {
    /// "/"-separated path relative to the project root.
    pub path: String,
    /// 0-based start line of the match.
    pub line: usize,
    /// Matched line(s) (multi-line matches list every covered line).
    pub matched_lines: Vec<String>,
    /// (line number, text) pairs before the match.
    pub context_before: Vec<(usize, String)>,
    /// (line number, text) pairs after the match.
    pub context_after: Vec<(usize, String)>,
}

/// True when the file's extension is in CODE_EXTENSIONS.
pub fn is_code_file(path: &Path) -> bool {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    CODE_EXTENSIONS.contains(&ext.as_str())
}

/// Toplu dosya okuma: çok dosyada işi iş parçacıklarına böler, az dosyada
/// tek iş parçacığında kalır. Sıra korunur; okunamayan ya da geçersiz
/// UTF-8 içeren dosyalar `None` döner.
pub fn read_files_parallel(paths: &[&Path]) -> Vec<Option<String>> {
    const PARALLEL_THRESHOLD: usize = 128;
    let sequential = |paths: &[&Path]| {
        paths
            .iter()
            .map(|p| fs::read_to_string(p).ok())
            .collect::<Vec<_>>()
    };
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
            .map(|c| scope.spawn(move || sequential(c)))
            .collect();
        for h in handles {
            out.extend(h.join().expect("read worker panicked"));
        }
    });
    out
}

/// Walk iterator for search_pattern, using the same builder setup as
/// walk_files (ignore-aware) or the unfiltered walk (everything but
/// .git). Per-entry walk errors are yielded as Err items; the caller
/// skips them exactly like walk_files does.
fn search_walk(
    start: &Path,
    root: &Path,
    ignored_paths: &[String],
    skip_ignored_files: bool,
) -> impl Iterator<Item = Result<ignore::DirEntry, ignore::Error>> + Send {
    let mut builder = WalkBuilder::new(start);
    if skip_ignored_files {
        builder
            .hidden(true)
            .git_ignore(true)
            .git_global(true)
            .require_git(false);
        let ignore_matcher = IgnoreMatcher::new(ignored_paths);
        let root_b = root.to_path_buf();
        builder.filter_entry(move |entry| {
            if entry.depth() == 0 {
                return true;
            }
            !ignore_matcher.is_ignored(&rel_string(&root_b, entry.path()))
        });
    } else {
        builder
            .hidden(false)
            .parents(false)
            .git_ignore(false)
            .git_global(false)
            .git_exclude(false)
            .ignore(false)
            .require_git(false);
        builder.filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            entry.file_name() != std::ffi::OsStr::new(".git")
        });
    }
    builder.build()
}

/// Serena search_for_pattern: regex search over project files. Rust "regex"
/// syntax (no lookaround). Files are walked with ignore rules applied; binary
/// / non-UTF-8 files and read errors are skipped silently. Hits are ordered
/// by file (walk order) and then by line; several matches on the same line
/// collapse into one hit.
pub fn search_pattern(
    root: &Path,
    ignored_paths: &[String],
    pattern: &str,
    opts: &SearchOpts,
) -> Result<Vec<SearchHit>> {
    let mut src = String::new();
    if opts.case_insensitive {
        src.push_str("(?i)");
    }
    if opts.multiline {
        src.push_str("(?s)(?m)");
    }
    src.push_str(pattern);
    let re = Regex::new(&src).with_context(|| format!("invalid regex: {pattern}"))?;
    // Line mode scans the whole file once with a (?m) variant of the same
    // pattern (see search_lines); multiline mode uses `re` directly.
    // \A / \z anchor at the haystack ends, which differ between a whole
    // file and a single line, so those patterns always use the per-line scan.
    let re_whole = if opts.multiline || src.contains("\\A") || src.contains("\\z") {
        None
    } else {
        Some(
            Regex::new(&format!("(?m){src}"))
                .with_context(|| format!("invalid regex: {pattern}"))?,
        )
    };

    let rel_path = opts.relative_path.map(str::trim).unwrap_or("");
    let start = resolve_within_root(root, rel_path)?;
    if !rel_path.is_empty() && !start.exists() {
        bail!("path does not exist: {rel_path}");
    }
    let single_file = fs::metadata(&start).map(|m| m.is_file()).unwrap_or(false);

    let include = build_matcher(opts.paths_include_glob)?;
    let exclude = build_matcher(opts.paths_exclude_glob)?;

    let run_one = |(rel, path): &(String, PathBuf)| -> Vec<SearchHit> {
        if opts.multiline {
            search_multiline(&re, rel, path, opts)
        } else {
            search_lines(&re, re_whole.as_ref(), rel, path, opts)
        }
    };

    if single_file {
        // An explicitly named single file is always searched (the code
        // extension filter does not apply), but include/exclude globs do.
        let rel = rel_string(root, &start);
        if let Some(inc) = &include
            && !inc.is_match(&rel)
        {
            return Ok(Vec::new());
        }
        if let Some(exc) = &exclude
            && exc.is_match(&rel)
        {
            return Ok(Vec::new());
        }
        return Ok(run_one(&(rel, start)));
    }

    // Streaming walk + read: a single producer thread walks the tree
    // (same ignore rules as the old materialized walks) and feeds
    // filtered paths through a bounded channel while the workers are
    // already reading and scanning earlier files. All fallible setup
    // (root resolution, glob compilation) happened above, so an error
    // still aborts before any result; per-entry walk errors are skipped
    // by the producer exactly like walk_files skipped them. Results are
    // sorted by path at the end, which is the order the old fully
    // materialized, sorted walk produced.
    let walk = search_walk(&start, root, ignored_paths, opts.skip_ignored_files);
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(8);
    // Batches amortize the channel hand-off (one message per 16 files)
    // while staying small enough for load balance across workers.
    let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<(String, PathBuf)>>(32);
    let rx = std::sync::Arc::new(std::sync::Mutex::new(rx));
    let root_b = root.to_path_buf();
    let restrict = opts.restrict_search_to_code_files;
    let run_one_ref = &run_one;
    let mut per_file: Vec<(PathBuf, Vec<SearchHit>)> = Vec::new();
    std::thread::scope(|scope| {
        let _producer = scope.spawn(move || {
            let mut batch: Vec<(String, PathBuf)> = Vec::with_capacity(16);
            for entry in walk {
                let Ok(entry) = entry else { continue };
                if !entry.file_type().is_some_and(|t| t.is_file()) {
                    continue;
                }
                let path = entry.path().to_path_buf();
                let rel = rel_string(&root_b, &path);
                if let Some(inc) = &include
                    && !inc.is_match(&rel)
                {
                    continue;
                }
                if let Some(exc) = &exclude
                    && exc.is_match(&rel)
                {
                    continue;
                }
                if restrict && !is_code_file(&path) {
                    continue;
                }
                batch.push((rel, path));
                if batch.len() == 16 && tx.send(std::mem::take(&mut batch)).is_err() {
                    return;
                }
            }
            if !batch.is_empty() {
                let _ = tx.send(batch);
            }
        });
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let rx = std::sync::Arc::clone(&rx);
            handles.push(scope.spawn(move || {
                let mut out = Vec::new();
                loop {
                    let batch = {
                        let guard = rx.lock().expect("search receiver lock poisoned");
                        guard.recv()
                    };
                    let Ok(batch) = batch else { break };
                    for item in batch {
                        let hits = run_one_ref(&item);
                        out.push((item.1, hits));
                    }
                }
                out
            }));
        }
        // Drop our receiver clone so a producer blocked on a full channel
        // unblocks with an error if every worker has exited.
        drop(rx);
        for h in handles {
            per_file.extend(h.join().expect("search worker panicked"));
        }
    });
    per_file.sort_by(|a, b| a.0.cmp(&b.0));
    let mut hits = Vec::new();
    for (_, file_hits) in per_file {
        hits.extend(file_hits);
    }
    Ok(hits)
}

/// Read the whole file (invalid UTF-8 => skip the file) and search in line
/// mode. Fast path: one (?m) regex scan over the whole text (a single DFA
/// pass instead of one regex call per line), mapping match offsets back to
/// lines. This is equivalent to per-line matching only while the text has
/// no '\r' (per-line matching strips it, which would change $ semantics on
/// CRLF files) and no match spans lines; otherwise we fall back to the
/// exact per-line scan in search_lines_fallback.
fn search_lines(
    re: &Regex,
    re_whole: Option<&Regex>,
    rel: &str,
    path: &Path,
    opts: &SearchOpts,
) -> Vec<SearchHit> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(_) => return Vec::new(),
    };
    let Some(re_whole) = re_whole else {
        return search_lines_fallback(re, rel, &text, opts);
    };
    if text.is_empty() || text.contains('\r') {
        return search_lines_fallback(re, rel, &text, opts);
    }

    // Matches arrive in offset order, so track the current line
    // incrementally: advance (line_idx, line_start) by scanning for '\n' up
    // to each match. Files without matches never pay for a line-index pass
    // or its allocations; hit lines and context are sliced on demand.
    let bytes = text.as_bytes();
    let before = opts.context_lines_before;
    let after = opts.context_lines_after;
    let line_end = |start: usize| -> usize {
        match bytes[start..].iter().position(|&b| b == b'\n') {
            Some(off) => start + off,
            None => text.len(),
        }
    };
    let mut hits = Vec::new();
    let mut last_start_line: Option<usize> = None;
    let mut scanned = 0usize; // bytes before this offset are accounted for
    let mut line_idx = 0usize;
    let mut line_start = 0usize;
    for m in re_whole.find_iter(&text) {
        if m.as_str().contains('\n') {
            // A match spanning lines can never occur in per-line mode;
            // redo this file the exact way.
            return search_lines_fallback(re, rel, &text, opts);
        }
        if m.start() == text.len() && bytes.last() == Some(&b'\n') {
            continue; // match on the phantom line after a trailing newline
        }
        for (off, &b) in bytes[scanned..m.start()].iter().enumerate() {
            if b == b'\n' {
                line_idx += 1;
                line_start = scanned + off + 1;
            }
        }
        scanned = m.start();
        if last_start_line == Some(line_idx) {
            continue; // same-line duplicate
        }
        last_start_line = Some(line_idx);
        let end = line_end(line_start);
        // Context before: walk backwards over the preceding '\n's.
        let mut context_before: Vec<(usize, String)> = Vec::new();
        let mut cur_start = line_start;
        for back in 1..=before.min(line_idx) {
            let prev_end = cur_start - 1; // the '\n' ending the previous line
            let prev_start = match bytes[..prev_end].iter().rposition(|&b| b == b'\n') {
                Some(nl) => nl + 1,
                None => 0,
            };
            context_before.push((line_idx - back, text[prev_start..prev_end].to_string()));
            cur_start = prev_start;
        }
        context_before.reverse();
        // Context after: forward from the '\n' terminating this line. A
        // next_start at text.len() is the phantom line dropped earlier.
        let mut context_after: Vec<(usize, String)> = Vec::new();
        let mut next_start = end + 1;
        while context_after.len() < after && next_start < text.len() {
            let e = line_end(next_start);
            context_after.push((
                line_idx + 1 + context_after.len(),
                text[next_start..e].to_string(),
            ));
            next_start = e + 1;
        }
        hits.push(SearchHit {
            path: rel.to_string(),
            line: line_idx,
            matched_lines: vec![text[line_start..end].to_string()],
            context_before,
            context_after,
        });
    }
    hits
}

/// Exact per-line scan (used for CRLF files and spanning matches). Lines are
/// &str slices, so lines are only allocated for actual hits.
fn search_lines_fallback(re: &Regex, rel: &str, text: &str, opts: &SearchOpts) -> Vec<SearchHit> {
    let lines: Vec<&str> = text.lines().collect();

    let before = opts.context_lines_before;
    let after = opts.context_lines_after;
    let mut hits = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if !re.is_match(line) {
            continue;
        }
        let ctx_start = i.saturating_sub(before);
        let ctx_end = (i + after + 1).min(lines.len());
        hits.push(SearchHit {
            path: rel.to_string(),
            line: i,
            matched_lines: vec![line.to_string()],
            context_before: (ctx_start..i).map(|n| (n, lines[n].to_string())).collect(),
            context_after: ((i + 1)..ctx_end)
                .map(|n| (n, lines[n].to_string()))
                .collect(),
        });
    }
    hits
}

/// Read the whole file (invalid UTF-8 => skip) and find matches spanning
/// multiple lines. Matches arrive in offset order, so the current line is
/// tracked incrementally (one forward newline scan, no per-file line-index
/// vectors or allocations); hit lines and context are sliced on demand.
/// The trailing phantom line after a final newline is clamped to the last
/// real line, mirroring the old starts/lines construction.
fn search_multiline(re: &Regex, rel: &str, path: &Path, opts: &SearchOpts) -> Vec<SearchHit> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(_) => return Vec::new(),
    };
    let bytes = text.as_bytes();
    let before = opts.context_lines_before;
    let after = opts.context_lines_after;
    let trailing_newline = bytes.last() == Some(&b'\n');
    let line_slice = |start: usize| -> (&str, usize) {
        let eol = match bytes[start..].iter().position(|&b| b == b'\n') {
            Some(off) => start + off,
            None => text.len(),
        };
        let mut end = eol;
        if eol < text.len() && end > start && bytes[end - 1] == b'\r' {
            end -= 1;
        }
        (
            &text[start..end],
            if eol < text.len() { eol + 1 } else { eol },
        )
    };
    let last_line_start = || match bytes[..text.len().saturating_sub(1)]
        .iter()
        .rposition(|&b| b == b'\n')
    {
        Some(nl) => nl + 1,
        None => 0,
    };

    let mut hits = Vec::new();
    let mut last_start_line: Option<usize> = None;
    let mut scanned = 0usize;
    let mut line_idx = 0usize;
    let mut line_start = 0usize;
    for m in re.find_iter(&text) {
        for (off, &b) in bytes[scanned..m.start()].iter().enumerate() {
            if b == b'\n' {
                line_idx += 1;
                line_start = scanned + off + 1;
            }
        }
        scanned = m.start();
        let (start_line, start_line_start) =
            if m.start() == text.len() && trailing_newline && !text.is_empty() {
                (line_idx.saturating_sub(1), last_line_start())
            } else {
                (line_idx, line_start)
            };
        if last_start_line == Some(start_line) {
            continue;
        }
        last_start_line = Some(start_line);
        for (off, &b) in bytes[scanned..m.end()].iter().enumerate() {
            if b == b'\n' {
                line_idx += 1;
                line_start = scanned + off + 1;
            }
        }
        scanned = m.end();
        let mut end_line = if m.end() == text.len() && trailing_newline && !text.is_empty() {
            line_idx.saturating_sub(1)
        } else {
            line_idx
        };
        if m.start() < m.end()
            && end_line > start_line
            && m.end() < text.len()
            && m.end() > 0
            && bytes[m.end() - 1] == b'\n'
        {
            end_line -= 1;
        }
        let mut context_before: Vec<(usize, String)> = Vec::new();
        let mut cur_start = start_line_start;
        for back in 1..=before.min(start_line) {
            let prev_end = cur_start - 1;
            let prev_start = match bytes[..prev_end].iter().rposition(|&b| b == b'\n') {
                Some(nl) => nl + 1,
                None => 0,
            };
            let mut content_end = prev_end;
            if content_end > prev_start && bytes[content_end - 1] == b'\r' {
                content_end -= 1;
            }
            context_before.push((start_line - back, text[prev_start..content_end].to_string()));
            cur_start = prev_start;
        }
        context_before.reverse();
        let mut matched_lines: Vec<String> = Vec::new();
        let mut pos = start_line_start;
        for _ in start_line..=end_line {
            let (content, next) = line_slice(pos);
            matched_lines.push(content.to_string());
            pos = next;
        }
        let mut context_after: Vec<(usize, String)> = Vec::new();
        while context_after.len() < after && pos < text.len() {
            let (content, next) = line_slice(pos);
            context_after.push((end_line + 1 + context_after.len(), content.to_string()));
            pos = next;
        }
        hits.push(SearchHit {
            path: rel.to_string(),
            line: start_line,
            matched_lines,
            context_before,
            context_after,
        });
    }
    hits
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_root(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "serena-fsutil-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(root: &Path, rel: &str, contents: &str) {
        let p = resolve_within_root(root, rel).unwrap();
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(p, contents).unwrap();
    }

    fn rels(root: &Path, paths: &[PathBuf]) -> Vec<String> {
        paths.iter().map(|p| rel_string(root, p)).collect()
    }

    fn owned(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn resolve_within_root_basic_and_rejections() {
        let root = temp_root("resolve");
        assert_eq!(resolve_within_root(&root, "").unwrap(), root);
        assert_eq!(resolve_within_root(&root, ".").unwrap(), root);
        assert_eq!(resolve_within_root(&root, "a/b").unwrap(), root.join("a/b"));
        assert_eq!(
            resolve_within_root(&root, "./a/./b").unwrap(),
            root.join("a/b")
        );
        assert!(resolve_within_root(&root, "../x").is_err());
        assert!(resolve_within_root(&root, "/etc/passwd").is_err());
        assert!(resolve_within_root(&root, "a/../../x").is_err());
        assert!(resolve_within_root(&root, "a/../b").is_ok()); // stays inside
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn is_ignored_path_defaults_and_patterns() {
        let root = temp_root("ignore");
        assert!(is_ignored_path(&root, "node_modules/pkg/index.js", &[]));
        assert!(is_ignored_path(&root, "a/target/debug/x.rs", &[]));
        assert!(is_ignored_path(&root, ".git/config", &[]));
        assert!(!is_ignored_path(&root, "src/main.rs", &[]));

        assert!(is_ignored_path(
            &root,
            "generated/x.rs",
            &owned(&["generated"])
        ));
        assert!(is_ignored_path(
            &root,
            "src/generated/y.rs",
            &owned(&["generated"])
        ));
        assert!(!is_ignored_path(
            &root,
            "generated_other/x.rs",
            &owned(&["generated"])
        ));

        assert!(is_ignored_path(
            &root,
            "src/app.min.js",
            &owned(&["*.min.js"])
        ));
        assert!(!is_ignored_path(&root, "src/app.js", &owned(&["*.min.js"])));
        assert!(is_ignored_path(&root, "dist/a.js", &owned(&["dist/"])));
        assert!(is_ignored_path(
            &root,
            "vendor/lib/v.rs",
            &owned(&["vendor/"])
        ));
        assert!(!is_ignored_path(&root, "src/main.rs", &owned(&["vendor/"])));
        assert!(is_ignored_path(&root, "main.rs", &owned(&["/*.rs"])));
        assert!(!is_ignored_path(&root, "src/main.rs", &owned(&["/*.rs"])));
        assert!(is_ignored_path(
            &root,
            "vendor/lib.rs",
            &owned(&["/vendor/"])
        ));
        assert!(!is_ignored_path(
            &root,
            "src/vendor/lib.rs",
            &owned(&["/vendor/"])
        ));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn walk_files_respects_ignore_rules_and_filters() {
        let root = temp_root("walk");
        write(&root, ".gitignore", "app.log\nsecret/\n");
        write(&root, "src/main.rs", "fn main() {}\n");
        write(&root, "src/lib.rs", "pub fn f() {}\n");
        write(&root, "app.log", "junk\n");
        write(&root, "secret/s.txt", "junk\n");
        write(&root, "node_modules/x.js", "junk\n");
        write(&root, "generated/g.rs", "junk\n");
        write(&root, ".hidden.txt", "junk\n");

        let no_ignored: Vec<String> = Vec::new();
        let opts = WalkOpts {
            ignored_paths: &owned(&["generated"]),
            extensions: None,
            include_glob: None,
            exclude_glob: None,
        };
        let files = walk_files(&root, None, &opts).unwrap();
        assert_eq!(rels(&root, &files), vec!["src/lib.rs", "src/main.rs"]);

        // Extension filter: node_modules is always skipped, so nothing matches.
        let js_only = WalkOpts {
            ignored_paths: &no_ignored,
            extensions: Some(&owned(&["js"])),
            include_glob: None,
            exclude_glob: None,
        };
        assert!(walk_files(&root, None, &js_only).unwrap().is_empty());

        // Include glob.
        let inc = WalkOpts {
            ignored_paths: &no_ignored,
            extensions: None,
            include_glob: Some("src/**"),
            exclude_glob: None,
        };
        assert_eq!(
            rels(&root, &walk_files(&root, None, &inc).unwrap()),
            vec!["src/lib.rs", "src/main.rs"]
        );

        // Exclude glob + subdir start.
        let exc = WalkOpts {
            ignored_paths: &no_ignored,
            extensions: None,
            include_glob: None,
            exclude_glob: Some("src/main.rs"),
        };
        assert_eq!(
            rels(&root, &walk_files(&root, Some("src"), &exc).unwrap()),
            vec!["src/lib.rs"]
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn walk_files_single_file_start_applies_extension_filter() {
        // Tek dosya baslangici (depth 0) filter_entry'yi atlar; uzanti
        // filtresi yine de uygulanmali.
        let root = temp_root("walk-single-file");
        write(&root, "a.ts", "x\n");
        write(&root, "b.txt", "x\n");
        let no_ignored: Vec<String> = Vec::new();
        let ts_only = WalkOpts {
            ignored_paths: &no_ignored,
            extensions: Some(&owned(&["ts"])),
            ..Default::default()
        };
        assert!(
            walk_files(&root, Some("b.txt"), &ts_only)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            rels(&root, &walk_files(&root, Some("a.ts"), &ts_only).unwrap()),
            vec!["a.ts"]
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn walk_files_many_dirs_complete_and_sorted() {
        // Çok dizinli ağaçta hiçbir dosya düşmemeli ve
        // çıktıyı sıralı döndürmeli.
        let root = temp_root("walk-many");
        let mut expected = Vec::new();
        for d in 0..40 {
            for i in 0..10 {
                let rel = format!("d{d:02}/f{i}.ts");
                write(&root, &rel, "x\n");
                expected.push(rel);
            }
        }
        expected.sort();
        let no_ignored: Vec<String> = Vec::new();
        let opts = WalkOpts {
            ignored_paths: &no_ignored,
            ..Default::default()
        };
        assert_eq!(
            rels(&root, &walk_files(&root, None, &opts).unwrap()),
            expected
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn find_files_basename_and_path_masks() {
        let root = temp_root("find");
        write(&root, "src/main.rs", "x\n");
        write(&root, "src/bin/tool.rs", "x\n");
        write(&root, "tests/it.rs", "x\n");
        write(&root, "node_modules/pkg.js", "x\n");

        let no_ignored: Vec<String> = Vec::new();
        let all_rs = find_files(&root, "*.rs", "", true, &no_ignored).unwrap();
        assert_eq!(
            all_rs,
            vec!["src/bin/tool.rs", "src/main.rs", "tests/it.rs"]
        );

        assert_eq!(
            find_files(&root, "main.rs", "", true, &no_ignored).unwrap(),
            vec!["src/main.rs"]
        );
        assert_eq!(
            find_files(&root, "?ain.rs", "", true, &no_ignored).unwrap(),
            vec!["src/main.rs"]
        );
        // Path mask: fnmatch semantics ("*" crosses "/").
        assert_eq!(
            find_files(&root, "src/*.rs", "", true, &no_ignored).unwrap(),
            vec!["src/bin/tool.rs", "src/main.rs"]
        );
        assert_eq!(
            find_files(&root, "*.rs", "src", true, &no_ignored).unwrap(),
            vec!["src/bin/tool.rs", "src/main.rs"]
        );
        // skip_ignored=false includes node_modules.
        assert_eq!(
            find_files(&root, "*.js", "", false, &no_ignored).unwrap(),
            vec!["node_modules/pkg.js"]
        );
        assert!(
            find_files(&root, "*.js", "", true, &no_ignored)
                .unwrap()
                .is_empty()
        );
        assert!(find_files(&root, "", "", true, &no_ignored).is_err());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn list_dir_direct_recursive_and_errors() {
        let root = temp_root("listdir");
        write(&root, "a/one.txt", "x\n");
        write(&root, "a/sub/two.txt", "x\n");
        write(&root, "b.rs", "x\n");
        write(&root, "top.txt", "x\n");

        assert_eq!(
            list_dir(&root, "", false, &[], true).unwrap(),
            vec![
                ("a".to_string(), true),
                ("b.rs".to_string(), false),
                ("top.txt".to_string(), false),
            ]
        );
        assert_eq!(
            list_dir(&root, "a", true, &[], true).unwrap(),
            vec![
                ("a/one.txt".to_string(), false),
                ("a/sub".to_string(), true),
                ("a/sub/two.txt".to_string(), false),
            ]
        );
        assert!(list_dir(&root, "missing", false, &[], true).is_err());
        assert!(list_dir(&root, "b.rs", false, &[], true).is_err());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn search_line_mode_context_filters_and_code_only() {
        let root = temp_root("search");
        write(
            &root,
            "src/a.rs",
            "fn main() {}\nlet x = 1;\ntodo later\nlet y = todo();\n",
        );
        write(&root, "notes/todo.txt", "todo here\n");
        write(&root, "target/debug/junk.rs", "todo\n");

        let no_ignored: Vec<String> = Vec::new();
        let opts = SearchOpts {
            relative_path: None,
            context_lines_before: 1,
            context_lines_after: 1,
            restrict_search_to_code_files: false,
            paths_include_glob: None,
            paths_exclude_glob: None,
            multiline: false,
            case_insensitive: false,
            skip_ignored_files: true,
        };
        let hits = search_pattern(&root, &no_ignored, "todo", &opts).unwrap();
        // target/ is always skipped; notes sorts before src.
        assert_eq!(
            hits,
            vec![
                SearchHit {
                    path: "notes/todo.txt".into(),
                    line: 0,
                    matched_lines: vec!["todo here".into()],
                    context_before: vec![],
                    context_after: vec![],
                },
                SearchHit {
                    path: "src/a.rs".into(),
                    line: 2,
                    matched_lines: vec!["todo later".into()],
                    context_before: vec![(1, "let x = 1;".into())],
                    context_after: vec![(3, "let y = todo();".into())],
                },
                SearchHit {
                    path: "src/a.rs".into(),
                    line: 3,
                    matched_lines: vec!["let y = todo();".into()],
                    context_before: vec![(2, "todo later".into())],
                    context_after: vec![],
                },
            ]
        );

        // Code files only: readme.md drops out.
        let code_only = SearchOpts {
            restrict_search_to_code_files: true,
            ..opts.clone()
        };
        let hits = search_pattern(&root, &no_ignored, "todo", &code_only).unwrap();
        assert!(hits.iter().all(|h| h.path == "src/a.rs"));
        assert_eq!(hits.len(), 2);

        // Include glob.
        let inc = SearchOpts {
            paths_include_glob: Some("notes/**"),
            ..opts.clone()
        };
        let hits = search_pattern(&root, &no_ignored, "todo", &inc).unwrap();
        assert!(hits.iter().all(|h| h.path == "notes/todo.txt"));
        assert_eq!(hits.len(), 1);

        // Case-insensitive.
        let ci = SearchOpts {
            case_insensitive: true,
            ..opts.clone()
        };
        let hits = search_pattern(&root, &no_ignored, "TODO", &ci).unwrap();
        assert_eq!(hits.len(), 3);

        // Single file target.
        let single = SearchOpts {
            relative_path: Some("src/a.rs"),
            ..opts.clone()
        };
        let hits = search_pattern(&root, &no_ignored, "todo", &single).unwrap();
        assert!(hits.iter().all(|h| h.path == "src/a.rs"));

        // Invalid regex is an error.
        assert!(search_pattern(&root, &no_ignored, "(unclosed", &opts).is_err());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn search_lines_crlf_no_trailing_newline_and_invalid_utf8() {
        let root = temp_root("search-lines-edge");
        // CRLF line endings, and the last line has no terminator.
        write(&root, "src/crlf.txt", "alpha\r\nbeta\r\ngamma");
        // A second line after a match that is invalid UTF-8: whole file skipped.
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/bad.txt"), b"beta\n\xff\xfeinvalid\n").unwrap();
        write(&root, "src/empty-lines.txt", "one\n\nthree\n");

        let no_ignored: Vec<String> = Vec::new();
        let opts = SearchOpts::default();
        let hits = search_pattern(&root, &no_ignored, "^beta$", &opts).unwrap();
        assert_eq!(
            hits,
            vec![SearchHit {
                path: "src/crlf.txt".into(),
                line: 1,
                matched_lines: vec!["beta".into()],
                context_before: vec![],
                context_after: vec![],
            }]
        );

        // Final unterminated line is searchable.
        let hits = search_pattern(&root, &no_ignored, "^gamma$", &opts).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line, 2);

        // Blank middle line matches an empty pattern line.
        let hits = search_pattern(&root, &no_ignored, "^$", &opts).unwrap();
        assert_eq!(
            hits,
            vec![SearchHit {
                path: "src/empty-lines.txt".into(),
                line: 1,
                matched_lines: vec!["".into()],
                context_before: vec![],
                context_after: vec![],
            }]
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn search_line_mode_wholetext_equivalence() {
        let root = temp_root("search-line-equiv");
        write(&root, "src/a.txt", "alpha\nbeta\ngamma\n");
        write(&root, "src/b.txt", "start a\nb end\nstartXYZend\n");
        write(&root, "src/c.txt", "ab\n\ncd\n");
        let no_ignored: Vec<String> = Vec::new();
        let opts = SearchOpts::default();
        let lines_of = |hits: &[SearchHit]| -> Vec<(String, usize)> {
            hits.iter().map(|h| (h.path.clone(), h.line)).collect()
        };

        // Anchors behave per line on LF text.
        let hits = search_pattern(&root, &no_ignored, "^beta$", &opts).unwrap();
        assert_eq!(lines_of(&hits), vec![("src/a.txt".to_string(), 1)]);

        // A pattern that can only match across lines finds nothing in line mode.
        let hits = search_pattern(&root, &no_ignored, "a\\nb", &opts).unwrap();
        assert!(hits.is_empty(), "{hits:?}");

        // (?s) spanning match falls back to per-line: only the same-line hit.
        let hits = search_pattern(&root, &no_ignored, "(?s)start.*end", &opts).unwrap();
        assert_eq!(lines_of(&hits), vec![("src/b.txt".to_string(), 2)]);

        // Empty pattern matches every line exactly once.
        let hits = search_pattern(&root, &no_ignored, "", &opts).unwrap();
        let c_hits: Vec<(String, usize)> = lines_of(&hits)
            .into_iter()
            .filter(|(p, _)| p == "src/c.txt")
            .collect();
        assert_eq!(
            c_hits,
            vec![
                ("src/c.txt".to_string(), 0),
                ("src/c.txt".to_string(), 1),
                ("src/c.txt".to_string(), 2),
            ]
        );

        // $ matches at each line end, not on the phantom line after the
        // trailing newline.
        let hits = search_pattern(&root, &no_ignored, "$", &opts).unwrap();
        let c_hits: Vec<(String, usize)> = lines_of(&hits)
            .into_iter()
            .filter(|(p, _)| p == "src/c.txt")
            .collect();
        assert_eq!(
            c_hits,
            vec![
                ("src/c.txt".to_string(), 0),
                ("src/c.txt".to_string(), 1),
                ("src/c.txt".to_string(), 2)
            ]
        );
        // \A and \z are haystack anchors: per-line they pin to each line's
        // start/end, so these patterns must not use the whole-text scan.
        let hits = search_pattern(&root, &no_ignored, "\\Agamma", &opts).unwrap();
        assert_eq!(lines_of(&hits), vec![("src/a.txt".to_string(), 2)]);
        let hits = search_pattern(&root, &no_ignored, "alpha\\z", &opts).unwrap();
        assert_eq!(lines_of(&hits), vec![("src/a.txt".to_string(), 0)]);

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn search_multiline_incremental_matches_oracle_on_edges() {
        fn oracle(
            re: &Regex,
            rel: &str,
            text: &str,
            before: usize,
            after: usize,
        ) -> Vec<SearchHit> {
            let bytes = text.as_bytes();
            let mut starts: Vec<usize> = vec![0];
            for (i, b) in bytes.iter().enumerate() {
                if *b == b'\n' {
                    starts.push(i + 1);
                }
            }
            let mut lines: Vec<&str> = Vec::with_capacity(starts.len());
            for k in 0..starts.len() {
                let s = starts[k];
                let e = if k + 1 < starts.len() {
                    starts[k + 1]
                } else {
                    text.len()
                };
                let mut end = e;
                if end > s && bytes[end - 1] == b'\n' {
                    end -= 1;
                    if end > s && bytes[end - 1] == b'\r' {
                        end -= 1;
                    }
                }
                lines.push(&text[s..end]);
            }
            if bytes.last() == Some(&b'\n') {
                lines.pop();
                starts.pop();
            }
            let line_of = |off: usize| -> usize {
                match starts.binary_search(&off) {
                    Ok(k) => k,
                    Err(k) => k - 1,
                }
            };
            let mut hits = Vec::new();
            let mut last_start_line: Option<usize> = None;
            for m in re.find_iter(text) {
                let start_line = line_of(m.start());
                if last_start_line == Some(start_line) {
                    continue;
                }
                last_start_line = Some(start_line);
                let mut end_line = line_of(m.end());
                if m.start() < m.end()
                    && end_line > start_line
                    && m.end() < text.len()
                    && starts.binary_search(&m.end()).is_ok()
                {
                    end_line -= 1;
                }
                let ctx_start = start_line.saturating_sub(before);
                let ctx_end = (end_line + after + 1).min(lines.len());
                hits.push(SearchHit {
                    path: rel.to_string(),
                    line: start_line,
                    matched_lines: (start_line..=end_line)
                        .map(|k| lines[k].to_string())
                        .collect(),
                    context_before: (ctx_start..start_line)
                        .map(|n| (n, lines[n].to_string()))
                        .collect(),
                    context_after: ((end_line + 1)..ctx_end)
                        .map(|n| (n, lines[n].to_string()))
                        .collect(),
                });
            }
            hits
        }
        let root = temp_root("multiline-oracle");
        let texts = [
            "",
            "\n",
            "a\n",
            "a\n\n",
            "a\n\nb\n",
            "a\r\nb\r\n",
            "a\rb\nc\r",
            "start\nmiddle\nend\nother\n",
            "start\nmiddle\nend",
            "héllo\nwörld\n",
            "\n\n\n",
            "one two\nthree four\n",
            "trailing\r\n\r\nlast\r",
        ];
        let patterns = [
            "a*",
            ".*",
            "^",
            "$",
            "^$",
            "o.*",
            "\n",
            "b\n",
            "start.*end",
            "two\nthree",
            "",
            "\\r\n",
            "e",
        ];
        let rel = "src/x.txt";
        for text in texts {
            write(&root, rel, text);
            let path = root.join(rel);
            for pat in patterns {
                let re = Regex::new(&format!("(?s)(?m){pat}")).unwrap();
                for (before, after) in [(0usize, 0usize), (1, 1), (2, 3)] {
                    let opts = SearchOpts {
                        multiline: true,
                        context_lines_before: before,
                        context_lines_after: after,
                        ..Default::default()
                    };
                    let got = search_multiline(&re, rel, &path, &opts);
                    let want = oracle(&re, rel, text, before, after);
                    assert_eq!(
                        got, want,
                        "text={text:?} pat={pat:?} before={before} after={after}"
                    );
                }
            }
        }
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn search_multiline_spans_and_dedup() {
        let root = temp_root("multiline");
        write(&root, "src/m.txt", "start\nmiddle\nend\nother\n");

        let no_ignored: Vec<String> = Vec::new();
        let ml = SearchOpts {
            multiline: true,
            context_lines_before: 0,
            context_lines_after: 0,
            ..Default::default()
        };
        let hits = search_pattern(&root, &no_ignored, "start.*end", &ml).unwrap();
        assert_eq!(
            hits,
            vec![SearchHit {
                path: "src/m.txt".into(),
                line: 0,
                matched_lines: vec!["start".into(), "middle".into(), "end".into()],
                context_before: vec![],
                context_after: vec![],
            }]
        );

        // Line mode cannot match across lines.
        let line_mode = SearchOpts::default();
        assert!(
            search_pattern(&root, &no_ignored, "start.*end", &line_mode)
                .unwrap()
                .is_empty()
        );

        // Matches within one line collapse into a single hit.
        write(&root, "src/dup.txt", "foo boo\n");
        let hits = search_pattern(&root, &no_ignored, "boo", &line_mode).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line, 0);

        // Multiline matches that stay within one line remain separate hits.
        let hits = search_pattern(&root, &no_ignored, "e", &ml).unwrap();
        let paths_lines: Vec<(String, usize)> =
            hits.iter().map(|h| (h.path.clone(), h.line)).collect();
        assert_eq!(
            paths_lines,
            vec![
                ("src/m.txt".into(), 1),
                ("src/m.txt".into(), 2),
                ("src/m.txt".into(), 3)
            ]
        );

        // A match ending exactly on a newline covers only full lines.
        let hits = search_pattern(&root, &no_ignored, "start\n", &ml).unwrap();
        assert_eq!(hits[0].matched_lines, vec!["start".to_string()]);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn search_parallel_matches_sequential_order() {
        let root = temp_root("search-parallel");
        let names = ["f1.txt", "f2.txt", "f3.txt", "f4.txt", "f5.txt", "f6.txt"];
        for (i, name) in names.iter().enumerate() {
            write(
                &root,
                name,
                &format!("needle {i} a\nneedle {i} b\nother\nneedle {i} c\n"),
            );
        }
        let opts = SearchOpts {
            context_lines_before: 1,
            context_lines_after: 1,
            ..Default::default()
        };
        let parallel = search_pattern(&root, &[], "needle", &opts).unwrap();
        let mut expected = Vec::new();
        for name in names {
            let single = SearchOpts {
                relative_path: Some(name),
                ..opts.clone()
            };
            expected.extend(search_pattern(&root, &[], "needle", &single).unwrap());
        }
        assert_eq!(parallel, expected);
        let lines: Vec<(&str, usize)> =
            parallel.iter().map(|h| (h.path.as_str(), h.line)).collect();
        assert_eq!(
            lines,
            vec![
                ("f1.txt", 0),
                ("f1.txt", 1),
                ("f1.txt", 3),
                ("f2.txt", 0),
                ("f2.txt", 1),
                ("f2.txt", 3),
                ("f3.txt", 0),
                ("f3.txt", 1),
                ("f3.txt", 3),
                ("f4.txt", 0),
                ("f4.txt", 1),
                ("f4.txt", 3),
                ("f5.txt", 0),
                ("f5.txt", 1),
                ("f5.txt", 3),
                ("f6.txt", 0),
                ("f6.txt", 1),
                ("f6.txt", 3),
            ]
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn search_streaming_preserves_sorted_order_and_filters() {
        // search_pattern walks on a producer thread and scans on workers,
        // so neither walk order nor completion order leaks into the
        // result: hits stay sorted by path (the old materialized-walk
        // order) across many directories, with every filter applied.
        let root = temp_root("search-streaming");
        // Created deliberately out of sorted order and across dirs.
        write(&root, "z/b.ts", "needle z\n");
        write(&root, "a/z.ts", "needle az\n");
        write(&root, "a/a.ts", "needle aa\n");
        write(&root, "a/note.txt", "needle txt\n");
        write(&root, "m/mid.ts", "needle m\n");
        write(&root, "vendor/v.ts", "needle vendor\n");
        write(&root, ".gitignore", "ignored.txt\n");
        write(&root, "ignored.txt", "needle ignored\n");
        write(&root, ".hidden.txt", "needle hidden\n");
        write(&root, "node_modules/pkg.js", "needle module\n");
        write(&root, ".git/config", "needle git\n");
        let ignored = owned(&["vendor"]);
        let path_list =
            |hits: &[SearchHit]| hits.iter().map(|h| h.path.clone()).collect::<Vec<_>>();

        let hits = search_pattern(&root, &ignored, "needle", &SearchOpts::default()).unwrap();
        assert_eq!(
            path_list(&hits),
            vec!["a/a.ts", "a/note.txt", "a/z.ts", "m/mid.ts", "z/b.ts"]
        );

        let included = SearchOpts {
            paths_include_glob: Some("a/*.ts"),
            ..Default::default()
        };
        let hits = search_pattern(&root, &ignored, "needle", &included).unwrap();
        assert_eq!(path_list(&hits), vec!["a/a.ts", "a/z.ts"]);

        let excluded = SearchOpts {
            paths_exclude_glob: Some("a/a.ts"),
            ..Default::default()
        };
        let hits = search_pattern(&root, &ignored, "needle", &excluded).unwrap();
        assert_eq!(
            path_list(&hits),
            vec!["a/note.txt", "a/z.ts", "m/mid.ts", "z/b.ts"]
        );

        let code_only = SearchOpts {
            restrict_search_to_code_files: true,
            ..Default::default()
        };
        let hits = search_pattern(&root, &ignored, "needle", &code_only).unwrap();
        assert_eq!(
            path_list(&hits),
            vec!["a/a.ts", "a/z.ts", "m/mid.ts", "z/b.ts"]
        );

        // Unfiltered streaming walk: hidden/ignored/module files appear
        // (but never .git), still in exact sorted path order.
        let all = SearchOpts {
            skip_ignored_files: false,
            ..Default::default()
        };
        let hits = search_pattern(&root, &ignored, "needle", &all).unwrap();
        assert_eq!(
            path_list(&hits),
            vec![
                ".hidden.txt",
                "a/a.ts",
                "a/note.txt",
                "a/z.ts",
                "ignored.txt",
                "m/mid.ts",
                "node_modules/pkg.js",
                "vendor/v.ts",
                "z/b.ts",
            ]
        );

        // Single explicitly named file: include glob still filters it,
        // but the code-extension restriction does not.
        let single_miss = SearchOpts {
            relative_path: Some("z/b.ts"),
            paths_include_glob: Some("a/*"),
            ..Default::default()
        };
        let hits = search_pattern(&root, &ignored, "needle", &single_miss).unwrap();
        assert!(hits.is_empty());
        let single_txt = SearchOpts {
            relative_path: Some("a/note.txt"),
            restrict_search_to_code_files: true,
            ..Default::default()
        };
        let hits = search_pattern(&root, &ignored, "needle", &single_txt).unwrap();
        assert_eq!(path_list(&hits), vec!["a/note.txt"]);

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn search_respects_ignored_paths() {
        let root = temp_root("search-ign");
        write(&root, "src/a.rs", "needle here\n");
        write(&root, "vendor/v.rs", "needle there\n");

        let no_ignored: Vec<String> = Vec::new();
        let opts = SearchOpts::default();
        let hits = search_pattern(&root, &no_ignored, "needle", &opts).unwrap();
        assert_eq!(hits.len(), 2);

        let hits = search_pattern(&root, &owned(&["vendor"]), "needle", &opts).unwrap();
        assert_eq!(
            hits.iter().map(|h| h.path.clone()).collect::<Vec<_>>(),
            vec!["src/a.rs"]
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn resolve_within_root_rejects_symlink_escapes() {
        use std::os::unix::fs::symlink;

        let root = temp_root("symlink-root");
        let outside = temp_root("symlink-outside");
        fs::write(outside.join("secret.txt"), "secret").unwrap();
        fs::create_dir_all(outside.join("dir")).unwrap();
        fs::create_dir_all(root.join("real")).unwrap();

        symlink(&outside, root.join("outdir")).unwrap();
        symlink(outside.join("secret.txt"), root.join("outfile")).unwrap();
        symlink(outside.join("missing.txt"), root.join("broken-out")).unwrap();
        symlink(outside.join("dir"), root.join("linkdir")).unwrap();
        symlink(root.join("real"), root.join("inlink")).unwrap();

        assert!(resolve_within_root(&root, "outdir").is_err());
        assert!(resolve_within_root(&root, "outdir/secret.txt").is_err());
        assert!(resolve_within_root(&root, "outfile").is_err());
        assert!(resolve_within_root(&root, "broken-out").is_err());
        assert!(resolve_within_root(&root, "linkdir/new.txt").is_err());
        assert!(resolve_within_root(&root, "../x").is_err());
        assert!(resolve_within_root(&root, "/etc/passwd").is_err());
        assert!(resolve_within_root(&root, "real/../../x").is_err());

        let canonical_root = fs::canonicalize(&root).unwrap();
        let new_file = resolve_within_root(&root, "nested/new.txt").unwrap();
        assert_eq!(new_file, canonical_root.join("nested/new.txt"));
        let through_internal = resolve_within_root(&root, "inlink/file.txt").unwrap();
        assert_eq!(through_internal, canonical_root.join("real/file.txt"));

        fs::remove_dir_all(&root).unwrap();
        fs::remove_dir_all(&outside).unwrap();
    }

    #[test]
    fn search_multiline_zero_width_matches_do_not_panic() {
        let root = temp_root("multiline-empty");
        write(&root, "src/e.txt", "ba\n\nxa\n");
        let no_ignored: Vec<String> = Vec::new();
        let ml = SearchOpts {
            multiline: true,
            ..Default::default()
        };
        for pat in ["a*", ".*", "^", "$", "^$", "b*"] {
            let hits = search_pattern(&root, &no_ignored, pat, &ml)
                .unwrap_or_else(|e| panic!("pattern {pat} failed: {e}"));
            for h in &hits {
                assert!(!h.matched_lines.is_empty(), "pattern {pat} empty hit");
                assert!(h.line < 3, "pattern {pat} line out of range");
                for (n, _) in &h.context_before {
                    assert!(*n < h.line);
                }
            }
        }

        let hits = search_pattern(&root, &no_ignored, "^", &ml).unwrap();
        assert_eq!(hits.len(), 3);
        assert!(hits.iter().all(|h| h.matched_lines.len() == 1));
        let hits = search_pattern(&root, &no_ignored, "$", &ml).unwrap();
        assert!(!hits.is_empty());
        assert!(hits.iter().all(|h| h.matched_lines.len() == 1));

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn unfiltered_find_files_and_list_dir_ignore_consistency() {
        let root = temp_root("unfiltered");
        write(&root, ".gitignore", "ignored.txt\n");
        write(&root, "ignored.txt", "x\n");
        write(&root, "kept.txt", "x\n");
        write(&root, ".hidden.txt", "x\n");
        write(&root, "node_modules/pkg.js", "x\n");

        let no_ignored: Vec<String> = Vec::new();
        let found = find_files(&root, "*.txt", "", false, &no_ignored).unwrap();
        assert!(found.contains(&"ignored.txt".to_string()));
        assert!(found.contains(&"kept.txt".to_string()));
        assert!(!found.contains(&".hidden.txt".to_string()));

        let direct = list_dir(&root, "", false, &[], true).unwrap();
        let rec = list_dir(&root, "", true, &[], true).unwrap();
        assert_eq!(direct, rec);
        assert_eq!(direct, vec![("kept.txt".to_string(), false)]);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn search_unfiltered_includes_hidden_and_ignored_but_skips_git() {
        let root = temp_root("search-unfiltered");
        write(&root, ".gitignore", "ignored.txt\n");
        write(&root, "ignored.txt", "needle ignored\n");
        write(&root, ".hidden.txt", "needle hidden\n");
        write(&root, "node_modules/pkg.js", "needle module\n");
        write(&root, ".git/config", "needle git\n");
        write(&root, "src/a.txt", "needle src\n");

        let opts_skip = SearchOpts::default();
        assert!(opts_skip.skip_ignored_files);
        let hits = search_pattern(&root, &[], "needle", &opts_skip).unwrap();
        let paths: Vec<String> = hits.iter().map(|h| h.path.clone()).collect();
        assert_eq!(paths, vec!["src/a.txt"]);

        let opts_all = SearchOpts {
            skip_ignored_files: false,
            ..Default::default()
        };
        let hits = search_pattern(&root, &owned(&["vendor"]), "needle", &opts_all).unwrap();
        let paths: Vec<String> = hits.iter().map(|h| h.path.clone()).collect();
        for expected in [
            ".hidden.txt",
            "ignored.txt",
            "node_modules/pkg.js",
            "src/a.txt",
        ] {
            assert!(
                paths.contains(&expected.to_string()),
                "missing {expected}: {paths:?}"
            );
        }
        assert!(!paths.iter().any(|p| p.starts_with(".git/")), "{paths:?}");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn list_dir_skip_ignored_false_and_true_consistency() {
        let root = temp_root("listdir-skip");
        write(&root, ".gitignore", "ignored.txt\n");
        write(&root, "ignored.txt", "x\n");
        write(&root, "kept.txt", "x\n");
        write(&root, ".hidden.txt", "x\n");
        write(&root, "node_modules/pkg.js", "x\n");
        write(&root, "vendor/v.txt", "x\n");
        write(&root, "sub/.gitignore", "inner.tmp\n");
        write(&root, "sub/inner.tmp", "x\n");
        write(&root, "sub/deep.txt", "x\n");

        let ignored = owned(&["vendor"]);
        let direct_all = list_dir(&root, "", false, &ignored, false).unwrap();
        let rec_all = list_dir(&root, "", true, &ignored, false).unwrap();
        for name in [
            ".hidden.txt",
            "ignored.txt",
            "kept.txt",
            "node_modules",
            "vendor",
            "sub",
        ] {
            assert!(
                direct_all.iter().any(|(p, _)| p == name),
                "direct missing {name}: {direct_all:?}"
            );
        }
        assert!(direct_all.iter().all(|(p, _)| !p.contains('/')));
        for path in [
            ".hidden.txt",
            "ignored.txt",
            "node_modules/pkg.js",
            "vendor/v.txt",
            "sub/inner.tmp",
            "sub/deep.txt",
        ] {
            assert!(
                rec_all.iter().any(|(p, _)| p == path),
                "recursive missing {path}: {rec_all:?}"
            );
        }

        let direct_skip = list_dir(&root, "", false, &ignored, true).unwrap();
        let rec_skip = list_dir(&root, "", true, &ignored, true).unwrap();
        assert_eq!(
            direct_skip,
            vec![("kept.txt".to_string(), false), ("sub".to_string(), true),]
        );
        assert!(rec_skip.iter().any(|(p, _)| p == "sub/deep.txt"));
        for (path, _) in &rec_skip {
            assert_ne!(path, ".hidden.txt");
            assert_ne!(path, "ignored.txt");
            assert_ne!(path, ".gitignore");
            assert!(!path.contains("node_modules"));
            assert!(!path.contains("vendor"));
            assert!(!path.contains("inner.tmp"));
        }
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn read_files_parallel_preserves_order_and_marks_failures() {
        let root = temp_root("readpar");
        let mut paths: Vec<PathBuf> = Vec::new();
        for i in 0..200 {
            let p = root.join(format!("f{i:03}.txt"));
            fs::write(&p, format!("content-{i}")).unwrap();
            paths.push(p);
        }
        // Sıra ve içerik korunur (paralel eşik üstü).
        let refs: Vec<&Path> = paths.iter().map(|p| p.as_path()).collect();
        let got = read_files_parallel(&refs);
        assert_eq!(got.len(), 200);
        for (i, g) in got.iter().enumerate() {
            assert_eq!(g.as_deref(), Some(format!("content-{i}").as_str()));
        }
        // Eksik dosya ve geçersiz UTF-8 `None` olur, sıra bozulmaz.
        let bad = root.join("bad.bin");
        fs::write(&bad, [0xff, 0xfe, 0x00]).unwrap();
        let missing = root.join("missing.txt");
        let mixed: Vec<&Path> = vec![
            paths[0].as_path(),
            missing.as_path(),
            bad.as_path(),
            paths[199].as_path(),
        ];
        let got = read_files_parallel(&mixed);
        assert_eq!(got[0].as_deref(), Some("content-0"));
        assert_eq!(got[1], None);
        assert_eq!(got[2], None);
        assert_eq!(got[3].as_deref(), Some("content-199"));
        // Boş girdi boş çıktı.
        assert!(read_files_parallel(&[]).is_empty());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn search_lines_fast_path_matches_fallback_on_edges() {
        // The incremental line tracking must reproduce the exact per-line
        // scan: first/last lines, trailing-newline phantom, empty lines in
        // context, adjacent hits, and context clipping at both ends.
        let root = temp_root("searchlines-edges");
        let texts = [
            "alpha\nbeta needle\ngamma\n",
            "alpha\nbeta needle\ngamma",
            "needle first\n\n\nlast needle",
            "\nneedle\n\n",
            "one\ntwo needle\nthree needle\nfour\n",
            "needle\nneedle\nneedle",
            "no hits here\nnone at all\n",
            "\n\n\n",
        ];
        let path = root.join("case.txt");
        for (before, after) in [(0usize, 0usize), (2, 2), (5, 5)] {
            let opts = SearchOpts {
                context_lines_before: before,
                context_lines_after: after,
                ..Default::default()
            };
            for text in texts {
                fs::write(&path, text).unwrap();
                for pattern in ["needle", "^needle", "needle$", "^beta needle$", ""] {
                    let re = Regex::new(pattern).unwrap();
                    let re_whole = Regex::new(&format!("(?m){pattern}")).unwrap();
                    let fast = search_lines(&re, Some(&re_whole), "case.txt", &path, &opts);
                    let reference = search_lines_fallback(&re, "case.txt", text, &opts);
                    assert_eq!(
                        fast, reference,
                        "text={text:?} pattern={pattern:?} ctx={before}/{after}"
                    );
                }
            }
        }
        fs::remove_dir_all(&root).unwrap();
    }
}

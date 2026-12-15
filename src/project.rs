use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;
use serde_yaml::Value as Yaml;
use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use crate::edits::replace_text;
use crate::fsutil;

#[derive(Debug, Clone, Default)]
pub struct ProjectConfig {
    pub project_name: Option<String>,
    pub language_servers: Vec<String>,
    pub ignored_paths: Vec<String>,
    pub excluded_tools: Vec<String>,
    pub included_optional_tools: Vec<String>,
    pub read_only: bool,
    pub line_ending: Option<String>,
    pub initial_prompt: Option<String>,
    pub read_only_memory_patterns: Vec<String>,
    pub ignored_memory_patterns: Vec<String>,
}

fn read_yaml_file(path: &Path) -> Result<Option<Yaml>> {
    match fs::read_to_string(path) {
        Ok(s) => {
            let v: Yaml = serde_yaml::from_str(&s)
                .with_context(|| format!("Invalid YAML in {}", path.display()))?;
            Ok(Some(v))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("Failed to read {}", path.display())),
    }
}

fn yaml_strings(v: Option<&Yaml>) -> Vec<String> {
    match v {
        Some(Yaml::Sequence(seq)) => seq
            .iter()
            .filter_map(|x| x.as_str().map(|s| s.to_string()))
            .collect(),
        Some(Yaml::String(s)) => vec![s.clone()],
        _ => Vec::new(),
    }
}

fn yaml_bool(v: Option<&Yaml>) -> bool {
    v.and_then(|x| x.as_bool()).unwrap_or(false)
}

fn yaml_string(v: Option<&Yaml>) -> Option<String> {
    v.and_then(|x| x.as_str())
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty())
}

impl ProjectConfig {
    fn from_yaml(map: &serde_yaml::Mapping) -> Self {
        let get = |key: &str| map.get(Yaml::String(key.to_string()));
        let mut servers = yaml_strings(get("language_servers"));
        if servers.is_empty() {
            servers = yaml_strings(get("languages"));
        }
        ProjectConfig {
            project_name: yaml_string(get("project_name")),
            language_servers: servers,
            ignored_paths: yaml_strings(get("ignored_paths")),
            excluded_tools: yaml_strings(get("excluded_tools")),
            included_optional_tools: yaml_strings(get("included_optional_tools")),
            read_only: yaml_bool(get("read_only")),
            line_ending: yaml_string(get("line_ending")),
            initial_prompt: yaml_string(get("initial_prompt")),
            read_only_memory_patterns: yaml_strings(get("read_only_memory_patterns")),
            ignored_memory_patterns: yaml_strings(get("ignored_memory_patterns")),
        }
    }

    fn merge_from(&mut self, other: &ProjectConfig) {
        // project.local.yml overrides only what it explicitly specifies; detect presence via YAML directly in load.
        let _ = other;
    }
}

#[derive(Debug, Clone)]
pub struct Project {
    pub root: PathBuf,
    pub config: ProjectConfig,
}

fn serena_home() -> Result<PathBuf> {
    for key in ["FASTFIND_HOME", "GLYPH_HOME", "SERENA_HOME"] {
        if let Ok(h) = env::var(key)
            && !h.trim().is_empty()
        {
            return Ok(PathBuf::from(h));
        }
    }
    let home = env::var("HOME").map_err(|_| anyhow!("HOME environment variable is not set"))?;
    Ok(PathBuf::from(home).join(".serena"))
}

fn compile_memory_pattern(pat: &str) -> Result<Regex> {
    Regex::new(&format!("^(?:{pat})$"))
        .with_context(|| format!("Invalid memory pattern in project configuration: '{pat}'"))
}

/// Var olan yol bileşenlerinde sembolik bağlantı varsa reddet.
fn reject_symlink_components(base: &Path, rel: &str) -> Result<()> {
    let mut cur = base.to_path_buf();
    for comp in Path::new(rel).components() {
        match comp {
            std::path::Component::Normal(c) => cur.push(c),
            _ => bail!("Invalid memory path component in: {rel}"),
        }
        if let Ok(md) = fs::symlink_metadata(&cur)
            && md.file_type().is_symlink()
        {
            bail!(
                "Symbolic links are not allowed in memory paths: {}",
                cur.display()
            );
        }
    }
    Ok(())
}

impl Project {
    pub fn load(root: &Path) -> Result<Self> {
        let canonical = fs::canonicalize(root)
            .with_context(|| format!("Project directory does not exist: {}", root.display()))?;
        if !canonical.is_dir() {
            bail!("Project path is not a directory: {}", root.display());
        }
        let serena_dir = canonical.join(".serena");
        let base = read_yaml_file(&serena_dir.join("project.yml"))?;
        let local = read_yaml_file(&serena_dir.join("project.local.yml"))?;

        let mut merged = serde_yaml::Mapping::new();
        if let Some(Yaml::Mapping(m)) = base {
            merged = m;
        }
        if let Some(Yaml::Mapping(m)) = local {
            for (k, v) in m {
                merged.insert(k, v);
            }
        }
        let config = ProjectConfig::from_yaml(&merged);
        for pat in config
            .read_only_memory_patterns
            .iter()
            .chain(config.ignored_memory_patterns.iter())
        {
            compile_memory_pattern(pat)?;
        }
        Ok(Project {
            root: canonical,
            config,
        })
    }

    pub fn name(&self) -> String {
        self.config.project_name.clone().unwrap_or_else(|| {
            self.root
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| self.root.display().to_string())
        })
    }

    pub fn serena_dir(&self) -> PathBuf {
        self.root.join(".serena")
    }

    pub fn memories_dir(&self) -> PathBuf {
        self.serena_dir().join("memories")
    }

    pub fn resolve(&self, rel: &str) -> Result<PathBuf> {
        fsutil::resolve_within_root(&self.root, rel)
    }

    pub fn rel(&self, abs: &Path) -> String {
        fsutil::rel_string(&self.root, abs)
    }

    pub fn ignored(&self) -> &[String] {
        &self.config.ignored_paths
    }

    pub fn is_read_only(&self) -> bool {
        self.config.read_only
    }

    fn matches_any(patterns: &[String], name: &str) -> bool {
        patterns.iter().any(|p| {
            compile_memory_pattern(p)
                .map(|re| re.is_match(name))
                .unwrap_or(false)
        })
    }

    pub fn sanitize_memory_name(name: &str) -> Result<String> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            bail!("Memory name must not be empty");
        }
        let trimmed = trimmed.strip_prefix("mem:").unwrap_or(trimmed).trim();
        if trimmed.starts_with('/') || trimmed.starts_with('\\') || trimmed.contains('\0') {
            bail!("Invalid memory name: {name}");
        }
        let normalized = trimmed.replace('\\', "/");
        let raw_parts: Vec<&str> = normalized.split('/').collect();
        let last_idx = raw_parts.len() - 1;
        let mut parts: Vec<&str> = Vec::new();
        for (i, part) in raw_parts.iter().enumerate() {
            if part.is_empty() || *part == "." || *part == ".." {
                bail!("Invalid memory name: {name}");
            }
            let part = if i == last_idx {
                part.strip_suffix(".md").unwrap_or(part)
            } else {
                part
            };
            if part.is_empty() || part == "." || part == ".." {
                bail!("Invalid memory name: {name}");
            }
            parts.push(part);
        }
        if parts.is_empty() {
            bail!("Memory name must not be empty");
        }
        Ok(parts.join("/"))
    }

    /// Returns (absolute path, is_global/read-only, canonical name without .md).
    /// Memory paths must stay inside the project's memories directory (or the
    /// global memories directory); symlinks are never followed or written through.
    fn memory_target(&self, name: &str) -> Result<(PathBuf, bool, String)> {
        let clean = Self::sanitize_memory_name(name)?;
        if Self::matches_any(&self.config.ignored_memory_patterns, &clean) {
            bail!("Memory '{clean}' is ignored by project configuration (ignored_memory_patterns)");
        }
        if let Some(rest) = clean.strip_prefix("global/") {
            if rest.is_empty() {
                bail!("Invalid memory name: {name}");
            }
            let base = serena_home()?.join("memories").join("global");
            let rel_file = format!("{rest}.md");
            match fs::symlink_metadata(&base) {
                Ok(md) => {
                    if md.file_type().is_symlink() {
                        bail!(
                            "Symbolic links are not allowed in memory paths: {}",
                            base.display()
                        );
                    }
                    if !md.is_dir() {
                        bail!(
                            "Global memories path is not a directory: {}",
                            base.display()
                        );
                    }
                    reject_symlink_components(&base, &rel_file)?;
                    let base_canon = fs::canonicalize(&base)?;
                    let target = fsutil::resolve_within_root(&base_canon, &rel_file)?;
                    if !target.starts_with(&base_canon) {
                        bail!("Memory path escapes the global memories directory: {clean}");
                    }
                    Ok((target, true, clean))
                }
                Err(_) => Ok((base.join(&rel_file), true, clean)),
            }
        } else {
            let rel_mem = format!(".serena/memories/{clean}.md");
            reject_symlink_components(&self.root, &rel_mem)?;
            let target = fsutil::resolve_within_root(&self.root, &rel_mem)?;
            let base = fsutil::resolve_within_root(&self.root, ".serena/memories")?;
            if !target.starts_with(&base) {
                bail!("Memory path escapes the project memories directory: {clean}");
            }
            Ok((target, false, clean))
        }
    }

    fn collect_memory_names(dir: &Path, prefix: &str, out: &mut BTreeSet<String>) -> Result<()> {
        let Ok(entries) = fs::read_dir(dir) else {
            return Ok(());
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(md) = fs::symlink_metadata(&path) else {
                continue;
            };
            if md.file_type().is_symlink() {
                // Sembolik bağlantıları (özellikle kök dışına işaret edenleri) izleme.
                continue;
            }
            if md.is_dir() {
                let seg = entry.file_name().to_string_lossy().to_string();
                Self::collect_memory_names(&path, &format!("{prefix}{seg}/"), out)?;
            } else if md.is_file() && path.extension().and_then(|e| e.to_str()) == Some("md") {
                let stem = path
                    .file_stem()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_default();
                out.insert(format!("{prefix}{stem}"));
            }
        }
        Ok(())
    }

    /// (writable memories, read-only memories) sorted by name.
    pub fn list_memories(&self) -> Result<(Vec<String>, Vec<String>)> {
        let mut names = BTreeSet::new();
        let local_base = self.memories_dir();
        if fs::symlink_metadata(&local_base)
            .map(|m| !m.file_type().is_symlink() && m.is_dir())
            .unwrap_or(true)
        {
            Self::collect_memory_names(&local_base, "", &mut names)?;
        }
        let mut global = BTreeSet::new();
        if let Ok(home) = serena_home() {
            let global_base = home.join("memories").join("global");
            if fs::symlink_metadata(&global_base)
                .map(|m| !m.file_type().is_symlink() && m.is_dir())
                .unwrap_or(true)
            {
                Self::collect_memory_names(&global_base, "global/", &mut global)?;
            }
        }
        let mut memories = Vec::new();
        let mut read_only = Vec::new();
        for (name, is_global) in names
            .into_iter()
            .map(|n| (n, false))
            .chain(global.into_iter().map(|n| (n, true)))
        {
            if Self::matches_any(&self.config.ignored_memory_patterns, &name) {
                continue;
            }
            let ro = is_global || Self::matches_any(&self.config.read_only_memory_patterns, &name);
            if ro {
                read_only.push(name);
            } else {
                memories.push(name);
            }
        }
        Ok((memories, read_only))
    }

    pub fn read_memory(&self, name: &str) -> Result<String> {
        let (path, _, clean) = self.memory_target(name)?;
        fs::read_to_string(&path).with_context(|| format!("Memory '{clean}' not found"))
    }

    pub fn write_memory(&self, name: &str, content: &str) -> Result<()> {
        if self.is_read_only() {
            bail!("Project is read-only; cannot write memories");
        }
        let (path, is_global, clean) = self.memory_target(name)?;
        if is_global {
            bail!("Cannot write read-only memory '{clean}'");
        }
        if Self::matches_any(&self.config.read_only_memory_patterns, &clean) {
            bail!("Memory '{clean}' is read-only according to project configuration");
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        // Dizin oluşturma sonrası sembolik bağlantı yarışına karşı yeniden doğrula.
        let (path, _, _) = self.memory_target(name)?;
        fs::write(&path, content).with_context(|| format!("Failed to write memory '{clean}'"))?;
        Ok(())
    }

    pub fn delete_memory(&self, name: &str) -> Result<()> {
        if self.is_read_only() {
            bail!("Project is read-only; cannot delete memories");
        }
        let (path, is_global, clean) = self.memory_target(name)?;
        if is_global {
            bail!("Cannot delete read-only memory '{clean}'");
        }
        if Self::matches_any(&self.config.read_only_memory_patterns, &clean) {
            bail!("Memory '{clean}' is read-only according to project configuration");
        }
        if !path.exists() {
            bail!("Memory '{clean}' not found");
        }
        fs::remove_file(&path).with_context(|| format!("Failed to delete memory '{clean}'"))?;
        Ok(())
    }

    pub fn rename_memory(&self, old_name: &str, new_name: &str) -> Result<()> {
        if self.is_read_only() {
            bail!("Project is read-only; cannot rename memories");
        }
        let (old_path, old_global, old_clean) = self.memory_target(old_name)?;
        let (new_path, new_global, new_clean) = self.memory_target(new_name)?;
        if old_global || new_global {
            bail!("Cannot rename global (read-only) memories");
        }
        if Self::matches_any(&self.config.read_only_memory_patterns, &old_clean) {
            bail!("Memory '{old_clean}' is read-only according to project configuration");
        }
        if Self::matches_any(&self.config.read_only_memory_patterns, &new_clean) {
            bail!("Memory '{new_clean}' is read-only according to project configuration");
        }
        if !old_path.exists() {
            bail!("Memory '{old_clean}' not found");
        }
        if new_path.exists() {
            bail!("Memory '{new_clean}' already exists");
        }
        if let Some(parent) = new_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let (old_path, _, _) = self.memory_target(old_name)?;
        let (new_path, _, _) = self.memory_target(new_name)?;
        if new_path.exists() {
            bail!("Memory '{new_clean}' already exists");
        }
        fs::rename(&old_path, &new_path)
            .with_context(|| format!("Failed to rename memory '{old_clean}' to '{new_clean}'"))?;
        Ok(())
    }

    pub fn edit_memory(
        &self,
        name: &str,
        needle: &str,
        repl: &str,
        mode: &str,
        allow_multiple: bool,
    ) -> Result<()> {
        let content = self.read_memory(name)?;
        let new_content = replace_text(&content, needle, repl, mode, allow_multiple)?;
        let (_, is_global, clean) = self.memory_target(name)?;
        if is_global {
            bail!("Cannot edit read-only memory '{clean}'");
        }
        self.write_memory(name, &new_content)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_name_sanitization() {
        assert_eq!(Project::sanitize_memory_name("mem:auth").unwrap(), "auth");
        assert_eq!(
            Project::sanitize_memory_name("frontend/auth.md").unwrap(),
            "frontend/auth"
        );
        // Yalnız son segmentin .md'si kaldırılır.
        assert_eq!(
            Project::sanitize_memory_name("a.md/b.md").unwrap(),
            "a.md/b"
        );
        // .md kaldırıldıktan sonra . / .. kontrolü yapılır.
        assert!(Project::sanitize_memory_name("..md").is_err());
        assert!(Project::sanitize_memory_name("a/..md").is_err());
        assert!(Project::sanitize_memory_name(".md").is_err());
        assert!(Project::sanitize_memory_name("../escape").is_err());
        assert!(Project::sanitize_memory_name("/abs").is_err());
        assert!(Project::sanitize_memory_name("").is_err());
    }

    #[test]
    fn memory_patterns_use_full_match_and_reject_invalid_regex() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "serena-project-patterns-{}-{nanos}",
            std::process::id()
        ));
        let memories = root.join(".serena").join("memories");
        fs::create_dir_all(&memories).unwrap();
        fs::write(
            root.join(".serena").join("project.yml"),
            "project_name: test\nignored_memory_patterns:\n  - \"secret\"\n",
        )
        .unwrap();
        fs::write(memories.join("secret.md"), "hidden").unwrap();
        fs::write(memories.join("secret_extra.md"), "visible").unwrap();
        let project = Project::load(&root).unwrap();
        let (listed, _) = project.list_memories().unwrap();
        assert_eq!(listed, vec!["secret_extra".to_string()]);
        // Tam eşleşme: "secret" deseni "secret_extra"yı engellemez.
        assert_eq!(project.read_memory("secret_extra").unwrap(), "visible");
        assert!(project.read_memory("secret").is_err());

        // Geçersiz regex Project::load sırasında reddedilir.
        fs::write(
            root.join(".serena").join("project.yml"),
            "project_name: test\nignored_memory_patterns:\n  - \"[unclosed\"\n",
        )
        .unwrap();
        let err = Project::load(&root).unwrap_err();
        assert!(
            format!("{err:#}").contains("Invalid memory pattern"),
            "{err:#}"
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn ignored_memory_patterns_block_all_memory_operations() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "serena-project-ignored-{}-{nanos}",
            std::process::id()
        ));
        let memories = root.join(".serena").join("memories");
        fs::create_dir_all(&memories).unwrap();
        fs::write(
            root.join(".serena").join("project.yml"),
            "project_name: test\nignored_memory_patterns:\n  - \"secret.*\"\n",
        )
        .unwrap();
        fs::write(memories.join("secret_one.md"), "hidden").unwrap();
        fs::write(memories.join("normal.md"), "needle").unwrap();
        let project = Project::load(&root).unwrap();

        let err = project.read_memory("secret_one").unwrap_err();
        assert!(err.to_string().contains("ignored"), "{err:#}");
        let err = project.write_memory("secret_two", "x").unwrap_err();
        assert!(err.to_string().contains("ignored"), "{err:#}");
        let err = project.delete_memory("secret_one").unwrap_err();
        assert!(err.to_string().contains("ignored"), "{err:#}");
        let err = project
            .edit_memory("secret_one", "hidden", "changed", "literal", false)
            .unwrap_err();
        assert!(err.to_string().contains("ignored"), "{err:#}");
        let err = project.rename_memory("secret_one", "free").unwrap_err();
        assert!(err.to_string().contains("ignored"), "{err:#}");
        let err = project.rename_memory("normal", "secret_new").unwrap_err();
        assert!(err.to_string().contains("ignored"), "{err:#}");
        assert_eq!(
            fs::read_to_string(memories.join("secret_one.md")).unwrap(),
            "hidden"
        );
        assert!(memories.join("normal.md").exists());
        assert!(!memories.join("free.md").exists());
        assert!(!memories.join("secret_two.md").exists());

        project
            .edit_memory("normal", "needle", "changed", "literal", false)
            .unwrap();
        assert_eq!(
            fs::read_to_string(memories.join("normal.md")).unwrap(),
            "changed"
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn rename_memory_respects_read_only_patterns() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "serena-project-rename-{}-{nanos}",
            std::process::id()
        ));
        let memories = root.join(".serena").join("memories");
        fs::create_dir_all(&memories).unwrap();
        fs::write(
            root.join(".serena").join("project.yml"),
            "project_name: test\nread_only_memory_patterns:\n  - \"locked.*\"\n",
        )
        .unwrap();
        fs::write(memories.join("locked.md"), "secret").unwrap();
        fs::write(memories.join("normal.md"), "normal").unwrap();

        let project = Project::load(&root).unwrap();
        // Eski isim salt okunur desene uyuyorsa reddedilir.
        let err = project.rename_memory("locked", "free").unwrap_err();
        assert!(err.to_string().contains("read-only"), "{err:#}");
        assert!(memories.join("locked.md").exists());
        // Yeni isim salt okunur desene uyuyorsa reddedilir.
        let err = project.rename_memory("normal", "locked_new").unwrap_err();
        assert!(err.to_string().contains("read-only"), "{err:#}");
        assert!(memories.join("normal.md").exists());
        // İkisi de izinliyse taşınır.
        project.rename_memory("normal", "moved").unwrap();
        assert!(!memories.join("normal.md").exists());
        assert!(memories.join("moved.md").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn memory_symlink_escape_is_rejected() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!(
            "serena-project-memlink-{}-{nanos}",
            std::process::id()
        ));
        let root = base.join("project");
        let memories = root.join(".serena").join("memories");
        let outside = base.join("outside");
        fs::create_dir_all(&memories).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(
            root.join(".serena").join("project.yml"),
            "project_name: test\n",
        )
        .unwrap();
        let secret = outside.join("secret.md");
        fs::write(&secret, "TOP SECRET").unwrap();
        let outside_dir = outside.join("dir");
        fs::create_dir_all(&outside_dir).unwrap();
        fs::write(outside_dir.join("leak.md"), "LEAK").unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&secret, memories.join("evil.md")).unwrap();
            std::os::unix::fs::symlink(&outside_dir, memories.join("evil_dir")).unwrap();
        }

        let project = Project::load(&root).unwrap();
        #[cfg(unix)]
        {
            assert!(project.read_memory("evil").is_err());
            assert!(project.write_memory("evil", "pwned").is_err());
            assert_eq!(fs::read_to_string(&secret).unwrap(), "TOP SECRET");
            assert!(project.delete_memory("evil").is_err());
            assert!(secret.exists());
            let (names, _) = project.list_memories().unwrap();
            assert!(!names.iter().any(|n| n == "evil"));
            assert!(!names.iter().any(|n| n.starts_with("evil_dir")));
        }
        // Normal ve iç içe bellekler çalışmaya devam eder.
        project.write_memory("normal", "ok").unwrap();
        project.write_memory("topic/nested", "nested ok").unwrap();
        assert_eq!(project.read_memory("normal").unwrap(), "ok");
        assert_eq!(project.read_memory("topic/nested").unwrap(), "nested ok");
        let (names, _) = project.list_memories().unwrap();
        assert!(names.contains(&"normal".to_string()));
        assert!(names.contains(&"topic/nested".to_string()));
        fs::remove_dir_all(&base).unwrap();
    }
}

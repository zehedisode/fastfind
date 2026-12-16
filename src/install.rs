use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const AGENTS_MARKER: &str = "## Kod arama (mecburi: FastFind / FF)";
const AGENTS_RULE: &str = r#"## Kod arama (mecburi: FastFind / FF)
- Kod arama, dosya/klasor tarama, sembol bulma, tanim/referans/ozet cikarma ve desen arama islerinde HER PROJEDE varsayilan ve zorunlu arac FastFind (FF) MCP'dir.
- Dogrudan dosya okuma, grep/glob veya kabuk aramasi yerine once FastFind kullanilir; FastFind'de karsiligi olmayan veya hata verdigi/uygun olmadigi durumlarda diger yola gecilir ve gerekce kisaca yazilir.
- Ana oturum ve tum alt ajanlar (isci, kontrolcu, arastirici, genel) bu kurala uyar."#;

#[derive(Debug, Clone)]
struct Member {
    key: String,
    key_start: usize,
    value_start: usize,
    value_end: usize,
}

pub fn run() -> Result<()> {
    let home = env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .context("HOME ortam degiskeni tanimli degil")?;
    let exe = env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(str::to_owned))
        .unwrap_or_else(|| "fastfind".to_owned());
    let report = install_into(&home, &exe)?;
    let opencode_dir = home.join(".config").join("opencode");
    if report.config_changed {
        println!(
            "fastfind: {} guncellendi (fastfind MCP girisi eklendi)",
            opencode_dir.join("opencode.jsonc").display()
        );
    } else {
        println!(
            "fastfind: {} zaten hazir (fastfind MCP girisi mevcut)",
            opencode_dir.join("opencode.jsonc").display()
        );
    }
    if report.agents_changed {
        println!(
            "fastfind: {} guncellendi (mecburi FastFind kurali eklendi)",
            opencode_dir.join("AGENTS.md").display()
        );
    } else {
        println!(
            "fastfind: {} zaten hazir (kural mevcut)",
            opencode_dir.join("AGENTS.md").display()
        );
    }
    Ok(())
}

struct InstallReport {
    config_changed: bool,
    agents_changed: bool,
}

fn install_into(home: &Path, exe: &str) -> Result<InstallReport> {
    let dir = home.join(".config").join("opencode");
    let config_path = dir.join("opencode.jsonc");
    let agents_path = dir.join("AGENTS.md");

    // Validate and prepare both updates before writing anything.
    let new_config = match fs::read_to_string(&config_path) {
        Ok(text) => prepare_config(Some(&text), exe)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => prepare_config(None, exe)?,
        Err(e) => {
            return Err(e).with_context(|| format!("{} okunamadi", config_path.display()));
        }
    };
    let new_agents = match fs::read_to_string(&agents_path) {
        Ok(text) => prepare_agents(Some(&text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => prepare_agents(None),
        Err(e) => {
            return Err(e).with_context(|| format!("{} okunamadi", agents_path.display()));
        }
    };

    fs::create_dir_all(&dir).with_context(|| format!("{} olusturulamadi", dir.display()))?;

    let config_changed = match &new_config {
        Some(text) => {
            write_atomic(&config_path, text)?;
            true
        }
        None => false,
    };
    let agents_changed = match &new_agents {
        Some(text) => {
            write_atomic(&agents_path, text)?;
            true
        }
        None => false,
    };
    Ok(InstallReport {
        config_changed,
        agents_changed,
    })
}

fn prepare_config(existing: Option<&str>, exe: &str) -> Result<Option<String>> {
    let Some(text) = existing else {
        let entry = fastfind_entry("      ", exe);
        return Ok(Some(format!(
            "{{\n  \"mcp\": {{\n    \"servers\": {{\n      {entry}\n    }}\n  }}\n}}\n"
        )));
    };
    // Validate JSONC first; never modify a broken file.
    let stripped = strip_jsonc(text)?;
    let value: Value = serde_json::from_str(&stripped)
        .context("opencode.jsonc gecerli JSONC degil; dosya degistirilmedi")?;
    if !value.is_object() {
        bail!("opencode.jsonc kok nesnesi obje olmali; dosya degistirilmedi");
    }

    let root_start = find_root_object_start(text)?;
    let root_members = object_members(text, root_start)?;

    let (obj_start, members, entry) = if let Some(mcp) = find_member(&root_members, "mcp") {
        if !text[mcp.value_start..].starts_with('{') {
            bail!("opencode.jsonc icinde mcp obje degil; dosya degistirilmedi");
        }
        let mcp_members = object_members(text, mcp.value_start)?;
        if let Some(servers) = find_member(&mcp_members, "servers") {
            if !text[servers.value_start..].starts_with('{') {
                bail!("opencode.jsonc icinde mcp.servers obje degil; dosya degistirilmedi");
            }
            let server_members = object_members(text, servers.value_start)?;
            if find_member(&server_members, "fastfind").is_some() {
                return Ok(None);
            }
            let indent = member_indent(text, servers.value_start, &server_members);
            (
                servers.value_start,
                server_members,
                fastfind_entry(&indent, exe),
            )
        } else {
            if find_member(&mcp_members, "fastfind").is_some() {
                return Ok(None);
            }
            let indent = member_indent(text, mcp.value_start, &mcp_members);
            let inner = format!("{indent}  ");
            let ff = fastfind_entry(&inner, exe);
            let servers_entry = format!("\"servers\": {{\n{inner}{ff}\n{indent}}}");
            (mcp.value_start, mcp_members, servers_entry)
        }
    } else if let Some(servers) = find_member(&root_members, "mcpServers") {
        if !text[servers.value_start..].starts_with('{') {
            bail!("opencode.jsonc icinde mcpServers obje degil; dosya degistirilmedi");
        }
        let server_members = object_members(text, servers.value_start)?;
        if find_member(&server_members, "fastfind").is_some() {
            return Ok(None);
        }
        let indent = member_indent(text, servers.value_start, &server_members);
        (
            servers.value_start,
            server_members,
            fastfind_entry(&indent, exe),
        )
    } else {
        let indent = member_indent(text, root_start, &root_members);
        let inner = format!("{indent}  ");
        let mcp_inner = format!("{inner}  ");
        let ff = fastfind_entry(&mcp_inner, exe);
        let mcp_entry =
            format!("\"mcp\": {{\n{inner}\"servers\": {{\n{mcp_inner}{ff}\n{inner}}}\n{indent}}}");
        (root_start, root_members, mcp_entry)
    };

    let updated = insert_member(text, obj_start, &members, &entry);
    let new_stripped = strip_jsonc(&updated)?;
    let new_value: Value = serde_json::from_str(&new_stripped)
        .context("guncellenen opencode.jsonc gecerli JSONC degil; dosya degistirilmedi")?;
    if !new_value.is_object() {
        bail!("guncellenen opencode.jsonc beklenen bicimde degil; dosya degistirilmedi");
    }
    Ok(Some(updated))
}

fn fastfind_entry(indent: &str, exe: &str) -> String {
    let command = serde_json::to_string(&vec![exe, "start-mcp-server", "--project-from-cwd"])
        .unwrap_or_else(|_| "[]".to_owned());
    format!(
        "\"fastfind\": {{\n{indent}  \"type\": \"local\",\n{indent}  \"command\": {command}\n{indent}}}"
    )
}

fn insert_member(text: &str, obj_start: usize, members: &[Member], entry: &str) -> String {
    if let Some(last) = members.last() {
        let indent = line_indent(text, last.key_start);
        let mut out = String::with_capacity(text.len() + entry.len() + 3);
        out.push_str(&text[..last.value_end]);
        out.push_str(",\n");
        out.push_str(&indent);
        out.push_str(entry);
        out.push_str(&text[last.value_end..]);
        out
    } else {
        let base = line_indent(text, obj_start);
        let indent = format!("{base}  ");
        let mut out = String::with_capacity(text.len() + entry.len() + 4);
        out.push_str(&text[..=obj_start]);
        out.push('\n');
        out.push_str(&indent);
        out.push_str(entry);
        out.push('\n');
        out.push_str(&base);
        out.push_str(&text[obj_start + 1..]);
        out
    }
}

fn member_indent(text: &str, obj_start: usize, members: &[Member]) -> String {
    if let Some(last) = members.last() {
        line_indent(text, last.key_start)
    } else {
        format!("{}  ", line_indent(text, obj_start))
    }
}

fn find_member<'a>(members: &'a [Member], key: &str) -> Option<&'a Member> {
    members.iter().find(|m| m.key == key)
}

fn line_indent(text: &str, pos: usize) -> String {
    let start = text[..pos].rfind('\n').map(|i| i + 1).unwrap_or(0);
    text[start..pos]
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect()
}

fn prepare_agents(existing: Option<&str>) -> Option<String> {
    let existing = existing.unwrap_or("");
    if existing.contains(AGENTS_MARKER) {
        return None;
    }
    let mut out = String::new();
    if existing.is_empty() {
        out.push_str(AGENTS_RULE);
        out.push('\n');
    } else {
        out.push_str(existing);
        if !out.ends_with('\n') {
            out.push('\n');
        }
        if !out.ends_with("\n\n") {
            out.push('\n');
        }
        out.push_str(AGENTS_RULE);
        out.push('\n');
    }
    Some(out)
}

fn write_atomic(path: &Path, content: &str) -> Result<()> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    let parent = path.parent().context("hedef dizin bulunamadi")?;
    fs::create_dir_all(parent).with_context(|| format!("{} olusturulamadi", parent.display()))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("hedef dosya adi gecersiz")?;
    let existing_perms = fs::metadata(path).ok().map(|m| m.permissions());
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let counter = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(
        ".{name}.fastfind-tmp-{}-{}-{}",
        std::process::id(),
        counter,
        nanos
    ));
    let write_result = (|| -> Result<()> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&tmp)
            .with_context(|| format!("{} olusturulamadi", tmp.display()))?;
        if let Some(perms) = &existing_perms {
            file.set_permissions(perms.clone())
                .with_context(|| format!("{} izinleri ayarlanamadi", tmp.display()))?;
        }
        file.write_all(content.as_bytes())
            .with_context(|| format!("{} yazilamadi", tmp.display()))?;
        file.sync_all()
            .with_context(|| format!("{} senkronize edilemedi", tmp.display()))?;
        drop(file);
        fs::rename(&tmp, path).with_context(|| format!("{} guncellenemedi", path.display()))?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_result
}

// ---- Minimal JSONC scanning helpers ----

fn strip_jsonc(text: &str) -> Result<String> {
    let b = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    while i < b.len() {
        let c = b[i];
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == b'\\' {
                escaped = true;
            } else if c == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if c == b'"' {
            in_string = true;
            out.push(c);
            i += 1;
            continue;
        }
        if c == b'/' && i + 1 < b.len() && b[i + 1] == b'/' {
            while i < b.len() && b[i] != b'\n' {
                out.push(b' ');
                i += 1;
            }
            continue;
        }
        if c == b'/' && i + 1 < b.len() && b[i + 1] == b'*' {
            i += 2;
            let mut closed = false;
            while i + 1 < b.len() {
                if b[i] == b'*' && b[i + 1] == b'/' {
                    i += 2;
                    closed = true;
                    break;
                }
                if b[i] == b'\n' {
                    out.push(b'\n');
                } else {
                    out.push(b' ');
                }
                i += 1;
            }
            if !closed {
                bail!("bitmemis blok yorumu");
            }
            continue;
        }
        out.push(c);
        i += 1;
    }
    if in_string {
        bail!("bitmemis metin");
    }
    let s = String::from_utf8(out).context("gecersiz UTF-8")?;
    // Remove trailing commas before } or ] outside strings.
    let b = s.as_bytes();
    let mut cleaned: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    while i < b.len() {
        let c = b[i];
        if in_string {
            cleaned.push(c);
            if escaped {
                escaped = false;
            } else if c == b'\\' {
                escaped = true;
            } else if c == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if c == b'"' {
            in_string = true;
            cleaned.push(c);
            i += 1;
            continue;
        }
        if c == b',' {
            let mut j = i + 1;
            while j < b.len() && b[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < b.len() && (b[j] == b'}' || b[j] == b']') {
                i += 1;
                continue;
            }
        }
        cleaned.push(c);
        i += 1;
    }
    String::from_utf8(cleaned).context("gecersiz UTF-8")
}

fn skip_ws_comments(b: &[u8], mut i: usize) -> usize {
    loop {
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i + 1 < b.len() && b[i] == b'/' && b[i + 1] == b'/' {
            i += 2;
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i + 1 < b.len() && b[i] == b'/' && b[i + 1] == b'*' {
            i += 2;
            while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                i += 1;
            }
            if i + 1 < b.len() {
                i += 2;
            } else {
                return b.len();
            }
            continue;
        }
        break;
    }
    i
}

fn skip_string(b: &[u8], i: usize) -> Result<usize> {
    if i >= b.len() || b[i] != b'"' {
        bail!("metin baslangici bekleniyordu");
    }
    let mut j = i + 1;
    let mut escaped = false;
    while j < b.len() {
        let c = b[j];
        if escaped {
            escaped = false;
        } else if c == b'\\' {
            escaped = true;
        } else if c == b'"' {
            return Ok(j + 1);
        }
        j += 1;
    }
    bail!("bitmemis metin")
}

fn parse_value_end(b: &[u8], i: usize) -> Result<usize> {
    if i >= b.len() {
        bail!("deger bekleniyordu");
    }
    match b[i] {
        b'"' => skip_string(b, i),
        b'{' | b'[' => {
            let open = b[i];
            let close = if open == b'{' { b'}' } else { b']' };
            let mut depth = 0usize;
            let mut j = i;
            while j < b.len() {
                match b[j] {
                    b'"' => {
                        j = skip_string(b, j)?;
                        continue;
                    }
                    b'/' if j + 1 < b.len() && b[j + 1] == b'/' => {
                        j += 2;
                        while j < b.len() && b[j] != b'\n' {
                            j += 1;
                        }
                        continue;
                    }
                    b'/' if j + 1 < b.len() && b[j + 1] == b'*' => {
                        j += 2;
                        while j + 1 < b.len() && !(b[j] == b'*' && b[j + 1] == b'/') {
                            j += 1;
                        }
                        j = (j + 2).min(b.len());
                        continue;
                    }
                    c if c == open => depth += 1,
                    c if c == close => {
                        depth -= 1;
                        if depth == 0 {
                            return Ok(j + 1);
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            bail!("kapanmamis deger")
        }
        _ => {
            let mut j = i;
            while j < b.len() {
                let c = b[j];
                if c.is_ascii_whitespace()
                    || matches!(c, b',' | b'}' | b']')
                    || (c == b'/' && j + 1 < b.len() && (b[j + 1] == b'/' || b[j + 1] == b'*'))
                {
                    break;
                }
                j += 1;
            }
            if j == i {
                bail!("deger bekleniyordu");
            }
            Ok(j)
        }
    }
}

fn object_members(text: &str, obj_start: usize) -> Result<Vec<Member>> {
    let b = text.as_bytes();
    if obj_start >= b.len() || b[obj_start] != b'{' {
        bail!("obje baslangici bekleniyordu");
    }
    let mut members = Vec::new();
    let mut i = skip_ws_comments(b, obj_start + 1);
    if i < b.len() && b[i] == b'}' {
        return Ok(members);
    }
    loop {
        i = skip_ws_comments(b, i);
        if i < b.len() && b[i] == b'}' {
            break;
        }
        let key_start = i;
        let key_end = skip_string(b, i)?;
        let key: String =
            serde_json::from_str(&text[key_start..key_end]).context("JSONC anahtari cozulemedi")?;
        i = skip_ws_comments(b, key_end);
        if i >= b.len() || b[i] != b':' {
            bail!("JSONC iki nokta bekleniyordu");
        }
        i = skip_ws_comments(b, i + 1);
        let value_start = i;
        let value_end = parse_value_end(b, value_start)?;
        members.push(Member {
            key,
            key_start,
            value_start,
            value_end,
        });
        i = skip_ws_comments(b, value_end);
        if i >= b.len() {
            bail!("kapanmamis obje");
        }
        match b[i] {
            b',' => {
                i += 1;
            }
            b'}' => break,
            _ => bail!("JSONC virgul veya kapanis bekleniyordu"),
        }
    }
    Ok(members)
}

fn find_root_object_start(text: &str) -> Result<usize> {
    let b = text.as_bytes();
    let i = skip_ws_comments(b, 0);
    if i >= b.len() || b[i] != b'{' {
        bail!("opencode.jsonc kok nesnesi obje olmali");
    }
    Ok(i)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_home(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = env::temp_dir().join(format!(
            "fastfind-install-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn cleanup(home: &Path) {
        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn creates_new_config_and_agents() {
        let home = temp_home("new");
        let report = install_into(&home, "/opt/fastfind").unwrap();
        assert!(report.config_changed);
        assert!(report.agents_changed);

        let config_path = home.join(".config/opencode/opencode.jsonc");
        let config = fs::read_to_string(&config_path).unwrap();
        let stripped = strip_jsonc(&config).unwrap();
        let val: Value = serde_json::from_str(&stripped).unwrap();
        let server = &val["mcp"]["servers"]["fastfind"];
        assert_eq!(server["type"], "local");
        assert_eq!(
            server["command"],
            serde_json::json!(["/opt/fastfind", "start-mcp-server", "--project-from-cwd"])
        );

        let agents = fs::read_to_string(home.join(".config/opencode/AGENTS.md")).unwrap();
        assert!(agents.contains(AGENTS_MARKER));
        assert!(agents.contains("alt ajanlar"));
        cleanup(&home);
    }

    #[test]
    fn preserves_existing_config_and_agents_and_is_idempotent() {
        let home = temp_home("preserve");
        let dir = home.join(".config/opencode");
        fs::create_dir_all(&dir).unwrap();
        let original_config = r#"{
  // kullanici yorumu
  "$schema": "https://opencode.ai/config.json",
  "model": "foo/bar",
  "mcp": {
    "servers": {
      "browse": { "type": "local", "command": ["browse", "mcp"] } // satir sonu yorum
    }
  },
  "other": [1, 2, 3,],
}
"#;
        let original_agents = "# Genel kurallar\n\n- Bir kural\n";
        fs::write(dir.join("opencode.jsonc"), original_config).unwrap();
        fs::write(dir.join("AGENTS.md"), original_agents).unwrap();

        let report = install_into(&home, "/opt/fastfind").unwrap();
        assert!(report.config_changed);
        assert!(report.agents_changed);

        let config = fs::read_to_string(dir.join("opencode.jsonc")).unwrap();
        assert!(config.contains("// kullanici yorumu"));
        assert!(config.contains("// satir sonu yorum"));
        assert!(config.contains("\"browse\""));
        assert!(config.contains("\"model\": \"foo/bar\""));
        let val: Value = serde_json::from_str(&strip_jsonc(&config).unwrap()).unwrap();
        assert_eq!(val["model"], "foo/bar");
        assert_eq!(val["mcp"]["servers"]["browse"]["command"][0], "browse");
        assert_eq!(val["mcp"]["servers"]["fastfind"]["type"], "local");
        assert_eq!(
            val["mcp"]["servers"]["fastfind"]["command"],
            serde_json::json!(["/opt/fastfind", "start-mcp-server", "--project-from-cwd"])
        );

        let agents = fs::read_to_string(dir.join("AGENTS.md")).unwrap();
        assert!(agents.starts_with(original_agents.trim_end()));
        assert_eq!(agents.matches(AGENTS_MARKER).count(), 1);

        let report2 = install_into(&home, "/opt/fastfind").unwrap();
        assert!(!report2.config_changed);
        assert!(!report2.agents_changed);
        assert_eq!(
            fs::read_to_string(dir.join("opencode.jsonc")).unwrap(),
            config
        );
        assert_eq!(fs::read_to_string(dir.join("AGENTS.md")).unwrap(), agents);
        cleanup(&home);
    }

    #[test]
    fn keeps_existing_fastfind_entry_untouched() {
        let home = temp_home("existing");
        let dir = home.join(".config/opencode");
        fs::create_dir_all(&dir).unwrap();
        let original_config = r#"{
  "mcp": {
    "servers": {
      "fastfind": {
        "type": "local",
        "command": ["/custom/fastfind", "start-mcp-server", "--project", "/x"],
        "environment": { "FASTFIND_RUST_BIN": "/custom/ra" }
      }
    }
  }
}
"#;
        fs::write(dir.join("opencode.jsonc"), original_config).unwrap();
        install_into(&home, "/opt/fastfind").unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("opencode.jsonc")).unwrap(),
            original_config
        );
        cleanup(&home);
    }

    #[test]
    fn adds_mcp_when_missing_and_supports_mcp_servers_format() {
        let home = temp_home("add");
        let dir = home.join(".config/opencode");
        fs::create_dir_all(&dir).unwrap();
        let original_config = "{\n  \"model\": \"x\"\n}\n";
        fs::write(dir.join("opencode.jsonc"), original_config).unwrap();
        let report = install_into(&home, "/opt/fastfind").unwrap();
        assert!(report.config_changed);
        let config = fs::read_to_string(dir.join("opencode.jsonc")).unwrap();
        let val: Value = serde_json::from_str(&strip_jsonc(&config).unwrap()).unwrap();
        assert_eq!(val["model"], "x");
        assert_eq!(val["mcp"]["servers"]["fastfind"]["type"], "local");

        let home2 = temp_home("mcpservers");
        let dir2 = home2.join(".config/opencode");
        fs::create_dir_all(&dir2).unwrap();
        let legacy = "{\n  \"mcpServers\": {\n    \"other\": { \"command\": \"x\" }\n  }\n}\n";
        fs::write(dir2.join("opencode.jsonc"), legacy).unwrap();
        install_into(&home2, "/opt/fastfind").unwrap();
        let config2 = fs::read_to_string(dir2.join("opencode.jsonc")).unwrap();
        let val2: Value = serde_json::from_str(&strip_jsonc(&config2).unwrap()).unwrap();
        assert_eq!(val2["mcpServers"]["other"]["command"], "x");
        assert_eq!(val2["mcpServers"]["fastfind"]["type"], "local");
        cleanup(&home);
        cleanup(&home2);
    }

    #[test]
    fn invalid_config_is_not_modified() {
        let home = temp_home("invalid");
        let dir = home.join(".config/opencode");
        fs::create_dir_all(&dir).unwrap();
        let broken = "{ bu gecerli jsonc degil";
        fs::write(dir.join("opencode.jsonc"), broken).unwrap();
        fs::write(dir.join("AGENTS.md"), "mevcut\n").unwrap();
        assert!(install_into(&home, "/opt/fastfind").is_err());
        assert_eq!(
            fs::read_to_string(dir.join("opencode.jsonc")).unwrap(),
            broken
        );
        assert_eq!(
            fs::read_to_string(dir.join("AGENTS.md")).unwrap(),
            "mevcut\n"
        );

        // Non-object mcp must also fail without touching files.
        let broken2 = "{ \"mcp\": \"oops\" }\n";
        fs::write(dir.join("opencode.jsonc"), broken2).unwrap();
        assert!(install_into(&home, "/opt/fastfind").is_err());
        assert_eq!(
            fs::read_to_string(dir.join("opencode.jsonc")).unwrap(),
            broken2
        );
        cleanup(&home);
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_preserves_restrictive_permissions_and_leaves_no_temp() {
        use std::os::unix::fs::PermissionsExt;

        let home = temp_home("perms");
        let path = home.join("opencode.jsonc");
        fs::write(&path, "old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        write_atomic(&path, "secret-new").unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "secret-new");

        let fresh = home.join("fresh.jsonc");
        write_atomic(&fresh, "secret-fresh").unwrap();
        assert_eq!(
            fs::metadata(&fresh).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(fs::read_to_string(&fresh).unwrap(), "secret-fresh");

        let leftovers: Vec<_> = fs::read_dir(&home)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(leftovers.len(), 2);
        cleanup(&home);
    }
}

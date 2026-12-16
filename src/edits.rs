use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

use crate::fsutil;
use crate::symbols::LspRange;

/// Byte offset of the start of each line in text. Always contains at least [0].
pub fn line_starts(text: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (i, b) in text.bytes().enumerate() {
        if b == b'\n' {
            starts.push(i + 1);
        }
    }
    starts
}

/// Convert an LSP (line, UTF-16 character) position to a byte offset using precomputed starts.
/// Out-of-range values are clamped, matching position_to_byte.
pub fn position_to_byte_with_starts(
    text: &str,
    starts: &[usize],
    line: u32,
    character: u32,
) -> usize {
    let line_idx = line as usize;
    let Some(&start) = starts.get(line_idx) else {
        return text.len();
    };
    let end = starts
        .get(line_idx + 1)
        .map(|&n| n.saturating_sub(1))
        .unwrap_or(text.len());
    let seg = &text[start..end];
    let mut units: u32 = 0;
    let mut off = 0usize;
    for ch in seg.chars() {
        if units >= character {
            return start + off;
        }
        units += ch.len_utf16() as u32;
        off += ch.len_utf8();
    }
    start + off
}

/// Convert an LSP (line, UTF-16 character) position to a byte offset. Out-of-range values are clamped.
/// Scans only up to the target line instead of indexing the whole text on every call.
pub fn position_to_byte(text: &str, line: u32, character: u32) -> usize {
    let target = line as usize;
    let mut line_idx = 0usize;
    let mut start = 0usize;
    if target > 0 {
        let mut found = false;
        for (i, b) in text.bytes().enumerate() {
            if b == b'\n' {
                line_idx += 1;
                if line_idx == target {
                    start = i + 1;
                    found = true;
                    break;
                }
            }
        }
        if !found {
            return text.len();
        }
    }
    let end = text[start..]
        .find('\n')
        .map(|p| start + p)
        .unwrap_or(text.len());
    let seg = &text[start..end];
    let mut units: u32 = 0;
    let mut off = 0usize;
    for ch in seg.chars() {
        if units >= character {
            return start + off;
        }
        units += ch.len_utf16() as u32;
        off += ch.len_utf8();
    }
    start + off
}

/// Convert a byte offset to an LSP (line, UTF-16 character) position using precomputed starts.
pub fn byte_to_position_with_starts(text: &str, starts: &[usize], byte: usize) -> (u32, u32) {
    let b = byte.min(text.len());
    let line_idx = starts.partition_point(|&s| s <= b).saturating_sub(1);
    let line_start = starts[line_idx];
    let col: u32 = text[line_start..b]
        .chars()
        .map(|c| c.len_utf16() as u32)
        .sum();
    (line_idx as u32, col)
}

/// Convert a byte offset to an LSP (line, UTF-16 character) position.
/// Scans only up to byte instead of indexing the whole text on every call.
pub fn byte_to_position(text: &str, byte: usize) -> (u32, u32) {
    let b = byte.min(text.len());
    let mut line_idx = 0u32;
    let mut line_start = 0usize;
    for (i, byte_ch) in text.as_bytes()[..b].iter().enumerate() {
        if *byte_ch == b'\n' {
            line_idx += 1;
            line_start = i + 1;
        }
    }
    let col: u32 = text[line_start..b]
        .chars()
        .map(|c| c.len_utf16() as u32)
        .sum();
    (line_idx, col)
}

/// Line starts up to (and including) one past max_line, stopping early.
fn line_starts_up_to(text: &str, max_line: usize) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (i, b) in text.bytes().enumerate() {
        if starts.len() > max_line + 1 {
            break;
        }
        if b == b'\n' {
            starts.push(i + 1);
        }
    }
    starts
}

/// Convert an LSP range to byte offsets using precomputed starts (one indexing pass for many ranges).
pub fn range_to_bytes_with_starts(
    text: &str,
    starts: &[usize],
    range: &LspRange,
) -> (usize, usize) {
    let s = position_to_byte_with_starts(text, starts, range.start_line, range.start_char);
    let e = position_to_byte_with_starts(text, starts, range.end_line, range.end_char);
    if e >= s { (s, e) } else { (s, s) }
}

pub fn range_to_bytes(text: &str, range: &LspRange) -> (usize, usize) {
    let max_line = range.start_line.max(range.end_line) as usize;
    let starts = line_starts_up_to(text, max_line);
    range_to_bytes_with_starts(text, &starts, range)
}

/// Apply (start, end, replacement) byte edits after validating bounds,
/// character boundaries, ordering and non-overlap. Edits may be supplied in
/// any order; they are sorted ascending before applying.
pub fn try_apply_byte_edits(text: &str, edits: &[(usize, usize, String)]) -> Result<String> {
    let mut sorted: Vec<&(usize, usize, String)> = edits.iter().collect();
    sorted.sort_by_key(|a| (a.0, a.1));
    let mut prev_end: Option<usize> = None;
    for (start, end, _) in &sorted {
        let (s, e) = (*start, *end);
        if s > e {
            bail!("Invalid edit range: start {s} is after end {e}");
        }
        if e > text.len() {
            bail!(
                "Edit range {s}..{e} is out of bounds for text of length {}",
                text.len()
            );
        }
        if !text.is_char_boundary(s) || !text.is_char_boundary(e) {
            bail!("Edit range {s}..{e} does not align with UTF-8 character boundaries");
        }
        if let Some(pe) = prev_end
            && s < pe
        {
            bail!("Overlapping edits in range {s}..{e}");
        }
        prev_end = Some(e);
    }
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    for (start, end, replacement) in sorted {
        out.push_str(&text[cursor..*start]);
        out.push_str(replacement);
        cursor = *end;
    }
    out.push_str(&text[cursor..]);
    Ok(out)
}

/// Apply non-overlapping (start, end, replacement) edits to text.
/// On invalid input returns the original text unchanged; prefer
/// try_apply_byte_edits when errors need to be reported.
pub fn apply_byte_edits(text: &str, edits: &[(usize, usize, String)]) -> String {
    try_apply_byte_edits(text, edits).unwrap_or_else(|_| text.to_string())
}

/// Display lines without trailing newline and without trailing CR (0-based indexing via Vec).
pub fn split_display_lines(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = text
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l).to_string())
        .collect();
    if text.ends_with('\n') {
        lines.pop();
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

pub fn expand_dollar_bang_repl(repl: &str, caps: &regex::Captures) -> Result<String> {
    let mut out = String::with_capacity(repl.len());
    let bytes = repl.as_bytes();
    let mut i = 0usize;
    while i < repl.len() {
        if bytes[i] == b'$' && i + 1 < repl.len() && bytes[i + 1] == b'!' {
            let mut j = i + 2;
            while j < repl.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 2 {
                let digits = &repl[i + 2..j];
                let idx: usize = digits
                    .parse()
                    .map_err(|_| anyhow!("Invalid replacement backreference $!{digits}"))?;
                let Some(m) = caps.get(idx) else {
                    bail!(
                        "Invalid replacement backreference $!{idx}: capture group does not exist"
                    );
                };
                out.push_str(m.as_str());
                i = j;
                continue;
            }
        }
        let ch = repl[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    Ok(out)
}

/// Serena-style single-text replacement. mode: "literal" or "regex" (Python re DOTALL|MULTILINE, backrefs $!1).
pub fn replace_text(
    text: &str,
    needle: &str,
    repl: &str,
    mode: &str,
    allow_multiple_occurrences: bool,
) -> Result<String> {
    if needle.is_empty() {
        bail!("Needle must not be empty");
    }
    match mode {
        "literal" => {
            let count = text.matches(needle).count();
            if count == 0 {
                bail!("No occurrence of the needle found in the file.");
            }
            if count > 1 && !allow_multiple_occurrences {
                bail!(
                    "Multiple occurrences ({count}) of the needle found. Please specify a more specific needle or set allow_multiple_occurrences=True."
                );
            }
            Ok(text.replace(needle, repl))
        }
        "regex" => {
            let pattern = format!("(?s)(?m){needle}");
            let re = Regex::new(&pattern).with_context(|| format!("Invalid regex: {needle}"))?;
            let caps: Vec<regex::Captures> = re.captures_iter(text).collect();
            if caps.is_empty() {
                bail!("No match found for regex: {needle}");
            }
            if caps.len() > 1 && !allow_multiple_occurrences {
                bail!(
                    "Multiple occurrences ({}) of the regex found. Please specify a more specific needle or set allow_multiple_occurrences=True.",
                    caps.len()
                );
            }
            let mut out = String::with_capacity(text.len());
            let mut last = 0usize;
            for c in &caps {
                let m = c.get(0).unwrap();
                out.push_str(&text[last..m.start()]);
                out.push_str(&expand_dollar_bang_repl(repl, c)?);
                last = m.end();
            }
            out.push_str(&text[last..]);
            Ok(out)
        }
        other => bail!("Invalid mode '{other}': expected 'literal' or 'regex'"),
    }
}

/// Decode a file URI (percent-encoded) into a local path.
pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let path_part = if let Some(after) = rest.strip_prefix("localhost/") {
        format!("/{after}")
    } else if rest.starts_with('/') {
        rest.to_string()
    } else {
        // file://host/path
        {
            let idx = rest.find('/')?;
            rest[idx..].to_string()
        }
    };
    let bytes = path_part.as_bytes();
    let mut decoded: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(v) = u8::from_str_radix(hex, 16)
        {
            decoded.push(v);
            i += 3;
            continue;
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(decoded).ok().map(PathBuf::from)
}

/// Resolve a workspace-edit URI to a path inside root, rejecting escapes and
/// symlinks that lead outside the root. When must_exist is true the target must
/// already exist (used for rename sources and text edit targets).
fn edit_uri_within_root(root: &Path, uri: &str, must_exist: bool) -> Result<PathBuf> {
    let Some(path) = uri_to_path(uri) else {
        bail!("Unsupported URI in workspace edit: {uri}");
    };
    let canon_root = fs::canonicalize(root)
        .with_context(|| format!("Failed to resolve project root: {}", root.display()))?;
    let abs = if path.is_absolute() {
        path
    } else {
        root.join(path)
    };
    let rel = if let Ok(r) = abs.strip_prefix(&canon_root) {
        r.to_path_buf()
    } else if let Ok(r) = abs.strip_prefix(root) {
        r.to_path_buf()
    } else {
        bail!(
            "Workspace edit targets a path outside the project root: {}",
            abs.display()
        );
    };
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    let resolved = fsutil::resolve_within_root(&canon_root, &rel_str).with_context(|| {
        format!(
            "Workspace edit targets a path outside the project root or an unresolvable path: {}",
            abs.display()
        )
    })?;
    if must_exist && !resolved.exists() {
        bail!(
            "Workspace edit source path does not exist: {}",
            abs.display()
        );
    }
    Ok(resolved)
}

/// Apply the edits of one text document change entry immediately.
fn apply_text_edits_to_uri(
    root: &Path,
    uri: &str,
    edits_value: &Value,
    applied: &mut usize,
) -> Result<()> {
    let Some(arr) = edits_value.as_array() else {
        return Ok(());
    };
    if arr.is_empty() {
        return Ok(());
    }
    let path = edit_uri_within_root(root, uri, true)?;
    let text =
        fs::read_to_string(&path).with_context(|| format!("Failed to read {}", path.display()))?;
    let starts = line_starts(&text);
    let mut byte_edits: Vec<(usize, usize, String)> = Vec::new();
    for e in arr {
        let Some(range) = e.get("range") else {
            continue;
        };
        let start = range.get("start").cloned().unwrap_or(Value::Null);
        let end = range.get("end").cloned().unwrap_or(Value::Null);
        let lsp_range = LspRange {
            start_line: start.get("line").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
            start_char: start.get("character").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
            end_line: end.get("line").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
            end_char: end.get("character").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
        };
        let (start_byte, end_byte) = range_to_bytes_with_starts(&text, &starts, &lsp_range);
        let new_text = e
            .get("newText")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        byte_edits.push((start_byte, end_byte, new_text));
    }
    if byte_edits.is_empty() {
        return Ok(());
    }
    let new_contents = try_apply_byte_edits(&text, &byte_edits)
        .with_context(|| format!("Invalid workspace edit for {}", path.display()))?;
    fs::write(&path, new_contents)
        .with_context(|| format!("Failed to write {}", path.display()))?;
    *applied += byte_edits.len();
    Ok(())
}

/// Apply an LSP WorkspaceEdit to files under root in the given operation order.
/// Returns the number of text edits and successful file operations applied.
pub fn apply_workspace_edit(root: &Path, edit: &Value) -> Result<usize> {
    enum Op {
        Edit {
            uri: String,
            edits: Value,
        },
        Rename {
            old_uri: String,
            new_uri: String,
            overwrite: bool,
            ignore_if_exists: bool,
        },
    }

    let mut ops: Vec<Op> = Vec::new();
    if let Some(changes) = edit.get("changes").and_then(|v| v.as_object()) {
        for (uri, edits_value) in changes {
            ops.push(Op::Edit {
                uri: uri.clone(),
                edits: edits_value.clone(),
            });
        }
    }
    if let Some(doc_changes) = edit.get("documentChanges").and_then(|v| v.as_array()) {
        for item in doc_changes {
            if let Some(kind) = item.get("kind").and_then(|v| v.as_str()) {
                match kind {
                    "rename" => {
                        let old_uri = item
                            .get("oldUri")
                            .and_then(|v| v.as_str())
                            .ok_or_else(|| {
                                anyhow!("Workspace edit rename operation is missing oldUri")
                            })?
                            .to_string();
                        let new_uri = item
                            .get("newUri")
                            .and_then(|v| v.as_str())
                            .ok_or_else(|| {
                                anyhow!("Workspace edit rename operation is missing newUri")
                            })?
                            .to_string();
                        let options = item.get("options");
                        let overwrite = options
                            .and_then(|o| o.get("overwrite"))
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        let ignore_if_exists = options
                            .and_then(|o| o.get("ignoreIfExists"))
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        ops.push(Op::Rename {
                            old_uri,
                            new_uri,
                            overwrite,
                            ignore_if_exists,
                        });
                    }
                    other => bail!("Unsupported workspace edit document change kind: '{other}'"),
                }
                continue;
            }
            if let Some(uri) = item
                .get("textDocument")
                .and_then(|td| td.get("uri"))
                .and_then(|u| u.as_str())
            {
                let Some(edits_value) = item.get("edits") else {
                    bail!("Workspace edit document change is missing edits");
                };
                ops.push(Op::Edit {
                    uri: uri.to_string(),
                    edits: edits_value.clone(),
                });
            } else {
                bail!("Unsupported workspace edit document change entry");
            }
        }
    }
    if ops.is_empty() {
        return Ok(0);
    }
    let mut applied = 0usize;
    for op in ops {
        match op {
            Op::Edit { uri, edits } => {
                apply_text_edits_to_uri(root, &uri, &edits, &mut applied)?;
            }
            Op::Rename {
                old_uri,
                new_uri,
                overwrite,
                ignore_if_exists,
            } => {
                let old_path = edit_uri_within_root(root, &old_uri, true)?;
                let new_path = edit_uri_within_root(root, &new_uri, false)?;
                if let Ok(md) = fs::symlink_metadata(&new_path) {
                    if ignore_if_exists {
                        continue;
                    }
                    if !overwrite {
                        bail!(
                            "Workspace edit rename target already exists: {}",
                            new_path.display()
                        );
                    }
                    if md.is_dir() {
                        bail!(
                            "Workspace edit rename target is a directory: {}",
                            new_path.display()
                        );
                    }
                    fs::remove_file(&new_path).with_context(|| {
                        format!("Failed to replace rename target {}", new_path.display())
                    })?;
                }
                if let Some(parent) = new_path.parent() {
                    fs::create_dir_all(parent).with_context(|| {
                        format!("Failed to create directory for {}", new_path.display())
                    })?;
                }
                fs::rename(&old_path, &new_path).with_context(|| {
                    format!(
                        "Failed to rename {} to {}",
                        old_path.display(),
                        new_path.display()
                    )
                })?;
                applied += 1;
            }
        }
    }
    Ok(applied)
}

/// Resolve a path relative to root, ensuring it stays inside root (canonicalized, no symlink/.. escape).
pub fn ensure_inside_root(root: &Path, path: &Path) -> Result<()> {
    let r = fs::canonicalize(root)
        .with_context(|| format!("Failed to resolve project root: {}", root.display()))?;
    let p = fs::canonicalize(path)
        .with_context(|| format!("Failed to resolve path: {}", path.display()))?;
    if p.starts_with(&r) {
        Ok(())
    } else {
        Err(anyhow!("Path is outside the project root"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn position_conversion_handles_utf16() {
        let text = "a😀b\nxyz";
        // 'a' = 1 unit, emoji = 2 units (4 bytes)
        assert_eq!(position_to_byte(text, 0, 0), 0);
        assert_eq!(position_to_byte(text, 0, 1), 1);
        assert_eq!(position_to_byte(text, 0, 3), 5);
        assert_eq!(position_to_byte(text, 0, 4), 6);
        assert_eq!(position_to_byte(text, 1, 1), 8);
        assert_eq!(position_to_byte(text, 99, 0), text.len());
    }

    #[test]
    fn range_to_bytes_unicode_reversed_and_clamped() {
        let text = "a\u{1f600}b\nxyz\n\u{1f600}q";
        let range = LspRange {
            start_line: 0,
            start_char: 1,
            end_line: 1,
            end_char: 1,
        };
        // start: after 'a' (1 unit) -> byte 1; end line1 char1 -> byte of 'y'+1
        assert_eq!(range_to_bytes(text, &range), (1, 8));
        // reversed range collapses to start
        let rev = LspRange {
            start_line: 1,
            start_char: 2,
            end_line: 0,
            end_char: 0,
        };
        let (s, e) = range_to_bytes(text, &rev);
        assert_eq!(s, e);
        assert_eq!(s, position_to_byte(text, 1, 2));
        // out-of-range lines clamp to text end
        let far = LspRange {
            start_line: 99,
            start_char: 0,
            end_line: 100,
            end_char: 5,
        };
        assert_eq!(range_to_bytes(text, &far), (text.len(), text.len()));
        // with_starts agrees with range_to_bytes on every line pair sample
        let starts = line_starts(text);
        for sl in 0..3u32 {
            for el in 0..3u32 {
                let rr = LspRange {
                    start_line: sl,
                    start_char: 1,
                    end_line: el,
                    end_char: 2,
                };
                assert_eq!(
                    range_to_bytes_with_starts(text, &starts, &rr),
                    range_to_bytes(text, &rr),
                    "sl={sl} el={el}"
                );
                assert_eq!(
                    byte_to_position_with_starts(text, &starts, position_to_byte(text, sl, 1)),
                    byte_to_position(text, position_to_byte(text, sl, 1))
                );
            }
        }
        // byte_to_position round-trip on a mid-line offset
        assert_eq!(byte_to_position(text, 8), (1, 1));
        assert_eq!(byte_to_position(text, 0), (0, 0));
        assert_eq!(
            byte_to_position(text, usize::MAX),
            byte_to_position(text, text.len())
        );
    }

    #[test]
    fn literal_and_regex_replacement() {
        let text = "foo bar foo";
        let err = replace_text(text, "foo", "baz", "literal", false).unwrap_err();
        assert!(err.to_string().contains("Multiple occurrences"));
        assert_eq!(
            replace_text(text, "foo", "baz", "literal", true).unwrap(),
            "baz bar baz"
        );
        let text2 = "fn add(a: i32) {\n    a + 1\n}\n";
        let out = replace_text(
            text2,
            r"fn add\((.*?)\) \{.*?\}",
            "fn add($!1) {\n    a + 2\n}",
            "regex",
            false,
        )
        .unwrap();
        assert!(out.contains("a + 2"));
        assert!(out.contains("fn add(a: i32)"));
    }

    #[test]
    fn unknown_regex_group_reference_errors() {
        let err = replace_text(
            "fn f(a: i32) {}",
            r"fn f\((.*?)\)",
            "fn f($!2)",
            "regex",
            false,
        )
        .unwrap_err();
        assert!(err.to_string().contains("$!2"), "{err:#}");
    }

    #[test]
    fn uri_decoding() {
        assert_eq!(
            uri_to_path("file:///tmp/a%20b/c.rs"),
            Some(PathBuf::from("/tmp/a b/c.rs"))
        );
    }

    #[test]
    fn try_apply_byte_edits_validates_ranges() {
        let text = "a😀b";
        // Sırasız ama geçerli düzenlemeler sıralanıp uygulanır.
        let edits = vec![(5, 6, "B".to_string()), (0, 1, "A".to_string())];
        assert_eq!(try_apply_byte_edits(text, &edits).unwrap(), "A😀B");
        assert_eq!(apply_byte_edits(text, &edits), "A😀B");

        // Çakışan aralıklar reddedilir.
        let overlap = vec![(0, 2, "X".to_string()), (1, 3, "Y".to_string())];
        assert!(try_apply_byte_edits(text, &overlap).is_err());
        // Sınır dışı ve karakter ortası reddedilir (panic yok).
        assert!(try_apply_byte_edits(text, &[(0, 99, "X".to_string())]).is_err());
        assert!(try_apply_byte_edits(text, &[(2, 3, "X".to_string())]).is_err());
        assert!(try_apply_byte_edits(text, &[(4, 2, "X".to_string())]).is_err());
        // Geçersiz girdide eski yardımcı metin değiştirmez.
        assert_eq!(apply_byte_edits(text, &overlap), text);
    }

    fn test_temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("serena-edits-{tag}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn workspace_edit_rejects_escape_and_applies_inside_root() {
        let base = test_temp_dir("ws");
        let root = base.join("root");
        let outside = base.join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let inside_file = root.join("a.txt");
        fs::write(&inside_file, "hello world").unwrap();
        let outside_file = outside.join("secret.txt");
        fs::write(&outside_file, "secret").unwrap();

        let edit_for = |uri: String| {
            serde_json::json!({
                "changes": {
                    uri: [{
                        "range": {
                            "start": {"line": 0, "character": 0},
                            "end": {"line": 0, "character": 5}
                        },
                        "newText": "hacked"
                    }]
                }
            })
        };

        // ".." ile kök dışına çıkan düzenleme reddedilir.
        let dotdot_uri = format!("file://{}/../outside/secret.txt", root.display());
        assert!(apply_workspace_edit(&root, &edit_for(dotdot_uri)).is_err());
        assert_eq!(fs::read_to_string(&outside_file).unwrap(), "secret");

        // Kök içindeki geçerli düzenleme uygulanır.
        let ok_uri = format!("file://{}", inside_file.display());
        assert_eq!(apply_workspace_edit(&root, &edit_for(ok_uri)).unwrap(), 1);
        assert_eq!(fs::read_to_string(&inside_file).unwrap(), "hacked world");

        #[cfg(unix)]
        {
            let link = root.join("link.txt");
            std::os::unix::fs::symlink(&outside_file, &link).unwrap();
            let link_uri = format!("file://{}", link.display());
            assert!(apply_workspace_edit(&root, &edit_for(link_uri)).is_err());
            assert_eq!(fs::read_to_string(&outside_file).unwrap(), "secret");
        }
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn workspace_edit_renames_files_and_rejects_escapes_and_unsupported_kinds() {
        let root = test_temp_dir("ws-rename");
        let old = root.join("src/old.txt");
        fs::create_dir_all(old.parent().unwrap()).unwrap();
        fs::write(&old, "content").unwrap();
        let new_path = root.join("moved/dir/new.txt");
        let rename_edit = serde_json::json!({
            "documentChanges": [{
                "kind": "rename",
                "oldUri": format!("file://{}", old.display()),
                "newUri": format!("file://{}", new_path.display())
            }]
        });
        assert_eq!(apply_workspace_edit(&root, &rename_edit).unwrap(), 1);
        assert!(!old.exists());
        assert_eq!(fs::read_to_string(&new_path).unwrap(), "content");

        // Kök dışına taşıma reddedilir, kaynak yerinde kalır.
        let src2 = root.join("src/second.txt");
        fs::write(&src2, "keep").unwrap();
        let escape_edit = serde_json::json!({
            "documentChanges": [{
                "kind": "rename",
                "oldUri": format!("file://{}", src2.display()),
                "newUri": format!("file://{}/../escaped.txt", root.display())
            }]
        });
        assert!(apply_workspace_edit(&root, &escape_edit).is_err());
        assert_eq!(fs::read_to_string(&src2).unwrap(), "keep");

        // Desteklenmeyen kind net hata verir.
        let delete_edit = serde_json::json!({
            "documentChanges": [{
                "kind": "delete",
                "uri": format!("file://{}", src2.display())
            }]
        });
        let err = apply_workspace_edit(&root, &delete_edit).unwrap_err();
        assert!(err.to_string().contains("Unsupported"), "{err:#}");
        assert!(src2.exists());

        #[cfg(unix)]
        {
            let outside = test_temp_dir("ws-rename-outside");
            let link = root.join("outlink");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            let symlink_edit = serde_json::json!({
                "documentChanges": [{
                    "kind": "rename",
                    "oldUri": format!("file://{}", src2.display()),
                    "newUri": format!("file://{}/x.txt", link.display())
                }]
            });
            assert!(apply_workspace_edit(&root, &symlink_edit).is_err());
            assert!(src2.exists());
            fs::remove_dir_all(&outside).unwrap();
        }
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn workspace_edit_applies_document_changes_in_order() {
        let root = test_temp_dir("ws-order");
        let old = root.join("src/old.txt");
        fs::create_dir_all(old.parent().unwrap()).unwrap();
        fs::write(&old, "hello").unwrap();
        let new_path = root.join("dst/new.txt");
        let edit = serde_json::json!({
            "documentChanges": [
                {
                    "kind": "rename",
                    "oldUri": format!("file://{}", old.display()),
                    "newUri": format!("file://{}", new_path.display())
                },
                {
                    "textDocument": {"uri": format!("file://{}", new_path.display()), "version": 2},
                    "edits": [{
                        "range": {
                            "start": {"line": 0, "character": 0},
                            "end": {"line": 0, "character": 5}
                        },
                        "newText": "world"
                    }]
                }
            ]
        });
        assert_eq!(apply_workspace_edit(&root, &edit).unwrap(), 2);
        assert!(!old.exists());
        assert_eq!(fs::read_to_string(&new_path).unwrap(), "world");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn workspace_edit_rename_respects_overwrite_and_ignore_options() {
        let root = test_temp_dir("ws-options");
        fs::create_dir_all(root.join("src")).unwrap();
        let a = root.join("src/a.txt");
        let b = root.join("src/b.txt");
        fs::write(&a, "A").unwrap();
        fs::write(&b, "B").unwrap();
        let rename = |options: Option<Value>| {
            let mut item = serde_json::json!({
                "kind": "rename",
                "oldUri": format!("file://{}", a.display()),
                "newUri": format!("file://{}", b.display())
            });
            if let Some(opts) = options {
                item["options"] = opts;
            }
            serde_json::json!({"documentChanges": [item]})
        };
        // Varsayılan: hedef varsa reddet, hiçbir şeyi değiştirme.
        let err = apply_workspace_edit(&root, &rename(None)).unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err:#}");
        assert_eq!(fs::read_to_string(&a).unwrap(), "A");
        assert_eq!(fs::read_to_string(&b).unwrap(), "B");
        // ignoreIfExists: sessizce atla.
        assert_eq!(
            apply_workspace_edit(
                &root,
                &rename(Some(serde_json::json!({"ignoreIfExists": true})))
            )
            .unwrap(),
            0
        );
        assert!(a.exists());
        assert_eq!(fs::read_to_string(&b).unwrap(), "B");
        // overwrite: hedefi değiştir.
        assert_eq!(
            apply_workspace_edit(&root, &rename(Some(serde_json::json!({"overwrite": true}))))
                .unwrap(),
            1
        );
        assert!(!a.exists());
        assert_eq!(fs::read_to_string(&b).unwrap(), "A");
        fs::remove_dir_all(&root).unwrap();
    }
}

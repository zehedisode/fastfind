use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::edits::{range_to_bytes, range_to_bytes_with_starts};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LspRange {
    pub start_line: u32,
    pub start_char: u32,
    pub end_line: u32,
    pub end_char: u32,
}

#[derive(Debug, Clone)]
pub struct SymbolNode {
    pub name: String,
    pub kind: u32,
    pub range: LspRange,
    pub selection: LspRange,
    pub children: Vec<SymbolNode>,
    pub detail: Option<String>,
}

fn parse_pos(v: &Value) -> (u32, u32) {
    (
        v.get("line").and_then(|x| x.as_u64()).unwrap_or(0) as u32,
        v.get("character").and_then(|x| x.as_u64()).unwrap_or(0) as u32,
    )
}

fn parse_range(v: &Value) -> LspRange {
    let (sl, sc) = v.get("start").map(parse_pos).unwrap_or((0, 0));
    let (el, ec) = v.get("end").map(parse_pos).unwrap_or((sl, sc));
    LspRange {
        start_line: sl,
        start_char: sc,
        end_line: el,
        end_char: ec,
    }
}

impl SymbolNode {
    pub fn from_value(v: &Value) -> Option<Self> {
        let name = v.get("name")?.as_str()?.to_string();
        let kind = v.get("kind").and_then(|k| k.as_u64()).unwrap_or(0) as u32;
        let (range, selection) = if let Some(r) = v.get("range") {
            let range = parse_range(r);
            let selection = v.get("selectionRange").map(parse_range).unwrap_or(range);
            (range, selection)
        } else {
            let loc = v.get("location")?;
            let r = loc.get("range").map(parse_range).unwrap_or_default();
            (r, r)
        };
        let children = v
            .get("children")
            .and_then(|c| c.as_array())
            .map(|arr| arr.iter().filter_map(SymbolNode::from_value).collect())
            .unwrap_or_default();
        let detail = v
            .get("detail")
            .and_then(|d| d.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
        Some(SymbolNode {
            name,
            kind,
            range,
            selection,
            children,
            detail,
        })
    }
}

pub fn parse_document_symbols(value: &Value) -> Vec<SymbolNode> {
    let Some(arr) = value.as_array() else {
        return Vec::new();
    };
    arr.iter().filter_map(SymbolNode::from_value).collect()
}

pub fn symbol_kind_name(kind: u32) -> &'static str {
    match kind {
        1 => "File",
        2 => "Module",
        3 => "Namespace",
        4 => "Package",
        5 => "Class",
        6 => "Method",
        7 => "Property",
        8 => "Field",
        9 => "Constructor",
        10 => "Enum",
        11 => "Interface",
        12 => "Function",
        13 => "Variable",
        14 => "Constant",
        15 => "String",
        16 => "Number",
        17 => "Boolean",
        18 => "Array",
        19 => "Object",
        20 => "Key",
        21 => "Null",
        22 => "EnumMember",
        23 => "Struct",
        24 => "Event",
        25 => "Operator",
        26 => "TypeParameter",
        _ => "Unknown",
    }
}

pub fn is_container(kind: u32) -> bool {
    matches!(kind, 1 | 2 | 3 | 4 | 5 | 6 | 9 | 10 | 11 | 12 | 19 | 23)
}

pub fn is_low_level(kind: u32) -> bool {
    !is_container(kind)
}

#[derive(Debug, Clone)]
pub struct FoundSymbol<'a> {
    pub node: &'a SymbolNode,
    pub name_path: String,
    pub components: Vec<(&'a str, Option<usize>)>,
}

struct PatternComponent {
    name: String,
    overload_idx: Option<usize>,
}

fn parse_pattern_component(s: &str) -> PatternComponent {
    if s.ends_with(']')
        && let Some(open) = s.rfind('[')
    {
        let idx_part = &s[open + 1..s.len() - 1];
        if !idx_part.is_empty()
            && idx_part.chars().all(|c| c.is_ascii_digit())
            && let Ok(idx) = idx_part.parse::<usize>()
        {
            return PatternComponent {
                name: s[..open].to_string(),
                overload_idx: Some(idx),
            };
        }
    }
    PatternComponent {
        name: s.to_string(),
        overload_idx: None,
    }
}

pub struct NamePathMatcher {
    absolute: bool,
    components: Vec<PatternComponent>,
    substring_matching: bool,
}

fn symbol_name_matches(symbol_name: &str, pattern: &str, substring: bool) -> bool {
    let matches_one = |name: &str| {
        if substring {
            name.contains(pattern)
        } else {
            name == pattern
        }
    };
    if matches_one(symbol_name) {
        return true;
    }
    // rust-analyzer impl kapsayıcılarını "impl Score" / "impl Trait for Type"
    // biçiminde adlandırır; kullanıcıların beklediği "Score/..." veya
    // "Type/..." yollarını da kabul et (görünen ad değişmez).
    if let Some(target) = rust_impl_target(symbol_name)
        && matches_one(target)
    {
        return true;
    }
    false
}

fn rust_impl_target(name: &str) -> Option<&str> {
    let rest = name.strip_prefix("impl")?;
    if !(rest.is_empty() || rest.starts_with(char::is_whitespace) || rest.starts_with('<')) {
        return None;
    }
    let mut rest = rest.trim_start();
    if rest.starts_with('<') {
        let mut depth = 0i32;
        for (idx, ch) in rest.char_indices() {
            match ch {
                '<' => depth += 1,
                '>' => {
                    depth -= 1;
                    if depth == 0 {
                        rest = rest[idx + 1..].trim();
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    if let Some(pos) = rest.rfind(" for ") {
        rest = rest[pos + 5..].trim();
    }
    let target = rest
        .split('<')
        .next()
        .unwrap_or(rest)
        .trim()
        .rsplit("::")
        .next()
        .unwrap_or(rest)
        .trim();
    (!target.is_empty()).then_some(target)
}

impl NamePathMatcher {
    pub fn new(pattern: &str, substring_matching: bool) -> Self {
        let absolute = pattern.starts_with('/');
        let stripped = pattern.trim_start_matches('/').trim_end_matches('/');
        let components = stripped.split('/').map(parse_pattern_component).collect();
        Self {
            absolute,
            components,
            substring_matching,
        }
    }

    pub fn matches(&self, components: &[(&str, Option<usize>)]) -> bool {
        let mut rev = components.iter().rev();
        for (i, pattern_component) in self.components.iter().rev().enumerate() {
            let Some((symbol_name, symbol_overload)) = rev.next() else {
                return false;
            };
            let substring = self.substring_matching && i == 0;
            if !symbol_name_matches(symbol_name, &pattern_component.name, substring) {
                return false;
            }
            if let Some(pat_idx) = pattern_component.overload_idx
                && Some(pat_idx) != *symbol_overload
            {
                return false;
            }
        }
        !(self.absolute && rev.next().is_some())
    }
}

fn name_path_of(components: &[(&str, Option<usize>)]) -> String {
    use std::fmt::Write as _;
    let mut s = String::with_capacity(components.iter().map(|(n, _)| n.len() + 5).sum::<usize>());
    for (i, (name, overload_idx)) in components.iter().enumerate() {
        if i > 0 {
            s.push('/');
        }
        s.push_str(name);
        if let Some(idx) = overload_idx {
            let _ = write!(s, "[{idx}]");
        }
    }
    s
}

/// Overload indices for a sibling group. Small groups (the common case)
/// are resolved by linear scans with no allocation; large groups fall
/// back to counting maps precomputed once.
fn sibling_overloads(nodes: &[SymbolNode]) -> Option<Vec<Option<usize>>> {
    if nodes.len() <= 64 {
        return None;
    }
    let mut totals: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for n in nodes {
        *totals.entry(n.name.as_str()).or_insert(0) += 1;
    }
    let mut seen: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    let mut out = Vec::with_capacity(nodes.len());
    for node in nodes {
        let occurrence = seen.entry(node.name.as_str()).or_insert(0);
        out.push(
            if totals.get(node.name.as_str()).copied().unwrap_or(1) > 1 {
                Some(*occurrence)
            } else {
                None
            },
        );
        *occurrence += 1;
    }
    Some(out)
}

fn overload_at(
    nodes: &[SymbolNode],
    idx: usize,
    precomputed: &Option<Vec<Option<usize>>>,
) -> Option<usize> {
    if let Some(v) = precomputed {
        return v[idx];
    }
    let name = &nodes[idx].name;
    if nodes.iter().filter(|n| &n.name == name).count() <= 1 {
        None
    } else {
        Some(nodes[..idx].iter().filter(|n| &n.name == name).count())
    }
}

fn traverse_siblings<'a>(
    nodes: &'a [SymbolNode],
    prefix: &mut Vec<(&'a str, Option<usize>)>,
    matcher: &NamePathMatcher,
    include_kinds: &[u32],
    exclude_kinds: &[u32],
    out: &mut Vec<FoundSymbol<'a>>,
) {
    let precomputed = sibling_overloads(nodes);
    for (idx, node) in nodes.iter().enumerate() {
        prefix.push((node.name.as_str(), overload_at(nodes, idx, &precomputed)));
        let kind_ok = (include_kinds.is_empty() || include_kinds.contains(&node.kind))
            && !exclude_kinds.contains(&node.kind);
        if kind_ok && matcher.matches(prefix) {
            out.push(FoundSymbol {
                node,
                name_path: name_path_of(prefix),
                components: prefix.clone(),
            });
        }
        if !node.children.is_empty() {
            traverse_siblings(
                &node.children,
                prefix,
                matcher,
                include_kinds,
                exclude_kinds,
                out,
            );
        }
        prefix.pop();
    }
}

pub fn find_matching<'a>(
    roots: &'a [SymbolNode],
    pattern: &str,
    substring_matching: bool,
    include_kinds: &[u32],
    exclude_kinds: &[u32],
) -> Vec<FoundSymbol<'a>> {
    let matcher = NamePathMatcher::new(pattern, substring_matching);
    let mut out = Vec::new();
    traverse_siblings(
        roots,
        &mut Vec::new(),
        &matcher,
        include_kinds,
        exclude_kinds,
        &mut out,
    );
    out
}

pub fn all_symbols<'a>(roots: &'a [SymbolNode]) -> Vec<FoundSymbol<'a>> {
    // Match everything: an empty pattern yields no matches in the matcher, so build paths directly.
    fn walk<'a>(
        nodes: &'a [SymbolNode],
        prefix: &mut Vec<(&'a str, Option<usize>)>,
        out: &mut Vec<FoundSymbol<'a>>,
    ) {
        let precomputed = sibling_overloads(nodes);
        for (idx, node) in nodes.iter().enumerate() {
            prefix.push((node.name.as_str(), overload_at(nodes, idx, &precomputed)));
            out.push(FoundSymbol {
                node,
                name_path: name_path_of(prefix),
                components: prefix.clone(),
            });
            if !node.children.is_empty() {
                walk(&node.children, prefix, out);
            }
            prefix.pop();
        }
    }
    let mut out = Vec::new();
    walk(roots, &mut Vec::new(), &mut out);
    out
}

fn pos_gt(a_line: u32, a_char: u32, b_line: u32, b_char: u32) -> bool {
    (a_line, a_char) > (b_line, b_char)
}

struct Best<'a> {
    span: u64,
    node: &'a SymbolNode,
    path: Vec<(&'a [SymbolNode], usize)>,
}

/// Overload index of one sibling in a single pass over its group:
/// counts the same-name total and how many same-name siblings precede
/// it at once (the two scans this replaces cost ~1.5 passes).
fn overload_index_of(nodes: &[SymbolNode], idx: usize) -> Option<usize> {
    let name = &nodes[idx].name;
    let mut total = 0usize;
    let mut seen = 0usize;
    for (i, n) in nodes.iter().enumerate() {
        if n.name == *name {
            total += 1;
            if i < idx {
                seen += 1;
            }
        }
    }
    if total > 1 { Some(seen) } else { None }
}

fn finish_best<'a>(best: Option<Best<'a>>) -> Option<FoundSymbol<'a>> {
    finish_best_with(best, overload_index_of)
}

fn finish_best_with<'a>(
    best: Option<Best<'a>>,
    overload_of: impl Fn(&[SymbolNode], usize) -> Option<usize>,
) -> Option<FoundSymbol<'a>> {
    best.map(|b| {
        let mut components: Vec<(&str, Option<usize>)> = Vec::with_capacity(b.path.len());
        for (nodes, idx) in b.path {
            components.push((nodes[idx].name.as_str(), overload_of(nodes, idx)));
        }
        let name_path = name_path_of(&components);
        FoundSymbol {
            node: b.node,
            name_path,
            components,
        }
    })
}

/// Innermost symbol whose full range contains (line, character); ties go to the deeper/later symbol.
pub fn deepest_containing<'a>(
    roots: &'a [SymbolNode],
    line: u32,
    character: u32,
) -> Option<FoundSymbol<'a>> {
    fn walk<'a>(
        nodes: &'a [SymbolNode],
        prefix: &mut Vec<(&'a [SymbolNode], usize)>,
        line: u32,
        character: u32,
        best: &mut Option<Best<'a>>,
    ) {
        for (idx, node) in nodes.iter().enumerate() {
            prefix.push((nodes, idx));
            let r = node.range;
            let after_start = !pos_gt(r.start_line, r.start_char, line, character);
            let before_end = !pos_gt(line, character, r.end_line, r.end_char);
            if after_start && before_end {
                let span = (r.end_line.saturating_sub(r.start_line) as u64) * 1_000_000
                    + r.end_char.saturating_sub(r.start_char) as u64;
                let better = match best {
                    Some(b) => span < b.span,
                    None => true,
                };
                if better {
                    *best = Some(Best {
                        span,
                        node,
                        path: prefix.clone(),
                    });
                }
            }
            if !node.children.is_empty() {
                walk(&node.children, prefix, line, character, best);
            }
            prefix.pop();
        }
    }

    let mut best: Option<Best> = None;
    let mut prefix = Vec::new();
    walk(roots, &mut prefix, line, character, &mut best);
    finish_best(best)
}

/// Validated index for repeated deepest_containing queries over one
/// file's symbol tree. Validation requires siblings sorted by start
/// position and every child range inside its parent (true for LSP
/// document symbols and the native parsers); then a query can break
/// at the first sibling starting after the point and skip subtrees
/// of non-containing nodes, visiting only ancestors' earlier
/// siblings. Candidate set and preorder are unchanged, so results
/// match deepest_containing exactly. Returns None when the tree
/// does not satisfy the invariants; callers fall back to the scan.
pub struct ContainingIndex {
    roots: Arc<Vec<SymbolNode>>,
    /// Lazily filled overload index per node on a best path, keyed by
    /// node address (nodes are owned by the roots Arc, so addresses
    /// stay valid for this index's lifetime). Repeated queries landing
    /// in the same owner - many diagnostics or references in one
    /// method - reuse the sibling scan instead of repeating it per
    /// query; a first-time node costs the same single scan as the
    /// uncached finish path.
    overload_cache: Mutex<HashMap<usize, Option<usize>>>,
}

impl ContainingIndex {
    pub fn new(roots: Arc<Vec<SymbolNode>>) -> Option<Self> {
        fn valid(nodes: &[SymbolNode], parent: Option<&LspRange>) -> bool {
            let mut prev_start: Option<(u32, u32)> = None;
            for node in nodes {
                let start = (node.range.start_line, node.range.start_char);
                if prev_start.is_some_and(|p| start < p) {
                    return false;
                }
                prev_start = Some(start);
                if let Some(parent) = parent {
                    let end = (node.range.end_line, node.range.end_char);
                    let p_end = (parent.end_line, parent.end_char);
                    if start < (parent.start_line, parent.start_char) || end > p_end {
                        return false;
                    }
                }
                if !valid(&node.children, Some(&node.range)) {
                    return false;
                }
            }
            true
        }
        if valid(&roots, None) {
            Some(Self {
                roots,
                overload_cache: Mutex::new(HashMap::new()),
            })
        } else {
            None
        }
    }

    fn overload_of(&self, nodes: &[SymbolNode], idx: usize) -> Option<usize> {
        let key = &nodes[idx] as *const SymbolNode as usize;
        {
            let cache = self
                .overload_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(v) = cache.get(&key) {
                return *v;
            }
        }
        let value = overload_index_of(nodes, idx);
        self.overload_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, value);
        value
    }

    pub fn find(&self, line: u32, character: u32) -> Option<FoundSymbol<'_>> {
        fn walk<'a>(
            nodes: &'a [SymbolNode],
            prefix: &mut Vec<(&'a [SymbolNode], usize)>,
            line: u32,
            character: u32,
            best: &mut Option<Best<'a>>,
        ) {
            for (idx, node) in nodes.iter().enumerate() {
                let r = node.range;
                if pos_gt(r.start_line, r.start_char, line, character) {
                    break;
                }
                prefix.push((nodes, idx));
                let before_end = !pos_gt(line, character, r.end_line, r.end_char);
                if before_end {
                    let span = (r.end_line.saturating_sub(r.start_line) as u64) * 1_000_000
                        + r.end_char.saturating_sub(r.start_char) as u64;
                    let better = match best {
                        Some(b) => span < b.span,
                        None => true,
                    };
                    if better {
                        *best = Some(Best {
                            span,
                            node,
                            path: prefix.clone(),
                        });
                    }
                    if !node.children.is_empty() {
                        walk(&node.children, prefix, line, character, best);
                    }
                }
                prefix.pop();
            }
        }

        let mut best: Option<Best> = None;
        let mut prefix = Vec::new();
        walk(&self.roots, &mut prefix, line, character, &mut best);
        finish_best_with(best, |nodes, idx| self.overload_of(nodes, idx))
    }

    /// Smallest-span containing container symbol, falling back to the
    /// deepest containing symbol of any kind. Ties go to the earlier
    /// symbol in preorder. Under the validated-index invariants the
    /// pruned walk visits the same candidates in the same preorder as
    /// a full scan that tracks both winners (container-only, then any
    /// kind), so the result matches that scan exactly; name paths and
    /// overload indices come from the same finish_best.
    pub fn find_preferring_container(&self, line: u32, character: u32) -> Option<FoundSymbol<'_>> {
        fn walk<'a>(
            nodes: &'a [SymbolNode],
            prefix: &mut Vec<(&'a [SymbolNode], usize)>,
            line: u32,
            character: u32,
            best_any: &mut Option<Best<'a>>,
            best_container: &mut Option<Best<'a>>,
        ) {
            for (idx, node) in nodes.iter().enumerate() {
                let r = node.range;
                if pos_gt(r.start_line, r.start_char, line, character) {
                    break;
                }
                prefix.push((nodes, idx));
                let before_end = !pos_gt(line, character, r.end_line, r.end_char);
                if before_end {
                    let span = (r.end_line.saturating_sub(r.start_line) as u64) * 1_000_000
                        + r.end_char.saturating_sub(r.start_char) as u64;
                    if best_any.as_ref().is_none_or(|b| span < b.span) {
                        *best_any = Some(Best {
                            span,
                            node,
                            path: prefix.clone(),
                        });
                    }
                    if is_container(node.kind)
                        && best_container.as_ref().is_none_or(|b| span < b.span)
                    {
                        *best_container = Some(Best {
                            span,
                            node,
                            path: prefix.clone(),
                        });
                    }
                    if !node.children.is_empty() {
                        walk(
                            &node.children,
                            prefix,
                            line,
                            character,
                            best_any,
                            best_container,
                        );
                    }
                }
                prefix.pop();
            }
        }

        let mut best_any: Option<Best> = None;
        let mut best_container: Option<Best> = None;
        let mut prefix = Vec::new();
        walk(
            &self.roots,
            &mut prefix,
            line,
            character,
            &mut best_any,
            &mut best_container,
        );
        finish_best_with(best_container.or(best_any), |nodes, idx| {
            self.overload_of(nodes, idx)
        })
    }
}

pub fn group_symbol_dicts(
    items: Vec<Value>,
    group_keys: &[&str],
    child_group_keys: &[&str],
    collapse_singleton: bool,
) -> Value {
    group_by(items, group_keys, child_group_keys, collapse_singleton)
}

fn group_by(items: Vec<Value>, keys: &[&str], child_keys: &[&str], collapse: bool) -> Value {
    if let Some((first, rest)) = keys.split_first() {
        let mut grouped: Vec<(String, Vec<Value>)> = Vec::new();
        for mut item in items {
            let key_val = item
                .as_object_mut()
                .and_then(|m| m.shift_remove(*first))
                .unwrap_or_else(|| json!("unknown"));
            let key_str = match key_val {
                Value::String(s) => s,
                other => other.to_string(),
            };
            if let Some(entry) = grouped.iter_mut().find(|(k, _)| *k == key_str) {
                entry.1.push(item);
            } else {
                grouped.push((key_str, vec![item]));
            }
        }
        let mut map = Map::new();
        for (k, group) in grouped {
            let v = group_by(group, rest, child_keys, collapse);
            map.insert(k, v);
        }
        Value::Object(map)
    } else {
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            let val = match item {
                Value::Object(mut obj) => {
                    if let Some(children_val) = obj.shift_remove("children") {
                        let children = if let Some(arr) = children_val.as_array().cloned() {
                            group_by(arr, child_keys, child_keys, collapse)
                        } else {
                            children_val
                        };
                        obj.insert("children".to_string(), children);
                    }
                    if collapse && obj.len() == 1 {
                        obj.into_iter().next().unwrap().1
                    } else if collapse && obj.len() == 2 && obj.contains_key("children") {
                        let children = obj.shift_remove("children").unwrap();
                        let (_, other_val) = obj.into_iter().next().unwrap();
                        let key_str = match other_val {
                            Value::String(s) => s,
                            other => other.to_string(),
                        };
                        let mut m = Map::new();
                        m.insert(key_str, children);
                        Value::Object(m)
                    } else {
                        Value::Object(obj)
                    }
                }
                other => other,
            };
            out.push(val);
        }
        Value::Array(out)
    }
}

fn child_dict(node: &SymbolNode, remaining_depth: i32) -> Value {
    let mut m = Map::new();
    m.insert("name".to_string(), json!(node.name));
    m.insert("kind".to_string(), json!(symbol_kind_name(node.kind)));
    m.insert(
        "body_location".to_string(),
        json!({
            "start_line": node.range.start_line,
            "end_line": node.range.end_line
        }),
    );
    if remaining_depth > 0 {
        let kids: Vec<Value> = node
            .children
            .iter()
            .map(|c| child_dict(c, remaining_depth - 1))
            .collect();
        if !kids.is_empty() {
            m.insert(
                "children".to_string(),
                group_by(kids, &["kind"], &["kind"], true),
            );
        }
    }
    Value::Object(m)
}

pub fn symbol_body<'a>(node: &SymbolNode, text: &'a str) -> &'a str {
    let (s, e) = range_to_bytes(text, &node.range);
    text.get(s..e).unwrap_or("")
}

/// Same as [`symbol_body`] but with precomputed line starts, so a caller
/// emitting many bodies from one text pays the line scan once per file
/// instead of once per symbol.
pub fn symbol_body_with_starts<'a>(node: &SymbolNode, text: &'a str, starts: &[usize]) -> &'a str {
    let (s, e) = range_to_bytes_with_starts(text, starts, &node.range);
    text.get(s..e).unwrap_or("")
}

pub fn found_to_dict(
    found: &FoundSymbol,
    relative_path: &str,
    text: &str,
    depth: i32,
    include_body: bool,
) -> Value {
    found_to_dict_inner(found, relative_path, text, depth, include_body, None)
}

/// Same as [`found_to_dict`] but reuses precomputed line starts for the
/// body slice (see [`symbol_body_with_starts`]).
pub fn found_to_dict_with_starts(
    found: &FoundSymbol,
    relative_path: &str,
    text: &str,
    starts: &[usize],
    depth: i32,
    include_body: bool,
) -> Value {
    found_to_dict_inner(
        found,
        relative_path,
        text,
        depth,
        include_body,
        Some(starts),
    )
}

fn found_to_dict_inner(
    found: &FoundSymbol,
    relative_path: &str,
    text: &str,
    depth: i32,
    include_body: bool,
    starts: Option<&[usize]>,
) -> Value {
    let node = found.node;
    let mut m = Map::new();
    m.insert("name_path".to_string(), json!(found.name_path));
    m.insert("kind".to_string(), json!(symbol_kind_name(node.kind)));
    m.insert("relative_path".to_string(), json!(relative_path));
    m.insert(
        "body_location".to_string(),
        json!({
            "start_line": node.range.start_line,
            "end_line": node.range.end_line
        }),
    );
    if include_body {
        let body = match starts {
            Some(s) => symbol_body_with_starts(node, text, s),
            None => symbol_body(node, text),
        };
        m.insert("body".to_string(), json!(body));
    } else if depth > 0 {
        let kids: Vec<Value> = node
            .children
            .iter()
            .map(|c| child_dict(c, depth - 1))
            .collect();
        if !kids.is_empty() {
            m.insert(
                "children".to_string(),
                group_by(kids, &["kind"], &["kind"], true),
            );
        }
    }
    Value::Object(m)
}

/// Üst düzey overview kökü görünür mü? Kökte type alias/değişken/sabit
/// (LSP'de Variable=13, Constant=14) dahil edilir; çocuklarda is_low_level
/// filtresi değişmeden kalır.
pub fn is_overview_root(kind: u32) -> bool {
    !is_low_level(kind) || matches!(kind, 13 | 14)
}

fn overview_dict(node: &SymbolNode, depth: i32) -> Value {
    let mut m = Map::new();
    m.insert("name".to_string(), json!(node.name));
    m.insert("kind".to_string(), json!(symbol_kind_name(node.kind)));
    if depth > 0 {
        let kids: Vec<Value> = node
            .children
            .iter()
            .filter(|c| !is_low_level(c.kind))
            .map(|c| overview_dict(c, depth - 1))
            .collect();
        if !kids.is_empty() {
            m.insert(
                "children".to_string(),
                group_by(kids, &["kind"], &["kind"], true),
            );
        }
    }
    Value::Object(m)
}

pub fn overview_json(roots: &[SymbolNode], depth: i32) -> String {
    // Yalnız kökte üst düzey type alias/değişken/sabit tanımları (ör. TS
    // type alias'ları LSP'de Variable, const'lar Constant gelir) görünür;
    // çocuklarda is_low_level filtresi değişmeden kalır.
    let items: Vec<Value> = roots
        .iter()
        .filter(|n| is_overview_root(n.kind))
        .map(|n| overview_dict(n, depth))
        .collect();
    let grouped = group_by(items, &["kind"], &["kind"], true);
    serde_json::to_string(&grouped).unwrap_or_else(|_| "{}".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<SymbolNode> {
        let raw = json!([
            {
                "name": "Foo",
                "kind": 5,
                "range": {"start": {"line": 0, "character": 0}, "end": {"line": 9, "character": 1}},
                "selectionRange": {"start": {"line": 0, "character": 6}, "end": {"line": 0, "character": 9}},
                "children": [
                    {
                        "name": "bar",
                        "kind": 6,
                        "range": {"start": {"line": 1, "character": 4}, "end": {"line": 3, "character": 5}},
                        "selectionRange": {"start": {"line": 1, "character": 8}, "end": {"line": 1, "character": 11}}
                    }
                ]
            },
            {
                "name": "top",
                "kind": 13,
                "range": {"start": {"line": 11, "character": 0}, "end": {"line": 11, "character": 10}},
                "selectionRange": {"start": {"line": 11, "character": 4}, "end": {"line": 11, "character": 7}}
            }
        ]);
        parse_document_symbols(&raw)
    }

    #[test]
    fn matching_and_name_paths() {
        let roots = sample();
        let m = find_matching(&roots, "bar", false, &[], &[]);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].name_path, "Foo/bar");
        let m = find_matching(&roots, "Foo/bar", false, &[], &[]);
        assert_eq!(m.len(), 1);
        let m = find_matching(&roots, "/bar", false, &[], &[]);
        assert!(m.is_empty());
        let m = find_matching(&roots, "/Foo/bar", false, &[], &[]);
        assert_eq!(m.len(), 1);
        let m = find_matching(&roots, "ba", true, &[], &[]);
        assert_eq!(m.len(), 1);
    }

    #[test]
    fn rust_impl_name_path_aliases() {
        let raw = json!([{
            "name": "impl Score",
            "kind": 19,
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 5, "character": 1}},
            "selectionRange": {"start": {"line": 0, "character": 5}, "end": {"line": 0, "character": 10}},
            "children": [{
                "name": "validate",
                "kind": 6,
                "range": {"start": {"line": 1, "character": 0}, "end": {"line": 2, "character": 1}},
                "selectionRange": {"start": {"line": 1, "character": 8}, "end": {"line": 1, "character": 16}}
            }]
        }]);
        let roots = parse_document_symbols(&raw);
        for pat in [
            "Score/validate",
            "impl Score/validate",
            "/Score/validate",
            "validate",
        ] {
            let m = find_matching(&roots, pat, false, &[], &[]);
            assert_eq!(m.len(), 1, "pattern {pat}");
        }
        // Trait impl: "impl Trait for Type" -> Type/...
        let raw2 = json!([{
            "name": "impl<T> From<T> for Widget<T>",
            "kind": 19,
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 5, "character": 1}},
            "selectionRange": {"start": {"line": 0, "character": 5}, "end": {"line": 0, "character": 10}},
            "children": [{
                "name": "from",
                "kind": 6,
                "range": {"start": {"line": 1, "character": 0}, "end": {"line": 2, "character": 1}},
                "selectionRange": {"start": {"line": 1, "character": 8}, "end": {"line": 1, "character": 12}}
            }]
        }]);
        let roots2 = parse_document_symbols(&raw2);
        assert_eq!(
            find_matching(&roots2, "Widget/from", false, &[], &[]).len(),
            1
        );
    }

    #[test]
    fn overload_indices_small_and_large_groups() {
        fn node(name: &str, children: Vec<SymbolNode>) -> SymbolNode {
            SymbolNode {
                name: name.to_string(),
                kind: 6,
                range: LspRange::default(),
                selection: LspRange::default(),
                children,
                detail: None,
            }
        }
        // Small group: linear overload resolution.
        let roots = vec![
            node("dup", vec![]),
            node("dup", vec![]),
            node("dup", vec![]),
        ];
        let m = find_matching(&roots, "dup[1]", false, &[], &[]);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].name_path, "dup[1]");
        assert_eq!(m[0].components, vec![("dup", Some(1))]);
        // Large group (>64 siblings): counting-map path, last index wins.
        let roots: Vec<SymbolNode> = (0..70).map(|_| node("dup", vec![])).collect();
        let m = find_matching(&roots, "dup[69]", false, &[], &[]);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].name_path, "dup[69]");
        let all = all_symbols(&roots);
        assert_eq!(all.len(), 70);
        assert_eq!(all[0].name_path, "dup[0]");
        assert_eq!(all[69].name_path, "dup[69]");
    }

    #[test]
    fn overview_groups_by_kind() {
        let roots = sample();
        let out = overview_json(&roots, 1);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["Class"][0]["Foo"]["Method"][0], "bar");
        // top-level Variable/Constant declarations are included
        assert_eq!(v["Variable"][0], "top");
    }

    #[test]
    fn overview_includes_variables_constants_and_type_aliases() {
        let raw = json!([
            {"name": "Currency", "kind": 13, "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 20}}},
            {"name": "EMPTY_FILTERS", "kind": 14, "range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 20}}},
            {"name": "field", "kind": 8, "range": {"start": {"line": 2, "character": 0}, "end": {"line": 2, "character": 10}}},
            {"name": "Account", "kind": 11, "range": {"start": {"line": 3, "character": 0}, "end": {"line": 3, "character": 10}}}
        ]);
        let roots = parse_document_symbols(&raw);
        let out = overview_json(&roots, 0);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["Variable"][0], "Currency");
        assert_eq!(v["Constant"][0], "EMPTY_FILTERS");
        assert_eq!(v["Interface"][0], "Account");
        assert!(v.get("Field").is_none());
    }

    #[test]
    fn overview_omits_nested_variables_constants() {
        let raw = json!([{
            "name": "NS",
            "kind": 3,
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 3, "character": 1}},
            "children": [
                {"name": "inner", "kind": 14, "range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 20}}},
                {"name": "alias", "kind": 13, "range": {"start": {"line": 2, "character": 0}, "end": {"line": 2, "character": 20}}}
            ]
        }]);
        let roots = parse_document_symbols(&raw);
        let out = overview_json(&roots, 2);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["Namespace"][0], "NS");
        assert!(!out.contains("inner") && !out.contains("alias"), "{out}");
    }

    #[test]
    fn grouping_preserves_field_order() {
        let items = vec![json!({
            "name_path": "A/b",
            "kind": "Method",
            "relative_path": "x.ts",
            "body_location": {"start_line": 1, "end_line": 2},
            "content_around_reference": "...",
            "reference_line": 2
        })];
        let grouped = group_symbol_dicts(items, &["relative_path", "kind"], &["kind"], true);
        let s = grouped.to_string();
        let pos = |key: &str| s.find(key).unwrap();
        assert!(pos("name_path") < pos("body_location"));
        assert!(pos("body_location") < pos("content_around_reference"));
        assert!(pos("content_around_reference") < pos("reference_line"));
    }

    #[test]
    fn found_to_dict_with_starts_matches_found_to_dict() {
        fn node(range: LspRange) -> SymbolNode {
            SymbolNode {
                name: "X".to_string(),
                kind: 6,
                range,
                selection: LspRange::default(),
                children: vec![],
                detail: None,
            }
        }
        fn rng(sl: u32, sc: u32, el: u32, ec: u32) -> LspRange {
            LspRange {
                start_line: sl,
                start_char: sc,
                end_line: el,
                end_char: ec,
            }
        }
        let texts = [
            "",
            "tek satir",
            "a\nbb\nccc",
            "sat\u{0131}r \u{1F600} emoji\nsecond \u{00E9} line\nthird\n",
            "crlf\r\nline2\r\nline3",
        ];
        let ranges = [
            rng(0, 0, 0, 0),
            rng(0, 0, 1, 2),
            rng(1, 1, 2, 3),
            rng(2, 0, 2, 99),
            rng(0, 2, 0, 5),
            rng(9, 0, 12, 4),
            rng(3, 0, 1, 0),
            rng(1, 0, 99, 0),
        ];
        for text in texts {
            let starts = crate::edits::line_starts(text);
            for range in ranges {
                let node = node(range);
                let found = FoundSymbol {
                    node: &node,
                    name_path: "X".to_string(),
                    components: vec![],
                };
                assert_eq!(
                    found_to_dict_with_starts(&found, "a.ts", text, &starts, 0, true),
                    found_to_dict(&found, "a.ts", text, 0, true),
                    "text={text:?} range={range:?}"
                );
                assert_eq!(
                    symbol_body_with_starts(&node, text, &starts),
                    symbol_body(&node, text),
                    "body text={text:?} range={range:?}"
                );
            }
        }
    }

    #[test]
    fn deepest_containing_symbol() {
        let roots = sample();
        let f = deepest_containing(&roots, 2, 0).unwrap();
        assert_eq!(f.name_path, "Foo/bar");
        let f = deepest_containing(&roots, 0, 7).unwrap();
        assert_eq!(f.name_path, "Foo");
        assert!(deepest_containing(&roots, 50, 0).is_none());
    }

    #[test]
    fn containing_index_preferring_container_matches_scan() {
        fn node(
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
        // Oracle: the pre-index scan (smallest containing container via
        // all_symbols, else deepest containing of any kind).
        fn scan_owner<'a>(
            nodes: &'a [SymbolNode],
            line: u32,
            character: u32,
        ) -> Option<FoundSymbol<'a>> {
            let mut best: Option<(u64, FoundSymbol<'a>)> = None;
            for f in all_symbols(nodes) {
                if !is_container(f.node.kind) {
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
                .or_else(|| deepest_containing(nodes, line, character))
        }
        let roots = std::sync::Arc::new(vec![
            node(
                "Foo",
                5,
                0,
                0,
                20,
                1,
                vec![
                    node(
                        "bar",
                        6,
                        1,
                        2,
                        5,
                        1,
                        vec![node("deep", 13, 2, 4, 3, 1, vec![])],
                    ),
                    node("bar", 6, 6, 2, 9, 1, vec![]),
                    node("baz", 6, 10, 2, 14, 1, vec![]),
                ],
            ),
            node(
                "Wide",
                5,
                21,
                0,
                30,
                1,
                vec![
                    node("overlap_a", 6, 22, 0, 27, 5, vec![]),
                    node("overlap_b", 6, 24, 0, 29, 5, vec![]),
                ],
            ),
            node("top_var", 13, 31, 0, 31, 7, vec![]),
        ]);
        let index = ContainingIndex::new(roots.clone()).expect("valid tree");
        for line in 0..=34u32 {
            for ch in [0u32, 1, 4, 5, 10] {
                let fast = index.find_preferring_container(line, ch);
                let slow = scan_owner(&roots, line, ch);
                match (&fast, &slow) {
                    (None, None) => {}
                    (Some(f), Some(s)) => {
                        assert!(std::ptr::eq(f.node, s.node), "node mismatch at {line}:{ch}");
                        assert_eq!(f.name_path, s.name_path, "path at {line}:{ch}");
                        assert_eq!(f.components, s.components, "components at {line}:{ch}");
                    }
                    _ => panic!("existence mismatch at {line}:{ch}: {fast:?} vs {slow:?}"),
                }
            }
        }
        // Container preferred over a smaller non-container symbol.
        assert_eq!(
            index.find_preferring_container(2, 5).unwrap().name_path,
            "Foo/bar[0]"
        );
        // Equal-span container tie: earlier in preorder wins.
        assert_eq!(
            index.find_preferring_container(25, 4).unwrap().name_path,
            "Wide/overlap_a"
        );
        // No containing container: deepest symbol of any kind.
        assert_eq!(
            index.find_preferring_container(31, 2).unwrap().name_path,
            "top_var"
        );
        assert!(index.find_preferring_container(35, 0).is_none());
        let empty = ContainingIndex::new(std::sync::Arc::new(vec![])).unwrap();
        assert!(empty.find_preferring_container(0, 0).is_none());
    }

    #[test]
    fn containing_index_matches_deepest_containing() {
        fn node(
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
        // Valid tree: nested classes/methods, duplicate names
        // (overloads), overlapping siblings with an exact-span tie.
        let roots = std::sync::Arc::new(vec![
            node(
                "Foo",
                5,
                0,
                0,
                20,
                1,
                vec![
                    node(
                        "bar",
                        6,
                        1,
                        2,
                        5,
                        1,
                        vec![node("deep", 6, 2, 4, 3, 1, vec![])],
                    ),
                    node("bar", 6, 6, 2, 9, 1, vec![]),
                    node("baz", 6, 10, 2, 14, 1, vec![]),
                ],
            ),
            node(
                "Wide",
                5,
                21,
                0,
                30,
                1,
                vec![
                    node("overlap_a", 6, 22, 0, 27, 5, vec![]),
                    node("overlap_b", 6, 24, 0, 27, 5, vec![]),
                    node("tie_b", 6, 24, 0, 27, 5, vec![]),
                ],
            ),
        ]);
        let index = ContainingIndex::new(roots.clone()).expect("valid tree");
        for line in 0..=32u32 {
            for ch in [0u32, 1, 4, 5, 10] {
                let fast = index.find(line, ch);
                let slow = deepest_containing(&roots, line, ch);
                match (&fast, &slow) {
                    (None, None) => {}
                    (Some(f), Some(s)) => {
                        assert!(std::ptr::eq(f.node, s.node), "node mismatch at {line}:{ch}");
                        assert_eq!(f.name_path, s.name_path, "path at {line}:{ch}");
                        assert_eq!(f.components, s.components, "components at {line}:{ch}");
                    }
                    _ => panic!("existence mismatch at {line}:{ch}: {fast:?} vs {slow:?}"),
                }
            }
        }
        // Empty tree is valid and finds nothing.
        let empty = ContainingIndex::new(std::sync::Arc::new(vec![])).unwrap();
        assert!(empty.find(0, 0).is_none());
        // Unsorted siblings: rejected (caller falls back to the scan).
        let unsorted = std::sync::Arc::new(vec![
            node("B", 5, 10, 0, 12, 1, vec![]),
            node("A", 5, 0, 0, 5, 1, vec![]),
        ]);
        assert!(ContainingIndex::new(unsorted).is_none());
        // Child escaping its parent: rejected.
        let escaping = std::sync::Arc::new(vec![node(
            "P",
            5,
            0,
            0,
            10,
            1,
            vec![node("C", 6, 5, 0, 11, 1, vec![])],
        )]);
        assert!(ContainingIndex::new(escaping).is_none());
        // Child starting before its parent: rejected.
        let early = std::sync::Arc::new(vec![node(
            "P",
            5,
            5,
            0,
            20,
            1,
            vec![node("C", 6, 0, 0, 8, 1, vec![])],
        )]);
        assert!(ContainingIndex::new(early).is_none());
    }

    #[test]
    fn containing_index_overload_cache_matches_scan_large_group() {
        fn node(name: &str, kind: u32, sl: u32, el: u32, children: Vec<SymbolNode>) -> SymbolNode {
            SymbolNode {
                name: name.to_string(),
                kind,
                range: LspRange {
                    start_line: sl,
                    start_char: 0,
                    end_line: el,
                    end_char: 1,
                },
                selection: LspRange::default(),
                children,
                detail: None,
            }
        }
        // 70 same-name methods in one class (large sibling group),
        // plus a second class reusing the name at the roots level.
        let mut roots: Vec<SymbolNode> = Vec::new();
        let mut queries: Vec<(u32, u32)> = Vec::new();
        for c in 0..2u32 {
            let base = c * 2000;
            let mut kids = Vec::new();
            for m in 0..70u32 {
                let sl = base + m * 10;
                kids.push(node("run", 6, sl, sl + 5, vec![]));
                queries.push((sl + 1, 0));
            }
            roots.push(node("run", 5, base, base + 900, kids));
        }
        let index = ContainingIndex::new(Arc::new(roots.clone())).unwrap();
        let check_round = |index: &ContainingIndex| {
            for &(l, ch) in &queries {
                let got = index.find(l, ch).unwrap();
                let want = deepest_containing(&roots, l, ch).unwrap();
                assert_eq!(got.name_path, want.name_path, "at {l}:{ch}");
                assert_eq!(got.components, want.components, "at {l}:{ch}");
                assert_eq!(got.node.range, want.node.range, "at {l}:{ch}");
            }
        };
        check_round(&index);
        let cached_after_first = index.overload_cache.lock().unwrap().len();
        assert!(cached_after_first > 0);
        // Second round is served from the cache: identical results,
        // no new entries (one per distinct best-path node).
        check_round(&index);
        assert_eq!(
            index.overload_cache.lock().unwrap().len(),
            cached_after_first
        );
        let last = index.find(69 * 10 + 1, 0).unwrap();
        assert_eq!(last.name_path, "run[0]/run[69]");
        assert_eq!(last.components, vec![("run", Some(0)), ("run", Some(69))]);
        let pref = index.find_preferring_container(69 * 10 + 1, 0).unwrap();
        assert_eq!(pref.name_path, "run[0]/run[69]");
        // Between methods only the class contains the point.
        let pref_gap = index.find_preferring_container(69 * 10 + 7, 0).unwrap();
        assert_eq!(pref_gap.name_path, "run[0]");
    }
}

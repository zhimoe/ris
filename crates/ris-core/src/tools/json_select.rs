//! Lightweight JSON path selector and structure summarizer shared by
//! `tools::fs::ReadTool` and `tools::web::WebFetchTool`.

use serde_json::Value;

pub(crate) fn describe_json_structure(val: &Value) -> String {
    fn short_type(v: &Value) -> String {
        match v {
            Value::Null => "null".into(),
            Value::Bool(_) => "bool".into(),
            Value::Number(_) => "number".into(),
            Value::String(_) => "string".into(),
            Value::Object(m) => format!("object[{}]", m.len()),
            Value::Array(arr) => {
                if let Some(Value::Object(first)) = arr.first()
                    && !first.is_empty()
                {
                    let keys: Vec<&str> = first.keys().take(6).map(|k| k.as_str()).collect();
                    let suffix = if first.len() > 6 { ", ..." } else { "" };
                    format!("array[{}] of {{{}{}}}", arr.len(), keys.join(", "), suffix)
                } else {
                    format!("array[{}]", arr.len())
                }
            }
        }
    }

    match val {
        Value::Object(map) => {
            if map.is_empty() {
                return "object {}".into();
            }
            let parts: Vec<String> = map
                .iter()
                .take(16)
                .map(|(k, v)| format!("{k} ({})", short_type(v)))
                .collect();
            let extra = if map.len() > 16 {
                format!(", ... (+{} more)", map.len() - 16)
            } else {
                String::new()
            };
            format!("object {{{}{}}}", parts.join(", "), extra)
        }
        Value::Array(arr) => {
            if let Some(Value::Object(first)) = arr.first() {
                let keys: Vec<&str> = first.keys().take(12).map(|k| k.as_str()).collect();
                let extra = if first.len() > 12 {
                    format!(", ... (+{} more)", first.len() - 12)
                } else {
                    String::new()
                };
                format!(
                    "array[{}] of object {{{}{}}}",
                    arr.len(),
                    keys.join(", "),
                    extra
                )
            } else if let Some(first) = arr.first() {
                format!("array[{}] of {}", arr.len(), short_type(first))
            } else {
                "array[0]".into()
            }
        }
        other => short_type(other),
    }
}

/// Evaluate a lightweight JSON selector supporting paths (`a.b`), slices (`items[0:5]`),
/// comma-separated paths (`a, b`), bracket field lists (`[a, b]`, `items[0:5].[a, b]`),
/// and object projections (`items[0:5].{alias:path, ...}`).
pub fn select_json_path(root: &Value, expr: &str) -> Option<Value> {
    let mut expr = expr.trim();
    if expr.is_empty() || expr == "$" {
        return Some(root.clone());
    }
    let parts = split_top_level(expr, ',')?;
    if parts.len() > 1 {
        let specs: Vec<(String, &str)> = parts
            .into_iter()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(|p| (unquote(p).to_string(), p))
            .collect();
        if specs.is_empty() {
            return None;
        }
        let any_root_indexed = specs
            .iter()
            .any(|(_, p)| p.starts_with('[') || p.starts_with('$'));
        if root.is_array() && !any_root_indexed {
            return project_fields(root, &specs);
        }
        return project_object_fields(root, &specs);
    }
    if let Some(rest) = expr.strip_prefix("$.") {
        expr = rest;
    } else if let Some(rest) = expr.strip_prefix('$')
        && rest.starts_with('[')
    {
        expr = rest;
    }
    eval_single_path(root, expr)
}

fn eval_single_path(root: &Value, expr: &str) -> Option<Value> {
    let expr = expr.trim();
    if expr.is_empty() {
        return Some(root.clone());
    }
    let bytes = expr.as_bytes();
    let mut cur = root.clone();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'.' || bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if bytes[i] == b'[' {
            let close = find_matching_close(expr, i, '[', ']')?;
            let inner = expr[i + 1..close].trim();
            if inner.is_empty() {
                return None;
            }
            if let Ok(idx) = inner.parse::<usize>() {
                let arr = cur.as_array()?;
                cur = arr.get(idx)?.clone();
            } else if let Some((lo, hi)) = parse_slice_bounds(inner) {
                let arr = cur.as_array()?;
                let start = lo.unwrap_or(0).min(arr.len());
                let end = hi.unwrap_or(arr.len()).min(arr.len());
                cur = Value::Array(if start < end {
                    arr[start..end].to_vec()
                } else {
                    Vec::new()
                });
            } else {
                let items = split_top_level(inner, ',')?;
                let specs: Vec<(String, &str)> = items
                    .into_iter()
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .map(|p| {
                        let clean = unquote(p);
                        (clean.to_string(), clean)
                    })
                    .collect();
                if specs.is_empty() {
                    return None;
                }
                cur = project_fields(&cur, &specs)?;
            }
            i = close + 1;
            continue;
        }
        if bytes[i] == b'{' {
            let close = find_matching_close(expr, i, '{', '}')?;
            let inner = expr[i + 1..close].trim();
            let items = split_top_level(inner, ',')?;
            let mut specs = Vec::new();
            for raw_item in items {
                let item = raw_item.trim();
                if item.is_empty() {
                    continue;
                }
                if let Some(colon) = find_top_level_char(item, ':') {
                    let alias = unquote(item[..colon].trim());
                    let path = item[colon + 1..].trim();
                    if alias.is_empty() || path.is_empty() {
                        return None;
                    }
                    specs.push((alias.to_string(), path));
                } else {
                    let key = unquote(item);
                    if key.is_empty() {
                        return None;
                    }
                    specs.push((key.to_string(), key));
                }
            }
            if specs.is_empty() {
                return None;
            }
            cur = project_fields(&cur, &specs)?;
            i = close + 1;
            continue;
        }
        let mut end = i;
        while end < bytes.len() && bytes[end] != b'.' && bytes[end] != b'[' && bytes[end] != b'{' {
            end += 1;
        }
        let key = unquote(expr[i..end].trim());
        if key.is_empty() {
            return None;
        }
        match cur {
            Value::Object(map) => {
                cur = map.get(key)?.clone();
            }
            Value::Array(arr) => {
                let mut projected = Vec::new();
                for elem in &arr {
                    if let Some(v) = elem.get(key) {
                        projected.push(v.clone());
                    }
                }
                if !arr.is_empty() && projected.is_empty() {
                    return None;
                }
                cur = Value::Array(projected);
            }
            _ => return None,
        }
        i = end;
    }
    Some(cur)
}

fn parse_slice_bounds(inner: &str) -> Option<(Option<usize>, Option<usize>)> {
    let (left, right) = inner.split_once(':')?;
    if right.contains(':') || inner.contains(',') {
        return None;
    }
    let start = if left.trim().is_empty() {
        None
    } else {
        Some(left.trim().parse::<usize>().ok()?)
    };
    let end = if right.trim().is_empty() {
        None
    } else {
        Some(right.trim().parse::<usize>().ok()?)
    };
    Some((start, end))
}

fn project_object_fields(val: &Value, specs: &[(String, &str)]) -> Option<Value> {
    let mut map = serde_json::Map::new();
    for (alias, path) in specs {
        if let Some(v) = select_json_path(val, path) {
            map.insert(alias.clone(), v);
        }
    }
    if map.is_empty() {
        None
    } else {
        Some(Value::Object(map))
    }
}

fn project_fields(val: &Value, specs: &[(String, &str)]) -> Option<Value> {
    match val {
        Value::Array(arr) => {
            if arr.is_empty() {
                return Some(Value::Array(Vec::new()));
            }
            let mut projected = Vec::new();
            for elem in arr {
                if let Some(obj) = project_object_fields(elem, specs) {
                    projected.push(obj);
                }
            }
            if projected.is_empty() {
                None
            } else {
                Some(Value::Array(projected))
            }
        }
        _ => project_object_fields(val, specs),
    }
}

fn unquote(s: &str) -> &str {
    let s = s.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

fn split_top_level(s: &str, delim: char) -> Option<Vec<&str>> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut bracket_depth = 0usize;
    let mut brace_depth = 0usize;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (idx, ch) in s.char_indices() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            '[' => bracket_depth += 1,
            ']' => {
                bracket_depth = bracket_depth.checked_sub(1)?;
            }
            '{' => brace_depth += 1,
            '}' => {
                brace_depth = brace_depth.checked_sub(1)?;
            }
            c if c == delim && bracket_depth == 0 && brace_depth == 0 => {
                parts.push(&s[start..idx]);
                start = idx + ch.len_utf8();
            }
            _ => {}
        }
    }
    if quote.is_some() || bracket_depth != 0 || brace_depth != 0 {
        return None;
    }
    parts.push(&s[start..]);
    Some(parts)
}

fn find_top_level_char(s: &str, target: char) -> Option<usize> {
    let mut bracket_depth = 0usize;
    let mut brace_depth = 0usize;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (idx, ch) in s.char_indices() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            '[' => bracket_depth += 1,
            ']' => bracket_depth = bracket_depth.checked_sub(1)?,
            '{' => brace_depth += 1,
            '}' => brace_depth = brace_depth.checked_sub(1)?,
            c if c == target && bracket_depth == 0 && brace_depth == 0 => return Some(idx),
            _ => {}
        }
    }
    None
}

fn find_matching_close(s: &str, open_idx: usize, open_ch: char, close_ch: char) -> Option<usize> {
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (offset, ch) in s[open_idx..].char_indices() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            c if c == open_ch => depth += 1,
            c if c == close_ch => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(open_idx + offset);
                }
            }
            _ => {}
        }
    }
    None
}

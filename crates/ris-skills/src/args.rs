use std::collections::HashMap;

/// Split an argument string into tokens, honoring single/double quotes and
/// backslash escapes. Also returns `name=value` pairs for `$name` substitution.
pub fn split_args(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = input.chars().peekable();
    let mut quote: Option<char> = None;
    let mut has_token = false;
    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                } else if c == '\\' && q == '"' {
                    if let Some(n) = chars.next() {
                        cur.push(n);
                    }
                } else {
                    cur.push(c);
                }
            }
            None => match c {
                '\'' | '"' => {
                    quote = Some(c);
                    has_token = true;
                }
                '\\' => {
                    if let Some(n) = chars.next() {
                        cur.push(n);
                        has_token = true;
                    }
                }
                c if c.is_whitespace() => {
                    if has_token {
                        out.push(std::mem::take(&mut cur));
                        has_token = false;
                    }
                }
                _ => {
                    cur.push(c);
                    has_token = true;
                }
            },
        }
    }
    if has_token {
        out.push(cur);
    }
    out
}

/// Expand `$ARGUMENTS`, `$@`, `$1..$99`, `$ARGUMENTS[n]` and `$name` placeholders.
pub(crate) fn expand_placeholders(template: &str, args: &str) -> String {
    let tokens = split_args(args);
    let mut named: HashMap<String, String> = HashMap::new();
    for t in &tokens {
        if let Some((k, v)) = t.split_once('=')
            && !k.is_empty()
            && k.chars()
                .all(|c| c.is_alphanumeric() || c == '_' || c == '-')
        {
            named.insert(k.to_string(), v.to_string());
        }
    }
    let bytes = template.as_bytes();
    let mut out = String::with_capacity(template.len() + args.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'$' {
            let ch = template[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        let rest = &template[i + 1..];
        if rest.starts_with("ARGUMENTS[") {
            if let Some(close) = rest.find(']') {
                let inner = &rest["ARGUMENTS[".len()..close];
                if let Ok(n) = inner.trim().parse::<usize>() {
                    // Support both 1-based and 2-based conventions: index 0 → first.
                    let idx = if n == 0 { 0 } else { n - 1 };
                    if let Some(tok) = tokens.get(idx) {
                        out.push_str(tok);
                        i += 1 + close + 1;
                        continue;
                    }
                }
            }
            out.push('$');
            i += 1;
            continue;
        }
        if let Some(tail) = rest.strip_prefix("ARGUMENTS") {
            let after = tail.chars().next();
            if after
                .map(|c| !(c.is_alphanumeric() || c == '_'))
                .unwrap_or(true)
            {
                out.push_str(args.trim());
                i += 1 + "ARGUMENTS".len();
                continue;
            }
        }
        if rest.starts_with('@') {
            out.push_str(args.trim());
            i += 2;
            continue;
        }
        // $name or $1..$99
        let mut j = 0usize;
        let mut candidate = String::new();
        for ch in rest.chars() {
            if ch.is_alphanumeric() || ch == '_' || ch == '-' {
                candidate.push(ch);
                j += ch.len_utf8();
            } else {
                break;
            }
        }
        if !candidate.is_empty() {
            if candidate.chars().all(|c| c.is_ascii_digit()) {
                let n: usize = candidate.parse().unwrap_or(0);
                if n >= 1
                    && let Some(tok) = tokens.get(n - 1)
                {
                    out.push_str(tok);
                    i += 1 + j;
                    continue;
                }
            } else if let Some(v) = named.get(&candidate) {
                out.push_str(v);
                i += 1 + j;
                continue;
            }
        }
        out.push('$');
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_quoted_arguments() {
        assert_eq!(
            split_args("one 'two three' \"four\\\"five\""),
            vec!["one", "two three", "four\"five"]
        );
        assert!(split_args("   ").is_empty());
    }

    #[test]
    fn expands_all_placeholder_forms() {
        let t = "all=$ARGUMENTS first=$1 second=$2 again=$ARGUMENTS[2] env=$env at=$@";
        let out = expand_placeholders(t, "alpha 'beta gamma' env=prod");
        assert_eq!(
            out,
            "all=alpha 'beta gamma' env=prod first=alpha second=beta gamma again=beta gamma env=prod at=alpha 'beta gamma' env=prod"
        );
    }

    #[test]
    fn leaves_unknown_placeholders_untouched() {
        assert_eq!(
            expand_placeholders("cost $5 and $unknown", "a"),
            "cost $5 and $unknown"
        );
    }
}

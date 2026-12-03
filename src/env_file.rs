//! Non-mutating `.env` file parser returning redacted errors without touching process env.

use anyhow::{Context, Result, bail};
use std::fs;
use std::path::Path;

/// Parse `.env`-style key/value pairs from an in-memory string without mutating process env.
/// Never includes secret-bearing line content inside returned error messages.
pub fn parse_env_str(content: &str, source_label: &str) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let body = line
            .strip_prefix("export")
            .filter(|rest| rest.starts_with(|c: char| c.is_ascii_whitespace()))
            .map(str::trim_start)
            .unwrap_or(line);

        let Some((raw_key, raw_val)) = body.split_once('=') else {
            bail!("invalid dotenv syntax in {source_label} at line {line_no}");
        };
        let key = raw_key.trim();
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            bail!("invalid dotenv syntax in {source_label} at line {line_no}");
        }

        let val_trimmed = raw_val.trim();
        let value = if val_trimmed.starts_with('"') {
            let (inner, rest) = split_quoted(val_trimmed, '"').ok_or_else(|| {
                anyhow::anyhow!("invalid dotenv syntax in {source_label} at line {line_no}")
            })?;
            ensure_trailing_empty_or_comment(rest, source_label, line_no)?;
            let unescaped = unescape_double_quoted(inner).map_err(|()| {
                anyhow::anyhow!("invalid dotenv syntax in {source_label} at line {line_no}")
            })?;
            expand_dotenv_vars(&unescaped, &out)
        } else if val_trimmed.starts_with('\'') {
            let (inner, rest) = split_quoted(val_trimmed, '\'').ok_or_else(|| {
                anyhow::anyhow!("invalid dotenv syntax in {source_label} at line {line_no}")
            })?;
            ensure_trailing_empty_or_comment(rest, source_label, line_no)?;
            inner.to_owned()
        } else {
            expand_dotenv_vars(strip_inline_comment(val_trimmed), &out)
        };

        out.push((key.to_owned(), value));
    }
    Ok(out)
}

fn split_quoted(raw: &str, quote: char) -> Option<(&str, &str)> {
    let mut escaped = false;
    for (idx, ch) in raw.char_indices().skip(1) {
        if quote == '"' && escaped {
            escaped = false;
            continue;
        }
        if quote == '"' && ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == quote {
            return Some((&raw[1..idx], &raw[idx + quote.len_utf8()..]));
        }
    }
    None
}

fn ensure_trailing_empty_or_comment(rest: &str, source_label: &str, line_no: usize) -> Result<()> {
    let trimmed = rest.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        Ok(())
    } else {
        bail!("invalid dotenv syntax in {source_label} at line {line_no}")
    }
}

fn expand_dotenv_vars(raw: &str, seen: &[(String, String)]) -> String {
    let mut out = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                if let Some(close) = raw[i + 2..].find('}') {
                    let name = &raw[i + 2..i + 2 + close];
                    if !name.is_empty()
                        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                    {
                        if let Some(val) = lookup_dotenv_var(name, seen) {
                            out.push_str(&val);
                        }
                        i += 2 + close + 1;
                        continue;
                    }
                }
            } else {
                let start = i + 1;
                let mut end = start;
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_')
                {
                    end += 1;
                }
                if end > start {
                    let name = &raw[start..end];
                    if let Some(val) = lookup_dotenv_var(name, seen) {
                        out.push_str(&val);
                    }
                    i = end;
                    continue;
                }
            }
        }
        let ch = raw[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn lookup_dotenv_var(name: &str, seen: &[(String, String)]) -> Option<String> {
    seen.iter()
        .rev()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.clone())
        .or_else(|| std::env::var(name).ok())
}

fn strip_inline_comment(raw: &str) -> &str {
    let mut prev_ws = false;
    for (idx, ch) in raw.char_indices() {
        if ch == '#' && prev_ws {
            return raw[..idx].trim_end();
        }
        prev_ws = ch.is_ascii_whitespace();
    }
    raw.trim()
}

fn unescape_double_quoted(inner: &str) -> std::result::Result<String, ()> {
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('\\') => out.push('\\'),
                Some('"') => out.push('"'),
                Some(other) => out.push(other),
                None => return Err(()),
            }
        } else {
            out.push(ch);
        }
    }
    Ok(out)
}

/// Read and parse `.env` entries from `path` with redacted syntax errors.
pub fn read_env_entries(path: &Path) -> Result<Vec<(String, String)>> {
    let content =
        fs::read_to_string(path).with_context(|| format!("open env {}", path.display()))?;
    let label = path.display().to_string();
    parse_env_str(&content, &label)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_comments_exports_and_quotes() {
        let input = "\n# comment\nPLAIN=abc123 # trailing\nexport QUOTED=\"line1\\nline2\" # comment after double quotes\nSINGLE='raw#val' # comment after single quotes\nEXPANDED=\"$PLAIN/${PLAIN}_x\"\nLIT_SINGLE='$PLAIN'\n";
        let pairs = parse_env_str(input, "test.env").expect("valid dotenv");
        assert_eq!(
            pairs,
            vec![
                ("PLAIN".to_owned(), "abc123".to_owned()),
                ("QUOTED".to_owned(), "line1\nline2".to_owned()),
                ("SINGLE".to_owned(), "raw#val".to_owned()),
                ("EXPANDED".to_owned(), "abc123/abc123_x".to_owned()),
                ("LIT_SINGLE".to_owned(), "$PLAIN".to_owned()),
            ]
        );
    }

    #[test]
    fn redacted_error_never_leaks_secret_value() {
        let err = parse_env_str("BAD_LINE_SECRET_TOKEN_XYZ", "test.env")
            .expect_err("missing '=' must fail")
            .to_string();
        assert!(!err.contains("SECRET_TOKEN_XYZ"));
        assert!(err.contains("line 1"));
    }
}

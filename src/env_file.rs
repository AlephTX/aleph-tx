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
        let value =
            if val_trimmed.len() >= 2 && val_trimmed.starts_with('"') && val_trimmed.ends_with('"')
            {
                unescape_double_quoted(&val_trimmed[1..val_trimmed.len() - 1]).map_err(|()| {
                    anyhow::anyhow!("invalid dotenv syntax in {source_label} at line {line_no}")
                })?
            } else if val_trimmed.len() >= 2
                && val_trimmed.starts_with('\'')
                && val_trimmed.ends_with('\'')
            {
                val_trimmed[1..val_trimmed.len() - 1].to_owned()
            } else if val_trimmed.starts_with('"') || val_trimmed.starts_with('\'') {
                bail!("invalid dotenv syntax in {source_label} at line {line_no}");
            } else {
                strip_inline_comment(val_trimmed).to_owned()
            };

        out.push((key.to_owned(), value));
    }
    Ok(out)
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
        let input = "\n# comment\nPLAIN=abc123 # trailing\nexport QUOTED=\"line1\\nline2\"\nSINGLE='raw#val'\n";
        let pairs = parse_env_str(input, "test.env").expect("valid dotenv");
        assert_eq!(
            pairs,
            vec![
                ("PLAIN".to_owned(), "abc123".to_owned()),
                ("QUOTED".to_owned(), "line1\nline2".to_owned()),
                ("SINGLE".to_owned(), "raw#val".to_owned()),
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

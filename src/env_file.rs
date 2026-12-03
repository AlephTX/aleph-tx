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
            expand_double_quoted(inner, &out, source_label, line_no)?
        } else if val_trimmed.starts_with('\'') {
            let (inner, rest) = split_quoted(val_trimmed, '\'').ok_or_else(|| {
                anyhow::anyhow!("invalid dotenv syntax in {source_label} at line {line_no}")
            })?;
            ensure_trailing_empty_or_comment(rest, source_label, line_no)?;
            inner.to_owned()
        } else {
            expand_unquoted(
                strip_inline_comment(val_trimmed),
                &out,
                source_label,
                line_no,
            )?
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

fn append_var_or_dollar(
    raw: &str,
    dollar_idx: usize,
    seen: &[(String, String)],
    source_label: &str,
    line_no: usize,
    out: &mut String,
) -> Result<usize> {
    let bytes = raw.as_bytes();
    if dollar_idx + 1 < bytes.len() && bytes[dollar_idx + 1] == b'{' {
        let Some(close) = raw[dollar_idx + 2..].find('}') else {
            bail!("invalid dotenv syntax in {source_label} at line {line_no}");
        };
        let name = &raw[dollar_idx + 2..dollar_idx + 2 + close];
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            bail!("invalid dotenv syntax in {source_label} at line {line_no}");
        }
        let Some(val) = lookup_dotenv_var(name, seen) else {
            bail!("undefined dotenv variable in {source_label} at line {line_no}");
        };
        out.push_str(val);
        return Ok(dollar_idx + 2 + close + 1);
    }

    let start = dollar_idx + 1;
    let mut end = start;
    while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
        end += 1;
    }
    if end > start {
        let name = &raw[start..end];
        let Some(val) = lookup_dotenv_var(name, seen) else {
            bail!("undefined dotenv variable in {source_label} at line {line_no}");
        };
        out.push_str(val);
        return Ok(end);
    }

    out.push('$');
    Ok(dollar_idx + 1)
}

fn expand_double_quoted(
    inner: &str,
    seen: &[(String, String)],
    source_label: &str,
    line_no: usize,
) -> Result<String> {
    let mut out = String::with_capacity(inner.len());
    let bytes = inner.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            let Some(next_ch) = inner[i + 1..].chars().next() else {
                bail!("invalid dotenv syntax in {source_label} at line {line_no}");
            };
            match next_ch {
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                '\\' => out.push('\\'),
                '"' => out.push('"'),
                '$' => out.push('$'),
                other => out.push(other),
            }
            i += 1 + next_ch.len_utf8();
        } else if bytes[i] == b'$' {
            i = append_var_or_dollar(inner, i, seen, source_label, line_no, &mut out)?;
        } else {
            let ch = inner[i..].chars().next().unwrap_or('\0');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    Ok(out)
}

fn expand_unquoted(
    raw: &str,
    seen: &[(String, String)],
    source_label: &str,
    line_no: usize,
) -> Result<String> {
    let mut out = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() && bytes[i + 1] == b'$' {
            out.push('$');
            i += 2;
        } else if bytes[i] == b'$' {
            i = append_var_or_dollar(raw, i, seen, source_label, line_no, &mut out)?;
        } else {
            let ch = raw[i..].chars().next().unwrap_or('\0');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    Ok(out)
}

fn lookup_dotenv_var<'a>(name: &str, seen: &'a [(String, String)]) -> Option<&'a str> {
    seen.iter()
        .rev()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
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

    #[test]
    fn escaped_dollar_and_undefined_vars_never_truncate_or_pollute_from_process_env() {
        let escaped = parse_env_str(
            "PLAIN=abc123\nSECRET=\"ab\\$99xyz\"\nMIXED=\"$PLAIN/\\$PLAIN\"\nLONE=\"fee$\"\n",
            "test.env",
        )
        .expect("escaped and lone dollar must succeed");
        assert_eq!(
            escaped,
            vec![
                ("PLAIN".to_owned(), "abc123".to_owned()),
                ("SECRET".to_owned(), "ab$99xyz".to_owned()),
                ("MIXED".to_owned(), "abc123/$PLAIN".to_owned()),
                ("LONE".to_owned(), "fee$".to_owned()),
            ]
        );

        for raw in [
            "SECRET=\"xy_sec$99xyz\"",
            "SECRET=xy_sec$99xyz",
            "SECRET=\"${UNDEF_SECRET}\"",
            "HOST_LEAK=\"$PATH\"",
        ] {
            let err = parse_env_str(raw, "test.env")
                .expect_err("undefined var or process env reference must fail closed")
                .to_string();
            assert!(err.contains("line 1"), "err={err}");
            assert!(!err.contains("99xyz"), "err={err}");
            assert!(!err.contains("UNDEF_SECRET"), "err={err}");
            assert!(!err.contains("PATH"), "err={err}");
            assert!(!err.contains("xy_sec"), "err={err}");
        }
    }
}

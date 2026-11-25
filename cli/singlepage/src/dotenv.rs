//! Bun loads dotenv files from the working directory into `process.env` before
//! any script code runs (for `bun src/cli.ts` and for compiled binaries alike),
//! so the Bun CLI picks `SINGLEPAGE_APP_TOKEN` / `SINGLEPAGE_DEPLOY_KEY` up from a
//! project's `.env` (init's error message suggests exactly that). This module
//! reproduces that for the variables the CLI reads.
//!
//! Precedence, highest first (checked against Bun 1.4): the real environment
//! (even an empty value), `.env.local` (skipped when NODE_ENV=test),
//! `.env.<NODE_ENV, default development>`, `.env`.
//!
//! Parsing follows Bun's rules as observed: `KEY=value` with optional `export `,
//! `#` starts a comment anywhere in an unquoted value, `"..."`, `'...'` and
//! `` `...` `` quotes may span lines, `\n` is a newline inside double quotes,
//! `$NAME` / `${NAME}` expand (even inside single quotes; unknown names expand
//! to ""), `\$` is a literal `$`, text after a closing quote is ignored.

use std::collections::HashMap;
use std::path::Path;

/// The variables loaded from dotenv files (not including the real environment).
#[derive(Debug, Default, Clone)]
pub struct DotEnv {
    vars: HashMap<String, String>,
}

impl DotEnv {
    /// Load the files Bun would for a process started in `dir`.
    pub fn load(dir: &Path) -> DotEnv {
        let mode = std::env::var("NODE_ENV").unwrap_or_else(|_| "development".into());
        let mut files = Vec::new();
        if mode != "test" {
            files.push(".env.local".to_string());
        }
        files.push(format!(".env.{mode}"));
        files.push(".env".to_string());
        let mut env = DotEnv::default();
        for f in files {
            if let Ok(bytes) = std::fs::read(dir.join(f)) {
                let text = String::from_utf8_lossy(&bytes);
                for (k, v) in parse(&text, |name| env.lookup(name)) {
                    env.vars.entry(k).or_insert(v);
                }
            }
        }
        env
    }

    fn lookup(&self, name: &str) -> Option<String> {
        std::env::var(name)
            .ok()
            .or_else(|| self.vars.get(name).cloned())
    }

    /// `process.env[name]`: the real environment wins, then the dotenv files.
    pub fn var(&self, name: &str) -> Option<String> {
        match std::env::var_os(name) {
            Some(v) => Some(v.to_string_lossy().into_owned()),
            None => self.vars.get(name).cloned(),
        }
    }
}

/// Parse dotenv `text`; `outer` resolves names not defined earlier in the file.
pub fn parse(text: &str, outer: impl Fn(&str) -> Option<String>) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut i = 0;
    while i < text.len() {
        let line_end = text[i..].find('\n').map_or(text.len(), |n| i + n);
        let next_line = |end: usize| text[end..].find('\n').map_or(text.len(), |n| end + n + 1);
        let line = &text[i..line_end];
        let mut next = (line_end + 1).min(text.len());
        let t = line.trim_start();
        let t_start = line_end - t.len();
        if let (false, Some(eq)) = (t.starts_with('#'), t.find('=')) {
            let mut key = t[..eq].trim();
            if let Some(k) = key.strip_prefix("export ") {
                key = k.trim();
            }
            let after_eq = &t[eq + 1..];
            let value_src = after_eq.trim_start();
            let value_at = t_start + eq + 1 + (after_eq.len() - value_src.len());
            let raw = match value_src.chars().next() {
                Some(q @ ('"' | '\'' | '`')) => {
                    // A quoted value may run over several lines, to its closing quote.
                    match text[value_at + 1..].find(q) {
                        Some(n) => {
                            let close = value_at + 1 + n;
                            next = next_line(close);
                            let body = &text[value_at + 1..close];
                            if q == '"' {
                                body.replace("\\n", "\n")
                            } else {
                                body.to_string()
                            }
                        }
                        // No closing quote at all: keep the rest of the line.
                        None => value_src.to_string(),
                    }
                }
                _ => match value_src.find('#') {
                    Some(n) => value_src[..n].trim().to_string(),
                    None => value_src.trim().to_string(),
                },
            };
            if !key.is_empty() {
                let lookup = |name: &str| {
                    out.iter()
                        .rev()
                        .find(|(k, _)| k == name)
                        .map(|(_, v)| v.clone())
                        .or_else(|| outer(name))
                };
                let value = expand(&raw, &lookup);
                out.push((key.to_string(), value));
            }
        }
        i = next;
    }
    out
}

fn expand(s: &str, lookup: &dyn Fn(&str) -> Option<String>) -> String {
    let mut out = String::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && b.get(i + 1) == Some(&b'$') {
            out.push('$');
            i += 2;
            continue;
        }
        if b[i] == b'$' {
            let is_name = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
            if b.get(i + 1) == Some(&b'{') {
                if let Some(end) = s[i + 2..].find('}') {
                    out.push_str(&lookup(&s[i + 2..i + 2 + end]).unwrap_or_default());
                    i += end + 3;
                    continue;
                }
            } else {
                let mut j = i + 1;
                while j < b.len() && is_name(b[j]) {
                    j += 1;
                }
                if j > i + 1 {
                    out.push_str(&lookup(&s[i + 1..j]).unwrap_or_default());
                    i = j;
                    continue;
                }
            }
        }
        let c = s[i..].chars().next().unwrap_or('\0');
        out.push(c);
        i += c.len_utf8();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_like_bun() {
        // Expected values observed from a Bun 1.4 compiled binary.
        let src = r#"T_A=plain value  # comment
T_B="double # not comment" # c
T_C='single $T_A'
T_D=`back`
export T_E=exported
T_F=$T_A-x
T_G=${T_A}y
T_H="line1\nline2"
T_I='a\nb'
  T_J = spaced
T_K=a=b=c
T_L=
T_N=\$escaped
T_P=x#y
T_Q=$HOME_NOPE_X
T_R="${T_A}"
T_O="multi
line"
T_S=after
"#;
        let got: HashMap<_, _> = parse(src, |_| None).into_iter().collect();
        let want = [
            ("T_A", "plain value"),
            ("T_B", "double # not comment"),
            ("T_C", "single plain value"),
            ("T_D", "back"),
            ("T_E", "exported"),
            ("T_F", "plain value-x"),
            ("T_G", "plain valuey"),
            ("T_H", "line1\nline2"),
            ("T_I", "a\\nb"),
            ("T_J", "spaced"),
            ("T_K", "a=b=c"),
            ("T_L", ""),
            ("T_N", "$escaped"),
            ("T_P", "x"),
            ("T_Q", ""),
            ("T_R", "plain value"),
            ("T_O", "multi\nline"),
            ("T_S", "after"),
        ];
        for (k, v) in want {
            assert_eq!(got.get(k).map(String::as_str), Some(v), "{k}");
        }
    }
}

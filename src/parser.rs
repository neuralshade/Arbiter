//! Command parsing for Arbiter.
//!
//! Uses POSIX shell tokenization, extracts `VAR=val` prefixes,
//! `--resources=...` annotations, and detects shell operators (`|`, `>`, `&&`, etc.)
//! that require `/bin/sh -c` execution while still extracting primary binary/args
//! for resource classification.

use std::collections::BTreeMap;

const SHELL_TOKENS: &[&str] = &[
    "|", "||", "&&", ";", ">", ">>", "<", "<<", "2>", "2>>", "&",
];

const REDIR_WRITE_TOKENS: &[&str] = &[">", ">>", "1>", "1>>", "2>", "2>>", "&>", "&>>"];
const REDIR_READ_TOKENS: &[&str] = &["<", "0<"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCommand {
    pub raw: String,
    pub argv: Vec<String>,
    pub exec_argv: Vec<String>,
    pub env_overrides: BTreeMap<String, String>,
    pub primary_bin: String,
    pub args: Vec<String>,
    pub explicit_resources: Option<Vec<String>>,
    pub redirect_reads: Vec<String>,
    pub redirect_writes: Vec<String>,
    pub uses_shell: bool,
    pub is_sudo: bool,
}

fn is_valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn split_env_assign(tok: &str) -> Option<(&str, &str)> {
    let (k, v) = tok.split_once('=')?;
    if is_valid_env_name(k) {
        Some((k, v))
    } else {
        None
    }
}

/// POSIX `shlex.split` equivalent.
pub fn shlex_split(input: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => {
                if in_token {
                    tokens.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            '\'' => {
                in_token = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(ch) => current.push(ch),
                        None => return Err("No closing quotation".to_string()),
                    }
                }
            }
            '"' => {
                in_token = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => {
                            if let Some(&next) = chars.peek() {
                                if matches!(next, '"' | '\\' | '$' | '`') {
                                    current.push(chars.next().unwrap());
                                } else {
                                    current.push('\\');
                                }
                            } else {
                                return Err("No closing quotation".to_string());
                            }
                        }
                        Some(ch) => current.push(ch),
                        None => return Err("No closing quotation".to_string()),
                    }
                }
            }
            '\\' => {
                in_token = true;
                match chars.next() {
                    Some('\n') => {}
                    Some(ch) => current.push(ch),
                    None => return Err("No escaped character".to_string()),
                }
            }
            ch => {
                in_token = true;
                current.push(ch);
            }
        }
    }

    if in_token {
        tokens.push(current);
    }

    Ok(tokens)
}

/// POSIX `shlex.quote` equivalent.
pub fn shlex_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    if s.chars().all(|c| {
        c.is_ascii_alphanumeric() || matches!(c, '_' | '@' | '%' | '+' | '=' | ':' | ',' | '.' | '/' | '-')
    }) {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

/// Punctuation-aware shell lexer (mimics `shlex.shlex(raw, posix=True, punctuation_chars=True)`
/// with `whitespace_split = True` for operator & redirection extraction).
fn lex_with_punctuation(raw: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut chars = raw.chars().peekable();

    let flush_word = |cur: &mut String, toks: &mut Vec<String>| {
        if !cur.is_empty() {
            toks.push(std::mem::take(cur));
        }
    };

    while let Some(c) = chars.next() {
        if c.is_whitespace() {
            flush_word(&mut current, &mut tokens);
            continue;
        }
        match c {
            '\'' => {
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(ch) => current.push(ch),
                        None => return Err("No closing quotation".to_string()),
                    }
                }
            }
            '"' => {
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => {
                            if let Some(&next) = chars.peek() {
                                if matches!(next, '"' | '\\' | '$' | '`') {
                                    current.push(chars.next().unwrap());
                                } else {
                                    current.push('\\');
                                }
                            } else {
                                return Err("No closing quotation".to_string());
                            }
                        }
                        Some(ch) => current.push(ch),
                        None => return Err("No closing quotation".to_string()),
                    }
                }
            }
            '\\' => {
                if let Some(ch) = chars.next() {
                    current.push(ch);
                }
            }
            '|' | '&' | '>' | '<' | ';' => {
                // Handle `1>`, `2>`, `0<` attached right before `>` or `<`
                if matches!(c, '>' | '<') && matches!(current.as_str(), "0" | "1" | "2") {
                    let mut op = std::mem::take(&mut current);
                    op.push(c);
                    if c == '>' && chars.peek() == Some(&'>') {
                        op.push(chars.next().unwrap());
                    }
                    tokens.push(op);
                } else {
                    flush_word(&mut current, &mut tokens);
                    let mut op = String::new();
                    op.push(c);
                    match c {
                        '|' if chars.peek() == Some(&'|') => {
                            op.push(chars.next().unwrap());
                        }
                        '&' if matches!(chars.peek(), Some('&') | Some('>')) => {
                            let next = chars.next().unwrap();
                            op.push(next);
                            if next == '>' && chars.peek() == Some(&'>') {
                                op.push(chars.next().unwrap());
                            }
                        }
                        '>' if chars.peek() == Some(&'>') => {
                            op.push(chars.next().unwrap());
                        }
                        '<' if chars.peek() == Some(&'<') => {
                            op.push(chars.next().unwrap());
                        }
                        _ => {}
                    }
                    tokens.push(op);
                }
            }
            ch => current.push(ch),
        }
    }
    flush_word(&mut current, &mut tokens);
    Ok(tokens)
}

fn extract_redirections(raw: &str) -> (Vec<String>, Vec<String>) {
    let mut reads = Vec::new();
    let mut writes = Vec::new();
    let Ok(tokens) = lex_with_punctuation(raw) else {
        return (reads, writes);
    };

    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i].as_str();
        if REDIR_WRITE_TOKENS.contains(&tok) {
            if let Some(target) = tokens.get(i + 1) {
                if target != "/dev/null" {
                    writes.push(target.clone());
                }
                i += 2;
                continue;
            }
        } else if REDIR_READ_TOKENS.contains(&tok) {
            if let Some(src) = tokens.get(i + 1) {
                if src != "/dev/null" {
                    reads.push(src.clone());
                }
                i += 2;
                continue;
            }
        }
        i += 1;
    }
    (reads, writes)
}

fn has_shell_syntax(raw: &str, tokens: &[String]) -> bool {
    if tokens.iter().any(|t| SHELL_TOKENS.contains(&t.as_str())) {
        return true;
    }
    match lex_with_punctuation(raw) {
        Ok(lex_toks) => lex_toks.iter().any(|t| SHELL_TOKENS.contains(&t.as_str())),
        Err(_) => true,
    }
}

pub fn parse_command(raw: &str) -> Result<ParsedCommand, String> {
    let stripped = raw.trim();
    if stripped.is_empty() {
        return Err("Empty command".to_string());
    }

    let tokens = shlex_split(stripped)
        .map_err(|exc| format!("Invalid shell syntax in command {raw:?}: {exc}"))?;

    if tokens.is_empty() {
        return Err("Empty command".to_string());
    }

    // Extract --resources=... or --resources <val>
    let mut explicit_resources: Option<Vec<String>> = None;
    let mut cleaned_tokens = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let tok = &tokens[i];
        if let Some(val) = tok.strip_prefix("--resources=") {
            let items: Vec<String> = val
                .split(',')
                .map(|r| r.trim().to_string())
                .filter(|r| !r.is_empty())
                .collect();
            explicit_resources.get_or_insert_with(Vec::new).extend(items);
        } else if tok == "--resources" && i + 1 < tokens.len() {
            let val = &tokens[i + 1];
            let items: Vec<String> = val
                .split(',')
                .map(|r| r.trim().to_string())
                .filter(|r| !r.is_empty())
                .collect();
            explicit_resources.get_or_insert_with(Vec::new).extend(items);
            i += 1;
        } else {
            cleaned_tokens.push(tok.clone());
        }
        i += 1;
    }

    if cleaned_tokens.is_empty() {
        return Err(format!("Command {raw:?} has no executable after --resources"));
    }

    // Extract leading VAR=value assignments
    let mut env_overrides = BTreeMap::new();
    let mut idx = 0;
    while idx < cleaned_tokens.len() - 1 {
        if let Some((k, v)) = split_env_assign(&cleaned_tokens[idx]) {
            env_overrides.insert(k.to_string(), v.to_string());
            idx += 1;
        } else {
            break;
        }
    }

    let cmd_tokens: Vec<String> = cleaned_tokens[idx..].to_vec();
    let uses_shell = has_shell_syntax(stripped, &cmd_tokens);
    let (redirect_reads, redirect_writes) = if uses_shell {
        extract_redirections(stripped)
    } else {
        (Vec::new(), Vec::new())
    };

    // Determine primary binary & args for classification (unwrap sudo if present)
    let mut classify_tokens = cmd_tokens.clone();
    let mut is_sudo = false;
    if classify_tokens.first().map(|s| s.as_str()) == Some("sudo") {
        is_sudo = true;
        classify_tokens.remove(0);
        while classify_tokens
            .first()
            .map(|s| s.starts_with('-'))
            .unwrap_or(false)
        {
            let flag = classify_tokens.remove(0);
            if matches!(flag.as_str(), "-u" | "-g" | "-C" | "-p" | "-r" | "-t")
                && !classify_tokens.is_empty()
            {
                classify_tokens.remove(0);
            }
        }
    }

    let primary_bin = classify_tokens
        .first()
        .and_then(|s| s.rsplit('/').next())
        .unwrap_or("")
        .to_string();
    let args = if classify_tokens.len() > 1 {
        classify_tokens[1..].to_vec()
    } else {
        Vec::new()
    };

    let exec_argv = if uses_shell {
        if explicit_resources.is_some() {
            let shell_cmd = cmd_tokens
                .iter()
                .map(|t| shlex_quote(t))
                .collect::<Vec<_>>()
                .join(" ");
            vec!["/bin/sh".to_string(), "-c".to_string(), shell_cmd]
        } else {
            env_overrides.clear();
            vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                stripped.to_string(),
            ]
        }
    } else {
        cmd_tokens.clone()
    };

    Ok(ParsedCommand {
        raw: raw.to_string(),
        argv: cmd_tokens,
        exec_argv,
        env_overrides,
        primary_bin,
        args,
        explicit_resources,
        redirect_reads,
        redirect_writes,
        uses_shell,
        is_sudo,
    })
}

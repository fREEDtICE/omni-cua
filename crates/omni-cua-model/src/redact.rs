/// Redacts exact known secret values, case-insensitive HTTP Bearer tokens, and common API-key
/// prefixes (respecting left token boundaries so benign identifiers like `task-manager` or
/// `desk-dive` are never corrupted).
pub fn redact_secrets(input: &str, exact_secrets: &[&str]) -> String {
    let mut out = input.to_string();
    let mut sorted_secrets: Vec<&str> = exact_secrets
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    // Sort longest-first so overlapping secrets never leave partial prefixes/suffixes unredacted.
    sorted_secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
    for secret in sorted_secrets {
        out = out.replace(secret, "[REDACTED]");
    }

    out = redact_bearer_tokens(&out);

    for prefix in ["sk-proj-", "sk-ant-", "sk-", "ghp_", "github_pat_"] {
        out = redact_prefixed_tokens(&out, prefix);
    }

    out
}

fn is_left_boundary(bytes: &[u8], pos: usize) -> bool {
    if pos == 0 {
        return true;
    }
    let prev = bytes[pos - 1];
    !(prev.is_ascii_alphanumeric() || prev == b'_')
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'+' | b'/' | b'=')
}

fn redact_bearer_tokens(text: &str) -> String {
    let bytes = text.as_bytes();
    let lower = text.to_ascii_lowercase();
    let mut result = String::with_capacity(text.len());
    let mut cursor = 0usize;

    while let Some(rel_pos) = lower[cursor..].find("bearer") {
        let pos = cursor + rel_pos;
        let after_word = pos + "bearer".len();
        if !is_left_boundary(bytes, pos) {
            result.push_str(&text[cursor..after_word]);
            cursor = after_word;
            continue;
        }

        let ws_len = bytes[after_word..]
            .iter()
            .take_while(|b| **b == b' ' || **b == b'\t')
            .count();
        if ws_len == 0 {
            result.push_str(&text[cursor..after_word]);
            cursor = after_word;
            continue;
        }

        let tok_start = after_word + ws_len;
        let tok_len = bytes[tok_start..]
            .iter()
            .take_while(|b| is_token_char(**b))
            .count();
        if tok_len >= 8 {
            result.push_str(&text[cursor..tok_start]);
            result.push_str("[REDACTED]");
            cursor = tok_start + tok_len;
        } else {
            result.push_str(&text[cursor..tok_start]);
            cursor = tok_start;
        }
    }

    result.push_str(&text[cursor..]);
    result
}

fn redact_prefixed_tokens(text: &str, prefix: &str) -> String {
    let bytes = text.as_bytes();
    let mut result = String::with_capacity(text.len());
    let mut cursor = 0usize;

    while let Some(rel_pos) = text[cursor..].find(prefix) {
        let pos = cursor + rel_pos;
        let after_prefix = pos + prefix.len();
        if !is_left_boundary(bytes, pos) {
            result.push_str(&text[cursor..after_prefix]);
            cursor = after_prefix;
            continue;
        }

        let token_len = bytes[after_prefix..]
            .iter()
            .take_while(|b| is_token_char(**b))
            .count();
        if token_len >= 8 {
            result.push_str(&text[cursor..pos]);
            result.push_str("[REDACTED]");
            cursor = after_prefix + token_len;
        } else {
            result.push_str(&text[cursor..after_prefix]);
            cursor = after_prefix;
        }
    }

    result.push_str(&text[cursor..]);
    result
}

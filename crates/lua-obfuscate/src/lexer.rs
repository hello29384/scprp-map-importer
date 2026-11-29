//! A correct-enough Lua 5.x lexer for minification and renaming.
//!
//! Every token captures its exact source text, so the token stream can be
//! re-emitted verbatim. Comments and whitespace are produced as tokens too (the
//! minifier drops them). The lexer is deliberately strict: anything it can't
//! recognise is an error, so we never silently mangle a construct we don't
//! understand.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Identifier or keyword (distinguished via [`is_keyword`]).
    Name,
    /// Numeric literal.
    Number,
    /// Short string (`"..."` / `'...'`) or long string (`[[...]]`).
    Str,
    /// Operator or punctuation.
    Op,
    /// A comment (line or block).
    Comment,
    /// Runs of spaces/tabs/newlines.
    Space,
}

#[derive(Debug, Clone)]
pub struct Token {
    pub kind: Kind,
    /// Exact source text of the token.
    pub text: String,
}

impl Token {
    pub fn new(kind: Kind, text: impl Into<String>) -> Self {
        Token {
            kind,
            text: text.into(),
        }
    }
}

/// Lua reserved words.
pub const KEYWORDS: &[&str] = &[
    "and", "break", "do", "else", "elseif", "end", "false", "for", "function", "goto", "if", "in",
    "local", "nil", "not", "or", "repeat", "return", "then", "true", "until", "while",
];

pub fn is_keyword(s: &str) -> bool {
    KEYWORDS.contains(&s)
}

/// Tokenise Lua source. Returns an error string on malformed input.
pub fn lex(src: &str) -> Result<Vec<Token>, String> {
    let b = src.as_bytes();
    let n = b.len();
    let mut i = 0usize;
    let mut out = Vec::new();

    while i < n {
        let c = b[i];

        // Whitespace.
        if c == b' ' || c == b'\t' || c == b'\r' || c == b'\n' || c == 0x0b || c == 0x0c {
            let start = i;
            while i < n
                && matches!(b[i], b' ' | b'\t' | b'\r' | b'\n' | 0x0b | 0x0c)
            {
                i += 1;
            }
            out.push(Token::new(Kind::Space, &src[start..i]));
            continue;
        }

        // Comments.
        if c == b'-' && i + 1 < n && b[i + 1] == b'-' {
            let start = i;
            i += 2;
            // Long comment?
            if i < n && b[i] == b'[' {
                if let Some((_, end)) = long_bracket(b, i) {
                    i = end;
                    out.push(Token::new(Kind::Comment, &src[start..i]));
                    continue;
                }
            }
            // Line comment to end of line (not including the newline).
            while i < n && b[i] != b'\n' {
                i += 1;
            }
            out.push(Token::new(Kind::Comment, &src[start..i]));
            continue;
        }

        // Long string.
        if c == b'[' {
            if let Some((_, end)) = long_bracket(b, i) {
                out.push(Token::new(Kind::Str, &src[i..end]));
                i = end;
                continue;
            }
            // Otherwise a bare '[' operator.
            out.push(Token::new(Kind::Op, "["));
            i += 1;
            continue;
        }

        // Short string.
        if c == b'"' || c == b'\'' {
            let start = i;
            let quote = c;
            i += 1;
            while i < n {
                let d = b[i];
                if d == b'\\' {
                    // Skip the escaped byte (verbatim capture; we don't decode).
                    i += 2;
                    continue;
                }
                if d == quote {
                    i += 1;
                    break;
                }
                if d == b'\n' {
                    return Err("unterminated short string".into());
                }
                i += 1;
            }
            if i > n {
                return Err("unterminated short string".into());
            }
            out.push(Token::new(Kind::Str, &src[start..i]));
            continue;
        }

        // Number.
        if c.is_ascii_digit() || (c == b'.' && i + 1 < n && b[i + 1].is_ascii_digit()) {
            let start = i;
            let hex = c == b'0' && i + 1 < n && (b[i + 1] == b'x' || b[i + 1] == b'X');
            if hex {
                i += 2;
            }
            let exp_markers: [u8; 2] = if hex { *b"pP" } else { *b"eE" };
            while i < n {
                let d = b[i];
                let is_digit = if hex {
                    d.is_ascii_hexdigit()
                } else {
                    d.is_ascii_digit()
                };
                if is_digit || d == b'.' {
                    i += 1;
                } else if d == exp_markers[0] || d == exp_markers[1] {
                    i += 1;
                    if i < n && (b[i] == b'+' || b[i] == b'-') {
                        i += 1;
                    }
                } else {
                    break;
                }
            }
            out.push(Token::new(Kind::Number, &src[start..i]));
            continue;
        }

        // Name / keyword.
        if c == b'_' || c.is_ascii_alphabetic() {
            let start = i;
            while i < n && (b[i] == b'_' || b[i].is_ascii_alphanumeric()) {
                i += 1;
            }
            out.push(Token::new(Kind::Name, &src[start..i]));
            continue;
        }

        // Operators / punctuation (longest match first).
        const OPS3: [&str; 1] = ["..."];
        const OPS2: [&str; 11] = [
            "==", "~=", "<=", ">=", "..", "::", "//", "<<", ">>", "--", // "--" handled above but keep for safety
            "->",
        ];
        let rest = &src[i..];
        let mut matched: Option<&str> = None;
        for op in OPS3 {
            if rest.starts_with(op) {
                matched = Some(op);
                break;
            }
        }
        if matched.is_none() {
            for op in OPS2 {
                if rest.starts_with(op) {
                    matched = Some(op);
                    break;
                }
            }
        }
        if let Some(op) = matched {
            out.push(Token::new(Kind::Op, op));
            i += op.len();
            continue;
        }

        // Single-character operator/punctuation.
        const SINGLE: &[u8] = b"+-*/%^#&~|<>=(){}[];:,.";
        if SINGLE.contains(&c) {
            out.push(Token::new(Kind::Op, (c as char).to_string()));
            i += 1;
            continue;
        }

        return Err(format!("unexpected byte 0x{c:02x} at offset {i}"));
    }

    Ok(out)
}

/// If a long bracket (`[`, `=`*, `[`) opens at `start`, return
/// `(level, end_index_exclusive)` covering the whole `[[...]]`. Otherwise None.
fn long_bracket(b: &[u8], start: usize) -> Option<(usize, usize)> {
    let n = b.len();
    if start >= n || b[start] != b'[' {
        return None;
    }
    let mut i = start + 1;
    let mut level = 0usize;
    while i < n && b[i] == b'=' {
        level += 1;
        i += 1;
    }
    if i >= n || b[i] != b'[' {
        return None;
    }
    i += 1; // past the second '['
    // Find the matching close: ']' '='*level ']'.
    while i < n {
        if b[i] == b']' {
            let mut j = i + 1;
            let mut lvl = 0usize;
            while j < n && b[j] == b'=' {
                lvl += 1;
                j += 1;
            }
            if lvl == level && j < n && b[j] == b']' {
                return Some((level, j + 1));
            }
        }
        i += 1;
    }
    None
}

/// The token stream with comments and whitespace removed — the "significant"
/// tokens that define the program. Used to prove two sources are equivalent.
pub fn significant(tokens: &[Token]) -> Vec<&Token> {
    tokens
        .iter()
        .filter(|t| t.kind != Kind::Comment && t.kind != Kind::Space)
        .collect()
}

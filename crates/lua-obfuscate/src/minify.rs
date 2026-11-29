//! Whitespace/comment minification.
//!
//! Strategy: lex, drop comments and whitespace, then re-emit the significant
//! tokens inserting a single space only where two adjacent tokens would
//! otherwise merge into a different token. Finally, **re-lex the output and
//! assert its significant token stream is identical to the input's** — this
//! turns "did I insert enough separators?" into a checked invariant, so a
//! spacing bug becomes a hard error instead of broken Lua.

use crate::lexer::{lex, significant, Kind, Token};

/// Minify Lua source. Errors if the input can't be lexed or if the self-check
/// detects that minification changed the token stream (which should never
/// happen).
pub fn minify(src: &str) -> Result<String, String> {
    let tokens = lex(src)?;
    let sig: Vec<Token> = significant(&tokens).into_iter().cloned().collect();
    let out = emit(&sig)?;

    // Self-check: the output must lex back to the same significant tokens.
    let re = lex(&out)?;
    let re_sig = significant(&re);
    if re_sig.len() != sig.len() {
        return Err(format!(
            "minify self-check failed: {} tokens in, {} out",
            sig.len(),
            re_sig.len()
        ));
    }
    for (a, b) in sig.iter().zip(re_sig.iter()) {
        if a.kind != b.kind || a.text != b.text {
            return Err(format!(
                "minify self-check failed: token {:?}({}) became {:?}({})",
                a.kind, a.text, b.kind, b.text
            ));
        }
    }
    Ok(out)
}

/// Wrap output lines once they reach this many bytes. SCP:RP's addon editor
/// stalls for seconds when pasting one very long line.
pub(crate) const LINE_WIDTH: usize = 120;

/// Emit significant tokens with minimal separators, wrapping lines at
/// [`LINE_WIDTH`] (a line break separates tokens just like a space).
pub(crate) fn emit(sig: &[Token]) -> Result<String, String> {
    let mut out = String::new();
    let mut line_start = 0;
    let mut prev: Option<&Token> = None;
    for t in sig {
        if let Some(p) = prev {
            if out.len() - line_start >= LINE_WIDTH && can_break_before(t) {
                out.push('\n');
                line_start = out.len();
            } else if needs_space(p, t) {
                out.push(' ');
            }
        }
        out.push_str(&t.text);
        prev = Some(t);
    }
    out.push('\n');
    Ok(out)
}

/// Whether a line break may go right before `t`. Luau rejects a line starting
/// with `(` after an expression as ambiguous (call or new statement?), and `{`,
/// `[` and strings can continue a call or index too, so never break before
/// those.
fn can_break_before(t: &Token) -> bool {
    !(t.kind == Kind::Str || matches!(t.text.as_str(), "(" | "{" | "["))
}

fn is_word(t: &Token) -> bool {
    matches!(t.kind, Kind::Name | Kind::Number)
}

/// Whether `a` immediately followed by `b` would lex differently than the two
/// separate tokens.
fn needs_space(a: &Token, b: &Token) -> bool {
    // Two word-like tokens (name/keyword/number) always need separating.
    if is_word(a) && is_word(b) {
        return true;
    }

    // A number followed by anything starting with '.' could extend the number
    // or form an unexpected token (e.g. `1` `..`).
    if a.kind == Kind::Number && b.text.starts_with('.') {
        return true;
    }

    // Operator/punctuation adjacencies that would merge into a longer token.
    let bf = b.text.as_bytes().first().copied();
    let starts = |ch: u8| bf == Some(ch);
    match a.text.as_str() {
        "-" if starts(b'-') => true,  // would become a comment `--`
        "/" if starts(b'/') => true,  // `//`
        "~" if starts(b'=') => true,  // `~=`
        "<" if starts(b'<') || starts(b'=') => true, // `<<`, `<=`
        ">" if starts(b'>') || starts(b'=') => true, // `>>`, `>=`
        "=" if starts(b'=') => true,  // `==`
        "." if starts(b'.') => true,  // `..` / `...`
        ".." if starts(b'.') => true, // `...`
        ":" if starts(b':') => true,  // `::`
        "[" if starts(b'[') => true,  // `[[` long string
        _ => false,
    }
}

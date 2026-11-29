//! Local-variable renaming (obfuscation) plus a few token-level size wins.
//!
//! Every local gets the shortest name that is safe for it: names are handed
//! out most-referenced first, and a name is reused by another local whenever
//! neither can shadow a reference to the other. Globals keep their names and
//! are never handed out, so no global can be captured by a renamed local.
//!
//! Also drops redundant `;` and `= nil` initialisers and shortens `0.5` to
//! `.5`.
//!
//! Like [`crate::minify`], this is self-checking: the output is re-parsed and
//! every name must resolve to the corresponding local (or the same global) as
//! in the input. Any mismatch is an error, so callers can fall back to
//! minify-only.

use crate::lexer::{is_keyword, lex, significant, Kind, Token};
use crate::minify::emit;
use crate::parse::{analyze, Analysis};
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

/// Never handed out as replacement names: `self` (implicit method parameter),
/// `_ENV` (would change global lookup in Lua 5.2+) and Luau's contextual
/// keywords.
const RESERVED: &[&str] = &["self", "_ENV", "_G", "continue", "export", "type", "typeof"];

pub fn rename_locals(src: &str) -> Result<String, String> {
    let tokens = lex(src)?;
    let sig: Vec<Token> = significant(&tokens).into_iter().cloned().collect();
    let a = analyze(&sig)?;
    let names = assign_names(&a);

    let mut out = Vec::with_capacity(sig.len());
    // For each output token, the input token it came from (None if inserted).
    let mut origin = Vec::with_capacity(sig.len());
    for (i, t) in sig.iter().enumerate() {
        if a.semi_before.contains(&i) {
            out.push(Token::new(Kind::Op, ";"));
            origin.push(None);
        }
        if a.drop.contains(&i) {
            continue;
        }
        out.push(match (a.binding[i], t.kind) {
            (Some(d), _) => Token::new(Kind::Name, names[d].clone()),
            (None, Kind::Number) => Token::new(Kind::Number, shorten_number(&t.text)),
            _ => t.clone(),
        });
        origin.push(Some(i));
    }

    let text = emit(&out)?;
    verify(&a, &out, &origin, &text)?;
    Ok(text)
}

/// Re-lex and re-parse the output and check every name binds exactly as in the
/// input: locals map one-to-one onto locals, globals stay globals.
fn verify(a: &Analysis, out: &[Token], origin: &[Option<usize>], text: &str) -> Result<(), String> {
    let re: Vec<Token> = significant(&lex(text)?).into_iter().cloned().collect();
    if re.len() != out.len() || re.iter().zip(out).any(|(x, y)| x.kind != y.kind || x.text != y.text) {
        return Err("rename self-check failed: output re-lexes differently".into());
    }
    let b = analyze(&re)?;
    let mut fwd = HashMap::new();
    let mut back = HashMap::new();
    for (j, o) in origin.iter().enumerate() {
        let Some(i) = *o else { continue };
        let ok = match (a.binding[i], b.binding[j]) {
            (None, None) => true,
            (Some(x), Some(y)) => *fwd.entry(x).or_insert(y) == y && *back.entry(y).or_insert(x) == x,
            _ => false,
        };
        if !ok {
            return Err(format!(
                "rename self-check failed: `{}` became `{}` and binds differently",
                re[j].text, out[j].text
            ));
        }
    }
    Ok(())
}

fn assign_names(a: &Analysis) -> Vec<String> {
    let taken: HashSet<&str> = a
        .globals
        .iter()
        .map(String::as_str)
        .chain(RESERVED.iter().copied())
        .collect();
    let mut names = vec![String::new(); a.decls.len()];
    let mut holders: HashMap<String, Vec<usize>> = HashMap::new();
    // Most-used first so they get the shortest names; the stable sort keeps
    // declaration order among ties.
    let mut order: Vec<usize> = (0..a.decls.len()).collect();
    order.sort_by_key(|&d| Reverse(a.decls[d].refs.len() + a.decls[d].writes.len()));
    for d in order {
        if a.decls[d].implicit {
            names[d] = "self".into();
            continue;
        }
        let name = (0..)
            .map(short_name)
            .find(|n| {
                !is_keyword(n)
                    && !taken.contains(n.as_str())
                    && holders
                        .get(n)
                        .is_none_or(|hs| hs.iter().all(|&e| !conflicts(a, d, e)))
            })
            .expect("name candidates are unbounded");
        holders.entry(name.clone()).or_default().push(d);
        names[d] = name;
    }
    names
}

/// Whether locals `d` and `e` can't share a name: one of them is visible at a
/// reference to the other and would shadow it (declared later).
fn conflicts(a: &Analysis, d: usize, e: usize) -> bool {
    // An assigned local owns its short name. Reusing it for a later local
    // makes a write such as `kind = "Frame"` and a new `local el` share one
    // spelling, hiding which variable the write belongs to.
    if !a.decls[d].writes.is_empty() || !a.decls[e].writes.is_empty() {
        return true;
    }
    let shadows = |inner: usize, outer: usize| {
        let (i, o) = (&a.decls[inner], &a.decls[outer]);
        (i.vis_start, inner) > (o.vis_start, outer)
            && o.refs.iter().any(|&r| i.vis_start <= r && r < i.vis_end)
    };
    shadows(d, e) || shadows(e, d)
}

/// The `k`th identifier in shortlex order: a..Z, _, then aa, ba, ...
fn short_name(mut k: usize) -> String {
    const FIRST: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ_";
    const REST: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ_0123456789";
    let mut s = String::new();
    s.push(FIRST[k % FIRST.len()] as char);
    k /= FIRST.len();
    while k > 0 {
        k -= 1;
        s.push(REST[k % REST.len()] as char);
        k /= REST.len();
    }
    s
}

/// `0.25` → `.25` (same value, one byte shorter).
fn shorten_number(s: &str) -> String {
    match s.strip_prefix("0.") {
        Some(rest) if rest.starts_with(|c: char| c.is_ascii_digit()) => format!(".{rest}"),
        _ => s.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assignment_sequence_keeps_the_converted_kind_for_the_new_local() {
        let src = r#"
local function createElement(result, parent, e)
  local kind = e[1]
  if kind == "TextLabel" or kind == "TextButton" then kind = "Frame" end
  local el = Instance.new(kind, parent)
  result.object = el
  styleElement(el, e, false)
  addElements(el, e[15])
end
"#;
        let out = rename_locals(src).expect("rename");
        // `kind` is assigned, so it keeps its own name (`a`); the new `el`
        // gets a different name (`c`) and its initializer still reads `a`.
        assert_eq!(
            out,
            "local function b(d,c,b)local a=b[1]if a==\"TextLabel\"or a==\"TextButton\"then a=\"Frame\"end local c=Instance.new(a,c)d.object\n=c styleElement(c,b,false)addElements(c,b[15])end\n"
        );
    }

    #[test]
    fn write_after_a_later_declaration_keeps_the_written_local_distinct() {
        // Without tracking writes, `x = y` could be given y's name and would
        // then assign to the wrong local.
        let out = rename_locals("local x = 1 local y = 2 x = y print(x, y)").unwrap();
        assert_eq!(out, "local a=1 local b=2 a=b print(a,b)\n");
    }

    #[test]
    fn short_names_are_unique_and_short() {
        let names: Vec<String> = (0..53 + 53 * 63).map(short_name).collect();
        assert_eq!(names[0], "a");
        assert_eq!(names[52], "_");
        assert!(names[53..].iter().all(|n| n.len() == 2));
        assert_eq!(names.iter().collect::<HashSet<_>>().len(), names.len());
    }

    #[test]
    fn keeps_globals_and_fields() {
        let out = rename_locals("local count = 0 print(count, x.count, {count = count})").unwrap();
        assert_eq!(out, "local a=0 print(a,x.count,{count=a})\n");
    }

    #[test]
    fn never_captures_a_global() {
        // `a` is a global, so the local may not be renamed to it.
        let out = rename_locals("local value = 1 print(a, value)").unwrap();
        assert_eq!(out, "local b=1 print(a,b)\n");
    }

    #[test]
    fn local_initialised_from_shadowed_outer() {
        let out = rename_locals("local x = 1 do local x = x + 1 print(x) end print(x)").unwrap();
        // The inner `x` may reuse `a`: the outer is only read before it's
        // visible and after its scope ends.
        assert_eq!(out, "local a=1 do local a=a+1 print(a)end print(a)\n");
    }

    #[test]
    fn reuses_names_across_disjoint_scopes() {
        let src = "local function f(alpha) return alpha end \
                   local function g(beta) return beta end print(f(1), g(2))";
        let out = rename_locals(src).unwrap();
        assert_eq!(
            out,
            "local function a(a)return a end local function b(a)return a end print(a(1),b(2))\n"
        );
    }

    #[test]
    fn inner_local_does_not_shadow_outer_use() {
        let src = "local outer = 1 local function f() local inner = 2 return outer + inner end";
        let out = rename_locals(src).unwrap();
        assert_eq!(out, "local a=1 local function b()local b=2 return a+b end\n");
    }

    #[test]
    fn method_self_is_kept() {
        let out = rename_locals("local t = {} function t:get(key) return self[key] end").unwrap();
        assert_eq!(out, "local a={}function a:get(a)return self[a]end\n");
    }

    #[test]
    fn drops_redundant_tokens() {
        let out = rename_locals("local a, b = nil, nil; f(a, b, 0.5); return;").unwrap();
        assert_eq!(out, "local a,b f(a,b,.5)return\n");
    }

    #[test]
    fn separates_paren_statements() {
        assert_eq!(rename_locals("local x = 1\n(g)()").unwrap(), "local a=1;(g)()\n");
        assert_eq!(rename_locals("local x = f;\n(g)()").unwrap(), "local a=f;(g)()\n");
    }

    #[test]
    fn rejects_unsupported_syntax() {
        assert!(rename_locals("local x = 1 x += 1").is_err());
        assert!(rename_locals("local x: number = 1").is_err());
    }

    #[test]
    fn repeat_until_sees_body_locals() {
        let out = rename_locals("repeat local done = f() until done").unwrap();
        assert_eq!(out, "repeat local a=f()until a\n");
    }
}

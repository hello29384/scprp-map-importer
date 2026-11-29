//! Minify and obfuscate the SCP:RP HTTP map-loader addon before it is handed to
//! a user.
//!
//! The pipeline is: fill the template placeholders with the map's URL, token
//! and sign texts (as proper Lua string literals), rename locals to short
//! names, then minify.
//! Both passes are self-validating (see [`rename::rename_locals`] and
//! [`minify::minify`]).

mod lexer;
mod minify;
mod parse;
mod rename;

pub use minify::minify;
pub use rename::rename_locals;

/// Fill the addon template's `@@URL@@` / `@@TOKEN@@` placeholders with Lua
/// string literals, `@@HAS_SIGNS@@` with a boolean literal, and `@@SIGNS@@`
/// with `signs`, a Lua table expression the caller builds (its strings must
/// already be quoted with [`lua_quote`]).
///
/// `has_signs` is the compile-time choice made when the map was uploaded:
/// false for a no-text addon. The loader then skips every cosmetic `Name`
/// write, leaving only its own recovery metadata names. Debug output and
/// explicit status are untouched. Signs go in last so text inside them that
/// looks like a placeholder is never expanded.
pub fn fill_template(
    template: &str,
    base_url: &str,
    token: &str,
    signs: &str,
    has_signs: bool,
) -> String {
    let url = lua_quote(base_url);
    let credential = lua_quote(token);
    let flag = if has_signs { "true" } else { "false" };

    // One pass over the template: an inserted value is appended verbatim and
    // never rescanned, so sign text containing "@@TOKEN@@" (or any other
    // placeholder) survives exactly as baked.
    let mut out = String::with_capacity(template.len() + signs.len() + url.len() + credential.len());
    let mut rest = template;
    while let Some(start) = rest.find("@@") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find("@@") else {
            out.push_str(&rest[start..]);
            return out;
        };
        let key = &after[..end];
        let value = match key {
            "URL" => url.as_str(),
            "TOKEN" => credential.as_str(),
            "HAS_SIGNS" => flag,
            "SIGNS" => signs,
            _ => {
                out.push_str("@@");
                out.push_str(key);
                out.push_str("@@");
                rest = &after[end + 2..];
                continue;
            }
        };
        out.push_str(value);
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    out
}

/// Produce the delivered addon: fill placeholders, rename locals, then minify.
/// Renaming is skipped automatically if it can't be proven safe, so this always
/// returns working Lua (see [`rename::rename_locals`]).
pub fn build_addon(
    template: &str,
    base_url: &str,
    token: &str,
    signs: &str,
    has_signs: bool,
) -> Result<String, String> {
    let filled = fill_template(template, base_url, token, signs, has_signs);
    let renamed = rename_locals(&filled).unwrap_or(filled);
    minify(&renamed)
}

/// Base of the Lua string literal used as a stand-in for `@@SIGNS@@` while the
/// template is obfuscated. A nonce is added so the sentinel can be made unique
/// against the URL, token and template actually being filled.
const LATE_SIGNS_SENTINEL_PREFIX: &str = "__SCPRP_LATE_SIGNS_";

/// Fill and obfuscate the template with a unique sign sentinel, returning both
/// the sentinel and the minified template.
///
/// A fixed sentinel would collide when a URL or token happened to equal it:
/// `find` would then hit the secret instead of the `SIGNS` slot, replacing the
/// URL/token with the sign table. Try successive nonces until the sentinel
/// occurs exactly once in the filled template *and* after obfuscation. A
/// longer sentinel is tried each time, so this terminates even for a URL that
/// contains an earlier sentinel as a substring.
fn late_signs_template(
    template: &str,
    base_url: &str,
    token: &str,
    has_signs: bool,
) -> Result<(String, String), String> {
    for nonce in 0.. {
        let sentinel = format!("\"{LATE_SIGNS_SENTINEL_PREFIX}{nonce}__\"");
        let filled = fill_template(template, base_url, token, &sentinel, has_signs);
        if filled.matches(&sentinel).count() != 1 {
            continue;
        }
        let renamed = rename_locals(&filled).unwrap_or(filled);
        let minified = minify(&renamed)?;
        if minified.matches(&sentinel).count() == 1 {
            return Ok((sentinel, minified));
        }
    }
    unreachable!("a sentinel longer than every inserted value cannot collide")
}

/// Produce an addon without running rename/minify over the sign payload.
///
/// Sign text can be megabytes; feeding it through the lexer/parser makes
/// several full-size copies (tokens, clones, re-lex), which is the dominant
/// peak memory of [`build_addon`]. The sign table contains no local names and
/// no whitespace-sensitive tokens — it is literals and punctuation — so it is
/// safe to obfuscate the template with a string sentinel in its place and
/// splice the table in afterwards. The splice is the last step, so sign text
/// that looks like a placeholder is never expanded, exactly as in
/// [`fill_template`].
pub fn build_addon_late_signs(
    template: &str,
    base_url: &str,
    token: &str,
    signs: String,
    has_signs: bool,
) -> Result<String, String> {
    let (sentinel, minified) = late_signs_template(template, base_url, token, has_signs)?;
    let pos = minified
        .find(&sentinel)
        .ok_or_else(|| "sign sentinel did not survive obfuscation".to_string())?;
    let head = &minified[..pos];
    let tail = &minified[pos + sentinel.len()..];
    // Grow the sign buffer in place: the final script is the biggest thing we
    // must hold, so it becomes the only full-size allocation here.
    let mut out = signs;
    out.reserve(head.len() + tail.len());
    out.insert_str(0, head);
    out.push_str(tail);
    Ok(out)
}

/// Minify-only variant (no renaming) — guaranteed token-preserving.
pub fn build_addon_minify_only(
    template: &str,
    base_url: &str,
    token: &str,
    signs: &str,
    has_signs: bool,
) -> Result<String, String> {
    minify(&fill_template(template, base_url, token, signs, has_signs))
}

/// Encode a string as a double-quoted Lua string literal, appending to `out`
/// so a large text need not be copied through a temporary literal.
pub fn lua_quote_into(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            // Three digits, so a following digit can't extend the escape.
            c if (c as u32) < 0x20 || (c as u32) == 0x7f => {
                out.push_str(&format!("\\{:03}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Encode a string as a double-quoted Lua string literal.
pub fn lua_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    lua_quote_into(&mut out, s);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEMPLATE: &str = include_str!("../../bot/assets/HttpMapLoader.lua.in");

    #[test]
    fn addon_template_renames() {
        let url = "https://example.com";
        let token = "0123456789abcdef";
        let signs = r#"{[2]={{"SurfaceGui",{{"TextLabel","say \"hi\"\n@@TOKEN@@"}}}}}"#;
        let filled = fill_template(TEMPLATE, url, token, signs, true);
        assert!(!filled.contains("@@SIGNS@@"));
        assert!(!filled.contains("@@HAS_SIGNS@@"));
        assert!(filled.contains("local HAS_SIGNS = true"));
        // Must not silently fall back to minify-only.
        let renamed = rename_locals(&filled).expect("template should rename");
        let built = build_addon(TEMPLATE, url, token, signs, true).unwrap();
        assert_eq!(built, renamed);
        let plain = build_addon_minify_only(TEMPLATE, url, token, signs, true).unwrap();
        assert!(built.len() < plain.len());
        assert!(!built.contains("generation"));
        assert!(built.contains(&lua_quote(token)));
        // Signs go in as-is: a placeholder inside a text isn't expanded.
        assert!(built.contains(r#""say \"hi\"\n@@TOKEN@@""#));
        // Wrapped into short lines, never breaking where Luau would misparse.
        assert!(built.lines().count() > 10);
        for line in built.lines() {
            assert!(line.len() < minify::LINE_WIDTH + 80, "long line: {line}");
            assert!(!line.starts_with(['(', '{', '[', '"', '\'']), "bad break: {line}");
        }
    }

    #[test]
    fn generated_addon_converts_text_classes_with_distinct_locals() {
        let built = build_addon(TEMPLATE, "https://example.com", "token", "{}", true).unwrap();
        let at = built.find("\"TextButton\"").expect("conversion in built addon");
        // The addon wraps long lines, so the conversion and the constructor
        // it feeds can straddle a break. Search a window wide enough to hold
        // both instead of assuming they sit within a fixed distance.
        let chunk = &built[at.saturating_sub(200)..(at + 400).min(built.len())];
        // `if fa=="TextLabel"or fa=="TextButton"then fa="Frame"end local h=
        // Instance.new(fa,h)`: the converted class name is read by the
        // constructor, and the element being created has a different name.
        let frame = chunk.find("=\"Frame\"").expect("Frame conversion");
        let written = chunk[..frame]
            .rsplit("then ")
            .next()
            .expect("assignment to the converted name")
            .trim();
        let after = &chunk[frame..];
        let new_local = after[..after.find("=Instance.new(").expect("constructor")]
            .rsplit("local ")
            .next()
            .expect("new local")
            .trim();
        assert!(!written.is_empty() && !new_local.is_empty(), "chunk: {chunk}");
        assert_ne!(written, new_local, "converted name was reused: {chunk}");
        // The addon wraps at LINE_WIDTH, so `Instance.new(` and its argument
        // can land on different lines. Compare the code with the wrapping
        // removed: this asserts the constructor reads the converted name and
        // is indifferent to where the builder chose to break.
        let unwrapped: String = after.chars().filter(|c| *c != '\n').collect();
        assert!(
            unwrapped.contains(&format!("Instance.new({written},")),
            "constructor did not use the converted name: {chunk}"
        );
    }

    #[test]
    fn an_empty_sign_table_still_builds_a_working_addon() {
        // Addons built with sign text removed fill @@SIGNS@@ with "{}": the
        // startup loop then does nothing and the loader draws the rows itself.
        let built = build_addon(TEMPLATE, "https://example.com", "token123", "{}", false).unwrap();
        assert!(!built.contains("@@SIGNS@@"));
        assert!(!built.contains("@@HAS_SIGNS@@"));
        assert!(built.contains(&lua_quote("https://example.com")));
        assert!(built.contains(&lua_quote("token123")));
        assert!(built.len() > 1000);
        // The no-text flag is a literal in the delivered script, and every
        // cosmetic Name assignment is wrapped in it. Debug/status are not.
        let filled = fill_template(TEMPLATE, "https://example.com", "token123", "{}", false);
        assert!(filled.contains("local HAS_SIGNS = false"));
        for gate in [
            "if HAS_SIGNS then p.Name = a[1] end",
            "if HAS_SIGNS then group.Name = g[2] end",
            "if HAS_SIGNS then light.Name = l[2] end",
            "if HAS_SIGNS then decal.Name = d[2] end",
            "if HAS_SIGNS then gui.Name = g[1] end",
            "if HAS_SIGNS then el.Name = e[2] end",
            // The decal GUI canvas was the same class of bug as the Decal:
            // its name comes from the map and must be gated too.
            "if HAS_SIGNS then gui.Name = \"DecalGui\" end",
            "if HAS_SIGNS then image.Name = d[2] end",
        ] {
            assert!(filled.contains(gate), "missing no-text gate: {gate}");
        }
        assert!(filled.contains("error(\"parts \" .. spell(cursor)"), "debug error was removed");
        assert!(filled.contains("task.spawn(showNotice, player, tostring(amount))"), "status notice was removed");
    }

    #[test]
    fn placeholder_text_inside_signs_is_never_expanded() {
        // Sign text is baked user data: it may legitimately contain the exact
        // spellings of the template's placeholders. A sequential replace pass
        // would corrupt it; substitution must be a single pass.
        let signs = r#"{[1]={{"SurfaceGui",{{"TextLabel","@@URL@@ @@TOKEN@@ @@HAS_SIGNS@@ @@SIGNS@@"}}}}}"#;
        let url = "https://example.com";
        let token = "secret-token";
        let filled = fill_template(TEMPLATE, url, token, signs, false);
        assert!(filled.contains("local HAS_SIGNS = false"));
        assert!(filled.contains(&lua_quote(url)));
        assert!(filled.contains(&lua_quote(token)));
        let baked = "@@URL@@ @@TOKEN@@ @@HAS_SIGNS@@ @@SIGNS@@";
        assert_eq!(filled.matches(baked).count(), 1, "sign text was mangled: {filled}");
        for placeholder in ["@@URL@@", "@@TOKEN@@", "@@HAS_SIGNS@@"] {
            assert_eq!(filled.matches(placeholder).count(), 1, "{placeholder} was expanded");
        }
        let built = build_addon(TEMPLATE, url, token, signs, false).unwrap();
        assert!(built.contains(baked), "generated addon lost the baked text");
        // Only the baked copy remains: the template's own placeholders were
        // each replaced exactly once, and nothing inside signs was rescanned.
        assert_eq!(built.matches(baked).count(), 1, "generated addon duplicated sign text");
        for placeholder in ["@@URL@@", "@@TOKEN@@", "@@HAS_SIGNS@@", "@@SIGNS@@"] {
            assert_eq!(built.matches(placeholder).count(), 1, "{placeholder} was not single-pass");
        }
        // Debug diagnostics remain available in a no-text addon.
        assert!(built.contains("mapdebug"));
        assert!(built.contains("parts "));
    }

    #[test]
    fn quoting() {
        assert_eq!(lua_quote("a\"b\\c\n"), r#""a\"b\\c\n""#);
        assert_eq!(lua_quote("\u{1}2"), r#""\0012""#);
        let mut out = String::from("prefix");
        lua_quote_into(&mut out, "a\"b\\c\n");
        assert_eq!(out, r#"prefix"a\"b\\c\n""#);
    }

    #[test]
    fn late_sign_insertion_matches_the_normal_pipeline_without_the_payload() {
        // With the sentinel itself as the payload, both builders must produce
        // byte-identical addons: the only difference between them is when the
        // sign expression is spliced in.
        let url = "https://example.com";
        let token = "token123";
        let (sentinel, _) = late_signs_template(TEMPLATE, url, token, true).unwrap();
        let normal = build_addon(TEMPLATE, url, token, &sentinel, true).unwrap();
        let late = build_addon_late_signs(TEMPLATE, url, token, sentinel.clone(), true).unwrap();
        assert_eq!(late, normal);
        assert!(!late.contains("@@SIGNS@@"));
        assert!(!late.contains("@@HAS_SIGNS@@"));
        assert!(late.contains(&lua_quote(token)));
        crate::lexer::lex(&late).expect("late-built addon must lex as Lua");
    }

    #[test]
    fn late_sign_insertion_keeps_baked_text_verbatim() {
        let signs = r#"{__mapid="m",[1]={{"SurfaceGui",{{"TextLabel","say \"hi\"\n@@TOKEN@@"}}}}}"#;
        let built = build_addon_late_signs(
            TEMPLATE,
            "https://example.com",
            "token123",
            signs.to_string(),
            true,
        )
        .unwrap();
        assert!(built.contains(signs), "sign table was altered: {built}");
        assert_eq!(built.matches("@@TOKEN@@").count(), 1, "placeholder was expanded");
        let (sentinel, _) = late_signs_template(TEMPLATE, "https://example.com", "token123", true).unwrap();
        assert!(!built.contains(&sentinel), "sentinel was left behind");
        // Inserting after obfuscation must not add anything the lexer rejects.
        crate::lexer::lex(&built).expect("late-built addon must lex as Lua");
    }

    #[test]
    fn late_sign_insertion_survives_a_failed_rename() {
        // `rename_locals` is allowed to fall back to minify-only; the sentinel
        // must still be findable in that path too.
        let signs = "{__mapid=\"m\",[1]={{}}}".to_string();
        let built = build_addon_late_signs(TEMPLATE, "https://example.com", "t", signs.clone(), false).unwrap();
        let (sentinel, _) = late_signs_template(TEMPLATE, "https://example.com", "t", false).unwrap();
        assert!(built.contains(&signs));
        assert!(!built.contains(&sentinel));
    }

    #[test]
    fn late_sign_insertion_does_not_hijack_a_secret_that_looks_like_the_sentinel() {
        // A URL or token equal to (or containing) the default sentinel must
        // not be spliced over: only the SIGNS slot may be replaced.
        let token = "__SCPRP_LATE_SIGNS_0__";
        for url in [
            "__SCPRP_LATE_SIGNS_0__",
            "https://example.test/a/__SCPRP_LATE_SIGNS_0__/b",
        ] {
            let signs = String::from("{__mapid=\"m\",[1]={{\"TextLabel\",\"HI\"}}}");
            let built = build_addon_late_signs(TEMPLATE, url, token, signs.clone(), true).unwrap();
            assert!(built.contains(&lua_quote(url)), "URL literal was replaced: {built}");
            assert!(built.contains(&lua_quote(token)), "token literal was replaced: {built}");
            assert!(built.contains(&signs), "sign table was not spliced: {built}");
            let (sentinel, _) = late_signs_template(TEMPLATE, url, token, true).unwrap();
            assert!(!built.contains(&sentinel), "chosen sentinel was left behind");
            crate::lexer::lex(&built).expect("late-built addon must lex as Lua");
        }
    }

    #[test]
    fn late_sign_insertion_keeps_sign_text_that_looks_like_the_sentinel() {
        // Sign content is inserted last, so even text that spells the sentinel
        // — exactly, not just as a substring — must survive byte-for-byte.
        let embedded = "text __SCPRP_LATE_SIGNS_0__ and @@TOKEN@@";
        let exact = "__SCPRP_LATE_SIGNS_0__";
        let signs = String::from("{__mapid=\"m\",[1]={\"TextLabel\",")
            + &lua_quote(embedded)
            + ",[2]={\"TextLabel\","
            + &lua_quote(exact)
            + "}}";
        let built = build_addon_late_signs(
            TEMPLATE,
            "https://example.com",
            "token123",
            signs.clone(),
            true,
        )
        .unwrap();
        assert!(built.contains(&signs), "sign text was altered: {built}");
        assert!(built.contains(&lua_quote(embedded)), "sentinel-looking text was lost");
        assert!(built.contains(&lua_quote(exact)), "exact sentinel text was lost");
        let (sentinel, _) = late_signs_template(TEMPLATE, "https://example.com", "token123", true).unwrap();
        assert_eq!(lua_quote(exact), sentinel, "test setup: sign text equals the placeholder");
        // The only remaining copy is the one that came from sign data; the
        // placeholder itself was spliced out.
        assert_eq!(built.matches(&sentinel).count(), 1, "sentinel placeholder survived");
        crate::lexer::lex(&built).expect("late-built addon must lex as Lua");
    }
}

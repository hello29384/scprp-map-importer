//! A map's signs (parts with SurfaceGuis), for baking into its addon script.
//!
//! SCP:RP only displays TextLabel text set while an addon starts up, on a GUI
//! attached to a part; text set during `!mapload` shows as "Label". So the
//! addon builds every sign part, GUIs and text included, at startup from this
//! table, and the loader skips those rows when it loads the map.

use serde_json::Value;

/// The map's signs: each row that has SurfaceGuis (field 16), with its row
/// number (1-based, the loader's part index). Stored as `signs.json`.
pub fn sign_rows(items: &[Value]) -> Vec<(usize, Value)> {
    items
        .iter()
        .enumerate()
        .filter(|(_, row)| row.get(16).and_then(Value::as_array).is_some_and(|guis| !guis.is_empty()))
        .map(|(i, row)| (i + 1, row.clone()))
        .collect()
}

/// A Lua table constructor mapping each sign's row number to its whole row.
/// Kept as the reference builder for the incremental writer's tests.
#[allow(dead_code)]
pub fn signs_lua(signs: &[(usize, Value)]) -> String {
    let entries: Vec<String> = signs.iter().map(|(n, row)| format!("[{n}]={}", lua(row))).collect();
    format!("{{{}}}", entries.join(","))
}

/// A JSON value as a Lua expression, appended to `out`.
///
/// The recursive form lets callers build a sign table a row at a time instead
/// of materialising a string per row and joining them all.
pub(crate) fn lua_into(out: &mut String, value: &Value) {
    match value {
        Value::Null => out.push_str("nil"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => lua_obfuscate::lua_quote_into(out, s),
        Value::Array(a) => {
            out.push('{');
            for (i, v) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                lua_into(out, v);
            }
            out.push('}');
        }
        Value::Object(o) => {
            out.push('{');
            for (i, (k, v)) in o.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push('[');
                lua_obfuscate::lua_quote_into(out, k);
                out.push_str("]=");
                lua_into(out, v);
            }
            out.push('}');
        }
    }
}

/// A JSON value as a Lua expression (reference form for the tests).
#[allow(dead_code)]
fn lua(value: &Value) -> String {
    let mut out = String::new();
    lua_into(&mut out, value);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn keys_guis_by_row_number() {
        let mut plain = vec![json!(null); 16];
        plain.push(json!([]));
        let mut sign = vec![json!("Board"); 16];
        sign.push(json!([["SurfaceGui", "Front", [1.5, 2], true, [["TextLabel", "say \"hi\""]]]]));
        let items = [Value::Array(plain), Value::Array(sign)];
        let lua = signs_lua(&sign_rows(&items));
        assert!(lua.starts_with(r#"{[2]={"Board","Board","#), "{lua}");
        assert!(lua.ends_with(r#"{{"SurfaceGui","Front",{1.5,2},true,{{"TextLabel","say \"hi\""}}}}}}"#), "{lua}");
        // Old 14-field rows: no signs.
        assert_eq!(signs_lua(&sign_rows(&[Value::Array(vec![json!(null); 14])])), "{}");
    }

    #[test]
    fn lua_into_writes_objects_numbers_and_bools_like_the_old_builder() {
        // Signs can carry object-valued fields (e.g. MaterialService maps);
        // the incremental writer must spell them exactly as before.
        let row = json!([
            "SignBoard", true, 1.5, null,
            {"a key": [1, "line\nbreak", false]}
        ]);
        let mut out = String::new();
        lua_into(&mut out, &row);
        assert_eq!(
            out,
            r#"{"SignBoard",true,1.5,nil,{["a key"]={1,"line\nbreak",false}}}"#
        );
    }
}

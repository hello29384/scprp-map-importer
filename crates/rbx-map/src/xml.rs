//! XML (`.rbxlx`) reader.
//!
//! A port of the Python `xml()` reader. Uses `roxmltree` (no DTD/entity
//! expansion) and refuses documents that declare DTDs or entities, matching the
//! Python guard. Referents are strings in XML; they are interned to integer ids
//! so the rest of the pipeline shares one [`Document`] type with the binary
//! reader.

use crate::error::{Error, Result};
use crate::model::{Document, Node, Ref, Value};
use std::collections::HashMap;

// Kept in sync with binary.rs: only these classes/properties are decoded.
use crate::binary_filter::{is_geometry_class, wanted_property};

/// `roxmltree` parses nested elements recursively, so a hostile file could
/// overflow the stack before any of our own code runs. Real places are far
/// shallower than this; refuse pathological nesting up front.
const DEPTH_LIMIT: usize = 1024;

struct Interner {
    ids: HashMap<String, Ref>,
    next: Ref,
}

impl Interner {
    fn new() -> Self {
        Interner {
            ids: HashMap::new(),
            next: 1,
        }
    }
    fn intern(&mut self, key: &str) -> Ref {
        if let Some(id) = self.ids.get(key) {
            return *id;
        }
        let id = self.next;
        self.next += 1;
        self.ids.insert(key.to_string(), id);
        id
    }
}

fn child_text<'a>(node: roxmltree::Node<'a, 'a>, tag: &str) -> Option<&'a str> {
    node.children()
        .find(|c| c.is_element() && c.has_tag_name(tag))
        .and_then(|c| c.text())
}

/// A vector/CFrame/colour component. Roblox stores these as 32-bit floats, so
/// they're read as one (like the binary reader), giving the same values.
fn number(node: roxmltree::Node, key: &str, default: f64) -> f64 {
    match child_text(node, key) {
        Some(t) => t.trim().parse::<f32>().map_or(default, f64::from),
        None => default,
    }
}

/// Parse an XML place/model file into a [`Document`].
pub fn read_xml(data: &[u8]) -> Result<Document> {
    if find_bytes(data, b"<!DOCTYPE") || find_bytes(data, b"<!ENTITY") {
        return Err(Error::format("XML DTDs and entities are not supported"));
    }
    check_depth(data)?;
    let text = std::str::from_utf8(data)
        .map_err(|_| Error::format("XML file is not valid UTF-8"))?;
    let doc = roxmltree::Document::parse(text)
        .map_err(|e| Error::format(format!("XML parse error: {e}")))?;

    let mut nodes: HashMap<Ref, Node> = HashMap::new();
    let mut order: Vec<Ref> = Vec::new();
    let mut interner = Interner::new();
    let shared = shared_strings(doc.root_element());

    // Walk iteratively: an explicit stack keeps deeply nested (or hostile)
    // documents from overflowing the call stack, while popping in order gives
    // the same parent-first, depth-first insertion order as recursion.
    let mut pending: Vec<(roxmltree::Node, Option<Ref>)> = doc
        .root_element()
        .children()
        .filter(|c| c.is_element() && c.has_tag_name("Item"))
        .map(|item| (item, None))
        .collect();
    pending.reverse();
    while let Some((item, parent)) = pending.pop() {
        let id = visit(item, parent, &mut nodes, &mut order, &mut interner, &shared)?;
        let children: Vec<roxmltree::Node> = item
            .children()
            .filter(|c| c.is_element() && c.has_tag_name("Item"))
            .collect();
        for child in children.into_iter().rev() {
            pending.push((child, Some(id)));
        }
    }

    Ok(Document {
        nodes,
        order,
        format: "xml",
    })
}

/// The file's `<SharedStrings>` table: key (`md5` attribute) -> bytes.
/// `SharedString` properties refer to it by key.
fn shared_strings(root: roxmltree::Node) -> HashMap<String, std::sync::Arc<[u8]>> {
    root.children()
        .filter(|c| c.is_element() && c.has_tag_name("SharedStrings"))
        .flat_map(|table| table.children().filter(|c| c.is_element() && c.has_tag_name("SharedString")))
        .filter_map(|s| Some((s.attribute("md5")?.to_string(), base64_decode(s.text().unwrap_or(""))?.into())))
        .collect()
}

/// Binary data as the binary reader stores it: a string when it's UTF-8,
/// otherwise raw bytes.
fn binary_value(bytes: Vec<u8>) -> Value {
    match String::from_utf8(bytes) {
        Ok(s) => Value::Str(s),
        Err(e) => Value::Bytes(e.into_bytes().into()),
    }
}

/// Decode standard base64, ignoring whitespace (Studio wraps long values).
/// `None` if it isn't valid base64.
fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in text.bytes().filter(|c| !c.is_ascii_whitespace()) {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

fn visit(
    item: roxmltree::Node,
    parent: Option<Ref>,
    nodes: &mut HashMap<Ref, Node>,
    order: &mut Vec<Ref>,
    interner: &mut Interner,
    shared: &HashMap<String, std::sync::Arc<[u8]>>,
) -> Result<Ref> {
    let ref_key = match item.attribute("referent") {
        Some(r) => r.to_string(),
        None => format!("generated-{}", nodes.len()),
    };
    let id = interner.intern(&ref_key);
    if nodes.contains_key(&id) {
        return Err(Error::format("Duplicate XML reference"));
    }

    let class = item.attribute("class").unwrap_or("Unknown").to_string();
    let mut node = Node::new(id, class.clone());
    node.parent = parent;

    // Properties live under a single <Properties> child element.
    if let Some(props_el) = item
        .children()
        .find(|c| c.is_element() && c.has_tag_name("Properties"))
    {
        for p in props_el.children().filter(|c| c.is_element()) {
            let name = match p.attribute("name") {
                Some(n) => n,
                None => continue,
            };
            let Some(name) = wanted_property(name).filter(|&n| n == "Name" || is_geometry_class(&class)) else {
                continue;
            };
            let kind = p.tag_name().name();
            let raw = p.text().unwrap_or("");
            let value = match kind {
                "string" => Value::Str(raw.to_string()),
                // Older files wrap the id in <url>, newer ones in <uri>; an
                // empty one is <null/>.
                "Content" | "ContentId" => Value::Str(
                    child_text(p, "url")
                        .or_else(|| child_text(p, "uri"))
                        .unwrap_or_else(|| raw.trim())
                        .to_string(),
                ),
                // Base64 (e.g. the terrain's SmoothGrid, a union's ChildData).
                "BinaryString" => match base64_decode(raw) {
                    Some(bytes) => binary_value(bytes),
                    None => continue,
                },
                // A key into the file's <SharedStrings> table.
                "SharedString" => match shared.get(raw.trim()) {
                    Some(bytes) => Value::Bytes(bytes.clone()),
                    None => continue,
                },
                "bool" => Value::Bool(raw == "true"),
                "float" => Value::Num(raw.trim().parse::<f32>().map_or(0.0, f64::from)),
                "double" => Value::Num(raw.trim().parse().unwrap_or(0.0)),
                "int" | "int64" | "token" => {
                    Value::Num(raw.trim().parse::<i64>().unwrap_or(0) as f64)
                }
                "Vector3" => Value::Vec(vec![
                    number(p, "X", 0.0),
                    number(p, "Y", 0.0),
                    number(p, "Z", 0.0),
                ]),
                "Vector2" => Value::Vec(vec![number(p, "X", 0.0), number(p, "Y", 0.0)]),
                "UDim" => Value::Vec(vec![number(p, "S", 0.0), number(p, "O", 0.0)]),
                "UDim2" => Value::Vec(vec![
                    number(p, "XS", 0.0),
                    number(p, "XO", 0.0),
                    number(p, "YS", 0.0),
                    number(p, "YO", 0.0),
                ]),
                "Font" => {
                    let family = p
                        .children()
                        .find(|c| c.is_element() && c.has_tag_name("Family"))
                        .and_then(|f| child_text(f, "url"))
                        .unwrap_or("")
                        .to_string();
                    let style = match child_text(p, "Style").map(str::trim) {
                        Some("Italic") => 1,
                        _ => 0,
                    };
                    Value::Font {
                        family,
                        weight: number(p, "Weight", 400.0) as u16,
                        style,
                    }
                }
                "Color3" => Value::Vec(vec![
                    number(p, "R", 0.0),
                    number(p, "G", 0.0),
                    number(p, "B", 0.0),
                ]),
                "Color3uint8" => {
                    let n = raw.trim().parse::<i64>().unwrap_or(0);
                    Value::Vec(vec![
                        ((n >> 16) & 255) as f64 / 255.0,
                        ((n >> 8) & 255) as f64 / 255.0,
                        (n & 255) as f64 / 255.0,
                    ])
                }
                "CoordinateFrame" => {
                    let mut v = vec![
                        number(p, "X", 0.0),
                        number(p, "Y", 0.0),
                        number(p, "Z", 0.0),
                    ];
                    for i in 0..3 {
                        for j in 0..3 {
                            let key = format!("R{i}{j}");
                            v.push(number(p, &key, if i == j { 1.0 } else { 0.0 }));
                        }
                    }
                    Value::Vec(v)
                }
                "Ref" => {
                    // Referent-valued; unused by the record builder. Intern so a
                    // real id is stored if the target is (or becomes) known.
                    if raw.is_empty() || raw == "null" {
                        Value::Null
                    } else {
                        Value::Ref(interner.intern(raw))
                    }
                }
                // Model pivots don't affect world-space BasePart CFrames.
                "OptionalCoordinateFrame" => continue,
                // A type we can't read: skip it, like the binary reader does.
                // The property reads as absent, and essentials like CFrame
                // still fail loudly.
                _ => continue,
            };
            node.props.insert(name, value);
        }
    }

    nodes.insert(id, node);
    order.push(id);
    if let Some(pid) = parent {
        if let Some(pnode) = nodes.get_mut(&pid) {
            pnode.children.push(id);
        }
    }

    Ok(id)
}

/// Whether `needle` (upper case) is in `haystack`, in any case.
fn find_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

/// The index just past `pattern`, scanning from `from`.
fn find_from(data: &[u8], from: usize, pattern: &[u8]) -> Option<usize> {
    let rest = data.get(from..)?;
    rest.windows(pattern.len())
        .position(|w| w == pattern)
        .map(|offset| from + offset + pattern.len())
}

/// The `>` that ends a tag, skipping `>` inside quoted attribute values.
fn tag_end(data: &[u8], mut i: usize) -> Option<usize> {
    let mut quote = 0u8;
    while i < data.len() {
        let b = data[i];
        if quote != 0 {
            if b == quote {
                quote = 0;
            }
        } else if b == b'"' || b == b'\'' {
            quote = b;
        } else if b == b'>' {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Reject element nesting deeper than [`DEPTH_LIMIT`] before `roxmltree`
/// recurses into it. Comments, CDATA, processing instructions and quoted
/// attribute values are skipped, so their contents aren't counted. Malformed
/// input is left for the parser to report (this returns as soon as a block
/// can't be skipped cleanly).
fn check_depth(data: &[u8]) -> Result<()> {
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < data.len() {
        if data[i] != b'<' {
            i += 1;
            continue;
        }
        let rest = &data[i..];
        if rest.starts_with(b"<!--") {
            match find_from(data, i + 4, b"-->") {
                Some(next) => i = next,
                None => return Ok(()),
            }
            continue;
        }
        if rest.starts_with(b"<![CDATA[") {
            match find_from(data, i + 9, b"]]>") {
                Some(next) => i = next,
                None => return Ok(()),
            }
            continue;
        }
        if rest.starts_with(b"<?") {
            match find_from(data, i + 2, b"?>") {
                Some(next) => i = next,
                None => return Ok(()),
            }
            continue;
        }
        if rest.starts_with(b"<!") {
            match tag_end(data, i + 2) {
                Some(end) => i = end + 1,
                None => return Ok(()),
            }
            continue;
        }
        let Some(end) = tag_end(data, i + 1) else {
            return Ok(());
        };
        let closing = data.get(i + 1) == Some(&b'/');
        let self_closing = data[i..end]
            .iter()
            .rev()
            .find(|b| !b.is_ascii_whitespace())
            == Some(&b'/');
        if closing {
            depth = depth.saturating_sub(1);
        } else if !self_closing {
            depth += 1;
            if depth > DEPTH_LIMIT {
                return Err(Error::format(format!(
                    "XML instances are nested more than {DEPTH_LIMIT} levels deep"
                )));
            }
        }
        i = end + 1;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLACE: &str = r#"<roblox version="4">
<Item class="Workspace" referent="W"><Properties><string name="Name">Workspace</string></Properties>
  <Item class="Terrain" referent="T"><Properties>
    <string name="Name">Terrain</string>
    <BinaryString name="SmoothGrid">AQU=</BinaryString>
    <BinaryString name="MaterialColors"><![CDATA[AAAAAAAAanM/
/39r]]></BinaryString>
    <SecurityCapabilities name="Capabilities">0</SecurityCapabilities>
  </Properties></Item>
  <Item class="MeshPart" referent="M"><Properties>
    <Content name="MeshContent"><uri>rbxassetid://42</uri></Content>
    <Content name="TextureContent"><null></null></Content>
    <SharedString name="ChildData2">k1</SharedString>
  </Properties></Item>
</Item>
<SharedStrings><SharedString md5="k1">/wBh</SharedString></SharedStrings>
</roblox>"#;

    #[test]
    fn studio_binary_types() {
        let doc = read_xml(PLACE.as_bytes()).unwrap();
        let node = |class: &str| doc.nodes_in_order().find(|n| n.class == class).unwrap();
        let terrain = node("Terrain");
        assert!(matches!(terrain.props.get("SmoothGrid"), Some(Value::Str(s)) if s.as_bytes() == [1, 5]));
        // Base64 wrapped over lines; not UTF-8, so bytes.
        assert!(matches!(terrain.props.get("MaterialColors"),
            Some(Value::Bytes(b)) if b[..] == [0, 0, 0, 0, 0, 0, 0x6a, 0x73, 0x3f, 0xff, 0x7f, 0x6b]));
        let mesh = node("MeshPart");
        assert_eq!(mesh.props.get("MeshContent").and_then(Value::as_str), Some("rbxassetid://42"));
        assert_eq!(mesh.props.get("TextureContent").and_then(Value::as_str), Some(""));
        assert!(matches!(mesh.props.get("ChildData2"), Some(Value::Bytes(b)) if b[..] == [0xff, 0, b'a']));
    }

    #[test]
    fn dtds_are_refused_in_any_case() {
        assert!(read_xml(b"<!doctype x><roblox version=\"4\"></roblox>").is_err());
        assert!(read_xml(b"<roblox version=\"4\"><!EnTiTy a \"b\"></roblox>").is_err());
        assert!(read_xml(b"<roblox version=\"4\"></roblox>").is_ok());
    }

    fn nested(depth: usize) -> String {
        let mut xml = String::from("<roblox version=\"4\">");
        for n in 0..depth {
            xml.push_str(&format!("<Item class=\"Folder\" referent=\"r{n}\">"));
        }
        for _ in 0..depth {
            xml.push_str("</Item>");
        }
        xml.push_str("</roblox>");
        xml
    }

    #[test]
    fn overly_deep_trees_are_refused_before_parsing() {
        let depth = DEPTH_LIMIT + 100;
        let error = match read_xml(nested(depth).as_bytes()) {
            Ok(_) => panic!("a deeply nested tree must be refused"),
            Err(e) => e.to_string(),
        };
        assert!(error.contains("nested more than"), "{error}");
    }

    #[test]
    fn deep_but_allowed_trees_parse() {
        let depth = 900;
        let doc = read_xml(nested(depth).as_bytes()).unwrap();
        assert_eq!(doc.order.len(), depth);
        assert_eq!(doc.path(depth as Ref).unwrap(), vec!["Folder"; depth].join("/"));
    }

    #[test]
    fn base64() {
        assert_eq!(base64_decode("TWFu").unwrap(), b"Man");
        assert_eq!(base64_decode("TWE=").unwrap(), b"Ma");
        assert_eq!(base64_decode(" T W\nE = ").unwrap(), b"Ma");
        assert_eq!(base64_decode("").unwrap(), b"");
        assert!(base64_decode("T*E=").is_none());
    }
}

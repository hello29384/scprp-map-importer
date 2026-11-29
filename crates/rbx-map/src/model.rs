//! The parsed instance tree.
//!
//! A [`Document`] is a flat map of referent -> [`Node`], exactly like the
//! Python reader's `Document.nodes`. Property values are stored in a small
//! dynamic [`Value`] enum covering only the shapes the converter reads.

use crate::error::{Error, Result};
use std::collections::HashMap;

/// A referent (instance id). Roblox referents fit in i32, but we accumulate
/// signed deltas so i64 is used to stay safe. `-1` is the "no parent" sentinel
/// in the binary format and never appears as a real referent.
pub type Ref = i64;

/// A decoded property value. Only the variants the converter needs exist; the
/// binary reader maps every supported wire type into one of these.
#[derive(Debug, Clone)]
pub enum Value {
    Str(String),
    Bool(bool),
    /// Any numeric scalar (int, float, double, enum token, BrickColor...).
    /// Roblox f32 values are promoted to f64 exactly, matching Python's
    /// `struct.unpack("<f")` which yields a float.
    Num(f64),
    /// A fixed-length numeric tuple: Vector3 (3), Vector2 (2), CFrame (12),
    /// Color3 (3), Color3uint8 (3), UDim `[scale, offset]` (2), UDim2
    /// `[x.scale, x.offset, y.scale, y.offset]` (4). Stored as f64.
    Vec(Vec<f64>),
    /// A text font (`FontFace`): family content id, weight (100-900) and
    /// style (0 normal, 1 italic).
    Font { family: String, weight: u16, style: u8 },
    /// A binary string property that isn't valid UTF-8 (e.g. `ChildData`),
    /// or a shared string. Shared: a shared string is one copy however many
    /// instances use it (a mesh's collision shape on every copy of it).
    Bytes(std::sync::Arc<[u8]>),
    /// A referent-valued property (e.g. PrimaryPart). Unused by the record
    /// builder but decoded so chunk consumption stays exact.
    Ref(Ref),
    /// An absent optional value (e.g. a Model with no WorldPivot override).
    Null,
}

impl Value {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_num(&self) -> Option<f64> {
        match self {
            Value::Num(n) => Some(*n),
            _ => None,
        }
    }

    pub fn as_vec(&self) -> Option<&[f64]> {
        match self {
            Value::Vec(v) => Some(v),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// Python truthiness for the handful of `if p.get(...)` checks
    /// (`DoubleSided`, `MaterialVariant`). `nil`/`false`/`0`/`""` are falsey.
    pub fn is_truthy(&self) -> bool {
        match self {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::Num(n) => *n != 0.0,
            Value::Str(s) => !s.is_empty(),
            Value::Vec(_) | Value::Ref(_) | Value::Font { .. } => true,
            Value::Bytes(b) => !b.is_empty(),
        }
    }
}

/// An instance's decoded properties. Names are the allow-list's own strings
/// (see `binary_filter::PROPERTIES`), so they're never copied per instance.
pub type Props = HashMap<&'static str, Value>;

/// One instance: its class, decoded properties, parent, and ordered children.
#[derive(Debug, Clone)]
pub struct Node {
    pub referent: Ref,
    pub class: String,
    pub props: Props,
    pub parent: Option<Ref>,
    /// Children in the order the parent-child chunk listed them. Order is
    /// preserved because it determines record (and therefore spawn) order.
    pub children: Vec<Ref>,
}

impl Node {
    pub fn new(referent: Ref, class: String) -> Self {
        Node {
            referent,
            class,
            props: HashMap::new(),
            parent: None,
            children: Vec::new(),
        }
    }

    /// The instance's Name, falling back to its class name (matches
    /// `node.props.get("Name", node.cls)`).
    pub fn name(&self) -> &str {
        self.props
            .get("Name")
            .and_then(Value::as_str)
            .unwrap_or(&self.class)
    }
}

/// The whole parsed file.
pub struct Document {
    pub nodes: HashMap<Ref, Node>,
    /// Insertion order of referents, so scans that take "the first" match the
    /// Python dict iteration order (Python 3.7+ preserves insertion order).
    pub order: Vec<Ref>,
    pub format: &'static str,
}

impl Document {
    /// Build the "A/B/C" path for a referent by walking parents to the root,
    /// with cycle detection (mirrors `Document.path`).
    pub fn path(&self, mut referent: Ref) -> Result<String> {
        let mut names = Vec::new();
        while let Some(node) = self.nodes.get(&referent) {
            // More steps than instances: the parents go round in a circle.
            if names.len() > self.nodes.len() {
                return Err(Error::format("Cycle in instance parent tree"));
            }
            names.push(node.name().to_string());
            match node.parent {
                Some(p) => referent = p,
                None => break,
            }
        }
        names.reverse();
        Ok(names.join("/"))
    }

    /// Iterate nodes in insertion order.
    pub fn nodes_in_order(&self) -> impl Iterator<Item = &Node> {
        self.order.iter().filter_map(move |r| self.nodes.get(r))
    }
}

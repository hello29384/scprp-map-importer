//! `rbx-map` — parse a Roblox place/model file and normalise its static
//! geometry into the runtime record schema the SCP:RP map loader consumes.
//!
//! This is a Rust port of a tested Python pipeline (`rbxl_reader.py` +
//! `convert.py`). It deliberately decodes only geometry-relevant classes and
//! properties; scripts are never executed or even fully parsed.
//!
//! Typical use:
//! ```no_run
//! let bytes = std::fs::read("map.rbxl").unwrap();
//! let map = rbx_map::load(&bytes, None, Default::default(), Default::default()).unwrap();
//! println!("{} parts, id {}", map.items.len(), map.id);
//! ```

mod binary;
mod binary_filter;
mod colliders;
mod compress;
mod convert;
pub mod csg;
mod enums;
mod error;
pub mod lights;
pub mod mesh;
pub mod physics;
mod model;
mod optimize;
mod prism;
mod shape;
mod slab;
pub mod terrain;
mod zfight;
pub mod unions;
mod xml;

pub use convert::{manifest_json, MapData, MeshCollision, UnionMode};
pub use optimize::{optimize, Optimized};
pub use zfight::separate_faces;
pub use error::{Error, Result};
pub use model::{Document, Node, Ref, Value};

/// 14-byte binary signature; anything else is treated as XML.
const BINARY_SIGNATURE: &[u8] = b"<roblox!\x89\xff\r\n\x1a\n";

/// Parse raw file bytes into a [`Document`], choosing the binary or XML reader
/// by signature (mirrors the Python `read_place`).
pub fn read_place(bytes: &[u8]) -> Result<Document> {
    if bytes.starts_with(BINARY_SIGNATURE) {
        binary::read_binary(bytes)
    } else {
        xml::read_xml(bytes)
    }
}

/// Parse and convert in one step: bytes in, [`MapData`] out.
pub fn load(
    bytes: &[u8],
    requested_root: Option<&str>,
    union_mode: UnionMode,
    mesh_collision: MeshCollision,
) -> Result<MapData> {
    let doc = read_place(bytes)?;
    convert::convert(&doc, bytes, requested_root, union_mode, mesh_collision)
}

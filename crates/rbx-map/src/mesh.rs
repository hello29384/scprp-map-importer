//! Roblox mesh files, and double-sided copies of them.
//!
//! A MeshPart can be `DoubleSided`; the SpecialMesh the loader makes of it
//! can't, so walls built from one-sided meshes vanish from behind. The bot
//! fixes that by uploading a copy of the mesh with every triangle added again
//! facing the other way ([`double_sided_gltf`]).
//!
//! Binary mesh versions 2.00 to 5.00 are read (the older text 1.x and the
//! newer chunked 6.00/7.00 aren't):
//!
//! - `version X.YY\n`, then a header starting with its own size (u16).
//! - 2.00: vertex size (u8), face size (u8), vertex count (u32), face count
//!   (u32).
//! - 3.0x: vertex size (u8), face size (u8), LOD offset size (u16), LOD count
//!   (u16), vertex count, face count; after the faces, the LOD offsets.
//! - 4.0x / 5.00: LOD type (u16), vertex count, face count, LOD count (u16),
//!   bone count (u16), bone name bytes (u32), subset count (u16), two bytes;
//!   5.00 adds two u32s. Vertices are 40 bytes; skinned meshes have 8 more
//!   bytes per vertex after them; then faces and LOD offsets.
//! - A vertex starts with position (3 f32), normal (3 f32), UV (2 f32).
//!   A face is three u32 vertex indices. The first level of detail is faces
//!   `lod[0]..lod[1]` (all of them without LODs).

use crate::error::{Error, Result};

/// Most triangles in an uploaded mesh.
const MAX_TRIANGLES: usize = 20_000;

/// A mesh's first level of detail.
pub struct Mesh {
    pub positions: Vec<[f64; 3]>,
    pub normals: Vec<[f64; 3]>,
    pub uvs: Vec<[f64; 2]>,
    pub faces: Vec<[u32; 3]>,
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8]> {
        let end = self.at.checked_add(n).filter(|&e| e <= self.bytes.len()).ok_or_else(|| Error::format("mesh file is cut short"))?;
        let slice = &self.bytes[self.at..end];
        self.at = end;
        Ok(slice)
    }
    fn u8(&mut self) -> Result<usize> {
        Ok(usize::from(self.take(1)?[0]))
    }
    fn u16(&mut self) -> Result<usize> {
        let b = self.take(2)?;
        Ok(usize::from(u16::from_le_bytes([b[0], b[1]])))
    }
    fn u32(&mut self) -> Result<usize> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
    }
}

fn f32_at(b: &[u8], at: usize) -> f64 {
    f64::from(f32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]))
}

/// Parse a binary Roblox mesh (versions 2.00 to 5.00).
pub fn parse(bytes: &[u8]) -> Result<Mesh> {
    let newline = bytes.iter().position(|&b| b == b'\n').ok_or_else(|| Error::format("not a mesh file"))?;
    let version = String::from_utf8_lossy(&bytes[..newline]).trim().to_string();
    let mut r = Reader { bytes, at: newline + 1 };
    let header_start = r.at;
    let header_size = r.u16()?;
    let (vertex_size, vertices, faces, lods, skinned);
    match version.as_str() {
        "version 2.00" => {
            vertex_size = r.u8()?;
            let _face_size = r.u8()?;
            vertices = r.u32()?;
            faces = r.u32()?;
            (lods, skinned) = (0, false);
        }
        "version 3.00" | "version 3.01" => {
            vertex_size = r.u8()?;
            let _face_size = r.u8()?;
            let _lod_size = r.u16()?;
            lods = r.u16()?;
            vertices = r.u32()?;
            faces = r.u32()?;
            skinned = false;
        }
        "version 4.00" | "version 4.01" | "version 5.00" => {
            let _lod_type = r.u16()?;
            vertices = r.u32()?;
            faces = r.u32()?;
            lods = r.u16()?;
            skinned = r.u16()? > 0;
            vertex_size = 40;
        }
        other => return Err(Error::format(format!("unsupported mesh format {other:?}"))),
    }
    if vertex_size < 32 {
        return Err(Error::format("mesh vertices too small"));
    }
    // Counts and the header size come from untrusted bytes. Prove the arrays
    // they describe fit in the input before reserving: a u32 vertex count can
    // otherwise ask for hundreds of gigabytes and abort the process before
    // the first `take()` gets to report a short file. Offsets are u32 here as
    // before (no local fixture supports a different width).
    let header_end = header_start.checked_add(header_size).ok_or_else(|| Error::format("mesh header overflow"))?;
    if header_end > bytes.len() || header_end < r.at {
        return Err(Error::format("mesh header size is invalid"));
    }
    r.at = header_end;
    let available = bytes.len() - r.at;
    let needed = vertices
        .checked_mul(vertex_size)
        .and_then(|n| n.checked_add(if skinned { vertices.checked_mul(8)? } else { 0 }))
        .and_then(|n| n.checked_add(faces.checked_mul(12)?))
        .and_then(|n| n.checked_add(lods.checked_mul(4)?))
        .ok_or_else(|| Error::format("mesh counts overflow"))?;
    if needed > available {
        return Err(Error::format("mesh is cut short"));
    }

    let mut mesh = Mesh { positions: Vec::with_capacity(vertices), normals: Vec::with_capacity(vertices), uvs: Vec::with_capacity(vertices), faces: Vec::new() };
    for _ in 0..vertices {
        let v = r.take(vertex_size)?;
        mesh.positions.push([f32_at(v, 0), f32_at(v, 4), f32_at(v, 8)]);
        mesh.normals.push([f32_at(v, 12), f32_at(v, 16), f32_at(v, 20)]);
        mesh.uvs.push([f32_at(v, 24), f32_at(v, 28)]);
    }
    if skinned {
        r.take(vertices * 8)?;
    }
    let mut all = Vec::with_capacity(faces);
    for _ in 0..faces {
        let f = r.take(12)?;
        let index = |i: usize| u32::from_le_bytes([f[i], f[i + 1], f[i + 2], f[i + 3]]);
        all.push([index(0), index(4), index(8)]);
    }
    let offsets: Vec<usize> = (0..lods).map(|_| r.u32()).collect::<Result<_>>()?;
    let first = match offsets.as_slice() {
        [start, end, ..] if start < end && *end <= all.len() => &all[*start..*end],
        _ => &all[..],
    };
    if first.iter().flatten().any(|&i| i as usize >= vertices) {
        return Err(Error::format("mesh face points past its vertices"));
    }
    mesh.faces = first.to_vec();
    Ok(mesh)
}

/// A glTF of the mesh in `bytes` with every triangle also facing the other
/// way (normals turned around), for uploading as a double-sided copy. Laid
/// out for Roblox's importer like terrain pieces (see `terrain::gltf`), around
/// the mesh's bounding-box centre, which the importer centres on anyway.
pub fn double_sided_gltf(bytes: &[u8]) -> Result<Vec<u8>> {
    let mesh = parse(bytes)?;
    if mesh.faces.is_empty() {
        return Err(Error::format("mesh has no faces"));
    }
    if mesh.faces.len() * 2 > MAX_TRIANGLES {
        return Err(Error::format("mesh too big to double"));
    }
    let n = mesh.positions.len() as u32;
    let mut positions = mesh.positions.clone();
    positions.extend(mesh.positions.iter().copied());
    let mut normals = mesh.normals.clone();
    normals.extend(mesh.normals.iter().map(|v| v.map(|x| -x)));
    let mut uvs = mesh.uvs.clone();
    uvs.extend(mesh.uvs.iter().copied());
    let mut triangles = Vec::with_capacity(mesh.faces.len() * 6);
    for f in &mesh.faces {
        triangles.extend(f);
    }
    for f in &mesh.faces {
        triangles.extend([f[0] + n, f[2] + n, f[1] + n]);
    }
    let mut lo = [f64::INFINITY; 3];
    let mut hi = [f64::NEG_INFINITY; 3];
    for p in &mesh.positions {
        for k in 0..3 {
            lo[k] = lo[k].min(p[k]);
            hi[k] = hi[k].max(p[k]);
        }
    }
    let center = [0, 1, 2].map(|k| (lo[k] + hi[k]) / 2.0);
    Ok(crate::terrain::gltf(&positions, &normals, &uvs, &triangles, center))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A version 2.00 mesh: one triangle.
    fn v2() -> Vec<u8> {
        let mut b = b"version 2.00\n".to_vec();
        b.extend(12u16.to_le_bytes());
        b.extend([40, 12]);
        b.extend(3u32.to_le_bytes());
        b.extend(1u32.to_le_bytes());
        for p in [[0.0f32, 0.0, 0.0], [2.0, 0.0, 0.0], [0.0, 0.0, 2.0]] {
            for x in p {
                b.extend(x.to_le_bytes());
            }
            for x in [0.0f32, 1.0, 0.0, 0.25, 0.75] {
                b.extend(x.to_le_bytes());
            }
            b.extend([0u8; 8]);
        }
        for i in [0u32, 2, 1] {
            b.extend(i.to_le_bytes());
        }
        b
    }

    #[test]
    fn reads_a_version_two_mesh() {
        let mesh = parse(&v2()).unwrap();
        assert_eq!(mesh.positions[1], [2.0, 0.0, 0.0]);
        assert_eq!(mesh.normals[0], [0.0, 1.0, 0.0]);
        assert_eq!(mesh.uvs[2], [0.25, 0.75]);
        assert_eq!(mesh.faces, vec![[0, 2, 1]]);
    }

    #[test]
    fn doubling_adds_the_back_faces() {
        let document: serde_json::Value = serde_json::from_slice(&double_sided_gltf(&v2()).unwrap()).unwrap();
        // Two triangles over six vertices.
        assert_eq!(document["accessors"][3]["count"], 6);
        assert_eq!(document["accessors"][0]["count"], 6);
        assert!(double_sided_gltf(b"version 1.00\nnot binary").is_err());
        assert!(parse(&v2()[..40]).is_err());
    }

    /// Header with `vertices` and `faces` filled in, but no arrays.
    fn claimed(vertices: u32, faces: u32) -> Vec<u8> {
        let mut b = b"version 2.00\n".to_vec();
        b.extend(12u16.to_le_bytes());
        b.extend([40, 12]);
        b.extend(vertices.to_le_bytes());
        b.extend(faces.to_le_bytes());
        b
    }

    #[test]
    fn huge_counts_are_rejected_before_any_reservation() {
        // Four billion vertices or faces claimed in a 26-byte file. Without
        // the length check each `with_capacity` would try to reserve hundreds
        // of gigabytes before the first short `take()` could report an error.
        for (vertices, faces) in [(u32::MAX, 1), (3, u32::MAX), (u32::MAX, u32::MAX)] {
            let bytes = claimed(vertices, faces);
            assert!(parse(&bytes).is_err(), "{vertices} {faces}");
            assert!(double_sided_gltf(&bytes).is_err(), "{vertices} {faces}");
        }
    }

    #[test]
    fn an_invalid_header_size_is_rejected() {
        let mut bytes = v2();
        // Far past the end of the file.
        bytes[13..15].copy_from_slice(&u16::MAX.to_le_bytes());
        assert!(parse(&bytes).is_err());
        // Before the fields just read (which would point the reader back into
        // the header and fabricate arrays from its bytes).
        bytes[13..15].copy_from_slice(&1u16.to_le_bytes());
        assert!(parse(&bytes).is_err());
    }

    /// A version 3.00 mesh with four faces and two 4-byte LOD offsets.
    fn v3() -> Vec<u8> {
        let mut b = b"version 3.00\n".to_vec();
        b.extend(16u16.to_le_bytes());
        b.extend([40, 12, 4, 0]); // vertex size, face size, LOD offset size (u16)
        b.extend(2u16.to_le_bytes()); // LOD count
        b.extend(3u32.to_le_bytes()); // vertices
        b.extend(4u32.to_le_bytes()); // faces
        for _ in 0..3 {
            for x in [0.0f32, 0.0, 0.0, 0.0, 1.0, 0.0, 0.25, 0.75] {
                b.extend(x.to_le_bytes());
            }
            b.extend([0u8; 8]);
        }
        for i in [0u32, 2, 1, 0, 1, 2, 1, 2, 0, 2, 0, 1] {
            b.extend(i.to_le_bytes());
        }
        for i in [1u32, 3] {
            b.extend(i.to_le_bytes());
        }
        b
    }

    #[test]
    fn a_valid_mesh_with_lod_offsets_still_parses() {
        // The length check counts vertices, faces and offsets; a file sized
        // exactly for all three must still be accepted.
        assert_eq!(parse(&v3()).unwrap().faces, vec![[0u32, 1, 2], [1, 2, 0]]);
    }
}

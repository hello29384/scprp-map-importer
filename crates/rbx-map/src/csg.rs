//! A union's finished shape, as Roblox stores it in the union's asset
//! (`PartOperationAsset.MeshData`), and unions loaded as that shape: small
//! ones, and ones their parts can't make as they look (see
//! [`union_shape`]).
//!
//! Rebuilding a union from its parts (see `unions`) can take dozens of parts,
//! with cut-outs carved from blocks and wedges. A small union instead loads
//! as one part wearing its real shape as a mesh, which the bot uploads (see
//! [`meshed_union`]).
//!
//! `MeshData` is XORed with a fixed 31-byte key. Decoded (versions 2, 4 and 5):
//! `CSGMDL`, version (u32), a 16-character hash and 16 hash bytes, vertex
//! count (u32) and size (u32, 84), the vertices, index count (u32) and the
//! indices (u32, three per triangle); version 4 then lists offsets into the
//! indices (per surface), which we don't need. A vertex starts with position
//! (3 f32), normal (3 f32) and colour (RGBA bytes: the colour of the part the
//! surface came from). Positions are in studs around the union's centre at
//! its `InitialSize`, whose box they fill exactly.

use crate::error::{Error, Result};
use serde_json::{json, Value as J};

const KEY: [u8; 31] = [
    86, 46, 110, 88, 49, 32, 48, 4, 52, 105, 12, 119, 12, 1, 94, 0, 26, 96, 55, 105, 29, 82, 43, 7, 79, 36, 89, 101, 83, 4,
    122,
];
/// Where the vertices start.
const VERTICES_AT: usize = 0x32;

/// Unions this wide or wider (studs, on their longest side) are rebuilt from
/// parts: walls with doorways, stairs and big arches, where the parts keep
/// collision right (and material textures, which a mesh doesn't show).
const MESH_UNDER: f64 = 8.0;
/// A meshed union that fills less than this much of its box (an arch, a
/// frame, a railing) can't be touched: SCP:RP would make it a solid box.
const SOLID_FILL: f64 = 0.9;
/// Most triangles in an uploaded mesh (a bigger union shape is split).
const MAX_TRIANGLES: usize = 20_000;
/// A meshed union may collide as its own box only where the box is this close
/// to its shape (see [`collides_as_box`]); hollow ones (a doorway, an arch, a
/// shell) collide as the boxes filling the shape instead.
const BOX_GAIN: f64 = 1.15;
/// Most boxes standing in for a union's shape's collision: its cells are
/// merged into boxes, coarsened until they fit within this...
const MAX_SHAPE_BOXES: usize = 96;
/// ...as long as each box is within this many studs of the surface its cells
/// were cut at (the finest resolution: see `shape_colliders`).
const SHAPE_FINE: f64 = 0.5;

/// Whether a union loaded as its shape `mesh` may collide as its own box
/// `size`: only where the box is within `BOX_GAIN` of the shape's volume. Any
/// further and the box walls off what the shape leaves open (a doorway, the
/// inside of an arch), so the shape's own boxes collide instead.
pub fn collides_as_box(size: [f64; 3], mesh: &CsgMesh) -> bool {
    let box_volume = size.iter().product::<f64>();
    let volume = mesh.volume().abs();
    volume > 0.0 && box_volume <= volume * BOX_GAIN
}

/// How hollow a union's shape `mesh` is, in its box `size`: the box's volume
/// over the shape's (1 for a solid one). Used to report what a collider that
/// is the union's box stands in for.
pub fn box_gain(size: [f64; 3], mesh: &CsgMesh) -> f64 {
    let volume = mesh.volume().abs();
    if volume <= 0.0 {
        return f64::INFINITY;
    }
    size.iter().product::<f64>() / volume
}
/// Palette cells are this many pixels square, so filtering stays inside one.
const CELL: usize = 4;

/// A union's shape.
#[derive(Clone, Debug, Default)]
pub struct CsgMesh {
    pub positions: Vec<[f64; 3]>,
    pub normals: Vec<[f64; 3]>,
    pub colors: Vec<[u8; 3]>,
    pub triangles: Vec<[u32; 3]>,
}

/// Decode a union's `MeshData`.
pub fn parse(bytes: &[u8]) -> Result<CsgMesh> {
    // The 10-byte header (`CSGMDL` + version) is obfuscated in every version.
    // Versions 2 and 4 obfuscate the whole blob; version 5 leaves its payload
    // in the clear (see `parse_v5`).
    let head: Vec<u8> = bytes.iter().take(10).enumerate().map(|(i, &b)| b ^ KEY[i]).collect();
    if !head.starts_with(b"CSGMDL") || head.len() < 10 {
        return Err(Error::format("union mesh isn't CSGMDL"));
    }
    let version = u32::from_le_bytes([head[6], head[7], head[8], head[9]]) as usize;
    if version == 5 {
        let mut d = bytes.to_vec();
        for (i, b) in d.iter_mut().enumerate().take(10) {
            *b ^= KEY[i];
        }
        return parse_v5(&d[10..]);
    }
    if version != 2 && version != 4 {
        return Err(Error::format(format!("union mesh version {version}")));
    }
    let d: Vec<u8> = bytes.iter().enumerate().map(|(i, &b)| b ^ KEY[i % KEY.len()]).collect();
    let u32_at = |at: usize| -> Result<usize> {
        let b = d.get(at..at + 4).ok_or_else(|| Error::format("union mesh is cut short"))?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
    };
    let f32_at = |at: usize| f64::from(f32::from_le_bytes([d[at], d[at + 1], d[at + 2], d[at + 3]]));
    let (count, stride) = (u32_at(0x2a)?, u32_at(0x2e)?);
    let end = count.checked_mul(stride).and_then(|n| n.checked_add(VERTICES_AT)).filter(|&e| e <= d.len());
    let (Some(end), true) = (end, stride >= 28) else { return Err(Error::format("union mesh is cut short")) };
    let mut mesh = CsgMesh::default();
    for v in 0..count {
        let at = VERTICES_AT + v * stride;
        mesh.positions.push([f32_at(at), f32_at(at + 4), f32_at(at + 8)]);
        mesh.normals.push([f32_at(at + 12), f32_at(at + 16), f32_at(at + 20)]);
        mesh.colors.push([d[at + 24], d[at + 25], d[at + 26]]);
    }
    let indices = u32_at(end)?;
    for t in 0..indices / 3 {
        let at = end + 4 + t * 12;
        let triangle = [u32_at(at)?, u32_at(at + 4)?, u32_at(at + 8)?];
        if triangle.iter().any(|&i| i >= count) {
            return Err(Error::format("union mesh face points past its vertices"));
        }
        mesh.triangles.push(triangle.map(|i| i as u32));
    }
    Ok(mesh)
}

/// A reader for version 5's plaintext payload (the header is decoded by
/// [`parse`]). All fields are little-endian, and this format has no padding.
struct V5Cursor<'a> {
    d: &'a [u8],
    p: usize,
}
impl<'a> V5Cursor<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let at = self.p.checked_add(n)?;
        let b = self.d.get(self.p..at)?;
        self.p = at;
        Some(b)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn u16(&mut self) -> Option<usize> {
        Some(u16::from_le_bytes(self.take(2)?.try_into().ok()?) as usize)
    }
    fn u32(&mut self) -> Option<usize> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?) as usize)
    }
    fn i16(&mut self) -> Option<i16> {
        Some(i16::from_le_bytes(self.take(2)?.try_into().ok()?))
    }
    fn f32(&mut self) -> Option<f64> {
        Some(f64::from(f32::from_le_bytes(self.take(4)?.try_into().ok()?)))
    }
}

/// Roblox's 15-bit signed normal/tangent component: wrap `x - 32767` into
/// -32768..32768, then divide by 32767 (`wrapNumber` in Roblox's own parser).
fn v5_quantize(x: i16) -> f64 {
    let m = 32767i64;
    ((x as i64 + 1).rem_euclid(2 * (m + 1)) - (m + 1)) as f64 / m as f64
}

/// Version 5 stores six parallel arrays (positions, normals, colours, face
/// ids, UVs, tangents), then a state-machine-compressed index stream and its
/// range markers. The counts of the six arrays are all the vertex count.
fn parse_v5(data: &[u8]) -> Result<CsgMesh> {
    let short = || Error::format("union mesh is cut short");
    let c = &mut V5Cursor { d: data, p: 0 };
    let vertices = c.u16().ok_or_else(short)?;
    let mut mesh = CsgMesh::default();
    for _ in 0..vertices {
        mesh.positions.push([c.f32().ok_or_else(short)?, c.f32().ok_or_else(short)?, c.f32().ok_or_else(short)?]);
    }
    let normals = c.u16().ok_or_else(short)?;
    if c.u32().ok_or_else(short)? != normals * 6 {
        return Err(short());
    }
    for _ in 0..normals {
        mesh.normals.push([
            v5_quantize(c.i16().ok_or_else(short)?),
            v5_quantize(c.i16().ok_or_else(short)?),
            v5_quantize(c.i16().ok_or_else(short)?),
        ]);
    }
    let colors = c.u16().ok_or_else(short)?;
    for _ in 0..colors {
        let rgba = c.take(4).ok_or_else(short)?;
        mesh.colors.push([rgba[0], rgba[1], rgba[2]]);
    }
    let face_ids = c.u16().ok_or_else(short)?;
    c.take(face_ids).ok_or_else(short)?; // 1 = right, 2 = top, 3 = back, 4 = left, 5 = bottom, 6 = front
    let uvs = c.u16().ok_or_else(short)?;
    for _ in 0..uvs {
        let _ = (c.f32().ok_or_else(short)?, c.f32().ok_or_else(short)?);
    }
    let tangents = c.u16().ok_or_else(short)?;
    if c.u32().ok_or_else(short)? != tangents * 6 {
        return Err(short());
    }
    for _ in 0..tangents {
        let _ = (c.i16().ok_or_else(short)?, c.i16().ok_or_else(short)?, c.i16().ok_or_else(short)?);
    }
    let n_indices = c.u32().ok_or_else(short)?;
    let stream_len = c.u32().ok_or_else(short)?;
    let stream = c.take(stream_len).ok_or_else(short)?;
    // The decoder consumes at least one byte per index; do not reserve
    // memory for an index count the stream cannot contain.
    if n_indices > stream.len() {
        return Err(short());
    }
    let marker_count = c.u8().ok_or_else(short)? as usize;
    let mut range = Vec::with_capacity(marker_count);
    for _ in 0..marker_count {
        range.push(c.u32().ok_or_else(short)?);
    }
    let (Some(&first), Some(&last)) = (range.first(), range.get(1)) else { return Err(short()) };

    // Each byte starts a delta from the running index: < 0x40 adds itself,
    // < 0x80 adds a signed 6-bit delta, otherwise two more bytes make a
    // 22-bit absolute index. The stored index is masked to 23 bits.
    let mut indices = Vec::with_capacity(n_indices);
    let mut at = 0usize;
    let mut index = 0i64;
    for _ in 0..n_indices {
        let v0 = *stream.get(at).ok_or_else(short)? as usize;
        at += 1;
        if v0 & 0x80 == 0 {
            if v0 & 0x40 == 0 {
                index += v0 as i64;
            } else {
                index += ((v0 | 0x80) as u8 as i8) as i64;
            }
        } else {
            let v1 = *stream.get(at).ok_or_else(short)? as usize;
            let v2 = *stream.get(at + 1).ok_or_else(short)? as usize;
            at += 2;
            index += (v2 | (v1 << 8) | ((v0 & 0x7f) << 16)) as i64;
        }
        indices.push((index as u64 & 0x007f_ffff) as u32);
    }
    if at != stream.len() || c.p != data.len() {
        return Err(Error::format("union mesh has trailing bytes"));
    }
    if first != 0 {
        indices.drain(..first.min(indices.len()));
    }
    if range.len() < 3 {
        let n = last.saturating_sub(first).min(indices.len());
        indices.truncate(indices.len() - n);
    }
    for tri in indices.as_chunks::<3>().0 {
        let t = *tri;
        // Downstream rendering indexes normals and colours by face vertex too.
        if t.iter().any(|&i| {
            let i = i as usize;
            i >= mesh.positions.len() || i >= mesh.normals.len() || i >= mesh.colors.len()
        }) {
            return Err(Error::format("union mesh face points past its vertices"));
        }
        mesh.triangles.push(t);
    }
    Ok(mesh)
}

impl CsgMesh {
    fn bounds(&self) -> ([f64; 3], [f64; 3]) {
        let (mut lo, mut hi) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
        for p in &self.positions {
            for d in 0..3 {
                lo[d] = lo[d].min(p[d]);
                hi[d] = hi[d].max(p[d]);
            }
        }
        (lo, hi)
    }

    /// Enclosed volume, positive when the triangles wind counter-clockwise
    /// seen from outside.
    fn volume(&self) -> f64 {
        self.triangles
            .iter()
            .map(|t| {
                let [a, b, c] = t.map(|i| self.positions[i as usize]);
                (a[0] * (b[1] * c[2] - b[2] * c[1]) - a[1] * (b[0] * c[2] - b[2] * c[0])
                    + a[2] * (b[0] * c[1] - b[1] * c[0]))
                    / 6.0
            })
            .sum()
    }
}

/// `row` (a union's box) as one part wearing the union's shape, for a small
/// union: `None` for one to rebuild from parts instead (or to load with
/// [`union_shape`]). A small one that fills little of its box can't be
/// touched; others keep their collision. The mesh isn't uploaded yet: the
/// row's mesh carries it as an 8th field, `{"gltf", "palette"?, "instead",
/// "union": true}` (as a carved part's does, see `slab`), for the bot, which
/// loads `instead` if it can't upload it. `palette` (RGB colours) is for a
/// union of several colours: the mesh's UVs point into a texture of them,
/// since uploaded meshes don't show vertex colours.
pub fn meshed_union(row: &J, initial_size: [f64; 3], use_part_color: bool, mesh: &CsgMesh, instead: &[J]) -> Option<J> {
    let size: Vec<f64> = row.get(3)?.as_array()?.iter().filter_map(J::as_f64).collect();
    if size.len() != 3 || size.iter().cloned().fold(0.0, f64::max) >= MESH_UNDER {
        return None;
    }
    if mesh.triangles.len() > MAX_TRIANGLES {
        return None;
    }
    let mut meshed = mesh_rows(row, initial_size, use_part_color, mesh, instead, &[])?;
    let (lo, hi) = mesh.bounds();
    let fill = mesh.volume().abs() / [0, 1, 2].map(|d| (hi[d] - lo[d]).max(1e-3)).iter().product::<f64>();
    if fill < SOLID_FILL {
        meshed[8] = json!(false);
    }
    Some(meshed)
}

/// Roblox's own colour map of each part material that has one (the
/// `color` of `Modern/<Material>/texture_pack.xml` at
/// github.com/MaximumADHD/Roblox-Materials, Roblox's 2022 materials): pale,
/// multiplied by the part's colour (the mesh's VertexColor). Plastic has
/// none; Glass, Neon and ForceField are drawn by their own shaders.
const MATERIAL_TEXTURES: [(&str, &str); 34] = [
    ("Asphalt", "9930003046"), ("Basalt", "9920482056"), ("Brick", "9920482813"), ("CeramicTiles", "17429425079"),
    ("ClayRoofTiles", "18147681935"), ("Cobblestone", "9919718991"), ("Concrete", "9920484153"),
    ("CorrodedMetal", "9920589327"), ("CrackedLava", "9920484943"), ("DiamondPlate", "10237720195"),
    ("Fabric", "9920517696"), ("Foil", "9466552117"), ("Glacier", "9920518732"), ("Granite", "9920550238"),
    ("Grass", "9920551868"), ("Ground", "9920554482"), ("Ice", "9920555943"), ("LeafyGrass", "9920557906"),
    ("Limestone", "9920561437"), ("Marble", "9439430596"), ("Metal", "9920574687"), ("Mud", "9920578473"),
    ("Pavement", "9920579943"), ("Pebble", "9920581082"), ("Rock", "9920587470"), ("RoofShingles", "119722544879522"),
    ("Rubber", "14108673018"), ("Salt", "9920590225"), ("Sand", "9920596120"), ("Sandstone", "9920596120"),
    ("Slate", "9920599782"), ("Snow", "9920620284"), ("Wood", "9920625290"), ("WoodPlanks", "9920626778"),
];
/// Studs per repeat of a material's texture on a union's shape: as terrain
/// tiles Roblox's textures. An estimate: how often parts repeat built-in
/// materials isn't published (a MaterialVariant's StudsPerTile defaults to
/// 10).
const MATERIAL_STUDS: f64 = 8.0;
/// A union's shape in more colours than this is one shape in a palette of
/// them (see [`meshed_union`]), not a piece per colour: each piece is
/// another upload.
const MAX_LOOKS: usize = 16;

/// A material's texture (see `MATERIAL_TEXTURES`).
fn material_texture(material: &str) -> Option<&'static str> {
    MATERIAL_TEXTURES.iter().find(|(m, _)| *m == material).map(|(_, id)| *id)
}

/// `row` (a union's box) wearing the union's shape at any size: for a union
/// its parts can't rebuild as it looks (a cut-out they can't take, a nested
/// union with nothing to rebuild it from) or that has no parts at all. A
/// union is drawn in one material (its own) and its parts' colours (unless
/// it uses its own colour), so the shape is cut up by the colour each face
/// came from, each piece wearing Roblox's texture of the material, tiled by
/// the stud, tinted its colour (or, in more than `MAX_LOOKS` colours, one
/// shape in a palette of them); a piece of more than `MAX_TRIANGLES`
/// triangles is split along its longest side. The first piece's row carries the rest in its 8th mesh
/// field's `with`. With `colliders` (invisible rows standing in for its
/// collision shape), the pieces don't collide and those load with them;
/// without, they collide as the union's box did. The bot loads `instead` if
/// it can't upload the shape.
#[allow(clippy::too_many_arguments)]
pub fn union_shape(
    row: &J,
    initial_size: [f64; 3],
    use_part_color: bool,
    mesh: &CsgMesh,
    instead: &[J],
    colliders: &[J],
) -> Option<J> {
    let size: Vec<f64> = row.get(3)?.as_array()?.iter().filter_map(J::as_f64).collect();
    if size.len() != 3 || mesh.triangles.is_empty() {
        return None;
    }
    let stretch = [0, 1, 2].map(|d| size[d] / initial_size[d].max(1e-6));
    let own_material = row.get(5).and_then(J::as_str).unwrap_or("Plastic").to_string();
    let own_color: Option<[u8; 3]> = row
        .get(4)
        .and_then(J::as_array)
        .and_then(|c| c.iter().map(|x| x.as_f64().map(|x| (x * 255.0).round().clamp(0.0, 255.0) as u8)).collect::<Option<Vec<u8>>>())
        .and_then(|c| c.try_into().ok());
    let flip = mesh.volume() < 0.0;

    // Faces by colour, in first-seen order.
    let mut groups: Vec<([u8; 3], Vec<[u32; 3]>)> = Vec::new();
    for t in &mesh.triangles {
        let source = mesh.colors[t[0] as usize];
        let color = if use_part_color { own_color.unwrap_or(source) } else { source };
        match groups.iter_mut().find(|(c, _)| *c == color) {
            Some((_, faces)) => faces.push(*t),
            None => groups.push((color, vec![*t])),
        }
    }

    // Too many colours: one shape in a palette of them.
    let mut palette: Vec<[u8; 3]> = Vec::new();
    if groups.len() > MAX_LOOKS {
        if !use_part_color {
            for c in &mesh.colors {
                if !palette.contains(c) {
                    palette.push(*c);
                }
            }
        }
        let color = own_color.unwrap_or(mesh.colors[0]);
        groups = vec![(color, mesh.triangles.clone())];
    }
    let side = palette_side(palette.len());

    let mut rows = Vec::new();
    let material = own_material;
    for (color, faces) in groups {
        let texture = if palette.is_empty() { material_texture(&material) } else { None };
        for run in runs(mesh, faces) {
            // Each face's corners, once per way the face is projected for its
            // texture (along its normal's largest axis, in studs as placed).
            let mut index: std::collections::HashMap<(u32, usize), u32> = std::collections::HashMap::new();
            let mut corners: Vec<(u32, usize)> = Vec::new();
            let mut triangles: Vec<u32> = Vec::new();
            for t in run {
                let [a, b, c] = t.map(|i| mesh.positions[i as usize]);
                let n = crate::slab::cross(crate::slab::sub(b, a), crate::slab::sub(c, a));
                let axis = (0..3).max_by(|&x, &y| (n[x] * stretch[x]).abs().total_cmp(&(n[y] * stretch[y]).abs())).unwrap_or(1);
                let axis = if texture.is_some() { axis } else { 0 };
                let order = if flip { [t[0], t[2], t[1]] } else { t };
                for v in order {
                    triangles.push(*index.entry((v, axis)).or_insert_with(|| {
                        corners.push((v, axis));
                        corners.len() as u32 - 1
                    }));
                }
            }
            let positions: Vec<[f64; 3]> = corners.iter().map(|&(v, _)| mesh.positions[v as usize]).collect();
            let normals: Vec<[f64; 3]> = corners.iter().map(|&(v, _)| mesh.normals[v as usize]).collect();
            let uvs: Vec<[f64; 2]> = corners
                .iter()
                .map(|&(v, axis)| {
                    if !palette.is_empty() {
                        let n = palette.iter().position(|p| *p == mesh.colors[v as usize]).unwrap_or(0);
                        return [((n % side) as f64 + 0.5) / side as f64, ((n / side) as f64 + 0.5) / side as f64];
                    }
                    let p = mesh.positions[v as usize];
                    let (i, j) = match axis {
                        0 => (2, 1),
                        1 => (0, 2),
                        _ => (0, 1),
                    };
                    [p[i] * stretch[i] / MATERIAL_STUDS, -p[j] * stretch[j] / MATERIAL_STUDS]
                })
                .collect();
            let mut piece = squeezed(row, &positions, &normals, &uvs, &triangles, stretch)?;
            piece[5] = json!(material);
            if !palette.is_empty() {
                piece[11][7]["palette"] = json!(palette);
                rows.push(piece);
                continue;
            }
            piece[4] = json!(color.map(|c| f64::from(c) / 255.0));
            if let Some(id) = texture {
                piece[11][3] = json!(format!("rbxassetid://{id}"));
                piece[11][6] = json!(color.map(|c| f64::from(c) / 255.0));
            }
            rows.push(piece);
        }
    }
    let mut first = chain(rows, instead, colliders)?;
    first[11][7]["whole"] = json!(true);
    if !colliders.is_empty() {
        first[8] = json!(false);
        for more in first[11][7]["with"].as_array_mut().into_iter().flatten() {
            if more.get(11).and_then(|m| m.get(7)).is_some() {
                more[8] = json!(false);
            }
        }
    }
    Some(first)
}

/// `faces` of `mesh` in runs of at most `MAX_TRIANGLES`, cut along the
/// longest side of their box.
fn runs(mesh: &CsgMesh, mut faces: Vec<[u32; 3]>) -> Vec<Vec<[u32; 3]>> {
    if faces.len() <= MAX_TRIANGLES {
        return vec![faces];
    }
    let (mut lo, mut hi) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
    for &v in faces.iter().flatten() {
        let p = mesh.positions[v as usize];
        for d in 0..3 {
            lo[d] = lo[d].min(p[d]);
            hi[d] = hi[d].max(p[d]);
        }
    }
    let long = (0..3).max_by(|&a, &b| (hi[a] - lo[a]).total_cmp(&(hi[b] - lo[b]))).unwrap_or(0);
    let middle = |t: &[u32; 3]| t.iter().map(|&i| mesh.positions[i as usize][long]).sum::<f64>();
    faces.sort_by(|a, b| middle(a).total_cmp(&middle(b)));
    let per = faces.len().div_ceil(faces.len().div_ceil(MAX_TRIANGLES));
    faces.chunks(per).map(<[_]>::to_vec).collect()
}

/// `row` wearing a piece of a union's shape (`positions` in studs in the
/// union's space at its InitialSize, `triangles` counter-clockwise from
/// outside), squeezed into a 1-stud cube that the part's mesh scales back
/// to the piece's own box (`stretch`: how much the union was resized since
/// it was made), rounded so copies of a union share one upload; normals are
/// squeezed the other way. The mesh field's 8th entry is `{"gltf",
/// "instead": [], "union": true}`.
fn squeezed(row: &J, positions: &[[f64; 3]], normals: &[[f64; 3]], uvs: &[[f64; 2]], triangles: &[u32], stretch: [f64; 3]) -> Option<J> {
    let (mut lo, mut hi) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
    for p in positions {
        for d in 0..3 {
            lo[d] = lo[d].min(p[d]);
            hi[d] = hi[d].max(p[d]);
        }
    }
    let bounds = [0, 1, 2].map(|d| (hi[d] - lo[d]).max(1e-3));
    let center = [0, 1, 2].map(|d| (lo[d] + hi[d]) / 2.0);
    let positions: Vec<[f64; 3]> =
        positions.iter().map(|p| [0, 1, 2].map(|d| ((p[d] - center[d]) / bounds[d] * 1e4).round() / 1e4)).collect();
    let normals: Vec<[f64; 3]> = normals
        .iter()
        .map(|n| {
            let v = [0, 1, 2].map(|d| n[d] * bounds[d]);
            let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt().max(1e-12);
            v.map(|x| (x / len * 1e4).round() / 1e4)
        })
        .collect();
    let uvs: Vec<[f64; 2]> = uvs.iter().map(|uv| uv.map(|x| (x * 1e4).round() / 1e4)).collect();
    let gltf = String::from_utf8(crate::terrain::gltf(&positions, &normals, &uvs, triangles, [0.0; 3])).ok()?;
    let mut meshed = row.clone();
    meshed[1] = json!("Part");
    meshed[10] = json!("Block");
    let (scale, offset) = ([0, 1, 2].map(|d| bounds[d] * stretch[d]), [0, 1, 2].map(|d| center[d] * stretch[d]));
    meshed[11] = json!(["SpecialMesh", "FileMesh", "", "", scale, offset, [1, 1, 1], {"gltf": gltf, "instead": [], "union": true}]);
    Some(meshed)
}

/// The first of `rows` (pieces of one union's shape) holding the others and
/// then `with` in its mesh field's `with`, which the bot loads only if the
/// shape uploads, and `instead`, which it loads if it doesn't. The others
/// are marked `more` and carry no decals, lights or SurfaceGuis.
fn chain(mut rows: Vec<J>, instead: &[J], with: &[J]) -> Option<J> {
    if rows.is_empty() {
        return None;
    }
    for more in rows.iter_mut().skip(1) {
        more[11][7]["more"] = json!(true);
        for i in [12, 14, 16] {
            if more.get(i).is_some() {
                more[i] = json!([]);
            }
        }
    }
    let mut first = rows.remove(0);
    first[11][7]["instead"] = json!(instead);
    if !rows.is_empty() || !with.is_empty() {
        rows.extend(with.iter().cloned());
        first[11][7]["with"] = json!(rows);
    }
    Some(first)
}

/// `row` wearing `mesh` as one part (see [`meshed_union`]): its colours as
/// a palette texture the UVs point into when there are several, else the
/// part's colour.
fn mesh_rows(row: &J, initial_size: [f64; 3], use_part_color: bool, mesh: &CsgMesh, instead: &[J], with: &[J]) -> Option<J> {
    let size: Vec<f64> = row.get(3)?.as_array()?.iter().filter_map(J::as_f64).collect();
    if size.len() != 3 || mesh.triangles.is_empty() {
        return None;
    }
    let stretch = [0, 1, 2].map(|d| size[d] / initial_size[d].max(1e-6));
    let mut palette: Vec<[u8; 3]> = Vec::new();
    if !use_part_color {
        for c in &mesh.colors {
            if !palette.contains(c) {
                palette.push(*c);
            }
        }
    }
    let side = palette_side(palette.len());
    let uvs: Vec<[f64; 2]> = if palette.len() > 1 {
        mesh.colors
            .iter()
            .map(|c| {
                let n = palette.iter().position(|p| p == c).unwrap_or(0);
                [((n % side) as f64 + 0.5) / side as f64, ((n / side) as f64 + 0.5) / side as f64]
            })
            .collect()
    } else {
        vec![[0.0; 2]; mesh.positions.len()]
    };
    let flip = mesh.volume() < 0.0;
    let triangles: Vec<u32> = mesh.triangles.iter().flat_map(|&[a, b, c]| if flip { [a, c, b] } else { [a, b, c] }).collect();
    let mut meshed = squeezed(row, &mesh.positions, &mesh.normals, &uvs, &triangles, stretch)?;
    if palette.len() == 1 {
        meshed[4] = json!(palette[0].map(|c| f64::from(c) / 255.0));
    }
    if palette.len() > 1 {
        meshed[11][7]["palette"] = json!(palette);
    }
    chain(vec![meshed], instead, with)
}

/// How much of each face of its box (Roblox's order: Top, Bottom, Right,
/// Left, Back, Front: +Y, -Y, +X, -X, +Z, -Z) `mesh` covers flat, 0..1: where
/// a decal on that face lies on the shape rather than floating off it.
pub fn flat_faces(mesh: &CsgMesh) -> [f64; 6] {
    let (lo, hi) = mesh.bounds();
    let mut area = [0.0; 6];
    for t in &mesh.triangles {
        let [a, b, c] = t.map(|i| mesh.positions[i as usize]);
        let n = crate::slab::cross(crate::slab::sub(b, a), crate::slab::sub(c, a));
        let twice = crate::slab::dot(n, n).sqrt();
        if twice < 1e-12 {
            continue;
        }
        for (f, (axis, top)) in [(1, true), (1, false), (0, true), (0, false), (2, true), (2, false)].into_iter().enumerate() {
            let plane = if top { hi[axis] } else { lo[axis] };
            if (n[axis] / twice).abs() > 0.99 && [a, b, c].iter().all(|p| (p[axis] - plane).abs() < 0.05) {
                area[f] += twice / 2.0;
            }
        }
    }
    let span = [0, 1, 2].map(|d| (hi[d] - lo[d]).max(1e-6));
    let face = [span[0] * span[2], span[0] * span[2], span[1] * span[2], span[1] * span[2], span[0] * span[1], span[0] * span[1]];
    [0, 1, 2, 3, 4, 5].map(|f| (area[f] / face[f]).min(1.0))
}

/// Invisible boxes that collide like `row`'s union's shape (`mesh`, made at
/// `initial_size`): the shape filled in cubes of `SHAPE_CELL` studs (or
/// coarser, to stay within `MAX_SHAPE_BOXES`), any cube it reaches into
/// counted (so walls thinner than a cube stay solid), merged into boxes.
/// `None` if it takes too many even then, or the shape isn't closed enough
/// to tell inside from out.
pub fn shape_colliders(row: &J, initial_size: [f64; 3], mesh: &CsgMesh) -> Option<Vec<J>> {
    let cf: Vec<f64> = row.get(2)?.as_array()?.iter().filter_map(J::as_f64).collect();
    let size: Vec<f64> = row.get(3)?.as_array()?.iter().filter_map(J::as_f64).collect();
    if cf.len() != 12 || size.len() != 3 || mesh.triangles.is_empty() {
        return None;
    }
    let group = row.get(15).and_then(J::as_u64).unwrap_or(0) as usize;
    let stretch = [0, 1, 2].map(|d| size[d] / initial_size[d].max(1e-6));
    let positions: Vec<[f64; 3]> = mesh.positions.iter().map(|p| [0, 1, 2].map(|d| p[d] * stretch[d])).collect();
    let (mut lo, mut hi) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
    for p in &positions {
        for d in 0..3 {
            lo[d] = lo[d].min(p[d]);
            hi[d] = hi[d].max(p[d]);
        }
    }
    // The finest cells that can be sampled, then coarser (twice as wide each
    // step) until the boxes fit. Only boxes within cells of the surface are
    // kept, so no cell of a hollow shape is filled all the way through.
    for cell in [0.5, 1.0, 2.0, 4.0, 8.0].map(|k| k * SHAPE_FINE) {
        let n = [0, 1, 2].map(|d| (((hi[d] - lo[d]) / cell).ceil() as usize).max(1));
        if n[0] * n[2] > 40_000 || n[1] > 4096 {
            continue;
        }
        let Some(solid) = fill(&positions, &mesh.triangles, lo, n, cell) else { continue };
        let boxes = merge(&solid, n);
        if boxes.len() <= MAX_SHAPE_BOXES {
            return Some(
                boxes
                    .into_iter()
                    .map(|(a, b)| {
                        let centre = [0, 1, 2].map(|d| lo[d] + (a[d] + b[d]) as f64 * cell / 2.0);
                        let extent = [0, 1, 2].map(|d| (b[d] - a[d]) as f64 * cell);
                        crate::convert::collider_row(&cf, &(centre, extent), group)
                    })
                    .collect(),
            );
        }
    }
    None
}

/// The flagged cells of a `n`-wide grid (X fastest, then Y, then Z) merged
/// into boxes of them: each grown along X, then Y, then Z.
pub(crate) fn merge_cells(flagged: &[bool], n: [usize; 2]) -> Vec<([usize; 2], [usize; 2])> {
    let index = |i: usize, j: usize| i + n[0] * j;
    let free = |taken: &[bool], i: usize, j: usize| flagged[index(i, j)] && !taken[index(i, j)];
    let mut taken = vec![false; flagged.len()];
    let mut boxes = Vec::new();
    for j in 0..n[1] {
        for i in 0..n[0] {
            if !free(&taken, i, j) {
                continue;
            }
            let mut i1 = i + 1;
            while i1 < n[0] && free(&taken, i1, j) {
                i1 += 1;
            }
            let mut j1 = j + 1;
            while j1 < n[1] && (i..i1).all(|a| free(&taken, a, j1)) {
                j1 += 1;
            }
            for b in j..j1 {
                for a in i..i1 {
                    taken[index(a, b)] = true;
                }
            }
            boxes.push(([i, j], [i1, j1]));
        }
    }
    boxes
}

/// Which cubes of a grid (`n` cubes of `cell` studs from `lo`; X fastest,
/// then Y, then Z) the closed surface `triangles` reaches into: along 3 x 3
/// vertical rays through each column, the stretches between entering and
/// leaving it. `None` if too many rays cross it an odd number of times (it
/// isn't closed).
fn fill(positions: &[[f64; 3]], triangles: &[[u32; 3]], lo: [f64; 3], n: [usize; 3], cell: f64) -> Option<Vec<bool>> {
    const RAYS: usize = 3;
    // Rays at thirds of each cube, a little off them so they don't run
    // along edges: ray r (along X or Z) at `at(r, d)`.
    const OFF: f64 = 0.0137;
    let at = |r: usize, d: usize| lo[d] + ((r as f64 + 0.5) / RAYS as f64 + OFF) * cell;
    // The rays from `v0` to `v1` along `d` (of `count`).
    let span = |v0: f64, v1: f64, d: usize, count: usize| {
        let r = |v: f64| ((v - lo[d]) / cell - OFF) * RAYS as f64 - 0.5;
        let (first, last) = (r(v0).ceil().max(0.0), r(v1).floor());
        if last < first {
            0..0
        } else {
            first as usize..(last as usize + 1).min(count)
        }
    };
    let (rx, rz) = (n[0] * RAYS, n[2] * RAYS);
    let mut hits: Vec<Vec<f64>> = vec![Vec::new(); rx * rz];
    for t in triangles {
        let [a, b, c] = t.map(|i| positions[i as usize]);
        let area = (b[0] - a[0]) * (c[2] - a[2]) - (c[0] - a[0]) * (b[2] - a[2]);
        if area.abs() < 1e-12 {
            continue;
        }
        let xs = span(a[0].min(b[0]).min(c[0]), a[0].max(b[0]).max(c[0]), 0, rx);
        for k in span(a[2].min(b[2]).min(c[2]), a[2].max(b[2]).max(c[2]), 2, rz) {
            let z = at(k, 2);
            for i in xs.clone() {
                let x = at(i, 0);
                // Where (x, z) falls in the triangle seen from above.
                let u = ((x - a[0]) * (c[2] - a[2]) - (c[0] - a[0]) * (z - a[2])) / area;
                let v = ((b[0] - a[0]) * (z - a[2]) - (x - a[0]) * (b[2] - a[2])) / area;
                if u < 0.0 || v < 0.0 || u + v > 1.0 {
                    continue;
                }
                hits[k * rx + i].push(a[1] + u * (b[1] - a[1]) + v * (c[1] - a[1]));
            }
        }
    }
    let mut solid = vec![false; n[0] * n[1] * n[2]];
    let mut odd = 0usize;
    for (r, ys) in hits.iter_mut().enumerate() {
        ys.sort_by(f64::total_cmp);
        if ys.len() % 2 == 1 {
            odd += 1;
            continue;
        }
        let (i, k) = ((r % rx) / RAYS, (r / rx) / RAYS);
        for pair in ys.chunks(2) {
            let (j0, j1) = ((pair[0] - lo[1]) / cell, (pair[1] - lo[1]) / cell);
            for j in (j0.floor().max(0.0) as usize)..(j1.ceil() as usize).min(n[1]) {
                // Reaching into the cube more than a sliver.
                if (j1.min(j as f64 + 1.0) - j0.max(j as f64)) > 0.05 {
                    solid[i + n[0] * (j + n[1] * k)] = true;
                }
            }
        }
    }
    (odd * 20 <= hits.len()).then_some(solid)
}

/// The solid cubes of a grid `n` as few boxes as a simple sweep finds: each
/// grown along X, then Y, then Z. Corners (first cube, past the last).
pub(crate) fn merge(solid: &[bool], n: [usize; 3]) -> Vec<([usize; 3], [usize; 3])> {
    let index = |i: usize, j: usize, k: usize| i + n[0] * (j + n[1] * k);
    let mut taken = vec![false; solid.len()];
    let free = |taken: &[bool], i: usize, j: usize, k: usize| solid[index(i, j, k)] && !taken[index(i, j, k)];
    let mut boxes = Vec::new();
    for k in 0..n[2] {
        for j in 0..n[1] {
            for i in 0..n[0] {
                if !free(&taken, i, j, k) {
                    continue;
                }
                let mut i1 = i + 1;
                while i1 < n[0] && free(&taken, i1, j, k) {
                    i1 += 1;
                }
                let mut j1 = j + 1;
                while j1 < n[1] && (i..i1).all(|a| free(&taken, a, j1, k)) {
                    j1 += 1;
                }
                let mut k1 = k + 1;
                while k1 < n[2] && (j..j1).all(|b| (i..i1).all(|a| free(&taken, a, b, k1))) {
                    k1 += 1;
                }
                for c in k..k1 {
                    for b in j..j1 {
                        for a in i..i1 {
                            taken[index(a, b, c)] = true;
                        }
                    }
                }
                boxes.push(([i, j, k], [i1, j1, k1]));
            }
        }
    }
    boxes
}

/// Cells per side of a palette texture for `colors` colours.
fn palette_side(colors: usize) -> usize {
    (colors as f64).sqrt().ceil().max(1.0) as usize
}

/// The PNG for a meshed union's `palette` (see [`meshed_union`]).
pub fn palette_png(palette: &[[u8; 3]]) -> Vec<u8> {
    let side = palette_side(palette.len());
    let pixels = side * CELL;
    let mut rgb = vec![0u8; pixels * pixels * 3];
    for y in 0..pixels {
        for x in 0..pixels {
            let n = (y / CELL) * side + x / CELL;
            let c = palette.get(n).copied().unwrap_or([0; 3]);
            rgb[(y * pixels + x) * 3..][..3].copy_from_slice(&c);
        }
    }
    crate::terrain::png(pixels, pixels, &rgb)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_v5_payload(normals: u16, colors: u16, indices: u32) -> Vec<u8> {
        let mut d = Vec::new();
        d.extend(3u16.to_le_bytes());
        for n in 0..3 {
            for v in [n as f32, 0.0, 0.0] { d.extend(v.to_le_bytes()); }
        }
        d.extend(normals.to_le_bytes());
        d.extend((u32::from(normals) * 6).to_le_bytes());
        d.extend(vec![0; normals as usize * 6]);
        d.extend(colors.to_le_bytes());
        d.extend(vec![255; colors as usize * 4]);
        d.extend(0u16.to_le_bytes());
        d.extend(0u16.to_le_bytes());
        d.extend(0u16.to_le_bytes());
        d.extend(0u32.to_le_bytes());
        d.extend(indices.to_le_bytes());
        d.extend(3u32.to_le_bytes());
        d.extend([2, 0, 0]);
        d.push(2);
        d.extend(0u32.to_le_bytes());
        d.extend(0u32.to_le_bytes());
        d
    }

    #[test]
    fn v5_rejects_out_of_range_attributes_and_impossible_index_count() {
        assert!(parse_v5(&test_v5_payload(3, 3, 3)).is_ok());
        assert!(parse_v5(&test_v5_payload(1, 3, 3)).is_err());
        assert!(parse_v5(&test_v5_payload(3, 1, 3)).is_err());
        assert!(parse_v5(&test_v5_payload(3, 3, 4)).is_err());
    }

    /// A MeshData for a 2x2x2 cube's two faces: `+x` red, `-x` blue.
    fn cube_faces(version: u32, clockwise: bool) -> Vec<u8> {
        let mut d = b"CSGMDL".to_vec();
        d.extend(version.to_le_bytes());
        d.extend([b'0'; 16]);
        d.extend([0u8; 16]);
        let quads: [([f32; 3], [u8; 3]); 2] = [([1.0, 0.0, 0.0], [255, 0, 0]), ([-1.0, 0.0, 0.0], [0, 0, 255])];
        d.extend(8u32.to_le_bytes());
        d.extend(84u32.to_le_bytes());
        for (normal, color) in quads {
            for (y, z) in [(-1.0f32, -1.0f32), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
                let mut v = Vec::new();
                for x in [normal[0], y, z] {
                    v.extend(x.to_le_bytes());
                }
                for x in normal {
                    v.extend(x.to_le_bytes());
                }
                v.extend(color);
                v.push(255);
                v.resize(84, 0);
                d.extend(v);
            }
        }
        let mut indices: Vec<u32> = Vec::new();
        for (q, flip) in [(0u32, false), (4, true)] {
            for t in [[0, 1, 2], [0, 2, 3]] {
                let t = t.map(|i| i + q);
                indices.extend(if flip != clockwise { [t[0], t[2], t[1]] } else { t });
            }
        }
        d.extend((indices.len() as u32).to_le_bytes());
        for i in indices {
            d.extend(i.to_le_bytes());
        }
        if version == 4 {
            d.extend(2u32.to_le_bytes());
            d.extend([0u32, 12].iter().flat_map(|x| x.to_le_bytes()));
        }
        d.iter().enumerate().map(|(i, &b)| b ^ KEY[i % KEY.len()]).collect()
    }

    fn row(size: [f64; 3]) -> J {
        json!(["Union", "Part", [0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1], size, [0.5, 0.5, 0.5], "Plastic", 0, 0, true, true,
               "Block", false, [], ["Smooth", "Smooth", "Smooth", "Smooth", "Smooth", "Smooth"], [], 0, []])
    }

    #[test]
    fn reads_both_versions() {
        for version in [2, 4] {
            let mesh = parse(&cube_faces(version, false)).unwrap();
            assert_eq!(mesh.positions.len(), 8);
            assert_eq!(mesh.triangles.len(), 4);
            assert_eq!(mesh.colors[0], [255, 0, 0]);
            assert_eq!(mesh.normals[4], [-1.0, 0.0, 0.0]);
        }
        assert!(parse(&cube_faces(2, false)[..60]).is_err());
    }

    #[test]
    fn small_unions_become_one_meshed_part() {
        let mesh = parse(&cube_faces(2, false)).unwrap();
        let instead = vec![json!(["piece"])];
        // Resized to twice its size along X since it was made.
        let meshed = meshed_union(&row([4.0, 2.0, 2.0]), [2.0, 2.0, 2.0], false, &mesh, &instead).unwrap();
        let m = &meshed[11];
        assert_eq!(m[1], "FileMesh");
        assert_eq!(m[4], json!([4.0, 2.0, 2.0]));
        assert_eq!(m[7]["instead"], json!(instead));
        // Two colours: a palette, and the mesh's UVs point into it.
        assert_eq!(m[7]["palette"], json!([[255, 0, 0], [0, 0, 255]]));
        assert!(palette_png(&[[255, 0, 0], [0, 0, 255]]).starts_with(&[137, 80, 78, 71]));
        // Two faces of a cube enclose a third of its box: hollow, so it can't
        // be touched. A whole cube keeps its collision.
        assert_eq!(meshed[8], json!(false));
        let corners: Vec<[f64; 3]> = (0..8).map(|i| [0, 1, 2].map(|d| if i >> d & 1 == 1 { 1.0 } else { -1.0 })).collect();
        let quads = [[0, 2, 6, 4], [1, 5, 7, 3], [0, 4, 5, 1], [2, 3, 7, 6], [0, 1, 3, 2], [4, 6, 7, 5]];
        let cube = CsgMesh {
            normals: vec![[0.0, 1.0, 0.0]; 8],
            colors: vec![[9, 9, 9]; 8],
            triangles: quads.iter().flat_map(|q: &[u32; 4]| [[q[0], q[1], q[2]], [q[0], q[2], q[3]]]).collect(),
            positions: corners,
        };
        assert!(cube.volume().abs() > 7.99);
        let solid = meshed_union(&row([2.0, 2.0, 2.0]), [2.0, 2.0, 2.0], false, &cube, &instead).unwrap();
        assert_eq!(solid[8], json!(true));
        assert_eq!(solid[4], json!([9.0 / 255.0, 9.0 / 255.0, 9.0 / 255.0]));
        // Wound the other way round: turned over.
        assert!(mesh.volume() > 0.0);
        assert!(parse(&cube_faces(2, true)).unwrap().volume() < 0.0);
        // The union's own colour: no palette.
        let plain = meshed_union(&row([2.0, 2.0, 2.0]), [2.0, 2.0, 2.0], true, &mesh, &instead).unwrap();
        assert!(plain[11][7].get("palette").is_none());
        // Big unions are rebuilt from parts.
        assert!(meshed_union(&row([9.0, 2.0, 2.0]), [2.0, 2.0, 2.0], false, &mesh, &instead).is_none());
    }

    #[test]
    fn big_shapes_are_split_into_meshes() {
        // A strip of quads along X, more triangles than one mesh takes.
        let quads = MAX_TRIANGLES / 2 + 10;
        let mut mesh = CsgMesh::default();
        for q in 0..=quads {
            for z in [0.0, 1.0] {
                mesh.positions.push([q as f64 - quads as f64 / 2.0, 0.0, z]);
                mesh.normals.push([0.0, 1.0, 0.0]);
                mesh.colors.push([9, 9, 9]);
            }
        }
        for q in 0..quads as u32 {
            let (a, b, c, d) = (2 * q, 2 * q + 1, 2 * q + 2, 2 * q + 3);
            mesh.triangles.extend([[a, b, d], [a, d, c]]);
        }
        let mut union = row([quads as f64, 1.0, 1.0]);
        union[12] = json!([["Decal"]]);
        let collider = json!(["Collider"]);
        let instead = vec![json!(["piece"])];
        let first = union_shape(&union, [quads as f64, 1.0, 1.0], false, &mesh, &instead, std::slice::from_ref(&collider)).unwrap();
        let with = first[11][7]["with"].as_array().unwrap();
        // Two pieces, each half the strip, then the collider.
        assert_eq!(with.len(), 2);
        assert_eq!(with[1], collider);
        let second = &with[0];
        assert_eq!(second[11][7]["more"], json!(true));
        assert_eq!(second[11][7]["instead"], json!([]));
        assert_eq!(first[11][7]["instead"], json!(instead));
        assert_eq!((first[8].clone(), second[8].clone()), (json!(false), json!(false)));
        assert_eq!((first[12].clone(), second[12].clone()), (json!([["Decal"]]), json!([])));
        let (a, b) = (first[11][4][0].as_f64().unwrap(), second[11][4][0].as_f64().unwrap());
        assert!((a + b - quads as f64).abs() < 2.0, "{a} + {b}");
        let (oa, ob) = (first[11][5][0].as_f64().unwrap(), second[11][5][0].as_f64().unwrap());
        assert!(oa < 0.0 && ob > 0.0, "{oa} {ob}");
        // Without colliders, the shape collides as the union's box did.
        let alone = union_shape(&union, [quads as f64, 1.0, 1.0], false, &mesh, &instead, &[]).unwrap();
        assert_eq!(alone[8], json!(true));
    }

    #[test]
    fn union_shapes_wear_their_material_in_their_colours() {
        // A concrete union of a red part and a blue one.
        let mesh = parse(&cube_faces(4, false)).unwrap();
        let mut union = row([2.0, 2.0, 2.0]);
        union[5] = json!("Concrete");
        let red = union_shape(&union, [2.0, 2.0, 2.0], false, &mesh, &[], &[]).unwrap();
        let with = red[11][7]["with"].as_array().unwrap();
        assert_eq!(with.len(), 1);
        let blue = &with[0];
        for (piece, color) in [(&red, [1.0, 0.0, 0.0]), (blue, [0.0, 0.0, 1.0])] {
            assert_eq!(piece[5], json!("Concrete"));
            assert_eq!(piece[11][3], json!("rbxassetid://9920484153"));
            assert_eq!(piece[11][6], json!(color));
            assert!(piece[11][7].get("palette").is_none());
        }
        assert_eq!(blue[11][7]["more"], json!(true));
        let gltf = red[11][7]["gltf"].as_str().unwrap();
        assert!(gltf.contains("TEXCOORD_0"));
        // Neon draws as itself: its colour, no texture.
        union[5] = json!("Neon");
        let neon = union_shape(&union, [2.0, 2.0, 2.0], false, &mesh, &[], &[]).unwrap();
        assert_eq!((neon[11][3].clone(), neon[4].clone()), (json!(""), json!([1.0, 0.0, 0.0])));
        // In the union's own colour: one piece, that colour.
        union[5] = json!("Concrete");
        let plain = union_shape(&union, [2.0, 2.0, 2.0], true, &mesh, &[], &[]).unwrap();
        assert!(plain[11][7].get("with").is_none());
        assert_eq!(plain[11][6], json!([128.0 / 255.0, 128.0 / 255.0, 128.0 / 255.0]));
    }

    /// A closed box from `lo` to `hi`, added to `mesh`.
    fn add_box(mesh: &mut CsgMesh, lo: [f64; 3], hi: [f64; 3]) {
        let base = mesh.positions.len() as u32;
        for i in 0..8 {
            mesh.positions.push([0, 1, 2].map(|d| if i >> d & 1 == 1 { hi[d] } else { lo[d] }));
            mesh.normals.push([0.0, 1.0, 0.0]);
            mesh.colors.push([9, 9, 9]);
        }
        for q in [[0, 2, 6, 4], [1, 5, 7, 3], [0, 4, 5, 1], [2, 3, 7, 6], [0, 1, 3, 2], [4, 6, 7, 5]] {
            let q = q.map(|i: u32| i + base);
            mesh.triangles.extend([[q[0], q[1], q[2]], [q[0], q[2], q[3]]]);
        }
    }

    #[test]
    fn shapes_collide_as_boxes_filling_them() {
        // Two pillars 1 wide and 4 tall, 2 apart (a doorway), under a lintel.
        let mut mesh = CsgMesh::default();
        add_box(&mut mesh, [-2.0, -2.0, -0.5], [-1.0, 1.0, 0.5]);
        add_box(&mut mesh, [1.0, -2.0, -0.5], [2.0, 1.0, 0.5]);
        add_box(&mut mesh, [-2.0, 1.0, -0.5], [2.0, 2.0, 0.5]);
        let mut union = row([4.0, 4.0, 1.0]);
        union[2] = json!([10, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1]);
        let boxes = shape_colliders(&union, [4.0, 4.0, 1.0], &mesh).unwrap();
        assert!(!boxes.is_empty() && boxes.len() <= 6, "{}", boxes.len());
        let volume: f64 = boxes.iter().map(|b| b[3].as_array().unwrap().iter().map(|x| x.as_f64().unwrap()).product::<f64>()).sum();
        // 3 + 3 + 4 cubic studs, cubes reached into counted.
        assert!((10.0..=13.0).contains(&volume), "{volume}");
        // Nothing in the doorway (x -1..1, y below 1), and placed with the
        // union (centred on x = 10).
        for b in &boxes {
            let (c, s): (Vec<f64>, Vec<f64>) = (
                b[2].as_array().unwrap().iter().map(|x| x.as_f64().unwrap()).collect(),
                b[3].as_array().unwrap().iter().map(|x| x.as_f64().unwrap()).collect(),
            );
            let (x0, x1, y0) = (c[0] - 10.0 - s[0] / 2.0, c[0] - 10.0 + s[0] / 2.0, c[1] - s[1] / 2.0);
            assert!(y0 >= 0.99 || x1 <= -0.99 || x0 >= 0.99, "{b}");
            assert_eq!(b[6], json!(1));
            assert_eq!(b[8], json!(true));
        }
        // Stretched to twice the height since it was made: twice as tall.
        let mut tall = union.clone();
        tall[3] = json!([4.0, 8.0, 1.0]);
        let stretched = shape_colliders(&tall, [4.0, 4.0, 1.0], &mesh).unwrap();
        let top = stretched.iter().map(|b| b[2][1].as_f64().unwrap() + b[3][1].as_f64().unwrap() / 2.0).fold(f64::MIN, f64::max);
        assert!((top - 4.0).abs() < 0.6, "{top}");
    }

    #[test]
    fn union_shapes_in_many_looks_are_one_shape_in_a_palette() {
        let mut mesh = CsgMesh::default();
        for n in 0..(MAX_LOOKS + 1) {
            let x = n as f64 * 2.0;
            add_box(&mut mesh, [x, 0.0, 0.0], [x + 1.0, 1.0, 1.0]);
            let k = mesh.colors.len();
            for c in &mut mesh.colors[k - 8..] {
                *c = [n as u8, 0, 0];
            }
        }
        let width = MAX_LOOKS as f64 * 2.0 + 1.0;
        let shape = union_shape(&row([width, 1.0, 1.0]), [width, 1.0, 1.0], false, &mesh, &[], &[]).unwrap();
        assert!(shape[11][7].get("with").is_none());
        assert_eq!(shape[11][7]["palette"].as_array().unwrap().len(), MAX_LOOKS + 1);
        assert_eq!(shape[11][3], json!(""));
        // In the union's own colour: that colour, no palette.
        let plain = union_shape(&row([width, 1.0, 1.0]), [width, 1.0, 1.0], true, &mesh, &[], &[]).unwrap();
        assert!(plain[11][7].get("palette").is_none());
        assert_eq!(plain[4], json!([128.0 / 255.0, 128.0 / 255.0, 128.0 / 255.0]));
    }

    #[test]
    fn faces_covered_flat() {
        // A doorway: the front and back are 10 of 16 square studs, the top
        // all lintel, the bottom the two pillars' feet, the sides whole.
        let mut mesh = CsgMesh::default();
        add_box(&mut mesh, [-2.0, -2.0, -0.5], [-1.0, 1.0, 0.5]);
        add_box(&mut mesh, [1.0, -2.0, -0.5], [2.0, 1.0, 0.5]);
        add_box(&mut mesh, [-2.0, 1.0, -0.5], [2.0, 2.0, 0.5]);
        let cover = flat_faces(&mesh);
        let want = [1.0, 0.5, 1.0, 1.0, 0.625, 0.625];
        assert!((0..6).all(|f| (cover[f] - want[f]).abs() < 1e-9), "{cover:?}");
        // A ball-like shape touches its box only at points.
        let mut ball = CsgMesh::default();
        for p in [[1.0, 0.0, 0.0], [-1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, -1.0, 0.0], [0.0, 0.0, 1.0], [0.0, 0.0, -1.0]] {
            ball.positions.push(p);
            ball.normals.push(p);
            ball.colors.push([9, 9, 9]);
        }
        ball.triangles = vec![[0, 2, 4], [2, 1, 4], [1, 3, 4], [3, 0, 4], [2, 0, 5], [1, 2, 5], [3, 1, 5], [0, 3, 5]];
        assert_eq!(flat_faces(&ball), [0.0; 6]);
    }
}

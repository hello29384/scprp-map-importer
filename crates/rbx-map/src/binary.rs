//! Binary `.rbxl` reader.
//!
//! A direct port of the Python `binary()` reader. It intentionally decodes only
//! geometry-relevant classes and properties; everything else is skipped without
//! being interpreted (so no scripts are ever executed or even fully parsed).
//!
//! The numeric primitives reproduce Roblox's encodings byte-for-byte:
//!   * integers/referents are stored transposed (byte-plane interleaved),
//!     big-endian, zigzag-encoded;
//!   * f32 values have their sign bit rotated to the LSB;
//!   * Vector3/Color3 are stored as separate interleaved planes per component;
//!   * CFrame rotations are either a 1-byte "rotation id" or 9 raw f32.

use crate::binary_filter::{is_geometry_class, wanted_property};
use crate::error::{Error, Result};
use crate::model::{Document, Node, Ref, Value};
use rayon::prelude::*;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};

/// 14-byte file signature: `<roblox!` + 0x89 0xFF 0x0D 0x0A 0x1A 0x0A.
const SIGNATURE: &[u8] = b"<roblox!\x89\xff\r\n\x1a\n";

/// A forward-only cursor over a byte slice with the exact reads the format uses.
struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Cursor { data, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    fn at_end(&self) -> bool {
        self.pos >= self.data.len()
    }

    fn take(&mut self, count: usize) -> Result<&'a [u8]> {
        if count > self.remaining() {
            return Err(Error::format("Unexpected end of data"));
        }
        let slice = &self.data[self.pos..self.pos + count];
        self.pos += count;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u16_le(&mut self) -> Result<u16> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn u32_le(&mut self) -> Result<u32> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    /// A length-prefixed UTF-8 string (u32 length). Roblox strings are bytes;
    /// we keep them lossless via `from_utf8_lossy` only as a last resort, but
    /// names/ids are ASCII in practice.
    fn string(&mut self) -> Result<String> {
        let len = self.u32_le()? as usize;
        let bytes = self.take(len)?;
        Ok(String::from_utf8_lossy(bytes).into_owned())
    }

    /// `count` transposed big-endian unsigned ints of `width` bytes each.
    fn uints(&mut self, count: usize, width: usize) -> Result<Vec<u64>> {
        let raw = self.take(count * width)?;
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            let mut v: u64 = 0;
            for j in 0..width {
                v = (v << 8) | raw[i + j * count] as u64;
            }
            out.push(v);
        }
        Ok(out)
    }

    /// `count` zigzag-decoded signed 32-bit ints (transposed, width 4).
    fn ints(&mut self, count: usize) -> Result<Vec<i64>> {
        let raw = self.uints(count, 4)?;
        Ok(raw
            .into_iter()
            .map(|x| {
                let x = x as u32;
                ((x >> 1) as i64) ^ -((x & 1) as i64)
            })
            .collect())
    }

    /// `count` accumulated referents (zigzag deltas).
    fn refs(&mut self, count: usize) -> Result<Vec<Ref>> {
        let mut out = Vec::with_capacity(count);
        let mut current: Ref = 0;
        for delta in self.ints(count)? {
            current += delta;
            out.push(current);
        }
        Ok(out)
    }

    /// Visit `count` zigzag ints in order without materialising them. Table
    /// readers use this to consume a declared entry count while retaining only
    /// the entries the wire values actually reference. `take` validates the
    /// byte length before any storage is reserved.
    fn for_each_int(&mut self, count: usize, mut visit: impl FnMut(i64)) -> Result<()> {
        let len = count
            .checked_mul(4)
            .ok_or_else(|| Error::format("Integer count overflow"))?;
        let raw = self.take(len)?;
        for i in 0..count {
            let mut v: u64 = 0;
            for j in 0..4 {
                v = (v << 8) | raw[i + j * count] as u64;
            }
            let x = v as u32;
            visit(((x >> 1) as i64) ^ -((x & 1) as i64));
        }
        Ok(())
    }

    /// Accumulate `count` referent deltas, retaining only the last `keep`.
    /// The Content object table pops from the back, so a file declaring more
    /// entries than it references must not make us reserve all of them.
    fn refs_keep_last(&mut self, count: usize, keep: usize) -> Result<Vec<Ref>> {
        let mut last = VecDeque::with_capacity(keep);
        let mut current: Ref = 0;
        self.for_each_int(count, |delta| {
            current += delta;
            if keep > 0 {
                if last.len() == keep {
                    last.pop_front();
                }
                last.push_back(current);
            }
        })?;
        Ok(last.into_iter().collect())
    }

    /// `count` f32 values in Roblox's rotated-sign encoding (transposed).
    fn floats(&mut self, count: usize) -> Result<Vec<f64>> {
        let raw = self.uints(count, 4)?;
        Ok(raw
            .into_iter()
            .map(|x| {
                let x = x as u32;
                let bits = (x >> 1) | ((x & 1) << 31);
                f32::from_bits(bits) as f64
            })
            .collect())
    }

    /// `count` vectors of `dimensions` components, each component stored as its
    /// own interleaved plane, then transposed into per-instance tuples.
    fn vectors(&mut self, count: usize, dimensions: usize) -> Result<Vec<Vec<f64>>> {
        let mut planes = Vec::with_capacity(dimensions);
        for _ in 0..dimensions {
            planes.push(self.floats(count)?);
        }
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            let mut tuple = Vec::with_capacity(dimensions);
            for plane in &planes {
                tuple.push(plane[i]);
            }
            out.push(tuple);
        }
        Ok(out)
    }

    /// `count` little-endian f64 doubles (sequential, not interleaved).
    fn doubles(&mut self, count: usize) -> Result<Vec<f64>> {
        let raw = self.take(count * 8)?;
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            let mut b = [0u8; 8];
            b.copy_from_slice(&raw[i * 8..i * 8 + 8]);
            out.push(f64::from_le_bytes(b));
        }
        Ok(out)
    }
}

/// Rotation matrix for a CFrame "rotation id" byte, matching the Python
/// `rotation()` table. Returns 9 values row-major (R00..R22).
fn rotation(code: u8) -> Result<Vec<f64>> {
    const AXES: [[f64; 3]; 6] = [
        [1.0, 0.0, 0.0],
        [0.0, 1.0, 0.0],
        [0.0, 0.0, 1.0],
        [-1.0, 0.0, 0.0],
        [0.0, -1.0, 0.0],
        [0.0, 0.0, -1.0],
    ];
    let idx = (code as i32) - 1;
    let a = (idx / 6) as usize;
    let b = (idx % 6) as usize;
    if a >= 6 || b >= 6 || a % 3 == b % 3 {
        return Err(Error::format(format!("Invalid CFrame rotation id {code}")));
    }
    let x = AXES[a];
    let y = AXES[b];
    // z = x cross y
    let z = [
        x[1] * y[2] - x[2] * y[1],
        x[2] * y[0] - x[0] * y[2],
        x[0] * y[1] - x[1] * y[0],
    ];
    // Flatten as rows of zip(x, y, z): [x0,y0,z0, x1,y1,z1, x2,y2,z2].
    Ok(vec![x[0], y[0], z[0], x[1], y[1], z[1], x[2], y[2], z[2]])
}

/// Wire types [`values`] understands.
const DECODED_KINDS: &[u8] = &[
    0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x0B, 0x0C, 0x0D, 0x0E, 0x10, 0x12, 0x13, 0x1A, 0x1C,
    0x1E, 0x20, 0x22,
];

/// An `Optional` value (wire type 0x1E) declares a second wire type that is
/// decoded recursively. A hostile file can declare 0x1E as its own inner type
/// over and over and exhaust the call stack before the cursor runs out, crashing
/// the parser instead of returning a format error. Real files never nest these
/// more than a level or two.
const MAX_VALUE_DEPTH: usize = 32;

/// How many URI and object table entries a Content value actually consumes,
/// derived from its tags alone. These are the only capacities the decoder
/// reserves: a file-declared table length is a byte count to consume, never an
/// allocation size. An unknown type tag is rejected here, before any table is
/// read.
fn content_table_capacities(tags: &[i64]) -> Result<(usize, usize)> {
    let mut uris = 0usize;
    let mut objects = 0usize;
    for &tag in tags {
        match tag {
            0 => {}
            1 => uris = uris.saturating_add(1),
            2 => objects = objects.saturating_add(1),
            other => {
                return Err(Error::format(format!("Unsupported Content type tag {other}")))
            }
        }
    }
    Ok((uris, objects))
}

/// Decode `count` values of the given wire `kind` into per-instance [`Value`]s.
fn values(c: &mut Cursor, kind: u8, count: usize) -> Result<Vec<Value>> {
    values_inner(c, kind, count, 0)
}

fn values_inner(c: &mut Cursor, kind: u8, count: usize, depth: usize) -> Result<Vec<Value>> {
    let out: Vec<Value> = match kind {
        // String
        // String, or raw bytes when it isn't UTF-8 (e.g. a union's ChildData,
        // which is a whole embedded model file).
        0x01 => {
            let mut v = Vec::with_capacity(count);
            for _ in 0..count {
                let len = c.u32_le()? as usize;
                let bytes = c.take(len)?;
                v.push(match std::str::from_utf8(bytes) {
                    Ok(s) => Value::Str(s.to_string()),
                    Err(_) => Value::Bytes(bytes.into()),
                });
            }
            v
        }
        // Bool
        0x02 => c
            .take(count)?
            .iter()
            .map(|&b| Value::Bool(b != 0))
            .collect(),
        // Int (zigzag)
        0x03 => c
            .ints(count)?
            .into_iter()
            .map(|n| Value::Num(n as f64))
            .collect(),
        // Float (rotated f32)
        0x04 => c.floats(count)?.into_iter().map(Value::Num).collect(),
        // Double (sequential f64)
        0x05 => c.doubles(count)?.into_iter().map(Value::Num).collect(),
        // Raw uint32-ish tokens: BrickColor / Enum / SharedString index.
        0x0B | 0x12 | 0x1C => c
            .uints(count, 4)?
            .into_iter()
            .map(|n| Value::Num(n as f64))
            .collect(),
        // Color3 (0x0C) and Vector3 (0x0E): three interleaved f32 planes.
        0x0C | 0x0E => c.vectors(count, 3)?.into_iter().map(Value::Vec).collect(),
        // Vector2: two interleaved f32 planes.
        0x0D => c.vectors(count, 2)?.into_iter().map(Value::Vec).collect(),
        // CFrame: per-instance rotation, then interleaved positions.
        0x10 => {
            let mut matrices: Vec<Vec<f64>> = Vec::with_capacity(count);
            for _ in 0..count {
                let code = c.u8()?;
                if code != 0 {
                    matrices.push(rotation(code)?);
                } else {
                    let raw = c.take(36)?; // 9 f32
                    let mut m = Vec::with_capacity(9);
                    for k in 0..9 {
                        let mut b = [0u8; 4];
                        b.copy_from_slice(&raw[k * 4..k * 4 + 4]);
                        m.push(f32::from_le_bytes(b) as f64);
                    }
                    matrices.push(m);
                }
            }
            let positions = c.vectors(count, 3)?;
            positions
                .into_iter()
                .zip(matrices)
                .map(|(mut xyz, matrix)| {
                    xyz.extend(matrix);
                    Value::Vec(xyz) // 12 floats: position (3) + rotation (9)
                })
                .collect()
        }
        // UDim: a scale plane (f32), then an offset plane (i32).
        0x06 => {
            let scale = c.floats(count)?;
            let offset = c.ints(count)?;
            scale
                .into_iter()
                .zip(offset)
                .map(|(s, o)| Value::Vec(vec![s, o as f64]))
                .collect()
        }
        // UDim2: X scale, Y scale (f32 planes), then X offset, Y offset (i32).
        0x07 => {
            let xs = c.floats(count)?;
            let ys = c.floats(count)?;
            let xo = c.ints(count)?;
            let yo = c.ints(count)?;
            (0..count)
                .map(|i| Value::Vec(vec![xs[i], xo[i] as f64, ys[i], yo[i] as f64]))
                .collect()
        }
        // Font: per value, sequentially: family, weight (u16), style (u8),
        // cached face id (unused).
        0x20 => {
            let mut v = Vec::with_capacity(count);
            for _ in 0..count {
                let family = c.string()?;
                let weight = c.u16_le()?;
                let style = c.u8()?;
                c.string()?;
                v.push(Value::Font {
                    family,
                    weight,
                    style,
                });
            }
            v
        }
        // Content: interleaved type tags, then URI and object tables. rbx-dom
        // pushes URIs at the front and pops from the back (preserving their
        // serialized order); object references are popped from the back.
        0x22 => {
            let tags = c.ints(count)?;
            // Reserve only what the tags consume. The declared table lengths
            // below are byte counts to walk over, not allocation sizes, so a
            // hostile count cannot buy a multi-gigabyte reservation here.
            let (uri_cap, object_cap) = content_table_capacities(&tags)?;
            let uri_count = c.u32_le()? as usize;
            if uri_count > c.remaining() / 4 {
                return Err(Error::format("Content URI count exceeds remaining data"));
            }
            if uri_cap > uri_count {
                return Err(Error::format("Content tag points past URI table"));
            }
            let mut uris = VecDeque::with_capacity(uri_cap);
            for i in 0..uri_count {
                let len = c.u32_le()? as usize;
                let bytes = c.take(len)?;
                // `pop_back` consumes entries in read order; entries the tags
                // never reference are walked over and discarded.
                if i < uri_cap {
                    uris.push_front(String::from_utf8_lossy(bytes).into_owned());
                }
            }
            let object_count = c.u32_le()? as usize;
            if object_count > c.remaining() / 4 {
                return Err(Error::format("Content object count exceeds remaining data"));
            }
            if object_cap > object_count {
                return Err(Error::format("Content tag points past object table"));
            }
            let mut objects = c.refs_keep_last(object_count, object_cap)?;
            let external_count = c.u32_le()? as usize;
            let external_bytes = external_count
                .checked_mul(4)
                .ok_or_else(|| Error::format("Content trailing-data count overflow"))?;
            c.take(external_bytes)?;

            let mut v = Vec::with_capacity(count);
            for tag in tags {
                let value = match tag {
                    0 => Value::Null,
                    1 => uris
                        .pop_back()
                        .map(Value::Str)
                        .ok_or_else(|| Error::format("Content tag points past URI table"))?,
                    2 => objects
                        .pop()
                        .map(Value::Ref)
                        .ok_or_else(|| Error::format("Content tag points past object table"))?,
                    other => {
                        return Err(Error::format(format!(
                            "Unsupported Content type tag {other}"
                        )))
                    }
                };
                v.push(value);
            }
            v
        }
        // Referent
        0x13 => c.refs(count)?.into_iter().map(Value::Ref).collect(),
        // Color3uint8: three byte planes, normalised to 0..1.
        0x1A => {
            let raw = c.take(count * 3)?;
            let mut v = Vec::with_capacity(count);
            for i in 0..count {
                v.push(Value::Vec(vec![
                    raw[i] as f64 / 255.0,
                    raw[i + count] as f64 / 255.0,
                    raw[i + 2 * count] as f64 / 255.0,
                ]));
            }
            v
        }
        // Optional value (e.g. OptionalCoordinateFrame): inner values masked by
        // a presence byte array.
        0x1E => {
            if depth >= MAX_VALUE_DEPTH {
                return Err(Error::format(format!(
                    "Property values nested more than {MAX_VALUE_DEPTH} levels deep"
                )));
            }
            let inner_kind = c.u8()?;
            let inner = values_inner(c, inner_kind, count, depth + 1)?;
            if c.u8()? != 0x02 {
                return Err(Error::format("Optional value missing bool presence flags"));
            }
            let present = c.take(count)?;
            inner
                .into_iter()
                .zip(present.iter())
                .map(|(v, &p)| if p != 0 { v } else { Value::Null })
                .collect()
        }
        other => {
            return Err(Error::format(format!(
                "Unsupported property wire type 0x{other:02X}"
            )));
        }
    };
    Ok(out)
}

/// Decompress a chunk body: zstd if it carries the zstd magic, else LZ4 block.
fn decompress(data: &[u8], expected: usize) -> Result<Vec<u8>> {
    if data.len() >= 4 && data[0..4] == [0x28, 0xB5, 0x2F, 0xFD] {
        crate::compress::zstd_decode(data, expected)
    } else {
        crate::compress::lz4_block(data, expected)
    }
}

type Chunk<'a> = ([u8; 4], &'a [u8], usize, usize);

/// How many chunks (and how many decompressed bytes) are decompressed at
/// once. Big places have hundreds; holding every body at the same time costs
/// as much memory as the whole decompressed file, so chunks are handled in
/// bounded batches instead.
const DECOMPRESS_BATCH: usize = 8;
const DECOMPRESS_BATCH_BYTES: usize = 64 * 1024 * 1024;

/// The end of the batch starting at `start` (always at least one chunk).
fn batch_end(chunks: &[Chunk], start: usize) -> usize {
    let mut end = start;
    let mut bytes = 0usize;
    while end < chunks.len() {
        let (_, raw, packed, unpacked) = chunks[end];
        let size = if packed != 0 { unpacked } else { raw.len() };
        if end > start
            && (end - start >= DECOMPRESS_BATCH
                || bytes.saturating_add(size) > DECOMPRESS_BATCH_BYTES)
        {
            break;
        }
        bytes = bytes.saturating_add(size);
        end += 1;
    }
    end
}

/// Yields each chunk's body in order, decompressing only the batch it is
/// currently working through (on every core).
struct Bodies<'a> {
    chunks: &'a [Chunk<'a>],
    next: usize,
    ready: std::vec::IntoIter<Result<Cow<'a, [u8]>>>,
}

impl<'a> Bodies<'a> {
    fn new(chunks: &'a [Chunk<'a>]) -> Self {
        Bodies {
            chunks,
            next: 0,
            ready: Vec::new().into_iter(),
        }
    }
}

impl<'a> Iterator for Bodies<'a> {
    type Item = Result<Cow<'a, [u8]>>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(body) = self.ready.next() {
            return Some(body);
        }
        if self.next >= self.chunks.len() {
            return None;
        }
        let end = batch_end(self.chunks, self.next);
        let batch: Vec<Result<Cow<[u8]>>> = self.chunks[self.next..end]
            .par_iter()
            .map(|&(_, raw, packed, unpacked)| {
                if packed != 0 {
                    decompress(raw, unpacked).map(Cow::Owned)
                } else {
                    // Uncompressed chunks stay borrowed: copying the biggest
                    // ones (INST/PRNT are usually stored as-is) would double
                    // their memory for no reason.
                    Ok(Cow::Borrowed(raw))
                }
            })
            .collect();
        self.next = end;
        self.ready = batch.into_iter();
        self.ready.next()
    }
}

/// Parse a binary place/model file into a [`Document`].
pub fn read_binary(data: &[u8]) -> Result<Document> {
    let mut r = Cursor::new(data);

    if r.take(SIGNATURE.len())? != SIGNATURE {
        return Err(Error::format("Not a Roblox binary file (bad signature)"));
    }
    if r.u16_le()? != 0 {
        return Err(Error::format("Unsupported binary format version"));
    }
    let class_count = r.u32_le()? as usize;
    let node_count = r.u32_le()? as usize;
    r.take(8)?; // reserved

    // class_id -> (class_name, referents for that class)
    let mut classes: HashMap<u32, (String, Vec<Ref>)> = HashMap::new();
    let mut nodes: HashMap<Ref, Node> = HashMap::new();
    let mut order: Vec<Ref> = Vec::new();
    // Running total of instances declared by INST chunks. Checked against the
    // header on every chunk, before `refs` reserves storage, so a mismatched
    // file fails immediately instead of after it has filled `nodes`/`order`.
    let mut declared_instances: usize = 0;
    let mut ended = false;
    // Shared strings (SSTR chunk): properties of type 0x1C index into this.
    let mut shared: Vec<std::sync::Arc<[u8]>> = Vec::new();

    // The chunks we read, up to END; then their bodies, decompressed on every
    // core; then each read in order.
    let mut chunks: Vec<([u8; 4], &[u8], usize, usize)> = Vec::new();
    while !r.at_end() {
        let tag: [u8; 4] = r.take(4)?.try_into().expect("took 4 bytes");
        let packed = r.u32_le()? as usize;
        let unpacked = r.u32_le()? as usize;
        r.take(4)?; // reserved

        if unpacked > 512 * 1024 * 1024 {
            return Err(Error::format("Chunk too large"));
        }

        let raw = r.take(if packed != 0 { packed } else { unpacked })?;
        let known = matches!(&tag, b"INST" | b"PROP" | b"PRNT" | b"SSTR" | b"END\0");
        if !known {
            continue;
        }
        chunks.push((tag, raw, packed, unpacked));
        if &tag == b"END\0" {
            break;
        }
    }
    for (&(tag, ..), body) in chunks.iter().zip(Bodies::new(&chunks)) {
        let body = body?;
        let mut c = Cursor::new(body.as_ref());
        let mut decoded_prop = false;

        match tag.as_slice() {
            b"SSTR" => {
                // Version, count, then per string: a 16-byte hash and the bytes.
                c.u32_le()?;
                let count = c.u32_le()? as usize;
                for _ in 0..count {
                    c.take(16)?;
                    let len = c.u32_le()? as usize;
                    shared.push(c.take(len)?.into());
                }
            }
            b"INST" => {
                let class_id = c.u32_le()?;
                let name = c.string()?;
                let is_service = c.u8()? != 0;
                let count = c.u32_le()? as usize;
                // The header's `node_count` is the authoritative total. A
                // chunk whose instances would push the running total past it
                // is malformed; reject before the per-chunk allocation. This
                // bounds the `refs` buffer and the accumulated `nodes`/`order`
                // by the file's own claim for the whole parse, not just one
                // chunk. The final exact-match check below still applies.
                declared_instances = declared_instances
                    .checked_add(count)
                    .ok_or_else(|| Error::format("Instance count overflow"))?;
                if declared_instances > node_count {
                    return Err(Error::format("Instance count exceeds the header total"));
                }
                let refs = c.refs(count)?;
                if is_service {
                    c.take(count)?; // per-instance service markers
                }
                if classes.contains_key(&class_id) {
                    return Err(Error::format("Duplicate class id in INST chunk"));
                }
                for &referent in &refs {
                    if nodes.contains_key(&referent) {
                        return Err(Error::format("Duplicate referent in INST chunk"));
                    }
                    nodes.insert(referent, Node::new(referent, name.clone()));
                    order.push(referent);
                }
                classes.insert(class_id, (name, refs));
            }
            b"PROP" => {
                let class_id = c.u32_le()?;
                let prop = c.string()?;
                let kind = c.u8()?;
                let (class_name, refs) = classes
                    .get(&class_id)
                    .ok_or_else(|| Error::format("PROP references unknown class id"))?;
                let Some(prop) = wanted_property(&prop)
                    .filter(|&p| p == "Name" || is_geometry_class(class_name))
                else {
                    continue; // skip body; don't run the trailing-bytes check
                };
                if !DECODED_KINDS.contains(&kind) {
                    // A wire type we can't read (e.g. a newer Content encoding).
                    // The chunk holds only this property, so skip it: the property
                    // reads as absent, and essentials like CFrame still fail loudly.
                    continue;
                }
                let mut decoded = values(&mut c, kind, refs.len())?;
                if kind == 0x1C {
                    // Resolve shared-string indices to their bytes.
                    for value in &mut decoded {
                        if let Value::Num(i) = value {
                            if let Some(bytes) = shared.get(*i as usize) {
                                *value = Value::Bytes(bytes.clone());
                            }
                        }
                    }
                }
                for (referent, value) in refs.iter().zip(decoded) {
                    if let Some(node) = nodes.get_mut(referent) {
                        node.props.insert(prop, value);
                    }
                }
                decoded_prop = true;
            }
            b"PRNT" => {
                if c.u8()? != 0 {
                    return Err(Error::format("Unsupported PRNT version"));
                }
                let count = c.u32_le()? as usize;
                let children = c.refs(count)?;
                let parents = c.refs(count)?;
                for (child, parent) in children.into_iter().zip(parents) {
                    if let Some(node) = nodes.get_mut(&child) {
                        node.parent = if parent < 0 { None } else { Some(parent) };
                    }
                    if parent >= 0 {
                        if let Some(pnode) = nodes.get_mut(&parent) {
                            pnode.children.push(child);
                        }
                    }
                }
            }
            b"END\0" => {
                ended = true;
                break;
            }
            _ => unreachable!(),
        }

        // For chunks we fully interpret, assert we consumed the whole body.
        // (Matches the Python trailing-bytes guard, which is skipped for
        // filtered PROP chunks via `continue`.)
        let trailing_checked = matches!(tag.as_slice(), b"INST" | b"PRNT")
            || (tag.as_slice() == b"PROP" && decoded_prop);
        if trailing_checked && !c.at_end() {
            return Err(Error::format("Trailing bytes in chunk (decode drift)"));
        }
    }

    if !ended {
        return Err(Error::format("Missing END chunk"));
    }
    if nodes.len() != node_count {
        return Err(Error::format("Instance count mismatch"));
    }
    if classes.len() != class_count {
        return Err(Error::format("Class count mismatch"));
    }

    // Sanity: every parent referent that is Some must exist.
    let known: HashSet<Ref> = nodes.keys().copied().collect();
    for node in nodes.values() {
        if let Some(p) = node.parent {
            if !known.contains(&p) {
                return Err(Error::format("Instance parented to unknown referent"));
            }
        }
    }

    Ok(Document {
        nodes,
        order,
        format: "binary",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Zigzag-encoded referent deltas, transposed the way the format stores
    /// them (byte planes, most significant first).
    fn refs_bytes(deltas: &[i64]) -> Vec<u8> {
        let zigzag: Vec<u32> = deltas
            .iter()
            .map(|v| ((v << 1) ^ (v >> 63)) as u32)
            .collect();
        let mut out = Vec::with_capacity(zigzag.len() * 4);
        for shift in [24, 16, 8, 0] {
            for value in &zigzag {
                out.push((value >> shift) as u8);
            }
        }
        out
    }

    fn inst(class_id: u32, name: &str, service: bool, refs: &[i64]) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&class_id.to_le_bytes());
        body.extend_from_slice(&(name.len() as u32).to_le_bytes());
        body.extend_from_slice(name.as_bytes());
        body.push(u8::from(service));
        body.extend_from_slice(&(refs.len() as u32).to_le_bytes());
        body.extend_from_slice(&refs_bytes(refs));
        if service {
            body.resize(body.len() + refs.len(), 0);
        }
        body
    }

    fn prnt(children: &[i64], parents: &[i64]) -> Vec<u8> {
        let mut body = vec![0u8]; // version
        body.extend_from_slice(&(children.len() as u32).to_le_bytes());
        body.extend_from_slice(&refs_bytes(children));
        body.extend_from_slice(&refs_bytes(parents));
        body
    }

    /// Plain i32 values in the format's transposed big-endian planes.
    fn ints_bytes(values: &[i32]) -> Vec<u8> {
        let zigzag: Vec<u32> = values
            .iter()
            .map(|value| (((*value as i64) << 1) ^ ((*value as i64) >> 63)) as u32)
            .collect();
        let mut out = Vec::with_capacity(zigzag.len() * 4);
        for shift in [24, 16, 8, 0] {
            for value in &zigzag {
                out.push((value >> shift) as u8);
            }
        }
        out
    }

    fn property(class_id: u32, name: &str, kind: u8, values: &[u8]) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&class_id.to_le_bytes());
        body.extend_from_slice(&(name.len() as u32).to_le_bytes());
        body.extend_from_slice(name.as_bytes());
        body.push(kind);
        body.extend_from_slice(values);
        body
    }

    fn mesh_file(name: &str, kind: u8, values: &[u8]) -> Vec<u8> {
        let mut file = SIGNATURE.to_vec();
        file.extend_from_slice(&0u16.to_le_bytes());
        file.extend_from_slice(&1u32.to_le_bytes());
        file.extend_from_slice(&1u32.to_le_bytes());
        file.extend_from_slice(&[0u8; 8]);
        file.extend_from_slice(&chunk(b"INST", &inst(0, "MeshPart", false, &[0]), false));
        file.extend_from_slice(&chunk(b"PROP", &property(0, name, kind, values), false));
        file.extend_from_slice(&chunk(b"END\0", &[], false));
        file
    }

    fn string_value(value: &str) -> Vec<u8> {
        let mut out = (value.len() as u32).to_le_bytes().to_vec();
        out.extend_from_slice(value.as_bytes());
        out
    }

    fn content_value(tags: &[i32], uris: &[&str], objects: &[i64], external: usize) -> Vec<u8> {
        let mut out = ints_bytes(tags);
        out.extend_from_slice(&(uris.len() as u32).to_le_bytes());
        for uri in uris {
            out.extend_from_slice(&string_value(uri));
        }
        out.extend_from_slice(&(objects.len() as u32).to_le_bytes());
        let mut previous = 0;
        let deltas: Vec<i64> = objects
            .iter()
            .map(|&referent| {
                let delta = referent - previous;
                previous = referent;
                delta
            })
            .collect();
        out.extend_from_slice(&refs_bytes(&deltas));
        out.extend_from_slice(&(external as u32).to_le_bytes());
        out.resize(out.len() + external * 4, 0);
        out
    }

    /// An LZ4 block that is only literals (valid, just uncompressed).
    fn lz4_literals(data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(data.len() + 8);
        let mut rest = data.len();
        if rest < 15 {
            out.push((rest as u8) << 4);
        } else {
            out.push(0xF0);
            rest -= 15;
            while rest >= 255 {
                out.push(255);
                rest -= 255;
            }
            out.push(rest as u8);
        }
        out.extend_from_slice(data);
        out
    }

    fn chunk(tag: &[u8; 4], body: &[u8], compress: bool) -> Vec<u8> {
        let encoded = if compress {
            Some(lz4_literals(body))
        } else {
            None
        };
        let (packed, data) = match &encoded {
            Some(encoded) => (encoded.len(), encoded.as_slice()),
            None => (0, body),
        };
        let mut out = Vec::new();
        out.extend_from_slice(tag);
        out.extend_from_slice(&(packed as u32).to_le_bytes());
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(data);
        out
    }

    /// A place with one Workspace and `classes - 1` Folders parented to it.
    /// Enough chunks that they cross [`DECOMPRESS_BATCH`].
    fn place(classes: u32, compress: bool) -> Vec<u8> {
        let mut file = SIGNATURE.to_vec();
        file.extend_from_slice(&0u16.to_le_bytes());
        file.extend_from_slice(&classes.to_le_bytes());
        file.extend_from_slice(&classes.to_le_bytes());
        file.extend_from_slice(&[0u8; 8]);
        for id in 0..classes {
            let name = if id == 0 { "Workspace" } else { "Folder" };
            let body = inst(id, name, id == 0, &[id as i64]);
            file.extend_from_slice(&chunk(b"INST", &body, compress));
        }
        let targets: Vec<i64> = (1..classes as i64).collect();
        let mut previous = 0;
        let children: Vec<i64> = targets
            .iter()
            .map(|&target| {
                let delta = target - previous;
                previous = target;
                delta
            })
            .collect();
        let parents: Vec<i64> = vec![0; children.len()];
        file.extend_from_slice(&chunk(b"PRNT", &prnt(&children, &parents), compress));
        file.extend_from_slice(&chunk(b"END\0", &[], compress));
        file
    }

    #[test]
    fn reads_plain_and_compressed_chunks_in_order() {
        let classes = (DECOMPRESS_BATCH as u32) * 2 + 3;
        for compress in [false, true] {
            let doc = read_binary(&place(classes, compress)).unwrap();
            assert_eq!(doc.format, "binary");
            assert_eq!(doc.order, (0..classes as Ref).collect::<Vec<_>>());
            assert_eq!(doc.nodes.len(), classes as usize);
            assert_eq!(doc.nodes[&0].class, "Workspace");
            assert_eq!(doc.nodes[&0].parent, None);
            assert_eq!(
                doc.nodes[&0].children,
                (1..classes as Ref).collect::<Vec<_>>()
            );
            assert_eq!(doc.nodes[&1].class, "Folder");
            assert_eq!(doc.nodes[&1].parent, Some(0));
        }
    }

    #[test]
    fn reads_legacy_string_mesh_ids() {
        let doc =
            read_binary(&mesh_file("MeshId", 0x01, &string_value("rbxassetid://42"))).unwrap();
        assert_eq!(
            doc.nodes[&0].props.get("MeshId").and_then(Value::as_str),
            Some("rbxassetid://42")
        );
    }

    #[test]
    fn reads_a_single_content_uri() {
        let values = content_value(&[1], &["rbxassetid://42"], &[], 0);
        let doc = read_binary(&mesh_file("MeshContent", 0x22, &values)).unwrap();
        assert_eq!(
            doc.nodes[&0]
                .props
                .get("MeshContent")
                .and_then(Value::as_str),
            Some("rbxassetid://42")
        );
    }

    #[test]
    fn reads_multiple_content_uris_in_rbx_dom_order() {
        // rbx-dom pushes URIs at the front and pops from the back, while
        // referents are popped from the back. The two trailing 4-byte values
        // are internal data.
        let content = content_value(
            &[1, 0, 1, 2, 2],
            &["rbxassetid://41", "rbxassetid://42"],
            &[7, 8],
            2,
        );
        let mut cursor = Cursor::new(&content);
        let decoded = values(&mut cursor, 0x22, 5).unwrap();
        assert!(cursor.at_end());
        assert!(matches!(&decoded[0], Value::Str(s) if s == "rbxassetid://41"));
        assert!(matches!(decoded[1], Value::Null));
        assert!(matches!(&decoded[2], Value::Str(s) if s == "rbxassetid://42"));
        assert!(matches!(decoded[3], Value::Ref(8)));
        assert!(matches!(decoded[4], Value::Ref(7)));
    }

    #[test]
    fn optional_values_cannot_recurse_without_bound() {
        // Wire type 0x1E (Optional) declares its inner wire type with one byte.
        // A hostile file can declare 0x1E repeatedly, so the decoder would
        // recurse once per byte and overflow the stack. The reader must return
        // a format error instead of aborting the process.
        for inner_types in [MAX_VALUE_DEPTH, MAX_VALUE_DEPTH * 64] {
            let mut body = vec![0x1E; inner_types];
            body.push(0x02); // inner presence marker
            body.push(0x01); // inner value present
            let error = match read_binary(&mesh_file("CFrame", 0x1E, &body)) {
                Ok(_) => panic!("unbounded optional nesting was accepted"),
                Err(e) => e.to_string(),
            };
            assert!(error.contains("nested more than"), "{error}");
        }
    }

    #[test]
    fn optional_values_allow_ordinary_nesting() {
        // Two nested optionals around an int value: the depth guard must not
        // reject legitimate OptionalCoordinateFrame-style properties.
        let mut body = vec![0x1E, 0x03];
        body.extend_from_slice(&ints_bytes(&[7]));
        body.extend_from_slice(&[0x02, 0x01]); // inner optional: present
        body.extend_from_slice(&[0x02, 0x01]); // outer optional: present
        let doc = read_binary(&mesh_file("WorldPivotData", 0x1E, &body)).unwrap();
        assert_eq!(doc.nodes[&0].props.get("WorldPivotData").and_then(Value::as_num), Some(7.0));
    }

    fn binary_error(bytes: &[u8]) -> String {
        match read_binary(bytes) {
            Ok(_) => panic!("malformed file was accepted"),
            Err(e) => e.to_string(),
        }
    }

    /// A `mesh_file` whose INST/PROP/END chunks all go through the LZ4 path,
    /// so the guards are exercised on the compressed fixture readers use.
    fn compressed_mesh_file(name: &str, kind: u8, values: &[u8]) -> Vec<u8> {
        let mut file = SIGNATURE.to_vec();
        file.extend_from_slice(&0u16.to_le_bytes());
        file.extend_from_slice(&1u32.to_le_bytes()); // class_count
        file.extend_from_slice(&1u32.to_le_bytes()); // node_count
        file.extend_from_slice(&[0u8; 8]);
        file.extend_from_slice(&chunk(b"INST", &inst(0, "MeshPart", false, &[0]), true));
        file.extend_from_slice(&chunk(b"PROP", &property(0, name, kind, values), true));
        file.extend_from_slice(&chunk(b"END\0", &[], true));
        file
    }

    #[test]
    fn content_capacities_come_from_tags_not_declared_table_lengths() {
        // Independently testable guard: four values reference one URI and two
        // objects, so the decoder reserves 1 and 2 entries no matter what a
        // hostile file declares as its table lengths.
        assert_eq!(content_table_capacities(&[1, 0, 2, 2]).unwrap(), (1, 2));
        assert_eq!(content_table_capacities(&[0, 0]).unwrap(), (0, 0));
        assert!(content_table_capacities(&[3]).is_err());
        assert!(content_table_capacities(&[-1]).is_err());
    }

    #[test]
    fn compressed_content_with_unused_table_entries_keeps_the_consumed_uri() {
        // One Content value (tag 1) but the table declares 1000 URIs. The old
        // decoder reserved 1000 Strings; the guard reserves one and walks the
        // rest. `pop_back` consumes in read order, so the value must be the
        // first string, exactly as before.
        let mut body = ints_bytes(&[1]);
        const DECLARED_URIS: u32 = 1000;
        body.extend_from_slice(&DECLARED_URIS.to_le_bytes());
        for i in 0..DECLARED_URIS {
            let s = format!("uri-{i}");
            body.extend_from_slice(&(s.len() as u32).to_le_bytes());
            body.extend_from_slice(s.as_bytes());
        }
        body.extend_from_slice(&0u32.to_le_bytes()); // object_count
        body.extend_from_slice(&0u32.to_le_bytes()); // trailing count
        let doc = read_binary(&compressed_mesh_file("MeshContent", 0x22, &body)).unwrap();
        assert_eq!(
            doc.nodes[&0].props.get("MeshContent").and_then(Value::as_str),
            Some("uri-0")
        );
    }

    #[test]
    fn compressed_content_rejects_a_table_smaller_than_its_references() {
        let mut body = ints_bytes(&[1]); // one tag pointing into the URI table
        body.extend_from_slice(&0u32.to_le_bytes()); // uri_count = 0
        body.extend_from_slice(&0u32.to_le_bytes()); // object_count = 0
        body.extend_from_slice(&0u32.to_le_bytes()); // trailing count = 0
        let error = binary_error(&compressed_mesh_file("MeshContent", 0x22, &body));
        assert!(error.contains("points past URI table"), "{error}");
    }

    #[test]
    fn compressed_inst_count_cannot_exceed_the_header_total() {
        // Header says one instance; a compressed INST chunk claims two. The
        // old reader only noticed at the very end, after both the refs buffer
        // and the node map had already been filled.
        let mut file = SIGNATURE.to_vec();
        file.extend_from_slice(&0u16.to_le_bytes());
        file.extend_from_slice(&1u32.to_le_bytes()); // class_count
        file.extend_from_slice(&1u32.to_le_bytes()); // node_count
        file.extend_from_slice(&[0u8; 8]);
        file.extend_from_slice(&chunk(b"INST", &inst(0, "Part", false, &[0, 1]), true));
        file.extend_from_slice(&chunk(b"END\0", &[], true));
        let error = binary_error(&file);
        assert!(error.contains("exceeds the header total"), "{error}");
    }

    #[test]
    fn compressed_inst_counts_accumulate_across_chunks_to_the_header_total() {
        // Legitimate multi-INST file: 2 + 3 instances, header declares 5.
        // Compressed chunks must still pass the cumulative guard.
        let mut file = SIGNATURE.to_vec();
        file.extend_from_slice(&0u16.to_le_bytes());
        file.extend_from_slice(&2u32.to_le_bytes()); // class_count
        file.extend_from_slice(&5u32.to_le_bytes()); // node_count
        file.extend_from_slice(&[0u8; 8]);
        file.extend_from_slice(&chunk(b"INST", &inst(0, "Part", false, &[0, 1]), true));
        file.extend_from_slice(&chunk(b"INST", &inst(1, "Folder", false, &[2, 3, 4]), true));
        file.extend_from_slice(&chunk(b"END\0", &[], true));
        let doc = read_binary(&file).unwrap();
        assert_eq!(doc.nodes.len(), 5);
        assert_eq!(doc.order.len(), 5);
    }
}

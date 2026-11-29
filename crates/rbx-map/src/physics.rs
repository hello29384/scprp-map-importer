//! The collision shapes Roblox saved with MeshParts and unions, and boxes
//! that stand in for them.
//!
//! In SCP:RP a mesh is a Part wearing a SpecialMesh, which collides as its
//! whole box: a building, an arch or a tunnel made as one mesh walls off
//! everything inside its bounds. A MeshPart or union that collides by its
//! shape keeps that shape in `PhysicalConfigData` (a shared string): convex
//! hulls, in the mesh's own axes at its `InitialSize`, centred on the part
//! (checked: on Coruscant border the hulls fill exactly `InitialSize` for all
//! ~4,200 meshes of versions 6 and 7). Worked out from real files, as it
//! isn't documented:
//!
//! - `CSGPHS`, then the version as a u32 (6, 7 or 8 seen; 7 adds one byte).
//! - Versions 6 and 7: volume (f32), centre of mass (3 f32), inertia (6
//!   f32), then each hull: two blocks with a u32 length before them (16 zero
//!   bytes; 0, 0, 0, 1 as f32s), a u32 count of f32s and a u32 4, the
//!   vertices, a u32 count of indices and the triangles' u32 indices.
//! - Version 8: two bytes, then a zstd frame holding u32s (hulls, vertices,
//!   triangles, most vertices in a hull, most triangles in a hull, ?, a bit
//!   count, the bits' byte length, the vertices' byte length), a bounding box
//!   (6 f32), the triangles packed into `2 * triangles - hulls` bits in a code
//!   not worked out, and every hull's vertices one hull after another (3 f32
//!   each; in the hulls' order, each hull's first three its first triangle:
//!   checked on the 56 meshes Coruscant border and ACF save both ways). Where
//!   one hull's vertices end isn't known, so it's estimated ([`split`]).

use std::io::Read;

/// A convex hull's corners.
pub type Hull = Vec<[f64; 3]>;

/// Version 8 meshes are split into hulls only while no hull has more
/// vertices than this (the search grows with it; nearly all have fewer).
const MOST_TO_SPLIT: usize = 96;

/// The hulls in `PhysicalConfigData`, in the mesh's axes at `InitialSize`,
/// or `None` if it holds none (a mesh that collides as its box) or can't be
/// read. `volume` is the part's `UnscaledVolume` (the hulls' total), which
/// helps split version 8's.
pub fn hulls(data: &[u8], volume: Option<f64>) -> Option<Vec<Hull>> {
    if data.len() < 12 || &data[..6] != b"CSGPHS" {
        return None;
    }
    match u32::from_le_bytes(data[6..10].try_into().ok()?) {
        6 => listed(data, 10),
        7 => listed(data, 11),
        8 => packed(data, volume),
        _ => None,
    }
}

/// Little-endian reads that stop (as `None`) at the end of the data.
struct Cursor<'a> {
    data: &'a [u8],
    at: usize,
}

impl Cursor<'_> {
    fn bytes(&mut self, n: usize) -> Option<&[u8]> {
        let slice = self.data.get(self.at..self.at.checked_add(n)?)?;
        self.at += n;
        Some(slice)
    }
    fn u32(&mut self) -> Option<usize> {
        Some(u32::from_le_bytes(self.bytes(4)?.try_into().ok()?) as usize)
    }
    fn corners(&mut self, floats: usize) -> Option<Hull> {
        let raw = self.bytes(floats.checked_mul(4)?)?;
        let f: Vec<f64> = raw.as_chunks::<4>().0.iter().map(|c| f64::from(f32::from_le_bytes(*c))).collect();
        f.iter().all(|c| c.is_finite()).then(|| f.as_chunks::<3>().0.iter().map(|c| [c[0], c[1], c[2]]).collect())
    }
}

/// Versions 6 and 7: each hull with its own vertices and triangles.
fn listed(data: &[u8], start: usize) -> Option<Vec<Hull>> {
    let mut c = Cursor { data, at: start };
    c.bytes(4 * (1 + 3 + 6))?; // volume, centre of mass, inertia
    let mut hulls = Vec::new();
    while c.at < data.len() {
        for _ in 0..2 {
            let n = c.u32()?;
            c.bytes(n)?;
        }
        let floats = c.u32()?;
        c.u32()?; // 4: bytes per float
        let corners = c.corners(floats)?;
        let indices = c.u32()?;
        c.bytes(indices.checked_mul(4)?)?;
        if corners.len() >= 3 {
            hulls.push(corners);
        }
    }
    (!hulls.is_empty()).then_some(hulls)
}

/// Version 8: every hull's vertices together, split into hulls.
fn packed(data: &[u8], volume: Option<f64>) -> Option<Vec<Hull>> {
    let mut raw = Vec::new();
    ruzstd::StreamingDecoder::new(data.get(12..)?).ok()?.take(1 << 26).read_to_end(&mut raw).ok()?;
    let mut c = Cursor { data: &raw, at: 0 };
    let head: Vec<usize> = (0..9).map(|_| c.u32()).collect::<Option<_>>()?;
    let (count, total, most, bits, vertex_bytes) = (head[0], head[1], head[3], head[7], head[8]);
    if count == 0 || vertex_bytes != total.checked_mul(12)? {
        return None;
    }
    c.bytes(4 * 6)?; // bounding box
    c.bytes(bits)?;
    let vertices = c.corners(total * 3)?;
    let sizes = if count == 1 {
        vec![total]
    } else if most <= MOST_TO_SPLIT {
        let mut sizes = split(&vertices, count, most)?;
        if let Some(target) = volume.filter(|v| *v > 0.0) {
            settle(&vertices, &mut sizes, most, target);
        }
        sizes
    } else {
        return None;
    };
    let mut at = 0;
    Some(
        sizes
            .into_iter()
            .map(|n| {
                at += n;
                vertices[at - n..at].to_vec()
            })
            .collect(),
    )
}

/// How many of `vertices` (one hull's after another's) each of `count` hulls
/// takes, each 4 to `most` and a possible hull ([`valid_run`]): the way
/// whose hulls take the least room in all. A hull made of two hulls'
/// vertices spans the room between them, which is what must not happen (an
/// invisible wall where there's none); this errs the other way, cutting some
/// hulls short. Checked on the 56 meshes saved both ways: 2% more room than
/// the real hulls, 22% of theirs missed (18% after [`settle`]), where a
/// greedy split had 25% more.
fn split(vertices: &[[f64; 3]], count: usize, most: usize) -> Option<Vec<usize>> {
    let n = vertices.len();
    if n < 4 * count {
        return None;
    }
    let eps = tolerance(vertices);
    // Each start's possible hulls: volume by length (index 0 is length 4).
    let runs: Vec<Vec<f64>> = (0..n)
        .map(|start| {
            let points = &vertices[start..];
            let mut out = Vec::new();
            let Some(mut face) = FirstFace::new(points, eps) else { return out };
            let mut grow = Grow::new(eps);
            for (k, p) in points.iter().take(most).enumerate() {
                if !face.keeps(*p) || !grow.push(*p) {
                    break;
                }
                if k >= 3 {
                    out.push(grow.volume);
                }
            }
            out
        })
        .collect();
    // Least total volume for the first `pos` vertices in `k` hulls.
    let mut best = vec![vec![f64::INFINITY; n + 1]; count + 1];
    let mut from = vec![vec![0usize; n + 1]; count + 1];
    best[0][0] = 0.0;
    for k in 0..count {
        for pos in 0..n {
            if !best[k][pos].is_finite() {
                continue;
            }
            for (i, volume) in runs[pos].iter().enumerate() {
                let (end, cost) = (pos + 4 + i, best[k][pos] + volume);
                if cost < best[k + 1][end] {
                    best[k + 1][end] = cost;
                    from[k + 1][end] = pos;
                }
            }
        }
    }
    if !best[count][n].is_finite() {
        return None;
    }
    let mut sizes = Vec::with_capacity(count);
    let mut end = n;
    for k in (1..=count).rev() {
        let start = from[k][end];
        sizes.push(end - start);
        end = start;
    }
    sizes.reverse();
    Some(sizes)
}

/// `sizes` moved toward hulls whose volumes add up to `target` (the real
/// total): each boundary between two hulls shifted up to 3 vertices either
/// way while that brings the total closer, both sides staying possible
/// hulls.
fn settle(vertices: &[[f64; 3]], sizes: &mut [usize], most: usize, target: f64) {
    let eps = tolerance(vertices);
    let n = vertices.len();
    let mut starts: Vec<usize> = Vec::with_capacity(sizes.len());
    let mut at = 0;
    for &size in sizes.iter() {
        starts.push(at);
        at += size;
    }
    let end = |i: usize, starts: &[usize]| if i + 1 < starts.len() { starts[i + 1] } else { n };
    let mut volumes: Vec<f64> = (0..starts.len()).map(|i| volume(&vertices[starts[i]..end(i, &starts)])).collect();
    let mut total: f64 = volumes.iter().sum();
    let off = |t: f64| (t - target).abs();
    for _ in 0..50 {
        let mut moved = false;
        for b in 1..starts.len() {
            let (lo, hi) = (starts[b - 1], end(b, &starts));
            let mut best: Option<(f64, usize, f64, f64)> = None;
            for shift in [-3i64, -2, -1, 1, 2, 3] {
                let at = starts[b] as i64 + shift;
                if at < lo as i64 + 4 || at > hi as i64 - 4 {
                    continue;
                }
                let at = at as usize;
                if at - lo > most || hi - at > most || !valid_run(&vertices[lo..at], eps) || !valid_run(&vertices[at..hi], eps) {
                    continue;
                }
                let (a, c) = (volume(&vertices[lo..at]), volume(&vertices[at..hi]));
                let moved_total = total - volumes[b - 1] - volumes[b] + a + c;
                if off(moved_total) + 1e-9 < off(total) && best.is_none_or(|x| off(moved_total) < off(x.0)) {
                    best = Some((moved_total, at, a, c));
                }
            }
            if let Some((moved_total, at, a, c)) = best {
                starts[b] = at;
                (volumes[b - 1], volumes[b], total) = (a, c, moved_total);
                moved = true;
            }
        }
        if !moved {
            break;
        }
    }
    for i in 0..starts.len() {
        sizes[i] = end(i, &starts) - starts[i];
    }
}

/// Whether `points` could be one hull as version 8 lists them: the first
/// three a face (the rest on one side of them), and none inside the hull of
/// those before it or swallowing one of them (on its surface is fine:
/// Roblox's hulls have corners along flat faces).
fn valid_run(points: &[[f64; 3]], eps: f64) -> bool {
    let Some(mut face) = FirstFace::new(points, eps) else { return false };
    let mut grow = Grow::new(eps);
    points.len() >= 4 && points.iter().all(|p| face.keeps(*p) && grow.push(*p))
}

/// The plane through a run's first three points, and which side of it the
/// rest have been on.
struct FirstFace {
    at: [f64; 3],
    normal: [f64; 3],
    side: f64,
    eps: f64,
}

impl FirstFace {
    fn new(points: &[[f64; 3]], eps: f64) -> Option<FirstFace> {
        let normal = cross(sub(*points.get(1)?, points[0]), sub(*points.get(2)?, points[0]));
        let length = dot(normal, normal).sqrt();
        (length > 1e-12).then(|| FirstFace { at: points[0], normal: normal.map(|c| c / length), side: 0.0, eps })
    }

    fn keeps(&mut self, p: [f64; 3]) -> bool {
        let d = dot(self.normal, sub(p, self.at));
        if d.abs() <= self.eps {
            return true;
        }
        if self.side * d < 0.0 {
            return false;
        }
        self.side = d.signum();
        true
    }
}

/// A convex hull's volume (0 if flat).
fn volume(points: &[[f64; 3]]) -> f64 {
    let mut grow = Grow::new(tolerance(points));
    for p in points {
        grow.push(*p);
    }
    grow.volume
}

/// How close to a plane counts as on it, for `points`.
fn tolerance(points: &[[f64; 3]]) -> f64 {
    1e-4 * points.iter().flatten().fold(1.0f64, |m, c| m.max(c.abs()))
}

/// A face of a [`Grow`]: corners, unit normal facing out, plane offset, area.
type Face = ([usize; 3], [f64; 3], f64, f64);

/// A convex hull grown a point at a time, with its volume.
struct Grow {
    points: Vec<[f64; 3]>,
    faces: Vec<Face>,
    inside: [f64; 3],
    volume: f64,
    eps: f64,
}

impl Grow {
    fn new(eps: f64) -> Grow {
        Grow { points: Vec::new(), faces: Vec::new(), inside: [0.0; 3], volume: 0.0, eps }
    }

    /// Add a point; false if it lands inside, or swallows a corner (the hull
    /// still takes it in).
    fn push(&mut self, q: [f64; 3]) -> bool {
        self.points.push(q);
        if self.faces.is_empty() {
            return self.start();
        }
        self.add(self.points.len() - 1)
    }

    /// While flat: make the first tetrahedron once the points allow, and add
    /// the rest to it.
    fn start(&mut self) -> bool {
        let p = &self.points;
        if p.len() < 4 {
            return true;
        }
        let far = |from: &dyn Fn(&[f64; 3]) -> f64| (0..p.len()).max_by(|&i, &j| from(&p[i]).total_cmp(&from(&p[j]))).unwrap();
        let a = 0;
        let b = far(&|x| dot(sub(*x, p[a]), sub(*x, p[a])));
        let ab = sub(p[b], p[a]);
        let c = far(&|x| {
            let y = cross(ab, sub(*x, p[a]));
            dot(y, y)
        });
        let normal = cross(ab, sub(p[c], p[a]));
        let length = dot(normal, normal).sqrt();
        if length <= 1e-18 {
            return true;
        }
        let d = far(&|x| (dot(normal, sub(*x, p[a])) / length).abs());
        if (dot(normal, sub(p[d], p[a])) / length).abs() <= self.eps {
            return true; // still flat
        }
        self.inside = [0, 1, 2].map(|k| (p[a][k] + p[b][k] + p[c][k] + p[d][k]) / 4.0);
        for tri in [[a, b, c], [a, b, d], [a, c, d], [b, c, d]] {
            self.face(tri);
        }
        self.volume = self.faces.iter().map(|f| (f.2 - dot(f.1, self.inside)) * f.3 / 3.0).sum();
        let mut ok = true;
        for i in (0..self.points.len()).filter(|i| ![a, b, c, d].contains(i)) {
            ok &= self.add(i);
        }
        ok
    }

    fn face(&mut self, mut tri: [usize; 3]) {
        let p = &self.points;
        let mut normal = cross(sub(p[tri[1]], p[tri[0]]), sub(p[tri[2]], p[tri[0]]));
        let length = dot(normal, normal).sqrt();
        if length <= 1e-18 {
            return;
        }
        normal = normal.map(|c| c / length);
        if dot(normal, sub(self.inside, p[tri[0]])) > 0.0 {
            tri.swap(1, 2);
            normal = normal.map(|c| -c);
        }
        let offset = dot(normal, p[tri[0]]);
        self.faces.push((tri, normal, offset, length / 2.0));
    }

    fn add(&mut self, i: usize) -> bool {
        let q = self.points[i];
        let (mut seen, mut added, mut on_surface) = (Vec::new(), 0.0, false);
        for (f, face) in self.faces.iter().enumerate() {
            let height = dot(face.1, q) - face.2;
            if height > self.eps {
                seen.push(f);
                added += height * face.3 / 3.0;
            } else if height >= -self.eps {
                on_surface = true;
            }
        }
        if seen.is_empty() {
            return on_surface;
        }
        let mut edges = std::collections::HashSet::new();
        for &f in &seen {
            let t = self.faces[f].0;
            edges.extend([(t[0], t[1]), (t[1], t[2]), (t[2], t[0])]);
        }
        let horizon: Vec<(usize, usize)> = edges.iter().filter(|&&(x, y)| !edges.contains(&(y, x))).copied().collect();
        let rim: std::collections::HashSet<usize> = horizon.iter().flat_map(|&(x, y)| [x, y]).collect();
        let hidden: Vec<usize> = edges.iter().map(|&(x, _)| x).filter(|x| !rim.contains(x)).collect();
        let seen: std::collections::HashSet<usize> = seen.into_iter().collect();
        let mut k = 0;
        self.faces.retain(|_| {
            k += 1;
            !seen.contains(&(k - 1))
        });
        for (x, y) in horizon {
            self.face([x, y, i]);
        }
        self.volume += added;
        // A corner now inside, not on the new surface, was swallowed.
        hidden.into_iter().all(|v| {
            let p = self.points[v];
            self.faces.iter().any(|f| dot(f.1, p) - f.2 >= -self.eps)
        })
    }

    /// The hull's edges, each once.
    fn edges(&self) -> Vec<(usize, usize)> {
        let mut out: Vec<(usize, usize)> = self
            .faces
            .iter()
            .flat_map(|f| [(f.0[0], f.0[1]), (f.0[1], f.0[2]), (f.0[2], f.0[0])])
            .map(|(a, b)| (a.min(b), a.max(b)))
            .collect();
        out.sort_unstable();
        out.dedup();
        out
    }
}

/// A box: centre and size.
pub type Block = ([f64; 3], [f64; 3]);

/// A hull fills at least this share of the boxes standing in for it.
const BOX_FILL: f64 = 0.75;
/// A hull is cut into at most this many slices...
const MOST_SLICES: usize = 4;
/// ...and only if its bounding box is at least this many studs across one
/// way (a smaller one is hardly in anyone's way).
const SLICE_OVER: f64 = 8.0;

/// Corner-wise bounds of `points`.
fn bounds(points: impl Iterator<Item = [f64; 3]>) -> ([f64; 3], [f64; 3]) {
    let mut lo = [f64::INFINITY; 3];
    let mut hi = [f64::NEG_INFINITY; 3];
    for p in points {
        for k in 0..3 {
            lo[k] = lo[k].min(p[k]);
            hi[k] = hi[k].max(p[k]);
        }
    }
    (lo, hi)
}

fn block((lo, hi): ([f64; 3], [f64; 3])) -> Block {
    ([0, 1, 2].map(|k| (lo[k] + hi[k]) / 2.0), [0, 1, 2].map(|k| hi[k] - lo[k]))
}

fn room(b: &Block) -> f64 {
    b.1.iter().product()
}

/// Boxes covering a convex hull, in its axes: its bounding box when the
/// hull fills most of it or is small; otherwise that cut into slices along
/// whichever axis and number (2 to `MOST_SLICES`) gets the hull to fill
/// `BOX_FILL` of them with fewest (a slope becomes steps, a diagonal beam a
/// staircase of boxes along it). Each slice is the bounds of the hull between
/// its two planes (its corners there and its edges crossing them).
pub fn hull_boxes(points: &[[f64; 3]]) -> Vec<Block> {
    if points.is_empty() {
        return Vec::new();
    }
    let whole = bounds(points.iter().copied());
    let one = block(whole);
    if one.1.iter().all(|&s| s < SLICE_OVER) {
        return vec![one];
    }
    let mut grow = Grow::new(tolerance(points));
    for p in points {
        grow.push(*p);
    }
    if grow.faces.is_empty() || grow.volume >= BOX_FILL * room(&one) {
        return vec![one];
    }
    let edges = grow.edges();
    let pts = &grow.points;
    let slices = |axis: usize, count: usize| -> Vec<Block> {
        let (lo, hi) = (whole.0[axis], whole.1[axis]);
        let step = (hi - lo) / count as f64;
        (0..count)
            .filter_map(|j| {
                let a = lo + step * j as f64;
                let b = if j + 1 == count { hi } else { lo + step * (j + 1) as f64 };
                let mut near: Vec<[f64; 3]> = pts.iter().filter(|p| p[axis] >= a && p[axis] <= b).copied().collect();
                for &(u, v) in &edges {
                    let (p, q) = (pts[u], pts[v]);
                    for plane in [a, b] {
                        if (p[axis] - plane) * (q[axis] - plane) < 0.0 {
                            let t = (plane - p[axis]) / (q[axis] - p[axis]);
                            near.push([0, 1, 2].map(|k| p[k] + t * (q[k] - p[k])));
                        }
                    }
                }
                if near.is_empty() {
                    return None;
                }
                let (mut l, mut h) = bounds(near.into_iter());
                l[axis] = l[axis].max(a);
                h[axis] = h[axis].min(b);
                Some(block((l, h)))
            })
            .collect()
    };
    let mut best: Option<(f64, Vec<Block>)> = None;
    for count in 2..=MOST_SLICES {
        for axis in 0..3 {
            let boxes = slices(axis, count);
            let total: f64 = boxes.iter().map(room).sum();
            if best.as_ref().is_none_or(|b| total < b.0) {
                best = Some((total, boxes));
            }
        }
        if best.as_ref().is_some_and(|b| grow.volume >= BOX_FILL * b.0) {
            break;
        }
    }
    best.map_or_else(|| vec![one], |b| b.1)
}

/// Total order for finite box bounds, for grouping identical cross-sections.
fn ordered_float(n: f64) -> u64 {
    let bits = (if n == 0.0 { 0.0 } else { n }).to_bits();
    if bits & (1 << 63) == 0 { bits | (1 << 63) } else { !bits }
}

/// Join boxes whose union is itself a box, without filling any empty space.
///
/// Two boxes can be joined exactly when their bounds match on two axes and
/// their intervals overlap or touch on the third. Grouping by the two matching
/// axes and sweeping the third avoids comparing every pair. Repeating the
/// three passes lets a join along one axis enable another along a different
/// axis. Called after shape filtering, so there are at most 256 boxes.
pub(crate) fn coalesce_boxes(boxes: Vec<Block>) -> Vec<Block> {
    let mut boxes = boxes;
    loop {
        let before = boxes.len();
        for axis in 0..3 {
            let mut groups: std::collections::BTreeMap<[u64; 4], Vec<usize>> =
                std::collections::BTreeMap::new();
            for (i, b) in boxes.iter().enumerate() {
                let mut key = [0u64; 4];
                let mut at = 0;
                for k in 0..3 {
                    if k == axis {
                        continue;
                    }
                    key[at] = ordered_float(b.0[k] - b.1[k] / 2.0);
                    key[at + 1] = ordered_float(b.0[k] + b.1[k] / 2.0);
                    at += 2;
                }
                groups.entry(key).or_default().push(i);
            }
            let mut slots: Vec<Option<Block>> = boxes.iter().copied().map(Some).collect();
            for mut indices in groups.into_values() {
                indices.sort_by(|&a, &b| {
                    (boxes[a].0[axis] - boxes[a].1[axis] / 2.0)
                        .total_cmp(&(boxes[b].0[axis] - boxes[b].1[axis] / 2.0))
                });
                let Some((&first, rest)) = indices.split_first() else { continue };
                let mut current = first;
                for &next in rest {
                    let cur = slots[current].as_ref().unwrap();
                    let nxt = slots[next].as_ref().unwrap();
                    let cur_lo = cur.0[axis] - cur.1[axis] / 2.0;
                    let cur_hi = cur.0[axis] + cur.1[axis] / 2.0;
                    let next_lo = nxt.0[axis] - nxt.1[axis] / 2.0;
                    let next_hi = nxt.0[axis] + nxt.1[axis] / 2.0;
                    if next_lo <= cur_hi {
                        let hi = cur_hi.max(next_hi);
                        let joined = slots[current].as_mut().unwrap();
                        joined.0[axis] = (cur_lo + hi) / 2.0;
                        joined.1[axis] = hi - cur_lo;
                        slots[next] = None;
                    } else {
                        current = next;
                    }
                }
            }
            boxes = slots.into_iter().flatten().collect();
        }
        if boxes.len() == before {
            return boxes;
        }
    }
}

fn sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A box's corners, bottom face first.
    fn cuboid(lo: [f64; 3], hi: [f64; 3]) -> Hull {
        let mut out = Vec::new();
        for y in [lo[1], hi[1]] {
            for (x, z) in [(lo[0], lo[2]), (hi[0], lo[2]), (hi[0], hi[2]), (lo[0], hi[2])] {
                out.push([x, y, z]);
            }
        }
        out
    }

    #[test]
    fn version_6_hulls_are_read() {
        // One hull: a 9.1 x 1 x 1 box, as saved for a union.
        let corners = cuboid([-4.55, -0.5, -0.5], [4.55, 0.5, 0.5]);
        let mut data = b"CSGPHS".to_vec();
        data.extend(6u32.to_le_bytes());
        data.extend([0u8; 40]);
        data.extend(16u32.to_le_bytes());
        data.extend([0u8; 16]);
        data.extend(16u32.to_le_bytes());
        for f in [0.0f32, 0.0, 0.0, 1.0] {
            data.extend(f.to_le_bytes());
        }
        data.extend(24u32.to_le_bytes());
        data.extend(4u32.to_le_bytes());
        for c in corners.iter().flatten() {
            data.extend((*c as f32).to_le_bytes());
        }
        data.extend(36u32.to_le_bytes());
        data.extend([0u8; 36 * 4]);
        let read = hulls(&data, None).unwrap();
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].len(), 8);
        assert!((volume(&read[0]) - 9.1).abs() < 1e-3);
        assert_eq!(hulls(b"CSGPHS\x09\0\0\0xxxx", None), None);
    }

    #[test]
    fn stacked_boxes_split_where_they_meet() {
        let mut points = cuboid([0.0; 3], [2.0, 2.0, 2.0]);
        points.extend(cuboid([0.0, 2.0, 0.0], [2.0, 4.0, 2.0]));
        points.extend(cuboid([5.0, 0.0, 0.0], [6.0, 4.0, 2.0]));
        assert_eq!(split(&points, 3, 8), Some(vec![8, 8, 8]));
    }

    #[test]
    fn a_box_is_one_block_and_a_ramp_is_steps() {
        let boxes = hull_boxes(&cuboid([0.0; 3], [4.0, 1.0, 2.0]));
        assert_eq!(boxes, vec![([2.0, 0.5, 1.0], [4.0, 1.0, 2.0])]);
        // A wedge rising 8 along x over 8: half its box.
        let ramp = vec![[0.0, 0.0, 0.0], [8.0, 0.0, 0.0], [8.0, 8.0, 0.0], [0.0, 0.0, 4.0], [8.0, 0.0, 4.0], [8.0, 8.0, 4.0]];
        let boxes = hull_boxes(&ramp);
        assert!(boxes.len() > 1, "{boxes:?}");
        let total: f64 = boxes.iter().map(room).sum();
        assert!((128.0 - 1e-9..=128.0 / BOX_FILL + 1e-9).contains(&total), "{total}");
        // Every corner is in some box.
        for p in &ramp {
            assert!(boxes.iter().any(|(c, s)| (0..3).all(|k| (p[k] - c[k]).abs() <= s[k] / 2.0 + 1e-9)), "{p:?}");
        }
    }
}

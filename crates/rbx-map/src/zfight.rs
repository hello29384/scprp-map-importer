//! Keeping parts from z-fighting.
//!
//! Where two parts have faces in the same plane, facing the same way and
//! overlapping, the renderer can't tell which is in front and the overlap
//! flickers. That happens in maps as saved, and more after unions are rebuilt:
//! a union renders as one mesh, so its parts may share surfaces (a stripe flush
//! with the floor it's painted on) that fight once they're separate parts.
//!
//! So for every such pair that looks different (colour, material,
//! transparency or reflectance; identical surfaces can't visibly flicker), the
//! smaller part's fighting face is pushed out by a hair so it's in front. A
//! detail on a surface is usually the smaller part. A part that has to be in
//! front of one that was itself pushed goes one step further, and so on.

use crate::slab::{cross, dot, sub, Kind, Solid};
use rayon::prelude::*;
use serde_json::{json, Value as J};

/// How far a face is pushed out per layer, in studs. Deliberately not a round
/// number: builders often lift details by 0.01 or 0.05, and a face pushed by
/// exactly that would land in the detail's plane and fight with it instead.
const STEP: f64 = 0.013;
/// Pushing a face can bring it into another face's plane, so fights are
/// looked for again, this many times at most.
const PASSES: usize = 3;
/// Faces are pushed out at most this many layers.
const MAX_LAYERS: usize = 4;
/// Faces closer than this (along their normal) count as in the same plane.
const PLANE_TOLERANCE: f64 = 0.004;
/// Faces whose normals' dot product is below 1 minus this aren't parallel.
const ANGLE_TOLERANCE: f64 = 1e-5;
/// Faces must overlap by more than this in every direction to fight.
const MIN_OVERLAP: f64 = 1e-3;

/// How a face is moved out: along a local axis (0-2) at its + or - end, or,
/// for a wedge's slope, along the slope's normal.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Push {
    Axis(usize, bool),
    Slope,
}

/// A flat convex face of a part, in the world.
struct Face {
    normal: [f64; 3],
    points: Vec<[f64; 3]>,
    push: Push,
}

/// Pushes out (in place) faces of `rows` that fight with a bigger part's, and
/// returns how many parts were changed. Meshes, balls and invisible parts are
/// left alone.
pub fn separate_faces(rows: &mut [J]) -> usize {
    let mut changed = std::collections::HashSet::new();
    for _ in 0..PASSES {
        let moved = separate_once(rows);
        if moved.is_empty() {
            break;
        }
        changed.extend(moved);
    }
    changed.len()
}

/// One pass of [`separate_faces`]: the indices of the parts it moved.
fn separate_once(rows: &mut [J]) -> Vec<usize> {
    let solids: Vec<Option<Solid>> = rows.iter().map(solid).collect();
    let faces: Vec<Vec<Face>> = solids.iter().map(|s| s.as_ref().map(faces).unwrap_or_default()).collect();
    let bounds: Vec<([f64; 3], [f64; 3])> = faces.iter().map(|f| bounds(f)).collect();

    // Every fighting pair, with each side's fighting faces as a bit mask.
    let active: Vec<usize> = (0..rows.len()).filter(|&i| !faces[i].is_empty()).collect();
    let found: Vec<(usize, usize, u8, u8)> = touching_pairs(&bounds, &active)
        .into_par_iter()
        .filter_map(|(i, j)| {
            if same_look(&rows[i], &rows[j]) {
                return None;
            }
            let (mut mask_i, mut mask_j) = (0u8, 0u8);
            for (a, f) in faces[i].iter().enumerate() {
                for (b, g) in faces[j].iter().enumerate() {
                    if fighting(f, g) {
                        mask_i |= 1 << a;
                        mask_j |= 1 << b;
                    }
                }
            }
            (mask_i != 0).then_some((i, j, mask_i, mask_j))
        })
        .collect();
    let mut fights: Vec<Vec<(usize, u8)>> = vec![vec![]; rows.len()];
    for (i, j, mask_i, mask_j) in found {
        fights[i].push((j, mask_i));
        fights[j].push((i, mask_j));
    }

    // Bigger parts first, so each part only has to get in front of those
    // before it.
    let volume = |i: usize| solids[i].as_ref().map_or(0.0, |s| s.size.iter().product::<f64>());
    let mut order: Vec<usize> = (0..rows.len()).filter(|&i| !fights[i].is_empty()).collect();
    order.sort_by(|&a, &b| volume(b).total_cmp(&volume(a)));
    let mut rank = vec![usize::MAX; rows.len()];
    for (n, &i) in order.iter().enumerate() {
        rank[i] = n;
    }
    let mut layer = vec![0usize; rows.len()];
    let mut pushed = vec![0u8; rows.len()];
    for &i in &order {
        for &(j, mask) in &fights[i] {
            if rank[j] < rank[i] {
                layer[i] = layer[i].max(layer[j] + 1).min(MAX_LAYERS);
                pushed[i] |= mask;
            }
        }
    }

    let mut changed = Vec::new();
    for i in 0..rows.len() {
        let Some(s) = &solids[i] else { continue };
        if pushed[i] == 0 {
            continue;
        }
        changed.push(i);
        let out = STEP * layer[i] as f64;
        let (mut pos, mut size) = (s.pos, s.size);
        for (n, face) in faces[i].iter().enumerate() {
            if pushed[i] & (1 << n) == 0 {
                continue;
            }
            let shift = match face.push {
                // Grow along the axis and move the centre half as far, so
                // only this face moves.
                Push::Axis(k, positive) => {
                    size[k] += out;
                    let half = if positive { out / 2.0 } else { -out / 2.0 };
                    [0, 1, 2].map(|r| s.rot[3 * r + k] * half)
                }
                // A wedge's slope passes through its centre, so growing
                // doesn't move it: slide the wedge along the slope's normal.
                Push::Slope => face.normal.map(|x| x * out),
            };
            pos = [0, 1, 2].map(|k| pos[k] + shift[k]);
        }
        let mut cframe = pos.to_vec();
        cframe.extend(s.rot);
        rows[i][2] = json!(cframe);
        rows[i][3] = json!(size);
    }
    changed
}

fn solid(row: &J) -> Option<Solid> {
    let nums = |i: usize| -> Option<Vec<f64>> { row.get(i)?.as_array()?.iter().map(J::as_f64).collect() };
    let (cf, size) = (nums(2)?, nums(3)?);
    if cf.len() != 12 || size.len() != 3 || row.get(6)?.as_f64()? >= 1.0 {
        return None;
    }
    let s = Solid::new(&cf, [size[0], size[1], size[2]], row[1].as_str()?, row[10].as_str()?, &row[11]);
    (!matches!(s.kind, Kind::Other | Kind::Ball)).then_some(s)
}

/// Same colour, material, transparency and reflectance.
fn same_look(a: &J, b: &J) -> bool {
    (4..=7).all(|i| a.get(i) == b.get(i))
}

fn world(s: &Solid, p: [f64; 3]) -> [f64; 3] {
    [0, 1, 2].map(|r| s.pos[r] + s.rot[3 * r] * p[0] + s.rot[3 * r + 1] * p[1] + s.rot[3 * r + 2] * p[2])
}

fn turn(s: &Solid, v: [f64; 3]) -> [f64; 3] {
    [0, 1, 2].map(|r| s.rot[3 * r] * v[0] + s.rot[3 * r + 1] * v[1] + s.rot[3 * r + 2] * v[2])
}

/// The part's flat faces: all six of a block, a cylinder's two ends, and a
/// wedge's two sides, bottom, back and slope.
fn faces(s: &Solid) -> Vec<Face> {
    let [w, h, d] = s.size.map(|x| x / 2.0);
    let face = |normal: [f64; 3], points: Vec<[f64; 3]>, push: Push| Face {
        normal: turn(s, normal),
        points: points.into_iter().map(|p| world(s, p)).collect(),
        push,
    };
    // The outline across axis `k`, at either end.
    let ends = |k: usize| -> Vec<Face> {
        let Some(outline) = s.section(k) else { return vec![] };
        let (i, j) = match k {
            0 => (1, 2),
            1 => (0, 2),
            _ => (0, 1),
        };
        [false, true]
            .into_iter()
            .map(|positive| {
                let sign = if positive { 1.0 } else { -1.0 };
                let mut normal = [0.0; 3];
                normal[k] = sign;
                let points = outline
                    .iter()
                    .map(|p| {
                        let mut q = [0.0; 3];
                        q[k] = sign * s.size[k] / 2.0;
                        q[i] = p[0];
                        q[j] = p[1];
                        q
                    })
                    .collect();
                face(normal, points, Push::Axis(k, positive))
            })
            .collect()
    };
    match s.kind {
        Kind::Block => (0..3).flat_map(ends).collect(),
        Kind::Cylinder { axis, .. } => ends(axis),
        Kind::Wedge => {
            let mut all = ends(0);
            let bottom = vec![[-w, -h, -d], [w, -h, -d], [w, -h, d], [-w, -h, d]];
            all.push(face([0.0, -1.0, 0.0], bottom, Push::Axis(1, false)));
            let back = vec![[-w, -h, d], [w, -h, d], [w, h, d], [-w, h, d]];
            all.push(face([0.0, 0.0, 1.0], back, Push::Axis(2, true)));
            let length = h.hypot(d).max(1e-9);
            let slope = vec![[-w, -h, -d], [w, -h, -d], [w, h, d], [-w, h, d]];
            all.push(face([0.0, d / length, -h / length], slope, Push::Slope));
            all
        }
        Kind::Other | Kind::Ball => vec![],
    }
}

fn bounds(faces: &[Face]) -> ([f64; 3], [f64; 3]) {
    let mut lo = [f64::INFINITY; 3];
    let mut hi = [f64::NEG_INFINITY; 3];
    for p in faces.iter().flat_map(|f| &f.points) {
        for k in 0..3 {
            lo[k] = lo[k].min(p[k]);
            hi[k] = hi[k].max(p[k]);
        }
    }
    (lo, hi)
}

fn touching(a: ([f64; 3], [f64; 3]), b: ([f64; 3], [f64; 3])) -> bool {
    (0..3).all(|k| a.0[k] <= b.1[k] + PLANE_TOLERANCE && b.0[k] <= a.1[k] + PLANE_TOLERANCE)
}

/// Grid cell size (studs) for finding parts near each other.
const CELL: f64 = 16.0;
/// A part spanning more cells than this is checked against every other part
/// instead of being put in the grid (Roblox parts are at most 2048 studs, so
/// only oddly huge ones).
const MAX_CELLS: i64 = 1 << 18;

/// Every pair of `active` parts whose bounds are [`touching`], each once,
/// ordered as a sweep along X would meet them (lower X first, then lower
/// index), which is the order [`fighting`] has always been asked in.
///
/// Parts go into every 16-stud cell their bounds (grown by half the
/// tolerance on each side) cover, so two touching parts share every cell of
/// their overlap. Each pair is looked at in just one of those, the cell of
/// the overlap's lower corner: the one where, along every axis, at least one
/// of the two starts. So big parts that merely pass through a cell cost
/// nothing there.
fn touching_pairs(bounds: &[([f64; 3], [f64; 3])], active: &[usize]) -> Vec<(usize, usize)> {
    let half = PLANE_TOLERANCE / 2.0;
    let cell = |x: f64| ((x / CELL).floor() as i64).clamp(-(1 << 20), (1 << 20) - 1);
    let key = |c: [i64; 3]| c.iter().fold(0u64, |k, &v| (k << 21) | (v + (1 << 20)) as u64);
    let span = |i: usize| {
        let (lo, hi) = bounds[i];
        ([0, 1, 2].map(|k| cell(lo[k] - half)), [0, 1, 2].map(|k| cell(hi[k] + half)))
    };
    // (cell, part, which axes the part starts on in that cell as bits).
    let (mut entries, mut huge) = (Vec::new(), Vec::new());
    for &i in active {
        let (a, b) = span(i);
        let count = (0..3).map(|k| i128::from(b[k] - a[k] + 1)).product::<i128>();
        if count > i128::from(MAX_CELLS) {
            huge.push(i);
            continue;
        }
        for x in a[0]..=b[0] {
            for y in a[1]..=b[1] {
                for z in a[2]..=b[2] {
                    let starts = u8::from(x == a[0]) | u8::from(y == a[1]) << 1 | u8::from(z == a[2]) << 2;
                    entries.push((key([x, y, z]), i as u32, starts));
                }
            }
        }
    }
    entries.par_sort_unstable();

    // Runs of parts sharing a cell.
    let mut runs = Vec::new();
    let mut start = 0;
    for n in 1..=entries.len() {
        if n == entries.len() || entries[n].0 != entries[start].0 {
            runs.push(start..n);
            start = n;
        }
    }
    let order = |i: usize, j: usize| {
        if (bounds[i].0[0], i) <= (bounds[j].0[0], j) {
            (i, j)
        } else {
            (j, i)
        }
    };
    let mut pairs: Vec<(usize, usize)> = runs
        .into_par_iter()
        .flat_map_iter(|run| {
            let mut by_start: [Vec<usize>; 8] = Default::default();
            for &(_, i, starts) in &entries[run] {
                by_start[usize::from(starts)].push(i as usize);
            }
            let mut out = Vec::new();
            let mut check = |i: usize, j: usize| {
                if touching(bounds[i], bounds[j]) {
                    out.push(order(i, j));
                }
            };
            // Pairs that between them start on all three axes here.
            for a in 0..8 {
                for b in a..8 {
                    if a | b != 7 {
                        continue;
                    }
                    if a == b {
                        for (n, &i) in by_start[a].iter().enumerate() {
                            for &j in &by_start[a][n + 1..] {
                                check(i, j);
                            }
                        }
                    } else {
                        for &i in &by_start[a] {
                            for &j in &by_start[b] {
                                check(i, j);
                            }
                        }
                    }
                }
            }
            out
        })
        .collect();
    for (n, &i) in huge.iter().enumerate() {
        for &j in active {
            if j != i && !huge[..n].contains(&j) && touching(bounds[i], bounds[j]) {
                pairs.push(order(i, j));
            }
        }
    }
    pairs
}

/// Whether two faces lie in the same plane, face the same way and overlap.
fn fighting(f: &Face, g: &Face) -> bool {
    if dot(f.normal, g.normal) < 1.0 - ANGLE_TOLERANCE
        || g.points.iter().any(|&p| dot(f.normal, sub(p, f.points[0])).abs() > PLANE_TOLERANCE)
    {
        return false;
    }
    // Any two directions across the plane.
    let n = f.normal;
    let helper = if n[0].abs() < 0.9 { [1.0, 0.0, 0.0] } else { [0.0, 1.0, 0.0] };
    let u = cross(n, helper);
    let v = cross(n, u);
    let flat = |face: &Face| -> Vec<[f64; 2]> { face.points.iter().map(|&p| [dot(p, u), dot(p, v)]).collect() };
    overlapping(&flat(f), &flat(g))
}

/// Whether two convex polygons overlap by more than `MIN_OVERLAP` in every
/// direction (separating axis test).
fn overlapping(a: &[[f64; 2]], b: &[[f64; 2]]) -> bool {
    let project = |poly: &[[f64; 2]], axis: [f64; 2]| {
        poly.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), p| {
            let t = p[0] * axis[0] + p[1] * axis[1];
            (lo.min(t), hi.max(t))
        })
    };
    for poly in [a, b] {
        for (n, p) in poly.iter().enumerate() {
            let q = poly[(n + 1) % poly.len()];
            let length = (q[0] - p[0]).hypot(q[1] - p[1]);
            if length < 1e-9 {
                continue;
            }
            let axis = [(q[1] - p[1]) / length, (p[0] - q[0]) / length];
            let (a0, a1) = project(a, axis);
            let (b0, b1) = project(b, axis);
            if a1.min(b1) - a0.max(b0) <= MIN_OVERLAP {
                return false;
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDENTITY: [f64; 9] = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];

    fn row(class: &str, pos: [f64; 3], size: [f64; 3], color: f64) -> J {
        let mut cf = pos.to_vec();
        cf.extend(IDENTITY);
        json!(["P", class, cf, size, [color, 0, 0], "Plastic", 0, 0, true, true, "Block", false, [], [], [], 0, []])
    }

    fn nums(row: &J, i: usize) -> Vec<f64> {
        row[i].as_array().unwrap().iter().map(|x| x.as_f64().unwrap()).collect()
    }

    fn near(a: Vec<f64>, b: &[f64]) {
        assert!(a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-9), "{a:?} vs {b:?}");
    }

    #[test]
    fn grid_finds_exactly_the_touching_pairs() {
        // Boxes of every size, many overlapping; some big ones stacked, some
        // exactly flush with cell borders and the tolerance.
        let mut seed = 12345u64;
        let mut rand = |range: f64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 11) as f64 / (1u64 << 53) as f64 * range
        };
        let mut bounds = Vec::new();
        for n in 0..3000 {
            let size = match n % 10 {
                0 => 400.0,
                1..=3 => 40.0,
                _ => 4.0,
            };
            let lo = [rand(600.0) - 300.0, rand(100.0), rand(600.0) - 300.0].map(|x| (x * 4.0).round() / 4.0);
            let hi = [0, 1, 2].map(|k| lo[k] + (rand(size) * 4.0).round() / 4.0 + 0.002 * (n % 3) as f64);
            bounds.push((lo, hi));
        }
        bounds.push(([-1e9; 3], [1e9; 3])); // absurdly huge
        let active: Vec<usize> = (0..bounds.len()).collect();
        let mut expect = Vec::new();
        for i in 0..bounds.len() {
            for j in i + 1..bounds.len() {
                if touching(bounds[i], bounds[j]) {
                    expect.push(if (bounds[i].0[0], i) <= (bounds[j].0[0], j) { (i, j) } else { (j, i) });
                }
            }
        }
        let mut found = touching_pairs(&bounds, &active);
        found.sort();
        expect.sort();
        assert_eq!(found.len(), expect.len());
        assert_eq!(found, expect);
    }

    #[test]
    fn a_flush_stripe_comes_out_of_its_floor() {
        // Floor top at y = 0.5; the stripe's top is flush with it.
        let mut rows = vec![
            row("Part", [0.0, 0.4, 0.0], [1.0, 0.2, 4.0], 1.0),
            row("Part", [0.0, 0.0, 0.0], [10.0, 1.0, 10.0], 0.5),
            row("Part", [20.0, 0.0, 0.0], [1.0, 1.0, 1.0], 0.0),
        ];
        assert_eq!(separate_faces(&mut rows), 1);
        // Only the top moved, one step up.
        near(nums(&rows[0], 3), &[1.0, 0.2 + STEP, 4.0]);
        near(nums(&rows[0], 2)[..3].to_vec(), &[0.0, 0.4 + STEP / 2.0, 0.0]);
        near(nums(&rows[1], 3), &[10.0, 1.0, 10.0]);
    }

    #[test]
    fn edges_opposite_faces_and_lookalikes_dont_fight() {
        let mut rows = vec![
            // Side by side, tops in one plane but not overlapping.
            row("Part", [0.0, 0.0, 0.0], [2.0, 1.0, 2.0], 1.0),
            row("Part", [2.0, 0.0, 0.0], [2.0, 1.0, 2.0], 0.5),
            // Stacked: the bottom face meets the top face, facing away.
            row("Part", [0.0, 1.0, 0.0], [1.0, 1.0, 1.0], 0.0),
            // Overlapping and flush, but they look the same.
            row("Part", [10.0, 0.0, 0.0], [4.0, 1.0, 4.0], 1.0),
            row("Part", [11.0, 0.0, 0.0], [4.0, 1.0, 4.0], 1.0),
        ];
        let before = rows.clone();
        assert_eq!(separate_faces(&mut rows), 0);
        assert_eq!(rows, before);
    }

    #[test]
    fn layers_stack_and_wedge_slopes_slide() {
        let mut rows = vec![
            row("Part", [0.0, 0.0, 0.0], [10.0, 1.0, 10.0], 0.0),
            row("Part", [0.0, 0.25, 0.0], [4.0, 0.5, 4.0], 0.5),
            row("Part", [0.0, 0.4, 0.0], [1.0, 0.2, 1.0], 1.0),
            // A smaller wedge on the bigger one's slope, sharing no other face.
            row("WedgePart", [0.0, 10.0, 0.0], [4.0, 2.0, 2.0], 0.0),
            row("WedgePart", [0.0, 10.0, 0.0], [2.0, 1.0, 1.0], 1.0),
        ];
        assert_eq!(separate_faces(&mut rows), 3);
        // All three tops are flush: one step, then two.
        near(nums(&rows[1], 3), &[4.0, 0.5 + STEP, 4.0]);
        near(nums(&rows[1], 2)[..3].to_vec(), &[0.0, 0.25 + STEP / 2.0, 0.0]);
        near(nums(&rows[2], 3), &[1.0, 0.2 + 2.0 * STEP, 1.0]);
        near(nums(&rows[2], 2)[..3].to_vec(), &[0.0, 0.4 + STEP, 0.0]);
        let out = STEP / 2f64.sqrt();
        near(nums(&rows[4], 2)[..3].to_vec(), &[0.0, 10.0 + out, -out]);
        near(nums(&rows[4], 3), &[2.0, 1.0, 1.0]);
        near(nums(&rows[3], 2)[..3].to_vec(), &[0.0, 10.0, 0.0]);
    }
}

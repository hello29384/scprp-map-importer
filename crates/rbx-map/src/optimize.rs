//! Making a map lighter without changing how it looks.
//!
//! - Parts that are fully transparent and can't be touched are dropped (unless
//!   something visible hangs on them: decals, lights or SurfaceGuis).
//! - Exact copies of another part are dropped.
//! - Blocks that look and behave the same, sit in the same group, are turned
//!   the same way and line up face to face (or overlap) with the same cross
//!   section are merged into one. Wedges and cylinders merge the same way,
//!   end to end along their length.

use rayon::prelude::*;
use serde_json::{json, Value as J};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};

/// Coordinates are compared at this precision, in studs.
const PRECISION: f64 = 1e-3;
/// Roblox's largest part size along any axis; merges stop there.
const MAX_SIZE: f64 = 2048.0;

/// What [`optimize`] removed.
#[derive(Debug, Default, PartialEq)]
pub struct Optimized {
    /// Invisible parts that can't be touched.
    pub hidden: usize,
    /// Exact copies.
    pub duplicates: usize,
    /// Parts saved by merging (parts before minus parts after).
    pub merged: usize,
}

/// `rows` with invisible, duplicate and mergeable parts taken out.
pub fn optimize(rows: Vec<J>) -> (Vec<J>, Optimized) {
    let mut report = Optimized::default();
    // Copies: same in every field but the name. Rows are bucketed by a hash
    // and compared in full, so this is exact.
    let mut seen: HashMap<u64, Vec<usize>> = HashMap::new();
    let mut kept: Vec<J> = Vec::with_capacity(rows.len());
    for row in rows {
        if hidden(&row) {
            report.hidden += 1;
            continue;
        }
        let bucket = seen.entry(hash_fields(&row, |_| false)).or_default();
        if bucket.iter().any(|&k| same_fields(&kept[k], &row, |_| false)) {
            report.duplicates += 1;
            continue;
        }
        bucket.push(kept.len());
        kept.push(row);
    }
    // The duplicate index can be large on real maps. Release it before
    // allocating the separate family index and merge workspace.
    drop(seen);

    // Mergeable parts, by everything but their extent. Rows keep their place
    // in the map's order (a merged part takes its first part's).
    let mut out: Vec<(usize, J)> = Vec::with_capacity(kept.len());
    let mut families: Vec<Vec<Piece>> = Vec::new();
    let mut by_hash: HashMap<u64, Vec<usize>> = HashMap::new();
    for (index, row) in kept.into_iter().enumerate() {
        let piece = match Piece::new(row, index) {
            Ok(piece) => piece,
            Err(row) => {
                out.push((index, row));
                continue;
            }
        };
        let ids = by_hash.entry(piece.family_hash()).or_default();
        match ids.iter().find(|&&f| families[f][0].same_family(&piece)) {
            Some(&f) => families[f].push(piece),
            None => {
                ids.push(families.len());
                families.push(vec![piece]);
            }
        }
    }
    // Family lookup is no longer needed once all pieces are grouped.
    drop(by_hash);
    let before = families.iter().map(Vec::len).sum::<usize>();
    let merged: Vec<Vec<Piece>> = families
        .into_par_iter()
        .map(|mut family| {
            let axes: &[usize] = if family[0].any_axis { &[0, 1, 2] } else { &[0] };
            // Merging along one axis can line pieces up along another.
            loop {
                let count = family.len();
                for &k in axes {
                    family = merge_along(family, k);
                }
                if family.len() == count {
                    return family;
                }
            }
        })
        .collect();
    let after = merged.iter().map(Vec::len).sum::<usize>();
    out.extend(merged.into_iter().flatten().map(|p| (p.index, p.into_row())));
    report.merged = before - after;
    out.par_sort_by_key(|(index, _)| *index);
    (out.into_iter().map(|(_, row)| row).collect(), report)
}

/// Hash of a row's fields, leaving out those `skip` says (always the name,
/// field 0). Consistent with [`same_fields`].
fn hash_fields(row: &J, skip: impl Fn(usize) -> bool) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    if let Some(fields) = row.as_array() {
        fields.len().hash(&mut h);
        for (i, v) in fields.iter().enumerate() {
            if i != 0 && !skip(i) {
                hash_value(v, &mut h);
            }
        }
    }
    h.finish()
}

/// Whether two rows match in every field but the name and those `skip`
/// says, exactly as their JSON text would (so `1` and `1.0` differ).
fn same_fields(a: &J, b: &J, skip: impl Fn(usize) -> bool) -> bool {
    match (a.as_array(), b.as_array()) {
        (Some(x), Some(y)) => {
            x.len() == y.len() && x.iter().zip(y).enumerate().all(|(i, (p, q))| i == 0 || skip(i) || same_value(p, q))
        }
        _ => false,
    }
}

fn hash_value(v: &J, h: &mut impl Hasher) {
    match v {
        J::Null => 0u8.hash(h),
        J::Bool(b) => (1u8, b).hash(h),
        J::Number(n) => match (n.as_u64(), n.as_i64()) {
            (Some(u), _) => (2u8, u).hash(h),
            (None, Some(i)) => (3u8, i).hash(h),
            _ => (4u8, n.as_f64().unwrap_or(0.0).to_bits()).hash(h),
        },
        J::String(s) => (5u8, s).hash(h),
        J::Array(a) => {
            (6u8, a.len()).hash(h);
            a.iter().for_each(|x| hash_value(x, h));
        }
        J::Object(o) => {
            (7u8, o.len()).hash(h);
            for (k, x) in o {
                k.hash(h);
                hash_value(x, h);
            }
        }
    }
}

/// Equality as JSON text: numbers must match in kind (integer or float) and
/// bit for bit.
fn same_value(a: &J, b: &J) -> bool {
    match (a, b) {
        (J::Number(x), J::Number(y)) => match (x.as_u64(), y.as_u64(), x.as_i64(), y.as_i64()) {
            (Some(p), Some(q), _, _) => p == q,
            (None, None, Some(p), Some(q)) => p == q,
            (None, None, None, None) => {
                x.as_f64().map(f64::to_bits) == y.as_f64().map(f64::to_bits)
            }
            _ => false,
        },
        (J::Array(x), J::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(p, q)| same_value(p, q)),
        (J::Object(x), J::Object(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|((k, p), (l, q))| k == l && same_value(p, q))
        }
        _ => a == b,
    }
}

fn hidden(row: &J) -> bool {
    let empty = |i: usize| row.get(i).is_none_or(|v| v.as_array().is_some_and(Vec::is_empty));
    row[6].as_f64().is_some_and(|t| t >= 1.0) && row[8] == J::Bool(false) && empty(12) && empty(14) && empty(16)
}

/// A mergeable part: its row, and its extent along its own axes.
struct Piece {
    row: J,
    index: usize,
    rot: [f64; 9],
    /// The rotation at merging precision; pieces merge only when it matches.
    turn: [i64; 9],
    lo: [f64; 3],
    hi: [f64; 3],
    /// Blocks merge along any axis; wedges and cylinders only along X.
    any_axis: bool,
}

impl Piece {
    /// The row as a mergeable piece, or the row back if it can't merge.
    fn new(row: J, index: usize) -> Result<Piece, J> {
        let extent = || {
            let nums = |i: usize| -> Option<Vec<f64>> { row.get(i)?.as_array()?.iter().map(J::as_f64).collect() };
            let (cf, size) = (nums(2)?, nums(3)?);
            if cf.len() != 12 || size.len() != 3 || row.as_array()?.len() < 17 {
                return None;
            }
            let empty = |i: usize| row[i].as_array().is_some_and(Vec::is_empty);
            if !(empty(12) && empty(14) && empty(16)) || row[11] != J::Bool(false) {
                return None;
            }
            let any_axis = match (row[1].as_str()?, row[10].as_str()?) {
                ("Part", "Block") => true,
                ("WedgePart", _) | ("Part", "Cylinder") => false,
                _ => return None,
            };
            let rot: [f64; 9] = cf[3..12].try_into().ok()?;
            let along = |k: usize| rot[k] * cf[0] + rot[3 + k] * cf[1] + rot[6 + k] * cf[2];
            let lo = [0, 1, 2].map(|k| along(k) - size[k] / 2.0);
            let hi = [0, 1, 2].map(|k| along(k) + size[k] / 2.0);
            Some((rot, lo, hi, any_axis))
        };
        match extent() {
            Some((rot, lo, hi, any_axis)) => {
                let turn = rot.map(|x| (x / PRECISION).round() as i64);
                Ok(Piece { row, index, rot, turn, lo, hi, any_axis })
            }
            None => Err(row),
        }
    }

    /// Pieces in one family agree in everything but name, placement and size
    /// (rotation only to [`PRECISION`]).
    fn family_hash(&self) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        hash_fields(&self.row, |i| i == 2 || i == 3).hash(&mut h);
        self.turn.hash(&mut h);
        h.finish()
    }

    fn same_family(&self, other: &Piece) -> bool {
        self.turn == other.turn && same_fields(&self.row, &other.row, |i| i == 2 || i == 3)
    }

    fn into_row(self) -> J {
        let mut row = self.row;
        let centre = [0, 1, 2].map(|k| (self.lo[k] + self.hi[k]) / 2.0);
        let r = self.rot;
        let pos = [0, 1, 2].map(|i| r[3 * i] * centre[0] + r[3 * i + 1] * centre[1] + r[3 * i + 2] * centre[2]);
        let mut cframe = pos.to_vec();
        cframe.extend(r);
        row[2] = json!(cframe);
        row[3] = json!([0, 1, 2].map(|k| self.hi[k] - self.lo[k]));
        row
    }
}

fn snap(x: f64) -> i64 {
    (x / PRECISION).round() as i64
}

/// Joins pieces with the same cross section across axis `k` that touch or
/// overlap along it.
fn merge_along(pieces: Vec<Piece>, k: usize) -> Vec<Piece> {
    let (i, j) = match k {
        0 => (1, 2),
        1 => (0, 2),
        _ => (0, 1),
    };
    let mut lines: HashMap<[i64; 4], Vec<Piece>> = HashMap::new();
    for p in pieces {
        lines.entry([snap(p.lo[i]), snap(p.hi[i]), snap(p.lo[j]), snap(p.hi[j])]).or_default().push(p);
    }
    let mut out = Vec::new();
    for mut line in lines.into_values() {
        // Ties in original order, so the result never depends on hashing.
        line.sort_by(|a, b| a.lo[k].total_cmp(&b.lo[k]).then(a.index.cmp(&b.index)));
        let mut current: Option<Piece> = None;
        for p in line {
            match &mut current {
                Some(c) if p.lo[k] <= c.hi[k] + PRECISION && c.hi[k].max(p.hi[k]) - c.lo[k] <= MAX_SIZE + PRECISION => {
                    c.hi[k] = c.hi[k].max(p.hi[k]);
                    c.index = c.index.min(p.index);
                }
                _ => out.extend(current.replace(p)),
            }
        }
        out.extend(current);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(name: &str, class: &str, pos: [f64; 3], size: [f64; 3], color: f64) -> J {
        json!([name, class, [pos[0], pos[1], pos[2], 1, 0, 0, 0, 1, 0, 0, 0, 1], size, [color, 0, 0], "Plastic",
               0, 0, true, true, "Block", false, [], ["Smooth", "Smooth", "Smooth", "Smooth", "Smooth", "Smooth"], [], 0, []])
    }

    fn names(rows: &[J]) -> Vec<&str> {
        rows.iter().map(|r| r[0].as_str().unwrap()).collect()
    }

    #[test]
    fn drops_invisible_untouchable_parts_and_copies() {
        let mut ghost = row("Ghost", "Part", [0.0, 0.0, 0.0], [1.0, 1.0, 1.0], 0.0);
        ghost[6] = json!(1);
        ghost[8] = json!(false);
        let mut wall = ghost.clone();
        wall[0] = json!("InvisibleWall");
        wall[8] = json!(true);
        let mut lit = ghost.clone();
        lit[0] = json!("Lamp");
        lit[14] = json!([["PointLight"]]);
        let a = row("A", "Part", [9.0, 0.0, 0.0], [1.0, 1.0, 1.0], 1.0);
        let copy = row("Copy", "Part", [9.0, 0.0, 0.0], [1.0, 1.0, 1.0], 1.0);
        let (rows, report) = optimize(vec![ghost, wall, lit, a, copy]);
        assert_eq!(names(&rows), vec!["InvisibleWall", "Lamp", "A"]);
        assert_eq!(report, Optimized { hidden: 1, duplicates: 1, merged: 0 });
    }

    #[test]
    fn merges_lined_up_lookalikes_in_order() {
        let (rows, report) = optimize(vec![
            row("Other", "Part", [0.0, 5.0, 0.0], [1.0, 1.0, 1.0], 0.5),
            // A 3x1 row of blocks, then a matching row beside it: one 3x2 block.
            row("A", "Part", [0.0, 0.0, 0.0], [1.0, 1.0, 1.0], 1.0),
            row("B", "Part", [1.0, 0.0, 0.0], [1.0, 1.0, 1.0], 1.0),
            row("C", "Part", [2.0, 0.0, 0.0], [1.0, 1.0, 1.0], 1.0),
            row("D", "Part", [1.0, 0.0, 1.0], [3.0, 1.0, 1.0], 1.0),
            // Lined up but a different colour.
            row("Red", "Part", [3.0, 0.0, 0.0], [1.0, 1.0, 1.0], 0.0),
            // Wedges only join along X.
            row("W1", "WedgePart", [0.0, 9.0, 0.0], [1.0, 1.0, 1.0], 1.0),
            row("W2", "WedgePart", [0.0, 9.0, 1.0], [1.0, 1.0, 1.0], 1.0),
            row("W3", "WedgePart", [1.0, 9.0, 0.0], [1.0, 1.0, 1.0], 1.0),
        ]);
        assert_eq!(names(&rows), vec!["Other", "A", "Red", "W1", "W2"]);
        assert_eq!(report.merged, 4);
        assert_eq!(rows[1][2], json!([1.0, 0.0, 0.5, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]));
        assert_eq!(rows[1][3], json!([3.0, 1.0, 2.0]));
        assert_eq!(rows[3][3], json!([2.0, 1.0, 1.0]));
    }

    #[test]
    fn copies_match_as_json_text_does() {
        let a = row("A", "Part", [9.0, 0.0, 0.0], [1.0, 1.0, 1.0], 1.0);
        let mut int_color = a.clone();
        int_color[0] = json!("IntColour");
        int_color[4] = json!([1, 0, 0]); // 1 isn't 1.0 in the text
        let mut negative_zero = a.clone();
        negative_zero[0] = json!("NegZero");
        negative_zero[4] = json!([1.0, -0.0, 0]);
        let mut copy = a.clone();
        copy[0] = json!("Copy");
        let (rows, report) = optimize(vec![a, int_color, negative_zero, copy]);
        assert_eq!(names(&rows), vec!["A", "IntColour", "NegZero"]);
        assert_eq!(report.duplicates, 1);
    }

    #[test]
    fn merged_parts_stay_within_roblox_size_limit() {
        // Five 512-stud plates in a row: 2048 is the most one part can be.
        let plates: Vec<J> = (0..5)
            .map(|n| row(&format!("P{n}"), "Part", [n as f64 * 512.0, 0.0, 0.0], [512.0, 4.0, 512.0], 1.0))
            .collect();
        let (rows, report) = optimize(plates);
        assert_eq!(report.merged, 3);
        let widths: Vec<f64> = rows.iter().map(|r| r[3][0].as_f64().unwrap()).collect();
        assert_eq!(widths, vec![2048.0, 512.0]);
    }
}

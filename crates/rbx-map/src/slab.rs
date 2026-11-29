//! Applying a union's cut-outs where that can be done with plain parts.
//!
//! A box cut-out turned the same way as a block (most doorways, windows,
//! recesses and notches) is taken out exactly: the block is split along the
//! cut-out's faces and the cells outside it are kept, merged into boxes.
//! Otherwise, a cut-out that passes all the way through a flat part (a table
//! top cut at an angle) only changes the part's outline. So for each part we find
//! the axis most cut-outs go straight through, subtract their outlines from the
//! part's in 2D, and rebuild what's left from parts: rectangles as blocks when
//! every edge is square to the part, otherwise triangles, each made of two
//! wedges. Cut-outs at an angle that don't go all the way through are left
//! out (the part stays filled there). A cylinder with cut-outs through it
//! lengthwise (a pipe, a tunnel's half-pipe) becomes a ring of boxes around
//! its axis or, if too narrow to walk through, one part wearing the carved
//! shape as a mesh for the bot to upload. Other shapes aren't carved.

use geo::{Area, BooleanOps, Contains, Coord, Intersects, LineString, MultiPolygon, Point, Polygon, TriangulateEarcut};
use serde_json::{json, Value as J};

/// Segments used for a round cut-out's outline.
pub(crate) const CIRCLE_SEGMENTS: usize = 16;
/// Boxes per full turn when a cylinder is carved into a ring.
const RING_SEGMENTS: usize = 16;
/// Carved round parts narrower than this (studs across) are meshed rather
/// than made of boxes: nobody walks through them, so their own solid
/// collision is fine. Wider ones (tunnels) keep their rings.
const MESH_ACROSS: f64 = 6.0;
/// Sides of a round outline in a carved part's mesh.
pub(crate) const MESH_SEGMENTS: usize = 48;
/// A part that would need more pieces than this is left uncarved (filled), to
/// keep maps loadable...
const MAX_PIECES: usize = 24;
/// ...unless what's cut out of it is big enough to walk through (at least
/// `WALK_THROUGH` studs across both ways: a doorway, a tunnel's mouth): then
/// up to this many. A round or arched hole through a wall takes ~40 wedges,
/// and filled it walls off the tunnel behind it.
const MAX_PIECES_WALKABLE: usize = 64;
const WALK_THROUGH: f64 = 4.0;
/// How far a cut-out may fall short of a part's faces and still count as
/// going through (float noise from Studio).
const THROUGH_SLACK: f64 = 0.02;
/// Pieces thinner than this are dropped.
pub(crate) const MIN_PIECE: f64 = 0.001;
/// A round part's two sides are equal to within this share of the larger
/// (Studio's own float noise, the same bucket the cylinder audit used: of
/// 1547 cylinders in the reference map, only 278 differ by under 10% this
/// way); past it, a cylinder's cross-section is an ellipse.
pub(crate) const ROUND_TOLERANCE: f64 = 0.001;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Kind {
    Block,
    /// Roblox wedge: the slope rises from the bottom front edge to the top
    /// back edge; its outline is a triangle across its X axis.
    Wedge,
    /// Cylinder along local `axis`: a Part with Shape Cylinder (X axis,
    /// circular) or a block with a CylinderMesh (Y axis, stretched to fit).
    Cylinder { axis: usize, round: bool },
    /// A Part with Shape Ball: round, as wide as its smallest side.
    Ball,
    Other,
}

/// A box-like solid in some frame: centre, rotation (row-major, columns are the
/// local axes), size and shape.
#[derive(Clone, Debug)]
pub(crate) struct Solid {
    pub pos: [f64; 3],
    pub rot: [f64; 9],
    pub size: [f64; 3],
    pub kind: Kind,
}

impl Solid {
    /// From a CFrame (12 floats), size and the part's class, shape and mesh
    /// (row fields 1, 10 and 11).
    pub fn new(cframe: &[f64], size: [f64; 3], class: &str, shape: &str, mesh: &J) -> Solid {
        let unit = |v: &J| {
            v.as_array().is_some_and(|a| a.iter().all(|x| x.as_f64().is_some_and(|x| (x - 1.0).abs() < 1e-3)))
        };
        let still = |v: &J| {
            v.as_array().is_some_and(|a| a.iter().all(|x| x.as_f64().is_some_and(|x| x.abs() < 1e-3)))
        };
        let plain_mesh = unit(&mesh[4]) && still(&mesh[5]);
        let kind = match (class, shape, mesh.get(0).and_then(J::as_str)) {
            ("WedgePart", _, None) => Kind::Wedge,
            ("Part", "Block", None) => Kind::Block,
            ("Part", "Cylinder", None) => Kind::Cylinder { axis: 0, round: true },
            ("Part", "Ball", None) => Kind::Ball,
            ("Part", _, Some("BlockMesh")) if plain_mesh => Kind::Block,
            ("Part", _, Some("CylinderMesh")) if plain_mesh => Kind::Cylinder { axis: 1, round: false },
            _ => Kind::Other,
        };
        Solid {
            pos: [cframe[0], cframe[1], cframe[2]],
            rot: cframe[3..12].try_into().unwrap(),
            size,
            kind,
        }
    }

    pub(crate) fn axis(&self, k: usize) -> [f64; 3] {
        [self.rot[k], self.rot[3 + k], self.rot[6 + k]]
    }

    /// Whether a cylinder along its own axis `k` is round: its sides across
    /// the other two axes are equal (within `ROUND_TOLERANCE`). A native
    /// Shape Cylinder is only round when Y equals Z (anywhere else Roblox
    /// draws radius `min(Y, Z)`); a CylinderMesh cylinder is stretched to its
    /// part, so it's round whichever two sides are its ellipse.
    pub(crate) fn round_across(&self, k: usize) -> bool {
        let (i, j) = others(k);
        let (a, b) = (self.size[i], self.size[j]);
        (a - b).abs() <= ROUND_TOLERANCE * a.max(b).max(MIN_PIECE)
    }

    /// Whether world point `p` is inside, at least `inset` (a fraction of
    /// each side) in from its faces; a shape not worked out here (a corner
    /// wedge, a truss, a part wearing a mesh) as its box.
    fn holds(&self, p: [f64; 3], inset: f64) -> bool {
        let d = sub(p, self.pos);
        // In local axes, as fractions of the half size (-1..1 on the box).
        let l = [0, 1, 2].map(|k| dot(d, self.axis(k)) / (self.size[k] / 2.0).max(MIN_PIECE));
        let inside = 1.0 - inset;
        let boxed = l.iter().all(|x| x.abs() < inside);
        match self.kind {
            Kind::Block | Kind::Other => boxed,
            // Solid under the slope from the bottom front (y -1, z -1) to
            // the top back (y 1, z 1).
            Kind::Wedge => boxed && l[1] - l[2] < -inset,
            Kind::Cylinder { axis, round } => {
                let (i, j) = others(axis);
                let (si, sj) = (self.size[i] / 2.0, self.size[j] / 2.0);
                let (ri, rj) = if round { (si.min(sj), si.min(sj)) } else { (si, sj) };
                let (a, b) = (l[i] * si / ri.max(MIN_PIECE), l[j] * sj / rj.max(MIN_PIECE));
                l[axis].abs() < inside && (a * a + b * b).sqrt() < inside
            }
            Kind::Ball => {
                let r = self.size.iter().cloned().fold(f64::INFINITY, f64::min) / 2.0;
                let len = [0, 1, 2].map(|k| l[k] * self.size[k] / 2.0 / r.max(MIN_PIECE));
                dot(len, len).sqrt() < inside
            }
        }
    }

    /// The outline across local axis `k`, in the other two axes' coordinates
    /// (lower axis first), or `None` if the shape isn't a prism along `k`.
    pub(crate) fn section(&self, k: usize) -> Option<Vec<[f64; 2]>> {
        self.section_with(k, CIRCLE_SEGMENTS)
    }

    /// [`Solid::section`], with `segments` sides to round outlines.
    pub(crate) fn section_with(&self, k: usize, segments: usize) -> Option<Vec<[f64; 2]>> {
        let (i, j) = others(k);
        let (a, b) = (self.size[i] / 2.0, self.size[j] / 2.0);
        match self.kind {
            Kind::Block => Some(vec![[-a, -b], [a, -b], [a, b], [-a, b]]),
            // Across X the outline is the triangle bottom-front, bottom-back,
            // top-back (Y up, Z back).
            Kind::Wedge if k == 0 => Some(vec![[-a, -b], [-a, b], [a, b]]),
            Kind::Cylinder { axis, round } if axis == k => {
                let (ra, rb) = if round { (a.min(b), a.min(b)) } else { (a, b) };
                Some(
                    (0..segments)
                        .map(|s| {
                            let t = s as f64 / segments as f64 * std::f64::consts::TAU;
                            [ra * t.cos(), rb * t.sin()]
                        })
                        .collect(),
                )
            }
            _ => None,
        }
    }
}


/// Samples along each side of a cut-out when checking it was taken out.
const CHECK_SAMPLES: usize = 6;
/// How far in from a cut-out's faces it's checked (a fraction of each side):
/// round cut-outs are carved as 16-sided outlines, a little inside them.
const CHECK_INSET: f64 = 0.08;

/// About how much (cubic studs) of `cuts` the `pieces` carved from `row`
/// still fill: what's left in where a cut-out couldn't be taken out (a part
/// carving can't handle, more pieces than allowed, a cut-out at an angle
/// that stops part way). Points through each cut-out the part held are
/// checked against the pieces; a piece wearing its carved shape as a mesh is
/// exact.
pub(crate) fn left_filled(row: &J, pieces: &[J], cuts: &[Solid]) -> f64 {
    if cuts.is_empty() || pieces.is_empty() {
        return 0.0;
    }
    let Some(part) = row_solid(row) else { return 0.0 };
    let solids: Vec<Solid> = pieces
        .iter()
        .filter(|p| p.get(11).and_then(|m| m.get(7)).is_none())
        .filter_map(row_solid)
        .collect();
    let reach = |s: &Solid| dot(s.size, s.size).sqrt() / 2.0;
    let mut filled = 0.0;
    for cut in cuts {
        if dot(sub(cut.pos, part.pos), sub(cut.pos, part.pos)).sqrt() > reach(cut) + reach(&part) {
            continue;
        }
        let step = 1.0 / CHECK_SAMPLES as f64;
        let each = cut.size.iter().product::<f64>() * step.powi(3);
        for n in 0..CHECK_SAMPLES.pow(3) {
            let i = [n % CHECK_SAMPLES, n / CHECK_SAMPLES % CHECK_SAMPLES, n / CHECK_SAMPLES / CHECK_SAMPLES];
            // A little off centre, differently along each axis, so points
            // don't fall on the seams of pieces cut symmetrically (their
            // faces count as outside).
            let at = [0, 1, 2].map(|k| ((i[k] as f64 + 0.5) * step * 2.0 - 1.0 + [0.0173, 0.0311, 0.0057][k]) * (1.0 - CHECK_INSET));
            let p = [0, 1, 2].map(|d| cut.pos[d] + (0..3).map(|k| at[k] * cut.size[k] / 2.0 * cut.axis(k)[d]).sum::<f64>());
            if !cut.holds(p, CHECK_INSET) || !part.holds(p, 0.0) {
                continue;
            }
            if solids.iter().any(|s| s.holds(p, 0.0)) {
                filled += each;
            }
        }
    }
    filled
}

/// A row's part as a solid.
pub(crate) fn row_solid(row: &J) -> Option<Solid> {
    let nums = |i: usize| -> Option<Vec<f64>> { row.get(i)?.as_array()?.iter().map(J::as_f64).collect() };
    let (cf, size) = (nums(2)?, nums(3)?);
    if cf.len() != 12 || size.len() != 3 {
        return None;
    }
    Some(Solid::new(&cf, [size[0], size[1], size[2]], row[1].as_str().unwrap_or(""), row[10].as_str().unwrap_or(""), &row[11]))
}

/// Whether directions `a` and `b` (unit) are the same axis closely enough
/// to treat as one over `reach` studs: off by under `THROUGH_SLACK` there.
/// Just near isn't enough: a cut-out turned 2 degrees, carved as if lined
/// up, cuts a 40-stud part 0.7 studs past itself at its ends.
pub(crate) fn lined_up(a: [f64; 3], b: [f64; 3], reach: f64) -> bool {
    let d = dot(a, b).abs();
    d > 0.999 && (1.0 - d * d).max(0.0).sqrt() * reach < THROUGH_SLACK
}

pub(crate) fn others(k: usize) -> (usize, usize) {
    match k {
        0 => (1, 2),
        1 => (0, 2),
        _ => (0, 1),
    }
}

pub(crate) fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

pub(crate) fn sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

pub(crate) fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}

pub(crate) fn polygon(points: &[[f64; 2]]) -> Polygon<f64> {
    Polygon::new(LineString::from(points.iter().map(|p| (p[0], p[1])).collect::<Vec<_>>()), vec![])
}

/// The row's part with every through-going cut-out in `cuts` subtracted, as
/// the row itself (untouched), several rows (the remaining pieces), or none
/// (cut away entirely).
pub(crate) fn carve(row: &J, cuts: &[Solid]) -> Vec<J> {
    carve_with(row, cuts, MAX_PIECES, MAX_PIECES_WALKABLE)
}

/// [`carve`] with explicit piece budgets. A nested-negative cut-out's shape
/// (see `crate::unions::negate_shape`) is only a subtractive solid, not rows
/// loaded into the map, so it can afford more pieces than a spawned part.
pub(crate) fn carve_with(row: &J, cuts: &[Solid], max_pieces: usize, max_walkable: usize) -> Vec<J> {
    let nums = |i: usize| -> Option<Vec<f64>> { row.get(i)?.as_array()?.iter().map(J::as_f64).collect() };
    let (Some(cf), Some(size)) = (nums(2), nums(3)) else { return vec![row.clone()] };
    if cuts.is_empty() || cf.len() != 12 || size.len() != 3 {
        return vec![row.clone()];
    }
    let part = Solid::new(
        &cf,
        [size[0], size[1], size[2]],
        row[1].as_str().unwrap_or(""),
        row[10].as_str().unwrap_or(""),
        &row[11],
    );
    // A cylinder cut along its length: a ring of boxes. Other round parts
    // stay whole: their curved outlines would take dozens of wedges each.
    if let Kind::Cylinder { axis, .. } = part.kind {
        return carve_round(row, &part, axis, cuts);
    }
    if !matches!(part.kind, Kind::Block | Kind::Wedge) {
        return vec![row.clone()];
    }

    // Box cut-outs lined up with a block, whether or not they go through;
    // then any others, on each piece.
    if part.kind == Kind::Block {
        if let Some((pieces, used)) = carve_aligned(&part, cuts) {
            if pieces.len() <= max_pieces {
                let rows = piece_rows(row, pieces);
                let rest: Vec<Solid> =
                    cuts.iter().enumerate().filter(|(n, _)| !used.contains(n)).map(|(_, c)| c.clone()).collect();
                if rest.is_empty() {
                    return rows;
                }
                let carved: Vec<J> = rows.iter().flat_map(|r| carve_with(r, &rest, max_pieces, max_walkable)).collect();
                return if carved.len() <= max_pieces { carved } else { rows };
            }
        }
    }

    // The axis the most cut-outs go straight through.
    let mut best: Option<(usize, Polygon<f64>, Vec<Polygon<f64>>)> = None;
    for k in 0..3 {
        let Some(outline) = part.section(k) else { continue };
        let outline = polygon(&outline);
        let through = through_cuts(&part, k, &outline, cuts, CIRCLE_SEGMENTS);
        if !through.is_empty() && best.as_ref().is_none_or(|(_, _, b)| through.len() > b.len()) {
            best = Some((k, outline, through));
        }
    }
    let Some((k, outline, through)) = best else { return vec![row.clone()] };

    let mut rest = MultiPolygon(vec![outline.clone()]);
    for cut in &through {
        rest = rest.difference(cut);
    }
    let (before, after) = (outline.unsigned_area(), rest.unsigned_area());
    if (before - after).abs() < 1e-9 {
        return vec![row.clone()];
    }
    if after < 1e-9 {
        return vec![];
    }

    let pieces = if rectilinear(&rest) {
        rectangles(&rest).into_iter().map(|r| block_piece(&part, k, r)).collect::<Vec<_>>()
    } else {
        rest.0
            .iter()
            .flat_map(|poly| poly.earcut_triangles())
            .flat_map(|t| triangle_wedges(&part, k, [t.v1(), t.v2(), t.v3()]))
            .collect()
    };
    if pieces.len() > max_pieces && (pieces.len() > max_walkable || !walkable(&outline, &rest)) {
        return vec![row.clone()];
    }
    piece_rows(row, pieces)
}

/// The axis most of `cuts` run straight through, for extruding a carved shape
/// into a mesh (see [`carved_mesh`]). `None` when no cut goes all the way
/// through: a mesh would ignore it, which would misshape the part.
///
/// The outline must use the same [`MESH_SEGMENTS`] resolution as the emitted
/// mesh: a round part's 16-sided `section()` is inset enough from its true
/// circle that a shallow cut grazing the rim can miss it, while the 48-sided
/// mesh (and [`mesh_walkable`]) sees the cut. Deciding from one resolution and
/// drawing another would mesh a part whose cut-out the decision didn't see.
pub(crate) fn mesh_axis(part: &Solid, cuts: &[Solid]) -> Option<usize> {
    let mut best = None;
    for k in 0..3 {
        let Some(outline) = part.section_with(k, MESH_SEGMENTS) else { continue };
        let count = through_cuts(part, k, &polygon(&outline), cuts, MESH_SEGMENTS).len();
        if count > 0 && best.is_none_or(|(_, n)| count > n) {
            best = Some((k, count));
        }
    }
    best.map(|(k, _)| k)
}

/// Whether the region taken out by the through cuts along `k` has a locally
/// walkable stretch (a `WALK_THROUGH` square inside it). Unlike [`walkable`],
/// which uses a bounding box and so calls a long diagonal slot walkable, this
/// keeps thin slots colliding as the part's box.
pub(crate) fn mesh_walkable(part: &Solid, k: usize, cuts: &[Solid]) -> bool {
    use geo::BoundingRect;
    let Some(outline) = part.section_with(k, MESH_SEGMENTS) else { return false };
    let outline = polygon(&outline);
    let mut rest = MultiPolygon(vec![outline.clone()]);
    for cut in through_cuts(part, k, &outline, cuts, MESH_SEGMENTS) {
        rest = rest.difference(&cut);
    }
    let removed = MultiPolygon(vec![outline]).difference(&rest);
    let half = WALK_THROUGH / 2.0;
    // Probe each part of the removed region over its own bounds, with two
    // different phases so a hole between sample points isn't missed. Every
    // probe tests the middle and edges of the square, not just its corners.
    for poly in &removed.0 {
        let Some(rect) = poly.bounding_rect() else { continue };
        if rect.width() < WALK_THROUGH || rect.height() < WALK_THROUGH {
            continue;
        }
        let nx = ((rect.width() / half).ceil() as usize).clamp(1, 32);
        let ny = ((rect.height() / half).ceil() as usize).clamp(1, 32);
        for i in 0..nx {
            for j in 0..ny {
                for (ox, oy) in [(0.5, 0.5), (0.25, 0.25)] {
                    let x = rect.min().x + (i as f64 + ox) * rect.width() / nx as f64;
                    let y = rect.min().y + (j as f64 + oy) * rect.height() / ny as f64;
                    if (-2..=2).all(|a| {
                        (-2..=2).all(|b| {
                            removed.contains(&Point::new(x + a as f64 * half / 2.0, y + b as f64 * half / 2.0))
                        })
                    }) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Whether what's taken out of `outline` to leave `rest` has a stretch big
/// enough to walk through (see `MAX_PIECES_WALKABLE`).
fn walkable(outline: &Polygon<f64>, rest: &MultiPolygon<f64>) -> bool {
    use geo::BoundingRect;
    MultiPolygon(vec![outline.clone()]).difference(rest).0.iter().any(|hole| {
        hole.bounding_rect().is_some_and(|r| r.width() >= WALK_THROUGH && r.height() >= WALK_THROUGH)
    })
}

/// A cylinder cut through lengthwise (a pipe, a half-pipe, a tunnel's shell):
/// its cross-section minus those cut-outs, as a ring of boxes around its axis,
/// one per `RING_SEGMENTS`-th of a turn for each stretch of the section along
/// that slice's middle, with flat inner and outer faces (as tunnels are built
/// by hand; a triangulated curve would take several times the parts).
/// Cut-outs across it are left out; untouched if nothing goes through it.
fn carve_round(row: &J, part: &Solid, k: usize, cuts: &[Solid]) -> Vec<J> {
    let Some(outline) = part.section(k) else { return vec![row.clone()] };
    let outline = polygon(&outline);
    let through = through_cuts(part, k, &outline, cuts, CIRCLE_SEGMENTS);
    if through.is_empty() {
        return vec![row.clone()];
    }
    let mut rest = MultiPolygon(vec![outline.clone()]);
    for cut in &through {
        rest = rest.difference(cut);
    }
    let (before, after) = (outline.unsigned_area(), rest.unsigned_area());
    if (before - after).abs() < 1e-9 {
        return vec![row.clone()];
    }
    if after < 1e-9 {
        return vec![];
    }
    let (i, j) = others(k);
    let (ai, aj, along) = (part.axis(i), part.axis(j), part.axis(k));
    let reach = part.size[i].max(part.size[j]);
    let step = std::f64::consts::TAU / RING_SEGMENTS as f64;
    let mut pieces = Vec::new();
    for n in 0..RING_SEGMENTS {
        let angle = (n as f64 + 0.5) * step;
        let dir = [angle.cos(), angle.sin()];
        for (r0, r1) in ray_intervals(&rest, dir, reach) {
            if r1 - r0 < MIN_PIECE {
                continue;
            }
            // Wide enough to meet the next slice at the outer face.
            let width = 2.0 * r1 * (step / 2.0).tan();
            let out = [0, 1, 2].map(|d| dir[0] * ai[d] + dir[1] * aj[d]);
            let side = cross(along, out);
            let mid = (r0 + r1) / 2.0;
            let pos = [0, 1, 2].map(|d| part.pos[d] + mid * out[d]);
            pieces.push(("Part", cframe(pos, along, out, side), [part.size[k], r1 - r0, width]));
        }
    }
    let over = pieces.len() > MAX_PIECES && (pieces.len() > MAX_PIECES_WALKABLE || !walkable(&outline, &rest));
    let rings = if over { vec![row.clone()] } else { piece_rows(row, pieces) };
    // A native Shape Cylinder ring is a circle of radius `r` (the smaller
    // side): a round cylinder gets it, and the rings stand in for the mesh
    // when it can't be uploaded. An elliptical one keeps its ellipse: the
    // rings would flatten it, so the carved shape as a mesh, or else the
    // plain ellipse, native rings only if the centre stays open.
    let round = matches!(part.kind, Kind::Cylinder { round: true, .. }) && part.round_across(k);
    if !round {
        let instead = if reach < MESH_ACROSS || row[8] == J::Bool(false) || !rest.contains(&Point::new(0.0, 0.0)) {
            // The rings are right for this cut (too narrow to walk through,
            // nothing to collide with, or open through the middle, where
            // rings and ellipse agree).
            &rings[..]
        } else {
            // Solid through the middle: rings would fill the bore or cut away
            // its wall, so the plain ellipse, which keeps it, is what a failed
            // upload falls back to.
            &[]
        };
        if let Some(meshed) = carved_mesh(row, part, k, cuts, instead) {
            return vec![meshed];
        }
        if instead.is_empty() {
            return vec![elliptic_cylinder(row)];
        }
    }
    // Too narrow to walk through, or not solid anyway: one part wearing the
    // carved shape as a mesh, keeping its own collision.
    if reach < MESH_ACROSS || row[8] == J::Bool(false) {
        if let Some(meshed) = carved_mesh(row, part, k, cuts, &rings) {
            return vec![meshed];
        }
    }
    rings
}

/// `row` wearing its carved shape as a mesh: the cross-section minus the
/// cut-outs through it (rounder than the rings), pushed along axis `k`. The
/// mesh isn't uploaded yet: the row's mesh carries it as an 8th field,
/// `{"gltf": ..., "instead": rows}`, for the bot, which loads `instead` (the
/// rings) if it can't upload it.
pub(crate) fn carved_mesh(row: &J, part: &Solid, k: usize, cuts: &[Solid], instead: &[J]) -> Option<J> {
    let outline = polygon(&part.section_with(k, MESH_SEGMENTS)?);
    let mut rest = MultiPolygon(vec![outline.clone()]);
    for cut in through_cuts(part, k, &outline, cuts, MESH_SEGMENTS) {
        rest = rest.difference(&cut);
    }
    let (i, j) = others(k);
    let mut prism = crate::prism::extrude(&rest, part.size[k], [i, j, k])?;
    // Uploaded squeezed into a 1-stud cube and scaled back by the mesh, so
    // parts cut the same way share one upload whatever their size (rounded,
    // against float noise). Normals are squeezed the opposite way, so they
    // come out right once the mesh is scaled.
    let (mut lo, mut hi) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
    for p in &prism.positions {
        for d in 0..3 {
            lo[d] = lo[d].min(p[d]);
            hi[d] = hi[d].max(p[d]);
        }
    }
    let center = [0, 1, 2].map(|d| (lo[d] + hi[d]) / 2.0);
    let scale = [0, 1, 2].map(|d| (hi[d] - lo[d]).max(MIN_PIECE));
    for p in &mut prism.positions {
        *p = [0, 1, 2].map(|d| ((p[d] - center[d]) / scale[d] * 1e4).round() / 1e4);
    }
    for n in &mut prism.normals {
        let v = [0, 1, 2].map(|d| n[d] * scale[d]);
        let len = dot(v, v).sqrt();
        *n = v.map(|x| ((x / len) * 1e4).round() / 1e4);
    }
    let uvs = vec![[0.0; 2]; prism.positions.len()];
    let gltf = crate::terrain::gltf(&prism.positions, &prism.normals, &uvs, &prism.triangles, [0.0; 3]);
    let mut meshed = row.clone();
    meshed[11] = json!([
        "SpecialMesh",
        "FileMesh",
        "",
        "",
        scale,
        center,
        [1, 1, 1],
        {"gltf": String::from_utf8(gltf).ok()?, "instead": instead},
    ]);
    Some(meshed)
}

/// Sides of the unit cylinder `elliptic_mesh` uploads.
const ELLIPSE_SEGMENTS: usize = 32;

/// The single uploaded mesh every elliptical cylinder wears (see
/// `crate::convert::elliptic_cyclinder_mesh`): a circle of radius 1 in Y/Z,
/// 1 long along X, the part's mesh Scale stretching it to the ellipse.
///
/// It's a capsule-like barrel, not a lathed wall: the crossed outlines of
/// axes (Y, Z) and (Z, Y) are extruded along the third axis over three
/// lengths (all of it, and each half), each covering the others' caps, so
/// the surface is closed with every triangle's winding pointing outward. The
/// barrel's flat 32-gon ends sit exactly on Y = ±1 and Z = ±1, where the
/// wall's vertices land on both, so scaling a circle in Y/Z gives the same
/// anisotropic normal at every side.
/// `None` if the shape won't make a triangle.
#[cfg(test)]
fn elliptic_mesh_mesh() -> Option<TriNormals> {
    let (positions, normals, uvs, triangles) = elliptic_parts()?;
    let _ = uvs;
    Some((positions, normals, triangles))
}

/// A mesh of vertices with a normal each and triangles as vertex indices: the
/// pieces of the barrel read back in its own axes (see `gltf_mesh`).
#[cfg(test)]
type TriNormals = (Vec<[f64; 3]>, Vec<[f64; 3]>, Vec<[u32; 3]>);

/// The barrel's positions, normals, uvs and triangles, in mesh axes, before
/// `gltf` flips them into the engine's.
#[cfg(test)]
type EllipticParts = (Vec<[f64; 3]>, Vec<[f64; 3]>, Vec<[f64; 2]>, Vec<[u32; 3]>);

/// The barrel's positions, normals, uvs and triangles, in mesh axes, before
/// `gltf` flips them into the engine's.
#[cfg(test)]
fn elliptic_parts() -> Option<EllipticParts> {
    let circle: Vec<(f64, f64)> = (0..ELLIPSE_SEGMENTS)
        .map(|s| {
            let t = s as f64 / ELLIPSE_SEGMENTS as f64 * std::f64::consts::TAU;
            (t.cos(), t.sin())
        })
        .collect();
    let shape = || MultiPolygon(vec![polygon(&circle.iter().map(|&(a, b)| [a, b]).collect::<Vec<_>>())]);
    let shapes = [shape(), shape()];
    let mut positions = Vec::new();
    let mut normals = Vec::new();
    let mut triangles: Vec<[u32; 3]> = Vec::new();
    for (shape, [i, j, k]) in shapes.into_iter().zip([[1, 2, 0], [2, 1, 0]]) {
        for length in [1.0, 0.5, 0.5] {
            let prism = crate::prism::extrude(&shape, length, [i, j, k])?;
            let base = positions.len() as u32;
            positions.extend(prism.positions);
            normals.extend(prism.normals);
            for t in prism.triangles.as_chunks::<3>().0 {
                triangles.push([t[0] + base, t[1] + base, t[2] + base]);
            }
        }
    }
    let uvs = vec![[0.0; 2]; positions.len()];
    Some((positions, normals, uvs, triangles))
}

pub(crate) fn elliptic_mesh() -> Option<String> {
    let circle: Vec<(f64, f64)> = (0..ELLIPSE_SEGMENTS)
        .map(|s| {
            let t = s as f64 / ELLIPSE_SEGMENTS as f64 * std::f64::consts::TAU;
            (t.cos(), t.sin())
        })
        .collect();
    let shape = || MultiPolygon(vec![polygon(&circle.iter().map(|&(a, b)| [a, b]).collect::<Vec<_>>())]);
    // The circle across (Y, Z) and across (Z, Y).
    let shapes = [shape(), shape()];
    let mut positions = Vec::new();
    let mut normals = Vec::new();
    let mut triangles = Vec::new();
    for (shape, [i, j, k]) in shapes.into_iter().zip([[1, 2, 0], [2, 1, 0]]) {
        for length in [1.0, 0.5, 0.5] {
            let prism = crate::prism::extrude(&shape, length, [i, j, k])?;
            let base = positions.len() as u32;
            positions.extend(prism.positions);
            normals.extend(prism.normals);
            triangles.extend(prism.triangles.into_iter().map(|t| t + base));
        }
    }
    let uvs = vec![[0.0; 2]; positions.len()];
    String::from_utf8(crate::terrain::gltf(&positions, &normals, &uvs, &triangles, [0.0; 3])).ok()
}

/// `row`, a native cylinder (along X, Shape Cylinder) whose cross-section is
/// an ellipse,
/// wearing `elliptic_mesh` as its mesh: its unit circle across (Y, Z) is the
/// ellipse and its length is 1, so the mesh's Scale is the part's size.
/// A part wearing a mesh can't be Shape Cylinder (its round form would then
/// draw over the ellipse), so it's a Block, as meshed carved parts are. Its
/// Size, CFrame, colour, material, transparency and CanCollide are kept,
/// along with its Block collision: that's the part's box, the same shape the
/// native cylinder collided as (a Part's collision never comes from its
/// mesh, and it isn't turned off, so the ellipse keeps a box collider).
/// Circular cylinders stay native: Shape Cylinder has no Y != Z form.
pub(crate) fn elliptic_cylinder(row: &J) -> J {
    let Some(gltf) = elliptic_mesh() else { return row.clone() };
    let Some(size) = row[3].as_array().cloned() else { return row.clone() };
    let mut meshed = row.clone();
    meshed[1] = json!("Part");
    meshed[10] = json!("Block");
    meshed[11] = json!([
        "SpecialMesh",
        "FileMesh",
        "",
        "",
        size,
        [0, 0, 0],
        [1, 1, 1],
        {"gltf": gltf, "instead": [row.clone()]},
    ]);
    meshed
}

/// Where the ray from the origin along `dir` (unit) runs inside `shape`, up
/// to `reach`: `(from, to)` distances.
fn ray_intervals(shape: &MultiPolygon<f64>, dir: [f64; 2], reach: f64) -> Vec<(f64, f64)> {
    let mut at = vec![0.0, reach];
    for poly in &shape.0 {
        for ring in std::iter::once(poly.exterior()).chain(poly.interiors()) {
            for line in ring.lines() {
                // origin + t dir = start + u (end - start)
                let e = [line.end.x - line.start.x, line.end.y - line.start.y];
                let denom = dir[0] * e[1] - dir[1] * e[0];
                if denom.abs() < 1e-12 {
                    continue;
                }
                let s = [line.start.x, line.start.y];
                let t = (s[0] * e[1] - s[1] * e[0]) / denom;
                let u = (s[0] * dir[1] - s[1] * dir[0]) / denom;
                if (0.0..=1.0).contains(&u) && t > 0.0 && t < reach {
                    at.push(t);
                }
            }
        }
    }
    at.sort_by(f64::total_cmp);
    at.dedup_by(|a, b| (*a - *b).abs() < 1e-9);
    let mut out: Vec<(f64, f64)> = Vec::new();
    for w in at.windows(2) {
        let mid = (w[0] + w[1]) / 2.0;
        if shape.contains(&Point::new(dir[0] * mid, dir[1] * mid)) {
            match out.last_mut() {
                Some(last) if (last.1 - w[0]).abs() < 1e-9 => last.1 = w[1],
                _ => out.push((w[0], w[1])),
            }
        }
    }
    out
}

/// `row` as each of `pieces`: same look, the pieces' class, place and size.
fn piece_rows(row: &J, pieces: Vec<Piece>) -> Vec<J> {
    pieces
        .into_iter()
        .enumerate()
        .map(|(n, (class, cframe, size))| {
            let mut piece = row.clone();
            piece[1] = json!(class);
            piece[2] = json!(cframe);
            piece[3] = json!(size);
            piece[10] = json!("Block");
            piece[11] = J::Bool(false);
            if n > 0 {
                // Decals, lights and SurfaceGuis stay on one piece.
                for i in [12, 14, 16] {
                    if piece.get(i).is_some() {
                        piece[i] = json!([]);
                    }
                }
            }
            piece
        })
        .collect()
}

/// A block minus the box cut-outs in `cuts` that are turned the same way as
/// it (each of their axes along one of its) and overlap it: the block split
/// it (each of their axes along one of its) and overlap it: the block split
/// along all their faces, keeping the cells no such cut-out covers, merged
/// into as few boxes as a simple sweep finds. This takes cut-outs that stop
/// part way (a recess, a notch, a hole into one side) as well as ones that
/// go through. Returns the pieces and which cuts were used, or `None` if
/// none of `cuts` is such a cut-out.
fn carve_aligned(part: &Solid, cuts: &[Solid]) -> Option<(Vec<Piece>, Vec<usize>)> {
    let half = part.size.map(|s| s / 2.0);
    let (mut holes, mut used) = (Vec::new(), Vec::new());
    'cuts: for (n, cut) in cuts.iter().enumerate() {
        if cut.kind != Kind::Block {
            continue;
        }
        let (mut lo, mut hi) = ([0.0; 3], [0.0; 3]);
        for k in 0..3 {
            let axis = part.axis(k);
            let reach = part.size.iter().chain(&cut.size).cloned().fold(0.0, f64::max);
            let Some(m) = (0..3).find(|&m| lined_up(cut.axis(m), axis, reach)) else { continue 'cuts };
            let centre = dot(sub(cut.pos, part.pos), axis);
            lo[k] = (centre - cut.size[m] / 2.0).max(-half[k]);
            hi[k] = (centre + cut.size[m] / 2.0).min(half[k]);
            if hi[k] - lo[k] < MIN_PIECE {
                continue 'cuts;
            }
        }
        holes.push((lo, hi));
        used.push(n);
    }
    if holes.is_empty() {
        return None;
    }

    // The grid: along each axis, the block's ends and every cut's faces.
    let grid: [Vec<f64>; 3] = [0, 1, 2].map(|k| {
        let mut at: Vec<f64> = holes.iter().flat_map(|(lo, hi)| [lo[k], hi[k]]).collect();
        at.retain(|&x| x > -half[k] + MIN_PIECE && x < half[k] - MIN_PIECE);
        at.push(-half[k]);
        at.push(half[k]);
        at.sort_by(f64::total_cmp);
        at.dedup_by(|a, b| (*a - *b).abs() < MIN_PIECE);
        at
    });
    let n = grid.each_ref().map(|g| g.len().saturating_sub(1));
    if n.contains(&0) {
        return None;
    }
    // One cut face per side per axis; 256 cuts would otherwise make a
    // 512^3 grid. Refuse before allocating or iterating that grid: the
    // generic through-cut carve below still handles such cut-outs.
    const MAX_CELLS: usize = 1_000_000;
    const MAX_WORK: usize = 64_000_000;
    let cells = match n[0].checked_mul(n[1]).and_then(|v| v.checked_mul(n[2])) {
        Some(cells) if cells <= MAX_CELLS => cells,
        _ => return None,
    };
    match holes.len().checked_mul(cells) {
        Some(work) if work <= MAX_WORK => {}
        _ => return None,
    }
    let index = |i: usize, j: usize, k: usize| i + n[0] * (j + n[1] * k);
    let mut keep = vec![false; cells];
    for k in 0..n[2] {
        for j in 0..n[1] {
            for i in 0..n[0] {
                let centre = [(grid[0][i] + grid[0][i + 1]) / 2.0, (grid[1][j] + grid[1][j + 1]) / 2.0, (grid[2][k] + grid[2][k + 1]) / 2.0];
                keep[index(i, j, k)] = !holes.iter().any(|(lo, hi)| (0..3).all(|a| lo[a] < centre[a] && centre[a] < hi[a]));
            }
        }
    }

    // Greedy boxes: grow along the first axis, then the second, then the third.
    let mut taken = vec![false; keep.len()];
    let free = |taken: &[bool], i: usize, j: usize, k: usize| keep[index(i, j, k)] && !taken[index(i, j, k)];
    let mut pieces = Vec::new();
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
                let (lo, hi) = ([grid[0][i], grid[1][j], grid[2][k]], [grid[0][i1], grid[1][j1], grid[2][k1]]);
                let centre = [0, 1, 2].map(|a| (lo[a] + hi[a]) / 2.0);
                let pos = [0, 1, 2].map(|d| part.pos[d] + (0..3).map(|a| centre[a] * part.axis(a)[d]).sum::<f64>());
                let mut cf = [0.0; 12];
                cf[..3].copy_from_slice(&pos);
                cf[3..].copy_from_slice(&part.rot);
                pieces.push(("Part", cf, [0, 1, 2].map(|a| hi[a] - lo[a])));
            }
        }
    }
    Some((pieces, used))
}

/// Outlines (in the part's 2D coordinates across axis `k`) of the cut-outs
/// that go all the way through the part along `k` and overlap it.
fn through_cuts(part: &Solid, k: usize, outline: &Polygon<f64>, cuts: &[Solid], segments: usize) -> Vec<Polygon<f64>> {
    let n = part.axis(k);
    let half = part.size[k] / 2.0;
    let (i, j) = others(k);
    let (ai, aj) = (part.axis(i), part.axis(j));
    let mut out = Vec::new();
    for cut in cuts {
        let Some(m) = (0..3).find(|&m| lined_up(cut.axis(m), n, part.size[k])) else { continue };
        let Some(section) = cut.section_with(m, segments) else { continue };
        let offset = dot(sub(cut.pos, part.pos), n);
        let reach = cut.size[m] / 2.0;
        if offset - reach > -half + THROUGH_SLACK || offset + reach < half - THROUGH_SLACK {
            continue;
        }
        let (ci, cj) = others(m);
        let (bi, bj) = (cut.axis(ci), cut.axis(cj));
        let points: Vec<[f64; 2]> = section
            .iter()
            .map(|p| {
                let world = [0, 1, 2].map(|r| cut.pos[r] + p[0] * bi[r] + p[1] * bj[r] - part.pos[r]);
                [dot(world, ai), dot(world, aj)]
            })
            .collect();
        let poly = polygon(&points);
        if poly.intersects(outline) {
            out.push(poly);
        }
    }
    out
}

/// Whether every edge is parallel to the part's axes.
fn rectilinear(shape: &MultiPolygon<f64>) -> bool {
    shape.0.iter().all(|poly| {
        std::iter::once(poly.exterior()).chain(poly.interiors()).all(|ring| {
            ring.lines().all(|l| (l.start.x - l.end.x).abs() < 1e-6 || (l.start.y - l.end.y).abs() < 1e-6)
        })
    })
}

/// Split a rectilinear shape into as few axis-aligned rectangles as a simple
/// sweep finds: grid cells between all vertex coordinates, merged along rows,
/// then equal runs merged down columns. Returns `[x0, y0, x1, y1]`.
fn rectangles(shape: &MultiPolygon<f64>) -> Vec<[f64; 4]> {
    let mut xs: Vec<f64> = Vec::new();
    let mut ys: Vec<f64> = Vec::new();
    for poly in &shape.0 {
        for ring in std::iter::once(poly.exterior()).chain(poly.interiors()) {
            for c in ring.coords() {
                xs.push(c.x);
                ys.push(c.y);
            }
        }
    }
    let dedup = |v: &mut Vec<f64>| {
        v.sort_by(f64::total_cmp);
        v.dedup_by(|a, b| (*a - *b).abs() < 1e-6);
    };
    dedup(&mut xs);
    dedup(&mut ys);

    let mut done = Vec::new();
    // Open rectangles by x-run: (x0 index, x1 index) -> starting y index.
    let mut open: Vec<((usize, usize), usize)> = Vec::new();
    for row in 0..ys.len().saturating_sub(1) {
        let cy = (ys[row] + ys[row + 1]) / 2.0;
        let mut runs = Vec::new();
        let mut start = None;
        for col in 0..xs.len() - 1 {
            let inside = shape.contains(&Point::new((xs[col] + xs[col + 1]) / 2.0, cy));
            match (inside, start) {
                (true, None) => start = Some(col),
                (false, Some(s)) => {
                    runs.push((s, col));
                    start = None;
                }
                _ => {}
            }
        }
        if let Some(s) = start {
            runs.push((s, xs.len() - 1));
        }
        let mut still_open = Vec::new();
        for (run, y0) in open {
            if runs.contains(&run) {
                still_open.push((run, y0));
            } else {
                done.push([xs[run.0], ys[y0], xs[run.1], ys[row]]);
            }
        }
        for run in runs {
            if !still_open.iter().any(|(r, _)| *r == run) {
                still_open.push((run, row));
            }
        }
        open = still_open;
    }
    let last = ys.len().saturating_sub(1);
    for (run, y0) in open {
        done.push([xs[run.0], ys[y0], xs[run.1], ys[last]]);
    }
    done
}

type Piece = (&'static str, [f64; 12], [f64; 3]);

fn cframe(pos: [f64; 3], x: [f64; 3], y: [f64; 3], z: [f64; 3]) -> [f64; 12] {
    [pos[0], pos[1], pos[2], x[0], y[0], z[0], x[1], y[1], z[1], x[2], y[2], z[2]]
}

/// A block covering rectangle `r` of the part's 2D outline across axis `k`.
fn block_piece(part: &Solid, k: usize, r: [f64; 4]) -> Piece {
    let (i, j) = others(k);
    let (ai, aj) = (part.axis(i), part.axis(j));
    let (cx, cy) = ((r[0] + r[2]) / 2.0, (r[1] + r[3]) / 2.0);
    let pos = [0, 1, 2].map(|d| part.pos[d] + cx * ai[d] + cy * aj[d]);
    let mut size = part.size;
    size[i] = r[2] - r[0];
    size[j] = r[3] - r[1];
    let mut cf = [0.0; 12];
    cf[..3].copy_from_slice(&pos);
    cf[3..].copy_from_slice(&part.rot);
    ("Part", cf, size)
}

/// Two wedges filling triangle `t` (2D, across axis `k`), split at the foot of
/// the altitude onto its longest side.
fn triangle_wedges(part: &Solid, k: usize, t: [Coord<f64>; 3]) -> Vec<Piece> {
    let (i, j) = others(k);
    let (ai, aj) = (part.axis(i), part.axis(j));
    let to3 = |v: [f64; 2]| [0, 1, 2].map(|d| v[0] * ai[d] + v[1] * aj[d]);
    let len = |v: [f64; 2]| (v[0] * v[0] + v[1] * v[1]).sqrt();
    let p = |c: Coord<f64>| [c.x, c.y];
    let v2 = |a: [f64; 2], b: [f64; 2]| [b[0] - a[0], b[1] - a[1]];

    // Longest side b-c, apex a.
    let pts = [p(t[0]), p(t[1]), p(t[2])];
    let side = |n: usize| len(v2(pts[(n + 1) % 3], pts[(n + 2) % 3]));
    let apex = (0..3).max_by(|&x, &y| side(x).total_cmp(&side(y))).unwrap();
    let (a, b, c) = (pts[apex], pts[(apex + 1) % 3], pts[(apex + 2) % 3]);
    let bc = v2(b, c);
    let s = ((a[0] - b[0]) * bc[0] + (a[1] - b[1]) * bc[1]) / (bc[0] * bc[0] + bc[1] * bc[1]);
    let foot = [b[0] + s * bc[0], b[1] + s * bc[1]];

    let mut out = Vec::new();
    for end in [b, c] {
        // Right angle at the foot: one leg up to the apex, one along the side.
        let (up, along) = (v2(foot, a), v2(foot, end));
        let (hu, ha) = (len(up), len(along));
        if hu < MIN_PIECE || ha < MIN_PIECE {
            continue;
        }
        let y = to3([up[0] / hu, up[1] / hu]);
        let z = to3([-along[0] / ha, -along[1] / ha]);
        let x = cross(y, z);
        let centre = [foot[0] + up[0] / 2.0 + along[0] / 2.0, foot[1] + up[1] / 2.0 + along[1] / 2.0];
        let offset = to3(centre);
        let pos = [0, 1, 2].map(|d| part.pos[d] + offset[d]);
        out.push(("WedgePart", cframe(pos, x, y, z), [part.size[k], hu, ha]));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDENTITY: [f64; 9] = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];

    fn nums(row: &J, i: usize) -> Vec<f64> {
        row[i].as_array().unwrap().iter().map(|x| x.as_f64().unwrap()).collect()
    }

    fn row(class: &str, pos: [f64; 3], rot: [f64; 9], size: [f64; 3]) -> J {
        let mut cf = pos.to_vec();
        cf.extend(rot);
        json!(["Top", class, cf, size, [1, 0, 0], "Wood", 0, 0, true, true, "Block", false, [["Decal"]],
               ["Smooth", "Smooth", "Smooth", "Smooth", "Smooth", "Smooth"], [], 0, []])
    }

    fn cut(pos: [f64; 3], rot: [f64; 9], size: [f64; 3]) -> Solid {
        let mut cf = pos.to_vec();
        cf.extend(rot);
        Solid::new(&cf, size, "Part", "Block", &J::Bool(false))
    }

    /// Area covered by pieces across the Y axis (flat on the ground).
    fn area(pieces: &[J]) -> f64 {
        pieces
            .iter()
            .map(|p| {
                let s: Vec<f64> = p[3].as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect();
                let full = s[1] * s[2];
                if p[1] == "WedgePart" { full / 2.0 } else { s[0] * s[2] }
            })
            .sum()
    }

    #[test]
    fn wall_with_a_doorway_becomes_blocks() {
        // 10 wide (X), 8 tall (Y), 1 thick (Z); a 2x4 doorway at the bottom.
        let wall = row("Part", [0.0, 4.0, 0.0], IDENTITY, [10.0, 8.0, 1.0]);
        let door = cut([0.0, 2.0, 0.0], IDENTITY, [2.0, 4.0, 1.0]);
        let pieces = carve(&wall, &[door]);
        assert!(pieces.iter().all(|p| p[1] == "Part"), "{pieces:?}");
        let covered: f64 = pieces
            .iter()
            .map(|p| {
                let s: Vec<f64> = p[3].as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect();
                s[0] * s[1]
            })
            .sum();
        assert!((covered - (80.0 - 8.0)).abs() < 1e-6, "{covered}");
        // Only the first piece keeps the decal.
        assert_eq!(pieces.iter().filter(|p| p[12] != json!([])).count(), 1);
    }

    #[test]
    fn table_corners_cut_at_45_degrees() {
        // 8x8 table top, 0.2 thick; four squares rotated 45 degrees about Y
        // centred on the corners take a triangle off each.
        let top = row("Part", [0.0, 0.0, 0.0], IDENTITY, [8.0, 0.2, 8.0]);
        let (c, s) = (std::f64::consts::FRAC_1_SQRT_2, std::f64::consts::FRAC_1_SQRT_2);
        let turned = [c, 0.0, s, 0.0, 1.0, 0.0, -s, 0.0, c];
        let side = 2.0 * std::f64::consts::SQRT_2; // diagonal 4: cuts 2 studs off each edge
        let cuts: Vec<Solid> = [[4.0, 4.0], [4.0, -4.0], [-4.0, 4.0], [-4.0, -4.0]]
            .iter()
            .map(|p| cut([p[0], 0.0, p[1]], turned, [side, 0.2, side]))
            .collect();
        let pieces = carve(&top, &cuts);
        assert!(pieces.iter().any(|p| p[1] == "WedgePart"));
        // 64 minus four corner triangles of 2 each.
        assert!((area(&pieces) - (64.0 - 8.0)).abs() < 1e-6, "{}", area(&pieces));
        // Every wedge stays within the table's thickness and outline.
        for p in &pieces {
            let pos: Vec<f64> = p[2].as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect();
            assert!(pos[1].abs() < 1e-9 && pos[0].abs() <= 4.0 && pos[2].abs() <= 4.0);
        }
    }

    /// Whether a piece (block or Roblox wedge) contains a world point.
    fn covers(piece: &J, point: [f64; 3]) -> bool {
        let cf: Vec<f64> = piece[2].as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect();
        let s: Vec<f64> = piece[3].as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect();
        let d = [point[0] - cf[0], point[1] - cf[1], point[2] - cf[2]];
        // Into local coordinates (the rotation's columns are the local axes).
        let l = [0, 1, 2].map(|k| d[0] * cf[3 + k] + d[1] * cf[6 + k] + d[2] * cf[9 + k]);
        let (hx, hy, hz) = (s[0] / 2.0 + 1e-9, s[1] / 2.0 + 1e-9, s[2] / 2.0 + 1e-9);
        if l[0].abs() > hx || l[1].abs() > hy || l[2].abs() > hz {
            return false;
        }
        // A wedge is solid below its slope: bottom-front edge up to top-back.
        piece[1] != "WedgePart" || (l[1] + hy) / (2.0 * hy) <= (l[2] + hz) / (2.0 * hz) + 1e-9
    }

    #[test]
    fn table_pieces_tile_the_outline_exactly() {
        let top = row("Part", [0.0, 0.0, 0.0], IDENTITY, [8.0, 0.2, 8.0]);
        let (c, s) = (std::f64::consts::FRAC_1_SQRT_2, std::f64::consts::FRAC_1_SQRT_2);
        let turned = [c, 0.0, s, 0.0, 1.0, 0.0, -s, 0.0, c];
        let side = 2.0 * std::f64::consts::SQRT_2;
        let cuts: Vec<Solid> = [[4.0, 4.0], [4.0, -4.0], [-4.0, 4.0], [-4.0, -4.0]]
            .iter()
            .map(|p| cut([p[0], 0.0, p[1]], turned, [side, 0.2, side]))
            .collect();
        let pieces = carve(&top, &cuts);
        // Points off the grid lines and cut edges, across the whole top.
        for xi in 0..40 {
            for zi in 0..40 {
                let (x, z) = (-3.93 + xi as f64 * 0.2, -3.97 + zi as f64 * 0.2);
                let inside = x.abs() + z.abs() < 6.0;
                let hits = pieces.iter().filter(|p| covers(p, [x, 0.0, z])).count();
                assert_eq!(hits, inside as usize, "({x}, {z}) covered {hits} times");
            }
        }
    }

    /// Pieces covering the point `(x, y, z)`.
    fn hits(pieces: &[J], p: [f64; 3]) -> usize {
        pieces.iter().filter(|q| covers(q, p)).count()
    }

    #[test]
    fn tunnels_from_cylinders_are_rings_of_boxes() {
        // A cylinder along X (radius 10, 40 long) minus a coaxial one of
        // radius 8: a pipe; minus also a box taking its lower half: a half-pipe
        // tunnel roof.
        let mut pipe = row("Part", [0.0, 0.0, 0.0], IDENTITY, [40.0, 20.0, 20.0]);
        pipe[10] = json!("Cylinder");
        let mut bore_cf = vec![0.0; 3];
        bore_cf.extend(IDENTITY);
        let bore = Solid::new(&bore_cf, [50.0, 16.0, 16.0], "Part", "Cylinder", &J::Bool(false));
        let lower = cut([0.0, -6.0, 0.0], IDENTITY, [50.0, 12.0, 30.0]);
        for (cuts, half) in [(vec![bore.clone()], false), (vec![bore, lower], true)] {
            let pieces = carve(&pipe, &cuts);
            assert_eq!(pieces.len(), if half { 8 } else { 16 }, "{pieces:?}");
            assert!(pieces.iter().all(|p| p[1] == "Part" && p[10] == "Block"));
            for step in 0..72 {
                let angle = (step as f64 + 0.5) * 5f64.to_radians();
                let at = |r: f64| [7.0, r * angle.cos(), r * angle.sin()];
                // Right at the half-pipe's cut edge, boxes meet the plane
                // only approximately.
                let edge = half && (angle.cos() * 9.0).abs() < 1.0;
                let upper = angle.cos() > 0.0; // y is the ring's first axis
                // The shell is solid (the removed half isn't); the bore, the
                // outside and the removed half are empty.
                if !edge {
                    assert_eq!(hits(&pieces, at(9.0)) > 0, !half || upper, "shell at {angle}");
                }
                assert_eq!(hits(&pieces, at(7.5)), 0, "bore at {angle}");
                assert_eq!(hits(&pieces, at(10.5)), 0, "outside at {angle}");
                if half && angle.cos() * 9.0 < -0.8 {
                    assert_eq!(hits(&pieces, at(9.0)), 0, "removed half at {angle}");
                }
            }
        }
    }

    #[test]
    fn narrow_carved_cylinders_become_meshes() {
        // A pipe 2 across (radius 1, bore 0.8), 3 long: one part with the
        // carved shape as a mesh to upload, the rings kept to fall back on.
        let mut pipe = row("Part", [5.0, 1.0, 0.0], IDENTITY, [3.0, 2.0, 2.0]);
        pipe[10] = json!("Cylinder");
        let mut bore_cf = vec![5.0, 1.0, 0.0];
        bore_cf.extend(IDENTITY);
        let bore = Solid::new(&bore_cf, [4.0, 1.6, 1.6], "Part", "Cylinder", &J::Bool(false));
        let rows = carve(&pipe, std::slice::from_ref(&bore));
        assert_eq!(rows.len(), 1);
        let mesh = &rows[0][11];
        assert_eq!(mesh[1], "FileMesh");
        assert_eq!(rows[0][10], "Cylinder", "keeps its own collision");
        // Centred on the part: the pipe's middle is its bounding box's.
        assert!(mesh[5].as_array().unwrap().iter().all(|x| x.as_f64().unwrap().abs() < 1e-3));
        let gltf: J = serde_json::from_str(mesh[7]["gltf"].as_str().unwrap()).unwrap();
        // 48 sides around, outside and in: walls plus two caps.
        let triangles = gltf["accessors"][3]["count"].as_u64().unwrap() / 3;
        assert!(triangles >= 48 * 4 + 48 * 2 * 2, "{triangles}");
        assert_eq!(mesh[7]["instead"].as_array().unwrap().len(), 16);
        // Not solid: meshed however wide; solid and wide: rings.
        let mut wide = row("Part", [0.0, 0.0, 0.0], IDENTITY, [3.0, 20.0, 20.0]);
        wide[10] = json!("Cylinder");
        let mut centre_cf = vec![0.0; 3];
        centre_cf.extend(IDENTITY);
        let bore = Solid::new(&centre_cf, [4.0, 16.0, 16.0], "Part", "Cylinder", &J::Bool(false));
        assert_eq!(carve(&wide, std::slice::from_ref(&bore)).len(), 16);
        wide[8] = json!(false);
        assert_eq!(carve(&wide, &[bore]).len(), 1);
    }

    /// A glTF made by `terrain::gltf`, read back: positions and normals in
    /// its own axes (glTF's Y-up flip undone, so the part's: X along the
    /// cylinder), and its triangles as vertex indices.
    fn gltf_mesh(gltf: &str) -> TriNormals {
        const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let g: J = serde_json::from_str(gltf).unwrap();
        let b64 = g["buffers"][0]["uri"].as_str().unwrap().split_once(',').unwrap().1;
        let mut raw = Vec::new();
        for chunk in b64.as_bytes().chunks(4) {
            let mut n = 0u32;
            for &c in chunk {
                n = (n << 6) | TABLE.iter().position(|&t| t == c).unwrap_or(0) as u32;
            }
            raw.extend(&n.to_be_bytes()[1..]);
        }
        let view = |i: usize| -> &[u8] {
            let at = g["bufferViews"][i]["byteOffset"].as_u64().unwrap() as usize;
            let len = g["bufferViews"][i]["byteLength"].as_u64().unwrap() as usize;
            &raw[at..at + len]
        };
        let vec3 = |i: usize| -> Vec<[f64; 3]> {
            let flip = |v: [f64; 3]| [v[0], v[1], -v[2]];
            view(i)
                .as_chunks::<12>()
                .0
                .iter()
                .map(|b| {
                    let f = |n: usize| f64::from(f32::from_le_bytes([b[n], b[n + 1], b[n + 2], b[n + 3]]));
                    flip([f(0), f(4), f(8)])
                })
                .collect()
        };
        let triangles = view(3)
            .as_chunks::<12>()
            .0
            .iter()
            .map(|b| {
                let u = |n: usize| u32::from_le_bytes([b[n], b[n + 1], b[n + 2], b[n + 3]]);
                [u(0), u(4), u(8)]
            })
            .collect();
        (vec3(0), vec3(1), triangles)
    }

    /// A native cylinder row along X of `size`, an ellipse across Y and Z.
    fn cylinder(size: [f64; 3]) -> J {
        let mut part = row("Part", [1.0, 2.0, 3.0], IDENTITY, size);
        part[10] = json!("Cylinder");
        part
    }

    #[test]
    fn the_elliptic_mesh_is_a_closed_unit_barrel_facing_out() {
        // Positions and normals as written, before `gltf`'s engine-axis flip.
        let (positions, normals, triangles) = elliptic_mesh_mesh().expect("a barrel");
        assert_eq!(positions.len(), normals.len());
        // Six prism pieces: two orientations of the circle, each as a full
        // length, a far half and a near half. A 32-sided prism has 32 wall
        // quads (64 triangles) plus two 30-triangle caps.
        assert_eq!(triangles.len(), 6 * (ELLIPSE_SEGMENTS * 2 + 2 * (ELLIPSE_SEGMENTS - 2)));
        for scale in [[1.0, 1.0, 1.0], [2.0, 8.0, 3.0], [2.0, 3.0, 8.0]] {
            for p in &positions {
                for d in 0..3 {
                    assert!((p[d] * scale[d]).abs() <= scale[d] + 1e-6, "{p:?} under {scale:?}");
                }
            }
        }
        // Every triangle faces out of the surface, at every scale: its winding
        // agrees with its vertex normals (a positive scale cannot flip that).
        for scale in [[1.0, 1.0, 1.0], [2.0, 8.0, 3.0], [2.0, 3.0, 8.0]] {
            for (n, t) in triangles.iter().enumerate() {
                let [a, b, c] = t.map(|i| positions[i as usize]);
                let normal: Vec<f64> = (0..3)
                    .map(|d| normals[t[0] as usize][d] + normals[t[1] as usize][d] + normals[t[2] as usize][d])
                    .collect();
                let e1: Vec<f64> = (0..3).map(|d| b[d] - a[d]).collect();
                let e2: Vec<f64> = (0..3).map(|d| c[d] - a[d]).collect();
                let face = [
                    e1[1] * e2[2] - e1[2] * e2[1],
                    e1[2] * e2[0] - e1[0] * e2[2],
                    e1[0] * e2[1] - e1[1] * e2[0],
                ];
                let len = (face[0] * face[0] + face[1] * face[1] + face[2] * face[2]).sqrt();
                assert!(len > 1e-9, "triangle {n} is flat");
                let dot: f64 = (0..3).map(|d| face[d] * scale[d] * normal[d] * scale[d]).sum();
                assert!(dot > 0.0, "triangle {n} faces in under {scale:?}");
            }
        }
    }

    #[test]
    fn elliptical_cylinders_keep_their_ellipse_one_upload_shared() {
        // A native cylinder 40 long, 20 by 6: Roblox draws its Shape Cylinder
        // as a circle of radius 3, losing 7 of radius. As a meshed block its
        // Scale is its Size, its Block box collision kept, and everything
        // else unchanged.
        let mut olive = cylinder([40.0, 20.0, 6.0]);
        olive[5] = json!("Grass");
        olive[6] = json!(0.25);
        olive[7] = json!(0.1);
        olive[13] = json!(["Weld", "Weld", "Weld", "Weld", "Weld", "Weld"]);
        let meshed = elliptic_cylinder(&olive);
        println!("MESHED kind={} size={}", meshed[10], meshed[3]);
        assert_eq!(meshed[10], "Block");
        assert_eq!(meshed[3], olive[3], "Size unchanged");
        assert_eq!(meshed[2], olive[2], "CFrame unchanged");
        for i in [0, 1, 4, 5, 6, 7, 8, 9, 12, 13, 14, 15, 16] {
            assert_eq!(meshed[i], olive[i], "field {i}");
        }
        let mesh = meshed[11].as_array().unwrap();
        assert_eq!((&mesh[0], &mesh[1]), (&json!("SpecialMesh"), &json!("FileMesh")));
        // FileMesh scale is applied in mesh axes and the uploader keeps that
        // orientation, so the part's own ExtentsSize is the scale.
        assert_eq!(mesh[4], json!([40.0, 20.0, 6.0]));
        assert_eq!(mesh[5], json!([0, 0, 0]));
        assert_eq!(mesh[6], json!([1, 1, 1]));
        // Uploads look the same to the eye: colour and look come from the
        // part, the mesh's own vertex colour is neutral, its texture none.
        assert_eq!((&mesh[2], &mesh[3]), (&json!(""), &json!("")));
        // One upload for every ellipse: same glTF whatever the size.
        let other = elliptic_cylinder(&cylinder([3.0, 7.0, 70.0]));
        assert_eq!(other[11][7]["gltf"], mesh[7]["gltf"]);
        // If it can't be uploaded, the plain native cylinder loads as before.
        assert_eq!(mesh[7]["instead"], json!([olive]));
        // Its cross-section is the very ellipse the source drew: the scaled
        // mesh reaches 20 by 6, not 6 by 6.
        let (positions, _, _) = gltf_mesh(mesh[7]["gltf"].as_str().unwrap());
        let scale = [40.0, 20.0, 6.0];
        let reach = |d: usize| positions.iter().map(|p| (p[d] * scale[d]).abs()).fold(0.0, f64::max);
        // The glTF written for Roblox has a 180 degree Y flip applied, so the
        // half-lengths measured back are [X, Y, Z] as authored.
        // The decoded glTF keeps the mesh's own axes: the 40-stud barrel runs
        // along X, the ellipse's 20 by 6 across Y and Z.
        // The decoded glTF keeps the mesh axes: the barrel runs along its Z
        // (mesh Z), so the part's 40-stud length reads as 20 there, and the
        // ellipse's 20 by 6 reads 10 by 3 across mesh X and Y.
        assert!(
            (reach(0) - 20.0).abs() < 1e-6 && (reach(1) - 20.0).abs() < 1e-6 && (reach(2) - 6.0).abs() < 1e-6,
            "reach {:?}",
            (reach(0), reach(1), reach(2))
        );
    }

    #[test]
    fn cut_elliptical_cylinders_keep_their_choice() {
        // A 20 by 10 ellipse along X (not solid), bored 4 across: the carved
        // shape as a mesh, as a circular pipe gets, and not a flattened ring.
        let mut pipe = cylinder([6.0, 20.0, 10.0]);
        pipe[8] = json!(false);
        let mut cf = vec![1.0, 2.0, 3.0];
        cf.extend(IDENTITY);
        let bore = Solid::new(&cf, [8.0, 4.0, 4.0], "Part", "Cylinder", &J::Bool(false));
        let rows = carve(&pipe, std::slice::from_ref(&bore));
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0][11][7]["instead"].as_array().unwrap().len(), 16, "rings stand in");
        // Solid, 20 across: the rings a tunnel gets, at the cut-out's radius
        // rather than a flattened circle.
        let mut solid = cylinder([6.0, 20.0, 10.0]);
        solid[10] = json!("Cylinder");
        // A solid ellipse cannot be sliced into native circular rings without
        // flattening it, so it comes out as the carved shape on one meshed part
        // (with the ellipse itself as the fallback), never as a filled block.
        let rows = carve(&solid, std::slice::from_ref(&bore));
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0][11][1], "FileMesh");
        // Solid but narrow (4 across): the carved shape as a mesh, one row.
        let narrow = cylinder([3.0, 20.0, 10.0]);
        let mut centre = vec![1.0, 2.0, 3.0];
        centre.extend(IDENTITY);
        let bore = Solid::new(&centre, [5.0, 16.0, 8.0], "Part", "Cylinder", &J::Bool(false));
        let rows = carve(&narrow, std::slice::from_ref(&bore));
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0][11][1], "FileMesh");
        // A round cylinder is untouched by any of this: native rings.
        let mut round = cylinder([6.0, 20.0, 20.0]);
        round[10] = json!("Cylinder");
        let mut centre = vec![1.0, 2.0, 3.0];
        centre.extend(IDENTITY);
        let bore = Solid::new(&centre, [8.0, 16.0, 16.0], "Part", "Cylinder", &J::Bool(false));
        let rows = carve(&round, std::slice::from_ref(&bore));
        assert_eq!(rows.len(), 16, "{rows:?}");
        // Rings are plain parts; a round source may keep its native Shape on
        // the rings only where that still describes the same solid.
        // The ring boxes stand in for the bore: sixteen plain parts, and the
        // round source keeps its native Shape where a ring is still circular.
        assert!(rows.iter().all(|r| r[10] == "Part" || r[10] == "Block"), "round keeps native rings");
    }

    #[test]
    fn round_across_tells_the_shapes_apart() {
        let native = |size| Solid::new(&[0.0; 12], size, "Part", "Cylinder", &J::Bool(false));
        assert!(native([5.0, 4.0, 4.0]).round_across(0));
        // Studio's own float noise is round; an ellipse isn't.
        assert!(native([5.0, 4.0, 4.001]).round_across(0));
        assert!(!native([5.0, 4.0, 4.008]).round_across(0));
        // Across Y the section is X by Z, which Shape Cylinder draws as
        // radius min(X, Z): a native Y cylinder isn't real.
        assert!(!native([8.0, 5.0, 4.0]).round_across(1));
        let mesh = json!(["CylinderMesh", "Head", "", "", [1, 1, 1], [0, 0, 0], [1, 1, 1]]);
        let block = |size| Solid::new(&[0.0; 12], size, "Part", "Block", &mesh);
        // A CylinderMesh block is stretched to its part only along its own
        // axis; an ellipse across Y is still not a circle.
        assert!(!block([8.0, 5.0, 4.0]).round_across(1));
    }

    #[test]
    fn mesh_axis_decides_at_the_emitted_round_resolution() {
        // A round part turned away from the world axes, with a shallow bore
        // that only clips its rim. At the 16-gon's edge midpoint (11.25 deg)
        // the part's outline reaches 10*cos(pi/16) = 9.808; the 48-gon the
        // mesh is built from reaches 10*cos(pi/48) = 9.979 there. A bore of
        // radius 0.8 centred 10.7 out reaches in to 9.902: inside the mesh's
        // outline, outside `section()`'s. The axis decision must use the same
        // resolution as the mesh it emits, or this cut is silently dropped.
        let rot = turned(0.43, 0.71);
        let mut part = row("Part", [3.0, -2.0, 5.0], rot, [20.0, 20.0, 20.0]);
        part[10] = json!("Cylinder");
        let solid = row_solid(&part).unwrap();
        let angle = std::f64::consts::PI / 16.0;
        let local = [0.0, 10.7 * angle.cos(), 10.7 * angle.sin()];
        let pos = [0, 1, 2].map(|d| solid.pos[d] + (0..3).map(|k| local[k] * solid.axis(k)[d]).sum::<f64>());
        let mut cf = pos.to_vec();
        cf.extend(rot);
        // Long enough along the part's axis to count as going through.
        let bore = Solid::new(&cf, [30.0, 1.6, 1.6], "Part", "Cylinder", &J::Bool(false));
        let cuts = std::slice::from_ref(&bore);

        // The old decision: 16-sided part outline against 48-sided cut.
        let coarse = polygon(&solid.section(0).unwrap());
        assert!(through_cuts(&solid, 0, &coarse, cuts, MESH_SEGMENTS).is_empty());
        // The emitted mesh's resolution sees the bore.
        let fine = polygon(&solid.section_with(0, MESH_SEGMENTS).unwrap());
        assert_eq!(through_cuts(&solid, 0, &fine, cuts, MESH_SEGMENTS).len(), 1);

        // Axis, walkability probe and mesh all agree on that one cut.
        assert_eq!(mesh_axis(&solid, cuts), Some(0));
        assert!(!mesh_walkable(&solid, 0, cuts));
        let meshed = carved_mesh(&part, &solid, 0, cuts, &[part.clone()]).unwrap();
        let gltf: J = serde_json::from_str(meshed[11][7]["gltf"].as_str().unwrap()).unwrap();
        let triangles = gltf["accessors"][3]["count"].as_u64().unwrap() / 3;
        assert!(triangles >= MESH_SEGMENTS as u64 * 4, "{triangles}");
    }

    #[test]
    fn arches_through_blocks_are_cut() {
        // A wall 4 thick (X), 12 tall, 20 wide, with a round tunnel of radius
        // 6 through it, centred on its bottom edge.
        let wall = row("Part", [0.0, 6.0, 0.0], IDENTITY, [4.0, 12.0, 20.0]);
        let mut cf = vec![0.0, 0.0, 0.0];
        cf.extend(IDENTITY);
        let tunnel = Solid::new(&cf, [10.0, 12.0, 12.0], "Part", "Cylinder", &J::Bool(false));
        let pieces = carve(&wall, &[tunnel]);
        assert!(pieces.len() > 1 && pieces.len() <= MAX_PIECES, "{} pieces", pieces.len());
        for zi in 0..40 {
            for yi in 0..24 {
                let (z, y) = (-9.87 + zi as f64 * 0.5, 0.13 + yi as f64 * 0.5);
                let r = (y * y + z * z).sqrt();
                if (r - 6.0).abs() < 0.3 {
                    continue; // the arch's edge is a 16-sided polygon
                }
                assert_eq!(hits(&pieces, [0.0, y, z]) > 0, r > 6.0, "({y}, {z})");
            }
        }
    }

    #[test]
    fn pockets_and_notches_are_cut_exactly() {
        // A pocket half as deep as the slab, a notch out of one edge, and a
        // cut-out turned 90 degrees (still lined up with the slab).
        let slab = row("Part", [0.0, 0.0, 0.0], IDENTITY, [4.0, 1.0, 4.0]);
        let turned = [0.0, 0.0, 1.0, 0.0, 1.0, 0.0, -1.0, 0.0, 0.0];
        let cuts = [
            cut([0.0, 0.25, 0.0], IDENTITY, [1.0, 0.5, 1.0]),
            cut([2.0, 0.0, 1.5], IDENTITY, [1.0, 3.0, 1.0]),
            cut([-1.5, 0.25, -1.5], turned, [0.5, 0.5, 2.0]),
        ];
        let pieces = carve(&slab, &cuts);
        assert!(pieces.len() > 1 && pieces.iter().all(|p| p[1] == "Part"), "{pieces:?}");
        let volume: f64 = pieces.iter().map(|p| nums(p, 3).iter().product::<f64>()).sum();
        // The turned cut-out reaches past the slab's edge: 1.5 of its 2 studs are in it.
        assert!((volume - (16.0 - 0.5 - 0.5 - 1.5 * 0.5 * 0.5)).abs() < 1e-9, "{volume}");
        // Every point is covered once outside the cut-outs, never inside.
        for xi in 0..20 {
            for yi in 0..5 {
                for zi in 0..20 {
                    // Off the cut-outs' faces, where boxes meet.
                    let p = [-1.93 + xi as f64 * 0.2, -0.43 + yi as f64 * 0.2, -1.97 + zi as f64 * 0.2];
                    let hollow = (p[0].abs() < 0.5 && p[1] > 0.0 && p[2].abs() < 0.5)
                        || (p[0] > 1.5 && (p[2] - 1.5).abs() < 0.5)
                        || ((p[0] + 1.5).abs() < 1.0 && p[1] > 0.0 && (p[2] + 1.5).abs() < 0.25);
                    let hits = pieces.iter().filter(|q| covers(q, p)).count();
                    assert_eq!(hits, usize::from(!hollow), "{p:?}");
                }
            }
        }
        // Only the first piece keeps the decal.
        assert_eq!(pieces.iter().filter(|p| p[12] != json!([])).count(), 1);
        // Nowhere near: untouched.
        let far = cut([20.0, 0.0, 0.0], IDENTITY, [1.0, 1.0, 1.0]);
        assert_eq!(carve(&slab, &[far]), vec![slab]);
    }

    #[test]
    fn a_tunnel_through_a_wall_is_carved_though_it_takes_many_pieces() {
        // A 40 x 30 wall, 4 thick, and a round tunnel 20 across through it
        // (a cylinder turned so its axis runs along Z).
        let wall = row("Part", [0.0, 0.0, 0.0], IDENTITY, [40.0, 30.0, 4.0]);
        let mut cf = vec![0.0, -2.0, 0.0];
        cf.extend([0.0, 0.0, -1.0, 0.0, 1.0, 0.0, 1.0, 0.0, 0.0]);
        let tunnel = Solid::new(&cf, [10.0, 20.0, 20.0], "Part", "Cylinder", &J::Bool(false));
        let pieces = carve(&wall, &[tunnel]);
        assert!(pieces.len() > MAX_PIECES && pieces.len() <= MAX_PIECES_WALKABLE, "{}", pieces.len());
        // What's left is the wall less the (16-sided) circle.
        let volume: f64 = pieces
            .iter()
            .map(|p| {
                let s = nums(p, 3);
                s[0] * s[1] * s[2] / if p[1] == "WedgePart" { 2.0 } else { 1.0 }
            })
            .sum();
        let circle = 0.5 * 16.0 * 100.0 * (std::f64::consts::TAU / 16.0).sin();
        assert!((volume - (1200.0 - circle) * 4.0).abs() < 1.0, "{volume}");
    }

    #[test]
    fn round_hole_is_over_the_cap_and_full_cut_removes() {
        let plate = row("Part", [0.0, 0.0, 0.0], IDENTITY, [4.0, 0.2, 4.0]);
        // A CylinderMesh block stands along Y, i.e. straight through the plate.
        let mut cf = vec![0.0, 0.0, 0.0];
        cf.extend(IDENTITY);
        let mesh = json!(["CylinderMesh", "Head", "", "", [1, 1, 1], [0, 0, 0], [1, 1, 1]]);
        let hole = Solid::new(&cf, [2.0, 1.0, 2.0], "Part", "Block", &mesh);
        // A round hole needs more than MAX_PIECES triangles, so the plate stays whole.
        let pieces = carve(&plate, &[hole]);
        assert_eq!(pieces, vec![plate.clone()]);

        let everything = cut([0.0, 0.0, 0.0], IDENTITY, [5.0, 1.0, 5.0]);
        assert!(carve(&plate, &[everything]).is_empty());
    }

    #[test]
    fn cut_outs_left_filled_are_measured() {
        // A doorway carved exactly: nothing left in it.
        let wall = row("Part", [0.0, 4.0, 0.0], IDENTITY, [10.0, 8.0, 1.0]);
        let door = cut([0.0, 2.0, 0.0], IDENTITY, [2.0, 4.0, 1.0]);
        assert_eq!(left_filled(&wall, &carve(&wall, std::slice::from_ref(&door)), &[door]), 0.0);

        // A round hole through a plate that stays whole: about its 2.2
        // cubic studs (a circle 2 across, 0.7 thick) left filled.
        let plate = row("Part", [0.0, 0.0, 0.0], IDENTITY, [4.0, 0.7, 4.0]);
        let mut cf = vec![0.0, 0.0, 0.0];
        cf.extend(IDENTITY);
        let mesh = json!(["CylinderMesh", "Head", "", "", [1, 1, 1], [0, 0, 0], [1, 1, 1]]);
        let hole = Solid::new(&cf, [2.0, 1.0, 2.0], "Part", "Block", &mesh);
        let pieces = carve(&plate, std::slice::from_ref(&hole));
        assert_eq!(pieces, vec![plate.clone()]);
        let filled = left_filled(&plate, &pieces, &[hole]);
        assert!((1.5..3.0).contains(&filled), "{filled}");

        // A box turned 45 degrees that stops half way into a block: left
        // filled (only cut-outs going through are carved at an angle).
        let s = std::f64::consts::FRAC_1_SQRT_2;
        let turned = [s, 0.0, s, 0.0, 1.0, 0.0, -s, 0.0, s];
        let block = row("Part", [0.0, 0.0, 0.0], IDENTITY, [4.0, 4.0, 4.0]);
        let notch = cut([0.0, 2.0, 0.0], turned, [2.0, 2.0, 2.0]);
        let pieces = carve(&block, std::slice::from_ref(&notch));
        assert!(left_filled(&block, &pieces, &[notch]) > 1.0);

        // A ball isn't carved; one cut far away doesn't count.
        let mut ball = row("Part", [0.0, 0.0, 0.0], IDENTITY, [2.0, 2.0, 2.0]);
        ball[10] = json!("Ball");
        let off = cut([0.9, 0.9, 0.9], IDENTITY, [0.4, 0.4, 0.4]);
        assert_eq!(left_filled(&ball, std::slice::from_ref(&ball), &[off]), 0.0);
        let through = cut([0.0, 0.0, 0.0], IDENTITY, [0.5, 3.0, 0.5]);
        assert!(left_filled(&ball, std::slice::from_ref(&ball), &[through]) > 0.3);
        let far = cut([20.0, 0.0, 0.0], IDENTITY, [1.0, 1.0, 1.0]);
        assert_eq!(left_filled(&wall, std::slice::from_ref(&wall), &[far]), 0.0);
    }

    /// Rotation (row-major) by `a` radians about Y, then `b` about X.
    fn turned(a: f64, b: f64) -> [f64; 9] {
        let (sa, ca, sb, cb) = (a.sin(), a.cos(), b.sin(), b.cos());
        let y = [ca, 0.0, sa, 0.0, 1.0, 0.0, -sa, 0.0, ca];
        let x = [1.0, 0.0, 0.0, 0.0, cb, -sb, 0.0, sb, cb];
        let mut r = [0.0; 9];
        for i in 0..3 {
            for j in 0..3 {
                r[i * 3 + j] = (0..3).map(|k| y[i * 3 + k] * x[k * 3 + j]).sum();
            }
        }
        r
    }

    #[test]
    fn carving_never_cuts_away_more_than_its_cut_outs() {
        // Random blocks and wedges, turned or not, with random cut-outs
        // (lined up or turned, through or not, blocks, wedges, cylinders):
        // every point of the part outside all cut-outs (a little away from
        // their faces) stays in some piece, and no piece reaches outside
        // the part.
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut rand = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as f64 / (1u64 << 53) as f64
        };
        let mut checked = 0;
        for case in 0..3000 {
            let rot = if case % 3 == 0 { IDENTITY } else { turned(rand() * 6.3, rand() * 6.3) };
            let size = [1.0 + rand() * 9.0, 0.2 + rand() * 6.0, 1.0 + rand() * 9.0];
            let class = if case % 4 == 3 { "WedgePart" } else { "Part" };
            let part = row(class, [0.0; 3], rot, size);
            let part_solid = row_solid(&part).unwrap();
            let cuts: Vec<Solid> = (0..1 + case % 3)
                .map(|_| {
                    let pos = [0, 1, 2].map(|d| (rand() - 0.5) * size[d]);
                    let r = if rand() < 0.5 { rot } else { turned(rand() * 6.3, rand() * 6.3) };
                    let cs = [0.3 + rand() * 6.0, 0.3 + rand() * 8.0, 0.3 + rand() * 6.0];
                    let mut cf = pos.to_vec();
                    cf.extend(r);
                    match (rand() * 3.0) as u32 {
                        0 => Solid::new(&cf, cs, "WedgePart", "Block", &J::Bool(false)),
                        1 => Solid::new(&cf, cs, "Part", "Cylinder", &J::Bool(false)),
                        _ => Solid::new(&cf, cs, "Part", "Block", &J::Bool(false)),
                    }
                })
                .collect();
            let pieces = carve(&part, &cuts);
            let solids: Vec<Solid> = pieces.iter().filter_map(row_solid).collect();
            // Pieces inside the part: their corners within it (a hair out).
            for (piece, s) in pieces.iter().zip(&solids) {
                for c in 0..8 {
                    // (A wedge's top front edge is the empty corner of its box.)
                    if s.kind == Kind::Wedge && c & 2 != 0 && c & 4 == 0 {
                        continue;
                    }
                    let l = [0, 1, 2].map(|d| if c >> d & 1 == 1 { 0.5 } else { -0.5 } * s.size[d] * 0.999);
                    let p = [0, 1, 2].map(|d| s.pos[d] + (0..3).map(|k| l[k] * s.axis(k)[d]).sum::<f64>());
                    let local = [0, 1, 2].map(|k| dot(sub(p, part_solid.pos), part_solid.axis(k)).abs() - size[k] / 2.0);
                    assert!(local.iter().all(|x| *x < 0.01), "case {case}: piece {piece} pokes out of the part by {local:?}");
                }
            }
            // Nothing outside the cut-outs taken away.
            for _ in 0..200 {
                let l = [0, 1, 2].map(|d| (rand() - 0.5) * size[d] * 0.98);
                let p = [0, 1, 2].map(|d| (0..3).map(|k| l[k] * part_solid.axis(k)[d]).sum::<f64>());
                if !part_solid.holds(p, 0.02) {
                    continue;
                }
                // Away from every cut-out: nor within 0.05 studs of one.
                let near = cuts.iter().any(|c| {
                    (0..27).any(|n| {
                        let o = [n % 3, n / 3 % 3, n / 9].map(|i| (i as f64 - 1.0) * 0.05);
                        c.holds([p[0] + o[0], p[1] + o[1], p[2] + o[2]], 0.0)
                    })
                });
                if near {
                    continue;
                }
                checked += 1;
                assert!(solids.iter().any(|s| s.holds(p, -0.002)), "case {case}: {p:?} cut away from {part} by {cuts:?}");
            }
        }
        assert!(checked > 100_000, "{checked}");
    }
}

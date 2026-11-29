//! Carved shapes, sampled: the cells a shape fills and the cells its cut-outs
//! empty.
//!
//! A carved part's pieces are cut out of its shape: a cross-section crossing
//! every cut-out it can take, with the cut-outs' outlines taken out. These are
//! the cells of that cut, as a grid over the part's footprint, one flag per
//! cell. Anything standing in for the collision of a union loaded as its
//! shape is measured against them, so no collider covers space the shape
//! leaves open.

use crate::csg::CsgMesh;
use crate::slab::{dot, lined_up, others, polygon, sub, Solid, CIRCLE_SEGMENTS, MIN_PIECE};
use geo::{Contains, Point, Polygon};
use serde_json::Value as J;

/// Most cells along one side of a shape's grid.
pub(crate) const MAX_GRID: usize = 1024;

/// Most cells a union's cross-section may be read in at once, times the
/// triangles each cell's rays test (nine rays a cell, so this is the work of
/// one conversion roughly): 8 million is a 64 x 64 grid over a 600-triangle
/// shape, about a second unoptimised and a fraction of that in release. Past
/// it the grid coarsens, and a plan still past it loses its cells (the union
/// stays a box) rather than stall the map.
pub(crate) const CELL_BUDGET: usize = 8_000_000;

/// A shape in a part's own axes: its cross-section (`outline`: outline first,
/// holes after, across `axes[0]` and `axes[1]`) pushed along `axes[2]`.
#[derive(Clone)]
pub(crate) struct Shape {
    /// The axis it's pushed along, in its own (rotated) axes: `axes[2]`.
    pub axis: usize,
    pub pos: [f64; 3],
    /// How far it reaches across `axes[0]`, `axes[1]` and along `axes[2]`.
    pub size: [f64; 3],
    /// How far it reaches in the world's axes: its size, for a part's own
    /// (a union turned part way reaches past its own sides, see
    /// `mesh_plan`).
    pub reach: [f64; 3],
    pub axes: [[f64; 3]; 3],
    /// Its cross-section across `axes[0]` and `axes[1]`: an outline, the hull
    /// of the shape, which holds a doorway or a ring's opening the hull cuts
    /// off.
    pub outline: Vec<Vec<[f64; 2]>>,
    /// A union's cross-section as the mesh's area across it really is: what
    /// is its own and what is inside its hull but not its own. `None` for a
    /// shape given as its outline (a part's own, a cut-out's).
    pub cells: Option<Cells>,
}

/// The cells across a shape: which are its own (`filled`) and which are the
/// hull's inside but not the shape's (`cut`, the openings see `Pixels::of`).
///
/// A union's own opening is read from `cross_cells`'s `cut` (the hull's inside
/// the shape's own is not) and carried into `Pixels::own`, which `Pixels::of`
/// applies; no `Cells` is kept past that, so `cut` has no field here.
#[derive(Clone, Debug, Default)]
pub(crate) struct Cells {
    pub n: [usize; 2],
    pub side: f64,
    pub lo: [f64; 2],
    pub filled: Vec<bool>,
}

impl Cells {
    /// The cell of these cells that the cell `(a, b)` of `grid` falls on.
    fn index_on(&self, grid: Grid, a: usize, b: usize) -> usize {
        let x = (((grid.centre(a, 0) - self.lo[0]) / self.side).floor() as isize).clamp(0, self.n[0] as isize - 1) as usize;
        let y = (((grid.centre(b, 1) - self.lo[1]) / self.side).floor() as isize).clamp(0, self.n[1] as isize - 1) as usize;
        x + y * self.n[0]
    }
}

impl Shape {
    /// `row`'s union shape `mesh` (made at `initial_size`) in the world, read
    /// along the union's own axes: the grid covers the two longest sides and
    /// the shape is drawn along the shortest, so a shape reads as its
    /// cross-section whatever way it's turned.
    ///
    /// The cross-section is a shape's up to the axis it's pushed along, and
    /// unions are solids pushed along their thinnest side: a wall along its
    /// thickness, a doorway 4 x 4 x 1 along its 1. Reading the plan across
    /// its *shortest* two sides instead draws a shape's side elevation (a
    /// box) for any shape at all, so every union was its own box.
    pub(crate) fn mesh_plan(row: &J, initial_size: [f64; 3], mesh: &CsgMesh) -> Option<Shape> {
        let nums = |i: usize| -> Option<Vec<f64>> { row.get(i)?.as_array()?.iter().map(J::as_f64).collect() };
        let (cf, size): (Vec<f64>, Vec<f64>) = (nums(2)?, nums(3)?);
        if cf.len() != 12 || size.len() != 3 {
            return None;
        }
        let size = [size[0], size[1], size[2]];
        let _ = initial_size;
        // Across its own two longest sides, along its own shortest side.
        let mut order = [0, 1, 2];
        order.sort_by(|&a, &b| size[a].total_cmp(&size[b]));
        let [k, u, v] = order;
        let rot: [f64; 9] = cf[3..12].try_into().ok()?;
        let axis = |k: usize| [rot[k], rot[3 + k], rot[6 + k]];
        if mesh.triangles.is_empty() {
            return None;
        }
        let (au, av, ak) = (axis(u), axis(v), axis(k));
        let at = |p: [f64; 3]| {
            let (du, dv) = (dot(p, au), dot(p, av));
            [du, dv]
        };
        let mut points: Vec<[f64; 2]> = Vec::new();
        for t in &mesh.triangles {
            let [a, b, c] = t.map(|n| at(mesh.positions[n as usize]));
            points.extend(hull(&[a, b, c]));
        }
        let outline = hull(&points);
        // How far it reaches in the world's axes: a union turned 90° lays its
        // own axes along the world's, but one turned part way (a 55° ramp)
        // spans more than its own sides alone (`fold_outline` reads it the
        // same way).
        let mut reach = [0.0; 3];
        for r in 0..3 {
            let half = [size[u] / 2.0, size[v] / 2.0, size[k] / 2.0];
            let out = [au[r].abs() * half[0], av[r].abs() * half[1], ak[r].abs() * half[2]];
            reach[r] = (2.0 * (out[0] + out[1] + out[2])).min(size[r]);
        }
        // A prism (a plate, a wall with an opening, a tube: everything pushed
        // along one side) is its cross-section pushed along `k`. Anything else
        // (a table's top on its legs, an L, stairs) is not, and reading it as
        // one would claim space it leaves open, under it and around it.
        if !is_prism(ak, &mesh.positions, size[k]) {
            return None;
        }
        if outline.len() < 3 {
            return None;
        }
        let cells = cross_cells(&mesh.positions, &mesh.triangles, [au, av, ak])?;
        Some(Shape {
            axis: k,
            pos: [cf[0], cf[1], cf[2]],
            size: [size[u], size[v], size[k]],
            reach,
            axes: [au, av, ak],
            outline: vec![outline],
            cells: Some(cells),
        })
    }

    /// `piece` (a solid carved from this one) as a shape of its own in this
    /// shape's axes: its own outline, placed and read where it stands. `None`
    /// for one not turned the same way (a cut-out's shape, not the union's).
    pub(crate) fn within(&self, piece: &Solid) -> Option<Shape> {
        let mut offset = [0.0; 3];
        for (a, offset_a) in offset.iter_mut().enumerate() {
            // A piece of this shape lines up with its axes.
            if !lined_up(piece.axis(a), self.axes[a], self.size[a].max(piece.size[a])) {
                return None;
            }
            *offset_a = dot(sub(piece.pos, self.pos), self.axes[a]);
        }
        let outline = piece.section_with(self.axis, CIRCLE_SEGMENTS)?;
        Some(Shape {
            axis: self.axis,
            pos: offset,
            size: [piece.size[0], piece.size[1], piece.size[2]],
            reach: piece.size,
            axes: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            outline: vec![outline],
            cells: None,
        })
    }

    pub(crate) fn section(&self) -> Polygon<f64> {
        polygon(&self.outline[0])
    }

    /// Point `local` (in the shape's coordinates) in the world.
    pub(crate) fn world(&self, local: [f64; 3]) -> [f64; 3] {
        [0, 1, 2].map(|d| self.pos[d] + local[0] * self.axes[0][d] + local[1] * self.axes[1][d] + local[2] * self.axes[2][d])
    }
}

/// Cells across a shape: `n` each way, `side` studs wide, the first at `lo`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Grid {
    pub n: [usize; 2],
    pub side: f64,
    pub lo: [f64; 2],
}

impl Grid {
    /// Cells over a shape spanning `span` studs across with a cell `side`
    /// wide, unless that makes more than `MAX_GRID` along a side (then as
    /// many as fit, no finer than `MIN_CELL`).
    pub(crate) fn over(span: [f64; 2], side: f64) -> Grid {
        let widest = span[0].max(span[1]).max(MIN_PIECE);
        let side = side.clamp(widest / MAX_GRID as f64, widest / 2.0).max(MIN_CELL);
        let n = [0, 1].map(|a| ((span[a] / side).ceil() as usize).max(1));
        Grid { n, side, lo: [0, 1].map(|a| -(n[a] as f64) * side / 2.0) }
    }

    pub(crate) fn centre(&self, a: usize, axis: usize) -> f64 {
        self.lo[axis] + (a as f64 + 0.5) * self.side
    }

    pub(crate) fn at(&self, a: usize, b: usize) -> usize {
        a + b * self.n[0]
    }

    /// The cell a point (the shape's coordinates) falls in.
    pub(crate) fn cell(&self, x: f64, y: f64) -> Option<(usize, usize)> {
        let a = ((x - self.lo[0]) / self.side).floor();
        let b = ((y - self.lo[1]) / self.side).floor();
        (a >= 0.0 && b >= 0.0 && a < self.n[0] as f64 && b < self.n[1] as f64).then_some((a as usize, b as usize))
    }
}

/// Fine enough for the roundest outlines (a 16-sided circle's edge is a few
/// percent off the curve) on a part a few studs across.
pub(crate) const MIN_CELL: f64 = 0.02;

/// What a shape cut by its cut-outs leaves in each cell of its grid.
#[derive(Clone, Debug)]
pub(crate) struct Pixels {
    pub grid: Grid,
    /// The shape (no cut-outs): whether it fills each cell.
    pub full: Vec<bool>,
    /// The shape with its cut-outs taken out: whether it has anything in each
    /// cell. A cell within half of one of a cut-out's edges is open, so that
    /// neither a piece nor a box is credited with the band along a face.
    pub rest: Vec<bool>,
}

impl Pixels {
    /// What `shape` has in each cell of its grid with `cuts` taken out of it.
    pub(crate) fn of(shape: &Shape, cuts: &[Solid]) -> Pixels {
        let smallest = cuts
            .iter()
            .map(|c| c.size.iter().cloned().fold(f64::INFINITY, f64::min))
            .fold(f64::INFINITY, f64::min);
        let side = if smallest.is_finite() {
            // A cut-out's outline, sampled to 16 sides, is a few percent
            // inside its true one: a cell finer than that follows its edges.
            (smallest / 4.0).min(shape.size[0].max(shape.size[1]) / 32.0)
        } else {
            shape.size[0].max(shape.size[1]) / 32.0
        };
        let grid = Grid::over([shape.size[0], shape.size[1]], side);
        let section = shape.section();
        let holes: Vec<Polygon<f64>> = cuts.iter().filter_map(|c| hole_of(c, shape)).collect();
        let n = grid.n[0] * grid.n[1];
        let mut full = vec![false; n];
        let mut rest = vec![false; n];
        let edge = grid.side / 2.0;
        let mut own = vec![true; n];
        if let Some(cells) = &shape.cells {
            for b in 0..grid.n[1] {
                for a in 0..grid.n[0] {
                    own[grid.at(a, b)] = cells.filled[cells.index_on(grid, a, b)];
                }
            }
        }
        for b in 0..grid.n[1] {
            for a in 0..grid.n[0] {
                let at = grid.at(a, b);
                let p = Point::new(grid.centre(a, 0), grid.centre(b, 1));
                full[at] = section.contains(&p);
                let cut = holes.iter().any(|h| h.contains(&p) || h.exterior().line_membership(&p, edge) || h.interiors().iter().any(|r| r.line_membership(&p, edge)));
                // A union's own opening (its hull's inside but not its shape's)
                // is no more its to fill than a cut-out's is.
                rest[at] = full[at] && own[at] && !cut;
            }
        }
        Pixels { grid, full, rest }
    }

    /// The shape itself, with no cut-outs.
    pub(crate) fn whole(shape: &Shape) -> Pixels {
        Pixels::of(shape, &[])
    }

    /// Whether `self` (a part's shape, at the same place and axes) fills the
    /// cell `open` leaves empty at cell `(a, b)` of `open`'s grid, all of it:
    /// every one of `self`'s cells inside that cell is filled. A part meeting
    /// an opening's edge only halfway is not left, as the piece next to it
    /// covers the other half.
    pub(crate) fn fills_cell(&self, open: &Pixels, a: usize, b: usize) -> bool {
        let grid = open.grid;
        let (x0, y0) = (grid.lo[0] + a as f64 * grid.side, grid.lo[1] + b as f64 * grid.side);
        let (x1, y1) = (x0 + grid.side, y0 + grid.side);
        let inside = |x: f64, y: f64| self.grid.cell(x, y).is_some_and(|(u, v)| self.rest[self.grid.at(u, v)]);
        // The cell's middle and each corner a hair inside it.
        let e = grid.side * 1e-3;
        [(x0 + x1) / 2.0, x0 + e, x1 - e].iter().all(|x| [y0 + e, (y0 + y1) / 2.0, y1 - e].iter().all(|y| inside(*x, *y)))
    }
}

trait Membership {
    fn line_membership(&self, p: &Point<f64>, within: f64) -> bool;
}

impl Membership for geo::LineString<f64> {
    /// Whether `p` is within `within` of an edge.
    fn line_membership(&self, p: &Point<f64>, within: f64) -> bool {
        self.lines().any(|l| {
            let (a, b) = (l.start, l.end);
            let (ex, ey) = (b.x - a.x, b.y - a.y);
            let (px, py) = (p.x() - a.x, p.y() - a.y);
            let len2 = ex * ex + ey * ey;
            if len2 < 1e-18 {
                return false;
            }
            let t = ((px * ex + py * ey) / len2).clamp(0.0, 1.0);
            (px - t * ex).hypot(py - t * ey) < within
        })
    }
}

/// The outline of cut-out `c` across a shape's axis, in the shape's
/// coordinates, or `None` for one that isn't a prism across it.
fn hole_of(c: &Solid, shape: &Shape) -> Option<Polygon<f64>> {
    let m = (0..3).find(|&m| lined_up(c.axis(m), shape.axes[2], shape.size[2]))?;
    let section = c.section_with(m, CIRCLE_SEGMENTS)?;
    let (ci, cj) = others(m);
    let (bi, bj) = (c.axis(ci), c.axis(cj));
    let points: Vec<[f64; 2]> = section
        .iter()
        .map(|p| {
            let world = [0, 1, 2].map(|r| c.pos[r] + p[0] * bi[r] + p[1] * bj[r] - shape.pos[r]);
            [dot(world, shape.axes[0]), dot(world, shape.axes[1])]
        })
        .collect();
    Some(polygon(&points))
}

/// The convex hull of `points` (Andrew's monotone chain), counter-clockwise.
fn hull(points: &[[f64; 2]]) -> Vec<[f64; 2]> {
    let mut p = points.to_vec();
    p.sort_by(|a, b| a[0].total_cmp(&b[0]).then(a[1].total_cmp(&b[1])));
    p.dedup_by(|a, b| (a[0] - b[0]).abs() < 1e-12 && (a[1] - b[1]).abs() < 1e-12);
    if p.len() < 3 {
        return p;
    }
    let cross = |o: [f64; 2], a: [f64; 2], b: [f64; 2]| (a[0] - o[0]) * (b[1] - o[1]) - (a[1] - o[1]) * (b[0] - o[0]);
    let mut out: Vec<[f64; 2]> = Vec::new();
    for &q in &p {
        while out.len() >= 2 && cross(out[out.len() - 2], out[out.len() - 1], q) <= 0.0 {
            out.pop();
        }
        out.push(q);
    }
    let lower = out.len() + 1;
    for &q in p.iter().rev().skip(1) {
        while out.len() >= lower && cross(out[out.len() - 2], out[out.len() - 1], q) <= 0.0 {
            out.pop();
        }
        out.push(q);
    }
    out.pop();
    out
}

/// Whether `mesh`'s positions are a cross-section pushed `thickness` along
/// `ak`: every one lies at one end of it or the other, so the shape is its
/// plan extruded (the plan is the hull of them all).
fn is_prism(ak: [f64; 3], positions: &[[f64; 3]], thickness: f64) -> bool {
    let along = |p: [f64; 3]| dot(p, ak);
    let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
    for p in positions {
        let a = along(*p);
        lo = lo.min(a);
        hi = hi.max(a);
    }
    let slack = thickness * 1e-6;
    hi - lo > slack && positions.iter().all(|p| {
        let a = along(*p);
        (a - lo).abs() <= slack || (hi - a).abs() <= slack
    })
}


/// A prism's cross-section across `axes` as the mesh's area really is, in
/// cells: a prism's whole boundary is its outline pushed along `ak`, so each
/// sliver of its surface across `axes` is a segment, and the slivers one side
/// of a line make its inside on that side of it. A doorway's outline has
/// reflex corners (under its lintel), so its own area, not its hull's, is
/// what the cells must hold: the hull of the same triangles fills the
/// doorway.
fn cross_cells(positions: &[[f64; 3]], triangles: &[[u32; 3]], axes: [[f64; 3]; 3]) -> Option<Cells> {
    let (across, ak) = (axes, axes[2]);
    let plan = |p: [f64; 3]| [dot(p, across[0]), dot(p, across[1])];
    let points: Vec<[f64; 2]> = positions.iter().map(|p| plan(*p)).collect();
    let (lo_of, hi_of) = extents(&points);
    // A cell no finer than 1/64 of the plan, coarsened (doubling each time)
    // until every cell's rays over every triangle fit `CELL_BUDGET`: what
    // conversion can afford, whatever a union's triangle count.
    let mut side = crossing(&points);
    let span = [0, 1].map(|a| (hi_of[a] - lo_of[a]).max(MIN_CELL));
    let count = triangles.len().max(1);
    let cells_for = |side: f64| -> [usize; 2] { [0, 1].map(|a| ((span[a] / side).ceil().max(1.0)) as usize) };
    let mut n = cells_for(side);
    while n[0].saturating_mul(n[1]).saturating_mul(count) > CELL_BUDGET {
        side *= 2.0;
        n = cells_for(side);
        // A plan a cell or two across is as coarse as cells go, and still
        // past the budget: too many triangles to read this way at all.
        if n[0].saturating_mul(n[1]).saturating_mul(count) > CELL_BUDGET && n[0] <= 2 && n[1] <= 2 {
            return None;
        }
    }
    let lo = [0, 1].map(|a| (lo_of[a] + hi_of[a]) / 2.0 - n[a] as f64 * side / 2.0);
    // Rays at thirds of each cell, a shade off so none runs along an edge
    // (as `csg::fill` does): a cell is its own where most of its rays pass
    // through the shape.
    const RAYS: usize = 3;
    const OFF: f64 = 0.0137;
    // Thinner than any face's own two sides can be, so one face met twice
    // is not mistaken for two.
    let thin = side * 1e-3;
    let mut filled = vec![false; n[0] * n[1]];
    for b in 0..n[1] {
        for a in 0..n[0] {
            let mut through = 0;
            for ra in 0..RAYS {
                for rb in 0..RAYS {
                    let u = ((ra as f64 + 0.5) / RAYS as f64 + OFF) * side;
                    let v = ((rb as f64 + 0.5) / RAYS as f64 + OFF) * side;
                    let at = [lo[0] + a as f64 * side + u, lo[1] + b as f64 * side + v];
                    through += usize::from(along(positions, triangles, axes, ak, at, thin));
                }
            }
            filled[a + b * n[0]] = through * 2 > RAYS * RAYS;
        }
    }
    Some(Cells { n, side, lo, filled })
}

/// Whether the line through `at` (across `axes`) along `ak`, right through
/// the mesh, passes through the shape: the triangles it crosses two or more
/// times, far enough apart to be a face each side rather than the same one
/// twice. A prism's section is its plan: a line through a doorway's opening
/// crosses none of its faces, one through a pillar crosses the pillar's two,
/// and the box's own end faces count for the strips beside them.
fn along(positions: &[[f64; 3]], triangles: &[[u32; 3]], axes: [[f64; 3]; 3], ak: [f64; 3], at: [f64; 2], thin: f64) -> bool {
    let mut hits: Vec<f64> = Vec::new();
    for t in triangles {
        let [a, b, c] = t.map(|i| positions[i as usize]);
        let tri = [a, b, c].map(|p| [dot(p, axes[0]), dot(p, axes[1]), dot(p, ak)]);
        let [[ax, ay, az], [bx, by, bz], [cx, cy, cz]] = tri;
        let den = (by - cy) * (ax - cx) + (cx - bx) * (ay - cy);
        if den == 0.0 {
            continue;
        }
        // `at`'s weight on each corner, all three above zero for inside.
        let u = ((by - cy) * (at[0] - cx) + (cx - bx) * (at[1] - cy)) / den;
        let v = ((cy - ay) * (at[0] - cx) + (ax - cx) * (at[1] - cy)) / den;
        let w = 1.0 - u - v;
        if u > 0.0 && v > 0.0 && w > 0.0 {
            hits.push(u * az + v * bz + w * cz);
        }
    }
    hits.sort_by(f64::total_cmp);
    hits.windows(2).any(|p| p[1] - p[0] > thin)
}

/// How far `points` reach along each of the plan's axes.
fn extents(points: &[[f64; 2]]) -> ([f64; 2], [f64; 2]) {
    let mut lo = [f64::INFINITY; 2];
    let mut hi = [f64::NEG_INFINITY; 2];
    for p in points {
        for a in 0..2 {
            lo[a] = lo[a].min(p[a]);
            hi[a] = hi[a].max(p[a]);
        }
    }
    (lo, hi)
}

/// How finely the cross-section is read: no coarser than 1/64 of its longest
/// side, and no finer than a cell (below that a cell sits either wholly in or
/// wholly out of even a thin wall, which is what the boxes want).
fn crossing(points: &[[f64; 2]]) -> f64 {
    let span = [0, 1]
        .iter()
        .map(|&a| points.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), p| (lo.min(p[a]), hi.max(p[a]))))
        .map(|(lo, hi)| hi - lo)
        .fold(MIN_CELL, f64::max);
    (span / 64.0).max(MIN_CELL)
}

/// Invisible boxes (`Collider`, see `convert::collider_row`) standing in for
/// `plan`'s collision: the cells its `pixels` hold, merged into boxes of
/// cells and turned with the plan. `group` is the row's group, `margin` how
/// far past its shape each box may reach (half a cell: the grid's resolution),
/// no further than the shape itself reaches in the world's axes (`plan.reach`:
/// a union turned part way reaches past its own sides). `None` if it fills
/// nothing, or takes more than `most` boxes.
pub(crate) fn collider_boxes(plan: &Shape, pixels: &Pixels, group: usize, margin: f64, most: usize) -> Option<Vec<J>> {
    let grid = pixels.grid;
    if !pixels.rest.iter().any(|f| *f) {
        return None;
    }
    let merged = crate::csg::merge_cells(&pixels.rest, grid.n);
    if merged.is_empty() || merged.len() > most {
        return None;
    }
    // A cell is a strip of the shape `plan.size[2]` thick: how much of `reach`
    // is left once its own box has its share along a world axis, either way
    // out from the cell's middle.
    let span = plan.size[2] / 2.0;
    let reach = plan.reach;
    let room = |x: f64, y: f64| {
        let mut lo = [f64::INFINITY; 3];
        let mut hi = [f64::NEG_INFINITY; 3];
        for z in [-span, span] {
            let w = plan.world([x, y, z]);
            for r in 0..3 {
                lo[r] = lo[r].min(w[r]);
                hi[r] = hi[r].max(w[r]);
            }
        }
        (0..3).map(|r| (reach[r] - (hi[r] - lo[r])) / 2.0).fold(f64::INFINITY, f64::min)
    };
    Some(
        merged
            .into_iter()
            .map(|(a, b)| {
                let m = margin.min(grid.side / 2.0);
                let lo = [grid.lo[0] + a[0] as f64 * grid.side, grid.lo[1] + a[1] as f64 * grid.side];
                let hi = [grid.lo[0] + b[0] as f64 * grid.side, grid.lo[1] + b[1] as f64 * grid.side];
                // No more than the shape reaches, no less than its cells.
                let mid = ((lo[0] + hi[0]) / 2.0, (lo[1] + hi[1]) / 2.0);
                let m = m.min(room(mid.0, mid.1).max(0.0));
                let mut local = [0.0; 3];
                let mut size = [0.0; 3];
                for axis in 0..2 {
                    local[axis] = (lo[axis] + hi[axis]) / 2.0;
                    size[axis] = (hi[axis] - lo[axis] + 2.0 * m).max(crate::slab::MIN_PIECE);
                }
                size[2] = plan.size[2].max(crate::slab::MIN_PIECE);
                // The box turns with the shape: its centre in its own axes,
                // `collider_row` placing it from the shape's place.
                let rot = [0, 1, 2].map(|r| [plan.axes[0][r], plan.axes[1][r], plan.axes[2][r]]);
                crate::convert::collider_row(
                    &[plan.pos[0], plan.pos[1], plan.pos[2], rot[0][0], rot[0][1], rot[0][2], rot[1][0], rot[1][1], rot[1][2], rot[2][0], rot[2][1], rot[2][2]],
                    &(local, size),
                    group,
                )
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn union_row(size: [f64; 3]) -> J {
        json!(["Arch", "Part", [0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1], size, [0.5, 0.5, 0.5], "Plastic", 0, 0, true, true,
               "Block", false, [], [], [], 0, []])
    }

    /// A doorway 4 wide, 4 tall, 1 deep: two pillars under a lintel.
    fn doorway() -> CsgMesh {
        boxes(&[([-2.0, -2.0, -0.5], [-1.0, 1.0, 0.5]), ([1.0, -2.0, -0.5], [2.0, 1.0, 0.5]), ([-2.0, 1.0, -0.5], [2.0, 2.0, 0.5])])
    }

    fn boxes(spans: &[([f64; 3], [f64; 3])]) -> CsgMesh {
        let mut mesh = CsgMesh::default();
        for (lo, hi) in spans {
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
        mesh
    }

    #[test]
    fn a_hollow_shape_collides_as_boxes_within_it() {
        let mesh = doorway();
        let row = union_row([4.0, 4.0, 1.0]);
        let (plan, pixels) = crate::colliders::shape_of(&row, [4.0, 4.0, 1.0], &mesh).unwrap();
        let boxes = crate::colliders::colliders(&row, [4.0, 4.0, 1.0], &mesh, &plan, &pixels).unwrap();
        assert!(!boxes.is_empty() && boxes.len() <= 8, "{} boxes", boxes.len());
        // Nothing in the doorway (x -1..1, y below the lintel), and every box
        // is a `Part` Block that collides, invisible.
        for b in &boxes {
            assert_eq!(b[1], json!("Part"));
            assert_eq!(b[10], json!("Block"));
            assert_eq!((b[6].clone(), b[8].clone()), (json!(1), json!(true)));
            let c: Vec<f64> = b[2].as_array().unwrap().iter().map(|x| x.as_f64().unwrap()).collect();
            let s: Vec<f64> = b[3].as_array().unwrap().iter().map(|x| x.as_f64().unwrap()).collect();
            let in_door = (c[0] - s[0] / 2.0) > -1.0 && (c[0] + s[0] / 2.0) < 1.0 && (c[1] + s[1] / 2.0) < 1.0;
            assert!(!in_door, "a box blocks the doorway: {b}");
        }
        // The volume is within a stud or so of the shape's 10 cubic studs.
        let volume: f64 = boxes.iter().map(|b| b[3].as_array().unwrap().iter().map(|x| x.as_f64().unwrap()).product::<f64>()).sum();
        assert!((9.0..=12.0).contains(&volume), "{volume}");
    }

    #[test]
    fn a_solid_shape_collides_as_its_box() {
        let mut mesh = doorway();
        // Fill the doorway too: a 4 x 4 x 1 box.
        let base = mesh.positions.len() as u32;
        for i in 0..8 {
            mesh.positions.push([0, 1, 2].map(|d| (if i >> d & 1 == 1 { 2.0 } else { -2.0 }) * if d == 2 { 0.25 } else { 1.0 }));
        }
        for q in [[0u32, 2, 6, 4], [1, 5, 7, 3], [0, 4, 5, 1], [2, 3, 7, 6], [0, 1, 3, 2], [4, 6, 7, 5]] {
            let q = q.map(|i| i + base);
            mesh.triangles.extend([[q[0], q[1], q[2]], [q[0], q[2], q[3]]]);
        }
        assert!(crate::csg::collides_as_box([4.0, 4.0, 1.0], &mesh));
        let row = union_row([4.0, 4.0, 1.0]);
        let (plan, pixels) = crate::colliders::shape_of(&row, [4.0, 4.0, 1.0], &mesh).unwrap();
        assert!(crate::colliders::colliders(&row, [4.0, 4.0, 1.0], &mesh, &plan, &pixels).is_none());
        assert!(!crate::csg::collides_as_box([4.0, 4.0, 1.0], &doorway()));
    }

    /// A 4 x 4 x 1 box whose four 4-stud faces are split into `div` x `div`
    /// quads (its two 4 x 1 ends into `div` x 1): a union with far more
    /// triangles than its plan has detail, every corner still on one of the
    /// two planes it is pushed along.
    fn many_triangles_wall(div: usize) -> CsgMesh {
        let mut mesh = CsgMesh::default();
        let step = |k: usize| -2.0 + 4.0 * k as f64 / div as f64;
        let mut quad = |p: [[f64; 3]; 4]| {
            let base = mesh.positions.len() as u32;
            for c in p {
                mesh.positions.push(c);
                mesh.normals.push([0.0, 1.0, 0.0]);
                mesh.colors.push([9, 9, 9]);
            }
            mesh.triangles.extend([[base, base + 1, base + 2], [base, base + 2, base + 3]]);
        };
        // The faces across `d` (at `plane`), `a` and `b` each over their own
        // ends (a span of the 4 or of the 1).
        let ends = |k: usize, wide: bool| if wide { step(k) } else { if k == 0 { -0.5 } else { 0.5 } };
        let mut face = |d: usize, plane: f64, a: usize, b: usize, wide_a: bool, wide_b: bool| {
            for i in 0..div {
                for j in 0..div {
                    let corner = |u: usize, v: usize| {
                        let mut p = [0.0; 3];
                        p[d] = plane;
                        p[a] = ends(u, wide_a);
                        p[b] = ends(v, wide_b);
                        p
                    };
                    quad([corner(i, j), corner(i + 1, j), corner(i + 1, j + 1), corner(i, j + 1)]);
                }
            }
        };
        // Across x: 4 (y) by 1 (z). Across y: 4 (x) by 1 (z). Across z: 4 by 4.
        face(0, -2.0, 1, 2, true, false);
        face(0, 2.0, 1, 2, true, false);
        face(1, -2.0, 0, 2, true, false);
        face(1, 2.0, 0, 2, true, false);
        face(2, -0.5, 0, 1, true, true);
        face(2, 0.5, 0, 1, true, true);
        mesh
    }

    #[test]
    fn a_union_with_too_many_triangles_for_its_plan_coarsens_the_grid() {
        // 48 x 48 quads a face: thousands of triangles over a 4 x 4 plan,
        // which a 1/64 cell grid would read far past the budget.
        let mesh = many_triangles_wall(48);
        let (plan, pixels) = crate::colliders::shape_of(&union_row([4.0, 4.0, 1.0]), [4.0, 4.0, 1.0], &mesh).unwrap();
        let cells = plan.cells.as_ref().expect("its plan reads its cells");
        let fine = 64 * 64 * mesh.triangles.len();
        assert!(fine > CELL_BUDGET, "the fine grid {fine} is past the budget");
        let work = cells.n[0] * cells.n[1] * mesh.triangles.len();
        assert!(work <= CELL_BUDGET, "coarsened to {} x {} cells: {work} past the budget", cells.n[0], cells.n[1]);
        // Coarser, but still its own shape: a solid wall fills its plan.
        assert!(cells.n[0] < 64 || cells.n[1] < 64, "coarsened to {} x {}", cells.n[0], cells.n[1]);
        assert_eq!(pixels.rest.iter().filter(|f| **f).count(), pixels.full.iter().filter(|f| **f).count());
    }
}

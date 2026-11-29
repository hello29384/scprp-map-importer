//! Prisms: a flat shape pushed along an axis, as a triangle mesh (for carved
//! round parts, see `slab`).

use geo::orient::{Direction, Orient};
use geo::{MultiPolygon, TriangulateEarcut};

/// Wall edges meeting at less than this share their normal at that corner,
/// so a many-sided outline shades like the curve it stands for.
const SMOOTH_DEGREES: f64 = 30.0;

#[derive(Default)]
pub(crate) struct Prism {
    pub positions: Vec<[f64; 3]>,
    pub normals: Vec<[f64; 3]>,
    pub triangles: Vec<u32>,
}

impl Prism {
    /// A triangle, wound to face `facing` (counter-clockwise from outside).
    fn triangle(&mut self, corners: [([f64; 3], [f64; 3]); 3], facing: [f64; 3]) {
        let [a, mut b, mut c] = corners;
        let (ab, ac) = (sub(b.0, a.0), sub(c.0, a.0));
        if dot(cross(ab, ac), facing) < 0.0 {
            std::mem::swap(&mut b, &mut c);
        }
        for (position, normal) in [a, b, c] {
            self.triangles.push(self.positions.len() as u32);
            self.positions.push(position);
            self.normals.push(normal);
        }
    }
}

/// `shape` (in the coordinates of axes `i` and `j`) pushed `length` along
/// axis `k`, centred on the origin: both caps and the walls around every
/// outline and hole. `None` if there's nothing to draw.
pub(crate) fn extrude(shape: &MultiPolygon<f64>, length: f64, [i, j, k]: [usize; 3]) -> Option<Prism> {
    // Outlines counter-clockwise, holes clockwise: the solid is on the left
    // of every edge, so its outside is on the right.
    let shape = shape.orient(Direction::Default);
    let h = length / 2.0;
    let point = |u: f64, v: f64, w: f64| {
        let mut p = [0.0; 3];
        (p[i], p[j], p[k]) = (u, v, w);
        p
    };
    let mut prism = Prism::default();
    for poly in &shape.0 {
        for t in poly.earcut_triangles() {
            for w in [h, -h] {
                let facing = point(0.0, 0.0, w.signum());
                let corner = |c: geo::Coord<f64>| (point(c.x, c.y, w), facing);
                prism.triangle([corner(t.v1()), corner(t.v2()), corner(t.v3())], facing);
            }
        }
        for ring in std::iter::once(poly.exterior()).chain(poly.interiors()) {
            let mut points: Vec<[f64; 2]> = Vec::new();
            for c in &ring.0 {
                if points.last().is_none_or(|p| (p[0] - c.x).hypot(p[1] - c.y) > 1e-9) {
                    points.push([c.x, c.y]);
                }
            }
            if points.len() > 1 && (points[0][0] - points[points.len() - 1][0]).hypot(points[0][1] - points[points.len() - 1][1]) < 1e-9 {
                points.pop();
            }
            let n = points.len();
            if n < 3 {
                continue;
            }
            let outward: Vec<[f64; 2]> = (0..n)
                .map(|e| {
                    let (p, q) = (points[e], points[(e + 1) % n]);
                    let (dx, dy) = (q[0] - p[0], q[1] - p[1]);
                    let len = dx.hypot(dy);
                    [dy / len, -dx / len]
                })
                .collect();
            // The normal at corner `v` for edge `e` (one of the two meeting there).
            let smooth = SMOOTH_DEGREES.to_radians().cos();
            let corner_normal = |v: usize, e: usize| {
                let (a, b) = (outward[(v + n - 1) % n], outward[v % n]);
                if a[0] * b[0] + a[1] * b[1] > smooth {
                    let s = [a[0] + b[0], a[1] + b[1]];
                    let len = s[0].hypot(s[1]);
                    point(s[0] / len, s[1] / len, 0.0)
                } else {
                    point(outward[e][0], outward[e][1], 0.0)
                }
            };
            for e in 0..n {
                let (p, q) = (points[e], points[(e + 1) % n]);
                let (np, nq) = (corner_normal(e, e), corner_normal(e + 1, e));
                let facing = point(outward[e][0], outward[e][1], 0.0);
                let (a, b, c, d) = ((point(p[0], p[1], -h), np), (point(q[0], q[1], -h), nq), (point(q[0], q[1], h), nq), (point(p[0], p[1], h), np));
                prism.triangle([a, b, c], facing);
                prism.triangle([a, c, d], facing);
            }
        }
    }
    (!prism.triangles.is_empty()).then_some(prism)
}

fn sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}

#[cfg(test)]
mod tests {
    use super::*;
    use geo::{LineString, Polygon};

    #[test]
    fn a_square_ring_is_closed_and_faces_out() {
        let square = |r: f64| LineString::from(vec![(-r, -r), (r, -r), (r, r), (-r, r)]);
        let ring = MultiPolygon(vec![Polygon::new(square(2.0), vec![square(1.0)])]);
        let prism = extrude(&ring, 4.0, [1, 2, 0]).unwrap();
        // Caps: 8 triangles each; walls: 8 edges of 2 triangles.
        assert_eq!(prism.triangles.len() / 3, 8 * 2 + 8 * 2);
        // Every triangle faces away from the solid's inside: for a wall, away
        // from the ring's mid-line; for a cap, along X.
        for t in prism.triangles.chunks(3) {
            let [a, b, c] = [0, 1, 2].map(|n| prism.positions[t[n] as usize]);
            let normal = cross(sub(b, a), sub(c, a));
            let mid = [0, 1, 2].map(|d| (a[d] + b[d] + c[d]) / 3.0);
            if (a[0] - b[0]).abs() < 1e-9 && (a[0] - c[0]).abs() < 1e-9 {
                assert!(normal[0] * a[0] > 0.0, "cap {t:?}");
            } else {
                let radial = mid[1].abs().max(mid[2].abs());
                let across = [0.0, mid[1], mid[2]];
                let away = if radial > 1.5 { 1.0 } else { -1.0 };
                assert!(dot(normal, across) * away > 0.0, "wall {t:?}");
            }
        }
    }
}

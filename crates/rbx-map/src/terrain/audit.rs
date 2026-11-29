//! Tools for looking at a real map's terrain as the bot makes it (ignored
//! tests, `MAP=<file>`): pictures of the meshes as uploaded, drawn the way
//! Roblox draws them (backs of triangles left out: where the first surface
//! a ray meets shows its back, the picture is red, a hole), and where the
//! terrain has caves and tunnels.

// Test-only diagnostic code: its doc comments and helper signatures exist to be
// read by whoever runs the audits, so only the lints that block the test build
// are waived here rather than reshaping 2600 lines of measurement code.
#![allow(
    clippy::doc_lazy_continuation,
    clippy::type_complexity,
    clippy::unnecessary_min_or_max,
    clippy::if_same_then_else,
    clippy::unnecessary_sort_by,
    dead_code
)]

use super::*;

/// A map file's terrain voxels, as stored.
pub(super) fn map_voxels() -> Terrain {
    let path = std::env::var("MAP").expect("set MAP to a map file");
    let doc = crate::read_place(&std::fs::read(path).unwrap()).unwrap();
    let node = doc
        .nodes_in_order()
        .find(|n| n.class == "Terrain")
        .expect("no terrain");
    let bytes = |key: &str| match node.props.get(key) {
        Some(crate::Value::Bytes(b)) => b.to_vec(),
        Some(crate::Value::Str(s)) => s.as_bytes().to_vec(),
        _ => Vec::new(),
    };
    Terrain::decode_voxels(&bytes("SmoothGrid"), &bytes("MaterialColors"), 1)
        .unwrap()
        .unwrap()
}

/// The piece layout to look at: `PIECES=small` for [`Pieces::Small`].
pub(super) fn layout() -> Pieces {
    match std::env::var("PIECES").as_deref() {
        Ok("small") => Pieces::Small,
        _ => Pieces::Wide,
    }
}

/// The textures to look at: `TEXTURES=painted` for [`Textures::Painted`].
pub(super) fn textures() -> Textures {
    match std::env::var("TEXTURES").as_deref() {
        Ok("painted") => Textures::Painted,
        _ => Textures::Roblox,
    }
}

/// Triangles in a grid, for casting rays.
pub(super) struct Soup {
    triangles: Vec<[[f64; 3]; 3]>,
    cells: HashMap<[i64; 3], Vec<u32>>,
}

const CELL: f64 = 8.0;

impl Soup {
    pub fn new(triangles: Vec<[[f64; 3]; 3]>) -> Soup {
        let mut cells: HashMap<[i64; 3], Vec<u32>> = HashMap::new();
        for (i, t) in triangles.iter().enumerate() {
            let lo = [0, 1, 2]
                .map(|k| (t.iter().map(|p| p[k]).fold(f64::MAX, f64::min) / CELL).floor() as i64);
            let hi = [0, 1, 2]
                .map(|k| (t.iter().map(|p| p[k]).fold(f64::MIN, f64::max) / CELL).floor() as i64);
            for x in lo[0]..=hi[0] {
                for y in lo[1]..=hi[1] {
                    for z in lo[2]..=hi[2] {
                        cells.entry([x, y, z]).or_default().push(i as u32);
                    }
                }
            }
        }
        Soup { triangles, cells }
    }

    /// The first triangle the ray meets within `reach`: distance and unit
    /// normal (walking the grid cell by cell).
    pub fn first(&self, from: [f64; 3], dir: [f64; 3], reach: f64) -> Option<(f64, [f64; 3])> {
        self.first_index(from, dir, reach).map(|(t, i)| {
            let [a, b, c] = self.triangles[i];
            (t, unit(cross(sub(b, a), sub(c, a))))
        })
    }

    /// As [`Soup::first`], with the triangle's index instead of its normal.
    pub fn first_index(&self, from: [f64; 3], dir: [f64; 3], reach: f64) -> Option<(f64, usize)> {
        let mut cell = from.map(|c| (c / CELL).floor() as i64);
        let step = dir.map(|d| if d > 0.0 { 1 } else { -1 });
        let next = |k: usize, c: i64| {
            let edge = if dir[k] > 0.0 {
                (c + 1) as f64 * CELL
            } else {
                c as f64 * CELL
            };
            if dir[k].abs() < 1e-12 {
                f64::INFINITY
            } else {
                (edge - from[k]) / dir[k]
            }
        };
        let mut t_max = [0, 1, 2].map(|k| next(k, cell[k]));
        let t_delta = dir.map(|d| {
            if d.abs() < 1e-12 {
                f64::INFINITY
            } else {
                CELL / d.abs()
            }
        });
        let mut t_cell = 0.0;
        while t_cell <= reach {
            let exit = t_max[0].min(t_max[1]).min(t_max[2]);
            if let Some(list) = self.cells.get(&cell) {
                let mut best: Option<(f64, usize)> = None;
                for &i in list {
                    let [a, b, c] = self.triangles[i as usize];
                    let (e1, e2) = (sub(b, a), sub(c, a));
                    let p = cross(dir, e2);
                    let det = dot3(e1, p);
                    if det.abs() < 1e-12 {
                        continue;
                    }
                    let s = sub(from, a);
                    let u = dot3(s, p) / det;
                    let q = cross(s, e1);
                    let v = dot3(dir, q) / det;
                    let t = dot3(e2, q) / det;
                    if u < 0.0 || v < 0.0 || u + v > 1.0 || t < t_cell - 1e-9 || t > exit.min(reach) + 1e-9 {
                        continue;
                    }
                    if best.is_none_or(|x| t < x.0) {
                        best = Some((t, i as usize));
                    }
                }
                if best.is_some() {
                    return best;
                }
            }
            let k = (0..3)
                .min_by(|&a, &b| t_max[a].total_cmp(&t_max[b]))
                .unwrap();
            cell[k] += step[k];
            t_cell = t_max[k];
            t_max[k] += t_delta[k];
        }
        None
    }
}

/// A piece's triangles back out of its glTF file, in map coordinates.
pub(super) fn piece_triangles(piece: &MeshPiece) -> Vec<[[f64; 3]; 3]> {
    let document: J = serde_json::from_slice(&piece.gltf).unwrap();
    let uri = document["buffers"][0]["uri"].as_str().unwrap();
    let text = uri.split_once("base64,").unwrap().1;
    let mut bytes = Vec::new();
    let (mut acc, mut bits) = (0u32, 0);
    for c in text.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => break,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            bytes.push((acc >> bits) as u8);
        }
    }
    let view = |n: usize| {
        let v = &document["bufferViews"][n];
        let at = v["byteOffset"].as_u64().unwrap() as usize;
        &bytes[at..at + v["byteLength"].as_u64().unwrap() as usize]
    };
    let positions: Vec<[f64; 3]> = view(0)
        .chunks(12)
        .map(|c| {
            let f =
                |i: usize| f64::from(f32::from_le_bytes(c[i * 4..i * 4 + 4].try_into().unwrap()));
            [
                -f(0) + piece.center[0],
                f(1) + piece.center[1],
                -f(2) + piece.center[2],
            ]
        })
        .collect();
    let indices: Vec<usize> = view(3)
        .chunks(4)
        .map(|c| u32::from_le_bytes(c.try_into().unwrap()) as usize)
        .collect();
    indices
        .chunks(3)
        .map(|t| [positions[t[0]], positions[t[1]], positions[t[2]]])
        .collect()
}

/// A picture from `eye` looking at `look`: grey where a surface faces the
/// viewer, red where the first surface shows its back (a hole in game),
/// black where nothing is hit. The PNG and the share of red.
pub(super) fn view(
    soup: &Soup,
    eye: [f64; 3],
    look: [f64; 3],
    extra: impl Fn([f64; 3], f64) -> Option<[u8; 3]> + Sync,
) -> (Vec<u8>, f64) {
    let (w, h) = (1000usize, 700usize);
    let forward = unit(sub(look, eye));
    let right = unit(cross(forward, [0.0, 1.0, 0.0]));
    let up = cross(right, forward);
    let light = unit([0.3, 1.0, 0.5]);
    let pixels: Vec<([u8; 3], bool)> = (0..w * h)
        .into_par_iter()
        .map(|n| {
            let (u, v) = (
                ((n % w) as f64 + 0.5) / w as f64 * 2.0 - 1.0,
                1.0 - ((n / w) as f64 + 0.5) / h as f64 * 2.0,
            );
            let dir = unit([0, 1, 2].map(|k| forward[k] + right[k] * u * 0.9 + up[k] * v * 0.63));
            let hit = soup.first(eye, dir, 3000.0);
            let t = hit.map_or(f64::INFINITY, |h| h.0);
            if let Some(c) = extra(dir, t) {
                return (c, false);
            }
            match hit {
                None => ([0, 0, 0], false),
                Some((_, normal)) if dot3(normal, dir) > 0.0 => ([230, 30, 30], true),
                Some((_, normal)) => (
                    [((0.35 + 0.65 * dot3(normal, light).max(0.0)) * 220.0) as u8; 3],
                    false,
                ),
            }
        })
        .collect();
    let red = pixels.iter().filter(|p| p.1).count() as f64 / pixels.len() as f64;
    let rgb: Vec<u8> = pixels.iter().flat_map(|p| p.0).collect();
    (png(w, h, &rgb), red)
}

/// Caves and tunnels: voxel columns with air between two runs of ground,
/// gathered by 64-stud squares (x, z) with the air's height range.
#[test]
#[ignore]
fn map_tunnels() {
    let mut terrain = map_voxels();
    terrain.thicken();
    let runs = terrain.column_runs();
    let mut squares: HashMap<[i64; 2], (usize, f64, f64)> = HashMap::new();
    for (column, list) in &runs {
        for pair in list.windows(2) {
            // Air from the top of the lower run to the bottom of the upper.
            let (floor, ceiling) = (pair[0].2, pair[1].0 as f64 * VOXEL);
            if ceiling - floor >= 2.0 * VOXEL {
                let e = squares
                    .entry([column[0].div_euclid(16), column[1].div_euclid(16)])
                    .or_insert((0, f64::MAX, f64::MIN));
                e.0 += 1;
                e.1 = e.1.min(floor);
                e.2 = e.2.max(ceiling);
            }
        }
    }
    let mut list: Vec<_> = squares.into_iter().collect();
    list.sort_by_key(|(k, v)| (std::cmp::Reverse(v.0), *k));
    for (k, (n, lo, hi)) in list.into_iter().take(40) {
        println!(
            "square x {}..{} z {}..{}: {n} columns, air from y {lo:.0} to {hi:.0}",
            k[0] * 64,
            k[0] * 64 + 64,
            k[1] * 64,
            k[1] * 64 + 64
        );
    }
}

/// Pictures (`OUT`) of the terrain as uploaded from `VIEWS` (eye x,y,z then
/// look-at x,y,z, `;` between views).
#[test]
#[ignore]
fn map_views() {
    let out = std::path::PathBuf::from(std::env::var("OUT").expect("set OUT to a folder"));
    let mut terrain = map_voxels();
    terrain.thicken();
    let triangles: Vec<[[f64; 3]; 3]> = terrain.meshes(layout()).iter().flat_map(piece_triangles).collect();
    let soup = Soup::new(triangles);
    for (n, v) in std::env::var("VIEWS").unwrap().split(';').enumerate() {
        let v: Vec<f64> = v.split(',').map(|s| s.parse().unwrap()).collect();
        let (png, red) = view(&soup, [v[0], v[1], v[2]], [v[3], v[4], v[5]], |_, _| None);
        println!("view {n}: {:.2}% red", red * 100.0);
        std::fs::write(out.join(format!("view{n}.png")), png).unwrap();
    }
}

/// The air between runs of ground in the columns of `AREA` (x0,z0,x1,z1),
/// every 16 studs.
#[test]
#[ignore]
fn map_air() {
    let mut terrain = map_voxels();
    terrain.thicken();
    let runs = terrain.column_runs();
    let a: Vec<i64> = std::env::var("AREA")
        .unwrap()
        .split(',')
        .map(|s| s.parse().unwrap())
        .collect();
    for x in (a[0]..a[2]).step_by(16) {
        for z in (a[1]..a[3]).step_by(16) {
            let column = [x.div_euclid(4), z.div_euclid(4)];
            let gaps: Vec<String> = runs
                .get(&column)
                .map(|l| {
                    l.windows(2)
                        .map(|p| format!("{:.0}-{:.0}", p[0].2, p[1].0 as f64 * VOXEL))
                        .collect()
                })
                .unwrap_or_default();
            let top = runs
                .get(&column)
                .and_then(|l| l.last())
                .map_or(f64::NAN, |r| r.2);
            println!("({x},{z}) top {top:.0} air {}", gaps.join(" "));
        }
    }
}

/// A part row's box as 12 triangles (facing out).
pub(super) fn box_triangles(row: &J) -> Vec<[[f64; 3]; 3]> {
    let nums = |i: usize| -> Vec<f64> {
        row[i]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_f64().unwrap())
            .collect()
    };
    let (cf, size) = (nums(2), nums(3));
    let corner = |sx: f64, sy: f64, sz: f64| {
        let l = [sx * size[0] / 2.0, sy * size[1] / 2.0, sz * size[2] / 2.0];
        [0, 1, 2].map(|r| cf[r] + (0..3).map(|k| cf[3 + 3 * r + k] * l[k]).sum::<f64>())
    };
    let mut out = Vec::new();
    for k in 0..3 {
        for s in [-1.0, 1.0] {
            let quad = |a: f64, b: f64| {
                let mut v = [0.0; 3];
                v[k] = s;
                v[(k + 1) % 3] = a;
                v[(k + 2) % 3] = b;
                corner(v[0], v[1], v[2])
            };
            let (p, q, r, t) = (
                quad(-1.0, -1.0),
                quad(1.0, -1.0),
                quad(1.0, 1.0),
                quad(-1.0, 1.0),
            );
            // Both windings: colliders stop you from either side.
            out.extend([[p, q, r], [p, r, t], [p, r, q], [p, t, r]]);
        }
    }
    out
}

/// Where you could fall through: points on the upward-facing terrain
/// surface (as uploaded) with no collider within `FALL` studs under a point
/// just above it. Counted, and where, by 32-stud squares.
#[test]
#[ignore]
fn map_fall_through() {
    const FALL: f64 = 4.0;
    let mut terrain = map_voxels();
    terrain.thicken();
    let pieces = terrain.meshes(layout());
    let colliders = terrain.colliders(Default::default());
    let soup = Soup::new(colliders.iter().flat_map(box_triangles).collect());
    // Sample points on walkable triangles: one per ~4 square studs.
    let mut points = Vec::new();
    for p in pieces.iter().filter(|p| p.material != WATER) {
        for t in piece_triangles(p) {
            let n = cross(sub(t[1], t[0]), sub(t[2], t[0]));
            let area = dot3(n, n).sqrt() / 2.0;
            if unit(n)[1] < 0.7 {
                continue; // too steep to stand on (45°)
            }
            let count = (area / 4.0).ceil() as usize;
            for i in 0..count {
                // Spread over the triangle (a low-discrepancy pattern).
                let (a, b) = (
                    ((i as f64 + 0.5) * 0.618_034) % 1.0,
                    ((i as f64 + 0.5) / count as f64) % 1.0,
                );
                let (a, b) = if a + b > 1.0 {
                    (1.0 - a, 1.0 - b)
                } else {
                    (a, b)
                };
                points.push(
                    [0, 1, 2].map(|k| t[0][k] + a * (t[1][k] - t[0][k]) + b * (t[2][k] - t[0][k])),
                );
            }
        }
    }
    // From 8 studs up: the first collider top under there. Nothing within
    // FALL under the surface: you fall through; a top more than 1.5 studs
    // over it: you stand on air.
    let found: Vec<(bool, bool)> = points
        .par_iter()
        .map(
            |p| match soup.first([p[0], p[1] + 8.0, p[2]], [0.0, -1.0, 0.0], 8.0 + FALL) {
                None => (true, false),
                Some((t, _)) => (false, 8.0 - t > 1.5),
            },
        )
        .collect();
    // Which kind holds up the points that float: plates (tilted or 4 studs
    // thick on a plane) or voxel boxes.
    let is_plate = |c: &&J| {
        c[3][1].as_f64() == Some(4.0)
            && c[3][0].as_f64().unwrap() > 9.0
            && c[3][2].as_f64().unwrap() > 9.0
    };
    let plates = Soup::new(
        colliders
            .iter()
            .filter(is_plate)
            .flat_map(box_triangles)
            .collect(),
    );
    let floats_on_plate = points
        .iter()
        .zip(&found)
        .filter(|(p, f)| {
            f.1 && plates
                .first([p[0], p[1] + 8.0, p[2]], [0.0, -1.0, 0.0], 8.0 + FALL)
                .is_some_and(|(t, _)| 8.0 - t > 1.5)
        })
        .count();
    println!("of the floating, on plates: {floats_on_plate}");
    let misses: Vec<[f64; 3]> = points
        .iter()
        .zip(&found)
        .filter(|(_, f)| f.0)
        .map(|(p, _)| *p)
        .collect();
    let high = found.iter().filter(|f| f.1).count();
    println!(
        "collider more than 1.5 studs over the visible ground: {high} ({:.2}%)",
        high as f64 * 100.0 / points.len() as f64
    );
    for m in misses.iter().step_by((misses.len() / 8).max(1)).take(8) {
        let v = m.map(|c| (c / VOXEL).floor() as i64);
        let column: Vec<String> = (-3..=2)
            .rev()
            .map(|dy| {
                let (mm, o) = terrain.voxel([v[0], v[1] + dy, v[2]]);
                format!("{}{}:{}", if dy == 0 { "*" } else { "" }, mm, o)
            })
            .collect();
        let runs = terrain.column_runs();
        let near: Vec<String> = colliders
            .iter()
            .filter(|c| {
                let cf = &c[2];
                (cf[0].as_f64().unwrap() - m[0]).abs() < 40.0
                    && (cf[2].as_f64().unwrap() - m[2]).abs() < 40.0
                    && (cf[1].as_f64().unwrap() - m[1]).abs() < 30.0
            })
            .take(3)
            .map(|c| {
                format!(
                    "{} {} size {}",
                    c[0],
                    c[2].as_array().unwrap()[..3]
                        .iter()
                        .map(|x| format!("{:.1}", x.as_f64().unwrap()))
                        .collect::<Vec<_>>()
                        .join(","),
                    c[3]
                )
            })
            .collect();
        println!(
            "miss at {:.1?}: column (top down) {:?}; runs {:?}; near {:?}",
            m,
            column,
            runs.get(&[v[0], v[2]]),
            near
        );
    }
    println!(
        "{} colliders; {} surface points, {} ({:.2}%) with nothing to stand on within {FALL} studs",
        colliders.len(),
        points.len(),
        misses.len(),
        misses.len() as f64 * 100.0 / points.len() as f64
    );
    let mut by: HashMap<[i64; 3], usize> = HashMap::new();
    for m in &misses {
        *by.entry([
            (m[0] / 32.0).floor() as i64 * 32,
            (m[1] / 32.0).floor() as i64 * 32,
            (m[2] / 32.0).floor() as i64 * 32,
        ])
        .or_default() += 1;
    }
    let mut by: Vec<_> = by.into_iter().collect();
    by.sort_by_key(|(k, n)| (std::cmp::Reverse(*n), *k));
    for (k, n) in by.into_iter().take(25) {
        println!("  at {k:?}: {n}");
    }
}

/// The colliders over the point `AT` (x,z), with their tops there.
#[test]
#[ignore]
fn map_colliders_at() {
    let mut terrain = map_voxels();
    terrain.thicken();
    let at: Vec<f64> = std::env::var("AT")
        .unwrap()
        .split(',')
        .map(|s| s.parse().unwrap())
        .collect();
    let colliders = terrain.colliders(Default::default());
    let soup_of = |row: &J| Soup::new(box_triangles(row));
    for c in &colliders {
        let soup = soup_of(c);
        if let Some((t, _)) = soup.first([at[0], 5000.0, at[1]], [0.0, -1.0, 0.0], 20000.0) {
            println!(
                "{} at {:?} size {} top here {:.2}",
                c[0],
                c[2].as_array().unwrap()[..3]
                    .iter()
                    .map(|x| x.as_f64().unwrap().round())
                    .collect::<Vec<_>>(),
                c[3],
                5000.0 - t
            );
        }
    }
    for c in &colliders {
        let cf: Vec<f64> = c[2]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_f64().unwrap())
            .collect();
        let size: Vec<f64> = c[3]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_f64().unwrap())
            .collect();
        let half = [0, 1, 2].map(|r| {
            (0..3)
                .map(|k| cf[3 + 3 * r + k].abs() * size[k] / 2.0)
                .sum::<f64>()
        });
        if (cf[0] - at[0]).abs() <= half[0] + 2.0 && (cf[2] - at[1]).abs() <= half[2] + 2.0 {
            println!(
                "NEAR box {} at {:.1?} size {:?} y {:.1}..{:.1}",
                c[0],
                &cf[..3],
                size,
                cf[1] - half[1],
                cf[1] + half[1]
            );
        }
    }
    // Plates near, and the columns' tops.
    for c in colliders.iter().filter(|c| {
        let cf = &c[2];
        (cf[0].as_f64().unwrap() - at[0]).abs() < 70.0
            && (cf[2].as_f64().unwrap() - at[1]).abs() < 70.0
            && c[3][0].as_f64().unwrap() > 9.0
            && c[3][1] == 4.0
    }) {
        let cf: Vec<f64> = c[2]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_f64().unwrap())
            .collect();
        println!(
            "plate {:.1?} size {} up {:.3?}",
            &cf[..3],
            c[3],
            [cf[4], cf[7], cf[10]]
        );
    }
}

/// Where you could walk into the terrain: points on steep (wall) triangles
/// of the surface as uploaded with no collider within `INTO` studs past the
/// wall, probing from 1.5 studs out along its normal. Counted, and where,
/// by 32-stud squares.
#[test]
#[ignore]
fn map_walls() {
    const OUT: f64 = 1.5;
    const INTO: f64 = 2.0;
    let mut terrain = map_voxels();
    terrain.thicken();
    let pieces = terrain.meshes(layout());
    let colliders = terrain.colliders(Default::default());
    let soup = Soup::new(colliders.iter().flat_map(box_triangles).collect());
    let mut probes = Vec::new();
    for p in pieces.iter().filter(|p| p.material != WATER) {
        for t in piece_triangles(p) {
            let n = cross(sub(t[1], t[0]), sub(t[2], t[0]));
            let area = dot3(n, n).sqrt() / 2.0;
            let n = unit(n);
            if n[1].abs() >= 0.7 || area < 1e-6 {
                continue; // floor or ceiling
            }
            let count = (area / 4.0).ceil() as usize;
            for i in 0..count {
                let (a, b) = (
                    ((i as f64 + 0.5) * 0.618_034) % 1.0,
                    ((i as f64 + 0.5) / count as f64) % 1.0,
                );
                let (a, b) = if a + b > 1.0 {
                    (1.0 - a, 1.0 - b)
                } else {
                    (a, b)
                };
                let point =
                    [0, 1, 2].map(|k| t[0][k] + a * (t[1][k] - t[0][k]) + b * (t[2][k] - t[0][k]));
                probes.push((point, n));
            }
        }
    }
    let missed: Vec<([f64; 3], [f64; 3])> = probes
        .par_iter()
        .filter(|(p, n)| {
            soup.first(
                [0, 1, 2].map(|k| p[k] + n[k] * OUT),
                n.map(|c| -c),
                OUT + INTO,
            )
            .is_none()
        })
        .copied()
        .collect();
    // Facing down (an overhang's underside), and over ground less than half
    // full (a soft edge the mesh reaches out over).
    let down = missed.iter().filter(|(_, n)| n[1] < -0.2).count();
    let soft = missed
        .iter()
        .filter(|(p, n)| {
            let inside = [0, 1, 2].map(|k| p[k] - n[k] * 1.0);
            let (m, o) = terrain.voxel(inside.map(|c| (c / VOXEL).floor() as i64));
            m == AIR || m == WATER || o < SOLID
        })
        .count();
    println!("of the misses: {down} facing down, {soft} a stud in from the wall is no solid voxel");
    let misses: Vec<[f64; 3]> = missed.iter().map(|m| m.0).collect();
    // Within `AREA` (x0,z0,x1,z1 in studs), if set.
    if let Ok(area) = std::env::var("AREA") {
        let a: Vec<f64> = area.split(',').map(|s| s.parse().unwrap()).collect();
        let within = |p: &[f64; 3]| (a[0]..a[2]).contains(&p[0]) && (a[1]..a[3]).contains(&p[2]);
        let (all, missed) = (
            probes.iter().filter(|(p, _)| within(p)).count(),
            misses.iter().filter(|p| within(p)).count(),
        );
        println!(
            "in AREA: {all} wall points, {missed} ({:.2}%) walk in",
            missed as f64 * 100.0 / all.max(1) as f64
        );
    }
    println!(
        "{} colliders; {} wall points, {} ({:.2}%) walk into the terrain more than {INTO} studs",
        colliders.len(),
        probes.len(),
        misses.len(),
        misses.len() as f64 * 100.0 / probes.len() as f64
    );
    let mut by: HashMap<[i64; 3], usize> = HashMap::new();
    for m in &misses {
        *by.entry(m.map(|c| (c / 32.0).floor() as i64 * 32))
            .or_default() += 1;
    }
    let mut by: Vec<_> = by.into_iter().collect();
    by.sort_by_key(|(k, n)| (std::cmp::Reverse(*n), *k));
    for (k, n) in by.into_iter().take(15) {
        println!("  at {k:?}: {n}");
    }
}

/// The mesh pieces: material, triangles, centre and size (all of them with
/// `LIST`, else a summary).
#[test]
#[ignore]
fn map_pieces() {
    let mut terrain = map_voxels();
    terrain.thicken();
    let pieces = terrain.meshes(layout());
    if std::env::var("LIST").is_ok() {
        for (n, p) in pieces.iter().enumerate() {
            println!(
                "{n:4} material {:2} baked {} {:6} triangles, centre {:.0?} size {:.0?}",
                p.material,
                p.texture.is_some(),
                p.triangles,
                p.center,
                p.size
            );
        }
    }
    let widest = pieces.iter().map(|p| p.size[0].max(p.size[2])).fold(0.0, f64::max);
    let triangles: usize = pieces.iter().map(|p| p.triangles).sum();
    let small = pieces.iter().filter(|p| p.triangles < 500).count();
    let baked = pieces.iter().filter(|p| p.texture.is_some()).count();
    let bytes: usize = pieces.iter().map(|p| p.gltf.len() + p.texture.as_ref().map_or(0, Vec::len)).sum();
    println!(
        "{} pieces ({baked} with their own texture, {small} under 500 triangles), {triangles} triangles, widest {widest:.0} studs, {:.1} MB",
        pieces.len(),
        bytes as f64 / 1e6
    );
}

/// Every piece's glTF and texture, and each material's texture, written to
/// `OUT` (to compare bytes between versions).
#[test]
#[ignore]
fn map_dump() {
    let out = std::path::PathBuf::from(std::env::var("OUT").unwrap());
    std::fs::create_dir_all(&out).unwrap();
    let mut terrain = map_voxels();
    terrain.thicken();
    for (n, p) in terrain.meshes(layout()).iter().enumerate() {
        std::fs::write(out.join(format!("piece{n}.gltf")), &p.gltf).unwrap();
        if let Some(png) = &p.texture {
            std::fs::write(out.join(format!("piece{n}.png")), png).unwrap();
        }
    }
    for m in 0..23 {
        std::fs::write(out.join(format!("material{m}.png")), terrain.texture(m)).unwrap();
    }
}

/// How the colliders sit under the visible ground by its slope: points on
/// the surface as uploaded, by angle from flat; for each, the first collider
/// top under a point 8 studs up. Close (within 1.5 studs), over (standing on
/// air), under (sunk in), none within 4 studs under (falling through); and
/// whether it's a tilted top (a plate) or flat (a box, or a flat plate).
#[test]
#[ignore]
fn map_slopes() {
    let mut terrain = map_voxels();
    terrain.thicken();
    let pieces = terrain.meshes(layout());
    let colliders = terrain.colliders(Default::default());
    let soup = Soup::new(colliders.iter().flat_map(box_triangles).collect());
    let buckets = [0.0, 10.0, 20.0, 30.0, 40.0, 45.0, 50.0, 60.0, 70.0];
    // bucket -> (points, close, over, under, none, on tilted)
    let mut stats = vec![[0usize; 6]; buckets.len()];
    let mut points: Vec<([f64; 3], usize)> = Vec::new();
    for p in pieces.iter().filter(|p| p.material != WATER) {
        for t in piece_triangles(p) {
            let n = cross(sub(t[1], t[0]), sub(t[2], t[0]));
            let area = dot3(n, n).sqrt() / 2.0;
            let angle = unit(n)[1].clamp(-1.0, 1.0).acos().to_degrees();
            if angle >= 70.0 {
                continue;
            }
            let bucket = buckets.iter().rposition(|&b| angle >= b).unwrap();
            let count = (area / 8.0).ceil() as usize;
            for i in 0..count {
                let (a, b) = (((i as f64 + 0.5) * 0.618_034) % 1.0, ((i as f64 + 0.5) / count as f64) % 1.0);
                let (a, b) = if a + b > 1.0 { (1.0 - a, 1.0 - b) } else { (a, b) };
                points.push(([0, 1, 2].map(|k| t[0][k] + a * (t[1][k] - t[0][k]) + b * (t[2][k] - t[0][k])), bucket));
            }
        }
    }
    let found: Vec<(usize, Option<(f64, bool)>)> = points
        .par_iter()
        .map(|(p, bucket)| {
            let hit = soup.first([p[0], p[1] + 8.0, p[2]], [0.0, -1.0, 0.0], 12.0);
            (*bucket, hit.map(|(t, n)| (8.0 - t, n[1].abs() < 0.9999)))
        })
        .collect();
    for (bucket, hit) in found {
        let s = &mut stats[bucket];
        s[0] += 1;
        match hit {
            None => s[4] += 1,
            Some((gap, _)) if gap < -4.0 => s[4] += 1,
            Some((gap, tilted)) => {
                if gap > 1.5 {
                    s[2] += 1;
                } else if gap < -1.5 {
                    s[3] += 1;
                } else {
                    s[1] += 1;
                }
                s[5] += tilted as usize;
            }
        }
    }
    println!("{:>9} {:>8} {:>7} {:>7} {:>7} {:>7} {:>7}", "slope", "points", "close", "over", "under", "none", "tilted");
    for (i, s) in stats.iter().enumerate() {
        let pct = |v: usize| format!("{:.1}%", v as f64 * 100.0 / s[0].max(1) as f64);
        let upto = buckets.get(i + 1).map_or("70".to_string(), |b| b.to_string());
        println!("{:>9} {:>8} {:>7} {:>7} {:>7} {:>7} {:>7}", format!("{}-{upto}", buckets[i]), s[0], pct(s[1]), pct(s[2]), pct(s[3]), pct(s[4]), pct(s[5]));
    }
}

/// How far each column's top as the colliders take it (from the voxels) is
/// from the visible surface over the column's centre, by the surface's
/// slope there.
#[test]
#[ignore]
fn map_top_error() {
    let mut terrain = map_voxels();
    terrain.thicken();
    let triangles: Vec<[[f64; 3]; 3]> = terrain
        .meshes(layout())
        .iter()
        .filter(|p| p.material != WATER)
        .flat_map(piece_triangles)
        .collect();
    let soup = Soup::new(triangles);
    let runs = terrain.column_runs();
    let tops: Vec<([i64; 2], f64)> = runs.iter().filter_map(|(c, r)| r.last().map(|run| (*c, run.2))).collect();
    let buckets = [0.0, 20.0, 40.0, 50.0, 60.0, 70.0, 90.0];
    let found: Vec<(usize, f64)> = tops
        .par_iter()
        .filter_map(|(c, top)| {
            let (x, z) = ((c[0] as f64 + 0.5) * VOXEL, (c[1] as f64 + 0.5) * VOXEL);
            let (t, n) = soup.first([x, top + 8.0, z], [0.0, -1.0, 0.0], 16.0)?;
            let angle = n[1].clamp(-1.0, 1.0).acos().to_degrees();
            let b = buckets.iter().rposition(|&b| angle >= b)?;
            Some((b, top - (top + 8.0 - t)))
        })
        .collect();
    for (i, lo) in buckets.iter().enumerate().take(buckets.len() - 1) {
        let mut d: Vec<f64> = found.iter().filter(|(b, _)| *b == i).map(|(_, e)| *e).collect();
        if d.is_empty() {
            continue;
        }
        d.sort_by(f64::total_cmp);
        let q = |f: f64| d[((d.len() - 1) as f64 * f) as usize];
        let off = d.iter().filter(|e| e.abs() > 1.5).count() as f64 * 100.0 / d.len() as f64;
        println!("{lo:>3}-{:<3}: {:>7} columns, voxel top minus surface: 10% {:.2}, median {:.2}, 90% {:.2}; off by 1.5+: {off:.1}%", buckets[i + 1], d.len(), q(0.1), q(0.5), q(0.9));
    }
}

/// How the colliders sit under the visible terrain, by its slope (0 flat,
/// 90 a wall, over 90 overhanging), probing along each point's normal from
/// 3 studs out: close (the first collider within 1.5 studs of the drawn
/// surface), out (standing out of it more), in (sunk in more), none (none
/// within 4 studs in). Top ground and underground (terrain drawn above
/// the point: caves, tunnels, the facility) apart.
#[test]
#[ignore]
fn map_steep() {
    let mut terrain = map_voxels();
    terrain.thicken();
    let (pieces, colliders) = terrain.shapes(layout(), Default::default(), textures());
    let solid: Vec<[[f64; 3]; 3]> = pieces.iter().filter(|p| p.material != WATER).flat_map(piece_triangles).collect();
    let above = Soup::new(solid.clone());
    let soup = Soup::new(colliders.iter().flat_map(box_triangles).collect());
    let buckets: Vec<f64> = (0..=10).map(|b| b as f64 * 10.0).collect();
    let mut points: Vec<([f64; 3], [f64; 3], usize)> = Vec::new();
    for t in &solid {
        let n = cross(sub(t[1], t[0]), sub(t[2], t[0]));
        let area = dot3(n, n).sqrt() / 2.0;
        let n = unit(n);
        let angle = n[1].clamp(-1.0, 1.0).acos().to_degrees();
        if angle >= 100.0 {
            continue;
        }
        let bucket = (angle / 10.0) as usize;
        let count = (area / 8.0).ceil() as usize;
        for i in 0..count {
            let (a, b) = (((i as f64 + 0.5) * 0.618_034) % 1.0, ((i as f64 + 0.5) / count as f64) % 1.0);
            let (a, b) = if a + b > 1.0 { (1.0 - a, 1.0 - b) } else { (a, b) };
            points.push(([0, 1, 2].map(|k| t[0][k] + a * (t[1][k] - t[0][k]) + b * (t[2][k] - t[0][k])), n, bucket));
        }
    }
    // (underground, bucket) -> [points, close, out, in, none]
    let results: Vec<(bool, usize, usize)> = points
        .par_iter()
        .map(|(p, n, bucket)| {
            let under = above.first([p[0], p[1] + 0.5, p[2]], [0.0, 1.0, 0.0], 400.0).is_some();
            let from = [0, 1, 2].map(|k| p[k] + n[k] * 3.0);
            let kind = match soup.first(from, n.map(|c| -c), 7.0) {
                None => 4,
                Some((t, _)) => {
                    let depth = t - 3.0; // how far in from the drawn surface
                    if depth < -1.5 {
                        2
                    } else if depth > 1.5 {
                        3
                    } else {
                        1
                    }
                }
            };
            (under, *bucket, kind)
        })
        .collect();
    for under in [false, true] {
        println!("{}", if under { "underground:" } else { "top ground:" });
        println!("{:>8} {:>8} {:>7} {:>7} {:>7} {:>7}", "slope", "points", "close", "out", "in", "none");
        for b in 0..buckets.len() - 1 {
            let mut s = [0usize; 5];
            for r in results.iter().filter(|r| r.0 == under && r.1 == b) {
                s[0] += 1;
                s[r.2] += 1;
            }
            if s[0] == 0 {
                continue;
            }
            let pct = |v: usize| format!("{:.1}%", v as f64 * 100.0 / s[0] as f64);
            println!("{:>8} {:>8} {:>7} {:>7} {:>7} {:>7}", format!("{}-{}", buckets[b], buckets[b + 1]), s[0], pct(s[1]), pct(s[2]), pct(s[3]), pct(s[4]));
        }
    }
}

/// As `map_steep`, by 4 slope ranges, with what's hit where the fit is off
/// (a plate or a voxel box), how many colliders of each and how long they
/// take to work out.
#[test]
#[ignore]
fn map_fit() {
    let mut terrain = map_voxels();
    terrain.thicken();
    let pieces = terrain.meshes(layout());
    let start = std::time::Instant::now();
    let colliders = terrain.colliders(Default::default());
    let took = start.elapsed();
    let is_plate = |c: &J| (nums(c, 3)[0] / VOXEL).fract().abs() > 1e-6 || (nums(c, 3)[2] / VOXEL).fract().abs() > 1e-6;
    let plates = colliders.iter().filter(|c| is_plate(c)).count();
    println!("{} colliders ({plates} plates, {} boxes) in {took:.1?}", colliders.len(), colliders.len() - plates);
    let solid: Vec<[[f64; 3]; 3]> = pieces.iter().filter(|p| p.material != WATER).flat_map(piece_triangles).collect();
    let above = Soup::new(solid.clone());
    let mut triangles = Vec::new();
    let mut owner = Vec::new();
    for (i, c) in colliders.iter().enumerate() {
        for t in box_triangles(c) {
            triangles.push(t);
            owner.push(i);
        }
    }
    let soup = Soup::new(triangles);
    let mut points: Vec<([f64; 3], [f64; 3], usize)> = Vec::new();
    for t in &solid {
        let n = cross(sub(t[1], t[0]), sub(t[2], t[0]));
        let area = dot3(n, n).sqrt() / 2.0;
        let n = unit(n);
        let angle = n[1].clamp(-1.0, 1.0).acos().to_degrees();
        if angle >= 100.0 {
            continue;
        }
        let bucket = [30.0, 60.0, 80.0, 100.0].iter().position(|&b| angle < b).unwrap();
        let count = (area / 8.0).ceil() as usize;
        for i in 0..count {
            let (a, b) = (((i as f64 + 0.5) * 0.618_034) % 1.0, ((i as f64 + 0.5) / count as f64) % 1.0);
            let (a, b) = if a + b > 1.0 { (1.0 - a, 1.0 - b) } else { (a, b) };
            points.push(([0, 1, 2].map(|k| t[0][k] + a * (t[1][k] - t[0][k]) + b * (t[2][k] - t[0][k])), n, bucket));
        }
    }
    // (underground, bucket, kind: 1 close, 2 out, 3 in, 4 none, plate)
    let results: Vec<(bool, usize, usize, bool)> = points
        .par_iter()
        .map(|(p, n, bucket)| {
            let under = above.first([p[0], p[1] + 0.5, p[2]], [0.0, 1.0, 0.0], 400.0).is_some();
            let from = [0, 1, 2].map(|k| p[k] + n[k] * 3.0);
            match soup.first_index(from, n.map(|c| -c), 7.0) {
                None => (under, *bucket, 4, false),
                Some((t, i)) => {
                    let depth = t - 3.0;
                    let kind = if depth < -1.5 { 2 } else if depth > 1.5 { 3 } else { 1 };
                    (under, *bucket, kind, is_plate(&colliders[owner[i]]))
                }
            }
        })
        .collect();
    let names = ["0-30", "30-60", "60-80", "80-100"];
    for under in [false, true] {
        println!("{}", if under { "underground:" } else { "top ground:" });
        println!("{:>7} {:>8} {:>7} {:>13} {:>13} {:>6}", "slope", "points", "close", "out (plate)", "in (plate)", "none");
        for (b, name) in names.iter().enumerate() {
            let all: Vec<_> = results.iter().filter(|r| r.0 == under && r.1 == b).collect();
            if all.is_empty() {
                continue;
            }
            #[allow(clippy::type_complexity)]
            let pct = |f: &dyn Fn(&&&(bool, usize, usize, bool)) -> bool| format!("{:.1}%", all.iter().filter(|r| f(r)).count() as f64 * 100.0 / all.len() as f64);
            println!(
                "{:>7} {:>8} {:>7} {:>13} {:>13} {:>6}",
                name,
                all.len(),
                pct(&|r| r.2 == 1),
                format!("{} ({})", pct(&|r| r.2 == 2), pct(&|r| r.2 == 2 && r.3)),
                format!("{} ({})", pct(&|r| r.2 == 3), pct(&|r| r.2 == 3 && r.3)),
                pct(&|r| r.2 == 4)
            );
        }
    }
}

/// Width, height and RGB of a PNG as `png` writes them (one IDAT, every
/// row unfiltered).
fn read_png(png: &[u8]) -> (usize, usize, Vec<u8>) {
    let (w, h) = (u32::from_be_bytes(png[16..20].try_into().unwrap()) as usize, u32::from_be_bytes(png[20..24].try_into().unwrap()) as usize);
    let (mut at, mut data) = (8, Vec::new());
    while at + 8 <= png.len() {
        let len = u32::from_be_bytes(png[at..at + 4].try_into().unwrap()) as usize;
        if &png[at + 4..at + 8] == b"IDAT" {
            data.extend_from_slice(&png[at + 8..at + 8 + len]);
        }
        at += 12 + len;
    }
    let raw = miniz_oxide::inflate::decompress_to_vec_zlib(&data).unwrap();
    let rgb = raw.chunks(w * 3 + 1).flat_map(|row| row[1..].to_vec()).collect();
    (w, h, rgb)
}

fn nums(row: &J, i: usize) -> Vec<f64> {
    row[i].as_array().unwrap().iter().map(|x| x.as_f64().unwrap()).collect()
}

/// Pictures (`OUT`, from `VIEWS` as `map_views`, named `look<n><SUFFIX>.png`)
/// of the terrain's pieces as uploaded, roughly as drawn in game: smooth
/// shading (normals welded across pieces), painted pieces in the colours
/// their image is painted with, tiled pieces in their material's pattern
/// (projected along the face's main axis).
#[test]
#[ignore]
fn map_look() {
    let mut terrain = map_voxels();
    terrain.thicken();
    let pieces = if std::env::var("TILED").is_ok() { Surface::build(&terrain, false).pieces(None, layout()) } else { terrain.meshes(layout()) };
    let images: Vec<Option<(usize, usize, Vec<u8>)>> = pieces.iter().map(|p| p.texture.as_deref().map(read_png)).collect();
    let mut tris: Vec<[[f64; 3]; 3]> = Vec::new();
    let mut owner: Vec<usize> = Vec::new();
    for (n, p) in pieces.iter().enumerate() {
        if p.material == WATER {
            continue;
        }
        for t in piece_triangles(p) {
            tris.push(t);
            owner.push(n);
        }
    }
    let key = |p: [f64; 3]| p.map(|c| (c * 100.0).round() as i64);
    let mut normals: HashMap<[i64; 3], [f64; 3]> = HashMap::new();
    for t in &tris {
        let n = cross(sub(t[1], t[0]), sub(t[2], t[0]));
        for v in t {
            let e = normals.entry(key(*v)).or_insert([0.0; 3]);
            *e = [0, 1, 2].map(|k| e[k] + n[k]);
        }
    }
    let soup = Soup::new(tris.clone());
    let light = unit([0.3, 1.0, 0.5]);
    let out = std::path::PathBuf::from(std::env::var("OUT").unwrap());
    let suffix = std::env::var("SUFFIX").unwrap_or_default();
    for (k, v) in std::env::var("VIEWS").unwrap().split(';').enumerate() {
        let v: Vec<f64> = v.split(',').map(|s| s.parse().unwrap()).collect();
        let (eye, look) = ([v[0], v[1], v[2]], [v[3], v[4], v[5]]);
        let (w, h) = (1000usize, 700usize);
        let forward = unit(sub(look, eye));
        let right = unit(cross(forward, [0.0, 1.0, 0.0]));
        let upv = cross(right, forward);
        let rgb: Vec<u8> = (0..w * h)
            .into_par_iter()
            .flat_map_iter(|n| {
                let (u, vv) = (((n % w) as f64 + 0.5) / w as f64 * 2.0 - 1.0, 1.0 - ((n / w) as f64 + 0.5) / h as f64 * 2.0);
                let dir = unit([0, 1, 2].map(|k| forward[k] + right[k] * u * 0.9 + upv[k] * vv * 0.63));
                let Some((t, i)) = soup.first_index(eye, dir, 3000.0) else { return [40u8, 44, 48] };
                let p = [0, 1, 2].map(|k| eye[k] + dir[k] * t);
                let tri = tris[i];
                let (e1, e2, ep) = (sub(tri[1], tri[0]), sub(tri[2], tri[0]), sub(p, tri[0]));
                let (d00, d01, d11, d20, d21) = (dot3(e1, e1), dot3(e1, e2), dot3(e2, e2), dot3(ep, e1), dot3(ep, e2));
                let den = (d00 * d11 - d01 * d01).max(1e-12);
                let b1 = (d11 * d20 - d01 * d21) / den;
                let b2 = (d00 * d21 - d01 * d20) / den;
                let b = [1.0 - b1 - b2, b1, b2].map(|x: f64| x.clamp(0.0, 1.0));
                let vn = tri.map(|c| unit(normals[&key(c)]));
                let normal = unit([0, 1, 2].map(|c| (0..3).map(|j| b[j] * vn[j][c]).sum::<f64>()));
                let face = unit(cross(e1, e2));
                let piece = &pieces[owner[i]];
                let color = if let Some((iw, ih, img)) = &images[owner[i]] {
                    // The piece's image, as it's stretched over the piece
                    // from above (bilinear, as drawn up close).
                    let u = ((p[0] - piece.center[0]) / piece.size[0].max(1.0) + 0.5) * *iw as f64 - 0.5;
                    let v = ((p[2] - piece.center[2]) / piece.size[2].max(1.0) + 0.5) * *ih as f64 - 0.5;
                    let (u0, v0) = (u.floor(), v.floor());
                    let (fu, fv) = (u - u0, v - v0);
                    let at = |x: f64, y: f64, c: usize| {
                        let (x, y) = ((x as i64).clamp(0, *iw as i64 - 1) as usize, (y as i64).clamp(0, *ih as i64 - 1) as usize);
                        f64::from(img[(y * iw + x) * 3 + c]) / 255.0
                    };
                    [0, 1, 2].map(|c| {
                        (at(u0, v0, c) * (1.0 - fu) + at(u0 + 1.0, v0, c) * fu) * (1.0 - fv)
                            + (at(u0, v0 + 1.0, c) * (1.0 - fu) + at(u0 + 1.0, v0 + 1.0, c) * fu) * fv
                    })
                } else {
                    let axis = (0..3).max_by(|&a, &c| face[a].abs().total_cmp(&face[c].abs())).unwrap();
                    let (s, r) = match axis { 0 => (p[2], p[1]), 1 => (p[0], p[2]), _ => (p[0], p[1]) };
                    let own = terrain.colors[usize::from(piece.material).min(22)].map(|c| f64::from(c) / 255.0);
                    patterns::look(piece.material, s, r, TEXTURE_STUDS / TEXTURE_SIZE as f64).apply(own)
                };
                let shade = 0.45 + 0.55 * dot3(normal, light).max(0.0);
                color.map(|c| (c * shade * 255.0).clamp(0.0, 255.0) as u8)
            })
            .collect::<Vec<u8>>();
        std::fs::write(out.join(format!("look{k}{suffix}.png")), png(w, h, &rgb)).unwrap();
    }
}

/// Whether you can stand on the terrain where it's drawn: points on the
/// drawn surface up to 70°, top ground and underground (terrain drawn above
/// the point: caves, tunnels, the facility) apart, by 10° of slope. From 3
/// studs over each point (under a corridor's ceiling), the first
/// upward-facing collider face below: works within 1.5 studs of the
/// point across the slope (as `map_fit`), floats (standing on air) or sinks
/// past that, none within 4 studs under. Points within a stud of a wall
/// (near upright, over 78°; a character's body keeps it that far off) or
/// with terrain drawn less than 4.5 studs over them (no room to stand: a
/// character is 5 tall) are counted apart, not judged. With `WHY`, what the underground floats stand
/// on: floor plates, wall plates (facing sideways) or voxel boxes.
#[test]
#[ignore]
fn map_walk() {
    let mut terrain = map_voxels();
    terrain.thicken();
    let (pieces, colliders) = terrain.shapes(layout(), Default::default(), textures());
    let solid: Vec<[[f64; 3]; 3]> = pieces.iter().filter(|p| p.material != WATER).flat_map(piece_triangles).collect();
    let drawn = Soup::new(solid.clone());
    let boxes: Vec<[[f64; 3]; 3]> = colliders.iter().flat_map(box_triangles).collect();
    let soup = Soup::new(boxes.clone());
    let mut points: Vec<([f64; 3], usize, f64)> = Vec::new();
    for t in &solid {
        let n = cross(sub(t[1], t[0]), sub(t[2], t[0]));
        let area = dot3(n, n).sqrt() / 2.0;
        let up = unit(n)[1];
        let angle = up.clamp(-1.0, 1.0).acos().to_degrees();
        if angle >= 70.0 {
            continue;
        }
        let count = (area / 4.0).ceil() as usize;
        for i in 0..count {
            let (a, b) = (((i as f64 + 0.5) * 0.618_034) % 1.0, ((i as f64 + 0.5) / count as f64) % 1.0);
            let (a, b) = if a + b > 1.0 { (1.0 - a, 1.0 - b) } else { (a, b) };
            points.push(([0, 1, 2].map(|k| t[0][k] + a * (t[1][k] - t[0][k]) + b * (t[2][k] - t[0][k])), (angle / 10.0) as usize, up));
        }
    }
    // (underground, bucket, kind: 0 works, 1 floats, 2 sinks, 3 none, 4 at a
    // wall; the collider stood on)
    let results: Vec<(bool, usize, usize, Option<usize>, f64)> = points
        .par_iter()
        .map(|&(p, bucket, up)| {
            let under = drawn.first([p[0], p[1] + 0.5, p[2]], [0.0, 1.0, 0.0], 400.0).is_some();
            let at_wall = (0..8).any(|k| {
                let a = k as f64 * std::f64::consts::TAU / 8.0;
                let dir = [a.cos(), 0.0, a.sin()];
                [1.0, 2.5].iter().any(|&h| drawn.first([p[0], p[1] + h, p[2]], dir, 1.0).is_some_and(|(_, n)| n[1].abs() < 0.2))
            });
            let low = drawn.first([p[0], p[1] + 0.3, p[2]], [0.0, 1.0, 0.0], 4.2).is_some();
            if at_wall || low {
                return (under, bucket, 4, None, 0.0);
            }
            // First upward-facing collider face under p + 3.
            let mut from = [p[0], p[1] + 3.0, p[2]];
            let mut gone = 0.0;
            let mut on = None;
            let mut gap_seen = 0.0;
            let kind = loop {
                match soup.first_index(from, [0.0, -1.0, 0.0], 7.0 - gone) {
                    None => break 3,
                    Some((t, i)) => {
                        // A face you stand on: just above the hit is outside
                        // its box (faces come in both windings, so their
                        // normals can't tell).
                        let hit = [p[0], p[1] + 3.0 - gone - t, p[2]];
                        gone += t + 1e-4;
                        from = [p[0], p[1] + 3.0 - gone, p[2]];
                        if box_holds(&colliders[i / 24], [hit[0], hit[1] + 0.01, hit[2]]) {
                            continue;
                        }
                        on = Some(i / 24);
                        // Across the slope.
                        let gap = (3.0 - (gone - 1e-4)) * up;
                        gap_seen = gap;
                        break if gap > 1.5 { 1 } else if gap < -1.5 { 2 } else { 0 };
                    }
                }
            };
            (under, bucket, kind, on, gap_seen)
        })
        .collect();
    if std::env::var("WHY").is_ok() {
        let mut kinds: HashMap<String, usize> = HashMap::new();
        for (r, &(p, _, _)) in results.iter().zip(&points).filter(|(r, _)| r.0 && r.2 == 1 && r.1 <= 4) {
            let c = &colliders[r.3.unwrap()];
            let (cf, size) = (nums(c, 2), nums(c, 3));
            let is_plate = (size[0] / VOXEL).fract().abs() > 1e-6 || (size[2] / VOXEL).fract().abs() > 1e-6;
            // Where under the point, in the collider's frame: in a plate's
            // overlap margin (past its square)?
            let d = [p[0] - cf[0], p[1] - cf[1], p[2] - cf[2]];
            let local: Vec<f64> = (0..3).map(|k| (0..3).map(|r| d[r] * cf[3 + 3 * r + k]).sum::<f64>()).collect();
            let margin = is_plate && [0, 2].iter().any(|&k| local[k].abs() > size[k] / 2.0 - PLATE_OVERLAP);
            let kind = if !is_plate { "box" } else if cf[7].abs() > 0.5 { "floor plate" } else { "wall plate" };
            *kinds.entry(format!("{kind}{}", if margin { " (overlap)" } else { "" })).or_default() += 1;
        }
        println!("underground floats (0-50°) stand on: {kinds:?}");
        let mut by_gap = [0usize; 4];
        for r in results.iter().filter(|r| r.0 && r.2 == 1 && r.1 <= 4) {
            by_gap[((r.4 - 1.5) / 0.5).clamp(0.0, 3.0) as usize] += 1;
        }
        println!("  by height over the ground: 1.5-2 {}, 2-2.5 {}, 2.5-3 {}, 3+ {}", by_gap[0], by_gap[1], by_gap[2], by_gap[3]);
    }
    for under in [false, true] {
        println!("{}", if under { "underground:" } else { "top ground:" });
        println!("{:>7} {:>8} {:>7} {:>9} {:>7} {:>7} {:>7} {:>8}", "slope", "points", "works", "within 2", "floats", "sinks", "none", "no room");
        for b in 0..7 {
            let all: Vec<_> = results.iter().filter(|r| r.0 == under && r.1 == b).collect();
            let judged = all.iter().filter(|r| r.2 != 4).count().max(1);
            let pct = |k: usize| format!("{:.1}%", all.iter().filter(|r| r.2 == k).count() as f64 * 100.0 / judged as f64);
            let walls = format!("{:.1}%", all.iter().filter(|r| r.2 == 4).count() as f64 * 100.0 / all.len().max(1) as f64);
            let within = format!("{:.1}%", all.iter().filter(|r| r.2 != 4 && r.2 != 3 && r.4.abs() <= 2.0).count() as f64 * 100.0 / judged as f64);
            println!("{:>7} {:>8} {:>7} {:>9} {:>7} {:>7} {:>7} {:>8}", format!("{}-{}", b * 10, b * 10 + 10), all.len(), pct(0), within, pct(1), pct(2), pct(3), walls);
        }
    }
}

/// Whether a part row's box holds `p`.
fn box_holds(row: &J, p: [f64; 3]) -> bool {
    let (cf, size) = (nums(row, 2), nums(row, 3));
    let d = [p[0] - cf[0], p[1] - cf[1], p[2] - cf[2]];
    (0..3).all(|k| (0..3).map(|r| d[r] * cf[3 + 3 * r + k]).sum::<f64>().abs() <= size[k] / 2.0 + 1e-9)
}

/// Viewpoints for `map_look` (printed as `VIEWS`): over the top ground
/// where the most 40-60° slope is (where painted and tiled ground meet), and
/// in underground corridors looking along the longest clear line.
#[test]
#[ignore]
fn map_spots() {
    let mut terrain = map_voxels();
    terrain.thicken();
    let mesh = Surface::build(&terrain, false).simplified_painted(&terrain.surface_colors());
    let tris: Vec<[[f64; 3]; 3]> = mesh.triangles.iter().map(|t| t.map(|v| mesh.positions[v as usize])).collect();
    let soup = Soup::new(tris.clone());
    let cell = 150.0;
    let mut top: HashMap<[i64; 2], (f64, [f64; 3])> = HashMap::new();
    let mut under: Vec<[f64; 3]> = Vec::new();
    for t in &tris {
        let n = cross(sub(t[1], t[0]), sub(t[2], t[0]));
        let area = dot3(n, n).sqrt() / 2.0;
        let up = unit(n)[1];
        let c = [0, 1, 2].map(|k| (t[0][k] + t[1][k] + t[2][k]) / 3.0);
        let covered = soup.first([c[0], c[1] + 0.5, c[2]], [0.0, 1.0, 0.0], 400.0).is_some();
        if !covered && (0.5..0.77).contains(&up) {
            let e = top.entry([(c[0] / cell).floor() as i64, (c[2] / cell).floor() as i64]).or_insert((0.0, c));
            e.0 += area;
        }
        if covered && up > 0.95 && area > 4.0 {
            under.push(c);
        }
    }
    let mut spots: Vec<(f64, [f64; 3])> = top.into_values().collect();
    spots.sort_by(|a, b| b.0.total_cmp(&a.0));
    let mut views = Vec::new();
    for (_, c) in spots.iter().take(4) {
        views.push(format!("{:.0},{:.0},{:.0},{:.0},{:.0},{:.0}", c[0] - 60.0, c[1] + 35.0, c[2] - 60.0, c[0], c[1], c[2]));
    }
    // Underground: spread out, each looking the way with the most room.
    let mut picked: Vec<[f64; 3]> = Vec::new();
    for c in under.iter().step_by((under.len() / 400).max(1)) {
        if picked.iter().any(|p| (p[0] - c[0]).hypot(p[2] - c[2]) < 300.0) {
            continue;
        }
        let eye = [c[0], c[1] + 5.0, c[2]];
        let best = (0..16)
            .map(|k| {
                let a = k as f64 * std::f64::consts::TAU / 16.0;
                let dir = [a.cos(), 0.0, a.sin()];
                (soup.first(eye, dir, 200.0).map_or(200.0, |h| h.0), dir)
            })
            .max_by(|a, b| a.0.total_cmp(&b.0))
            .unwrap();
        if best.0 < 40.0 {
            continue;
        }
        picked.push(*c);
        let at = [0, 1, 2].map(|k| eye[k] + best.1[k] * 40.0);
        views.push(format!("{:.0},{:.0},{:.0},{:.0},{:.0},{:.0}", eye[0], eye[1], eye[2], at[0], at[1] - 3.0, at[2]));
        if picked.len() == 4 {
            break;
        }
    }
    println!("VIEWS={}", views.join(";"));
}

/// What should hold for everything the bot makes of a map's terrain, and how
/// often it doesn't: collider rows (finite, a real size within Roblox's 2048
/// studs, a proper rotation, invisible and collidable), open air inside a
/// collider (air voxels' centres more than a stud inside one: something in
/// the way where nothing is drawn), and mesh pieces (triangle limit, finite
/// geometry, textures within 1024 px, part size within 2048).
#[test]
#[ignore]
fn map_invariants() {
    let mut terrain = map_voxels();
    terrain.thicken();
    let (pieces, colliders) = terrain.shapes(layout(), Default::default(), textures());
    let mut bad: HashMap<&str, usize> = HashMap::new();
    let mut note = |what: &'static str| *bad.entry(what).or_default() += 1;
    for c in &colliders {
        let (cf, size) = (nums(c, 2), nums(c, 3));
        if cf.len() != 12 || size.len() != 3 || cf.iter().chain(&size).any(|v| !v.is_finite()) {
            note("collider: not finite");
            continue;
        }
        if size.iter().any(|&s| s < 0.05) {
            note("collider: thinner than 0.05");
        }
        if size.iter().any(|&s| s > 2048.0) {
            note("collider: over 2048 studs");
        }
        let col = |k: usize| [cf[3 + k], cf[6 + k], cf[9 + k]];
        let (r, u, b) = (col(0), col(1), col(2));
        let ortho = [dot3(r, u), dot3(r, b), dot3(u, b)].iter().all(|d| d.abs() < 1e-3)
            && [r, u, b].iter().all(|v| (dot3(*v, *v) - 1.0).abs() < 1e-3);
        if !ortho || dot3(cross(r, u), b) < 0.0 {
            note("collider: rotation not proper");
        }
        if c[6].as_f64() != Some(1.0) || c[8] != json!(true) {
            note("collider: visible or not collidable");
        }
    }
    // Open air inside colliders, by kind of collider, with examples.
    let kind_of = |c: &J| {
        let (cf, size) = (nums(c, 2), nums(c, 3));
        let plate = (size[0] / VOXEL).fract().abs() > 1e-6 || (size[2] / VOXEL).fract().abs() > 1e-6;
        if !plate { "box" } else if cf[7].abs() > 0.5 { "floor plate" } else { "wall plate" }
    };
    let found: Vec<(&str, usize, Option<String>)> = colliders
        .par_iter()
        .map(|c| {
            let (cf, size) = (nums(c, 2), nums(c, 3));
            let reach = (size[0].powi(2) + size[1].powi(2) + size[2].powi(2)).sqrt() / 2.0;
            let lo = [0, 1, 2].map(|k| ((cf[k] - reach) / VOXEL).floor() as i64);
            let hi = [0, 1, 2].map(|k| ((cf[k] + reach) / VOXEL).ceil() as i64);
            let mut n = 0;
            let mut example = None;
            for x in lo[0]..hi[0] {
                for y in lo[1]..hi[1] {
                    for z in lo[2]..hi[2] {
                        let (m, o) = terrain.voxel([x, y, z]);
                        if !(m == AIR || o == 0) {
                            continue;
                        }
                        let p = [x, y, z].map(|v| (v as f64 + 0.5) * VOXEL);
                        let d = [p[0] - cf[0], p[1] - cf[1], p[2] - cf[2]];
                        let inside = (0..3).all(|k| (0..3).map(|r| d[r] * cf[3 + 3 * r + k]).sum::<f64>().abs() <= size[k] / 2.0 - 1.0);
                        if inside && n == 0 {
                            example = Some(format!("air voxel {:?} in {} at {:.1?} size {:.1?} up {:.2?}", [x, y, z], kind_of(c), &cf[..3], size, [cf[4], cf[7], cf[10]]));
                        }
                        n += usize::from(inside);
                    }
                }
            }
            (kind_of(c), n, example)
        })
        .collect();
    let air_in: usize = found.iter().map(|f| f.1).sum();
    let mut by_kind: HashMap<&str, (usize, usize)> = HashMap::new();
    for (kind, n, _) in &found {
        if *n > 0 {
            let e = by_kind.entry(kind).or_default();
            e.0 += n;
            e.1 += 1;
        }
    }
    println!("open air in colliders by kind (voxels, colliders): {by_kind:?}");
    for (_, _, example) in found.iter().filter(|f| f.2.is_some()).take(6) {
        println!("  {}", example.as_ref().unwrap());
    }
    for p in &pieces {
        if p.triangles > MAX_TRIANGLES {
            note("piece: over the triangle limit");
        }
        let tris = piece_triangles(p);
        if tris.len() != p.triangles || tris.iter().flatten().flatten().any(|v| !v.is_finite()) {
            note("piece: glTF doesn't read back");
        }
        if p.size.iter().any(|&s| s > 2048.0) {
            note("piece: part over 2048 studs (Roblox clamps its size)");
        }
        if let Some(png) = &p.texture {
            let (w, h) = (u32::from_be_bytes(png[16..20].try_into().unwrap()), u32::from_be_bytes(png[20..24].try_into().unwrap()));
            if w > 1024 || h > 1024 || w == 0 || h == 0 {
                note("piece: texture size");
            }
        }
    }
    let mut bad: Vec<_> = bad.into_iter().collect();
    bad.sort();
    println!("{} colliders, {} pieces; open air voxels more than a stud inside a collider: {air_in}", colliders.len(), pieces.len());
    for (what, n) in bad {
        println!("  {what}: {n}");
    }
}

/// The drawn surface as uploaded (all solid pieces): open edges (one
/// triangle; a gap to see through, unless at the terrain's own edge),
/// edges of three or more triangles, and triangles facing into the ground
/// (drawn from behind, so a hole in game): the terrain's density a stud and
/// a half out along the normal, and in against it, trilinear between voxel
/// centres, tells which way is out.
#[test]
#[ignore]
fn map_mesh_checks() {
    let mut terrain = map_voxels();
    terrain.thicken();
    let pieces = terrain.meshes(layout());
    let tris: Vec<[[f64; 3]; 3]> = pieces.iter().filter(|p| p.material != WATER).flat_map(piece_triangles).collect();
    let key = |p: [f64; 3]| p.map(|c| (c * 64.0).round() as i64);
    let mut edges: HashMap<([i64; 3], [i64; 3]), usize> = HashMap::new();
    for t in &tris {
        for (a, b) in [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])] {
            let (a, b) = (key(a), key(b));
            *edges.entry(if a < b { (a, b) } else { (b, a) }).or_default() += 1;
        }
    }
    let open = edges.values().filter(|&&n| n == 1).count();
    let many = edges.values().filter(|&&n| n > 2).count();
    // Triangles drawn twice (the same corners), and where the open edges are
    // against the terrain's own bounds (its chunks' outer faces).
    let mut seen: HashMap<[[i64; 3]; 3], usize> = HashMap::new();
    for t in &tris {
        let mut k = t.map(key);
        k.sort();
        *seen.entry(k).or_default() += 1;
    }
    let twice = seen.values().filter(|&&n| n > 1).count();
    let chunks: Vec<[i64; 3]> = terrain.chunks.keys().copied().collect();
    let side = terrain.side as f64 * VOXEL;
    let lo = [0, 1, 2].map(|k| chunks.iter().map(|c| c[k]).min().unwrap() as f64 * side);
    let hi = [0, 1, 2].map(|k| (chunks.iter().map(|c| c[k]).max().unwrap() + 1) as f64 * side);
    let at_bounds = edges
        .iter()
        .filter(|(_, &n)| n == 1)
        .filter(|((a, _), _)| (0..3).any(|k| (a[k] as f64 / 64.0 - lo[k]).abs() < 4.0 || (a[k] as f64 / 64.0 - hi[k]).abs() < 4.0))
        .count();
    println!("triangles drawn twice: {twice}; open edges within a voxel of the terrain's bounds: {at_bounds}");
    for ((a, b), _) in edges.iter().filter(|(_, &n)| n == 1).take(4) {
        println!("  open edge {:.1?} - {:.1?}", a.map(|c| c as f64 / 64.0), b.map(|c| c as f64 / 64.0));
    }
    let density = |p: [f64; 3]| {
        let f = p.map(|c| c / VOXEL - 0.5);
        let b = f.map(|c| c.floor() as i64);
        let t = [0, 1, 2].map(|k| f[k] - b[k] as f64);
        let mut sum = 0.0;
        for d in 0..8 {
            let o = [d & 1, (d >> 1) & 1, (d >> 2) & 1];
            let w: f64 = (0..3).map(|k| if o[k] == 1 { t[k] } else { 1.0 - t[k] }).product();
            sum += w * terrain.density([0, 1, 2].map(|k| b[k] + o[k] as i64), false);
        }
        sum
    };
    let (mut backwards, mut area_back, mut area) = (0usize, 0.0, 0.0);
    let mut examples = Vec::new();
    for t in &tris {
        let n = cross(sub(t[1], t[0]), sub(t[2], t[0]));
        let a = dot3(n, n).sqrt() / 2.0;
        area += a;
        let n = unit(n);
        let c = [0, 1, 2].map(|k| (t[0][k] + t[1][k] + t[2][k]) / 3.0);
        let (out, inn) = (density([0, 1, 2].map(|k| c[k] + n[k] * 1.5)), density([0, 1, 2].map(|k| c[k] - n[k] * 1.5)));
        if out > inn + 0.25 {
            backwards += 1;
            area_back += a;
            if examples.len() < 5 {
                examples.push(format!("{c:.1?} normal {n:.2?} density out {out:.2} in {inn:.2} area {a:.1}"));
            }
        }
    }
    println!("{} triangles: {open} open edges, {many} edges of 3+ triangles; {backwards} facing into the ground ({:.3}% of the area)", tris.len(), area_back * 100.0 / area);
    for e in examples {
        println!("  {e}");
    }
}

/// The tiles a piece's uploaded triangles reach, read back from its glTF.
/// Independent of the converter's own tile bookkeeping, so a test can check
/// that bookkeeping against what the mesh really draws.
pub(super) fn piece_touching_tiles(piece: &MeshPiece) -> std::collections::HashSet<[i64; 3]> {
    let mut out = std::collections::HashSet::new();
    for t in piece_triangles(piece) {
        let lo = t.iter().map(|v| v.map(super::tile_of)).reduce(|a, b| [0, 1, 2].map(|k| a[k].min(b[k]))).unwrap();
        let hi = t.iter().map(|v| v.map(super::tile_of)).reduce(|a, b| [0, 1, 2].map(|k| a[k].max(b[k]))).unwrap();
        for x in lo[0]..=hi[0] {
            for y in lo[1]..=hi[1] {
                for z in lo[2]..=hi[2] {
                    out.insert([x, y, z]);
                }
            }
        }
    }
    out
}

/// Fallback coverage on a real map (MAP=<file>): every tile a piece draws
/// must be in the piece's `tiles`, so a mesh that fails to upload turns the
/// ground under all of its triangles into blocks. Prints how many tiles the
/// old middle-only rule would have missed.
#[test]
#[ignore]
fn map_fallback_tiles() {
    let mut terrain = map_voxels();
    terrain.thicken();
    let pieces = terrain.meshes(layout());
    let (mut missing, mut affected, mut old_missing) = (0usize, 0usize, 0usize);
    let mut old_tiles = std::collections::HashSet::new();
    let mut new_tiles = std::collections::HashSet::new();
    for piece in &pieces {
        let have: std::collections::HashSet<[i64; 3]> = piece.tiles.iter().copied().collect();
        let need = piece_touching_tiles(piece);
        let mut middles = std::collections::HashSet::new();
        for t in piece_triangles(piece) {
            let mid = [0, 1, 2].map(|k| (t[0][k] + t[1][k] + t[2][k]) / 3.0).map(super::tile_of);
            middles.insert(mid);
            old_tiles.insert(mid);
        }
        old_missing += need.difference(&middles).count();
        new_tiles.extend(need.iter().copied());
        let extra = need.difference(&have).count();
        missing += extra;
        affected += usize::from(extra > 0);
    }
    let tiles_nowhere = new_tiles.difference(&old_tiles).collect::<std::collections::HashSet<_>>();
    let side = terrain.side;
    let chunks = terrain
        .chunks
        .keys()
        .filter(|p| {
            let lo = p.map(|c| (c * side).div_euclid(TILE));
            let hi = p.map(|c| ((c + 1) * side - 1).div_euclid(TILE));
            (lo[0]..=hi[0]).any(|x| (lo[1]..=hi[1]).any(|y| (lo[2]..=hi[2]).any(|z| tiles_nowhere.contains(&&[x, y, z]))))
        })
        .count();
    println!(
        "{} pieces: {} with missing fallback tiles now, {old_missing} tile entries would be missing with the old middle-only rule; {} tiles absent from every middle, over {} of {} chunks",
        pieces.len(), affected, tiles_nowhere.len(), chunks, terrain.chunks.len()
    );
    assert_eq!(missing, 0, "a piece must list every tile its triangles touch");
}

/// Open edges and edges of 3+ triangles in the solid surface's mesh, before
/// and after simplifying (as painted), by index (no rounding).
#[test]
#[ignore]
fn map_mesh_edges() {
    let mut terrain = map_voxels();
    terrain.thicken();
    let surface = Surface::build(&terrain, false);
    let count = |mesh: &Mesh| {
        let mut edges: HashMap<(u32, u32), usize> = HashMap::new();
        for t in &mesh.triangles {
            for (a, b) in [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])] {
                *edges.entry((a.min(b), a.max(b))).or_default() += 1;
            }
        }
        let open: Vec<(u32, u32)> = edges.iter().filter(|(_, &n)| n == 1).map(|(e, _)| *e).collect();
        (mesh.triangles.len(), open.len(), edges.values().filter(|&&n| n > 2).count(), open)
    };
    let full = surface.mesh();
    let (t, open, many, _) = count(&full);
    println!("full detail: {t} triangles, {open} open edges, {many} edges of 3+");
    let simple = surface.simplified_painted(&terrain.surface_colors());
    let (t, open, many, list) = count(&simple);
    println!("simplified: {t} triangles, {open} open edges, {many} edges of 3+");
    for (a, b) in list.iter().take(3) {
        println!("  {:.1?} - {:.1?}", simple.positions[*a as usize], simple.positions[*b as usize]);
    }
}









// =========================================================================
// Terrain fidelity probe (scratch, outside the repo). Adds ignored tests to
// the crate's own `terrain::audit` module for the measurements below.
// =========================================================================

/// A piece's positions, normals, UVs and triangles back out of its glTF, in
/// map coordinates (as `piece_triangles`, plus normals and UVs).
pub(super) struct PieceData {
    positions: Vec<[f64; 3]>,
    normals: Vec<[f64; 3]>,
    uvs: Vec<[f64; 2]>,
    triangles: Vec<[u32; 3]>,
}

pub(super) fn piece_data(piece: &MeshPiece) -> PieceData {
    let document: J = serde_json::from_slice(&piece.gltf).unwrap();
    let uri = document["buffers"][0]["uri"].as_str().unwrap();
    let text = uri.split_once("base64,").unwrap().1;
    let mut bytes = Vec::new();
    let (mut acc, mut bits) = (0u32, 0);
    for c in text.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => break,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            bytes.push((acc >> bits) as u8);
        }
    }
    let view = |n: usize| {
        let v = &document["bufferViews"][n];
        let at = v["byteOffset"].as_u64().unwrap() as usize;
        &bytes[at..at + v["byteLength"].as_u64().unwrap() as usize]
    };
    let f = |c: &[u8], i: usize| f64::from(f32::from_le_bytes(c[i * 4..i * 4 + 4].try_into().unwrap()));
    let positions: Vec<[f64; 3]> = view(0)
        .chunks(12)
        .map(|c| [-f(c, 0) + piece.center[0], f(c, 1) + piece.center[1], -f(c, 2) + piece.center[2]])
        .collect();
    let normals: Vec<[f64; 3]> = view(1).chunks(12).map(|c| [-f(c, 0), f(c, 1), -f(c, 2)]).collect();
    let uvs: Vec<[f64; 2]> = view(2).chunks(8).map(|c| [f(c, 0), f(c, 1)]).collect();
    let indices: Vec<u32> = view(3).chunks(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
    PieceData { positions, normals, uvs, triangles: indices.chunks(3).map(|t| [t[0], t[1], t[2]]).collect() }
}

fn probe_triangles(piece: &MeshPiece) -> Vec<[[f64; 3]; 3]> {
    let d = piece_data(piece);
    d.triangles.iter().map(|t| t.map(|v| d.positions[v as usize])).collect()
}

fn dirichlet3(k: usize, n: usize) -> [f64; 3] {
    // Halton in bases 2, 3, 5: a low-discrepancy sequence in the unit cube.
    fn halton(mut i: u64, base: u64) -> f64 {
        let (mut f, mut r) = (1.0, 0.0);
        while i > 0 {
            f /= base as f64;
            r += f * (i % base) as f64;
            i /= base;
        }
        r
    }
    [halton((n + 1 + k) as u64, 2), halton((n + 1 + k) as u64, 3), halton((n + 1 + k) as u64, 5)]
}

fn dirichlet2(k: usize, n: usize) -> [f64; 2] {
    let d = dirichlet3(k, n);
    let (mut a, mut b) = (d[0], d[1]);
    if a + b > 1.0 {
        a = 1.0 - a;
        b = 1.0 - b;
    }
    [a, b]
}

/// Trilinear density at a point in studs, between voxel centres (as
/// `map_mesh_checks`).
fn probe_density(terrain: &Terrain, p: [f64; 3], water: bool) -> f64 {
    let f = p.map(|c| c / VOXEL - 0.5);
    let b = f.map(|c| c.floor() as i64);
    let t = [0, 1, 2].map(|k| f[k] - b[k] as f64);
    let mut sum = 0.0;
    for d in 0..8 {
        let o = [d & 1, (d >> 1) & 1, (d >> 2) & 1];
        let w: f64 = (0..3).map(|k| if o[k] == 1 { t[k] } else { 1.0 - t[k] }).product();
        sum += w * terrain.density([0, 1, 2].map(|k| b[k] + o[k] as i64), water);
    }
    sum
}

/// Newton's root along a segment of the trilinear density (the isosurface
/// the source voxels define), `water` or solid.
fn probe_crossing(terrain: &Terrain, from: [f64; 3], to: [f64; 3], water: bool) -> Option<[f64; 3]> {
    let g = |p: [f64; 3]| probe_density(terrain, p, water) - 0.5;
    let (g0, g1) = (g(from), g(to));
    if (g0 < 0.0) == (g1 < 0.0) {
        return None;
    }
    let mut t = g0 / (g0 - g1);
    for _ in 0..10 {
        let p = [0, 1, 2].map(|k| from[k] + t * (to[k] - from[k]));
        let d = g(p);
        let h = 0.5;
        let grad = [0, 1, 2].map(|k| {
            let mut a = p;
            let mut b = p;
            a[k] -= h;
            b[k] += h;
            (g(b) - g(a)) / (2.0 * h)
        });
        let gg = dot3(grad, grad);
        if gg < 1e-12 {
            break;
        }
        t -= (d / gg) / VOXEL.max(1.0);
        t = t.clamp(0.0, 1.0);
    }
    Some([0, 1, 2].map(|k| from[k] + t * (to[k] - from[k])))
}

/// The true vertex the surface nets cell vertex stands for: the same average
/// of edge crossings the converter makes (`cell_vertex`), but with the
/// crossings interpolated by the **trilinear** density along each edge rather
/// than linearly between the two end voxels.
fn probe_cell_crossings(terrain: &Terrain, cell: [i64; 3], water: bool) -> Vec<[f64; 3]> {
    let corner = |i: usize| [cell[0] + (i & 1) as i64, cell[1] + ((i >> 1) & 1) as i64, cell[2] + ((i >> 2) & 1) as i64];
    let at = |c: [i64; 3]| c.map(|v| (v as f64 + 0.5) * VOXEL);
    let mut out = Vec::new();
    for i in 0..8 {
        for bit in [1usize, 2, 4] {
            let j = i | bit;
            if j == i {
                continue;
            }
            let (a, b) = (at(corner(i)), at(corner(j)));
            let (d0, d1) = (probe_density(terrain, a, water), probe_density(terrain, b, water));
            if (d0 >= 0.5) == (d1 >= 0.5) {
                continue;
            }
            // Newton on the trilinear field along the edge, which is linear
            // there (the edge runs along one axis through two voxel centres).
            let t = if d1 == d0 { 0.5 } else { ((0.5 - d0) / (d1 - d0)).clamp(0.0, 1.0) };
            out.push([0, 1, 2].map(|k| a[k] + t * (b[k] - a[k])));
        }
    }
    out
}

fn dist_point_triangle(p: [f64; 3], t: [[f64; 3]; 3]) -> f64 {
    // Closest point on a triangle (Ericson, Real-Time Collision Detection).
    let [a, b, c] = t;
    let (ab, ac, ap) = (sub(b, a), sub(c, a), sub(p, a));
    let (d1, d2) = (dot3(ab, ap), dot3(ac, ap));
    if d1 <= 0.0 && d2 <= 0.0 {
        return dot3(ap, ap).sqrt();
    }
    let bp = sub(p, b);
    let (d3, d4) = (dot3(ab, bp), dot3(ac, bp));
    if d3 >= 0.0 && d4 <= d3 {
        return dot3(bp, bp).sqrt();
    }
    let vc = d1 * d4 - d3 * d2;
    if vc <= 0.0 && d1 >= 0.0 && d3 <= 0.0 {
        let v = d1 / (d1 - d3);
        let q = [0, 1, 2].map(|k| a[k] + v * ab[k]);
        return dot3(sub(p, q), sub(p, q)).sqrt();
    }
    let cp = sub(p, c);
    let (d5, d6) = (dot3(ab, cp), dot3(ac, cp));
    if d6 >= 0.0 && d5 <= d6 {
        return dot3(cp, cp).sqrt();
    }
    let vb = d5 * d2 - d1 * d6;
    if vb <= 0.0 && d2 >= 0.0 && d6 <= 0.0 {
        let w = d2 / (d2 - d6);
        let q = [0, 1, 2].map(|k| a[k] + w * ac[k]);
        return dot3(sub(p, q), sub(p, q)).sqrt();
    }
    let va = d3 * d6 - d5 * d4;
    if va <= 0.0 && (d4 - d3) >= 0.0 && (d5 - d6) >= 0.0 {
        let w = (d4 - d3) / ((d4 - d3) + (d5 - d6));
        let q = [0, 1, 2].map(|k| b[k] + w * (c[k] - b[k]));
        return dot3(sub(p, q), sub(p, q)).sqrt();
    }
    let den = 1.0 / (va + vb + vc);
    let v = vb * den;
    let w = vc * den;
    let q = [0, 1, 2].map(|k| a[k] + ab[k] * v + ac[k] * w);
    dot3(sub(p, q), sub(p, q)).sqrt()
}

fn triangle_area(t: [[f64; 3]; 3]) -> f64 {
    let n = cross(sub(t[1], t[0]), sub(t[2], t[0]));
    dot3(n, n).sqrt() / 2.0
}

fn quantiles(sorted: &[f64], qs: &[f64]) -> Vec<String> {
    qs.iter()
        .map(|&q| {
            if sorted.is_empty() {
                return "n/a".into();
            }
            let i = (((sorted.len() - 1) as f64) * q).round() as usize;
            format!("{:.3}", sorted[i])
        })
        .collect()
}

/// 1. Surface error between the decoded voxels' isosurface and the mesh as
/// uploaded (`Pieces::Wide`, `Textures::Roblox`), both ways: one-sided error
/// of the mesh (each triangle's samples' distance to the true isosurface,
/// area-weighted), one-sided error of the true surface (each voxel-cell
/// crossing point's distance to the nearest uploaded triangle), and the
/// symmetric nearest-surface distance between corresponding points. Overall
/// and by chunk (`CHUNK` voxels a side; Roblox's chunk is 32).
#[test]
#[ignore]
fn probe_surface_error() {
    let mut terrain = map_voxels();
    terrain.thicken();
    let pieces = terrain.meshes(layout());
    // Stain: cells whose crossings any solid piece vertex came from.
    let mut cells: Vec<[i64; 3]> = Vec::new();
    {
        let s = Surface::build(&terrain, false);
        cells.extend(s.vertices.keys().copied());
    }
    cells.sort_unstable();
    cells.dedup();
    let water_cells = {
        let s = Surface::build(&terrain, true);
        let mut c: Vec<[i64; 3]> = s.vertices.keys().copied().collect();
        c.sort_unstable();
        c.dedup();
        c
    };
    // Solid pieces (not water) and their triangles, sampled.
    let solid: Vec<(usize, [[f64; 3]; 3])> = pieces
        .iter()
        .enumerate()
        .filter(|(_, p)| p.material != WATER)
        .flat_map(|(n, p)| probe_triangles(p).into_iter().map(move |t| (n, t)))
        .collect();
    println!("\n== 1. SURFACE ERROR (voxels -> mesh) ==");
    println!("{} solid triangles, {} solid cell vertices, {} water cell vertices", solid.len(), cells.len(), water_cells.len());
    // One-sided mesh -> isosurface.
    let t_terrain = &terrain;
    let sampled: Vec<(f64, f64, [f64; 3], usize)> = solid
        .par_iter()
        .flat_map_iter(|&(n, t)| {
            let area = triangle_area(t);
            let count = (area / 1.0).ceil().max(1.0) as usize; // one sample a square stud
            (0..count)
                .map(move |i| {
                    let [a, b] = dirichlet2(i, count);
                    let p = [0, 1, 2].map(|k| t[0][k] + a * (t[1][k] - t[0][k]) + b * (t[2][k] - t[0][k]));
                    let near = unit(cross(sub(t[1], t[0]), sub(t[2], t[0])));
                    let crossing = probe_crossing(t_terrain, [0, 1, 2].map(|k| p[k] + near[k] * 2.0), [0, 1, 2].map(|k| p[k] - near[k] * 2.0), false);
                    let d = crossing.map_or(4.0, |q| dot3(sub(p, q), sub(p, q)).sqrt());
                    (d, area / count as f64, p, n)
                })
                .collect::<Vec<_>>()
        })
        .collect();
    let mut d: Vec<f64> = sampled.iter().map(|s| s.0).collect();
    let total_area: f64 = sampled.iter().map(|s| s.1).sum();
    let rms = (sampled.iter().map(|s| s.1 * s.0 * s.0).sum::<f64>() / total_area).sqrt();
    let mean = sampled.iter().map(|s| s.1 * s.0).sum::<f64>() / total_area;
    d.sort_by(f64::total_cmp);
    println!(
        "mesh -> isosurface: {} face samples over {:.0} sq studs; mean {mean:.4}, RMS {rms:.4}, max {:.4}; p50 p90 p99 p99.9 {}",
        d.len(),
        total_area,
        d.last().copied().unwrap_or(0.0),
        quantiles(&d, &[0.5, 0.9, 0.99, 0.999]).join(" ")
    );
    let mut range = [0.0f64; 4];
    let mut worst: Vec<_> = sampled.iter().filter(|s| s.0 > 0.0).collect();
    worst.sort_by(|a, b| b.0.total_cmp(&a.0));
    for s in worst.iter().take(12) {
        println!("  worst triangle point [{:.2}, {:.2}, {:.2}] in piece {}: {:.3} studs to the isosurface", s.2[0], s.2[1], s.2[2], s.3, s.0);
    }
    range[0] = d.last().copied().unwrap_or(0.0);
    // One-sided isosurface -> mesh: each crossing point to the nearest
    // uploaded triangle (its cell's quad neighbourhood, searched as the cell).
    let points: Vec<([f64; 3], [i64; 3])> = cells
        .par_iter()
        .flat_map_iter(|&cell| probe_cell_crossings(&terrain, cell, false).into_iter().map(move |p| (p, cell)).collect::<Vec<_>>())
        .collect();
    let tris_by_cell: HashMap<[i64; 3], Vec<[[f64; 3]; 3]>> = {
        // A triangle touches the cells of its corners' cells (2x2x2 each within
        // a voxel): bucket each triangle under every cell within one voxel of
        // its bounding box, which covers any triangle drawn from its corners.
        let mut m: HashMap<[i64; 3], Vec<[[f64; 3]; 3]>> = HashMap::new();
        for &(_, t) in &solid {
            let lo = [0, 1, 2].map(|k| (t.iter().map(|p| p[k]).fold(f64::MAX, f64::min) / VOXEL - 0.5).floor() as i64);
            let hi = [0, 1, 2].map(|k| (t.iter().map(|p| p[k]).fold(f64::MIN, f64::max) / VOXEL - 0.5).ceil() as i64);
            for x in lo[0]..=hi[0] {
                for y in lo[1]..=hi[1] {
                    for z in lo[2]..=hi[2] {
                        m.entry([x, y, z]).or_default().push(t);
                    }
                }
            }
        }
        m
    };
    let back: Vec<(f64, [f64; 3], f64)> = points
        .par_iter()
        .map(|(p, cell)| {
            // The nearest triangle among those around the cell, and among
            // those of the 27 cells around it.
            let mut best = f64::MAX;
            for dx in -1..=1 {
                for dy in -1..=1 {
                    for dz in -1..=1 {
                        if let Some(list) = tris_by_cell.get(&[cell[0] + dx, cell[1] + dy, cell[2] + dz]) {
                            for t in list {
                                best = best.min(dist_point_triangle(*p, *t));
                            }
                        }
                    }
                }
            }
            (best.min(4.0), *p, 0.0)
        })
        .collect();
    let mut b: Vec<f64> = back.iter().map(|x| x.0).collect();
    let brms = (b.iter().map(|x| x * x).sum::<f64>() / b.len() as f64).sqrt();
    let bmean = b.iter().sum::<f64>() / b.len() as f64;
    b.sort_by(f64::total_cmp);
    println!(
        "isosurface -> mesh: {} cell crossing points; mean {bmean:.4}, RMS {brms:.4}, max {:.4}; p50 p90 p99 p99.9 {}",
        b.len(),
        b.last().copied().unwrap_or(0.0),
        quantiles(&b, &[0.5, 0.9, 0.99, 0.999]).join(" ")
    );
    let mut worstb: Vec<_> = back.iter().filter(|x| x.0 > 0.0).collect();
    worstb.sort_by(|a, b| b.0.total_cmp(&a.0));
    for s in worstb.iter().take(12) {
        println!("  worst isosurface point [{:.2}, {:.2}, {:.2}] (cell {:?}): {:.3} studs to the mesh", s.1[0], s.1[1], s.1[2], (s.1.map(|c| (c / VOXEL).floor() as i64)), s.0);
    }
    // The net of both: the larger of the two, per sample (a rough symmetric
    // figure: Roblox's own surface is between the two too).
    println!("(one-sided max {:.3} / {:.3} studs)", range[0], b.last().copied().unwrap_or(0.0));
    // By chunk.
    let side = 32i64; // Roblox chunk, voxels
    let mut by: HashMap<[i64; 3], (Vec<f64>, Vec<f64>, Vec<f64>)> = HashMap::new();
    for s in &sampled {
        let k = s.2.map(|c| (c / VOXEL).floor() as i64 / side);
        let e = by.entry(k).or_default();
        e.0.push(s.0);
        e.1.push(s.1);
        e.2.push(s.0 * s.0 * s.1);
    }
    let mut rows: Vec<([i64; 3], f64, f64, f64, usize)> = by
        .into_iter()
        .map(|(k, (d, a, w))| {
            let area: f64 = a.iter().sum();
            let rms = (w.iter().sum::<f64>() / area).sqrt();
            let mean = d.iter().zip(&a).map(|(x, y)| x * y).sum::<f64>() / area;
            (k, rms, mean, d.iter().copied().fold(0.0, f64::max), d.len())
        })
        .collect();
    rows.sort_by(|a, b| b.1.total_cmp(&a.1));
    println!("by {} chunk (mesh -> isosurface), worst first:", side * 4);
    for (k, rms, mean, max, n) in rows.iter().take(10) {
        println!(
            "  chunk x {}..{} z {}..{} y {}..{}: RMS {rms:.3}, mean {mean:.3}, max {max:.3}, {n} samples",
            k[0] * side * 4,
            (k[0] + 1) * side * 4,
            k[2] * side * 4,
            (k[2] + 1) * side * 4,
            k[1] * side * 4,
            (k[1] + 1) * side * 4
        );
    }
    let mut srms: Vec<f64> = rows.iter().map(|r| r.1).collect();
    srms.sort_by(f64::total_cmp);
    println!("chunks: {} ({} with area); chunk RMS median 90% max: {}", rows.len(), rows.iter().filter(|r| r.4 > 0).count(), quantiles(&srms, &[0.5, 0.9, 1.0]).join(" "));
    // By piece.
    let mut byp: HashMap<usize, ([i64; 3], f64, f64, std::ops::RangeInclusive<f64>, f64, usize)> = HashMap::new();
    for s in &sampled {
        let e = byp.entry(s.3).or_insert((s.2.map(|c| c as i64), 0.0, 0.0, f64::MAX..=0.0, 0.0, 0));
        e.1 += s.0 * s.0 * s.1;
        e.2 += s.1;
        e.0 = [0, 1, 2].map(|k| if s.2[k] < e.0[k] as f64 { s.2[k] as i64 } else if s.2[k] > e.0[k] as f64 { s.2[k] as i64 } else { e.0[k] });
        if s.0 > *e.3.end() {
            e.3 = f64::MIN..=s.0;
        }
        e.5 += 1;
    }
    let mut rp: Vec<(usize, f64, f64)> = byp.iter().map(|(n, e)| (*n, (e.1 / e.2).sqrt(), *e.3.end())).collect();
    rp.sort_by(|a, b| b.1.total_cmp(&a.1));
    println!("pieces: worst RMS first (top 8):");
    for (n, rms, max) in rp.iter().take(8) {
        let p = &pieces[*n];
        println!(
            "  piece {n} (material {} {}) {:.0?} size {:.0?}: RMS {rms:.3}, max {max:.3}",
            p.material,
            MATERIALS.get(usize::from(p.material)).unwrap_or(&"?"),
            p.center,
            p.size
        );
    }
    // Material of the same samples is measured in probe_materials.

    // Water, for section 4.
    let wmesh: Vec<[[f64; 3]; 3]> = pieces.iter().filter(|p| p.material == WATER).flat_map(probe_triangles).collect();
    let wsoup = Soup::new(wmesh.clone());
    let wpoints: Vec<[f64; 3]> = water_cells.iter().flat_map(|&c| probe_cell_crossings(&terrain, c, true)).collect();
    let wd: Vec<f64> = wpoints
        .par_iter()
        .map(|p| wsoup.first_index(*p, [0.0, -1.0, 0.0], 8.0).or_else(|| wsoup.first_index(*p, [0.0, 1.0, 0.0], 8.0)).map_or(8.0, |(t, _)| t))
        .collect();
    let mut wds = wd.clone();
    wds.sort_by(f64::total_cmp);
    println!(
        "water: {} isosurface points over {} water triangles: distance to the water mesh mean {:.3}, p50 p90 p99 max {}",
        wds.len(),
        wmesh.len(),
        wds.iter().sum::<f64>() / wds.len().max(1) as f64,
        quantiles(&wds, &[0.5, 0.9, 0.99, 1.0]).join(" ")
    );
}

/// 2. Material accuracy: each uploaded triangle's material against the
/// source voxels' material at that point (the cell it lies in, `cell_material`
/// for solid / water), the vote of the converters' own rules, and any
/// systematic swap between two materials.
#[test]
#[ignore]
fn probe_materials() {
    let mut terrain = map_voxels();
    terrain.thicken();
    let pieces = terrain.meshes(layout());
    let names = |m: u8| MATERIALS.get(usize::from(m)).copied().unwrap_or("?");
    println!("\n== 2. MATERIALS ==");
    for (label, water) in [("solid", false), ("water", true)] {
        let tris: Vec<(usize, u8, [[f64; 3]; 3])> = pieces
            .iter()
            .enumerate()
            .filter(|(_, p)| (p.material == WATER) == water)
            .flat_map(|(n, p)| probe_triangles(p).into_iter().map(move |t| (n, p.material, t)))
            .collect();
        if tris.is_empty() {
            continue;
        }
        // Ground truth at a point: the material of the voxel the point is
        // in (nearest voxel), which for a surface point is the solid one
        // just inside; and by `cell_material` of the cell the point is in.
        let truth = |p: [f64; 3]| -> Vec<u8> {
            let v = p.map(|c| (c / VOXEL).floor() as i64);
            let mut out = Vec::new();
            // The solid voxel around the point: any of the 8 around it that
            // is solid (the surface sits between the solid and air).
            let mut scored: HashMap<u8, f64> = HashMap::new();
            for i in 0..8 {
                let vv = [v[0] + (i & 1) as i64, v[1] + ((i >> 1) & 1) as i64, v[2] + ((i >> 2) & 1) as i64];
                let (m, o) = terrain.voxel(vv);
                if m == AIR || (m == WATER) != water {
                    continue;
                }
                *scored.entry(m).or_default() += f64::from(o) / 255.0;
            }
            // Ties: the material with the most occupancy, else the one of the
            // voxel centre nearest the point (the surface's side).
            let mut list: Vec<(u8, f64)> = scored.into_iter().collect();
            list.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
            out.extend(list.into_iter().map(|(m, _)| m));
            out
        };
        let results: Vec<(u8, Vec<u8>, [f64; 3], f64)> = tris
            .par_iter()
            .map(|&(_, mat, t)| {
                let c = [0, 1, 2].map(|k| (t[0][k] + t[1][k] + t[2][k]) / 3.0);
                (mat, truth(c), c, triangle_area(t))
            })
            .collect();
        let mut n = 0usize;
        let mut ok = 0usize;
        let mut ok_area = 0.0;
        let mut area = 0.0;
        let mut confusion: HashMap<(u8, u8), usize> = HashMap::new();
        let mut bad: Vec<(f64, u8, Vec<u8>, [f64; 3])> = Vec::new();
        for (mat, ts, c, a) in &results {
            n += 1;
            area += a;
            let hit = ts.first() == Some(mat);
            if hit {
                ok += 1;
                ok_area += a;
            } else {
                let t = *ts.first().unwrap_or(&AIR);
                *confusion.entry((*mat, t)).or_default() += 1;
                if ts.is_empty() {
                    // No source voxel at all near the triangle (out over air).
                    *confusion.entry((*mat, 254)).or_default() += 1;
                }
                bad.push((*a, *mat, ts.clone(), *c));
            }
        }
        // Converted cells: is the actual material the top vote?
        println!(
            "{label}: {n} triangles, {ok} ({:.2}%) agree with the source voxel at their centre; by area {:.2}%",
            ok as f64 * 100.0 / n as f64,
            ok_area * 100.0 / area
        );
        let mut cf: Vec<((u8, u8), usize)> = confusion.into_iter().collect();
        cf.sort_by(|a, b| b.1.cmp(&a.1));
        for ((have, want), count) in cf.iter().take(15) {
            println!(
                "  {:.2}% {} shown where the source is {} ({})",
                *count as f64 * 100.0 / n as f64,
                names(*have),
                if *want == 254 { "no voxel (air)" } else { names(*want) },
                count
            );
        }
        bad.sort_by(|a, b| b.0.total_cmp(&a.0));
        for (a, have, want, c) in bad.iter().rev().take(8) {
            println!(
                "  worst (area {a:.2}) at [{:.1}, {:.1}, {:.1}]: {} where the source around is {:?}",
                c[0],
                c[1],
                c[2],
                names(*have),
                want.iter().map(|m| names(*m)).collect::<Vec<_>>()
            );
        }
    }
    // How often the quad vote (`cell_material`, most of the corners'
    // occupancy) names a material other than the quad was made for, and how
    // often the quad shows a material other than the corners' vote after
    // `smooth_materials`: the share of the drawn surface the two rules move.
    let s = Surface::build(&terrain, false);
    let mut moved_by_edges = 0usize;
    let mut moved_by_smoothing = 0usize;
    let mut total = 0usize;
    for q in &s.quads {
        total += 1;
        let votes = q.cells.map(|c| cell_material(&terrain, c, false));
        let count = |m: u8| votes.iter().filter(|&&v| v == m).count();
        let best = votes.iter().copied().max_by_key(|&m| count(m)).unwrap();
        if best != q.material {
            moved_by_edges += 1;
        }
        if best != q.material && count(best) >= 2 {
            moved_by_smoothing += 1; // (the vote itself takes >= 2; smoothing adds more)
        }
    }
    println!("quads whose cell vote names another material than the quad shows: {moved_by_edges} of {total} ({:.2}%)", moved_by_edges as f64 * 100.0 / total as f64);
    let _ = moved_by_smoothing;
}

/// 3. Texture and UV continuity: seams at piece boundaries (repeated totalling
/// every shared edge's UVs along the edge, and the change across the edge), UV
/// stretch on steep ground and cliffs (texels per stud), and painted vs tiled.
#[test]
#[ignore]
fn probe_uvs() {
    let mut terrain = map_voxels();
    terrain.thicken();
    for layout_name in ["wide", "small"] {
        let layout = if layout_name == "small" { Pieces::Small } else { Pieces::Wide };
        let pieces = terrain.meshes(layout);
        let data: Vec<(u8, PieceData)> = pieces.iter().map(|p| (p.material, piece_data(p))).collect();
        // Every triangle with its piece, material and area.
        struct Tri {
            m: u8,
            t: [[f64; 3]; 3],
            uv: [[f64; 2]; 3],
            area: f64,
            up: f64,
        }
        let tris: Vec<Tri> = data
            .iter()
            .flat_map(|(m, d)| {
                d.triangles.iter().map(move |t| {
                    let w = t.map(|v| d.positions[v as usize]);
                    let n = unit(cross(sub(w[1], w[0]), sub(w[2], w[0])));
                    Tri { m: *m, t: w, uv: t.map(|v| d.uvs[v as usize]), area: triangle_area(w), up: n[1].abs() }
                })
            })
            .collect();
        println!("\n== 3. UV / TEXTURE ({layout_name} layout) ==");
        // Texels per stud: the longest of a triangle's edges' UV length over
        // its stud length, times 512 px a repeat over 16 studs a repeat.
        let rgba = |m: u8| -> (&'static str, f64) {
            match m {
                2 | 19 => ("Grass", 512.0 * terrain.texture_studs(m) / TEXTURE_STUDS),
                _ => ("", 512.0 * terrain.texture_studs(m) / TEXTURE_STUDS),
            }
        };
        let _ = rgba;
        let mut by_slope = [[0usize; 8]; 6];
    let mut dx_slope = [[0usize; 8]; 6];
    let mut biggest: usize = 0;
        let slopes = [0.0, 20.0, 40.0, 60.0, 75.0];
        let mut worst: Vec<(f64, [f64; 3], f64, u8)> = Vec::new();
        for tri in &tris {
            if tri.area < 1e-6 {
                continue;
            }
            let angle = tri.up.clamp(-1.0, 1.0).acos().to_degrees();
            let b = slopes.iter().rposition(|&s| angle >= s).unwrap();
            // Longest edge's UV stretch, and the mean of the three.
            let mut best = 0.0f64;
            for k in 0..3 {
                let (p0, p1) = (tri.t[k], tri.t[(k + 1) % 3]);
                let (u0, u1) = (tri.uv[k], tri.uv[(k + 1) % 3]);
                let studs = (0..3).map(|i| (p1[i] - p0[i]).powi(2)).sum::<f64>().sqrt();
                let uv = (u1[0] - u0[0]).hypot(u1[1] - u0[1]);
                if studs > 0.01 {
                    best = best.max(uv / studs);
                }
            }
            let px = best * 512.0 / TEXTURE_STUDS.max(1.0) * 16.0 / 16.0;
            let _ = px;
            let texels = best * 512.0 / terrain.texture_studs(tri.m); // texels a stud (1 repeat a material's studs, 512 px)
            let dx = (0..3)
                .map(|k| {
                    let (p0, p1) = (tri.t[k], tri.t[(k + 1) % 3]);
                    let (u0, u1) = (tri.uv[k], tri.uv[(k + 1) % 3]);
                    let studs = (0..3).map(|i| (p1[i] - p0[i]).powi(2)).sum::<f64>().sqrt();
                    if studs > 0.01 {
                        (u1[0] - u0[0]).hypot(u1[1] - u0[1]) / studs * 512.0 / terrain.texture_studs(tri.m)
                    } else {
                        0.0
                    }
                })
                .fold(f64::MIN, f64::max);
            let s = &mut by_slope[b];
            s[0] += 1;
            let d = &mut dx_slope[b];
            d[0] += 1;
            let dc = if dx > 10.0 { 7 } else if dx > 3.0 { 6 } else if dx > 1.5 { 5 } else if dx > 1.1 { 4 } else if dx > 0.9 { 3 } else if dx > 0.6 { 2 } else { 1 };
            d[dc] += 1;
            let c = if texels > 10.0 { 6 } else if texels > 3.0 { 5 } else if texels > 1.5 { 4 } else if texels > 1.1 { 3 } else if texels > 0.9 { 2 } else if texels > 0.6 { 1 } else { 0 };
            s[1 + c] += 1;
            let centre = [0, 1, 2].map(|k| (tri.t[0][k] + tri.t[1][k] + tri.t[2][k]) / 3.0);
            worst.push((texels, centre, angle, tri.m));
            biggest = biggest.max(0);
        }
        println!("texels a stud (longest edge's UV length over its stud length; about 1.00 is nothing stretched, above 1.41 a texel is stretched into a line at 45°)");
        println!("{:>6} {:>8} {:>10} {:>10} {:>10} {:>10} {:>10} {:>10}", "slope", "tris", "<0.6", "0.6-0.9", "0.9-1.1", "1.1-1.5", "1.5-3", "3+");
        for (b, s) in by_slope.iter().enumerate() {
            if s[0] == 0 {
                continue;
            }
            let pct = |v: usize| v as f64 * 100.0 / s[0] as f64;
            println!(
                "{:>3}-{:<3} {:>8} {:>9.1}% {:>9.1}% {:>9.1}% {:>9.1}% {:>9.1}% {:>9.1}%",
                slopes[b],
                slopes.get(b + 1).map_or(90, |&x| x as u32),
                s[0],
                pct(s[1]),
                pct(s[2]),
                pct(s[3]),
                pct(s[4]),
                pct(s[5]),
                pct(s[6])
            );
        }
        println!("by the piece's projection axis (UV length over true 3D edge length; 1.00 = no stretch, sin(slope) when projected wrong)");
        println!("{:>6} {:>8} {:>28} {:>28}", "slope", "tris", "worst edge <1.1 / <3 / 3+", "mean edge <0.9 / <1.1 / 1.1+");
        for (b, d) in dx_slope.iter().enumerate() {
            if d[0] == 0 {
                continue;
            }
            let pct = |v: usize| v as f64 * 100.0 / d[0] as f64;
            println!(
                "{:>3}-{:<3} {:>8} {:>9.1}% {:>9.1}% {:>9.1}%",
                slopes[b],
                slopes.get(b + 1).map_or(90, |&x| x as u32),
                d[0],
                pct(d[1] + d[2] + d[3] + d[4]),
                pct(d[5] + d[6]),
                pct(d[7])
            );
        }
        worst.sort_by(|a, b| b.0.total_cmp(&a.0));
        for (texels, c, angle, m) in worst.iter().take(6) {
            println!("  worst stretch {texels:.2} texels a stud ({angle:.0}° {:?}) at [{:.0}, {:.0}, {:.0}]", MATERIALS.get(usize::from(*m)).unwrap_or(&"?"), c[0], c[1], c[2]);
        }
        // Seams at piece boundaries: every edge shared by triangles of two
        // pieces; the UVs of its two ends from each side; how much the texture
        // repeats jump across (mod 1) and how much UV space the two sides
        // disagree by along the edge.
        let key = |p: [f64; 3]| p.map(|c| (c * 1000.0).round() as i64);
        let mut edges: HashMap<([i64; 3], [i64; 3]), Vec<(usize, [[f64; 2]; 2], u8)>> = HashMap::new();
        for (n, (m, d)) in data.iter().enumerate() {
            for t in &d.triangles {
                for k in 0..3 {
                    let (a, b) = (t[k], t[(k + 1) % 3]);
                    let (pa, pb) = (key(d.positions[a as usize]), key(d.positions[b as usize]));
                    let uv = [d.uvs[a as usize], d.uvs[b as usize]];
                    let (ua, ub) = if pa < pb { (uv[0], uv[1]) } else { (uv[1], uv[0]) };
                    edges.entry((pa.min(pb), pa.max(pb))).or_default().push((n, [ua, ub], *m));
                }
            }
        }
        let mut internal = 0;
        let mut cross = 0;
        let mut cross_material_change = 0;
        let mut uvmismatch: Vec<f64> = Vec::new();
        let mut bad_edges: Vec<([i64; 3], [i64; 3], f64, u8, u8)> = Vec::new();
        for ((a, b), list) in &edges {
            let first = list[0].0;
            let mut pieces: Vec<usize> = list.iter().map(|x| x.0).collect();
            pieces.sort_unstable();
            pieces.dedup();
            if list.len() < 2 {
                let _ = a;
                continue;
            }
            if pieces.len() == 1 {
                internal += 1;
                continue;
            }
            cross += 1;
            let m0 = list[0].2;
            let m1 = list.iter().map(|x| x.2).find(|&m| m != m0);
            if m1.is_some() {
                cross_material_change += 1;
            }
            // UV disagreement: the two sides' uv for the same end.
            let (u0a, u1a) = (list[0].1[0], list[0].1[1]);
            let other = list.iter().find(|x| x.0 != first).unwrap();
            let (u0b, u1b) = (other.1[0], other.1[1]);
            let du = [(u0b[0] - u0a[0]).rem_euclid(1.0), (u0b[1] - u0a[1]).rem_euclid(1.0)];
            let dv = [(u1b[0] - u1a[0]).rem_euclid(1.0), (u1b[1] - u1a[1]).rem_euclid(1.0)];
            let w = du[0].min(1.0 - du[0]).hypot(du[1].min(1.0 - du[1])).max(dv[0].min(1.0 - dv[0]).hypot(dv[1].min(1.0 - dv[1])));
            uvmismatch.push(w);
            if w * TEXTURE_STUDS > 0.5 && (m1.is_none() || m1 == Some(m0)) {
                bad_edges.push((*a, *b, w * TEXTURE_STUDS, m0, m1.unwrap_or(m0)));
            }
        }
        uvmismatch.sort_by(f64::total_cmp);
        println!(
            "piece seams: {cross} edges shared by two pieces ({cross_material_change} between materials), {internal} inside one; texture jump across a same-material seam (wrapped UV difference, studs): p50 p90 p99 max {}; over half a stud: {}",
            quantiles(&uvmismatch, &[0.5, 0.9, 0.99, 1.0]).join(" "),
            bad_edges.len()
        );
        bad_edges.sort_by(|a, b| b.2.total_cmp(&a.2));
        for (a, b, w, m0, m1) in bad_edges.iter().take(6) {
            println!(
                "  seam jump {w:.2} studs at [{:.1}, {:.1}, {:.1}]-[{:.1}, {:.1}, {:.1}] {} / {}",
                a[0] as f64 / 1000.0,
                a[1] as f64 / 1000.0,
                a[2] as f64 / 1000.0,
                b[0] as f64 / 1000.0,
                b[1] as f64 / 1000.0,
                b[2] as f64 / 1000.0,
                MATERIALS.get(usize::from(*m0)).unwrap_or(&"?"),
                MATERIALS.get(usize::from(*m1)).unwrap_or(&"?")
            );
        }
    }
    // Painted vs tiled: in the painted texturing, the share of ground that
    // is painted, the stretch where painted ground is steep, and how
    // different the painted colour is from the tiled colour at the border.
    let pieces = terrain.shapes(layout(), Default::default(), Textures::Painted).0;
    let baked: Vec<&MeshPiece> = pieces.iter().filter(|p| p.texture.is_some()).collect();
    let tiled_ground: Vec<&MeshPiece> = pieces.iter().filter(|p| p.texture.is_none() && p.material != WATER).collect();
    let baked_tris: usize = baked.iter().map(|p| p.triangles).sum();
    println!("\npainted texturing: {} baked pieces ({baked_tris} triangles), {} tiled pieces", baked.len(), tiled_ground.len());
    let mut steeps: Vec<(f64, [f64; 3])> = Vec::new();
    for p in &baked {
        let d = piece_data(p);
        for t in &d.triangles {
            let w = t.map(|v| d.positions[v as usize]);
            let n = unit(cross(sub(w[1], w[0]), sub(w[2], w[0])));
            let angle = n[1].abs().clamp(-1.0, 1.0).acos().to_degrees();
            if angle > 60.0 {
                steeps.push((angle, [0, 1, 2].map(|k| (w[0][k] + w[1][k] + w[2][k]) / 3.0)));
            }
        }
    }
    steeps.sort_by(|a, b| b.0.total_cmp(&a.0));
    println!("painted triangles steeper than 60°: {} (of {baked_tris}); steepest {:.1}° at [{:.0}, {:.0}, {:.0}]", steeps.len(), steeps.first().map_or(0.0, |s| s.0), steeps.first().map_or(0.0, |s| s.1[0]), steeps.first().map_or(0.0, |s| s.1[1]), steeps.first().map_or(0.0, |s| s.1[2]));
    let res = |png: &[u8]| {
        let (w, h, _) = read_png(png);
        (w, h)
    };
    let mut px_per_stud: Vec<(f64, [f64; 3])> = Vec::new();
    for p in &baked {
        let (w, h) = res(p.texture.as_ref().unwrap());
        let s = (p.size[0].max(1.0) / w as f64).max(p.size[2].max(1.0) / h as f64);
        px_per_stud.push((1.0 / s, p.center));
    }
    px_per_stud.sort_by(|a, b| a.0.total_cmp(&b.0));
    println!("painted resolution: {:.2} to {:.2} px a stud (pieces at most {:.0} studs)", px_per_stud.first().map_or(0.0, |x| x.0), px_per_stud.last().map_or(0.0, |x| x.0), baked.iter().map(|p| p.size[0].max(p.size[2])).fold(0.0, f64::max));
}

/// 4. Water: the drawn water surface's height against Roblox's (every water
/// voxel all full: the client overwrites a water volume to `1 - 0.8 *
/// occupancy` of a voxel), against the converter's (occupancy as stored,
/// half-full threshold), flatness, and what the part row sets.
#[test]
#[ignore]
fn probe_water() {
    let mut terrain = map_voxels();
    terrain.thicken();
    let pieces = terrain.meshes(layout());
    println!("\n== 4. WATER ==");
    let water: Vec<&MeshPiece> = pieces.iter().filter(|p| p.material == WATER).collect();
    let tris: usize = water.iter().map(|p| p.triangles).sum();
    for p in &water {
        let row = p.row("mesh", "tex", 1);
        println!(
            "  piece at {:.0?} size {:.0?}: {:?}/{:?}, colour {:?} ({}), transparency {:?}, cancollide {:?}, castshadow {:?}, texture {:?}",
            p.center, p.size, row[0], row[5], row[4], terrain.color(p.material).iter().map(|c| (c * 255.0).round() as u8).collect::<Vec<_>>().iter().map(|c| format!("{c}")).collect::<Vec<_>>().join(","), row[6], row[9], row[10], row[11][3]
        );
    }
    println!("{} water pieces, {tris} triangles", water.len());
    let wmesh: Vec<[[f64; 3]; 3]> = water.iter().flat_map(|p| probe_triangles(p)).collect();
    let soup = Soup::new(wmesh);
    // The source water: each column's water, and the top of it.
    let side = terrain.side;
    let mut tops: HashMap<[i64; 2], f64> = HashMap::new();
    let mut count = 0;
    let mut partial = 0;
    for (position, (materials, occupancy)) in &terrain.chunks {
        for y in 0..side {
            for z in 0..side {
                for x in 0..side {
                    let i = (x + side * (z + side * y)) as usize;
                    if materials[i] != WATER || occupancy[i] == 0 {
                        continue;
                    }
                    count += 1;
                    if occupancy[i] != 255 {
                        partial += 1;
                    }
                    let column = [position[0] * side + x, position[2] * side + z];
                    let top = (position[1] * side + y + 1) as f64 * VOXEL;
                    tops.entry(column).and_modify(|t| *t = t.max(top)).or_insert(top);
                }
    }}}
    println!("{count} water voxels ({partial} not full); {} water columns", tops.len());
    let drawn = |c: [i64; 2], top: f64| -> Option<f64> {
        let (x, z) = ((c[0] as f64 + 0.5) * VOXEL, (c[1] as f64 + 0.5) * VOXEL);
        soup.first([x, top + 8.0, z], [0.0, -1.0, 0.0], 16.0).map(|(t, _)| top + 8.0 - t)
    };
    let mut vs_roblox: Vec<(f64, [i64; 2], f64, Option<f64>)> = tops.iter().map(|(c, &top)| (0.0, *c, top, drawn(*c, top))).collect();
    let mut errs: Vec<f64> = Vec::new();
    let mut none = 0;
    for e in &mut vs_roblox {
        match e.3 {
            Some(d) => {
                e.0 = d - e.2;
                errs.push(e.0);
            }
            None => none += 1,
        }
    }
    let mut abs: Vec<f64> = errs.iter().map(|x| x.abs()).collect();
    abs.sort_by(f64::total_cmp);
    println!(
        "drawn water top vs Roblox's (voxel's far side): {} of {} columns; |error| p50 p90 p99 max {}; none over the column: {none}",
        errs.len(),
        tops.len(),
        quantiles(&abs, &[0.5, 0.9, 0.99, 1.0]).join(" ")
    );
    println!("signed mean {:+.3} studs (negative: drawn below Roblox's water)", errs.iter().sum::<f64>() / errs.len().max(1) as f64);
    let mut hist = [0usize; 5];
    for x in &errs {
        let b = if x.abs() < 0.01 { 0 } else if x.abs() < 0.5 { 1 } else if x.abs() < 1.5 { 2 } else if x.abs() < 2.0 { 3 } else { 4 };
        hist[b] += 1;
    }
    println!("  exact (<0.01): {}, <0.5: {}, <1.5: {}, <2: {}, 2+: {}", hist[0], hist[1], hist[2], hist[3], hist[4]);
    // Per water body: each body's top, and the drawn surface's range over it.
    let mut bodies: HashMap<i64, Vec<f64>> = HashMap::new();
    for e in &vs_roblox {
        bodies.entry((e.2 * 100.0).round() as i64).or_default().push(e.0);
    }
    let mut b: Vec<(i64, Vec<f64>)> = bodies.into_iter().collect();
    b.sort_by_key(|x| x.0);
    println!("water by body top (columns, signed mean, |max|, none drawn):");
    for (t, list) in &b {
        let n = list.iter().filter(|x| x.is_finite()).count();
        let mean = list.iter().filter(|x| x.is_finite()).sum::<f64>() / n.max(1) as f64;
        let max = list.iter().filter(|x| x.is_finite()).fold(0.0f64, |a, x| a.max(x.abs()));
        println!("  top {:>6.1}: {:>5} columns, mean {mean:+.3}, max {max:.3}", *t as f64 / 100.0, list.len());
    }
    vs_roblox.sort_by(|a, b| a.0.abs().total_cmp(&b.0.abs()));
    for (d, c, top, drawn) in vs_roblox.iter().rev().take(8) {
        println!(
            "  worst: column voxel {c:?} ({},{} studs) Roblox top {top:.2}, drawn {} ({d:+.2})",
            c[0] * 4 + 2,
            c[1] * 4 + 2,
            drawn.map_or("none".into(), |d| format!("{d:.2}"))
        );
    }
    println!("map's water colour (MaterialColors) {:?}; water body colour in the row above", terrain.colors[1]);
    // The three water components and their side faces (the nets' sideways
    // water, 7/8 hidden in Roblox by the ground and the client's culling).
    let mut up = 0.0;
    let mut side_area = 0.0;
    let mut down = 0.0;
    let mut side_partial = 0.0;
    let s = Surface::build(&terrain, true);
    for q in &s.quads {
        let cells = q.cells.map(|c| s.vertices[&c]);
        let n = unit(cross(sub(cells[1], cells[0]), sub(cells[2], cells[0])));
        let a = triangle_area([cells[0], cells[1], cells[2]]) + triangle_area([cells[0], cells[2], cells[3]]);
        if n[1] > 0.7 {
            up += a;
        } else if n[1] < -0.7 {
            down += a;
        } else {
            side_area += a;
            // Below a partial voxel?
            let m = (0..4).map(|k| cells[k][1]).sum::<f64>() / 4.0;
            let v = (m / VOXEL - 0.5).floor() as i64;
            let (_, o) = terrain.voxel([q.cells[0][0], v, q.cells[0][2]]);
            if o < 128 {
                side_partial += a;
            }
        }
    }
    println!("water mesh: {up:.0} sq studs upward water, {side_area:.0} sideways ({side_partial:.0} of it beside partial voxels), {down:.0} downward water");
}

/// 5. Collision rows: what the probes measure by kind of collider (plate
/// top against the plate's own plane; voxel boxes' tops against the voxels),
/// and the gap/flush rates the repo's audits report.
#[test]
#[ignore]
fn probe_collision() {
    println!("\n== 5. COLLISION ==");
    let mut terrain = map_voxels();
    terrain.thicken();
    let (pieces, colliders) = terrain.shapes(layout(), Default::default(), textures());
    let solid: Vec<[[f64; 3]; 3]> = pieces.iter().filter(|p| p.material != WATER).flat_map(probe_triangles).collect();
    let drawn = Soup::new(solid.clone());
    let boxes: Vec<[[f64; 3]; 3]> = colliders.iter().flat_map(box_triangles).collect();
    let soup = Soup::new(boxes);
    let mut points: Vec<([f64; 3], [f64; 3])> = Vec::new();
    for t in &solid {
        let n = cross(sub(t[1], t[0]), sub(t[2], t[0]));
        let area = dot3(n, n).sqrt() / 2.0;
        let n = unit(n);
        if n[1].clamp(-1.0, 1.0).acos().to_degrees() >= 70.0 {
            continue;
        }
        let count = (area / 4.0).ceil() as usize;
        for i in 0..count {
            let [a, b] = {
                let d = dirichlet3(i, count);
                let (mut a, mut b) = (d[0], d[1]);
                if a + b > 1.0 {
                    a = 1.0 - a;
                    b = 1.0 - b;
                }
                [a, b]
            };
            points.push(([0, 1, 2].map(|k| t[0][k] + a * (t[1][k] - t[0][k]) + b * (t[2][k] - t[0][k])), n));
        }
    }
    let results: Vec<(f64, usize, f64)> = points
        .par_iter()
        .filter_map(|(p, n)| {
            if drawn.first([p[0], p[1] + 0.5, p[2]], [0.0, 1.0, 0.0], 400.0).is_some() {
                return None;
            }
            // A stud off walls.
            let wall = (0..8).any(|k| {
                let a = k as f64 * std::f64::consts::TAU / 8.0;
                drawn.first([p[0], p[1] + 1.0, p[2]], [a.cos(), 0.0, a.sin()], 1.0).is_some_and(|(_, n)| n[1].abs() < 0.2)
            });
            if wall {
                return None;
            }
            let mut from = [p[0], p[1] + 3.0, p[2]];
            let mut gone = 0.0;
            loop {
                match soup.first_index(from, [0.0, -1.0, 0.0], 7.0 - gone) {
                    None => return Some((0.0, 3, 0.0)),
                    Some((t, i)) => {
                        let hit = [p[0], p[1] + 3.0 - gone - t, p[2]];
                        gone += t + 1e-4;
                        from = [p[0], p[1] + 3.0 - gone, p[2]];
                        if box_holds(&colliders[i / 24], [hit[0], hit[1] + 0.01, hit[2]]) {
                            continue;
                        }
                        let gap = (3.0 - (gone - 1e-4)) * n[1];
                        let kind = if gap > 1.5 { 1 } else if gap < -1.5 { 2 } else { 0 };
                        return Some((gap, kind, gone));
                    }
                }
            }
        })
        .collect();
    let judged = results.len();
    let mut gaps: Vec<f64> = results.iter().map(|r| r.0).collect();
    gaps.sort_by(f64::total_cmp);
    let pct = |k: usize| results.iter().filter(|r| r.1 == k).count() as f64 * 100.0 / judged.max(1) as f64;
    println!(
        "{judged} walkable surface points (top ground, a stud off walls): flush (|gap| <= 1.5) {:.2}%, floating (collider over) {:.1}%, sunk (collider under) {:.1}%, none within 4 {:.1}%",
        pct(0),
        pct(1),
        pct(2),
        pct(3)
    );
    let q = |f: f64| gaps[((gaps.len() - 1).max(0) as f64 * f).round() as usize];
    println!(
        "gap (collider top minus drawn surface along the normal): p1 {:.2}, p25 {:.2}, median {:.2}, p75 {:.2}, p99 {:.2}, min {:.2}, max {:.2}",
        q(0.01),
        q(0.25),
        q(0.5),
        q(0.75),
        q(0.99),
        gaps.first().copied().unwrap_or(0.0),
        gaps.last().copied().unwrap_or(0.0)
    );
    let mut hist = [0usize; 9];
    for g in &gaps {
        let b = ((g + 4.0) / 1.0).floor().clamp(0.0, 8.0) as usize;
        hist[b] += 1;
    }
    println!("  histogram (studs, from -4): {hist:?}");
    let mut worst: Vec<(&[f64; 3], f64)> = points.iter().zip(&results).map(|(p, r)| (&p.0, r.0)).collect();
    worst.sort_by(|a, b| b.1.abs().total_cmp(&a.1.abs()));
    for (p, g) in worst.iter().take(10) {
        println!("  worst gap {g:+.2} at [{:.1}, {:.1}, {:.1}]", p[0], p[1], p[2]);
    }
}

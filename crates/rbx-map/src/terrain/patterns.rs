//! What each terrain material looks like up close: a pattern that shades its
//! colour (cobbles with mortar, brick rows, planks, rock cracks, grass
//! speckle, ...), for the tiling textures ([`super::texture_png`]) and the
//! ground painted from above ([`super::baked_piece`]) alike.
//!
//! Patterns are functions of the place (studs) and repeat every
//! `TEXTURE_STUDS`, so a tiling texture is one repeat of them and painted
//! ground shows the same pattern where it is. Detail finer than a couple of
//! pixels is left out (`blur`: studs per pixel), so painted ground at half a
//! stud a pixel doesn't turn into noise.

use super::{MATERIALS, TEXTURE_STUDS};
use std::f64::consts::TAU;

/// Colours brighter than this (0..1) ease off towards white.
const KNEE: f64 = 0.85;
/// Painted ground's colours are looked up this many studs off, by smooth
/// noise, so borders between materials wander instead of following the
/// 4-stud voxel grid.
const WANDER: f64 = 1.6;

/// Where to look up painted ground's colour for `(x, z)` studs (see
/// `WANDER`).
pub(super) fn wander(x: f64, z: f64) -> (f64, f64) {
    let (u, v) = ((x / TEXTURE_STUDS / 4.0).rem_euclid(1.0), (z / TEXTURE_STUDS / 4.0).rem_euclid(1.0));
    let n = |cells: usize, seed: u32| super::tiling_noise(u, v, cells, seed) * 2.0 - 1.0;
    (x + WANDER * (0.7 * n(16, 101) + 0.3 * n(48, 102)), z + WANDER * (0.7 * n(16, 103) + 0.3 * n(48, 104)))
}

/// How a material looks at a place: its colour times `tint` per channel,
/// then `glow` of the way to its brightest (cracked lava's cracks).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Look {
    pub tint: [f64; 3],
    pub glow: f64,
}

impl Look {
    fn shade(s: f64) -> Look {
        Look { tint: [s; 3], glow: 0.0 }
    }

    /// `color` (0..1) as it looks here. Highlights ease off towards white
    /// rather than cutting off (snow keeps its pattern).
    pub fn apply(&self, color: [f64; 3]) -> [f64; 3] {
        let top = color.iter().copied().fold(1e-6, f64::max);
        let bright = color.map(|c| (c / top).min(1.0));
        let ease = |c: f64| if c <= KNEE { c } else { KNEE + (1.0 - KNEE) * ((c - KNEE) / (1.0 - KNEE)).tanh() };
        [0, 1, 2].map(|k| ease((color[k] * self.tint[k]) * (1.0 - self.glow) + bright[k] * self.glow))
    }

    /// The average of `looks` by weight.
    pub fn blend(looks: &[(Look, f64)]) -> Look {
        let total: f64 = looks.iter().map(|l| l.1).sum::<f64>().max(1e-9);
        let mut out = Look { tint: [0.0; 3], glow: 0.0 };
        for (look, w) in looks {
            for k in 0..3 {
                out.tint[k] += look.tint[k] * w / total;
            }
            out.glow += look.glow * w / total;
        }
        out
    }
}

/// A hash of a lattice point to 0..1.
fn hash(i: i64, j: i64, seed: u32) -> f64 {
    let mut h = (i as u32) ^ (j as u32).wrapping_mul(0x9e37_79b9) ^ seed.wrapping_mul(0x85eb_ca6b);
    h ^= h >> 16;
    h = h.wrapping_mul(0x7feb_352d);
    h ^= h >> 15;
    h = h.wrapping_mul(0x846c_a68b);
    h ^= h >> 16;
    f64::from(h) / f64::from(u32::MAX)
}

/// The place in repeats (0..1 each way) and how blurred, for one material.
struct At {
    u: f64,
    v: f64,
    /// Studs per pixel.
    blur: f64,
    seed: u32,
}

impl At {
    /// How much of detail `studs` across to keep: none under two pixels,
    /// all from four.
    fn keep(&self, studs: f64) -> f64 {
        (studs / self.blur / 2.0 - 1.0).clamp(0.0, 1.0)
    }

    /// Smooth value noise, -1..1, on `cells` per repeat (see
    /// [`super::tiling_noise`]), faded out as it gets too fine to show. Fine
    /// noise (from `TURNED` cells) is on a grid turned 45° (u + v, v - u:
    /// it still repeats), or its cells line up into little squares.
    fn noise(&self, cells: usize, salt: u32) -> f64 {
        const TURNED: usize = 32;
        let studs = TEXTURE_STUDS / cells as f64 / if cells >= TURNED { std::f64::consts::SQRT_2 } else { 1.0 };
        let keep = self.keep(studs);
        if keep == 0.0 {
            return 0.0;
        }
        let (u, v) = if cells >= TURNED { ((self.u + self.v).rem_euclid(1.0), (self.v - self.u).rem_euclid(1.0)) } else { (self.u, self.v) };
        keep * (super::tiling_noise(u, v, cells, self.seed.wrapping_add(salt)) * 2.0 - 1.0)
    }

    /// Cracks along the middle values of noise on `cells` per repeat: 1 on
    /// them, fading to 0 `width` (of the noise's -1..1) away.
    fn cracks(&self, cells: usize, salt: u32, width: f64) -> f64 {
        let keep = self.keep(TEXTURE_STUDS / cells as f64 * width * 4.0);
        if keep == 0.0 {
            return 0.0;
        }
        let n = super::tiling_noise(self.u, self.v, cells, self.seed.wrapping_add(salt)) * 2.0 - 1.0;
        // Wobble the lines a little with finer noise.
        let wobble = 0.15 * (super::tiling_noise(self.u, self.v, cells * 4, self.seed.wrapping_add(salt + 1)) * 2.0 - 1.0);
        keep * (1.0 - ((n + wobble).abs() / width).min(1.0)).powi(2)
    }

    /// Stones on a grid of `cells` per repeat, jittered (tiling Voronoi):
    /// the nearest stone's id (0..1) and how far inside it this is (0 on its
    /// border, in cells).
    fn stones(&self, cells: usize, salt: u32) -> (f64, f64) {
        let n = cells as i64;
        let (x, y) = (self.u * cells as f64, self.v * cells as f64);
        let (i0, j0) = (x.floor() as i64, y.floor() as i64);
        let seed = self.seed.wrapping_add(salt);
        let mut near = [(f64::INFINITY, 0.0); 2];
        for dj in -1..=1 {
            for di in -1..=1 {
                let (i, j) = (i0 + di, j0 + dj);
                let (wi, wj) = (i.rem_euclid(n), j.rem_euclid(n));
                let px = i as f64 + 0.15 + 0.7 * hash(wi, wj, seed);
                let py = j as f64 + 0.15 + 0.7 * hash(wi, wj, seed ^ 0x5bd1_e995);
                let d = ((px - x).powi(2) + (py - y).powi(2)).sqrt();
                let id = hash(wi, wj, seed ^ 0x27d4_eb2f);
                if d < near[0].0 {
                    near = [(d, id), near[0]];
                } else if d < near[1].0 {
                    near[1] = (d, id);
                }
            }
        }
        (near[0].1, (near[1].0 - near[0].0) / 2.0)
    }

    /// Bricks `rows` per repeat, `per_row` long ones to a row, every other
    /// row half a brick on: the brick's id and how far inside it this is
    /// (studs, 0 on its mortar line).
    fn bricks(&self, rows: usize, per_row: usize, salt: u32) -> (f64, f64) {
        let y = self.v * rows as f64;
        let row = y.floor() as i64;
        let shift = if row.rem_euclid(2) == 1 { 0.5 } else { 0.0 };
        let x = self.u * per_row as f64 + shift;
        let col = x.floor() as i64;
        let (fx, fy) = (x - x.floor(), y - y.floor());
        let (w, h) = (TEXTURE_STUDS / per_row as f64, TEXTURE_STUDS / rows as f64);
        let inside = (fx.min(1.0 - fx) * w).min(fy.min(1.0 - fy) * h);
        (hash(col.rem_euclid(per_row as i64), row.rem_euclid(rows as i64), self.seed.wrapping_add(salt)), inside)
    }

    /// A mortar or seam line `width` studs wide at `inside` studs from an
    /// edge: 1 on it, 0 away from it (softened when blurred).
    fn seam(&self, inside: f64, width: f64) -> f64 {
        let soft = self.blur.max(0.02);
        (1.0 - ((inside - width) / soft).clamp(0.0, 1.0)) * self.keep(width * 4.0).max(0.35)
    }
}

/// How `material` looks at `(x, z)` studs, `blur` studs a pixel (see the
/// module docs).
pub(super) fn look(material: u8, x: f64, z: f64, blur: f64) -> Look {
    let at = At {
        u: (x / TEXTURE_STUDS).rem_euclid(1.0),
        v: (z / TEXTURE_STUDS).rem_euclid(1.0),
        blur: blur.max(1e-3),
        seed: u32::from(material).wrapping_mul(7919),
    };
    let name = MATERIALS.get(usize::from(material)).copied().unwrap_or("");
    match name {
        "Grass" | "LeafyGrass" => {
            // Patches, clumps, then blades; drier (yellower) patches.
            let s = 1.0 + 0.08 * at.noise(3, 1) + 0.09 * at.noise(12, 2) + 0.09 * at.noise(40, 3) + 0.08 * at.noise(96, 4);
            let dry = 0.5 + 0.5 * at.noise(2, 5);
            let leafy = if name == "LeafyGrass" { 0.06 * at.noise(24, 6) } else { 0.0 };
            Look { tint: [s * (1.0 + 0.10 * dry), s * (1.0 + 0.03 * dry + leafy), s * (1.0 - 0.12 * dry)], glow: 0.0 }
        }
        "Sand" => {
            // Wind ripples and grains.
            let warp = 0.6 * at.noise(2, 1);
            let ripples = if at.keep(TEXTURE_STUDS / 10.0) > 0.0 { (TAU * (10.0 * at.v + warp)).sin() } else { 0.0 };
            Look::shade(1.0 + 0.05 * ripples + 0.05 * at.noise(4, 2) + 0.07 * at.noise(96, 3) + 0.05 * at.noise(200, 4))
        }
        "Rock" | "Basalt" => {
            // Blotchy stone split by cracks.
            let cracks = at.cracks(5, 1, 0.07).max(0.6 * at.cracks(11, 2, 0.05));
            Look::shade(1.0 + 0.12 * at.noise(3, 3) + 0.08 * at.noise(14, 4) + 0.06 * at.noise(64, 5) - 0.32 * cracks)
        }
        "Slate" | "Limestone" | "Sandstone" => {
            // Layers of stone, a few cracks across them.
            let warp = 0.5 * at.noise(2, 1) + 0.15 * at.noise(8, 2);
            let layers = if at.keep(TEXTURE_STUDS / 12.0) > 0.0 { (TAU * (6.0 * at.v + warp)).sin() } else { 0.0 };
            let thin = if at.keep(TEXTURE_STUDS / 40.0) > 0.0 { (TAU * (20.0 * at.v + warp)).sin() } else { 0.0 };
            let cracks = at.cracks(6, 3, 0.05);
            Look::shade(1.0 + 0.08 * layers + 0.04 * thin + 0.06 * at.noise(24, 4) + 0.05 * at.noise(96, 5) - 0.22 * cracks)
        }
        "CrackedLava" => {
            // Dark crust in plates, thin glowing cracks between them, dimmer
            // where they narrow.
            let (id, inside) = at.stones(7, 1);
            let studs = inside * TEXTURE_STUDS / 7.0;
            let crack = at.seam(studs, 0.10) * (0.7 + 0.3 * at.noise(12, 4));
            let near = (1.0 - studs / 0.6).clamp(0.0, 1.0);
            let crust = 0.30 + 0.08 * (id - 0.5) + 0.07 * at.noise(24, 2) + 0.05 * at.noise(64, 3) + 0.10 * near;
            Look { tint: [crust; 3], glow: 0.9 * crack }
        }
        "Cobblestone" => {
            // Rounded stones in dark mortar.
            let (id, inside) = at.stones(9, 1);
            let studs = inside * TEXTURE_STUDS / 9.0;
            let mortar = at.seam(studs, 0.12);
            let rounded = (studs / 0.5).min(1.0).sqrt();
            let stone = 0.86 + 0.20 * (id - 0.5) + 0.12 * rounded + 0.05 * at.noise(64, 2);
            Look::shade(stone * (1.0 - mortar) + 0.55 * mortar)
        }
        "Brick" => {
            // Rows of bricks in lighter mortar.
            let (id, inside) = at.bricks(16, 8, 1);
            let mortar = at.seam(inside, 0.08);
            let brick = 0.94 + 0.16 * (id - 0.5) + 0.05 * at.noise(64, 2) + 0.04 * at.noise(160, 3);
            Look { tint: [brick * (1.0 - mortar) + 1.25 * mortar, brick * (1.0 - mortar) + 1.3 * mortar, brick * (1.0 - mortar) + 1.35 * mortar], glow: 0.0 }
        }
        "WoodPlanks" => {
            // Planks a stud wide running along v (bricks turned on their
            // side), seams between them, grain along them.
            let along = At { u: at.v, v: at.u, blur: at.blur, seed: at.seed };
            let (id, inside) = along.bricks(16, 2, 1);
            let seam = at.seam(inside, 0.05);
            let grain = if at.keep(TEXTURE_STUDS / 64.0) > 0.0 { (TAU * (48.0 * at.u + 2.0 * at.noise(4, 2) + 10.0 * id)).sin() } else { 0.0 };
            let plank = 0.92 + 0.18 * (id - 0.5) + 0.06 * grain + 0.04 * at.noise(32, 3);
            Look::shade(plank * (1.0 - seam) + 0.6 * seam)
        }
        "Pavement" => {
            // Square slabs with thin seams.
            let (id, inside) = at.bricks(4, 4, 1);
            let seam = at.seam(inside, 0.08);
            let slab = 1.0 + 0.06 * (id - 0.5) + 0.04 * at.noise(32, 2) + 0.05 * at.noise(128, 3);
            Look::shade(slab * (1.0 - seam) + 0.7 * seam)
        }
        "Concrete" => {
            // Even, with fine grit, faint stains and pits.
            let pits = at.cracks(40, 4, 0.03);
            Look::shade(1.0 + 0.06 * at.noise(3, 1) + 0.04 * at.noise(24, 2) + 0.07 * at.noise(160, 3) - 0.12 * pits)
        }
        "Asphalt" => {
            // Coarse grit, a few lighter stones, worn patches.
            let (id, inside) = at.stones(64, 2);
            let stone = if id > 0.85 { 0.12 * (inside * 4.0).min(1.0) * at.keep(0.25) } else { 0.0 };
            Look::shade(1.0 + 0.06 * at.noise(3, 1) + 0.10 * at.noise(128, 3) + 0.06 * at.noise(256, 4) + stone)
        }
        "Ground" | "Mud" => {
            // Clods and pebbles; mud wetter (darker) in patches.
            let (id, inside) = at.stones(24, 1);
            let pebble = if id > 0.8 { 0.14 * (inside * 3.0).min(1.0) * at.keep(0.5) } else { 0.0 };
            let wet = if name == "Mud" { -0.10 * (0.5 + 0.5 * at.noise(3, 2)) } else { 0.0 };
            Look::shade(1.0 + 0.10 * at.noise(4, 3) + 0.08 * at.noise(20, 4) + 0.07 * at.noise(96, 5) + pebble + wet)
        }
        "Snow" | "Salt" => Look::shade(1.0 + 0.04 * at.noise(3, 1) + 0.03 * at.noise(24, 2) + 0.03 * at.noise(128, 3)),
        "Ice" | "Glacier" => {
            // Clear, with pale fractures.
            let cracks = at.cracks(4, 1, 0.03).max(0.7 * at.cracks(9, 2, 0.02));
            Look::shade(1.0 + 0.05 * at.noise(3, 3) + 0.03 * at.noise(32, 4) + 0.12 * cracks)
        }
        _ => Look::shade(1.0 + 0.05 * at.noise(4, 1) + 0.04 * at.noise(16, 2) + 0.03 * at.noise(64, 3)),
    }
}

#[cfg(test)]
mod preview {
    use super::*;

    /// Every material's pattern on one sheet (`OUT`, a PNG), in its default
    /// colour, one repeat per cell (row by row from Water), to look at.
    #[test]
    #[ignore]
    fn sheet() {
        let cell = 320usize;
        let (cols, rows) = (6usize, 4usize);
        let (w, h) = (cols * cell, rows * cell);
        let mut rgb = vec![0u8; w * h * 3];
        for m in 1..23u8 {
            let (cx, cy) = ((m as usize - 1) % cols, (m as usize - 1) / cols);
            let color = super::super::DEFAULT_COLORS[usize::from(m)].map(|c| f64::from(c) / 255.0);
            let blur = TEXTURE_STUDS / cell as f64;
            for y in 0..cell {
                for x in 0..cell {
                    let look = look(m, (x as f64 + 0.5) * blur, (y as f64 + 0.5) * blur, blur);
                    let c = look.apply(color);
                    let i = ((cy * cell + y) * w + cx * cell + x) * 3;
                    for k in 0..3 {
                        rgb[i + k] = (c[k] * 255.0).round().clamp(0.0, 255.0) as u8;
                    }
                }
            }
        }
        std::fs::write(std::env::var("OUT").unwrap(), super::super::png(w, h, &rgb)).unwrap();
    }
}

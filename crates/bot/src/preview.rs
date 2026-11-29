//! A small top-down preview image of a map, attached to its upload reply.

use serde_json::Value;

const SIZE: usize = 512;
const PAD: f64 = 8.0;

struct Box {
    x0: f64,
    x1: f64,
    z0: f64,
    z1: f64,
    color: [u8; 3],
    alpha: f64,
}

/// Draw every visible row's top-down footprint. Rotated parts use their
/// world-space X/Z extents; height and shape are ignored, so it's a quick
/// orientation/coverage check, not a render.
pub fn render(items: &[Value]) -> Option<Vec<u8>> {
    let mut boxes = Vec::new();
    let (mut min_x, mut max_x) = (f64::INFINITY, f64::NEG_INFINITY);
    let (mut min_z, mut max_z) = (f64::INFINITY, f64::NEG_INFINITY);
    for row in items {
        let Some(cf) = row.get(2).and_then(Value::as_array) else { continue };
        let Some(size) = row.get(3).and_then(Value::as_array) else { continue };
        let number = |values: &[Value], i: usize| values.get(i).and_then(Value::as_f64);
        let (Some(sx), Some(sy), Some(sz)) = (number(size, 0), number(size, 1), number(size, 2)) else {
            continue;
        };
        let (Some(cx), Some(cz)) = (number(cf, 0), number(cf, 2)) else { continue };
        let transparency = row.get(6).and_then(Value::as_f64).unwrap_or(0.0);
        if transparency >= 0.999 || sx <= 0.0 || sy <= 0.0 || sz <= 0.0 {
            continue;
        }
        // World-space extents of the rotated box (columns of the CFrame's
        // rotation for X and Z).
        let extent = |offset: usize| -> f64 {
            let a = number(cf, offset).map_or(0.0, f64::abs);
            let b = number(cf, offset + 1).map_or(0.0, f64::abs);
            let c = number(cf, offset + 2).map_or(0.0, f64::abs);
            (a * sx + b * sy + c * sz) / 2.0
        };
        let (hx, hz) = (extent(3), extent(9));
        if !hx.is_finite() || !hz.is_finite() {
            continue;
        }
        let color = row
            .get(4)
            .and_then(Value::as_array)
            .map(|c| {
                [0, 1, 2].map(|i| {
                    (c.get(i).and_then(Value::as_f64).unwrap_or(0.0) * 255.0)
                        .round()
                        .clamp(0.0, 255.0) as u8
                })
            })
            .unwrap_or([160, 160, 160]);
        let (x0, x1, z0, z1) = (cx - hx, cx + hx, cz - hz, cz + hz);
        min_x = min_x.min(x0);
        max_x = max_x.max(x1);
        min_z = min_z.min(z0);
        max_z = max_z.max(z1);
        boxes.push(Box { x0, x1, z0, z1, color, alpha: 1.0 - transparency });
    }
    if boxes.is_empty() {
        return None;
    }
    let span = (max_x - min_x).max(max_z - min_z).max(1.0);
    let scale = (SIZE as f64 - 2.0 * PAD) / span;
    let offset_x = (SIZE as f64 - (max_x - min_x) * scale) / 2.0;
    let offset_z = (SIZE as f64 - (max_z - min_z) * scale) / 2.0;
    let mut pixels = vec![24u8; SIZE * SIZE * 3];
    // Bigger parts first, so details and small props sit on top.
    boxes.sort_by(|a, b| {
        let area = |p: &Box| (p.x1 - p.x0) * (p.z1 - p.z0);
        area(b).total_cmp(&area(a))
    });
    for b in boxes {
        let px = |v: f64, min: f64, offset: f64| -> usize {
            (((v - min) * scale + offset).floor().max(0.0) as usize).min(SIZE)
        };
        let (x0, x1) = (px(b.x0, min_x, offset_x), px(b.x1, min_x, offset_x).max(px(b.x0, min_x, offset_x)));
        let (z0, z1) = (px(b.z0, min_z, offset_z), px(b.z1, min_z, offset_z).max(px(b.z0, min_z, offset_z)));
        for z in z0..z1 {
            for x in x0..x1 {
                let at = (z * SIZE + x) * 3;
                for k in 0..3 {
                    let old = f64::from(pixels[at + k]);
                    pixels[at + k] = (old + (f64::from(b.color[k]) - old) * b.alpha).round() as u8;
                }
            }
        }
    }
    Some(rbx_map::terrain::png(SIZE, SIZE, &pixels))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(x: f64, z: f64, size: [f64; 3], transparency: f64) -> Value {
        json!([
            "Part", "Part", [x, 0.0, z, 1, 0, 0, 0, 1, 0, 0, 0, 1], size,
            [0.2, 0.8, 0.4], "Plastic", transparency, 0, true, true, "Block", false, [], [], [], 0, []
        ])
    }

    #[test]
    fn draws_a_square_png_and_skips_invisible_rows() {
        assert!(render(&[]).is_none());
        assert!(render(&[row(0.0, 0.0, [10.0; 3], 1.0)]).is_none());
        let png = render(&[row(0.0, 0.0, [100.0, 10.0, 100.0], 0.0), row(80.0, 80.0, [10.0; 3], 0.3)])
            .expect("a preview");
        assert!(png.starts_with(&[137, 80, 78, 71, 13, 10, 26, 10]));
        // IHDR width/height.
        let width = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
        let height = u32::from_be_bytes([png[20], png[21], png[22], png[23]]);
        assert_eq!((width, height), (SIZE as u32, SIZE as u32));
    }
}

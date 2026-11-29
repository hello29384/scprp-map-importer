//! Lights on parts of their own, where they need one.
//!
//! In SCP:RP, lights have to sit directly on a part: F3X (and so the game's
//! map saves) knows nothing of Attachments. But moving a light from its
//! Attachment to the centre of its part buries it: a ceiling lamp's light
//! hangs from an Attachment just below the fixture, and at the fixture's
//! centre it's inside the ceiling, blocked by the geometry around it. So a
//! light on an Attachment gets a holder instead: an invisible part that can't
//! be touched or cast a shadow, where the Attachment is, turned the same way.
//! Lights on a rebuilt union get one too, the size and place of the union
//! (see `unions::expand_union`), so a SurfaceLight still lights from the
//! union's face; a union loaded as a shape (see `crate::csg`) gets one as
//! well, on every path (see [`detached_holders`]), since a light parented to
//! a part wearing a FileMesh follows the mesh's origin, not the union's.
//!
//! A holder is a `Part` with a Block shape and nothing else attached: what
//! SCP:RP's addons load (never a MeshPart, a WedgePart or anything else a
//! place can't be sure is there).
//!
//! And lights are fitted to SCP:RP's lighting ([`suit_lights`]): a map's
//! lights were set for its own, which SCP:RP doesn't take.

use serde_json::{json, Value as J};

/// Size of the holder of a light that hung from an Attachment.
const HOLDER: f64 = 0.2;
/// A map whose ambient light is at least this bright (0..1, the brighter of
/// `Ambient` and `OutdoorAmbient`, by luminance and exposure) is lit like
/// SCP:RP; darker ones' lights were made to be all the light there is.
const LIT: f64 = 0.5;
/// A pitch-dark map's lights are this many times as bright...
const BRIGHTER: f64 = 4.0;
/// ...but no brighter than this (or than they were), so the brightest
/// don't blind...
const BRIGHTEST: f64 = 8.0;
/// ...and reach this many times as far (their light fades into SCP:RP's
/// ambient before it reaches the end of its range)...
const FURTHER: f64 = 1.5;
/// ...up to Roblox's longest. Less than `LEAST` times as bright isn't
/// worth changing a map's look for (Coruscant: 1.08).
const MAX_RANGE: f64 = 60.0;
const LEAST: f64 = 1.25;

/// What a map's own `Lighting` was like, for [`suit_lights`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SourceLighting {
    /// `Ambient` and `OutdoorAmbient`, 0..1 per channel.
    pub ambient: [f64; 3],
    pub outdoor_ambient: [f64; 3],
    /// `ExposureCompensation` (stops).
    pub exposure: f64,
}

impl SourceLighting {
    /// How dark the map was: 0 when lit like SCP:RP (see `LIT`), up to 1
    /// with no ambient light at all.
    pub fn darkness(&self) -> f64 {
        let luminance = |c: [f64; 3]| 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
        let level = luminance(self.ambient).max(luminance(self.outdoor_ambient)) * 2f64.powf(self.exposure);
        (1.0 - level / LIT).clamp(0.0, 1.0)
    }
}

/// What [`suit_lights`] changed.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Suited {
    /// Lights made brighter, and by how much at most (1 = not).
    pub brightened: usize,
    pub factor: f64,
}

/// Fits the lights in `items` to SCP:RP's lighting, from what the map's own
/// was (`lighting`; nothing changes without it). A dark map's lights were
/// all the light there was; under SCP:RP's brighter ambient they wash out
/// (ACF has none: its lamps at brightness 0.3 to 2 barely showed, only the
/// red alarms at 10). They're made brighter by up to `BRIGHTER` times, and
/// reach further by up to `FURTHER`, by how dark the map was
/// ([`SourceLighting::darkness`]) times `strength` (0: never). The dimmest
/// gain the most: none goes past `BRIGHTEST` unless it was brighter
/// already. Only Brightness and Range change: shadows (the user: the map
/// looks bad without them), colour, a spot light's Angle and Face stay the
/// map's.
pub fn suit_lights(items: &mut [J], lighting: Option<&SourceLighting>, strength: f64) -> Suited {
    let Some(lighting) = lighting else { return Suited { factor: 1.0, ..Suited::default() } };
    let dark = lighting.darkness() * strength.max(0.0);
    let (mut factor, mut further) = (1.0 + (BRIGHTER - 1.0) * dark, 1.0 + (FURTHER - 1.0) * dark);
    if factor < LEAST {
        (factor, further) = (1.0, 1.0);
    }
    let mut suited = Suited { factor, ..Suited::default() };
    for row in items.iter_mut() {
        let Some(J::Array(lights)) = row.get_mut(14) else { continue };
        for light in lights.iter_mut() {
            let Some(fields) = light.as_array_mut().filter(|f| f.len() >= 5) else { continue };
            if factor > 1.0 {
                let brightness = fields[3].as_f64().unwrap_or(1.0);
                let range = fields[4].as_f64().unwrap_or(8.0);
                let brighter = (brightness * factor).min(brightness.max(BRIGHTEST));
                let longer = (range * further).min(range.max(MAX_RANGE));
                if brighter > brightness || longer > range {
                    fields[3] = json!(brighter);
                    fields[4] = json!(longer);
                    suited.brightened += 1;
                }
            }
        }
    }
    suited
}

/// An invisible holder part for `lights`, at `cframe` (12 floats) with
/// `size`, in the group of `owner` (the row the lights came from).
///
/// The holder is a `Part` (Block shape), invisible, not colliding and not
/// casting a shadow: a light parented to it shines from its centre, and a
/// SurfaceLight or SpotLight from its `Face`.
pub(crate) fn holder(owner: &J, cframe: &[f64], size: [f64; 3], lights: Vec<J>) -> J {
    json!([
        "Light",
        "Part",
        cframe,
        size,
        [1, 1, 1],
        "SmoothPlastic",
        1,
        0,
        false,
        false,
        "Block",
        false,
        [],
        ["Smooth", "Smooth", "Smooth", "Smooth", "Smooth", "Smooth"],
        lights,
        owner.get(15).cloned().unwrap_or(json!(0)),
        []
    ])
}

/// Holders for a union's lights, decals and SurfaceGuis when its row in
/// `rows` is one a mesh (see [`wears_mesh`]).
///
/// A light parented to a part wearing a FileMesh is rotated by the mesh: an
/// uploaded union shape or a carved piece has a 1-stud-cube mesh scaled and
/// offset to the piece, so the light's `Face` no longer points the way the
/// union's did. The union's lights therefore move (in `rows`) to a holder the
/// size and place of `box` (its place and rotation): every light keeps its
/// position and `Face` semantics. A decal needs the holder too: on a mesh one
/// is wrapped over the whole shape by its UVs, not put on a face.
///
/// `mesh` (the union's finished shape, when it has one) is not consulted for
/// that: every decal on one of `box`'s six faces is kept, since the holder's
/// face is where the union's was, which is where the decal was put.
///
/// `rows` is left holding none of the three, and the holders are returned (a
/// `Decals` or `Surfaces` part for each attachment, and a `Light` part). Rows
/// wearing no mesh keep them: a plain part lights and decals exactly as the
/// union did.
pub(crate) fn detached_holders(rows: &mut [J], box_row: &J, cframe: &[f64], size: [f64; 3], mesh: Option<&crate::csg::CsgMesh>) -> Vec<J> {
    if rows.iter().all(|r| !wears_mesh(r)) {
        return Vec::new();
    }
    let mut taken: [Vec<J>; 3] = Default::default();
    for row in rows.iter_mut() {
        for (n, i) in [12, 14, 16].into_iter().enumerate() {
            if let Some(at) = row.get(i).and_then(J::as_array).filter(|a| !a.is_empty()) {
                taken[n].extend(at.iter().cloned());
                row[i] = json!([]);
            }
        }
    }
    let [decals, lights, guis] = taken;
    let mut made = cover_holders(box_row, cframe, size, decals, guis, mesh);
    if !lights.is_empty() {
        made.push(holder(box_row, cframe, size, lights));
    }
    made
}

/// Whether `row` wears the mesh a union's shape loads as: the `Part` with a
/// SpecialMesh carrying the shape's glTF (see [`crate::csg::union_shape`]),
/// not a plain part and not a carved piece (those are plain parts). A part
/// with a mesh of its own is not the union's shape and keeps its own decals.
pub(crate) fn wears_mesh(row: &J) -> bool {
    let mesh = row.get(11).and_then(|m| m.get(7));
    row.get(1) == Some(&json!("Part")) && mesh.is_some_and(|m| m.get("union") == Some(&J::Bool(true)))
}

/// Decal and SurfaceGui holders the size and place of `box_row`, keeping the
/// decals on faces its shape covers flat (see [`detached_holders`]).
fn cover_holders(box_row: &J, cframe: &[f64], size: [f64; 3], decals: Vec<J>, guis: Vec<J>, _mesh: Option<&crate::csg::CsgMesh>) -> Vec<J> {
    // A decal or SurfaceGui on a holder the size of the union's box sits on
    // that box's face; whether the carved shape happens to cover the same
    // patch flat does not change where the source put it. Only a face that is
    // not a box face cannot be placed at all.
    let faces = ["Top", "Bottom", "Right", "Left", "Back", "Front"];
    let keeps = |d: &J, field: usize| d.get(field).and_then(J::as_str).is_some_and(|f| faces.contains(&f));
    let decals: Vec<J> = decals.into_iter().filter(|d| keeps(d, 3)).collect();
    let guis: Vec<J> = guis.into_iter().filter(|g| keeps(g, 4)).collect();
    // Named `made` so it does not shadow the module-level `holder`.
    let made = |name: &str, field: usize, items: Vec<J>| {
        if items.is_empty() {
            return None;
        }
        let mut h = holder(box_row, cframe, size, vec![]);
        h[0] = json!(name);
        h[field] = json!(items);
        Some(h)
    };
    [made("Decals", 12, decals), made("Surfaces", 16, guis)].into_iter().flatten().collect()
}

/// Moves every light that hung from an Attachment (a light row whose last
/// field is the Attachment's CFrame) onto a holder part of its own there.
/// Holders go right after their part. Returns how many were made.
pub fn attachment_lights(items: &mut Vec<J>) -> usize {
    let mut out = Vec::with_capacity(items.len());
    let mut made = 0;
    for mut row in std::mem::take(items) {
        let mut holders = Vec::new();
        let cframe: Option<Vec<f64>> =
            row.get(2).and_then(J::as_array).and_then(|a| a.iter().map(J::as_f64).collect());
        if let (Some(cframe), Some(J::Array(lights))) = (cframe.filter(|c| c.len() == 12), row.get_mut(14)) {
            lights.retain(|light| {
                let attachment: Option<Vec<f64>> =
                    light.get(9).and_then(J::as_array).and_then(|a| a.iter().map(J::as_f64).collect());
                let Some(attachment) = attachment.filter(|a| a.len() == 12) else { return true };
                let mut own = light.clone();
                own[9] = J::Bool(false);
                holders.push((compose(&cframe, &attachment), own));
                false
            });
        }
        let holders: Vec<J> = holders
            .into_iter()
            .map(|(at, light)| holder(&row, &at, [HOLDER; 3], vec![light]))
            .collect();
        made += holders.len();
        out.push(row);
        out.extend(holders);
    }
    *items = out;
    made
}

/// `outer * inner` for CFrames as 12 floats (position, then the rotation
/// row by row).
fn compose(outer: &[f64], inner: &[f64]) -> Vec<f64> {
    let r = |cf: &[f64], i: usize, j: usize| cf[3 + 3 * i + j];
    let mut out = Vec::with_capacity(12);
    for i in 0..3 {
        out.push(outer[i] + (0..3).map(|k| r(outer, i, k) * inner[k]).sum::<f64>());
    }
    for i in 0..3 {
        for j in 0..3 {
            out.push((0..3).map(|k| r(outer, i, k) * r(inner, k, j)).sum());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(lights: J) -> J {
        // A part at (10, 20, 30), turned 90° about Y (its X axis is world -Z).
        json!(["Lamp", "Part", [10, 20, 30, 0, 0, 1, 0, 1, 0, -1, 0, 0], [4, 1, 4], [1, 1, 1], "Neon",
               0, 0, true, true, "Block", false, [], [], lights, 7, []])
    }

    fn lighting(level: f64) -> SourceLighting {
        SourceLighting { ambient: [level; 3], outdoor_ambient: [level; 3], exposure: 0.0 }
    }

    #[test]
    fn lights_suit_scprp_by_how_the_map_was_lit() {
        let lamp = |brightness: f64| json!(["SpotLight", "Lamp", [1, 1, 1], brightness, 15, true, true, 60, "Bottom", false]);
        let map = || vec![part(json!([lamp(1.0), lamp(10.0)]))];

        // Pitch dark (ACF): the dim lamp 4 times as bright and 1.5 times as
        // far, the bright one no brighter; shadows, angle and face kept.
        let mut items = map();
        let suited = suit_lights(&mut items, Some(&lighting(0.0)), 1.0);
        assert_eq!((suited.brightened, suited.factor), (2, 4.0));
        assert_eq!(items[0][14], json!([
            ["SpotLight", "Lamp", [1, 1, 1], 4.0, 22.5, true, true, 60, "Bottom", false],
            ["SpotLight", "Lamp", [1, 1, 1], 10.0, 22.5, true, true, 60, "Bottom", false]
        ]));

        // Lit like SCP:RP (Coruscant), or nearly: nothing changes.
        for level in [0.6, 0.48] {
            let mut items = map();
            assert_eq!(suit_lights(&mut items, Some(&lighting(level)), 1.0), Suited { factor: 1.0, ..Suited::default() });
            assert_eq!(items, map());
        }

        // Half as dark: half the boost; strength 0 or no Lighting: none.
        let mut items = map();
        assert_eq!(suit_lights(&mut items, Some(&lighting(0.25)), 1.0).factor, 2.5);
        for (lighting, strength) in [(Some(lighting(0.0)), 0.0), (None, 1.0)] {
            let mut items = map();
            suit_lights(&mut items, lighting.as_ref(), strength);
            assert_eq!(items, map());
        }
    }

    #[test]
    fn attachment_lights_get_a_holder_where_the_attachment_is() {
        let hanging = json!(["SpotLight", "Spot", [1, 1, 1], 1, 20, false, true, 90, "Bottom",
                             [2, -1, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1]]);
        let direct = json!(["PointLight", "Glow", [1, 1, 1], 1, 8, false, true, 90, "Front", false]);
        let mut items = vec![part(json!([direct.clone(), hanging])), part(json!([]))];
        assert_eq!(attachment_lights(&mut items), 1);
        assert_eq!(items.len(), 3);
        // The part keeps its own light; the holder comes right after it.
        assert_eq!(items[0][14], json!([direct]));
        let holder = &items[1];
        assert_eq!((&holder[0], &holder[6], &holder[8], &holder[9], &holder[15]), (&json!("Light"), &json!(1), &json!(false), &json!(false), &json!(7)));
        // Attachment offset (2, -1, 0) turned with the part: x -> world -z.
        let cf: Vec<f64> = holder[2].as_array().unwrap().iter().map(|x| x.as_f64().unwrap()).collect();
        assert_eq!(cf[..3], [10.0, 19.0, 28.0]);
        assert_eq!(cf[3..], [0.0, 0.0, 1.0, 0.0, 1.0, 0.0, -1.0, 0.0, 0.0]);
        assert_eq!(holder[14][0][9], json!(false));
        assert_eq!(holder[14][0][0], json!("SpotLight"));
    }
}

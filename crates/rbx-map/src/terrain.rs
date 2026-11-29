//! Terrain, rebuilt from parts.
//!
//! SCP:RP addons can't edit terrain (`FillBlock` and `WriteVoxels` both fail
//! there), so the map's terrain comes back two ways:
//!
//! - [`Terrain::blocks`]: every voxel at least half full becomes solid, and
//!   each chunk's solid voxels are grouped into as few boxes as possible per
//!   material. Voxels buried under ground on all sides can't be seen, so
//!   they're only filled where that joins boxes (a third to half fewer parts
//!   on real maps). Stepped (4 studs), but needs nothing uploaded. Used as the
//!   terrain itself when meshes aren't available, and otherwise, invisible,
//!   as what players stand on (a SpecialMesh only changes how a part looks).
//! - [`Terrain::meshes`]: a smooth surface (surface nets over the voxels'
//!   occupancy), cut into pieces of one material and at most
//!   [`MAX_TRIANGLES`], as glTF files for the bot to upload, textured with
//!   [`Terrain::texture`] (a tiling texture per material, projected from
//!   whichever axis a face points along most).
//!
//! Terrain is stored in the `Terrain` instance's `SmoothGrid` property:
//!
//! - Two header bytes: `01`, then the chunk size as a power of two (`05`: 32
//!   voxels per side). Voxels are 4 studs.
//! - Chunks, one after another. Each starts with its position in chunks,
//!   relative to the previous chunk's (the first one's is relative to 0,0,0):
//!   three big-endian i32s (x, y, z) with their bytes interleaved (the four
//!   first bytes, then the four second bytes, ...).
//! - Then the chunk's voxels in runs, y outermost, then z, then x (checked on
//!   a real map: the other order makes the ground jump at every chunk
//!   border): a flag byte whose low 6 bits are the material (see
//!   [`MATERIALS`]); if bit 6 is set an occupancy byte follows (0..255 of
//!   full; otherwise air is empty and anything else full); if bit 7 is set a
//!   byte follows holding the run length minus one (otherwise the run is one
//!   voxel). A run length byte of 0 is followed by one more byte, apparently
//!   the water in a shoreline voxel (seen at the water's edge in several
//!   maps; decoding without it lost track of the data there). Runs fill each
//!   chunk exactly.
//!
//! `MaterialColors` holds the colours: three bytes (RGB) per material, in the
//! same order.

use crate::error::{Error, Result};
use rayon::prelude::*;
use serde_json::{json, Value as J};
use std::collections::HashMap;

/// Studs per voxel.
const VOXEL: f64 = 4.0;
/// Voxels at least this full (of 255) count as solid.
const SOLID: u8 = 128;
/// Thin terrain (see `Terrain::thicken`) at least this full (of 255) is
/// drawn; below that it's dust left by terrain tools.
const THIN_MIN: u8 = 32;
/// Terrain materials by id; blocks use the part material of the same name.
pub const MATERIALS: [&str; 23] = [
    "Air", "Water", "Grass", "Slate", "Concrete", "Brick", "Sand", "WoodPlanks", "Rock", "Glacier",
    "Snow", "Sandstone", "Mud", "Basalt", "Ground", "CrackedLava", "Asphalt", "Cobblestone", "Ice",
    "LeafyGrass", "Salt", "Limestone", "Pavement",
];
const AIR: u8 = 0;
const WATER: u8 = 1;
/// Colours used when the map doesn't say (Roblox's defaults), by material id.
const DEFAULT_COLORS: [[u8; 3]; 23] = [
    [0, 0, 0], [12, 84, 92], [106, 127, 63], [63, 127, 107], [127, 102, 63], [138, 86, 62],
    [143, 126, 95], [139, 109, 79], [102, 108, 111], [101, 176, 234], [195, 199, 218], [137, 90, 71],
    [58, 46, 36], [30, 30, 37], [102, 92, 59], [232, 156, 74], [115, 123, 107], [132, 123, 90],
    [129, 194, 224], [115, 132, 74], [198, 189, 181], [206, 173, 148], [148, 148, 140],
];
/// Most triangles in one mesh piece (Roblox takes up to 20,000).
pub const MAX_TRIANGLES: usize = 19_000;
/// Mesh pieces are made of whole tiles of this many voxels per side.
const TILE: i64 = 32;
/// Terrain meshes are simplified while they stay within this many studs of
/// the full-detail surface: next to nothing, so the terrain keeps the detail
/// of Roblox's own, one vertex per 4-stud voxel (at 1 stud, ACF's cave
/// walls went smooth and flat), and only ground that's flat anyway merges
/// into bigger triangles (ACF: 1.92M triangles, 1.44M simplified, in 146
/// wide pieces; 276k at 1 stud).
const SIMPLIFY_STUDS: f64 = 0.05;
/// Ground up to this steep (degrees, by its smoothed slope) gets textures
/// painted from above (see `mark_painted`). At 50°, ACF's rims between
/// painted tops and tiled sides showed as flat shards of one colour on the
/// other; the painted colours are soft, so painting steeper ground from
/// above barely shows its stretch, leaving tiled only cliffs and walls.
const BAKED_STEEPEST: f64 = 70.0;
/// ...and no face of it steeper than this (degrees), even where its
/// neighbours are painted (see `mark_painted`).
const PAINTED_STEEPEST_FACE: f64 = 80.0;
/// ...if it's within this many studs of its column's top.
const TOP_SLACK: f64 = 2.0 * VOXEL;
/// Marks a triangle to be painted from above, in its material (see
/// `mark_painted`; materials are under 64).
const PAINTED: u8 = 0x80;
/// A run of solid ground in a voxel column: lowest voxel, the voxel above
/// the highest, and its top in studs.
type Run = (i64, i64, f64);
/// Each voxel column's surface colour (0..1), top height (studs) and
/// material (its most of the top two voxels).
type Ground = HashMap<[i64; 2], ([f64; 3], f64, u8)>;
/// Painted textures are at most this many pixels a side (Roblox shows images
/// up to 1024)...
const BAKED_PIXELS: usize = 1024;
/// ...and no finer than this many studs a pixel (4 pixels a stud)...
const BAKED_DETAIL: f64 = 0.25;
/// ...so painted ground comes in pieces at most this many tiles a side
/// (256 studs, and the triangles on its edge: 0.25 to about 0.35 studs a
/// pixel), with either layout. In one piece as wide as the rest, ACF's
/// painted ground was 1 to 8 studs a pixel: blotches; at 512 studs (0.5 a
/// pixel) its patterns blurred into smears up close.
const BAKED_PIECE: i64 = 2;
/// How many times surface materials are evened out (see `smooth_materials`).
const SMOOTHING_PASSES: usize = 2;
/// No edge longer than this (studs) comes of simplifying: a piece takes a
/// triangle by where its middle is, so a piece reaches past its block by
/// less than a triangle; flat ground simplified to a few triangles as wide
/// as a map, and a piece past a part's 2048 studs.
const LONGEST_EDGE: f64 = TILE as f64 * VOXEL;
/// Most edges a vertex may end up with while simplifying.
const MAX_VALENCE: usize = 24;
/// While simplifying, a triangle must stay turned at most about 78 degrees
/// from where the original surface around it faced (cosine).
const MIN_FACING: f64 = 0.2;
/// How much more moving a material border (or the mesh's edge) costs than
/// moving the surface, while simplifying.
const BORDER_WEIGHT: f64 = 10.0;
/// Studs per repeat of a material's texture.
const TEXTURE_STUDS: f64 = 16.0;
/// Studs per repeat of Roblox's own texture of a material: its terrain
/// shader tiles them 0.5 a voxel (`tiling` in the client's
/// `PlatformContent/pc/terrain/materials2022.json`), so one repeat is two
/// voxels.
const ROBLOX_TEXTURE_STUDS: f64 = 2.0 * VOXEL;
/// Roblox's own colour texture of each material (by material id; none for
/// air and water): public image assets Roblox made for its 2022 materials
/// (creator TexturePackBot; the `color` of each material's texture pack, as
/// collected at github.com/MaximumADHD/Roblox-Materials, `Modern`). Any
/// game can show them, so terrain textured with them uploads no images.
/// Sandstone's pack there shows Sand's.
const ROBLOX_TEXTURES: [&str; 23] = [
    "", "", "9920551868", "9920599782", "9920484153", "9920482813", "9920596120", "9920626778", "9920587470",
    "9920518732", "9920620284", "9920596120", "9920578473", "9920482056", "9920554482", "9920484943",
    "9930003046", "9919718991", "9920555943", "9920557906", "9920590225", "9920561437", "9920579943",
];
/// Pixels per side of a material texture (32 a stud).
const TEXTURE_SIZE: usize = 512;
/// How see-through water is.
const WATER_TRANSPARENCY: f64 = 0.4;
/// Collider plates cover squares of at least this many voxel columns...
const PLATE_MIN: i64 = 16;
/// ...and at most this many (Roblox parts are at most 2048 studs).
const PLATE_MAX: i64 = 256;
/// Neighbouring squares become one plate while the ground is within this many
/// studs of a flat plane over them.
const PLATE_ERROR: f64 = 0.75;
/// A square that can't merge still gets a plate of its own while its ground
/// is within this many studs of it...
const PLATE_ROUGH: f64 = 1.5;
/// ...or is split in four and tried again, down to this many columns.
const PLATE_SMALLEST: i64 = 2;
/// High-detail colliders fit plates this tightly...
const HIGH_ERROR: f64 = 0.4;
/// ...accept this much error on a plate of their own...
const HIGH_ROUGH: f64 = 0.8;
/// ...and refine down to this many columns (4-stud plates).
const HIGH_SMALLEST: i64 = 1;
/// With light colliders (plates only), plates can be this rough...
const LIGHT_ROUGH: f64 = 3.0;
/// ...and no smaller than this many columns.
const LIGHT_SMALLEST: i64 = 4;
/// Collider plates are this thick (studs), below the ground surface...
const PLATE_THICKNESS: f64 = 4.0;
/// ...or as thick as the ground under them, but not thinner than this.
const PLATE_THINNEST: f64 = 1.0;
/// Plates reach this far (studs) past their square, to close seams.
const PLATE_OVERLAP: f64 = 1.0;
/// A column's top is taken where the drawn surface crosses it within this
/// many studs of its top voxel's (see `colliders_on`).
const DRAWN_NEAR: f64 = 2.0 * VOXEL;
/// Floor plates go on the top of every run of ground in a column, each
/// surface fitted as one: tops in neighbouring columns within this many
/// voxels of each other (slopes up to about 70°). By layer (a column's n-th
/// run from the top), a corridor floor was split wherever the ground over it
/// had more or fewer layers, into pieces too small for plates.
const FLOOR_JOIN: i64 = 3;
/// Ground steeper than this (degrees) gets voxel boxes, not a plate (at 45°,
/// Coruscant's many 50-70° slopes were voxel stairs with 4-stud steps; 89°
/// fits no better than 80°, and a plane fitted to heights can't overhang).
const STEEPEST: f64 = 80.0;

/// Wall plates lean at most this far (degrees) from facing straight along
/// their axis, and fit only where the drawn surface faces their way that
/// much (not to ceilings or floors seen edge-on). 60° kept them off a few
/// ceiling pieces hanging over ACF's corridor floors, but took more support
/// away on steep ground than it gave (`map_walk`).
const WALL_STEEPEST: f64 = 80.0;
/// Wall plates go on the ends of runs of ground along x or z whose lines
/// are next to each other and end within this many voxels of each other
/// (one wall), so each line's end on a wall is fitted with its neighbours'.
const WALL_JOIN: i64 = 2;

/// Which way a family of collider plates faces: along `axis`, `sign` (1 or
/// -1) its way, with their heights (along it, times `sign`) over the voxel
/// grid of the other two axes, `u` and `v`.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Facing {
    axis: usize,
    sign: f64,
    u: usize,
    v: usize,
}

impl Facing {
    /// Floors: up, over x and z.
    const UP: Facing = Facing { axis: 1, sign: 1.0, u: 0, v: 2 };
    /// Walls: facing +x and -x (over y and z), then +z and -z (over x and y).
    const WALLS: [Facing; 4] = [
        Facing { axis: 0, sign: 1.0, u: 1, v: 2 },
        Facing { axis: 0, sign: -1.0, u: 1, v: 2 },
        Facing { axis: 2, sign: 1.0, u: 0, v: 1 },
        Facing { axis: 2, sign: -1.0, u: 0, v: 1 },
    ];

    /// A point or direction in the world as (u, height, v).
    fn local(&self, p: [f64; 3]) -> [f64; 3] {
        [p[self.u], self.sign * p[self.axis], p[self.v]]
    }

    /// A point or direction in (u, height, v) in the world.
    fn world(&self, l: [f64; 3]) -> [f64; 3] {
        let mut w = [0.0; 3];
        w[self.u] = l[0];
        w[self.axis] = self.sign * l[1];
        w[self.v] = l[2];
        w
    }
}

/// Where the drawn surface crosses the lines of the voxel grid (see
/// [`surface_heights`]): up for floors, then along each of
/// [`Facing::WALLS`] (with accurate colliders).
type Crossings = Vec<HashMap<[i64; 2], Vec<f64>>>;

/// How detailed terrain colliders are (see [`Terrain::colliders`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Colliders {
    /// Plates where the ground allows, boxes following the voxels elsewhere.
    #[default]
    Accurate,
    /// Tighter plates, refined down to 4-stud squares, for ground that comes
    /// out too rough or too far from the surface in the default mode. Costs
    /// more parts.
    High,
    /// Big plates only.
    Light,
}

/// How terrain meshes are textured (see [`Terrain::shapes`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Textures {
    /// Roblox's own texture of each material ([`Terrain::roblox_texture`]),
    /// tinted with the map's colours: no images to upload, so none for
    /// Roblox's moderation to (wrongly) flag, and the materials look like
    /// Roblox's. Each piece is one material, so materials meet at the
    /// voxels' edges instead of fading into each other. The default.
    #[default]
    Roblox,
    /// Textures made here and uploaded: gentle ground painted from above in
    /// the map's colours, materials fading into each other, and a tiling
    /// pattern per material elsewhere.
    Painted,
}

/// How the terrain's surface is cut into mesh pieces (see
/// [`Terrain::meshes`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Pieces {
    /// Few pieces: tiles taken in Z-order until a piece is full, within
    /// blocks of `WIDE_PIECE` tiles (1024 studs; painted ground
    /// `BAKED_PIECE`). The default.
    #[default]
    Wide,
    /// Pieces no wider than `SMALL_PIECE` tiles a side. Roblox draws a mesh
    /// in less detail the further its part's centre is from the camera, so
    /// a wide piece is drawn simplified (with holes) even under your feet;
    /// a small one's centre is always near the ground it draws. Many more
    /// pieces to upload.
    Small,
}

/// With [`Pieces::Wide`], a piece covers at most this many tiles a side
/// (1024 studs). A part is at most 2048 studs: Roblox clamps a bigger one's
/// size, but its mesh is drawn whole, and what's drawn is culled by the
/// part's box, so a mesh reaching past the clamped box can vanish when the
/// box is out of view (ACF's widest piece was 12,428 studs).
const WIDE_PIECE: i64 = 8;
/// With [`Pieces::Small`], a piece covers at most this many tiles a side.
const SMALL_PIECE: i64 = 2;

/// A map's decoded terrain.
#[derive(Clone, Debug)]
pub struct Terrain {
    /// Chunk size in voxels.
    side: i64,
    /// Chunk position -> (materials, occupancies), indexed `x + side * (z +
    /// side * y)`. All-air chunks are left out.
    chunks: HashMap<[i64; 3], (Vec<u8>, Vec<u8>)>,
    colors: [[u8; 3]; 23],
    /// The group its parts go in.
    pub group: usize,
    /// Custom materials the map draws terrain materials with instead (see
    /// [`Terrain::use_variant`]): colour map and studs per repeat, by
    /// material id.
    variants: [Option<(String, f64)>; 23],
}

/// One piece of terrain surface, ready to upload.
#[derive(Clone, Debug)]
pub struct MeshPiece {
    pub material: u8,
    /// Where the uploaded mesh's centre goes, in studs.
    pub center: [f64; 3],
    /// The piece's bounding box, in studs.
    pub size: [f64; 3],
    pub triangles: usize,
    /// The piece as a glTF file (JSON, buffer embedded), laid out so that
    /// Roblox's importer, which turns models 180° about Y and centres them,
    /// gives back the surface as it is in the map, around `center`.
    pub gltf: Vec<u8>,
    /// The piece's own texture (a PNG painted from above, blending the
    /// materials under it), or `None` to use its material's tiling
    /// [`Terrain::texture`].
    pub texture: Option<Vec<u8>>,
    /// Every tile (of `TILE` voxels a side) its triangles touch. A simplified
    /// triangle can reach into a tile other than the one it is grouped by
    /// (see [`triangle_tiles`]), so all of them are listed here. These are the
    /// candidate tiles for blocks should it not upload ([`Terrain::blocks_in`]);
    /// the caller may drop ones another piece still draws (see
    /// `bot::terrain_assets::fallback_tiles`).
    pub tiles: Vec<[i64; 3]>,
    /// The tiles its triangles are grouped by (their middles' tiles): the
    /// tiles this piece owns, and a subset of [`Self::tiles`]. Kept apart from
    /// `tiles` so a caller can tell which tiles another piece still draws:
    /// when some pieces fail, a failed piece's `tiles` that are only another
    /// piece's home are skipped, so its blocks don't cover that piece's mesh.
    /// A tile skipped this way can leave a gap where this piece's triangle
    /// reached into it; whole-tile blocks can't fill that without an overlay.
    pub home_tiles: Vec<[i64; 3]>,
}

impl Terrain {
    /// Decode `SmoothGrid` and `MaterialColors` (may be empty). `None` for a
    /// grid with no terrain in it.
    pub fn decode(smooth_grid: &[u8], material_colors: &[u8], group: usize) -> Result<Option<Terrain>> {
        let mut terrain = Self::decode_voxels(smooth_grid, material_colors, group)?;
        if let Some(terrain) = &mut terrain {
            terrain.thicken();
        }
        Ok(terrain)
    }

    /// The voxels as stored, before thin terrain is thickened.
    fn decode_voxels(smooth_grid: &[u8], material_colors: &[u8], group: usize) -> Result<Option<Terrain>> {
        let bad = || Error::format("terrain data is damaged");
        if smooth_grid.len() < 2 || smooth_grid[0] != 1 || !(1..=8).contains(&smooth_grid[1]) {
            return Err(Error::format("terrain data is in an unknown format"));
        }
        let side = 1usize << smooth_grid[1];
        let volume = side * side * side;
        let mut colors = DEFAULT_COLORS;
        for (m, color) in colors.iter_mut().enumerate().skip(2) {
            if let Some(c) = material_colors.get(m * 3..m * 3 + 3) {
                *color = [c[0], c[1], c[2]];
            }
        }

        let mut chunks = HashMap::new();
        let mut position = [0i64; 3];
        let mut at = 2;
        while at < smooth_grid.len() {
            let bytes = smooth_grid.get(at..at + 12).ok_or_else(bad)?;
            for (k, p) in position.iter_mut().enumerate() {
                *p += i64::from(i32::from_be_bytes([bytes[k], bytes[3 + k], bytes[6 + k], bytes[9 + k]]));
            }
            at += 12;
            let (mut materials, mut occupancy) = (vec![AIR; volume], vec![0u8; volume]);
            let mut filled = 0;
            while filled < volume {
                let flag = *smooth_grid.get(at).ok_or_else(bad)?;
                at += 1;
                let mut material = flag & 0x3f;
                let mut full = if flag & 0x40 != 0 {
                    at += 1;
                    *smooth_grid.get(at - 1).ok_or_else(bad)?
                } else if material == AIR {
                    0
                } else {
                    255
                };
                let count = if flag & 0x80 != 0 {
                    at += 1;
                    match *smooth_grid.get(at - 1).ok_or_else(bad)? {
                        // A run of one needs no count, so a count of 0 marks
                        // a voxel with one more byte: shoreline water in a
                        // solid voxel, as far as we can tell. The solid
                        // material is what we build, so it's skipped.
                        0 => {
                            at += 1;
                            1
                        }
                        n => usize::from(n) + 1,
                    }
                } else {
                    1
                };
                if usize::from(material) >= MATERIALS.len() || full == 0 {
                    (material, full) = (AIR, 0);
                }
                // Runs fill a chunk exactly; one that overshoots means we've
                // lost track of the format.
                let end = filled + count;
                if end > volume {
                    return Err(bad());
                }
                materials[filled..end].fill(material);
                occupancy[filled..end].fill(full);
                filled = end;
            }
            if materials.iter().any(|&m| m != AIR) {
                chunks.insert(position, (materials, occupancy));
            }
        }
        if chunks.is_empty() {
            return Ok(None);
        }
        Ok(Some(Terrain { side: side as i64, chunks, colors, group, variants: Default::default() }))
    }

    /// Thin terrain: a partly filled voxel with no voxel at least half full of
    /// its kind (ground, or water) among its 26 neighbours, or with nothing
    /// on both sides along some axis (a wall or floor one voxel thick, even
    /// where it meets solid ground), makes no surface at the half-full
    /// threshold everything else uses, though Roblox draws it (a thin sheet,
    /// a tunnel wall, a small lump). Such voxels are made just full enough to
    /// count, so the surface through them comes out as thick as they're full
    /// (as in Roblox), and they're solid for blocks and colliders. Specks
    /// under `THIN_MIN` full are left out.
    fn thicken(&mut self) {
        let side = self.side;
        // Per chunk: (voxel index, new occupancy).
        type Changes = Vec<([i64; 3], Vec<(usize, u8)>)>;
        let changes: Changes = self
            .chunks
            .par_iter()
            .map(|(position, (materials, occupancy))| {
                let mut out = Vec::new();
                for (i, (&m, &o)) in materials.iter().zip(occupancy).enumerate() {
                    if m == AIR || !(THIN_MIN..SOLID).contains(&o) {
                        continue;
                    }
                    let i64 = i as i64;
                    let local = [i64 % side, i64 / (side * side), (i64 / side) % side];
                    let v = [0, 1, 2].map(|k| position[k] * side + local[k]);
                    let same = |d: [i64; 3]| {
                        let (nm, no) = self.voxel([v[0] + d[0], v[1] + d[1], v[2] + d[2]]);
                        if nm == AIR || (nm == WATER) != (m == WATER) {
                            0
                        } else {
                            no
                        }
                    };
                    let near: [i64; 3] = [-1, 0, 1];
                    let alone = near.iter().all(|&dx| near.iter().all(|&dy| near.iter().all(|&dz| same([dx, dy, dz]) < SOLID)));
                    // A wall or sheet one voxel thick: empty on both sides
                    // along some axis (a smooth ground's soft top layer has
                    // ground under it and more of the layer beside it).
                    let sheet = [[1, 0, 0], [0, 1, 0], [0, 0, 1]]
                        .iter()
                        .any(|&[x, y, z]| same([x, y, z]) < THIN_MIN && same([-x, -y, -z]) < THIN_MIN);
                    if alone || sheet {
                        out.push((i, thick(o)));
                    }
                }
                (*position, out)
            })
            .collect();
        for (position, list) in changes {
            if let Some((_, occupancy)) = self.chunks.get_mut(&position) {
                for (i, o) in list {
                    occupancy[i] = o;
                }
            }
        }
    }

    /// Material and occupancy of the voxel at `v` (in voxels).
    fn voxel(&self, v: [i64; 3]) -> (u8, u8) {
        let chunk = v.map(|c| c.div_euclid(self.side));
        let Some((materials, occupancy)) = self.chunks.get(&chunk) else { return (AIR, 0) };
        let [x, y, z] = v.map(|c| c.rem_euclid(self.side));
        let i = (x + self.side * (z + self.side * y)) as usize;
        (materials[i], occupancy[i])
    }

    /// How full the voxel at `v` is (0..1) with `layer`'s material: water, or
    /// anything solid.
    fn density(&self, v: [i64; 3], water: bool) -> f64 {
        let (material, full) = self.voxel(v);
        if material == AIR || (material == WATER) != water {
            return 0.0;
        }
        f64::from(full) / 255.0
    }

    /// Gently bumpy grass over `n` x `n` chunks of `side` voxels, for other
    /// crates' tests (its top is painted ground, its sides tiled).
    #[doc(hidden)]
    pub fn test_ground(n: i64, side: usize) -> Terrain {
        let mut chunks = HashMap::new();
        for cx in 0..n {
            for cz in 0..n {
                let (mut materials, mut occupancy) = (vec![0u8; side * side * side], vec![0u8; side * side * side]);
                for y in 0..side {
                    for z in 0..side {
                        for x in 0..side {
                            let (wx, wz) = ((cx as usize * side + x) as f64, (cz as usize * side + z) as f64);
                            let fill = (6.0 + 0.8 * ((wx * 0.3).sin() + (wz * 0.2).cos()) - y as f64).clamp(0.0, 1.0);
                            if fill > 0.0 {
                                let i = x + side * (z + side * y);
                                materials[i] = 2;
                                occupancy[i] = (fill * 255.0) as u8;
                            }
                        }
                    }
                }
                chunks.insert([cx, 0, cz], (materials, occupancy));
            }
        }
        Terrain { side: side as i64, chunks, colors: DEFAULT_COLORS, group: 1, variants: Default::default() }
    }

    /// The terrain as blocks (see the module docs). As `colliders`, they're
    /// invisible and water is left out.
    pub fn blocks(&self, colliders: bool) -> Vec<J> {
        self.blocks_where(colliders, |_| true, None)
    }

    /// The terrain as blocks where it's in `tiles` (of `TILE` voxels a side),
    /// down to the voxel: a chunk of `side` voxels can hold several tiles, so
    /// filtering whole chunks would also block tiles left to a mesh that did
    /// upload. For a mesh piece that couldn't be uploaded (see
    /// [`MeshPiece::tiles`]); note a tile left to a successful piece is left
    /// out by the caller, so a piece reaching only into it has no fallback
    /// there (see `bot::terrain_assets::fallback_tiles`).
    pub fn blocks_in(&self, tiles: &[[i64; 3]]) -> Vec<J> {
        let tiles: std::collections::HashSet<[i64; 3]> = tiles.iter().copied().collect();
        let side = self.side;
        self.blocks_where(
            false,
            |position| {
                // Quick reject: the tiles this chunk's voxels are in. A chunk
                // can span several, so this only narrows the work; the voxel
                // mask below decides what actually becomes blocks.
                let lo = position.map(|c| (c * side).div_euclid(TILE));
                let hi = position.map(|c| ((c + 1) * side - 1).div_euclid(TILE));
                (lo[0]..=hi[0]).any(|x| (lo[1]..=hi[1]).any(|y| (lo[2]..=hi[2]).any(|z| tiles.contains(&[x, y, z]))))
            },
            Some(&tiles),
        )
    }

    fn blocks_where(
        &self,
        colliders: bool,
        keep: impl Fn(&[i64; 3]) -> bool,
        tiles: Option<&std::collections::HashSet<[i64; 3]>>,
    ) -> Vec<J> {
        let side = self.side as usize;
        let mut positions: Vec<&[i64; 3]> = self.chunks.keys().filter(|p| keep(p)).collect();
        positions.sort();
        // Chunks on every core, kept in order.
        let per_chunk: Vec<Vec<J>> = positions
            .into_par_iter()
            .map(|position| {
                let (materials, occupancy) = &self.chunks[position];
                let raw: Vec<u8> = materials
                    .iter()
                    .zip(occupancy)
                    .map(|(&m, &o)| if m != AIR && o >= SOLID && !(colliders && m == WATER) { m } else { AIR })
                    .collect();
                // Buried is from the whole chunk: a voxel hidden in the real
                // ground stays hidden even where the tile mask cuts a face.
                let buried = self.buried(position, &raw, true);
                let solid: Vec<u8> = match tiles {
                    None => raw,
                    Some(tiles) => {
                        let base = position.map(|c| c * self.side);
                        raw.into_iter()
                            .enumerate()
                            .map(|(i, m)| {
                                if m == AIR {
                                    return AIR;
                                }
                                // Voxels are indexed `x + side * (z + side * y)`:
                                // x = i % side, z = (i / side) % side, y = i / (side*side).
                                // The coordinate array is [x, y, z], not [x, z, y].
                                let v = [i % side, i / (side * side), (i / side) % side];
                                let global = [base[0] + v[0] as i64, base[1] + v[1] as i64, base[2] + v[2] as i64];
                                if tiles.contains(&global.map(|c| c.div_euclid(TILE))) { m } else { AIR }
                            })
                            .collect()
                    }
                };
                let origin = position.map(|c| (c * self.side) as f64 * VOXEL);
                boxes(&solid, &buried, side)
                    .into_iter()
                    .map(|(material, lo, hi)| {
                        let size = [0, 1, 2].map(|k| (hi[k] - lo[k]) as f64 * VOXEL);
                        let centre = [0, 1, 2].map(|k| origin[k] + lo[k] as f64 * VOXEL + size[k] / 2.0);
                        block_row(material, centre, size, self.colors[usize::from(material)], self.group, colliders)
                    })
                    .collect()
            })
            .collect();
        per_chunk.into_iter().flatten().collect()
    }

    /// Which of a chunk's `solid` voxels (see [`Terrain::blocks`]) are buried:
    /// solid ground (not water, which can be seen through) on all six sides,
    /// so no one can see or reach them.
    ///
    /// With `from_below` false, ground only open downward (the underside of
    /// the terrain, a cave's ceiling) counts as buried too: nobody stands on
    /// it or walks into it, so colliders needn't cover it.
    fn buried(&self, position: &[i64; 3], solid: &[u8], from_below: bool) -> Vec<bool> {
        let side = self.side;
        let ground = |m: u8| m != AIR && m != WATER;
        let index = |x: i64, y: i64, z: i64| (x + side * (z + side * y)) as usize;
        // Neighbours in other chunks, looked up the slow way.
        let outside = |v: [i64; 3]| {
            let (m, o) = self.voxel(v);
            ground(m) && o >= SOLID
        };
        let base = position.map(|c| c * side);
        let mut buried = vec![false; solid.len()];
        for y in 0..side {
            for z in 0..side {
                for x in 0..side {
                    if !ground(solid[index(x, y, z)]) {
                        continue;
                    }
                    buried[index(x, y, z)] = [[1, 0, 0], [-1, 0, 0], [0, 1, 0], [0, -1, 0], [0, 0, 1], [0, 0, -1]]
                        .iter()
                        .filter(|d| from_below || d[1] != -1)
                        .all(|d| {
                            let (nx, ny, nz) = (x + d[0], y + d[1], z + d[2]);
                            if (0..side).contains(&nx) && (0..side).contains(&ny) && (0..side).contains(&nz) {
                                ground(solid[index(nx, ny, nz)])
                            } else {
                                outside([base[0] + nx, base[1] + ny, base[2] + nz])
                            }
                        });
                }
            }
        }
        buried
    }

    /// The terrain's surface as mesh pieces (see the module docs), water and
    /// solid materials separately.
    pub fn meshes(&self, layout: Pieces) -> Vec<MeshPiece> {
        let colors = self.surface_colors();
        let (mut pieces, water) = rayon::join(
            || Surface::build(self, false).pieces(Some(&colors), layout),
            || Surface::build(self, true).pieces(None, layout),
        );
        pieces.extend(water);
        pieces
    }

    /// [`Terrain::meshes`] and [`Terrain::colliders`] at once, the solid
    /// surface built (seconds of work) only once. With [`Textures::Roblox`]
    /// no ground is painted: every piece is one material, its UVs laid out
    /// for Roblox's own texture of it (see [`Terrain::roblox_texture`]).
    pub fn shapes(&self, layout: Pieces, detail: Colliders, textures: Textures) -> (Vec<MeshPiece>, Vec<J>) {
        let ((mut pieces, heights), water) = rayon::join(
            || {
                let surface = Surface::build(self, false);
                match textures {
                    Textures::Painted => {
                        let colors = self.surface_colors();
                        let mesh = surface.simplified_painted(&colors);
                        let heights = crossings(&mesh, detail);
                        (surface.pieces_of(mesh, Some(&colors), layout, &[TEXTURE_STUDS; 23]), heights)
                    }
                    Textures::Roblox => {
                        let mesh = surface.simplified();
                        let heights = crossings(&mesh, detail);
                        let studs = std::array::from_fn(|m| self.texture_studs(m as u8));
                        (surface.pieces_of(mesh, None, layout, &studs), heights)
                    }
                }
            },
            || Surface::build(self, true).pieces(None, layout),
        );
        pieces.extend(water);
        (pieces, self.colliders_on(detail, &heights))
    }

    /// Draw `material` with a custom material (a MaterialVariant the map's
    /// MaterialService puts in its place): its colour map `color_map` (an
    /// asset reference), repeating every `studs`.
    pub fn use_variant(&mut self, material: u8, color_map: &str, studs: f64) {
        if let (Some(slot), Some(id)) = (self.variants.get_mut(usize::from(material)), crate::unions::asset_id(color_map)) {
            *slot = Some((id, studs));
        }
    }

    /// The texture `material` shows with [`Textures::Roblox`], and the tint
    /// for it (the mesh's VertexColor). A custom material the map puts in
    /// its place ([`Terrain::use_variant`]) shows its own colour map as it
    /// is: Studio draws it so, whatever colour the map gives the material
    /// (the reference map's Grass is pink, drawn as a green grass photo).
    /// Otherwise Roblox's own texture of it (an image asset anyone can use,
    /// see [`ROBLOX_TEXTURES`]), tinted the map's colour of it: those are
    /// pale, and Roblox multiplies them by that colour. `None` for water and
    /// air, which have none.
    pub fn roblox_texture(&self, material: u8) -> Option<(String, [f64; 3])> {
        if let Some(Some((id, _))) = self.variants.get(usize::from(material)) {
            return Some((id.clone(), [1.0; 3]));
        }
        let id = ROBLOX_TEXTURES.get(usize::from(material)).filter(|id| !id.is_empty())?;
        let tint = self.colors[usize::from(material)].map(|c| f64::from(c) / 255.0);
        Some((id.to_string(), tint))
    }

    /// Studs per repeat of [`Terrain::roblox_texture`].
    fn texture_studs(&self, material: u8) -> f64 {
        match self.variants.get(usize::from(material)) {
            Some(Some((_, studs))) => *studs,
            _ => ROBLOX_TEXTURE_STUDS,
        }
    }

    /// The map's colour of `material` (0..1).
    pub fn color(&self, material: u8) -> [f64; 3] {
        self.colors[usize::from(material).min(22)].map(|c| f64::from(c) / 255.0)
    }

    /// The colour of the ground's top at each voxel column: the materials of
    /// its top two voxels, blended by how full each is (as Roblox blends
    /// terrain materials), 0..1 per channel; and the height of that top.
    fn surface_colors(&self) -> Ground {
        let side = self.side;
        // column -> top two (height, material, occupancy)
        let mut tops: HashMap<[i64; 2], [(i64, u8, u8); 2]> = HashMap::new();
        for (position, (materials, occupancy)) in &self.chunks {
            for y in 0..side {
                for z in 0..side {
                    for x in 0..side {
                        let i = (x + side * (z + side * y)) as usize;
                        let (m, o) = (materials[i], occupancy[i]);
                        if m == AIR || m == WATER {
                            continue;
                        }
                        let column = [position[0] * side + x, position[2] * side + z];
                        let voxel = (position[1] * side + y, m, o);
                        let top = tops.entry(column).or_insert([(i64::MIN, AIR, 0); 2]);
                        if voxel.0 > top[0].0 {
                            *top = [voxel, top[0]];
                        } else if voxel.0 > top[1].0 {
                            top[1] = voxel;
                        }
                    }
                }
            }
        }
        tops.into_iter()
            .map(|(column, top)| {
                let mut sum = [0.0; 3];
                let mut weight = 0.0;
                let mut most = (top[0].1, 0.0);
                for (_, m, o) in top {
                    if m == AIR {
                        continue;
                    }
                    let w = f64::from(o) / 255.0;
                    let c = self.colors[usize::from(m)];
                    for k in 0..3 {
                        sum[k] += w * f64::from(c[k]) / 255.0;
                    }
                    weight += w;
                    if w > most.1 {
                        most = (m, w);
                    }
                }
                (column, (sum.map(|s| s / weight.max(1e-9)), (top[0].0 + 1) as f64 * VOXEL, most.0))
            })
            .collect()
    }

    /// What players stand on when the terrain is shown as meshes (a
    /// SpecialMesh doesn't collide): invisible plates along the top of the
    /// ground where that's safe, and invisible boxes following the voxels
    /// everywhere else.
    ///
    /// A square of columns gets one plate, tilted to its slope, when every
    /// column in it has ground, it's no steeper than `STEEPEST`, its top lies
    /// near one plane, and the ground under the plate is solid all the way
    /// through it (no cave or room just below). Squares of `PLATE_MIN`
    /// columns within `PLATE_ERROR` merge into bigger plates while that
    /// holds; others get a plate of their own within `PLATE_ROUGH`, or are
    /// split into quarters and tried again, down to `PLATE_SMALLEST`.
    /// Walls and ground too steep for that get plates the same way, facing
    /// along x or z (see [`Terrain::wall_plates`]).
    /// What no plate covers (overhangs, edges, rough spots, caves, terrain
    /// around underground rooms, the ground under a plate's layer) gets
    /// boxes of voxels, leaving out ground buried on all sides and ground
    /// only open downward (undersides and ceilings). Water is walked
    /// through, so it gets none.
    ///
    /// [`Colliders::High`] keeps the walls and boxes but fits plates within
    /// `HIGH_ERROR` and refines to `HIGH_SMALLEST` columns: more accurate on
    /// rough/steep ground, at the cost of more parts. With
    /// [`Colliders::Light`], only plates are made, of at least
    /// `LIGHT_SMALLEST` columns and within `LIGHT_ROUGH`, and no boxes: far
    /// fewer parts, still never in a cave or room, but steep ground, edges
    /// and cave walls don't collide.
    pub fn colliders(&self, detail: Colliders) -> Vec<J> {
        let mesh = Surface::build(self, false).simplified_painted(&self.surface_colors());
        self.colliders_on(detail, &crossings(&mesh, detail))
    }

    /// [`Terrain::colliders`], with `crossings` of the drawn surface.
    fn colliders_on(&self, detail: Colliders, crossings: &Crossings) -> Vec<J> {
        let heights = &crossings[0];
        let (smallest, rough, exact) = match detail {
            Colliders::Accurate => (PLATE_SMALLEST, PLATE_ROUGH, PLATE_ERROR),
            Colliders::High => (HIGH_SMALLEST, HIGH_ROUGH, HIGH_ERROR),
            Colliders::Light => (LIGHT_SMALLEST, LIGHT_ROUGH, PLATE_ERROR),
        };
        // Floors: the top of every run of ground in every column (the ground,
        // and under it cave and tunnel floors, the ground in an underground
        // facility, ...), each surface (see `FLOOR_JOIN`) fitted as one. The
        // top as drawn where the surface crosses the column near its top
        // voxel (the voxels' own top is more than 1.5 studs off it for 10%
        // of flat columns and a third or more of steep ones), else the
        // voxels'. A plate stands for its columns' top voxels; the rest gets
        // boxes where it's open to the air (a cliff face or tunnel wall under
        // the plate). The voxel under the top one is at least half a voxel
        // under the ground's top (the top one is at least half full), so its
        // box stays under the plate.
        let runs = self.column_runs();
        let mut ends: Vec<End> = Vec::new();
        for (column, list) in &runs {
            for run in list {
                let near = |h: &&f64| (**h - run.2).abs();
                let drawn = heights.get(column).and_then(|hs| hs.iter().filter(|h| near(h) <= DRAWN_NEAR).min_by(|a, b| near(a).total_cmp(&near(b))));
                ends.push((*column, [column[0], run.1 - 1, column[1]], run.0 as f64 * VOXEL, drawn.copied().unwrap_or(run.2), (run.0, run.1)));
            }
        }
        ends.sort_by_key(|a| a.1);
        let (floors, mut stood) =
            plates_on_surfaces(&ends, Facing::UP, FLOOR_JOIN, smallest, rough, exact, STEEPEST);
        let mut rows: Vec<J> = floors.into_iter().map(|(key, size, plane)| self.plate_row(Facing::UP, key, size, plane)).collect();
        if detail != Colliders::Light {
            let walls = self.wall_plates(crossings, &mut stood, smallest, rough, exact);
            rows.extend(walls.into_iter().map(|(facing, key, size, plane)| self.plate_row(facing, key, size, plane)));
            rows.extend(self.collider_boxes(&stood));
        }
        rows
    }

    /// Plates on walls (and ground too steep or rough for a floor plate):
    /// on the ends of runs of ground along x and z, where the drawn surface
    /// crosses the line near the end and no plate stands for the voxel there
    /// already (`stood`, which gets theirs added); each wall (see
    /// `WALL_JOIN`) fitted as one.
    fn wall_plates(
        &self,
        crossings: &Crossings,
        stood: &mut std::collections::HashSet<[i64; 3]>,
        smallest: i64,
        rough: f64,
        exact: f64,
    ) -> Vec<(Facing, [i64; 2], i64, Plane)> {
        let (along_x, along_z) = rayon::join(|| self.axis_runs(0), || self.axis_runs(2));
        let mut plates = Vec::new();
        for (f, facing) in Facing::WALLS.iter().enumerate() {
            let (runs, heights) = (if facing.axis == 0 { &along_x } else { &along_z }, &crossings[1 + f]);
            // Each run's end this way: its line, the voxel there, and the
            // bottom (the run's other end) and top (as drawn) of the run in
            // heights along the facing.
            let mut ends: Vec<End> = Vec::new();
            for (line, list) in runs {
                for run in list {
                    let (end, face, bottom) = if facing.sign > 0.0 {
                        (run.1 - 1, run.1 as f64 * VOXEL, run.0 as f64 * VOXEL)
                    } else {
                        (run.0, -(run.0 as f64) * VOXEL, -(run.1 as f64) * VOXEL)
                    };
                    let mut voxel = [0i64; 3];
                    voxel[facing.axis] = end;
                    voxel[facing.u] = line[0];
                    voxel[facing.v] = line[1];
                    if stood.contains(&voxel) {
                        continue;
                    }
                    let near = |h: &&f64| (**h - face).abs();
                    let drawn = heights.get(line).and_then(|hs| hs.iter().filter(|h| near(h) <= DRAWN_NEAR).min_by(|a, b| near(a).total_cmp(&near(b))));
                    if let Some(&top) = drawn {
                        ends.push((*line, voxel, bottom, top, (run.0, run.1)));
                    }
                }
            }
            ends.sort_by_key(|a| a.1);
            let (on, voxels) = plates_on_surfaces(&ends, *facing, WALL_JOIN, smallest, rough, exact, WALL_STEEPEST);
            plates.extend(on.into_iter().map(|(key, size, plane)| (*facing, key, size, plane)));
            stood.extend(voxels);
        }
        plates
    }

    /// Each voxel column's runs of solid ground (not water), bottom up:
    /// (lowest voxel, voxel above the highest, top in studs).
    fn column_runs(&self) -> HashMap<[i64; 2], Vec<Run>> {
        self.axis_runs(1)
    }

    /// As [`Terrain::column_runs`], along `axis`, by the line's voxel
    /// coordinates on the other two axes (in order); the top in studs is
    /// the last voxel's far side but along y.
    fn axis_runs(&self, axis: usize) -> HashMap<[i64; 2], Vec<Run>> {
        let side = self.side;
        let (u, v) = match axis {
            0 => (1, 2),
            1 => (0, 2),
            _ => (0, 1),
        };
        let per_chunk: Vec<Vec<([i64; 2], Run)>> = self
            .chunks
            .par_iter()
            .map(|(position, (materials, occupancy))| {
                let mut out = Vec::new();
                for j in 0..side {
                    for i in 0..side {
                        let column = [position[u] * side + i, position[v] * side + j];
                        let mut run: Option<Run> = None;
                        let mut l = [0i64; 3];
                        (l[u], l[v]) = (i, j);
                        for t in 0..side {
                            l[axis] = t;
                            let i = (l[0] + side * (l[2] + side * l[1])) as usize;
                            let (m, o) = (materials[i], occupancy[i]);
                            let world = position[axis] * side + t;
                            if m != AIR && m != WATER && o >= SOLID {
                                let full = if axis == 1 { f64::from(o) / 255.0 } else { 1.0 };
                                let top = (world as f64 + full) * VOXEL;
                                run = Some(match run {
                                    Some((lo, _, _)) => (lo, world + 1, top),
                                    None => (world, world + 1, top),
                                });
                            } else if let Some(done) = run.take() {
                                out.push((column, done));
                            }
                        }
                        if let Some(done) = run {
                            out.push((column, done));
                        }
                    }
                }
                out
            })
            .collect();
        let mut runs: HashMap<[i64; 2], Vec<Run>> = HashMap::new();
        for (column, run) in per_chunk.into_iter().flatten() {
            runs.entry(column).or_default().push(run);
        }
        // Join runs that continue into the chunk above.
        for list in runs.values_mut() {
            list.sort_by_key(|run| run.0);
            let mut joined: Vec<Run> = Vec::with_capacity(list.len());
            for run in list.drain(..) {
                match joined.last_mut() {
                    Some(last) if last.1 == run.0 => *last = (last.0, run.1, run.2),
                    _ => joined.push(run),
                }
            }
            *list = joined;
        }
        runs
    }

    /// Invisible boxes over the solid ground (not water) that `covered`
    /// doesn't cover (column -> voxel range under a plate), leaving out
    /// ground buried on all sides. Materials don't matter here, so boxes
    /// span them.
    fn collider_boxes(&self, stood: &std::collections::HashSet<[i64; 3]>) -> Vec<J> {
        const GROUND: u8 = 2;
        let side = self.side as usize;
        let mut positions: Vec<&[i64; 3]> = self.chunks.keys().collect();
        positions.sort();
        let per_chunk: Vec<Vec<J>> = positions
            .into_par_iter()
            .map(|position| {
                let (materials, occupancy) = &self.chunks[position];
                let mut solid: Vec<u8> = materials
                    .iter()
                    .zip(occupancy)
                    .map(|(&m, &o)| if m != AIR && m != WATER && o >= SOLID { GROUND } else { AIR })
                    .collect();
                let mut buried = self.buried(position, &solid, false);
                // Ground a plate stands for needs no box.
                for (i, voxel) in solid.iter_mut().enumerate() {
                    if *voxel == AIR {
                        continue;
                    }
                    let (x, y, z) = (i % side, i / (side * side), (i / side) % side);
                    let column = [position[0] * self.side + x as i64, position[2] * self.side + z as i64];
                    let world = position[1] * self.side + y as i64;
                    if stood.contains(&[column[0], world, column[1]]) {
                        *voxel = AIR;
                        buried[i] = true;
                    }
                }
                let origin = position.map(|c| (c * self.side) as f64 * VOXEL);
                boxes(&solid, &buried, side)
                    .into_iter()
                    .map(|(material, lo, hi)| {
                        let size = [0, 1, 2].map(|k| (hi[k] - lo[k]) as f64 * VOXEL);
                        let centre = [0, 1, 2].map(|k| origin[k] + lo[k] as f64 * VOXEL + size[k] / 2.0);
                        block_row(material, centre, size, self.colors[usize::from(material)], self.group, true)
                    })
                    .collect()
            })
            .collect();
        per_chunk.into_iter().flatten().collect()
    }

    /// An invisible plate facing `facing` on `plane` over the square of
    /// `size` lines at `key` (in squares of that size).
    fn plate_row(&self, facing: Facing, key: [i64; 2], size: i64, plane: Plane) -> J {
        let width = (size as f64) * VOXEL;
        let (cx, cz) = ((key[0] as f64 + 0.5) * width, (key[1] as f64 + 0.5) * width);
        let (a, b) = (plane.a, plane.b);
        let up = unit([-a, 1.0, -b]);
        let right = unit([1.0, a, 0.0]);
        let back = cross(right, up);
        // Long enough along the slope to cover the square's footprint.
        let along_x = width * (1.0 + a * a).sqrt() + 2.0 * PLATE_OVERLAP;
        let along_z = width / back[2].abs() + 2.0 * PLATE_OVERLAP;
        let size = [along_x.min(2048.0), plane.thickness, along_z.min(2048.0)];
        let top = [cx, plane.at(cx, cz), cz];
        let centre = facing.world([0, 1, 2].map(|k| top[k] - up[k] * plane.thickness / 2.0));
        let (right, up, back) = (facing.world(right), facing.world(up), facing.world(back));
        // A mirrored facing makes the axes left-handed: turn one round (the
        // box is the same).
        let back = if dot3(cross(right, up), back) < 0.0 { back.map(|c| -c) } else { back };
        json!([
            "TerrainCollider",
            "Part",
            [centre[0], centre[1], centre[2], right[0], up[0], back[0], right[1], up[1], back[1], right[2], up[2], back[2]],
            size,
            [0.5, 0.5, 0.5],
            "SmoothPlastic",
            1,
            0,
            true,
            false,
            "Block",
            false,
            [],
            ["Smooth", "Smooth", "Smooth", "Smooth", "Smooth", "Smooth"],
            [],
            self.group,
            []
        ])
    }

    /// Materials used by [`Terrain::meshes`]' pieces need these textures: a
    /// PNG for `material`, tiling, in the map's colour for it.
    pub fn texture(&self, material: u8) -> Vec<u8> {
        texture_png(material, self.colors[usize::from(material).min(22)])
    }
}

impl MeshPiece {
    /// The part row that shows this piece: an anchored part at `center` with
    /// a SpecialMesh of the uploaded mesh and texture. It can't be walked on
    /// (the collider blocks are for that).
    pub fn row(&self, mesh_id: &str, texture_id: &str, group: usize) -> J {
        self.row_tinted(mesh_id, Some(texture_id), [1.0; 3], [1.0; 3], group)
    }

    /// [`MeshPiece::row`] with the texture tinted `tint` (the mesh's
    /// VertexColor), or with no texture, showing the part's `color`.
    pub fn row_tinted(&self, mesh_id: &str, texture_id: Option<&str>, tint: [f64; 3], color: [f64; 3], group: usize) -> J {
        let texture = texture_id.map(|id| format!("rbxassetid://{id}")).unwrap_or_default();
        let water = self.material == WATER;
        let name = match (water, &self.texture) {
            (true, _) => "Water",
            (false, Some(_)) => "Terrain",
            (false, None) => MATERIALS[usize::from(self.material)],
        };
        let size = self.size.map(|s| s.max(0.05));
        json!([
            name,
            "Part",
            [self.center[0], self.center[1], self.center[2], 1, 0, 0, 0, 1, 0, 0, 0, 1],
            size,
            color,
            "SmoothPlastic",
            if water { WATER_TRANSPARENCY } else { 0.0 },
            0,
            false,
            !water,
            "Block",
            ["SpecialMesh", "FileMesh", format!("rbxassetid://{mesh_id}"), texture, [1, 1, 1], [0, 0, 0], tint],
            [],
            ["Smooth", "Smooth", "Smooth", "Smooth", "Smooth", "Smooth"],
            [],
            group,
            []
        ])
    }
}

/// A block as a part row.
fn block_row(material: u8, centre: [f64; 3], size: [f64; 3], color: [u8; 3], group: usize, collider: bool) -> J {
    let water = material == WATER;
    let color = color.map(|c| f64::from(c) / 255.0);
    let name = if collider { "TerrainCollider" } else { MATERIALS[usize::from(material)] };
    let (part_material, transparency) = match (collider, water) {
        (true, _) => ("SmoothPlastic", 1.0),
        (false, true) => ("Glass", 0.5),
        (false, false) => (MATERIALS[usize::from(material)], 0.0),
    };
    json!([
        name,
        "Part",
        [centre[0], centre[1], centre[2], 1, 0, 0, 0, 1, 0, 0, 0, 1],
        size,
        color,
        part_material,
        transparency,
        0,
        !water,
        !water && !collider,
        "Block",
        false,
        [],
        ["Smooth", "Smooth", "Smooth", "Smooth", "Smooth", "Smooth"],
        [],
        group,
        []
    ])
}

/// A chunk's solid voxels (materials by index `x + side * (z + side * y)`,
/// 0 for none) as boxes of one material: `(material, low corner, high
/// corner)` in voxels, with x, y, z axes. Greedy: each box grows along x,
/// then z, then y as far as it stays one material. `buried` voxels (hidden
/// inside the ground) are left out: every box is made of voxels that touch
/// the air.
fn boxes(voxels: &[u8], buried: &[bool], side: usize) -> Vec<(u8, [usize; 3], [usize; 3])> {
    let index = |x: usize, y: usize, z: usize| x + side * (z + side * y);
    let mut used = vec![false; voxels.len()];
    let free = |used: &[bool], x: usize, y: usize, z: usize, m: u8| {
        let i = index(x, y, z);
        voxels[i] == m && !used[i] && !buried[i]
    };
    let mut out = Vec::new();
    for y in 0..side {
        for z in 0..side {
            for x in 0..side {
                let m = voxels[index(x, y, z)];
                if m == 0 || used[index(x, y, z)] || buried[index(x, y, z)] {
                    continue;
                }
                let mut x1 = x + 1;
                while x1 < side && free(&used, x1, y, z, m) {
                    x1 += 1;
                }
                let mut z1 = z + 1;
                while z1 < side && (x..x1).all(|i| free(&used, i, y, z1, m)) {
                    z1 += 1;
                }
                let mut y1 = y + 1;
                while y1 < side && (z..z1).all(|k| (x..x1).all(|i| free(&used, i, y1, k, m))) {
                    y1 += 1;
                }
                for yy in y..y1 {
                    for zz in z..z1 {
                        for xx in x..x1 {
                            used[index(xx, yy, zz)] = true;
                        }
                    }
                }
                out.push((m, [x, y, z], [x1, y1, z1]));
            }
        }
    }
    out
}

/// How full a thin voxel `o` (of 255, under half) must count as for the
/// surface through it, at the half-full threshold between its centre and empty
/// neighbours, to be `o / 255` of a voxel thick.
fn thick(o: u8) -> u8 {
    (0.5 / (1.0 - f64::from(o) / 510.0) * 255.0).ceil().min(255.0) as u8
}

/// A height plane `h = a x + b z + c` (studs), fitted to points, with the
/// largest distance (in height) of any of them from it.
#[derive(Clone, Copy, Debug)]
struct Plane {
    a: f64,
    b: f64,
    c: f64,
    error: f64,
    /// How thick a collider plate on it is (studs).
    thickness: f64,
}

impl Plane {
    /// Least-squares fit to `[x, z, h]` points (flat at their mean height if
    /// they don't span a plane).
    fn fit(points: &[[f64; 3]]) -> Plane {
        let n = points.len() as f64;
        if points.is_empty() {
            return Plane { a: 0.0, b: 0.0, c: 0.0, error: 0.0, thickness: PLATE_THICKNESS };
        }
        // Centred, so the system stays well conditioned far from the origin.
        let mean = [0, 1, 2].map(|k| points.iter().map(|p| p[k]).sum::<f64>() / n);
        let (mut xx, mut xz, mut zz, mut xh, mut zh) = (0.0, 0.0, 0.0, 0.0, 0.0);
        for p in points {
            let (x, z, h) = (p[0] - mean[0], p[1] - mean[1], p[2] - mean[2]);
            xx += x * x;
            xz += x * z;
            zz += z * z;
            xh += x * h;
            zh += z * h;
        }
        let det = xx * zz - xz * xz;
        let (a, b) = if det.abs() > 1e-9 { ((xh * zz - zh * xz) / det, (zh * xx - xh * xz) / det) } else { (0.0, 0.0) };
        let c = mean[2] - a * mean[0] - b * mean[1];
        let error = points.iter().map(|p| (p[2] - (a * p[0] + b * p[1] + c)).abs()).fold(0.0, f64::max);
        Plane { a, b, c, error, thickness: PLATE_THICKNESS }
    }

    fn at(&self, x: f64, z: f64) -> f64 {
        self.a * x + self.b * z + self.c
    }
}

// --- the smooth surface -------------------------------------------------------

/// A quad of the surface: four cell vertices, counter-clockwise seen from
/// outside, and the material of the solid voxel it faces out of.
struct Quad {
    cells: [[i64; 3]; 4],
    material: u8,
}

/// The terrain's surface by surface nets: one vertex per cell (the cube
/// between eight voxel centres) that the surface passes through, at the
/// average of where it crosses the cell's edges; and one quad per pair of
/// neighbouring voxels on either side of it.
struct Surface {
    /// Cell -> vertex position (studs).
    vertices: HashMap<[i64; 3], [f64; 3]>,
    quads: Vec<Quad>,
}

/// A triangle mesh, with each triangle's material.
struct Mesh {
    positions: Vec<[f64; 3]>,
    triangles: Vec<[u32; 3]>,
    materials: Vec<u8>,
}

impl Surface {
    fn build(terrain: &Terrain, water: bool) -> Surface {
        let inside = |v: [i64; 3]| terrain.density(v, water) >= 0.5;
        let mut positions: Vec<&[i64; 3]> = terrain.chunks.keys().collect();
        positions.sort();
        // Chunks on every core, kept in order.
        let per_chunk: Vec<Vec<Quad>> = positions
            .into_par_iter()
            .map(|position| {
                let mut quads = Vec::new();
                let base = position.map(|c| c * terrain.side);
                let side = terrain.side;
                for y in 0..side {
                    for z in 0..side {
                        for x in 0..side {
                            let a = [base[0] + x, base[1] + y, base[2] + z];
                            if !inside(a) {
                                continue;
                            }
                            let material = terrain.voxel(a).0;
                            for k in 0..3 {
                                for step in [-1i64, 1] {
                                    let mut b = a;
                                    b[k] += step;
                                    if inside(b) {
                                        continue;
                                    }
                                    // The four cells around the edge a-b.
                                    let lo = if step > 0 { a } else { b };
                                    let (u, v) = ((k + 1) % 3, (k + 2) % 3);
                                    let cell = |du: i64, dv: i64| {
                                        let mut c = lo;
                                        c[u] += du - 1;
                                        c[v] += dv - 1;
                                        c
                                    };
                                    // Counter-clockwise about +k; flip if the
                                    // outside is on the - side.
                                    let mut cells = [cell(0, 0), cell(1, 0), cell(1, 1), cell(0, 1)];
                                    if step < 0 {
                                        cells.reverse();
                                    }
                                    quads.push(Quad { cells, material });
                                }
                            }
                        }
                    }
                }
                quads
            })
            .collect();
        let mut quads: Vec<Quad> = per_chunk.into_iter().flatten().collect();

        let mut cells: Vec<[i64; 3]> = quads.iter().flat_map(|q| q.cells).collect();
        cells.par_sort_unstable();
        cells.dedup();
        type CellMap<T> = HashMap<[i64; 3], T>;
        let (vertices, surface_materials): (CellMap<[f64; 3]>, CellMap<u8>) = cells
            .into_par_iter()
            .map(|cell| ((cell, cell_vertex(terrain, cell, water)), (cell, cell_material(terrain, cell, water))))
            .unzip();
        // Each quad shows the material most of its corners' cells show (the
        // voxel it faces out of when they're split), which also rounds off
        // the voxel-grid stairs along material borders.
        for quad in &mut quads {
            let votes = quad.cells.map(|c| surface_materials[&c]);
            let count = |m: u8| votes.iter().filter(|&&v| v == m).count();
            let best = votes.iter().copied().max_by_key(|&m| count(m)).unwrap_or(quad.material);
            if count(best) >= 2 && count(best) > count(quad.material) {
                quad.material = best;
            }
        }
        smooth_materials(&mut quads);
        Surface { vertices, quads }
    }

    /// The surface cut into pieces: simplified as one mesh (see
    /// [`decimate`]; materials only mark triangles, so their borders can't
    /// open gaps), then split by material and by tiles of `TILE` voxels taken
    /// in Z-order, packed into pieces up to `MAX_TRIANGLES` (with
    /// [`Pieces::Small`], a piece also ends where a block of `SMALL_PIECE`
    /// tiles a side does; Z-order takes each block's tiles together).
    /// With `colors` (the solid surface), the top of the ground no steeper
    /// than `BAKED_STEEPEST` (see [`mark_painted`]) goes into pieces by place
    /// alone, each with its own texture painted from those colours
    /// ([`baked_piece`]), so materials fade into each other; steeper faces
    /// (where a texture painted from above would smear) and water go into
    /// pieces of one material with its tiling texture.
    fn pieces(&self, colors: Option<&Ground>, layout: Pieces) -> Vec<MeshPiece> {
        let mesh = match colors {
            Some(ground) => self.simplified_painted(ground),
            None => self.simplified(),
        };
        self.pieces_of(mesh, colors, layout, &[TEXTURE_STUDS; 23])
    }

    /// The surface as one mesh, simplified (see [`decimate`]).
    fn simplified(&self) -> Mesh {
        let mut mesh = self.mesh();
        decimate(&mut mesh, SIMPLIFY_STUDS);
        mesh
    }

    /// [`Surface::simplified`], with the triangles to be painted from above
    /// (`ground`: the columns' tops) marked `PAINTED` in their material
    /// first: simplifying keeps the border between painted and tiled ground
    /// as it keeps a border between materials, at the voxels' scale. Marked
    /// after simplifying, by each big triangle's slope, painted and tiled
    /// ground (often other colours: snow sides under rock-dusted tops) met
    /// in long straight edges, big flat shards of one on the other.
    fn simplified_painted(&self, ground: &Ground) -> Mesh {
        let mut mesh = self.mesh();
        mark_painted(&mut mesh, ground);
        decimate(&mut mesh, SIMPLIFY_STUDS);
        mesh
    }

    /// [`Surface::pieces`] of the simplified `mesh`, each material's tiling
    /// texture repeating every `studs` (by material id).
    fn pieces_of(&self, mesh: Mesh, colors: Option<&Ground>, layout: Pieces, studs: &[f64; 23]) -> Vec<MeshPiece> {
        let normals = vertex_normals(&mesh);
        let tile_studs = TILE as f64 * VOXEL;
        // Group key: None for baked ground (marked by `mark_painted`), else
        // the material. Keep the original floor rule: changing it would move
        // triangles between pieces and change every affected glTF (and so
        // its asset cache key). `triangle_tiles` covers both sides of a tile
        // line instead, so this grouping stays inside `tiles`.
        let mut groups: HashMap<Option<u8>, HashMap<[i64; 3], Vec<u32>>> = HashMap::new();
        for (i, t) in mesh.triangles.iter().enumerate() {
            let p = t.map(|v| mesh.positions[v as usize]);
            let centre = [0, 1, 2].map(|k| (p[0][k] + p[1][k] + p[2][k]) / 3.0);
            let tile = centre.map(|c| (c / tile_studs).floor() as i64);
            let material = mesh.materials[i];
            let key = if colors.is_some() && material & PAINTED != 0 { None } else { Some(material & !PAINTED) };
            groups.entry(key).or_default().entry(tile).or_default().push(i as u32);
        }
        let mut keys: Vec<Option<u8>> = groups.keys().copied().collect();
        keys.sort();
        let mut pieces = Vec::new();
        for key in keys {
            let mut tiles: Vec<([i64; 3], Vec<u32>)> = groups.remove(&key).unwrap().into_iter().collect();
            tiles.sort_by_key(|(tile, _)| morton(*tile));
            let make = |triangles: &[u32]| match (key, colors) {
                (Some(material), _) => piece(material, &mesh, &normals, triangles, studs[usize::from(material).min(22)]),
                (None, Some(colors)) => baked_piece(&mesh, &normals, triangles, colors),
                (None, None) => unreachable!(),
            };
            let block = |tile: [i64; 3]| match (layout, key) {
                // Painted ground: pieces small enough for its texture to be
                // sharp (see `BAKED_PIECE`).
                (Pieces::Wide, None) => Some(tile.map(|c| c.div_euclid(BAKED_PIECE))),
                (Pieces::Wide, Some(_)) => Some(tile.map(|c| c.div_euclid(WIDE_PIECE))),
                (Pieces::Small, _) => Some(tile.map(|c| c.div_euclid(SMALL_PIECE))),
            };
            let mut current: Vec<u32> = Vec::new();
            let mut current_home: Vec<[i64; 3]> = Vec::new();
            let mut current_block = None;
            let mut finish = |current: &mut Vec<u32>, current_home: &mut Vec<[i64; 3]>| {
                let mut piece = make(current);
                piece.tiles = triangle_tiles(&mesh, current);
                current_home.sort_unstable();
                current_home.dedup();
                piece.home_tiles = std::mem::take(current_home);
                pieces.push(piece);
                current.clear();
            };
            for (tile, triangles) in tiles {
                if block(tile) != current_block && !current.is_empty() {
                    finish(&mut current, &mut current_home);
                }
                current_block = block(tile);
                for part in triangles.chunks(MAX_TRIANGLES) {
                    if current.len() + part.len() > MAX_TRIANGLES {
                        finish(&mut current, &mut current_home);
                    }
                    current.extend_from_slice(part);
                    current_home.push(tile);
                }
            }
            if !current.is_empty() {
                finish(&mut current, &mut current_home);
            }
        }
        pieces
    }

    /// The quads as one triangle mesh, vertices shared, each triangle marked
    /// with its material.
    fn mesh(&self) -> Mesh {
        let mut index: HashMap<[i64; 3], u32> = HashMap::new();
        let (mut positions, mut triangles, mut materials) = (Vec::new(), Vec::new(), Vec::new());
        for quad in &self.quads {
            let ids = quad.cells.map(|cell| {
                *index.entry(cell).or_insert_with(|| {
                    positions.push(self.vertices[&cell]);
                    (positions.len() - 1) as u32
                })
            });
            triangles.push([ids[0], ids[1], ids[2]]);
            triangles.push([ids[0], ids[2], ids[3]]);
            materials.extend([quad.material, quad.material]);
        }
        Mesh { positions, triangles, materials }
    }
}

/// The tile a position along one axis belongs to when it is within a hair of
/// a tile line: it counts as on that line. Mesh positions are f64 here but are
/// stored as f32 in glTF ([`gltf`]), so a vertex on a line can read back a hair
/// to either side. The read-back checks in `audit` use this rule, and
/// [`triangle_tiles`] covers it as well as the converter's floor grouping.
pub(super) fn tile_of(c: f64) -> i64 {
    const SNAP: f64 = 0.01; // studs
    let tile_studs = TILE as f64 * VOXEL;
    let at = c / tile_studs;
    let nearest = at.round();
    if (at - nearest).abs() * tile_studs <= SNAP {
        nearest as i64
    } else {
        at.floor() as i64
    }
}

/// Every tile a piece's triangles touch, in a fixed order. Triangles are put
/// into pieces by the floor of their middle's tile, but simplification keeps
/// edges up to [`LONGEST_EDGE`] long, so a triangle can cross into a
/// neighbouring tile. These are the tiles blocks may cover should the piece
/// not upload ([`Terrain::blocks_in`]); listing only the middle's tile would
/// leave the rest of a crossing triangle without a candidate fallback.
/// Whether those candidates survive a partial upload failure is up to the
/// caller.
///
/// The lower end uses the converter's floor rule (so every grouped tile is
/// listed); the upper end uses [`tile_of`]'s snap (so a vertex a hair below a
/// tile line, which reads back on the line, is listed too). This is a tiny
/// conservative superset on fallback tiles only — it does not move triangles
/// between pieces or change any uploaded glTF.
fn triangle_tiles(mesh: &Mesh, triangles: &[u32]) -> Vec<[i64; 3]> {
    let tile_studs = TILE as f64 * VOXEL;
    // A set keeps only distinct tiles from the start: a Vec pushed once per
    // triangle would keep a huge capacity after `dedup` (one huge piece can
    // add tens of thousands of entries before collapsing to a few tiles).
    let mut out = std::collections::BTreeSet::new();
    for &t in triangles {
        let corners = mesh.triangles[t as usize].map(|v| mesh.positions[v as usize]);
        let lo = [0, 1, 2].map(|k| corners.iter().map(|p| p[k]).fold(f64::MAX, f64::min));
        let hi = [0, 1, 2].map(|k| corners.iter().map(|p| p[k]).fold(f64::MIN, f64::max));
        let from = lo.map(|c| (c / tile_studs).floor() as i64);
        let to = hi.map(tile_of);
        for x in from[0]..=to[0] {
            for y in from[1]..=to[1] {
                for z in from[2]..=to[2] {
                    out.insert([x, y, z]);
                }
            }
        }
    }
    out.into_iter().collect()
}

/// The end of a run of ground a plate may go on, facing its way: its line
/// (the grid of the other two axes), the voxel there, the run's bottom (its
/// other end) and top (as drawn) in heights along the facing, and the run
/// (its voxels along the axis).
type End = ([i64; 2], [i64; 3], f64, f64, (i64, i64));

/// Plates on the surfaces made of `ends` (facing `facing`): ends in
/// neighbouring lines within `join` voxels of each other, whose runs overlap
/// (share a voxel's height: the ground goes on from one to the other, as on
/// a slope; a floor and the crust over it, air between, don't), are one
/// surface,
/// each fitted by [`plates_on`] (`smallest`, `rough`, `steepest`); a line
/// with more than one end in a surface (it folds back over itself) has the
/// rest fitted after, as surfaces of their own. With the voxels the plates
/// stand for. `ends` in a fixed order (plates come out the same each time).
#[allow(clippy::type_complexity)]
fn plates_on_surfaces(
    ends: &[End],
    facing: Facing,
    join: i64,
    smallest: i64,
    rough: f64,
    exact: f64,
    steepest: f64,
) -> (Vec<([i64; 2], i64, Plane)>, std::collections::HashSet<[i64; 3]>) {
    let mut plates = Vec::new();
    let mut stood = std::collections::HashSet::new();
    let mut left: Vec<usize> = (0..ends.len()).collect();
    for _ in 0..4 {
        if left.is_empty() {
            break;
        }
        let mut by_line: HashMap<[i64; 2], Vec<usize>> = HashMap::new();
        for &i in &left {
            by_line.entry(ends[i].0).or_default().push(i);
        }
        let mut parent: HashMap<usize, usize> = left.iter().map(|&i| (i, i)).collect();
        fn root(parent: &mut HashMap<usize, usize>, mut i: usize) -> usize {
            while parent[&i] != i {
                let up = parent[&parent[&i]];
                parent.insert(i, up);
                i = up;
            }
            i
        }
        for &i in &left {
            let (line, voxel, _, _, run) = ends[i];
            for d in [[1, 0], [0, 1]] {
                for &j in by_line.get(&[line[0] + d[0], line[1] + d[1]]).into_iter().flatten() {
                    let other = ends[j].4;
                    if (ends[j].1[facing.axis] - voxel[facing.axis]).abs() <= join && run.0.max(other.0) < run.1.min(other.1) {
                        let (a, b) = (root(&mut parent, i), root(&mut parent, j));
                        parent.insert(a, b);
                    }
                }
            }
        }
        let mut surfaces: HashMap<usize, Vec<usize>> = HashMap::new();
        for &i in &left {
            let r = root(&mut parent, i);
            surfaces.entry(r).or_default().push(i);
        }
        let mut surfaces: Vec<Vec<usize>> = surfaces.into_values().collect();
        surfaces.iter_mut().for_each(|s| s.sort_unstable());
        surfaces.sort_by_key(|s| s[0]);
        // One end per line in each surface; the others wait for the next
        // round. Big enough for a plate: at least `smallest` squared lines.
        let done: Vec<(Vec<([i64; 2], i64, Plane)>, Vec<[i64; 3]>, Vec<usize>)> = surfaces
            .par_iter()
            .map(|surface| {
                let mut tops: HashMap<[i64; 2], (f64, f64)> = HashMap::new();
                let mut voxels: HashMap<[i64; 2], [i64; 3]> = HashMap::new();
                let mut later = Vec::new();
                for &i in surface {
                    let (line, voxel, bottom, top, _) = ends[i];
                    match tops.entry(line) {
                        std::collections::hash_map::Entry::Vacant(e) => {
                            e.insert((bottom, top));
                            voxels.insert(line, voxel);
                        }
                        std::collections::hash_map::Entry::Occupied(_) => later.push(i),
                    }
                }
                if (tops.len() as i64) < smallest * smallest {
                    return (Vec::new(), Vec::new(), later);
                }
                let on = plates_on(&tops, smallest, rough, exact, steepest);
                let mut covered = Vec::new();
                for (key, size, _) in &on {
                    for u in key[0] * size..(key[0] + 1) * size {
                        for v in key[1] * size..(key[1] + 1) * size {
                            covered.extend(voxels.get(&[u, v]).copied());
                        }
                    }
                }
                (on, covered, later)
            })
            .collect();
        left.clear();
        for (on, covered, later) in done {
            plates.extend(on);
            stood.extend(covered);
            left.extend(later);
        }
        left.sort_unstable();
    }
    plates.sort_by_key(|(key, size, _)| (key[0] * size, key[1] * size));
    (plates, stood)
}

/// Plates over the columns in `tops` (column -> bottom and top of its run
/// of ground, studs): squares of `PLATE_MIN` columns within `PLATE_ERROR` of
/// a plane merge into bigger plates; others get a plate of their own if
/// within `rough`, or are split in four and tried again, down to `smallest`;
/// none steeper than `steepest` (degrees; see [`Terrain::colliders`]).
fn plates_on(tops: &HashMap<[i64; 2], (f64, f64)>, smallest: i64, rough: f64, exact_error: f64, steepest: f64) -> Vec<([i64; 2], i64, Plane)> {
    // The plane for a plate over the square of `size` columns at `key`,
    // if one may go there, with the ground within `error` of it.
    let fit = |key: [i64; 2], size: i64, error: f64| -> Option<Plane> {
        let mut columns = Vec::with_capacity((size * size) as usize);
        for x in key[0] * size..(key[0] + 1) * size {
            for z in key[1] * size..(key[1] + 1) * size {
                let &(bottom, top) = tops.get(&[x, z])?;
                columns.push(([(x as f64 + 0.5) * VOXEL, (z as f64 + 0.5) * VOXEL, top], bottom));
            }
        }
        let plane = Plane::fit(&columns.iter().map(|c| c.0).collect::<Vec<_>>());
        let up = unit([-plane.a, 1.0, -plane.b])[1];
        let walkable = up >= steepest.to_radians().cos();
        // As thick as the ground under it allows (measured across the
        // slope), up to PLATE_THICKNESS, so it never reaches out of the
        // ground's underside into a cave or room below.
        let depth = columns.iter().map(|(p, bottom)| plane.at(p[0], p[1]) - bottom).fold(f64::INFINITY, f64::min);
        let thickness = (depth * up).min(PLATE_THICKNESS);
        (walkable && plane.error <= error && thickness >= PLATE_THINNEST).then_some(Plane { thickness, ..plane })
    };
    let mut plates: Vec<([i64; 2], i64, Plane)> = Vec::new();
    // Squares of PLATE_MIN within PLATE_ERROR can merge into bigger
    // plates. Others get a plate of their own if within PLATE_ROUGH, or
    // are split in four and tried again, down to PLATE_SMALLEST.
    let mut open: HashMap<[i64; 2], Plane> = HashMap::new();
    let mut keys: Vec<[i64; 2]> = tops.keys().map(|c| c.map(|v| v.div_euclid(PLATE_MIN))).collect();
    keys.sort();
    keys.dedup();
    let mut pending: Vec<([i64; 2], i64)> = keys.into_iter().map(|key| (key, PLATE_MIN)).collect();
    while !pending.is_empty() {
        // (square, size, plane that can merge, plane of its own)
        type Tried = Vec<([i64; 2], i64, Option<Plane>, Option<Plane>)>;
        let tried: Tried = pending
            .par_iter()
            .map(|&(key, size)| {
                let exact = if size == PLATE_MIN { fit(key, size, exact_error) } else { None };
                let rough = if exact.is_none() { fit(key, size, rough) } else { None };
                (key, size, exact, rough)
            })
            .collect();
        pending = Vec::new();
        for (key, size, exact, rough) in tried {
            if let Some(plane) = exact {
                open.insert(key, plane);
            } else if let Some(plane) = rough {
                plates.push((key, size, plane));
            } else if size > smallest {
                for d in [[0, 0], [1, 0], [0, 1], [1, 1]] {
                    let child = [key[0] * 2 + d[0], key[1] * 2 + d[1]];
                    let (x, z) = (child[0] * size / 2, child[1] * size / 2);
                    // Only quarters that have some ground.
                    if (x..x + size / 2).any(|x| (z..z + size / 2).any(|z| tops.contains_key(&[x, z]))) {
                        pending.push((child, size / 2));
                    }
                }
            }
        }
    }
    let mut size = PLATE_MIN;
    while size * 2 <= PLATE_MAX && !open.is_empty() {
        let mut parents: Vec<[i64; 2]> = open.keys().map(|k| k.map(|v| v.div_euclid(2))).collect();
        parents.sort();
        parents.dedup();
        let merged: Vec<([i64; 2], Option<Plane>)> = parents
            .into_par_iter()
            .map(|parent| {
                let whole = [[0, 0], [1, 0], [0, 1], [1, 1]]
                    .iter()
                    .all(|d| open.contains_key(&[parent[0] * 2 + d[0], parent[1] * 2 + d[1]]));
                (parent, if whole { fit(parent, size * 2, exact_error) } else { None })
            })
            .collect();
        let mut next = HashMap::new();
        for (parent, plane) in merged {
            match plane {
                Some(plane) => {
                    next.insert(parent, plane);
                }
                None => {
                    for d in [[0, 0], [1, 0], [0, 1], [1, 1]] {
                        let child = [parent[0] * 2 + d[0], parent[1] * 2 + d[1]];
                        if let Some(plane) = open.get(&child) {
                            plates.push((child, size, *plane));
                        }
                    }
                }
            }
        }
        open = next;
        size *= 2;
    }
    plates.extend(open.into_iter().map(|(key, plane)| (key, size, plane)));
    plates.sort_by_key(|(key, size, _)| (key[0] * size, key[1] * size));
    plates
}

/// The [`Crossings`] of `mesh`: walls' with anything but light colliders.
fn crossings(mesh: &Mesh, detail: Colliders) -> Crossings {
    let mut facings = vec![Facing::UP];
    if detail != Colliders::Light {
        facings.extend(Facing::WALLS);
    }
    facings.par_iter().map(|&facing| surface_heights(mesh, facing)).collect()
}

/// Where the surface of `mesh` facing `facing`'s way crosses each voxel
/// line along it through the centres of the grid of its other two axes
/// (heights along it, studs), by line: for [`Facing::UP`], where the
/// upward-facing surface crosses each column.
fn surface_heights(mesh: &Mesh, facing: Facing) -> HashMap<[i64; 2], Vec<f64>> {
    let mut out: HashMap<[i64; 2], Vec<f64>> = HashMap::new();
    for t in &mesh.triangles {
        let world = t.map(|v| mesh.positions[v as usize]);
        let [a, b, c] = world.map(|p| facing.local(p));
        // Facing its way only (not ceilings, for floors), and not edge-on.
        let det = (b[0] - a[0]) * (c[2] - a[2]) - (c[0] - a[0]) * (b[2] - a[2]);
        let normal = cross(sub(world[1], world[0]), sub(world[2], world[0]));
        let least = if facing == Facing::UP { 1e-9 } else { WALL_STEEPEST.to_radians().cos() * dot3(normal, normal).sqrt() };
        if normal[facing.axis] * facing.sign <= least || det.abs() < 1e-12 {
            continue;
        }
        let lo = |k: usize| a[k].min(b[k]).min(c[k]);
        let hi = |k: usize| a[k].max(b[k]).max(c[k]);
        let first = |v: f64| (v / VOXEL - 0.5).ceil() as i64;
        let last = |v: f64| (v / VOXEL - 0.5).floor() as i64;
        for x in first(lo(0))..=last(hi(0)) {
            for z in first(lo(2))..=last(hi(2)) {
                let (px, pz) = ((x as f64 + 0.5) * VOXEL, (z as f64 + 0.5) * VOXEL);
                let u = ((px - a[0]) * (c[2] - a[2]) - (c[0] - a[0]) * (pz - a[2])) / det;
                let v = ((b[0] - a[0]) * (pz - a[2]) - (px - a[0]) * (b[2] - a[2])) / det;
                if u < -1e-9 || v < -1e-9 || u + v > 1.0 + 1e-9 {
                    continue;
                }
                out.entry([x, z]).or_default().push(a[1] + u * (b[1] - a[1]) + v * (c[1] - a[1]));
            }
        }
    }
    out
}

/// Marks `PAINTED` the triangles of the (full-detail) surface to be painted
/// from above: ground no steeper than `BAKED_STEEPEST` by its smoothed slope
/// (its corners' normals), and the top of the ground (within `TOP_SLACK` of
/// its column's top in `ground`: the colours painted are the top's, so ground
/// under an overhang or a crust, a cave or room floor, keeps its own
/// material). Then evened out twice, each triangle going with the most of
/// itself and its neighbours, so the border doesn't zigzag.
fn mark_painted(mesh: &mut Mesh, ground: &Ground) {
    let normals = vertex_normals(mesh);
    let gentle = BAKED_STEEPEST.to_radians().cos();
    let mut painted: Vec<bool> = mesh
        .triangles
        .par_iter()
        .map(|t| {
            let n = unit([0, 1, 2].map(|k| t.iter().map(|&v| normals[v as usize][k]).sum::<f64>()));
            let centre = [0, 1, 2].map(|k| t.iter().map(|&v| mesh.positions[v as usize][k]).sum::<f64>() / 3.0);
            let column = [centre[0], centre[2]].map(|c| (c / VOXEL).floor() as i64);
            let on_top = ground.get(&column).is_none_or(|&(_, top, _)| centre[1] >= top - TOP_SLACK);
            n[1] >= gentle && on_top
        })
        .collect();
    let mut edges: HashMap<(u32, u32), Vec<u32>> = HashMap::new();
    for (i, t) in mesh.triangles.iter().enumerate() {
        for (a, b) in [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])] {
            edges.entry((a.min(b), a.max(b))).or_default().push(i as u32);
        }
    }
    let neighbours: Vec<Vec<u32>> = mesh
        .triangles
        .iter()
        .enumerate()
        .map(|(i, t)| {
            [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])]
                .iter()
                .flat_map(|&(a, b)| edges[&(a.min(b), a.max(b))].iter().copied().filter(|&n| n != i as u32))
                .collect()
        })
        .collect();
    for _ in 0..2 {
        painted = (0..painted.len())
            .map(|i| {
                let yes = usize::from(painted[i]) + neighbours[i].iter().filter(|&&n| painted[n as usize]).count();
                yes * 2 > neighbours[i].len() + 1
            })
            .collect();
    }
    // Evening out mustn't paint a face so steep that paint from above would
    // stretch down it (the rim between ground and a cliff, at full detail).
    let steepest_face = PAINTED_STEEPEST_FACE.to_radians().cos();
    for ((material, painted), t) in mesh.materials.iter_mut().zip(painted).zip(&mesh.triangles) {
        let [a, b, c] = t.map(|v| mesh.positions[v as usize]);
        if painted && unit(cross(sub(b, a), sub(c, a)))[1] >= steepest_face {
            *material |= PAINTED;
        }
    }
}

/// Area-weighted vertex normals.
fn vertex_normals(mesh: &Mesh) -> Vec<[f64; 3]> {
    let mut normals = vec![[0.0; 3]; mesh.positions.len()];
    for t in &mesh.triangles {
        let [a, b, c] = t.map(|v| mesh.positions[v as usize]);
        let n = cross(sub(b, a), sub(c, a));
        for &v in t {
            let normal = &mut normals[v as usize];
            *normal = [0, 1, 2].map(|k| normal[k] + n[k]);
        }
    }
    normals.into_iter().map(unit).collect()
}

/// One piece from these triangles of `mesh`. Each triangle's texture is
/// projected along the axis it faces most; vertices are shared between
/// triangles projected the same way.
fn piece(material: u8, mesh: &Mesh, normals: &[[f64; 3]], triangles: &[u32], studs: f64) -> MeshPiece {
    let mut index: HashMap<(u32, usize), u32> = HashMap::new();
    let (mut positions, mut piece_normals, mut uvs, mut indices) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for &t in triangles {
        let t = mesh.triangles[t as usize];
        let [a, b, c] = t.map(|v| mesh.positions[v as usize]);
        let n = cross(sub(b, a), sub(c, a));
        let axis = (0..3).max_by(|&i, &j| n[i].abs().total_cmp(&n[j].abs())).unwrap_or(1);
        for v in t {
            let id = *index.entry((v, axis)).or_insert_with(|| {
                let position = mesh.positions[v as usize];
                positions.push(position);
                piece_normals.push(normals[v as usize]);
                let (u, w) = match axis {
                    0 => (position[2], position[1]),
                    1 => (position[0], position[2]),
                    _ => (position[0], position[1]),
                };
                uvs.push([u / studs, w / studs]);
                (positions.len() - 1) as u32
            });
            indices.push(id);
        }
    }
    let mut lo = [f64::INFINITY; 3];
    let mut hi = [f64::NEG_INFINITY; 3];
    for p in &positions {
        for k in 0..3 {
            lo[k] = lo[k].min(p[k]);
            hi[k] = hi[k].max(p[k]);
        }
    }
    let center = [0, 1, 2].map(|k| (lo[k] + hi[k]) / 2.0);
    let size = [0, 1, 2].map(|k| hi[k] - lo[k]);
    let gltf = gltf(&positions, &piece_normals, &uvs, &indices, center);
    MeshPiece { material, center, size, triangles: indices.len() / 3, gltf, texture: None, tiles: Vec::new(), home_tiles: Vec::new() }
}

/// One piece of gentle ground with its own texture, painted from above: its
/// UVs map its bounding box's X and Z straight onto the image, and each pixel
/// is the surface colour there (`colors`, blended between the four nearest
/// voxel columns) with some noise for texture.
fn baked_piece(mesh: &Mesh, normals: &[[f64; 3]], triangles: &[u32], colors: &Ground) -> MeshPiece {
    let mut index: HashMap<u32, u32> = HashMap::new();
    let (mut positions, mut piece_normals, mut indices) = (Vec::new(), Vec::new(), Vec::new());
    let mut counts = [0usize; 23];
    for &t in triangles {
        counts[usize::from(mesh.materials[t as usize] & !PAINTED).min(22)] += 1;
        for v in mesh.triangles[t as usize] {
            let id = *index.entry(v).or_insert_with(|| {
                positions.push(mesh.positions[v as usize]);
                piece_normals.push(normals[v as usize]);
                (positions.len() - 1) as u32
            });
            indices.push(id);
        }
    }
    let material = (0..23u8).max_by_key(|&m| counts[usize::from(m)]).unwrap_or(2);
    let mut lo = [f64::INFINITY; 3];
    let mut hi = [f64::NEG_INFINITY; 3];
    for p in &positions {
        for k in 0..3 {
            lo[k] = lo[k].min(p[k]);
            hi[k] = hi[k].max(p[k]);
        }
    }
    let (width, depth) = ((hi[0] - lo[0]).max(1.0), (hi[2] - lo[2]).max(1.0));
    let uvs: Vec<[f64; 2]> = positions.iter().map(|p| [(p[0] - lo[0]) / width, (p[2] - lo[2]) / depth]).collect();

    // The image: at most BAKED_PIXELS a side, at most BAKED_DETAIL studs a
    // pixel. Each pixel: the colour and pattern of the columns around it,
    // blended as the colours are (see `ground_color`).
    let studs_per_pixel = (width.max(depth) / BAKED_PIXELS as f64).max(BAKED_DETAIL);
    let (w, h) = (((width / studs_per_pixel).ceil() as usize).max(1), ((depth / studs_per_pixel).ceil() as usize).max(1));
    let rows: Vec<Vec<u8>> = (0..h)
        .into_par_iter()
        .map(|j| {
            let mut row = Vec::with_capacity(w * 3);
            for i in 0..w {
                let x = lo[0] + (i as f64 + 0.5) / w as f64 * width;
                let z = lo[2] + (j as f64 + 0.5) / h as f64 * depth;
                let (wx, wz) = patterns::wander(x, z);
                let (color, materials) = ground_color(colors, wx, wz);
                let looks: Vec<(patterns::Look, f64)> =
                    materials.iter().map(|&(m, weight)| (patterns::look(m, x, z, studs_per_pixel), weight)).collect();
                let look = patterns::Look::blend(&looks);
                row.extend(look.apply(color).map(|c| (c * 255.0).round().clamp(0.0, 255.0) as u8));
            }
            row
        })
        .collect();
    let rgb = rows.concat();

    let center = [0, 1, 2].map(|k| (lo[k] + hi[k]) / 2.0);
    let size = [0, 1, 2].map(|k| hi[k] - lo[k]);
    let gltf = gltf(&positions, &piece_normals, &uvs, &indices, center);
    MeshPiece { material, center, size, triangles: indices.len() / 3, gltf, texture: Some(png(w, h, &rgb)), tiles: Vec::new(), home_tiles: Vec::new() }
}

/// The ground's colour at (x, z) studs: blended between the four nearest
/// voxel columns' colours; and their materials, with how much of each.
fn ground_color(colors: &Ground, x: f64, z: f64) -> ([f64; 3], Vec<(u8, f64)>) {
    // Column c's centre is at (c + 0.5) * VOXEL.
    let (fx, fz) = (x / VOXEL - 0.5, z / VOXEL - 0.5);
    let (cx, cz) = (fx.floor(), fz.floor());
    let (tx, tz) = (fx - cx, fz - cz);
    let mut sum = [0.0; 3];
    let mut weight = 0.0;
    let mut materials: Vec<(u8, f64)> = Vec::with_capacity(4);
    for (dx, dz, w) in [(0, 0, (1.0 - tx) * (1.0 - tz)), (1, 0, tx * (1.0 - tz)), (0, 1, (1.0 - tx) * tz), (1, 1, tx * tz)] {
        if let Some(&(c, _, m)) = colors.get(&[cx as i64 + dx, cz as i64 + dz]) {
            for k in 0..3 {
                sum[k] += w * c[k];
            }
            weight += w;
            match materials.iter_mut().find(|e| e.0 == m) {
                Some(e) => e.1 += w,
                None => materials.push((m, w)),
            }
        }
    }
    if weight < 1e-9 {
        return ([0.5; 3], vec![(AIR, 1.0)]);
    }
    (sum.map(|s| s / weight), materials)
}

type Heap = std::collections::BinaryHeap<std::cmp::Reverse<(u64, u32, u32, u32, u32)>>;

/// What [`decimate`] works on.
struct Simplifier {
    positions: Vec<[f64; 3]>,
    triangles: Vec<[u32; 3]>,
    quadrics: Vec<[f64; 10]>,
    /// Surface area behind each vertex's quadric.
    weights: Vec<f64>,
    locked: Vec<bool>,
    /// Which way the original surface around each vertex faced: the sum of
    /// its triangles' normals, weighted by area (merged vertices add up).
    facing: Vec<[f64; 3]>,
    /// Vertex -> the triangles it's in (some may be dead).
    around: Vec<Vec<u32>>,
    alive: Vec<bool>,
    removed: Vec<bool>,
    /// Bumped whenever a vertex moves, to spot stale heap entries.
    stamp: Vec<u32>,
    /// Largest collapse cost (summed squared distances) allowed.
    limit: f64,
}

/// Simplifies `mesh` in place by collapsing edges (quadric error metrics)
/// while the surface stays within about `tolerance` studs of where it was:
/// flat ground and even slopes end up as a few big triangles, detail stays
/// where the shape changes. Borders between materials, and where the mesh
/// ends, keep their shape (see `BORDER_WEIGHT`). Collapses that would fold a
/// triangle over, turn one away from where the original surface there faced
/// (from outside it would look like a hole: Roblox doesn't draw the backs of
/// triangles), pinch the surface or gather more than `MAX_VALENCE` edges on a
/// vertex are skipped.
fn decimate(mesh: &mut Mesh, tolerance: f64) {
    let count = mesh.positions.len();
    if count == 0 {
        return;
    }
    // Work around the mesh's middle, for precision far from the origin.
    let mut middle = [0.0; 3];
    for p in &mesh.positions {
        for k in 0..3 {
            middle[k] += p[k] / count as f64;
        }
    }
    let positions: Vec<[f64; 3]> = mesh.positions.iter().map(|&p| sub(p, middle)).collect();
    let triangles = mesh.triangles.clone();

    // Each vertex's quadric: its triangles' planes, weighted by area, and
    // that area, so costs are mean squared distances.
    let mut quadrics = vec![[0.0f64; 10]; count];
    let mut weights = vec![0.0f64; count];
    let mut facing = vec![[0.0f64; 3]; count];
    for t in &triangles {
        let [a, b, c] = t.map(|v| positions[v as usize]);
        let n = cross(sub(b, a), sub(c, a));
        for &v in t {
            let f = &mut facing[v as usize];
            *f = [0, 1, 2].map(|k| f[k] + n[k]);
        }
        let length = dot3(n, n).sqrt();
        if length < 1e-12 {
            continue;
        }
        let area = length / 2.0;
        let n = n.map(|x| x / length);
        let q = plane_quadric([n[0], n[1], n[2], -dot3(n, a)]).map(|x| x * area);
        for &v in t {
            for (s, x) in quadrics[v as usize].iter_mut().zip(q) {
                *s += x;
            }
            weights[v as usize] += area;
        }
    }

    // Edges -> their triangles.
    let mut uses: HashMap<(u32, u32), Vec<u32>> = HashMap::new();
    for (i, t) in triangles.iter().enumerate() {
        for (a, b) in [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])] {
            uses.entry((a.min(b), a.max(b))).or_default().push(i as u32);
        }
    }
    // Borders (between materials, or where the mesh ends) keep their shape:
    // their ends also get, heavily weighted, the plane through the border
    // standing up from each triangle on it, so they can slide along it but
    // not off it. Vertices on edges of more than two triangles stay put.
    let mut locked = vec![false; count];
    // In a fixed order: quadrics are float sums, and hash order would make
    // each run's mesh (and so its upload cache key) slightly different.
    let mut ordered: Vec<(&(u32, u32), &Vec<u32>)> = uses.iter().collect();
    ordered.sort_unstable_by_key(|(edge, _)| **edge);
    for (&(a, b), tris) in ordered {
        if tris.len() > 2 {
            locked[a as usize] = true;
            locked[b as usize] = true;
            continue;
        }
        let border = tris.len() == 1 || mesh.materials[tris[0] as usize] != mesh.materials[tris[1] as usize];
        if !border {
            continue;
        }
        let (pa, pb) = (positions[a as usize], positions[b as usize]);
        for &t in tris {
            let [p, q, r] = triangles[t as usize].map(|v| positions[v as usize]);
            let face = cross(sub(q, p), sub(r, p));
            let n = cross(sub(pb, pa), face);
            let length = dot3(n, n).sqrt();
            if length < 1e-12 {
                continue;
            }
            let n = n.map(|x| x / length);
            let edge = sub(pb, pa);
            let weight = BORDER_WEIGHT * dot3(edge, edge);
            let q = plane_quadric([n[0], n[1], n[2], -dot3(n, pa)]).map(|x| x * weight);
            for v in [a, b] {
                for (s, x) in quadrics[v as usize].iter_mut().zip(q) {
                    *s += x;
                }
            }
        }
    }
    drop(uses);

    // First each tile of the surface on its own core, leaving alone every
    // vertex it shares with another tile; then the whole mesh, much smaller
    // by then, to finish along the seams. Costs come from the same quadrics
    // throughout, so the tolerance holds across both passes.
    let limit = tolerance * tolerance;
    let tile_studs = TILE as f64 * VOXEL;
    let mut by_tile: HashMap<[i64; 3], Vec<u32>> = HashMap::new();
    for (i, t) in triangles.iter().enumerate() {
        let centre = [0, 1, 2].map(|k| t.iter().map(|&v| positions[v as usize][k]).sum::<f64>() / 3.0);
        by_tile.entry(centre.map(|c| (c / tile_studs).floor() as i64)).or_default().push(i as u32);
    }
    let mut tiles: Vec<([i64; 3], Vec<u32>)> = by_tile.into_iter().collect();
    tiles.sort_unstable_by_key(|(tile, _)| *tile);
    // Each vertex's tile, or SHARED if it's in more than one.
    const NONE: u32 = u32::MAX;
    const SHARED: u32 = u32::MAX - 1;
    let mut home = vec![NONE; count];
    for (n, (_, tris)) in tiles.iter().enumerate() {
        for &t in tris {
            for &v in &triangles[t as usize] {
                let h = &mut home[v as usize];
                if *h == NONE {
                    *h = n as u32;
                } else if *h != n as u32 {
                    *h = SHARED;
                }
            }
        }
    }
    let done: Vec<(&Vec<u32>, Vec<u32>, Simplifier)> = tiles
        .par_iter()
        .enumerate()
        .map(|(n, (_, tris))| {
            // The tile on its own, its vertices numbered from 0.
            let mut local: HashMap<u32, u32> = HashMap::new();
            let mut global: Vec<u32> = Vec::new();
            let tile_triangles: Vec<[u32; 3]> = tris
                .iter()
                .map(|&t| {
                    triangles[t as usize].map(|v| {
                        *local.entry(v).or_insert_with(|| {
                            global.push(v);
                            (global.len() - 1) as u32
                        })
                    })
                })
                .collect();
            let of = |v: &u32| *v as usize;
            let frozen: Vec<bool> = global.iter().map(|v| home[of(v)] != n as u32).collect();
            let s = simplify(
                global.iter().map(|v| positions[of(v)]).collect(),
                tile_triangles,
                global.iter().map(|v| quadrics[of(v)]).collect(),
                global.iter().map(|v| weights[of(v)]).collect(),
                global.iter().map(|v| locked[of(v)]).collect(),
                global.iter().map(|v| facing[of(v)]).collect(),
                &frozen,
                limit,
            );
            (tris, global, s)
        })
        .collect();

    // Put the tiles back together.
    let (mut positions, mut quadrics, mut weights, mut locked, mut facing) = (positions, quadrics, weights, locked, facing);
    let (mut joined, mut materials) = (Vec::new(), Vec::new());
    for (tris, global, s) in done {
        for (l, &g) in global.iter().enumerate() {
            let g = g as usize;
            if home[g] != SHARED && !s.removed[l] {
                (positions[g], quadrics[g], weights[g], locked[g], facing[g]) =
                    (s.positions[l], s.quadrics[l], s.weights[l], s.locked[l], s.facing[l]);
            }
        }
        for (i, t) in s.triangles.iter().enumerate() {
            if s.alive[i] {
                joined.push(t.map(|v| global[v as usize]));
                materials.push(mesh.materials[tris[i] as usize]);
            }
        }
    }
    let s = simplify(positions, joined, quadrics, weights, locked, facing, &vec![false; count], limit);

    // Keep what's left, renumbered.
    let mut renumber = vec![u32::MAX; count];
    let mut kept_positions = Vec::new();
    let mut kept_triangles = Vec::new();
    let mut kept_materials = Vec::new();
    for (i, t) in s.triangles.iter().enumerate() {
        if !s.alive[i] {
            continue;
        }
        kept_materials.push(materials[i]);
        kept_triangles.push(t.map(|v| {
            let vi = v as usize;
            if renumber[vi] == u32::MAX {
                renumber[vi] = kept_positions.len() as u32;
                kept_positions.push([0, 1, 2].map(|k| s.positions[vi][k] + middle[k]));
            }
            renumber[vi]
        }));
    }
    mesh.positions = kept_positions;
    mesh.triangles = kept_triangles;
    mesh.materials = kept_materials;
}

/// Collapse edges of `triangles`, cheapest first, while [`Simplifier::allowed`]
/// lets them, never moving or removing a `frozen` vertex. Vertex data is
/// indexed like `positions`.
#[allow(clippy::too_many_arguments)]
fn simplify(
    positions: Vec<[f64; 3]>,
    triangles: Vec<[u32; 3]>,
    quadrics: Vec<[f64; 10]>,
    weights: Vec<f64>,
    locked: Vec<bool>,
    facing: Vec<[f64; 3]>,
    frozen: &[bool],
    limit: f64,
) -> Simplifier {
    let count = positions.len();
    let mut around: Vec<Vec<u32>> = vec![Vec::new(); count];
    let mut uses: HashMap<(u32, u32), u8> = HashMap::new();
    for (i, t) in triangles.iter().enumerate() {
        for &v in t {
            around[v as usize].push(i as u32);
        }
        for (a, b) in [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])] {
            *uses.entry((a.min(b), a.max(b))).or_default() += 1;
        }
    }
    let mut s = Simplifier {
        alive: vec![true; triangles.len()],
        removed: vec![false; count],
        stamp: vec![0; count],
        positions,
        triangles,
        quadrics,
        weights,
        locked,
        facing,
        around,
        limit,
    };

    // Cheapest collapses first (cost bits order like non-negative costs).
    let mut heap = Heap::new();
    let mut edges: Vec<(u32, u32)> = uses
        .into_iter()
        .filter(|&((a, b), tris)| tris <= 2 && !frozen[a as usize] && !frozen[b as usize])
        .map(|(e, _)| e)
        .collect();
    edges.sort_unstable();
    for (a, b) in edges {
        s.push(&mut heap, a, b);
    }
    while let Some(std::cmp::Reverse((_, a, b, stamp_a, stamp_b))) = heap.pop() {
        let (ai, bi) = (a as usize, b as usize);
        if s.removed[ai] || s.removed[bi] || s.stamp[ai] != stamp_a || s.stamp[bi] != stamp_b {
            continue;
        }
        if let Some(target) = s.allowed(a, b) {
            s.collapse(a, b, target);
            for w in s.neighbours(bi) {
                if !frozen[w as usize] {
                    s.push(&mut heap, b, w);
                }
            }
        }
    }
    s
}

impl Simplifier {
    fn push(&self, heap: &mut Heap, a: u32, b: u32) {
        if let Some((cost, _)) = self.target(a, b) {
            if cost <= self.limit {
                // Among equal costs (flat ground: all zero) shorter edges
                // first, so collapses spread out instead of piling onto one
                // vertex.
                let edge = sub(self.positions[a as usize], self.positions[b as usize]);
                let order = cost + 1e-6 * dot3(edge, edge);
                heap.push(std::cmp::Reverse((order.to_bits(), a, b, self.stamp[a as usize], self.stamp[b as usize])));
            }
        }
    }

    /// Where collapsing edge a-b would put the kept vertex, and the error
    /// there (by the ends' summed quadrics): at whichever end can't move,
    /// else the best of the two ends and the middle. `None` if neither end
    /// may move.
    fn target(&self, a: u32, b: u32) -> Option<(f64, [f64; 3])> {
        let (ai, bi) = (a as usize, b as usize);
        let (pa, pb) = (self.positions[ai], self.positions[bi]);
        let candidates: Vec<[f64; 3]> = match (self.locked[ai], self.locked[bi]) {
            (true, true) => return None,
            (true, false) => vec![pa],
            (false, true) => vec![pb],
            (false, false) => vec![pa, pb, [0, 1, 2].map(|k| (pa[k] + pb[k]) / 2.0)],
        };
        let mut q = self.quadrics[ai];
        for (s, x) in q.iter_mut().zip(self.quadrics[bi]) {
            *s += x;
        }
        let area = (self.weights[ai] + self.weights[bi]).max(1e-9);
        candidates
            .into_iter()
            .map(|p| (quadric_error(&q, p).max(0.0) / area, p))
            .min_by(|x, y| x.0.total_cmp(&y.0))
    }

    /// The vertices sharing a live triangle with `v`.
    fn neighbours(&self, v: usize) -> Vec<u32> {
        let mut n: Vec<u32> = self.around[v]
            .iter()
            .filter(|&&t| self.alive[t as usize])
            .flat_map(|&t| self.triangles[t as usize])
            .filter(|&w| w as usize != v)
            .collect();
        n.sort();
        n.dedup();
        n
    }

    /// The kept vertex's position if a-b may collapse now: within the
    /// limit, keeping the surface a surface (the ends share exactly the
    /// vertices across the edge's triangles), folding no triangle over and
    /// turning none away from where the original surface faced.
    fn allowed(&self, a: u32, b: u32) -> Option<[f64; 3]> {
        let (ai, bi) = (a as usize, b as usize);
        let (cost, target) = self.target(a, b)?;
        if cost > self.limit {
            return None;
        }
        let (near_a, near_b) = (self.neighbours(ai), self.neighbours(bi));
        let shared = near_a.iter().filter(|w| near_b.binary_search(w).is_ok()).count();
        // Keep vertices from gathering huge fans (slow, and long slivers),
        // and closed shapes from flattening into back-to-back triangles
        // (a tetrahedron is as far as they go).
        let valence = near_a.len() + near_b.len() - shared - 2;
        if !(3..=MAX_VALENCE).contains(&valence) {
            return None;
        }
        let on_edge = self.around[ai]
            .iter()
            .filter(|&&t| self.alive[t as usize] && self.triangles[t as usize].contains(&b))
            .count();
        if shared != on_edge {
            return None;
        }
        for &t in self.around[ai].iter().chain(&self.around[bi]) {
            if !self.alive[t as usize] {
                continue;
            }
            let tri = self.triangles[t as usize];
            if tri.contains(&a) && tri.contains(&b) {
                continue;
            }
            let before = tri.map(|v| self.positions[v as usize]);
            let after = tri.map(|v| if v == a || v == b { target } else { self.positions[v as usize] });
            let n0 = cross(sub(before[1], before[0]), sub(before[2], before[0]));
            let n1 = cross(sub(after[1], after[0]), sub(after[2], after[0]));
            let (l0, l1) = (dot3(n0, n0).sqrt(), dot3(n1, n1).sqrt());
            if l1 < 1e-9 || dot3(n0, n1) < 0.3 * l0 * l1 {
                return None;
            }
            if (0..3).any(|k| {
                let e = sub(after[k], after[(k + 1) % 3]);
                dot3(e, e) > LONGEST_EDGE * LONGEST_EDGE
            }) {
                return None;
            }
            let was = tri.iter().fold([0.0; 3], |sum, &v| {
                let f = if v == a || v == b {
                    [0, 1, 2].map(|k| self.facing[ai][k] + self.facing[bi][k])
                } else {
                    self.facing[v as usize]
                };
                [0, 1, 2].map(|k| sum[k] + f[k])
            });
            let lw = dot3(was, was).sqrt();
            if lw > 1e-9 && dot3(n1, was) < MIN_FACING * l1 * lw {
                return None;
            }
        }
        Some(target)
    }

    /// Merge `a` into `b`, which moves to `target`.
    fn collapse(&mut self, a: u32, b: u32, target: [f64; 3]) {
        let (ai, bi) = (a as usize, b as usize);
        self.positions[bi] = target;
        for t in std::mem::take(&mut self.around[ai]) {
            let ti = t as usize;
            if !self.alive[ti] {
                continue;
            }
            if self.triangles[ti].contains(&b) {
                self.alive[ti] = false;
            } else {
                for v in self.triangles[ti].iter_mut() {
                    if *v == a {
                        *v = b;
                    }
                }
                self.around[bi].push(t);
            }
        }
        let alive = &self.alive;
        self.around[bi].retain(|&t| alive[t as usize]);
        let qa = self.quadrics[ai];
        for (s, x) in self.quadrics[bi].iter_mut().zip(qa) {
            *s += x;
        }
        self.weights[bi] += self.weights[ai];
        self.locked[bi] |= self.locked[ai];
        let fa = self.facing[ai];
        let fb = &mut self.facing[bi];
        *fb = [0, 1, 2].map(|k| fb[k] + fa[k]);
        self.removed[ai] = true;
        self.stamp[bi] += 1;
    }
}

/// The quadric of plane `[a, b, c, d]` (ax + by + cz + d = 0), as its 10
/// distinct entries.
fn plane_quadric(p: [f64; 4]) -> [f64; 10] {
    let [a, b, c, d] = p;
    [a * a, a * b, a * c, a * d, b * b, b * c, b * d, c * c, c * d, d * d]
}

/// Summed squared distance of `p` from the planes in `q`.
fn quadric_error(q: &[f64; 10], p: [f64; 3]) -> f64 {
    let [x, y, z] = p;
    q[0] * x * x + 2.0 * q[1] * x * y + 2.0 * q[2] * x * z + 2.0 * q[3] * x
        + q[4] * y * y + 2.0 * q[5] * y * z + 2.0 * q[6] * y
        + q[7] * z * z + 2.0 * q[8] * z
        + q[9]
}

fn dot3(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

/// Evens out material patches: a few times over, each quad takes the
/// material most of it and its (up to four) edge neighbours have, when at
/// least three of those five agree. Specks of one material in another go,
/// and borders lose their voxel-grid stairs; a mesh piece has one texture,
/// so it can't blend materials the way Roblox terrain does.
fn smooth_materials(quads: &mut [Quad]) {
    let mut by_edge: HashMap<([i64; 3], [i64; 3]), Vec<usize>> = HashMap::new();
    for (i, quad) in quads.iter().enumerate() {
        for k in 0..4 {
            let (a, b) = (quad.cells[k], quad.cells[(k + 1) % 4]);
            by_edge.entry((a.min(b), a.max(b))).or_default().push(i);
        }
    }
    let mut neighbours: Vec<Vec<usize>> = vec![Vec::new(); quads.len()];
    for sharing in by_edge.values() {
        for &i in sharing {
            neighbours[i].extend(sharing.iter().copied().filter(|&j| j != i));
        }
    }
    // In a fixed order: ties in the votes go by order, and hash order would
    // make each run's meshes (and so their upload cache keys) differ.
    for list in &mut neighbours {
        list.sort_unstable();
    }
    for _ in 0..SMOOTHING_PASSES {
        let before: Vec<u8> = quads.iter().map(|q| q.material).collect();
        for (i, quad) in quads.iter_mut().enumerate() {
            let votes: Vec<u8> = std::iter::once(before[i]).chain(neighbours[i].iter().map(|&j| before[j])).collect();
            let count = |m: u8| votes.iter().filter(|&&v| v == m).count();
            if let Some(best) = votes.iter().copied().max_by_key(|&m| count(m)) {
                if count(best) >= 3 && count(best) > count(before[i]) {
                    quad.material = best;
                }
            }
        }
    }
}

/// The material the surface shows at `cell`: of its eight voxels, the one
/// with the most occupancy in all (Roblox blends terrain materials by how
/// full their voxels are, so a thin film of one over a full voxel of
/// another shows mostly the other).
fn cell_material(terrain: &Terrain, cell: [i64; 3], water: bool) -> u8 {
    let mut scores = [0.0f64; 23];
    for i in 0..8 {
        let v = [cell[0] + (i & 1) as i64, cell[1] + ((i >> 1) & 1) as i64, cell[2] + ((i >> 2) & 1) as i64];
        let (material, full) = terrain.voxel(v);
        if material == AIR || (material == WATER) != water {
            continue;
        }
        scores[usize::from(material)] += f64::from(full) / 255.0;
    }
    (0..23u8).filter(|&m| scores[usize::from(m)] > 0.0).max_by(|&a, &b| scores[usize::from(a)].total_cmp(&scores[usize::from(b)])).unwrap_or(AIR)
}

/// Where the surface crosses `cell`, in studs: the average of the crossings
/// on its twelve edges.
fn cell_vertex(terrain: &Terrain, cell: [i64; 3], water: bool) -> [f64; 3] {
    let corner = |i: usize| [cell[0] + (i & 1) as i64, cell[1] + ((i >> 1) & 1) as i64, cell[2] + ((i >> 2) & 1) as i64];
    let density: Vec<f64> = (0..8).map(|i| terrain.density(corner(i), water)).collect();
    let (mut sum, mut count) = ([0.0; 3], 0.0);
    for i in 0..8 {
        for bit in [1, 2, 4] {
            let j = i | bit;
            if j == i {
                continue;
            }
            let (d0, d1) = (density[i], density[j]);
            if (d0 >= 0.5) == (d1 >= 0.5) {
                continue;
            }
            let t = ((0.5 - d0) / (d1 - d0)).clamp(0.0, 1.0);
            let (a, b) = (corner(i), corner(j));
            for k in 0..3 {
                sum[k] += a[k] as f64 + t * (b[k] - a[k]) as f64;
            }
            count += 1.0;
        }
    }
    if count == 0.0 {
        return cell.map(|c| (c as f64 + 1.0) * VOXEL);
    }
    // Voxel v's centre is at (v + 0.5) * VOXEL.
    sum.map(|s| (s / count + 0.5) * VOXEL)
}

fn morton(tile: [i64; 3]) -> u64 {
    let spread = |v: i64| {
        let mut x = (v + (1 << 20)) as u64 & 0x1f_ffff;
        x = (x | (x << 32)) & 0x1f00000000ffff;
        x = (x | (x << 16)) & 0x1f0000ff0000ff;
        x = (x | (x << 8)) & 0x100f00f00f00f00f;
        x = (x | (x << 4)) & 0x10c30c30c30c30c3;
        (x | (x << 2)) & 0x1249249249249249
    };
    spread(tile[0]) | (spread(tile[1]) << 1) | (spread(tile[2]) << 2)
}

fn sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}

fn unit(v: [f64; 3]) -> [f64; 3] {
    let length = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if length < 1e-12 {
        [0.0, 1.0, 0.0]
    } else {
        v.map(|x| x / length)
    }
}

/// A glTF file (JSON with the buffer embedded) for a mesh, around `center`.
/// X and Z are negated: Roblox's importer turns glTF models 180° about Y
/// (glTF's front is +Z, Roblox's -Z), which turns them back.
pub(crate) fn gltf(positions: &[[f64; 3]], normals: &[[f64; 3]], uvs: &[[f64; 2]], triangles: &[u32], center: [f64; 3]) -> Vec<u8> {
    let flip = |v: [f64; 3]| [-v[0], v[1], -v[2]];
    let local: Vec<[f32; 3]> = positions.iter().map(|&p| flip(sub(p, center)).map(|x| x as f32)).collect();
    let mut buffer = Vec::new();
    for p in &local {
        p.iter().for_each(|x| buffer.extend(x.to_le_bytes()));
    }
    let normals_at = buffer.len();
    for &n in normals {
        flip(n).iter().for_each(|&x| buffer.extend((x as f32).to_le_bytes()));
    }
    let uvs_at = buffer.len();
    for uv in uvs {
        uv.iter().for_each(|&x| buffer.extend((x as f32).to_le_bytes()));
    }
    let triangles_at = buffer.len();
    for t in triangles {
        buffer.extend(t.to_le_bytes());
    }
    let mut lo = [f32::INFINITY; 3];
    let mut hi = [f32::NEG_INFINITY; 3];
    for p in &local {
        for k in 0..3 {
            lo[k] = lo[k].min(p[k]);
            hi[k] = hi[k].max(p[k]);
        }
    }
    let count = positions.len();
    let view = |offset: usize, length: usize| json!({"buffer": 0, "byteOffset": offset, "byteLength": length});
    let document = json!({
        "asset": {"version": "2.0"},
        "scene": 0,
        "scenes": [{"nodes": [0]}],
        "nodes": [{"mesh": 0, "name": "Mesh"}],
        "meshes": [{"name": "Mesh", "primitives": [{"attributes": {"POSITION": 0, "NORMAL": 1, "TEXCOORD_0": 2}, "indices": 3}]}],
        "buffers": [{"byteLength": buffer.len(), "uri": format!("data:application/octet-stream;base64,{}", base64(&buffer))}],
        "bufferViews": [
            view(0, normals_at),
            view(normals_at, uvs_at - normals_at),
            view(uvs_at, triangles_at - uvs_at),
            view(triangles_at, buffer.len() - triangles_at),
        ],
        "accessors": [
            {"bufferView": 0, "componentType": 5126, "count": count, "type": "VEC3", "min": lo, "max": hi},
            {"bufferView": 1, "componentType": 5126, "count": count, "type": "VEC3"},
            {"bufferView": 2, "componentType": 5126, "count": count, "type": "VEC2"},
            {"bufferView": 3, "componentType": 5125, "count": triangles.len(), "type": "SCALAR"},
        ],
    });
    document.to_string().into_bytes()
}

fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(TABLE[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

// --- textures -----------------------------------------------------------------

/// A tiling texture for a terrain material: one repeat (`TEXTURE_STUDS`) of
/// its pattern ([`patterns::look`]) in its colour.
fn texture_png(material: u8, color: [u8; 3]) -> Vec<u8> {
    let size = TEXTURE_SIZE;
    let blur = TEXTURE_STUDS / size as f64;
    let color = color.map(|c| f64::from(c) / 255.0);
    let rows: Vec<Vec<u8>> = (0..size)
        .into_par_iter()
        .map(|y| {
            let mut row = Vec::with_capacity(size * 3);
            for x in 0..size {
                let at = |i: usize| (i as f64 + 0.5) * blur;
                let look = patterns::look(material, at(x), at(y), blur);
                row.extend(look.apply(color).map(|c| (c * 255.0).round().clamp(0.0, 255.0) as u8));
            }
            row
        })
        .collect();
    png(size, size, &rows.concat())
}

/// Smooth value noise in 0..1 that repeats every 1 in u and v, on a grid of
/// `cells` per side.
fn tiling_noise(u: f64, v: f64, cells: usize, seed: u32) -> f64 {
    let lattice = |i: usize, j: usize| {
        let mut h = (i % cells) as u32 ^ ((j % cells) as u32).wrapping_mul(0x9e37_79b9) ^ seed.wrapping_mul(0x85eb_ca6b);
        h ^= h >> 16;
        h = h.wrapping_mul(0x7feb_352d);
        h ^= h >> 15;
        h = h.wrapping_mul(0x846c_a68b);
        h ^= h >> 16;
        f64::from(h) / f64::from(u32::MAX)
    };
    let (x, y) = (u * cells as f64, v * cells as f64);
    let (i, j) = (x.floor() as usize, y.floor() as usize);
    let (fx, fy) = (x - x.floor(), y - y.floor());
    let smooth = |t: f64| t * t * (3.0 - 2.0 * t);
    let (sx, sy) = (smooth(fx), smooth(fy));
    let top = lattice(i, j) * (1.0 - sx) + lattice(i + 1, j) * sx;
    let bottom = lattice(i, j + 1) * (1.0 - sx) + lattice(i + 1, j + 1) * sx;
    top * (1.0 - sy) + bottom * sy
}

/// An 8-bit RGB PNG.
pub fn png(width: usize, height: usize, rgb: &[u8]) -> Vec<u8> {
    let mut raw = Vec::with_capacity((width * 3 + 1) * height);
    for row in rgb.chunks(width * 3) {
        raw.push(0);
        raw.extend_from_slice(row);
    }
    let chunk = |out: &mut Vec<u8>, kind: &[u8], data: &[u8]| {
        out.extend((data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let crc = crc32(&out[start..]);
        out.extend(crc.to_be_bytes());
    };
    let mut header = Vec::new();
    header.extend((width as u32).to_be_bytes());
    header.extend((height as u32).to_be_bytes());
    header.extend([8, 2, 0, 0, 0]);
    let mut out = vec![137, 80, 78, 71, 13, 10, 26, 10];
    chunk(&mut out, b"IHDR", &header);
    chunk(&mut out, b"IDAT", &miniz_oxide::deflate::compress_to_vec_zlib(&raw, 6));
    chunk(&mut out, b"IEND", &[]);
    out
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 { 0xedb8_8320 ^ (crc >> 1) } else { crc >> 1 };
        }
    }
    !crc
}

mod patterns;

#[cfg(test)]
mod audit;

#[cfg(test)]
mod tests {
    use super::*;

    /// A grid with one chunk (side 2^bits) at `chunk`, holding `runs`.
    fn grid(bits: u8, chunk: [i32; 3], runs: &[u8]) -> Vec<u8> {
        let mut out = vec![1, bits];
        let bytes = chunk.map(i32::to_be_bytes);
        for b in 0..4 {
            for c in &bytes {
                out.push(c[b]);
            }
        }
        out.extend(runs);
        out
    }

    fn nums(row: &J, i: usize) -> Vec<f64> {
        row[i].as_array().unwrap().iter().map(|x| x.as_f64().unwrap()).collect()
    }

    #[test]
    fn triangle_tiles_include_all_tiles_a_triangle_reaches() {
        // A tile is TILE voxels of VOXEL studs. Put triangles on both sides of
        // the x and z tile lines, and one entirely inside a tile.
        let mesh = Mesh {
            positions: vec![
                [120.0, 10.0, 10.0],
                [140.0, 12.0, 20.0],
                [10.0, 10.0, 20.0],
                [20.0, 10.0, 10.0],
                [10.0, 10.0, 10.0],
                [120.0, 10.0, 120.0],
                [140.0, 10.0, 140.0],
                [130.0, 10.0, 125.0],
            ],
            triangles: vec![[0, 1, 2], [3, 4, 2], [5, 6, 7]],
            materials: vec![8; 3],
        };
        assert_eq!(triangle_tiles(&mesh, &[0]), vec![[0, 0, 0], [1, 0, 0]]);
        assert_eq!(triangle_tiles(&mesh, &[1]), vec![[0, 0, 0]]);
        assert_eq!(triangle_tiles(&mesh, &[0, 1]), vec![[0, 0, 0], [1, 0, 0]]);
        assert_eq!(triangle_tiles(&mesh, &[2]), vec![[0, 0, 0], [0, 0, 1], [1, 0, 0], [1, 0, 1]]);
        assert_eq!(triangle_tiles(&mesh, &[]), Vec::<[i64; 3]>::new());
    }

    #[test]
    fn blocks_in_restricts_voxels_not_whole_chunks() {
        // Chunks of 64 voxels hold 2x2x2 tiles. Asking for one tile must not
        // turn the other tiles of that same chunk into blocks: they can be
        // the home of a piece that uploaded.
        let side = 64usize;
        let (mut materials, mut occupancy) = (vec![0u8; side * side * side], vec![0u8; side * side * side]);
        for y in 0..4 {
            for z in 0..side {
                for x in 0..side {
                    let i = x + side * (z + side * y);
                    materials[i] = 8;
                    occupancy[i] = 255;
                }
            }
        }
        let mut chunks = HashMap::new();
        chunks.insert([0, 0, 0], (materials, occupancy));
        let terrain = Terrain { side: side as i64, chunks, colors: DEFAULT_COLORS, group: 1, variants: Default::default() };

        let tile0 = terrain.blocks_in(&[[0, 0, 0]]);
        let tile1 = terrain.blocks_in(&[[1, 0, 0]]);
        assert!(!tile0.is_empty() && !tile1.is_empty());
        // Each tile's blocks stay in that tile's half of the chunk (0..128
        // studs and 128..256), so neither spills into the other's tile.
        let x_range = |blocks: &[J]| blocks.iter().map(|b| {
            let p = nums(b, 2);
            let s = nums(b, 3);
            (p[0] - s[0] / 2.0, p[0] + s[0] / 2.0)
        }).collect::<Vec<_>>();
        let (lo0, hi0) = x_range(&tile0).into_iter().fold((f64::MAX, f64::MIN), |a, b| (a.0.min(b.0), a.1.max(b.1)));
        let (lo1, hi1) = x_range(&tile1).into_iter().fold((f64::MAX, f64::MIN), |a, b| (a.0.min(b.0), a.1.max(b.1)));
        assert!((0.0..=128.0).contains(&lo0) && (0.0..=128.0).contains(&hi0), "tile 0 x {lo0}..{hi0}");
        assert!((128.0..=256.0).contains(&lo1) && (128.0..=256.0).contains(&hi1), "tile 1 x {lo1}..{hi1}");
        // The old whole-chunk filter gave the same (all 4 rows) for both.
        assert!(terrain.blocks_in(&[[5, 0, 0]]).is_empty());
    }

    #[test]
    fn blocks_in_decodes_voxel_y_and_z_in_the_right_order() {
        // Voxels are stored at `x + side * (z + side * y)`. A single solid
        // voxel at (5, 5, 40) is in tile [0,0,1], not [0,1,0]; one at
        // (5, 40, 5) is in tile [0,1,0]. Swapping y and z when decoding the
        // index would report both in the wrong tile.
        let side = 64usize;
        let (mut materials, mut occupancy) = (vec![0u8; side * side * side], vec![0u8; side * side * side]);
        for (x, y, z) in [(5usize, 5usize, 40usize), (5, 40, 5)] {
            let i = x + side * (z + side * y);
            materials[i] = 8;
            occupancy[i] = 255;
        }
        let mut chunks = HashMap::new();
        chunks.insert([0, 0, 0], (materials, occupancy));
        let terrain = Terrain { side: side as i64, chunks, colors: DEFAULT_COLORS, group: 1, variants: Default::default() };

        let z_voxel = terrain.blocks_in(&[[0, 0, 1]]);
        assert_eq!(z_voxel.len(), 1, "tile [0,0,1] must find the z-side voxel");
        let p = nums(&z_voxel[0], 2);
        assert!(p[2] > 128.0 && p[1] < 128.0, "expected z tile, got {p:?}");

        let y_voxel = terrain.blocks_in(&[[0, 1, 0]]);
        assert_eq!(y_voxel.len(), 1, "tile [0,1,0] must find the y-side voxel");
        let p = nums(&y_voxel[0], 2);
        assert!(p[1] > 128.0 && p[2] < 128.0, "expected y tile, got {p:?}");
    }

    #[test]
    fn triangle_tiles_dedup_does_not_keep_huge_capacity() {
        // A piece with many triangles in one tile used to push an entry per
        // triangle into a Vec and dedup afterwards, leaving a capacity of
        // thousands for a one-element result.
        let mut positions = Vec::new();
        let mut triangles = Vec::new();
        for i in 0..1024 {
            let x = 10.0 + (i % 32) as f64 * 0.1;
            let z = 10.0 + (i / 32) as f64 * 0.1;
            let base = positions.len() as u32;
            positions.extend([[x, 10.0, z], [x + 0.1, 10.0, z], [x, 10.0, z + 0.1]]);
            triangles.push([base, base + 1, base + 2]);
        }
        let mesh = Mesh { positions, triangles, materials: vec![8; 1024] };
        let tiles = triangle_tiles(&mesh, &(0..1024).collect::<Vec<u32>>());
        assert_eq!(tiles, vec![[0, 0, 0]]);
        assert_eq!(tiles.capacity(), tiles.len(), "capacity {} for len {}", tiles.capacity(), tiles.len());
    }

    #[test]
    fn triangle_tiles_covers_both_sides_of_a_tile_line() {
        let tile_studs = TILE as f64 * VOXEL;
        assert_eq!(tile_of(tile_studs - 0.005), 1); // within SNAP below the line
        assert_eq!(tile_of(tile_studs - 0.02), 0); // beyond SNAP
        // A tiny triangle just below a tile line: the converter groups its
        // middle by floor (tile 0), while a vertex read back from glTF snaps
        // to tile 1. `tiles` lists both; the grouping stays floor-based.
        let mesh = Mesh {
            positions: vec![
                [tile_studs - 0.005, 10.0, 10.0],
                [tile_studs - 0.004, 10.0, 11.0],
                [tile_studs - 0.003, 11.0, 10.0],
            ],
            triangles: vec![[0, 1, 2]],
            materials: vec![8],
        };
        let middle = [0, 1, 2].map(|k| (mesh.positions[0][k] + mesh.positions[1][k] + mesh.positions[2][k]) / 3.0);
        assert_eq!(middle.map(|c| (c / tile_studs).floor() as i64), [0, 0, 0]);
        assert_eq!(triangle_tiles(&mesh, &[0]), vec![[0, 0, 0], [1, 0, 0]]);
    }

    #[test]
    fn pieces_of_keeps_floor_grouping_and_covers_both_tiles() {
        // Snapping the grouping would move triangles between pieces and
        // change their glTF (and asset cache keys). The grouping stays the
        // original floor rule; only the fallback `tiles` grow by one tile
        // near a line, so normal uploads are bit-for-bit unchanged.
        let tile_studs = TILE as f64 * VOXEL;
        let mesh = Mesh {
            positions: vec![
                [tile_studs - 0.005, 10.0, 10.0],
                [tile_studs - 0.004, 10.0, 11.0],
                [tile_studs - 0.003, 11.0, 10.0],
            ],
            triangles: vec![[0, 1, 2]],
            materials: vec![8],
        };
        let surface = Surface { vertices: HashMap::new(), quads: Vec::new() };
        let pieces = surface.pieces_of(mesh, None, Pieces::Small, &[TEXTURE_STUDS; 23]);
        assert_eq!(pieces.len(), 1);
        assert_eq!(pieces[0].home_tiles, vec![[0, 0, 0]]);
        assert_eq!(pieces[0].tiles, vec![[0, 0, 0], [1, 0, 0]]);
    }

    #[test]
    fn home_tiles_are_the_grouping_tiles_and_inside_tiles() {
        // A piece's home tiles are the tiles grouping its triangles by their
        // middle; they must be recorded separately from the wider `tiles`
        // every triangle touches, and be a subset of them.
        for (n, side) in [(3, 16usize), (5, 32), (4, 8)] {
            let terrain = Terrain::test_ground(n, side);
            for layout in [Pieces::Wide, Pieces::Small] {
                for piece in terrain.meshes(layout) {
                    let recorded: std::collections::HashSet<[i64; 3]> = piece.home_tiles.iter().copied().collect();
                    let touch: std::collections::HashSet<[i64; 3]> = piece.tiles.iter().copied().collect();
                    // Exact grouping is checked in
                    // `pieces_of_keeps_floor_grouping_and_covers_both_tiles`;
                    // here the invariant that matters is that every home tile
                    // is a candidate fallback tile.
                    assert!(!recorded.is_empty(), "n={n} side={side} {:?}", piece.center);
                    assert!(recorded.is_subset(&touch), "n={n} side={side} {:?}", piece.center);
                }
            }
        }
    }

    #[test]
    fn fallback_blocks_recover_triangles_past_their_middle_tile() {
        // A triangle whose middle is in one tile but whose corners reach the
        // next one: without that next tile in the piece, a failed upload
        // would leave the ground under the corner of the triangle as air.
        // Chunks of 32 voxels line up with tiles, so an extra tile is an
        // extra chunk of ground in the block fallback.
        let terrain = Terrain::test_ground(3, 32);
        let (mut gained, mut gained_rows) = (false, 0usize);
        for layout in [Pieces::Wide, Pieces::Small] {
            for piece in terrain.meshes(layout) {
                let old: std::collections::HashSet<[i64; 3]> = super::audit::piece_triangles(&piece)
                    .iter()
                    .map(|t| [0, 1, 2].map(|k| (t[0][k] + t[1][k] + t[2][k]) / 3.0).map(tile_of))
                    .collect();
                let new: std::collections::HashSet<[i64; 3]> = piece.tiles.iter().copied().collect();
                if new.is_subset(&old) {
                    continue;
                }
                let old_blocks = terrain.blocks_in(&old.into_iter().collect::<Vec<_>>());
                let new_blocks = terrain.blocks_in(&piece.tiles);
                // The extra tile can sit in a chunk another tile of the same
                // piece already covers; only a real block gain matters here.
                if new_blocks.len() > old_blocks.len() {
                    gained = true;
                    gained_rows = gained_rows.max(new_blocks.len() - old_blocks.len());
                }
            }
        }
        println!("fallback fix adds up to {gained_rows} block rows for one piece of the synthetic terrain");
        assert!(gained, "no simplified triangle crossed a tile line in the synthetic terrain");
    }

    #[test]
    fn fallback_tiles_cover_simplified_triangles() {
        // Synthetic terrain of several sizes and tile layouts: simplification
        // makes triangles wider than the tile that groups them, and every
        // tile they reach must become blocks if their mesh can't upload.
        for (n, side) in [(3, 16usize), (5, 32), (4, 8)] {
            let terrain = Terrain::test_ground(n, side);
            for layout in [Pieces::Wide, Pieces::Small] {
                for piece in terrain.meshes(layout) {
                    let have: std::collections::HashSet<[i64; 3]> = piece.tiles.iter().copied().collect();
                    let need = super::audit::piece_touching_tiles(&piece);
                    assert!(need.is_subset(&have), "n={n} side={side} {:?} lacks {:?}", piece.center, need.difference(&have).collect::<Vec<_>>());
                }
            }
        }
    }

    fn blocks(data: &[u8], colors: &[u8], group: usize) -> Vec<J> {
        Terrain::decode(data, colors, group).unwrap().map(|t| t.blocks(false)).unwrap_or_default()
    }

    #[test]
    fn a_flat_layer_becomes_one_block() {
        // 2x2x2 chunk at chunk (-1, 0, 2): bottom layer (y = 0) grass, top air.
        let data = grid(1, [-1, 0, 2], &[0x80 | 2, 3, 0x80, 3]);
        let rows = blocks(&data, &[], 7);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][0], "Grass");
        assert_eq!(rows[0][5], "Grass");
        assert_eq!(nums(&rows[0], 3), vec![8.0, 4.0, 8.0]);
        assert_eq!(nums(&rows[0], 2)[..3], [-4.0, 2.0, 20.0]);
        assert_eq!(rows[0][15], 7);
    }

    #[test]
    fn partial_voxels_water_and_order() {
        // Voxel order x, z, y: (0,0,0) rock; (1,0,0) sand dust, left
        // out; (0,0,1) water; the rest air.
        let data = grid(1, [0, 0, 0], &[8, 0x40 | 6, 20, 0x40 | 1, 255, 0x80, 4]);
        let rows = blocks(&data, &[], 0);
        let names: Vec<&str> = rows.iter().map(|r| r[0].as_str().unwrap()).collect();
        assert_eq!(names, ["Rock", "Water"]);
        assert_eq!(nums(&rows[1], 2)[..3], [2.0, 2.0, 6.0]);
        assert_eq!((&rows[1][5], &rows[1][8]), (&json!("Glass"), &json!(false)));
        // As colliders: invisible, and no water.
        let colliders = Terrain::decode(&data, &[], 0).unwrap().unwrap().blocks(true);
        assert_eq!(colliders.len(), 1);
        assert_eq!((&colliders[0][0], &colliders[0][6], &colliders[0][8]), (&json!("TerrainCollider"), &json!(1.0), &json!(true)));
    }

    #[test]
    fn chunk_positions_add_up() {
        let mut data = grid(1, [0, 0, 1], &[2, 0x80, 6]);
        data.extend([0, 0, 0xff, 0, 0, 0xff, 0, 0, 0xff, 1, 0, 0xff]); // x + 1, z - 1
        data.extend([0x80, 6, 3]);
        let rows = blocks(&data, &[], 0);
        assert_eq!(rows.len(), 2);
        assert_eq!(nums(&rows[0], 2)[..3], [2.0, 2.0, 10.0]);
        assert_eq!(nums(&rows[1], 2)[..3], [14.0, 6.0, 6.0]);
    }

    #[test]
    fn only_ground_touching_air_becomes_blocks() {
        // A 4x4x4 rock cube around a hidden 2x2x2 sand core: the core isn't
        // loaded (no block reaches into it), the rock shell all is. Sand
        // showing at the top stays sand.
        let runs = |sand: &dyn Fn(usize, usize, usize) -> bool| -> Vec<u8> {
            let mut out = Vec::new();
            for y in 0..4 {
                for z in 0..4 {
                    for x in 0..4 {
                        out.push(if sand(x, y, z) { 6 } else { 8 });
                    }
                }
            }
            out
        };
        let core = |x: usize, y: usize, z: usize| (1..3).contains(&x) && (1..3).contains(&y) && (1..3).contains(&z);
        let rows = blocks(&grid(2, [0, 0, 0], &runs(&core)), &[], 0);
        let centre = |x: usize, y: usize, z: usize| [x, y, z].map(|c| c as f64 * 4.0 + 2.0);
        for x in 0..4 {
            for y in 0..4 {
                for z in 0..4 {
                    let hits = rows.iter().filter(|r| contains(r, centre(x, y, z))).count();
                    assert_eq!(hits, usize::from(!core(x, y, z)), "({x}, {y}, {z})");
                }
            }
        }
        assert!(rows.iter().all(|r| r[0] == "Rock"));

        let through_top = |x: usize, y: usize, z: usize| (1..3).contains(&x) && y >= 1 && (1..3).contains(&z);
        let rows = blocks(&grid(2, [0, 0, 0], &runs(&through_top)), &[], 0);
        let sand: Vec<&J> = rows.iter().filter(|r| r[0] == "Sand").collect();
        assert!(!sand.is_empty());
        // Every sand voxel in the top layer is covered by a sand block.
        for (x, z) in [(1, 1), (1, 2), (2, 1), (2, 2)] {
            let centre = [x as f64 * 4.0 + 2.0, 14.0, z as f64 * 4.0 + 2.0];
            assert!(sand.iter().any(|r| {
                let (c, s) = (nums(r, 2), nums(r, 3));
                (0..3).all(|k| (centre[k] - c[k]).abs() < s[k] / 2.0)
            }));
        }
    }

    #[test]
    fn shoreline_voxels_and_overshooting_runs() {
        // Grass voxel with a shoreline byte (occupancy 0xef, count 0, 0xef),
        // then 7 rock: the chunk that follows still lands where it should.
        let mut data = grid(1, [0, 0, 0], &[0xc2, 0xef, 0x00, 0xef, 0x80 | 8, 6]);
        data.extend([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]); // z + 1
        data.extend([0x80 | 8, 7]);
        let rows = blocks(&data, &[], 0);
        let names: Vec<&str> = rows.iter().map(|r| r[0].as_str().unwrap()).collect();
        assert_eq!(names, ["Grass", "Rock", "Rock", "Rock", "Rock"]);
        assert_eq!(nums(rows.last().unwrap(), 2)[..3], [4.0, 4.0, 12.0]);
        // Runs spilling past the end of a chunk are damage, not terrain.
        assert!(Terrain::decode(&grid(1, [0, 0, 0], &[0x80 | 8, 8]), &[], 0).is_err());
    }

    #[test]
    fn colours_come_from_the_map() {
        let mut colors = vec![0u8; 69];
        colors[6..9].copy_from_slice(&[255, 0, 0]);
        let rows = blocks(&grid(1, [0, 0, 0], &[0x80 | 2, 7]), &colors, 0);
        assert_eq!(nums(&rows[0], 4), vec![1.0, 0.0, 0.0]);
        assert!(Terrain::decode(&[1, 1, 0, 0], &[], 0).is_err());
        assert!(Terrain::decode(&[1, 5], &[], 0).unwrap().is_none());
    }

    #[test]
    fn a_cube_meshes_to_a_closed_surface_facing_out() {
        // One full voxel of rock in a 4x4x4 chunk, at (1, 1, 1).
        let mut runs = vec![0x80, 20]; // 21 air: up to index 21 = (1,1,1)
        runs.push(8);
        runs.extend([0x80, 41]); // 42 air to the end (64 total)
        let terrain = Terrain::decode(&grid(2, [0, 0, 0], &runs), &[], 3).unwrap().unwrap();
        let pieces = terrain.meshes(Pieces::Wide);
        // Rock all round: no gentle ground on a lone voxel (its top's
        // corners slope with its sides).
        let (baked, tiled): (Vec<&MeshPiece>, Vec<&MeshPiece>) = pieces.iter().partition(|p| p.texture.is_some());
        assert_eq!((baked.len(), tiled.len()), (0, 1));
        let piece = tiled[0];
        // A voxel's surface sits inside it; a shape this small simplifies,
        // but no further than a closed tetrahedron.
        let total: usize = pieces.iter().map(|p| p.triangles).sum();
        assert!(piece.material == 8 && (4..=12).contains(&total), "{total}");
        assert!(piece.center.iter().all(|&c| (c - 6.0).abs() < 1.0), "{:?}", piece.center);
        assert!(piece.size.iter().all(|&s| s > 0.0 && s <= 4.0), "{:?}", piece.size);
        let row = piece.row("11", "22", 3);
        assert_eq!(row[11][2], "rbxassetid://11");
        assert_eq!(row[11][3], "rbxassetid://22");
        assert_eq!(row[8], false);

        // Every triangle faces away from the centre.
        let surface = Surface::build(&terrain, false);
        for quad in &surface.quads {
            let p = quad.cells.map(|c| surface.vertices[&c]);
            let n = cross(sub(p[1], p[0]), sub(p[2], p[0]));
            let mid = [0, 1, 2].map(|k| (p[0][k] + p[2][k]) / 2.0 - 6.0);
            assert!(n[0] * mid[0] + n[1] * mid[1] + n[2] * mid[2] > 0.0);
        }
        let document: J = serde_json::from_slice(&piece.gltf).unwrap();
        assert_eq!(document["asset"], json!({"version": "2.0"}));
        assert_eq!(document["nodes"][0]["name"], "Mesh");
        assert_eq!(document["meshes"][0]["name"], "Mesh");
        assert_eq!(document["accessors"][3]["count"], piece.triangles * 3);
    }

    #[test]
    fn small_pieces_stay_within_their_block() {
        // Bumpy ground over 3x3 chunks of 32 voxels (384 studs a side), so
        // it doesn't simplify away and spans blocks.
        let side = 32usize;
        let mut chunks = HashMap::new();
        for cx in 0..3i64 {
            for cz in 0..3i64 {
                let (mut materials, mut occupancy) = (vec![0u8; side * side * side], vec![0u8; side * side * side]);
                for y in 0..side {
                    for z in 0..side {
                        for x in 0..side {
                            let (wx, wz) = ((cx * 32) as usize + x, (cz * 32) as usize + z);
                            let top = 6.0 + 2.0 * ((wx as f64 * 0.7).sin() + (wz as f64 * 0.5).cos());
                            let fill = (top - y as f64).clamp(0.0, 1.0);
                            if fill > 0.0 {
                                let i = x + side * (z + side * y);
                                materials[i] = if wx < 48 { 2 } else { 8 };
                                occupancy[i] = (fill * 255.0) as u8;
                            }
                        }
                    }
                }
                chunks.insert([cx, 0, cz], (materials, occupancy));
            }
        }
        let terrain = Terrain { side: side as i64, chunks, colors: DEFAULT_COLORS, group: 1, variants: Default::default() };
        let (wide, small) = (terrain.meshes(Pieces::Wide), terrain.meshes(Pieces::Small));
        let count = |pieces: &[MeshPiece]| pieces.iter().map(|p| p.triangles).sum::<usize>();
        assert_eq!(count(&wide), count(&small));
        assert!(small.len() > wide.len(), "{} vs {}", small.len(), wide.len());
        let block = SMALL_PIECE as f64 * TILE as f64 * VOXEL;
        for piece in &small {
            // Each triangle's centre (read back from the glTF's floats) in
            // the same block.
            let centres: Vec<[f64; 3]> = super::audit::piece_triangles(piece)
                .iter()
                .map(|t| [0, 1, 2].map(|k| (t[0][k] + t[1][k] + t[2][k]) / 3.0))
                .collect();
            let mean = [0, 1, 2].map(|k| centres.iter().map(|c| c[k]).sum::<f64>() / centres.len() as f64);
            let lo = mean.map(|m| (m / block).floor() * block);
            for c in &centres {
                assert!((0..3).all(|k| c[k] >= lo[k] - 0.01 && c[k] <= lo[k] + block + 0.01), "{c:?} outside {lo:?}");
            }
        }
    }

    #[test]
    fn painted_ground_comes_in_sharp_pieces() {
        // Gentle bumpy grass over 5 x 5 chunks (640 studs a side): more than
        // one painted piece's block, though few enough triangles for one.
        let side = 32usize;
        let mut chunks = HashMap::new();
        for cx in 0..5i64 {
            for cz in 0..5i64 {
                let (mut materials, mut occupancy) = (vec![0u8; side * side * side], vec![0u8; side * side * side]);
                for y in 0..side {
                    for z in 0..side {
                        for x in 0..side {
                            let (wx, wz) = ((cx * 32) as usize + x, (cz * 32) as usize + z);
                            let top = 6.0 + 0.8 * ((wx as f64 * 0.3).sin() + (wz as f64 * 0.2).cos());
                            let fill = (top - y as f64).clamp(0.0, 1.0);
                            if fill > 0.0 {
                                let i = x + side * (z + side * y);
                                materials[i] = 2;
                                occupancy[i] = (fill * 255.0) as u8;
                            }
                        }
                    }
                }
                chunks.insert([cx, 0, cz], (materials, occupancy));
            }
        }
        let terrain = Terrain { side: side as i64, chunks, colors: DEFAULT_COLORS, group: 1, variants: Default::default() };
        let painted: Vec<MeshPiece> = terrain.meshes(Pieces::Wide).into_iter().filter(|p| p.texture.is_some()).collect();
        assert!(painted.len() > 1, "{}", painted.len());
        assert_eq!(painted[0].row("1", "2", 3)[0], "Terrain");
        assert_eq!(&painted[0].texture.as_ref().unwrap()[1..4], b"PNG");
        let block = BAKED_PIECE as f64 * TILE as f64 * VOXEL;
        for piece in &painted {
            // Each triangle's centre in one block; the texture a quarter of
            // a stud a pixel, or a little coarser where triangles on the
            // block's edge reach past it (its width from the PNG's header).
            let centres: Vec<[f64; 3]> = super::audit::piece_triangles(piece)
                .iter()
                .map(|t| [0, 1, 2].map(|k| (t[0][k] + t[1][k] + t[2][k]) / 3.0))
                .collect();
            let lo = centres[0].map(|m| (m / block).floor() * block);
            assert!(centres.iter().all(|c| [0, 2].iter().all(|&k| c[k] >= lo[k] - 0.01 && c[k] <= lo[k] + block + 0.01)));
            let png = piece.texture.as_ref().unwrap();
            let width = u32::from_be_bytes(png[16..20].try_into().unwrap()) as f64;
            let coarsest = ((block + LONGEST_EDGE) / BAKED_PIXELS as f64).max(BAKED_DETAIL);
            assert!(piece.size[0] / width <= coarsest, "{} studs, {width} pixels", piece.size[0]);
        }
    }

    #[test]
    fn painted_and_tiled_ground_meet_on_the_rim() {
        // Flat ground to y 8 and a cliff up to y 40 behind it (facing +x).
        let terrain = chunk16(|x, y, _| if y < 2 || (x < 8 && y < 10) { (8, 255) } else { (0, 0) });
        let pieces = terrain.meshes(Pieces::Wide);
        let slopes = |piece: &MeshPiece| -> Vec<f64> {
            super::audit::piece_triangles(piece).iter().map(|t| unit(cross(sub(t[1], t[0]), sub(t[2], t[0])))[1]).collect()
        };
        // The painted ground is the tops, no triangle of it down the cliff;
        // the cliff face is tiled, none of it on the tops.
        let (painted, tiled): (Vec<&MeshPiece>, Vec<&MeshPiece>) = pieces.iter().partition(|p| p.texture.is_some());
        assert!(!painted.is_empty() && !tiled.is_empty());
        let steepest = BAKED_STEEPEST.to_radians().cos();
        for piece in painted {
            assert!(slopes(piece).iter().all(|&up| up > steepest - 0.2), "{:?}", slopes(piece));
        }
        for piece in tiled {
            assert!(slopes(piece).iter().all(|&up| up < 0.95), "{:?}", slopes(piece));
        }
    }

    #[test]
    fn custom_materials_replace_roblox_textures() {
        // Rock drawn with a custom material: its own texture, untinted, at
        // its own scale; Grass stays Roblox's, tinted the map's colour.
        let mut terrain = Terrain::test_ground(2, 16);
        terrain.use_variant(8, "rbxassetid://123", 10.0);
        assert_eq!(terrain.roblox_texture(8), Some(("123".to_string(), [1.0; 3])));
        assert_eq!(terrain.texture_studs(8), 10.0);
        let (grass, tint) = terrain.roblox_texture(2).unwrap();
        assert_eq!(grass, ROBLOX_TEXTURES[2]);
        assert_eq!(tint, DEFAULT_COLORS[2].map(|c| f64::from(c) / 255.0));
        assert_eq!(terrain.texture_studs(2), ROBLOX_TEXTURE_STUDS);
        assert!(terrain.roblox_texture(WATER).is_none());
    }

    #[test]
    fn no_piece_is_wider_than_a_part_can_be() {
        // Ground 1280 studs across (40 x 40 chunks of 8 voxels), gentle
        // enough to simplify to a few huge triangles: its tiled edges would
        // be one piece that long, and its painted top a triangle or two as
        // wide. A part is at most 2048 studs; pieces keep to their block
        // (`WIDE_PIECE` tiles) and triangles to `LONGEST_EDGE`, so they
        // reach past the block by less than that each way.
        let terrain = Terrain::test_ground(40, 8);
        let pieces = terrain.meshes(Pieces::Wide);
        let block = WIDE_PIECE as f64 * TILE as f64 * VOXEL;
        assert!(pieces.iter().any(|p| p.texture.is_none()) && pieces.len() > 2);
        for p in &pieces {
            assert!(p.size.iter().all(|&s| s <= block + 2.0 * LONGEST_EDGE && s < 2048.0), "{:?}", p.size);
        }
    }

    #[test]
    fn material_patterns_repeat_seamlessly() {
        for m in 1..23u8 {
            for (x, z) in [(0.3, 5.1), (7.77, 15.9), (12.0, 0.01)] {
                let here = patterns::look(m, x, z, 0.05);
                let there = patterns::look(m, x + TEXTURE_STUDS, z - 2.0 * TEXTURE_STUDS, 0.05);
                assert!((0..3).all(|k| (here.tint[k] - there.tint[k]).abs() < 1e-6) && (here.glow - there.glow).abs() < 1e-6, "material {m} at {x}, {z}");
            }
        }
    }

    #[test]
    fn a_piece_that_fails_to_upload_becomes_blocks_where_it_was() {
        // Two chunks of ground side by side, a tile each: rough enough that
        // small pieces keep them apart.
        let side = 32usize;
        let mut chunks = HashMap::new();
        for cx in 0..2i64 {
            let (mut materials, mut occupancy) = (vec![0u8; side * side * side], vec![0u8; side * side * side]);
            for y in 0..side {
                for z in 0..side {
                    for x in 0..side {
                        let wx = (cx * 32) as usize + x;
                        let top = 6.0 + 2.0 * ((wx as f64 * 1.7).sin() + (z as f64 * 1.3).cos());
                        if (y as f64) < top {
                            let i = x + side * (z + side * y);
                            materials[i] = 8;
                            occupancy[i] = 255;
                        }
                    }
                }
            }
            chunks.insert([cx, 0, 0], (materials, occupancy));
        }
        let terrain = Terrain { side: side as i64, chunks, colors: DEFAULT_COLORS, group: 1, variants: Default::default() };
        for layout in [Pieces::Wide, Pieces::Small] {
            let pieces = terrain.meshes(layout);
            // Every piece knows all the tiles its triangles reach, not just
            // the tile that put each triangle in the piece.
            for piece in &pieces {
                let have: std::collections::HashSet<[i64; 3]> = piece.tiles.iter().copied().collect();
                let need = super::audit::piece_touching_tiles(piece);
                assert!(need.is_subset(&have), "piece at {:?} lacks tiles {:?}", piece.center, need.difference(&have).collect::<Vec<_>>());
            }
            let tiles: Vec<[i64; 3]> = pieces.iter().flat_map(|p| p.tiles.clone()).collect();
            assert!(pieces.iter().all(|p| !p.tiles.is_empty()));
            assert!(tiles.contains(&[0, 0, 0]) && tiles.contains(&[1, 0, 0]), "{tiles:?}");
        }
        // Blocks where one tile is: that chunk's, none of the other's.
        let all = terrain.blocks(false);
        let first = terrain.blocks_in(&[[0, 0, 0]]);
        assert!(!first.is_empty() && first.len() < all.len());
        assert!(first.iter().all(|b| nums(b, 2)[0] < 128.0));
        assert_eq!(first.len() + terrain.blocks_in(&[[1, 0, 0]]).len(), all.len());
        assert!(terrain.blocks_in(&[[5, 0, 0]]).is_empty());
    }

    /// A 16x16x16 chunk at the origin with `voxel(x, y, z)` = (material,
    /// occupancy) in each voxel.
    fn chunk16(voxel: impl Fn(usize, usize, usize) -> (u8, u8)) -> Terrain {
        let mut runs = Vec::new();
        for y in 0..16 {
            for z in 0..16 {
                for x in 0..16 {
                    match voxel(x, y, z) {
                        (m, 255) | (m @ 0, _) => runs.push(m),
                        (m, o) => runs.extend([0x40 | m, o]),
                    }
                }
            }
        }
        Terrain::decode(&grid(4, [0, 0, 0], &runs), &[], 1).unwrap().unwrap()
    }

    /// Whether a part row's box contains a point.
    fn contains(row: &J, p: [f64; 3]) -> bool {
        let (cf, size) = (nums(row, 2), nums(row, 3));
        let d = [p[0] - cf[0], p[1] - cf[1], p[2] - cf[2]];
        (0..3).all(|k| (0..3).map(|r| d[r] * cf[3 + 3 * r + k]).sum::<f64>().abs() <= size[k] / 2.0 + 1e-9)
    }

    /// Voxel centres (studs) where `terrain` has no ground.
    fn air_centres(terrain: &Terrain) -> Vec<[f64; 3]> {
        let mut out = Vec::new();
        for y in 0..16 {
            for z in 0..16 {
                for x in 0..16 {
                    let (m, o) = terrain.voxel([x, y, z]);
                    if m == AIR || o < SOLID {
                        out.push([x, y, z].map(|c| (c as f64 + 0.5) * VOXEL));
                    }
                }
            }
        }
        out
    }

    #[test]
    fn flat_ground_gets_one_plate_and_slopes_tilt() {
        // The bottom two layers full rock over 3 x 3 chunks: ground drawn at
        // 8 studs, but for its rounded outer edge.
        let side = 32usize;
        let mut chunks = HashMap::new();
        for cx in 0..3i64 {
            for cz in 0..3i64 {
                let (mut materials, mut occupancy) = (vec![0u8; side * side * side], vec![0u8; side * side * side]);
                for i in 0..side * side * 2 {
                    materials[i] = 8;
                    occupancy[i] = 255;
                }
                chunks.insert([cx, 0, cz], (materials, occupancy));
            }
        }
        let terrain = Terrain { side: side as i64, chunks, colors: DEFAULT_COLORS, group: 1, variants: Default::default() };
        let colliders = terrain.colliders(Colliders::Accurate);
        // In the middle, a flat plate 4 thick with its top where the ground
        // is drawn (within a third of a stud: the plate also covers the
        // ground's rounded rim); the layer under the plates gets boxes only
        // along its open sides, all under the plates.
        let middle: Vec<&J> = colliders.iter().filter(|c| contains(c, [192.0, 7.0, 192.0])).collect();
        assert_eq!(middle.len(), 1, "{middle:?}");
        let plate = middle[0];
        assert_eq!((&plate[0], &plate[6], &plate[8]), (&json!("TerrainCollider"), &json!(1), &json!(true)));
        let cf = nums(plate, 2);
        assert!((cf[7] - 1.0).abs() < 1e-5 && (cf[1] - 6.0).abs() < 0.35 && (nums(plate, 3)[1] - 4.0).abs() < 1e-9, "{plate:?}");
        assert!(nums(plate, 3)[0] > 64.0);
        // Voxel boxes: square to the world, 4 studs across one way (plates
        // are at least 8).
        let boxes: Vec<&J> = colliders
            .iter()
            .filter(|c| nums(c, 2)[3..] == [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0] && (nums(c, 3)[0] <= 4.0 || nums(c, 3)[2] <= 4.0))
            .collect();
        assert!(!boxes.is_empty() && boxes.iter().all(|b| nums(b, 2)[1] + nums(b, 3)[1] / 2.0 <= 4.0 + 1e-9), "{boxes:?}");
        assert!(!colliders.iter().any(|c| contains(c, [192.0, 2.0, 192.0])), "the middle is buried");

        // A walkable slope, rising half a stud per stud along x.
        let slope = |rise: f64| -> Vec<[f64; 3]> {
            (0..4).flat_map(|x| (0..4).map(move |z| [x as f64, z as f64, x as f64 * rise])).collect()
        };
        let plane = Plane::fit(&slope(0.5));
        assert!((plane.a - 0.5).abs() < 1e-9 && plane.b.abs() < 1e-9 && plane.error < 1e-9);
        let row = terrain.plate_row(Facing::UP, [0, 0], 4, plane);
        let cf = nums(&row, 2);
        // Up is (-0.5, 1, 0), normalised.
        let length = 1.25f64.sqrt();
        assert!((cf[4] + 0.5 / length).abs() < 1e-9 && (cf[7] - 1.0 / length).abs() < 1e-9, "{cf:?}");
        assert!((nums(&row, 3)[0] - (16.0 * length + 2.0)).abs() < 1e-9);
    }

    #[test]
    fn cliffs_get_plates_facing_out_of_them() {
        // A cliff facing +x, 32 studs high: ground to y 40 for x under 32
        // studs, to y 8 past it.
        let terrain = chunk16(|x, y, _| if y < 2 || (x < 8 && y < 10) { (8, 255) } else { (0, 0) });
        let colliders = terrain.colliders(Colliders::Accurate);
        // Halfway up, a plate facing +x with its face on the drawn cliff
        // (at 32 studs, square there: the cliff's edges are rounded).
        let face: Vec<&J> = colliders.iter().filter(|c| contains(c, [31.0, 24.0, 30.0])).collect();
        assert_eq!(face.len(), 1, "{face:?}");
        let cf = nums(face[0], 2);
        let up = [cf[4], cf[7], cf[10]];
        assert!(up[0] > 0.99, "{face:?}");
        assert!(!contains(face[0], [33.5, 24.0, 30.0]), "{face:?}");
        // So the voxels on the face get no boxes.
        assert!(!colliders.iter().any(|c| nums(c, 2)[3..] == [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0] && contains(c, [30.0, 24.0, 30.0])));
        // No wall plate stands out into the air in front of it (under its
        // rounded top edge, which a tilted floor plate can reach past).
        for p in air_centres(&terrain).into_iter().filter(|p| p[1] < 34.0) {
            assert!(!colliders.iter().any(|c| contains(c, p)), "a collider fills the air at {p:?}");
        }
    }

    #[test]
    fn high_colliders_refine_rough_ground() {
        // A rolling surface, 2 to 6 voxels high, so one plane doesn't fit
        // whole 64-stud squares.
        let terrain = chunk16(|x, y, z| {
            let top = 2 + (x * 3 + z * 5) % 5;
            if y < top { (8, 255) } else { (0, 0) }
        });
        let accurate = terrain.colliders(Colliders::Accurate);
        let high = terrain.colliders(Colliders::High);
        assert!(high.len() > accurate.len(), "{} vs {}", high.len(), accurate.len());
    }

    #[test]
    fn colliders_never_fill_caves_or_open_air() {
        // A cave (y 2-5) between a floor (y 0-1) and a crust: one voxel thick
        // (too thin to put a plate on), then four (thick enough).
        for crust in [7, 10] {
            let terrain = chunk16(|_, y, _| if y < 2 || (6..crust).contains(&y) { (8, 255) } else { (0, 0) });
            let colliders = terrain.colliders(Colliders::Accurate);
            // Both crusts can be stood on: something in their top voxel.
            let top = (crust as f64 - 0.5) * VOXEL;
            assert!(colliders.iter().any(|c| contains(c, [30.0, top, 30.0])), "crust to {crust}: nothing on top");
            for p in air_centres(&terrain) {
                assert!(!colliders.iter().any(|c| contains(c, p)), "crust to {crust}: a collider fills the air at {p:?}");
            }
            // The cave's floor can be stood on.
            assert!(colliders.iter().any(|c| contains(c, [30.0, 7.5, 30.0])), "crust to {crust}: no floor");
        }

        // Ground over only part of a square: no plate reaching into the air.
        let terrain = chunk16(|x, y, _| if x < 9 && y < 3 { (2, 255) } else { (0, 0) });
        let colliders = terrain.colliders(Colliders::Accurate);
        for p in air_centres(&terrain) {
            assert!(!colliders.iter().any(|c| contains(c, p)), "a collider fills the air at {p:?}");
        }
        // Standing where the ground is drawn (11.2 studs up there: its edge,
        // two columns on, is rounded).
        assert!(colliders.iter().any(|c| contains(c, [10.0, 11.0, 30.0])));
    }

    #[test]
    fn thin_terrain_is_drawn_and_solid_but_dust_isnt() {
        // A sheet one voxel thick, a third full, at y = 5; then only dust.
        for (occupancy, drawn) in [(85u8, true), (10, false)] {
            let terrain = chunk16(|_, y, _| if y == 5 { (8, occupancy) } else { (0, 0) });
            assert_eq!(!terrain.blocks(false).is_empty(), drawn);
            assert_eq!(!terrain.colliders(Colliders::Accurate).is_empty(), drawn);
            let pieces = terrain.meshes(Pieces::Wide);
            assert_eq!(!pieces.is_empty(), drawn);
            // As thick as it's full: a third of a voxel, around the voxel's
            // middle (y 22); simplifying may move it by up to its tolerance.
            if drawn {
                let surface = Surface::build(&terrain, false);
                let ys: Vec<f64> = surface.vertices.values().map(|v| v[1]).collect();
                let (lo, hi) = (ys.iter().copied().fold(f64::MAX, f64::min), ys.iter().copied().fold(f64::MIN, f64::max));
                assert!((lo - (22.0 - 2.0 / 3.0)).abs() < 0.05 && (hi - (22.0 + 2.0 / 3.0)).abs() < 0.05, "{lo}..{hi}");
                let (lo, hi) = pieces.iter().fold((f64::MAX, f64::MIN), |(lo, hi), p| {
                    (lo.min(p.center[1] - p.size[1] / 2.0), hi.max(p.center[1] + p.size[1] / 2.0))
                });
                assert!(lo < 22.0 && hi > 22.0 && hi - lo > 0.5 && (lo - 21.33).abs() <= SIMPLIFY_STUDS, "{lo}..{hi}");
            }
        }
    }

    #[test]
    fn thin_walls_standing_on_ground_are_drawn() {
        // A floor (y 0-1) and on it a wall one voxel thick and a third full
        // (x = 8, y 2-7): it touches the floor, but still has to show.
        let terrain = chunk16(|x, y, _| match (x, y) {
            (_, 0..=1) => (8, 255),
            (8, 2..=7) => (8, 85),
            _ => (0, 0),
        });
        let surface = Surface::build(&terrain, false);
        let wall = surface.vertices.values().filter(|v| v[1] > 16.0 && (v[0] - 34.0).abs() < 2.0).count();
        assert!(wall > 20, "{wall} vertices up the wall");
        let blocks = terrain.blocks(false);
        assert!(blocks.iter().any(|r| contains(r, [34.0, 20.0, 30.0])));
    }

    #[test]
    fn caves_under_a_crust_keep_their_material() {
        // Grass crust (y 10-13) over a rock-floored cave (floor top y 2).
        let terrain = chunk16(|_, y, _| match y {
            0..=1 => (8, 255),
            10..=13 => (2, 255),
            _ => (0, 0),
        });
        let pieces = terrain.meshes(Pieces::Wide);
        // The painted (top) pieces stay up on the crust; the cave floor is rock.
        for p in pieces.iter().filter(|p| p.texture.is_some()) {
            assert!(p.center[1] - p.size[1] / 2.0 > 40.0, "{:?} {:?}", p.center, p.size);
        }
        assert!(pieces.iter().any(|p| p.texture.is_none() && p.material == 8 && p.center[1] < 20.0));
    }

    #[test]
    fn simplifying_keeps_the_shape_and_material_borders() {
        // A flat 8x8 grid (1-stud squares) in the plane y = 0: grass where
        // x < 4, rock beyond.
        let mut positions = Vec::new();
        for z in 0..=8 {
            for x in 0..=8 {
                positions.push([x as f64, 0.0, z as f64]);
            }
        }
        let id = |x: u32, z: u32| z * 9 + x;
        let (mut triangles, mut materials) = (Vec::new(), Vec::new());
        for z in 0..8 {
            for x in 0..8 {
                let m = if x < 4 { 2 } else { 8 };
                triangles.push([id(x, z), id(x, z + 1), id(x + 1, z + 1)]);
                triangles.push([id(x, z), id(x + 1, z + 1), id(x + 1, z)]);
                materials.extend([m, m]);
            }
        }
        let mut mesh = Mesh { positions, triangles, materials };
        decimate(&mut mesh, 1.0);
        assert!(mesh.triangles.len() < 128 / 4, "{} triangles left", mesh.triangles.len());

        let area = |t: &[u32; 3]| {
            let [a, b, c] = t.map(|v| mesh.positions[v as usize]);
            let n = cross(sub(b, a), sub(c, a));
            dot3(n, n).sqrt() / 2.0
        };
        // Still flat, still the whole square, each material still its half.
        assert!(mesh.positions.iter().all(|p| p[1].abs() < 1e-9));
        let grass: f64 = mesh.triangles.iter().zip(&mesh.materials).filter(|(_, &m)| m == 2).map(|(t, _)| area(t)).sum();
        let rock: f64 = mesh.triangles.iter().zip(&mesh.materials).filter(|(_, &m)| m == 8).map(|(t, _)| area(t)).sum();
        assert!((grass - 32.0).abs() < 1e-6 && (rock - 32.0).abs() < 1e-6, "{grass} {rock}");
        // And they still face up.
        for t in &mesh.triangles {
            let [a, b, c] = t.map(|v| mesh.positions[v as usize]);
            assert!(cross(sub(b, a), sub(c, a))[1] > 0.0);
        }
    }

    #[test]
    fn simplifying_across_tiles_closes_the_seams() {
        // A flat 320-stud square of 8-stud squares, grass and rock halves:
        // three tiles each way. The seams simplify as well as the rest.
        let n = 40u32;
        let mut positions = Vec::new();
        for z in 0..=n {
            for x in 0..=n {
                positions.push([x as f64 * 8.0 - 3.0, 12.0, z as f64 * 8.0 - 3.0]);
            }
        }
        let id = |x: u32, z: u32| z * (n + 1) + x;
        let (mut triangles, mut materials) = (Vec::new(), Vec::new());
        for z in 0..n {
            for x in 0..n {
                let m = if x < n / 2 { 2 } else { 8 };
                triangles.push([id(x, z), id(x, z + 1), id(x + 1, z + 1)]);
                triangles.push([id(x, z), id(x + 1, z + 1), id(x + 1, z)]);
                materials.extend([m, m]);
            }
        }
        let mut mesh = Mesh { positions, triangles, materials };
        decimate(&mut mesh, 1.0);
        assert!(mesh.triangles.len() < 200, "{} of 3200 triangles left", mesh.triangles.len());
        let area = |t: &[u32; 3]| {
            let [a, b, c] = t.map(|v| mesh.positions[v as usize]);
            let n = cross(sub(b, a), sub(c, a));
            (dot3(n, n).sqrt() / 2.0, n[1])
        };
        assert!(mesh.positions.iter().all(|p| (p[1] - 12.0).abs() < 1e-9));
        for m in [2, 8] {
            let total: f64 = mesh.triangles.iter().zip(&mesh.materials).filter(|(_, &k)| k == m).map(|(t, _)| area(t).0).sum();
            assert!((total - 160.0 * 320.0).abs() < 1e-6, "material {m}: {total}");
        }
        assert!(mesh.triangles.iter().all(|t| area(t).1 > 0.0));
    }

    #[test]
    fn textures_are_pngs() {
        let terrain = Terrain::decode(&grid(1, [0, 0, 0], &[0x80 | 2, 7]), &[], 0).unwrap().unwrap();
        let png = terrain.texture(2);
        assert_eq!(&png[1..4], b"PNG");
        assert!(png.len() > 1000);
        assert_eq!(base64(b"Man"), "TWFu");
        assert_eq!(base64(b"Ma"), "TWE=");
    }
}

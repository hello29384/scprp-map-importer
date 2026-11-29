//! Geometry normaliser: turns a parsed [`Document`] into the runtime record
//! schema the SCP:RP loader consumes.
//!
//! This is a direct port of `convert.py`'s `normalize()`, `select_root()`,
//! `descend()` and the origin rule. The output rows are byte-for-byte
//! equivalent (numerically identical) to the Python `records.json`, which the
//! reference `map.json` was validated against.
//!
//! Records are emitted **unrounded** (full f64 precision), exactly like
//! `records.json` / `map.json`. JSON float *formatting* may differ from Python
//! (e.g. `1e-5` vs `1e-05`) but every value round-trips to the identical f64,
//! so the in-game result is identical.

use crate::error::{Error, Result};
use crate::model::{Document, Ref, Value};
use serde_json::{json, Map, Number, Value as J};
use std::collections::{BTreeMap, HashMap};

/// Classes that become a spawned part.
const PARTS: &[&str] = &[
    "Part",
    "MeshPart",
    "WedgePart",
    "CornerWedgePart",
    "TrussPart",
    "Seat",
    "VehicleSeat",
    "SpawnLocation",
    "UnionOperation",
    "IntersectOperation",
    "NegateOperation",
];

/// Mesh child classes.
const MESHES: &[&str] = &["SpecialMesh", "BlockMesh", "CylinderMesh", "FileMesh"];

/// Light classes carried over from a part (directly, or via an Attachment).
const LIGHTS: &[&str] = &["PointLight", "SpotLight", "SurfaceLight"];

/// Default part colour when only a legacy BrickColor (or nothing) is present.
const DEFAULT_GRAY: [f64; 3] = [0.639215686, 0.635294118, 0.647058824];

/// How to treat CSG unions. A saved file only references a union's shape by
/// asset id (fetching it needs a Roblox login) and a script can't build one
/// from that id, so the real shape can't be reproduced.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum UnionMode {
    /// Skip unions entirely.
    Skip,
    /// Replace each union with a solid box of the same size/CFrame (default).
    /// Keeps colour/material/etc., but cut-outs (e.g. doorways) come out filled.
    #[default]
    Box,
}

/// How to treat MeshPart collisions.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum MeshCollision {
    /// Collide as the shape Roblox saved (invisible boxes standing in for
    /// it) where a mesh's or union's box would wall off much more; otherwise
    /// as the box (default). See `shape_boxes`.
    #[default]
    Shape,
    /// Use the underlying Part box for collision.
    Box,
    /// Disable collision on converted MeshParts.
    Off,
}

/// The converted map, ready to serve over HTTP.
pub struct MapData {
    /// 12-hex-char identifier (matches the loader's `HTTPMAP_%x+` requirement).
    pub id: String,
    /// Full path of the selected root, e.g. `Workspace/Map`.
    pub root_path: String,
    /// World-space spawn origin `[x, y, z]`.
    pub origin: [f64; 3],
    /// The record rows (each a 17-element JSON array).
    pub items: Vec<J>,
    pub source_parts: usize,
    pub exported_parts: usize,
    pub skipped_parts: usize,
    pub unique_mesh_ids: usize,
    /// Lights carried on exported parts.
    pub lights: usize,
    /// Model/Folder groups that hold exported parts, as `[Name, ClassName,
    /// ParentGroupId]`. A group's id is its index + 1 (0 means "no group"), and
    /// a parent always comes before its children.
    pub groups: Vec<J>,
    /// SurfaceGuis carried on exported parts.
    pub surface_guis: usize,
    /// Unions exported as boxes, with what's needed to rebuild them from their
    /// parts (see [`crate::unions`]). Includes unions whose parts are embedded
    /// in the place file: they are expanded in the bot's rebuild stage, after
    /// any unions nested inside them have been fetched.
    pub unions: Vec<crate::unions::UnionRef>,
    /// Parts of unions embedded in the place file (`ChildData`), keyed by the
    /// synthetic id in `unions`. In memory only: the bot keeps them alongside
    /// downloaded assets when resolving, so nested asset ids are discovered
    /// before expansion rather than lost to an eager parse.
    pub embedded_unions: HashMap<String, crate::unions::UnionAsset>,
    /// The map's terrain (see [`crate::terrain`]), with its own group. Kept
    /// apart from `items`, which match the reference export; the bot adds its
    /// parts (meshes and colliders, or blocks).
    pub terrain: Option<crate::terrain::Terrain>,
    /// Count of each conversion issue code (e.g. `union_skipped` -> 3).
    pub issue_counts: BTreeMap<String, usize>,
    /// The map's own lighting, if the file has its `Lighting` service.
    pub lighting: Option<crate::lights::SourceLighting>,
}

// --- small property accessors mirroring the Python helpers -------------------

/// First key present in `props` whose value is a non-empty string.
fn content(props: &crate::model::Props, keys: &[&str]) -> String {
    for k in keys {
        if let Some(Value::Str(s)) = props.get(*k) {
            if !s.is_empty() {
                return s.clone();
            }
        }
    }
    String::new()
}

/// Whether any of `keys` exists in `props` (regardless of value type).
fn has_any(props: &crate::model::Props, keys: &[&str]) -> bool {
    keys.iter().any(|k| props.contains_key(*k))
}

/// Port of `vector()`: pick the first *present* key, validate it as a numeric
/// tuple of `length`, else fall back to `default`; error if neither works. A
/// present-but-wrong-type value is an error (never silently defaulted), matching
/// Python.
fn vector(
    props: &crate::model::Props,
    keys: &[&str],
    default: Option<&[f64]>,
    length: usize,
) -> Result<Vec<f64>> {
    let chosen = keys.iter().find_map(|k| props.get(*k));
    match chosen {
        Some(Value::Vec(v)) if v.len() == length && v.iter().all(|x| x.is_finite()) => {
            Ok(v.clone())
        }
        Some(_) => Err(Error::format(format!(
            "Invalid/missing {}",
            keys.join("/")
        ))),
        None => match default {
            Some(d) => Ok(d.to_vec()),
            None => Err(Error::format(format!(
                "Invalid/missing {}",
                keys.join("/")
            ))),
        },
    }
}

/// A numeric enum token: first present key as an integer, else `default`.
fn token(
    props: &crate::model::Props,
    keys: &[&str],
    default: f64,
) -> f64 {
    for k in keys {
        if let Some(Value::Num(n)) = props.get(*k) {
            return *n;
        }
    }
    default
}

/// A boolean property with a default.
fn get_bool(
    props: &crate::model::Props,
    key: &str,
    default: bool,
) -> bool {
    match props.get(key) {
        Some(Value::Bool(b)) => *b,
        _ => default,
    }
}

// --- JSON emission helpers --------------------------------------------------

/// A finite f64 as a JSON number.
fn f(n: f64) -> J {
    J::Number(Number::from_f64(n).expect("value checked finite"))
}

/// A float tuple as a JSON array (floats).
fn vecf(v: &[f64]) -> J {
    J::Array(v.iter().map(|x| f(*x)).collect())
}

/// An integer tuple as a JSON array (ints) — used for Python int-literal
/// defaults like `[0,0,0]` / `[1,1,1]`.
fn veci(v: &[i64]) -> J {
    J::Array(v.iter().map(|x| json!(x)).collect())
}

/// A numeric field: present -> f64, absent -> the given integer default.
fn num_field(
    props: &crate::model::Props,
    key: &str,
    default_int: i64,
) -> J {
    match props.get(key) {
        Some(Value::Num(n)) if n.is_finite() => f(*n),
        _ => json!(default_int),
    }
}

// --- custom materials ---------------------------------------------------------

/// The map's custom materials (MaterialVariants) that have a colour map: by
/// (name, base material number), their colour map and how many studs it
/// spans. SCP:RP can't make custom materials, so parts using one get its
/// colour map as tiling textures instead of showing the plain base material.
/// Like Roblox, a variant in MaterialService wins over copies elsewhere.
/// Saved places often lack the variants their parts name (Kamino's "Kamino
/// Floor" isn't in the file); those parts get their plain colour.
fn material_variants(doc: &Document) -> std::collections::HashMap<(String, i64), (String, f64)> {
    let in_service = |n: &crate::model::Node| {
        let mut parent = n.parent;
        while let Some(p) = parent.and_then(|p| doc.nodes.get(&p)) {
            if p.class == "MaterialService" {
                return true;
            }
            parent = p.parent;
        }
        false
    };
    let mut variants = std::collections::HashMap::new();
    for n in doc.nodes_in_order().filter(|n| n.class == "MaterialVariant") {
        let color_map = content(&n.props, &["ColorMap", "ColorMapContent"]);
        if color_map.is_empty() {
            continue;
        }
        let base = token(&n.props, &["BaseMaterial"], 256.0) as i64;
        let studs = match n.props.get("StudsPerTile") {
            Some(Value::Num(s)) if *s > 0.0 => *s,
            _ => 10.0,
        };
        let key = (n.name().to_string(), base);
        if in_service(n) || !variants.contains_key(&key) {
            variants.insert(key, (color_map, studs));
        }
    }
    variants
}

// --- root selection & traversal ---------------------------------------------

/// Port of `select_root()`.
fn select_root(doc: &Document, requested: Option<&str>) -> Result<Ref> {
    if let Some(req) = requested {
        let mut matches = Vec::new();
        for &r in &doc.order {
            if doc.path(r)? == req {
                matches.push(r);
            }
        }
        if matches.len() != 1 {
            return Err(Error::format(format!(
                "Root must match exactly one instance: {req:?} ({} matches)",
                matches.len()
            )));
        }
        return Ok(matches[0]);
    }

    // First Workspace in insertion order, all of it: a map made in Studio
    // often keeps buildings, signs and props beside its `Map` folder (Coruscant
    // border: 1,882 visible parts, whole buildings, outside it). Except a
    // place saved from an SCP:RP server: just its `F3XBuilt` folder (the rest
    // of that Workspace is the game's own, its `Map` empty), when that's the
    // one of the two holding parts.
    let workspace = doc.nodes_in_order().find(|n| n.class == "Workspace");
    if let Some(ws) = workspace {
        let holding = |name: &str| -> Vec<Ref> {
            ws.children
                .iter()
                .copied()
                .filter(|r| {
                    doc.nodes.get(r).is_some_and(|c| {
                        c.props.get("Name").and_then(Value::as_str) == Some(name)
                            && (c.class == "Folder" || c.class == "Model")
                            && has_parts(doc, c.referent)
                    })
                })
                .collect()
        };
        let built = holding("F3XBuilt");
        if built.len() == 1 && holding("Map").is_empty() {
            return Ok(built[0]);
        }
        return Ok(ws.referent);
    }

    // Otherwise require a single root.
    let roots: Vec<Ref> = doc
        .nodes_in_order()
        .filter(|n| n.parent.is_none())
        .map(|n| n.referent)
        .collect();
    if roots.len() != 1 {
        return Err(Error::format(
            "This model file has multiple roots; choose one with a root path",
        ));
    }
    Ok(roots[0])
}

/// Whether any descendant of `root` is a part the converter exports.
fn has_parts(doc: &Document, root: Ref) -> bool {
    let mut pending = vec![root];
    let mut seen = std::collections::HashSet::new();
    while let Some(r) = pending.pop() {
        let Some(node) = doc.nodes.get(&r) else { continue };
        if !seen.insert(r) {
            continue;
        }
        if r != root && PARTS.contains(&node.class.as_str()) && node.class != "NegateOperation" {
            return true;
        }
        pending.extend(node.children.iter().copied());
    }
    false
}

/// Port of `descend()`: pre-order DFS with cycle detection.
fn descend(doc: &Document, root: Ref) -> Result<Vec<Ref>> {
    let mut out = Vec::new();
    let mut pending = vec![root];
    let mut seen = std::collections::HashSet::new();
    while let Some(r) = pending.pop() {
        if !seen.insert(r) {
            return Err(Error::format("Cycle or repeated child in instance hierarchy"));
        }
        out.push(r);
        if let Some(node) = doc.nodes.get(&r) {
            for &child in node.children.iter().rev() {
                pending.push(child);
            }
        }
    }
    Ok(out)
}

/// Instance classes rebuilt as groups around the parts they contain.
const GROUPS: &[&str] = &["Model", "Folder"];

/// The nearest Model/Folder strictly above `r`, without leaving `root` (which
/// counts if it is itself a Model/Folder). Other containers are looked through.
fn enclosing_group(doc: &Document, root: Ref, r: Ref) -> Option<Ref> {
    if r == root {
        return None;
    }
    let mut current = doc.nodes.get(&r)?.parent?;
    loop {
        let node = doc.nodes.get(&current)?;
        if GROUPS.contains(&node.class.as_str()) {
            return Some(current);
        }
        if current == root {
            return None;
        }
        current = node.parent?;
    }
}

/// The id of group `g`, registering it (and its enclosing groups first) on
/// first use, so only groups that end up holding parts are emitted.
fn group_id(
    doc: &Document,
    root: Ref,
    g: Ref,
    ids: &mut std::collections::HashMap<Ref, usize>,
    groups: &mut Vec<J>,
) -> usize {
    if let Some(&id) = ids.get(&g) {
        return id;
    }
    let parent = match enclosing_group(doc, root, g) {
        Some(p) => group_id(doc, root, p, ids, groups),
        None => 0,
    };
    let node = &doc.nodes[&g];
    groups.push(json!([node.name(), node.class, parent]));
    let id = groups.len();
    ids.insert(g, id);
    id
}

// --- meshes' collision shapes -------------------------------------------------

/// A mesh is given its collision shape (see `shape_boxes`) only if it's at
/// least this many studs across two ways, room for someone to be walled off
/// in its box (a smaller one colliding as its box hardly matters)...
const SHAPE_MIN: f64 = 8.0;
/// ...if the boxes standing in for its shape take less than this share of
/// its box...
const SHAPE_GAIN: f64 = 0.6;
/// ...and if that takes at most this many boxes.
const MOST_SHAPE_BOXES: usize = 256;

/// Boxes standing in for a collision shape, shared by the parts that have it.
type StandIns = std::rc::Rc<Vec<crate::physics::Block>>;

/// A part's collision shape as read (see `physics::hulls`), shared likewise.
type Hulls = std::rc::Rc<Vec<crate::physics::Hull>>;

/// A collision shape (`PhysicalConfigData`) at a size (its bits).
type SizedShape = (std::sync::Arc<[u8]>, [u64; 3]);

/// Collision shapes read so far, by `PhysicalConfigData` (many parts share a
/// mesh), and the boxes made of them by size.
#[derive(Default)]
struct Shapes {
    hulls: std::collections::HashMap<std::sync::Arc<[u8]>, Option<Hulls>>,
    boxes: std::collections::HashMap<SizedShape, Option<StandIns>>,
}

/// A MeshPart's collision shape as boxes in its own axes, scaled to `size`
/// (see `physics`), when its box would wall off much more than that (a
/// building, an arch, a tunnel as one mesh): the part then doesn't collide
/// and invisible boxes do. `None` keeps its box: no shape saved (a mesh set
/// to collide as its box), small, mostly solid, or one not read.
fn shape_boxes(props: &crate::model::Props, size: &[f64], shapes: &mut Shapes) -> Option<StandIns> {
    let Some(Value::Bytes(data)) = props.get("PhysicalConfigData") else { return None };
    let mut sorted = size.to_vec();
    sorted.sort_by(f64::total_cmp);
    if sorted[1] < SHAPE_MIN {
        return None;
    }
    let key = (data.clone(), [size[0].to_bits(), size[1].to_bits(), size[2].to_bits()]);
    if let Some(boxes) = shapes.boxes.get(&key) {
        return boxes.clone();
    }
    let boxes = sized_shape_boxes(props, data, size, shapes).map(std::rc::Rc::new);
    shapes.boxes.insert(key, boxes.clone());
    boxes
}

fn sized_shape_boxes(
    props: &crate::model::Props,
    data: &std::sync::Arc<[u8]>,
    size: &[f64],
    shapes: &mut Shapes,
) -> Option<Vec<crate::physics::Block>> {
    let hulls = match shapes.hulls.get(data) {
        Some(hulls) => hulls.clone(),
        None => {
            let volume = match props.get("UnscaledVolume") {
                Some(Value::Num(v)) => Some(*v),
                _ => None,
            };
            let hulls = crate::physics::hulls(data, volume).map(std::rc::Rc::new);
            shapes.hulls.insert(data.clone(), hulls.clone());
            hulls
        }
    }?;
    let initial = vector(props, &["InitialSize"], Some(size), 3).ok()?;
    let scale = [0, 1, 2].map(|k| if initial[k] > 1e-6 { size[k] / initial[k] } else { 1.0 });
    let mut boxes = Vec::new();
    for hull in hulls.iter() {
        let scaled: Vec<[f64; 3]> = hull.iter().map(|p| [0, 1, 2].map(|k| p[k] * scale[k])).collect();
        boxes.extend(crate::physics::hull_boxes(&scaled));
        if boxes.len() > MOST_SHAPE_BOXES {
            return None;
        }
    }
    // Leave out bits under a stud every way (nobody's stopped by those) and
    // boxes inside another (hulls overlap).
    boxes.retain(|b| b.1.iter().any(|&s| s >= 1.0));
    let within = |a: &crate::physics::Block, b: &crate::physics::Block| {
        (0..3).all(|k| a.0[k] - a.1[k] / 2.0 >= b.0[k] - b.1[k] / 2.0 - 1e-6 && a.0[k] + a.1[k] / 2.0 <= b.0[k] + b.1[k] / 2.0 + 1e-6)
    };
    let keep: Vec<bool> = (0..boxes.len())
        .map(|i| !(0..boxes.len()).any(|j| j != i && within(&boxes[i], &boxes[j]) && (!within(&boxes[j], &boxes[i]) || j < i)))
        .collect();
    let mut i = 0;
    boxes.retain(|_| {
        i += 1;
        keep[i - 1]
    });
    let room = |b: &crate::physics::Block| b.1.iter().product::<f64>();
    let shape: f64 = boxes.iter().map(room).sum();
    (!boxes.is_empty() && shape < SHAPE_GAIN * size.iter().product::<f64>())
        .then(|| crate::physics::coalesce_boxes(boxes))
}

/// An invisible box that collides, at `centre` in the part's axes (its
/// CFrame `cf`) and turned with it: one of those standing in for a mesh's
/// collision shape.
pub(crate) fn collider_row(cf: &[f64], (centre, size): &crate::physics::Block, group: usize) -> J {
    let r = &cf[3..12];
    let at = [0, 1, 2].map(|i| cf[i] + r[3 * i] * centre[0] + r[3 * i + 1] * centre[1] + r[3 * i + 2] * centre[2]);
    json!([
        "Collider",
        "Part",
        [at[0], at[1], at[2], r[0], r[1], r[2], r[3], r[4], r[5], r[6], r[7], r[8]],
        size.map(|s| s.max(0.2)),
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
        group,
        []
    ])
}

// --- the main conversion -----------------------------------------------------

/// Convert a parsed document into [`MapData`].
pub fn convert(
    doc: &Document,
    bytes: &[u8],
    requested_root: Option<&str>,
    union_mode: UnionMode,
    mesh_collision: MeshCollision,
) -> Result<MapData> {
    let root = select_root(doc, requested_root)?;
    let root_path = doc.path(root)?;
    let selected = descend(doc, root)?;

    let mut items: Vec<J> = Vec::new();
    let mut issue_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut source_parts = 0usize;
    let mut skipped_parts = 0usize;
    let mut mesh_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut light_count = 0usize;
    let variants = material_variants(doc);
    let overrides = material_overrides(doc);
    let mut gui_count = 0usize;
    let mut unions: Vec<crate::unions::UnionRef> = Vec::new();
    let mut embedded_unions: HashMap<String, crate::unions::UnionAsset> = HashMap::new();
    let mut groups: Vec<J> = Vec::new();
    let mut group_ids: std::collections::HashMap<Ref, usize> = std::collections::HashMap::new();
    let mut shapes = Shapes::default();

    // Origin tracking (first exported Spawns/SpawnLocation part; else first
    // exported record's position).
    let mut origin: Option<[f64; 3]> = None;
    let mut first_record_pos: Option<[f64; 3]> = None;

    // Look up by `&str` and only allocate the key the first time: maps with
    // hundreds of thousands of parts hit these codes on most rows.
    let issue = |counts: &mut BTreeMap<String, usize>, code: &str| match counts.get_mut(code) {
        Some(count) => *count += 1,
        None => {
            counts.insert(code.to_string(), 1);
        }
    };
    // Nested-CSG counters are already deduplicated per union; merge their
    // fixed keys into the same map the other conversion issues use.
    let merge_issues = |counts: &mut BTreeMap<String, usize>, issues: &crate::unions::UnionIssues| {
        for (key, count) in issues.counts() {
            *counts.entry(key).or_insert(0) += count;
        }
    };

    for &referent in &selected {
        let node = match doc.nodes.get(&referent) {
            Some(n) => n,
            None => continue,
        };
        if !PARTS.contains(&node.class.as_str()) {
            continue;
        }
        source_parts += 1;
        let p = &node.props;
        let children: Vec<&crate::model::Node> = node
            .children
            .iter()
            .filter_map(|r| doc.nodes.get(r))
            .collect();

        // A NegateOperation is a volume to cut away, never solid; any left
        // loose in the tree (outside a union) is skipped in every mode.
        if node.class == "NegateOperation" {
            skipped_parts += 1;
            issue(&mut issue_counts, "negate_skipped");
            continue;
        }
        let is_union = node.class == "UnionOperation";
        // What's left where an intersect's parts overlap: its own box, which
        // is exact when they're blocks turned the same way (the usual case).
        if node.class == "IntersectOperation" {
            issue(&mut issue_counts, "intersect_box");
        }
        if is_union {
            if union_mode == UnionMode::Skip {
                skipped_parts += 1;
                issue(&mut issue_counts, "union_skipped");
                continue;
            }
            issue(&mut issue_counts, "union_box");
        }

        let cf = vector(p, &["CFrame"], None, 12)?;
        let size = vector(p, &["Size", "size"], None, 3)?;
        if size.iter().cloned().fold(f64::INFINITY, f64::min) <= 0.0 {
            return Err(Error::format(format!("Nonpositive part size at {}", doc.path(referent)?)));
        }
        // Parts saved before `Color` existed only have a legacy BrickColor.
        let legacy = match p.get("BrickColor") {
            Some(Value::Num(n)) => crate::enums::brick_color(*n),
            _ => None,
        };
        let color = vector(p, &["Color", "Color3uint8"], Some(&legacy.unwrap_or(DEFAULT_GRAY)), 3)?;
        if p.contains_key("BrickColor")
            && !p.contains_key("Color")
            && !p.contains_key("Color3uint8")
        {
            issue(&mut issue_counts, "legacy_color");
        }
        let material_number = token(p, &["Material"], 256.0);
        let mut material = crate::enums::enum_name("Material", material_number)?;
        // A custom material: its colour map, tiled (see `material_variants`).
        let variant_name = ["MaterialVariantSerialized", "MaterialVariant"].iter().find_map(|k| match p.get(*k) {
            Some(Value::Str(s)) if !s.is_empty() => Some(s.clone()),
            Some(Value::Bytes(b)) if !b.is_empty() => Some(String::from_utf8_lossy(b).into_owned()),
            _ => None,
        });
        let variant = variant_name.as_ref().and_then(|name| variants.get(&(name.clone(), material_number as i64)));
        match (&variant_name, variant) {
            (Some(_), Some(_)) => issue(&mut issue_counts, "material_variant_textured"),
            (Some(_), None) => issue(&mut issue_counts, "material_variant"),
            _ => {}
        }
        // None of its own: the custom material MaterialService draws its
        // material with, if any (see `material_overrides`).
        let (variant_name, variant) = match (variant_name, variant) {
            (None, _) => match overrides.get(&(material_number as i64)) {
                Some((name, look)) => {
                    issue(&mut issue_counts, "material_service_textured");
                    (Some(name.clone()), Some(look))
                }
                None => (None, None),
            },
            own => own,
        };
        if variant_name.is_some() && node.class != "MeshPart" {
            // With the colour map, its textures cover the part and the base
            // material's pattern would show through; without (the variant
            // isn't in the file), a custom material still isn't its base
            // material's look (plain Metal's bumps came out like studs), so
            // the part gets its plain colour.
            material = "SmoothPlastic".to_string();
        }

        let cls = match node.class.as_str() {
            "Part" | "WedgePart" | "CornerWedgePart" | "TrussPart" => node.class.clone(),
            _ => "Part".to_string(),
        };
        let shape = crate::enums::enum_name("PartType", token(p, &["Shape", "shape"], 1.0))?;
        let mut collide = get_bool(p, "CanCollide", true);

        // Mesh (field 12): None -> false.
        let mut mesh_json: Option<J> = None;
        // Boxes standing in for a mesh's collision shape (see `shape_boxes`).
        let mut stand_ins: Option<StandIns> = None;

        if node.class == "MeshPart" {
            let mesh_id = content(p, &["MeshId", "MeshID", "MeshContent"]);
            if mesh_id.is_empty() {
                skipped_parts += 1;
                issue(&mut issue_counts, "missing_mesh_id");
                continue;
            }
            // Scale = part size / the mesh's own size. A flat mesh (a sheet)
            // has size 0 along one axis, where scale doesn't matter: 1. With
            // no usable size at all, the part can't be shown right; skip it.
            let native = vector(p, &["MeshSize", "InitialSize"], Some(&[0.0, 0.0, 0.0]), 3)?;
            if native.iter().all(|n| *n <= 0.0) {
                skipped_parts += 1;
                issue(&mut issue_counts, "mesh_size_unknown");
                continue;
            }
            let scale: Vec<f64> =
                size.iter().zip(&native).map(|(s, n)| if *n > 0.0 { s / n } else { 1.0 }).collect();
            let mut texture = content(p, &["TextureID", "TextureId", "TextureContent"]);
            let mut tint = color.clone();

            if let Some(surface) = children.iter().find(|c| c.class == "SurfaceAppearance") {
                let cm = content(&surface.props, &["ColorMap", "ColorMapContent"]);
                if !cm.is_empty() {
                    texture = cm;
                }
                let sc = vector(&surface.props, &["Color"], Some(&[1.0, 1.0, 1.0]), 3)?;
                tint = color.iter().zip(&sc).map(|(a, b)| a * b).collect();
                issue(&mut issue_counts, "pbr_approximation");
            }
            // A mesh can't take Textures on its faces: a custom material's
            // colour map becomes its texture, if it has none of its own.
            if let (true, Some((color_map, _))) = (texture.is_empty(), variant) {
                texture = color_map.clone();
            }

            let vertex_color = if texture.is_empty() {
                veci(&[1, 1, 1])
            } else {
                vecf(&tint)
            };
            mesh_json = Some(J::Array(vec![
                json!("SpecialMesh"),
                json!("FileMesh"),
                json!(mesh_id.clone()),
                json!(texture),
                vecf(&scale),
                veci(&[0, 0, 0]),
                vertex_color,
            ]));
            mesh_ids.insert(mesh_id);

            if mesh_collision == MeshCollision::Off {
                collide = false;
            }
            if collide && mesh_collision == MeshCollision::Shape {
                stand_ins = shape_boxes(p, &size, &mut shapes);
                if stand_ins.is_some() {
                    collide = false;
                    issue(&mut issue_counts, "mesh_shape_colliders");
                }
            }
            if p.get("DoubleSided").map(Value::is_truthy) == Some(true) {
                // An 8th mesh field marks it for the bot, which swaps in a
                // double-sided copy of the mesh (see `mesh`); the loader
                // reads only the first seven.
                if let Some(J::Array(m)) = mesh_json.as_mut() {
                    m.push(J::Bool(true));
                }
                issue(&mut issue_counts, "double_sided");
            }
        } else {
            let child_meshes: Vec<&crate::model::Node> = children
                .iter()
                .copied()
                .filter(|c| MESHES.contains(&c.class.as_str()))
                .collect();
            if child_meshes.len() > 1 {
                issue(&mut issue_counts, "multiple_meshes");
            }
            if let Some(m) = child_meshes.first() {
                let mp = &m.props;
                let mesh_class = if m.class == "FileMesh" {
                    "SpecialMesh".to_string()
                } else {
                    m.class.clone()
                };
                let default_mesh_type = if m.class == "FileMesh" { 5.0 } else { 0.0 };
                let mesh_type =
                    crate::enums::enum_name("MeshType", token(mp, &["MeshType"], default_mesh_type))?;
                let mesh_id = content(mp, &["MeshId", "MeshID", "MeshContent"]);
                let texture_id = content(mp, &["TextureId", "TextureID", "TextureContent"]);
                let scale = if has_any(mp, &["Scale"]) {
                    vecf(&vector(mp, &["Scale"], None, 3)?)
                } else {
                    veci(&[1, 1, 1])
                };
                let offset = if has_any(mp, &["Offset"]) {
                    vecf(&vector(mp, &["Offset"], None, 3)?)
                } else {
                    veci(&[0, 0, 0])
                };
                let vcolor = if has_any(mp, &["VertexColor"]) {
                    vecf(&vector(mp, &["VertexColor"], None, 3)?)
                } else {
                    veci(&[1, 1, 1])
                };
                if !mesh_id.is_empty() {
                    mesh_ids.insert(mesh_id.clone());
                }
                mesh_json = Some(J::Array(vec![
                    json!(mesh_class),
                    json!(mesh_type),
                    json!(mesh_id),
                    json!(texture_id),
                    scale,
                    offset,
                    vcolor,
                ]));
            }
        }

        // Decals / Textures (field 13).
        let mut decals: Vec<J> = Vec::new();
        for child in &children {
            if child.class != "Decal" && child.class != "Texture" {
                continue;
            }
            let cp = &child.props;
            let color3 = if has_any(cp, &["Color3", "Color"]) {
                vecf(&vector(cp, &["Color3", "Color"], None, 3)?)
            } else {
                veci(&[1, 1, 1])
            };
            decals.push(J::Array(vec![
                json!(child.class),
                json!(child.name()),
                json!(content(cp, &["Texture", "TextureContent"])),
                json!(crate::enums::enum_name("NormalId", token(cp, &["Face"], 5.0))?),
                num_field(cp, "Transparency", 0),
                color3,
                num_field(cp, "StudsPerTileU", 2),
                num_field(cp, "StudsPerTileV", 2),
                num_field(cp, "OffsetStudsU", 0),
                num_field(cp, "OffsetStudsV", 0),
            ]));
        }
        // A custom material's colour map on every face, tinted by the part's
        // colour as Roblox tints custom materials.
        if let (Some((color_map, studs)), false) = (variant, node.class == "MeshPart") {
            for face in ["Top", "Bottom", "Left", "Right", "Front", "Back"] {
                decals.push(json!([
                    "Texture", variant_name.as_deref().unwrap_or(""), color_map, face, 0,
                    vecf(&color), studs, studs, 0, 0
                ]));
            }
        }

        // Per-face surface types (field 14).
        let sides = ["Top", "Bottom", "Left", "Right", "Front", "Back"];
        let mut surfaces: Vec<J> = Vec::with_capacity(6);
        for side in sides {
            let key = format!("{side}Surface");
            let t = token(p, &[key.as_str()], 0.0);
            surfaces.push(json!(crate::enums::enum_name("SurfaceType", t)?));
        }

        // Lights (field 15), directly on the part or on one of its Attachments.
        let mut lights: Vec<J> = Vec::new();
        for child in &children {
            if LIGHTS.contains(&child.class.as_str()) {
                lights.push(light_row(child, None)?);
            } else if child.class == "Attachment" {
                let at = vector(&child.props, &["CFrame"], Some(&IDENTITY), 12)?;
                for light in child.children.iter().filter_map(|r| doc.nodes.get(r)) {
                    if LIGHTS.contains(&light.class.as_str()) {
                        lights.push(light_row(light, Some(&at))?);
                    }
                }
            }
        }
        light_count += lights.len();

        // SurfaceGuis (field 17): text, images and frames drawn on the part.
        let mut guis: Vec<J> = Vec::new();
        for child in &children {
            if child.class == "SurfaceGui" && get_bool(&child.props, "Enabled", true) {
                guis.push(surface_gui_row(doc, child)?);
            }
        }
        gui_count += guis.len();

        // Group (field 16): the nearest enclosing Model/Folder, 0 for none.
        let group = match enclosing_group(doc, root, referent) {
            Some(g) => group_id(doc, root, g, &mut group_ids, &mut groups),
            None => 0,
        };

        // An elliptical cylinder gets its ellipse back as a mesh (see
        // `elliptic_cylinder`); decided before the row takes the mesh.
        let ellipse = shape == "Cylinder" && size[1] != size[2] && mesh_json.is_none();

        // Assemble the row: the original 14 fields, then lights and group.
        let row = J::Array(vec![
            json!(node.name()),                    // 1 Name
            json!(cls),                            // 2 ClassName
            vecf(&cf),                             // 3 CFrame (12)
            vecf(&size),                           // 4 Size (3)
            vecf(&color),                          // 5 Color (3)
            json!(material),                       // 6 Material
            num_field(p, "Transparency", 0),       // 7 Transparency
            num_field(p, "Reflectance", 0),        // 8 Reflectance
            json!(collide),                        // 9 CanCollide
            json!(get_bool(p, "CastShadow", true)),// 10 CastShadow
            json!(shape),                          // 11 Shape
            mesh_json.unwrap_or(J::Bool(false)),   // 12 Mesh or false
            J::Array(decals),                      // 13 Decals
            J::Array(surfaces),                    // 14 Surfaces
            J::Array(lights),                      // 15 Lights
            json!(group),                          // 16 Group id
            J::Array(guis),                        // 17 SurfaceGuis
        ]);
        // Still one row, whatever the ellipse.
        let row = if ellipse { crate::slab::elliptic_cylinder(&row) } else { row };

        // Origin bookkeeping.
        let pos = [cf[0], cf[1], cf[2]];
        if first_record_pos.is_none() {
            first_record_pos = Some(pos);
        }
        // The path is only built while it's still needed.
        if origin.is_none() && (node.class == "SpawnLocation" || doc.path(referent)?.contains("/Spawns/")) {
            origin = Some(pos);
        }

        if is_union {
            let asset = content(p, &["AssetId"]);
            let initial = vector(p, &["InitialSize"], Some(&size), 3)?;
            let initial_size = [initial[0], initial[1], initial[2]];
            let use_part_color = get_bool(p, "UsePartColor", false);
            // Its collision shape as boxes, should it stay a box.
            let shaped = collide && mesh_collision == MeshCollision::Shape;
            let stand_ins: Vec<J> = match shaped.then(|| shape_boxes(p, &size, &mut shapes)).flatten() {
                Some(boxes) => boxes.iter().map(|b| collider_row(&cf, b, group)).collect(),
                None => Vec::new(),
            };
            if let Some(asset_id) = crate::unions::asset_id(&asset) {
                unions.push(crate::unions::UnionRef { row: items.len(), asset_id, initial_size, use_part_color, stand_ins });
            } else if let Some(embedded) = crate::unions::parse_embedded(node) {
                if embedded.nested_ids().is_empty() {
                    // No asset to fetch: expand here as before, so direct
                    // `rbx_map::load` callers still get parts, not a box.
                    // Its row is never added, so the next row index stays put.
                    let mut union_issues = crate::unions::UnionIssues::default();
                    let expanded = crate::unions::expand_embedded_asset_with_issues(
                        &row, embedded, initial_size, use_part_color, &mut union_issues,
                    );
                    merge_issues(&mut issue_counts, &union_issues);
                    if let Some(parts) = expanded {
                        items.extend(parts);
                        issue(&mut issue_counts, "union_rebuilt");
                        if let Some(boxed) = issue_counts.get_mut("union_box") {
                            *boxed -= 1;
                            if *boxed == 0 {
                                issue_counts.remove("union_box");
                            }
                        }
                        continue;
                    }
                    // Nothing usable in it: keep the box, with the shape's
                    // stand-ins if it has them, as before.
                    if !stand_ins.is_empty() {
                        *issue_counts.entry("shape_collider_boxes".into()).or_insert(0) += stand_ins.len();
                        issue(&mut issue_counts, "union_shape_colliders");
                        items.extend(crate::unions::with_stand_ins(row, &stand_ins));
                        continue;
                    }
                } else {
                    // A nested union inside it points at an asset that must
                    // be fetched first. Keep the box row where it is and hold
                    // the parts for the bot's rebuild; only with every asset
                    // present can the whole shape be resolved.
                    let id = crate::unions::embedded_asset_id(items.len());
                    embedded_unions.insert(id.clone(), embedded);
                    unions.push(crate::unions::UnionRef { row: items.len(), asset_id: id, initial_size, use_part_color, stand_ins });
                }
            } else if !stand_ins.is_empty() {
                // Nothing to rebuild it from: it stays a box.
                *issue_counts.entry("shape_collider_boxes".into()).or_insert(0) += stand_ins.len();
                issue(&mut issue_counts, "union_shape_colliders");
                items.extend(crate::unions::with_stand_ins(row, &stand_ins));
                continue;
            }
        }
        items.push(row);
        if let Some(boxes) = stand_ins {
            items.extend(boxes.iter().map(|b| collider_row(&cf, b, group)));
            *issue_counts.entry("shape_collider_boxes".into()).or_insert(0) += boxes.len();
        }
    }

    let terrain = map_terrain(doc, &root_path, &mut groups, &mut issue_counts);
    if items.is_empty() && terrain.is_none() {
        return Err(Error::format(
            "No supported geometry found under selected root",
        ));
    }

    let terrain_start = || {
        let blocks = terrain.as_ref()?.blocks(false);
        let cf = blocks.first()?.get(2)?;
        Some([cf[0].as_f64()?, cf[1].as_f64()?, cf[2].as_f64()?])
    };
    let origin = origin
        .or(first_record_pos)
        .or_else(terrain_start)
        .ok_or_else(|| Error::format("Could not determine map origin"))?;

    // Stable hex id from the file content (satisfies the loader's %x+ rule).
    let id = sha256_hex12(bytes);

    Ok(MapData {
        id,
        root_path,
        origin,
        exported_parts: items.len(),
        source_parts,
        skipped_parts,
        unique_mesh_ids: mesh_ids.iter().filter(|s| !s.is_empty()).count(),
        lights: light_count,
        surface_guis: gui_count,
        unions,
        embedded_unions,
        terrain,
        groups,
        issue_counts,
        items,
        lighting: source_lighting(doc),
    })
}

/// What the file's `Lighting` service says (see
/// [`crate::lights::SourceLighting`]).
fn source_lighting(doc: &Document) -> Option<crate::lights::SourceLighting> {
    let lighting = doc.order.iter().filter_map(|r| doc.nodes.get(r)).find(|n| n.class == "Lighting")?;
    let p = &lighting.props;
    let color = |key: &str, default: f64| match p.get(key) {
        Some(Value::Vec(v)) if v.len() == 3 => [v[0], v[1], v[2]],
        _ => [default; 3],
    };
    let number = |key: &str| match p.get(key) {
        Some(Value::Num(n)) => Some(*n),
        _ => None,
    };
    Some(crate::lights::SourceLighting {
        // Roblox's defaults: 70, 70, 70 and 128, 128, 128 of 255.
        ambient: color("Ambient", 70.0 / 255.0),
        outdoor_ambient: color("OutdoorAmbient", 128.0 / 255.0),
        exposure: number("ExposureCompensation").unwrap_or(0.0),
    })
}

/// The Workspace's terrain (see [`crate::terrain`]), with a new `Terrain`
/// group for its parts, when the import covers the Workspace or something in
/// it. Not for a place saved from an SCP:RP server (root `F3XBuilt`): its
/// terrain is the game's own. Unreadable terrain is noted and left out.
fn map_terrain(
    doc: &Document,
    root_path: &str,
    groups: &mut Vec<J>,
    issues: &mut BTreeMap<String, usize>,
) -> Option<crate::terrain::Terrain> {
    let in_workspace = root_path == "Workspace" || root_path.starts_with("Workspace/");
    if !in_workspace || root_path == "Workspace/F3XBuilt" {
        return None;
    }
    let node = doc.nodes_in_order().find(|n| {
        n.class == "Terrain" && n.parent.and_then(|p| doc.nodes.get(&p)).is_some_and(|p| p.class == "Workspace")
    })?;
    let bytes = |key: &str| match node.props.get(key) {
        Some(Value::Bytes(b)) => b.to_vec(),
        Some(Value::Str(s)) => s.as_bytes().to_vec(),
        _ => Vec::new(),
    };
    let grid = bytes("SmoothGrid");
    if grid.len() <= 2 {
        return None;
    }
    match crate::terrain::Terrain::decode(&grid, &bytes("MaterialColors"), groups.len() + 1) {
        Ok(Some(mut terrain)) => {
            groups.push(json!(["Terrain", "Folder", 0]));
            let replaced = terrain_variants(&material_overrides(doc), &mut terrain);
            if replaced > 0 {
                *issues.entry("terrain_custom_materials".into()).or_insert(0) += replaced;
            }
            Some(terrain)
        }
        Ok(None) => None,
        Err(_) => {
            *issues.entry("terrain_unreadable".into()).or_insert(0) += 1;
            None
        }
    }
}

/// The materials the map draws with custom ones, as MaterialService says: by
/// base material number, the MaterialVariant's name, colour map and studs
/// per repeat. For each material, MaterialService's `<Material>Name` (the
/// material's own name unless set) names a MaterialVariant inside
/// MaterialService made from that material (the reference map's custom
/// "Grass" stands in for Grass so). Parts without a custom material of their
/// own,
/// and terrain, are drawn with it.
fn material_overrides(doc: &Document) -> std::collections::HashMap<i64, (String, (String, f64))> {
    let mut overrides = std::collections::HashMap::new();
    let Some(service) = doc.nodes_in_order().find(|n| n.class == "MaterialService") else { return overrides };
    let in_service = |n: &crate::model::Node| {
        let mut parent = n.parent;
        while let Some(p) = parent.and_then(|p| doc.nodes.get(&p)) {
            if p.referent == service.referent {
                return true;
            }
            parent = p.parent;
        }
        false
    };
    let variants: Vec<&crate::model::Node> =
        doc.nodes_in_order().filter(|n| n.class == "MaterialVariant" && in_service(n)).collect();
    if variants.is_empty() {
        return overrides;
    }
    for (value, name) in crate::enums::enum_members("Material") {
        let wanted = match service.props.get(format!("{name}Name").as_str()) {
            Some(Value::Str(s)) if !s.is_empty() => s.clone(),
            _ => name.clone(),
        };
        let base = value as i64;
        let found = variants.iter().find(|v| v.name() == wanted && token(&v.props, &["BaseMaterial"], 256.0) as i64 == base);
        let Some(variant) = found else { continue };
        let color_map = content(&variant.props, &["ColorMap", "ColorMapContent"]);
        if color_map.is_empty() {
            continue;
        }
        let studs = match variant.props.get("StudsPerTile") {
            Some(Value::Num(s)) if *s > 0.0 => *s,
            _ => 10.0,
        };
        overrides.insert(base, (wanted, (color_map, studs)));
    }
    overrides
}

/// Tell `terrain` which of its materials the map draws with custom ones
/// (see [`material_overrides`]). Returns how many.
fn terrain_variants(overrides: &std::collections::HashMap<i64, (String, (String, f64))>, terrain: &mut crate::terrain::Terrain) -> usize {
    let mut replaced = 0;
    for (material, name) in crate::terrain::MATERIALS.iter().enumerate().skip(2) {
        let Some(base) = crate::enums::enum_value("Material", name) else { continue };
        if let Some((_, (color_map, studs))) = overrides.get(&(base as i64)) {
            terrain.use_variant(material as u8, color_map, *studs);
            replaced += 1;
        }
    }
    replaced
}

// --- SurfaceGuis ------------------------------------------------------------

type Props = crate::model::Props;

/// What a GUI class is rebuilt as in-game (buttons become labels: without
/// their scripts they would do nothing when clicked).
fn gui_class(class: &str) -> Option<&'static str> {
    match class {
        "Frame" => Some("Frame"),
        "CanvasGroup" => Some("CanvasGroup"),
        "TextLabel" | "TextButton" => Some("TextLabel"),
        "ImageLabel" | "ImageButton" => Some("ImageLabel"),
        _ => None,
    }
}

/// A float property, else `default`.
fn numf(p: &Props, key: &str, default: f64) -> J {
    match p.get(key) {
        Some(Value::Num(n)) if n.is_finite() => f(*n),
        _ => f(default),
    }
}

/// A numeric tuple property, else `default`.
fn tuple(p: &Props, key: &str, default: &[f64]) -> Result<J> {
    Ok(vecf(&vector(p, &[key], Some(default), default.len())?))
}

/// An enum property's name, else `default`. GUI enums are cosmetic, so an
/// unknown value falls back instead of failing the whole map.
fn enum_or(p: &Props, key: &str, group: &str, default: &str) -> J {
    match p.get(key) {
        Some(Value::Num(n)) => json!(crate::enums::enum_name(group, *n).unwrap_or_else(|_| default.into())),
        _ => json!(default),
    }
}

/// `[family, weight, style]` for `Font.new`.
fn font(p: &Props) -> J {
    match p.get("FontFace") {
        Some(Value::Font { family, weight, style }) if !family.is_empty() => json!([
            family,
            crate::enums::enum_name("FontWeight", *weight as f64).unwrap_or_else(|_| "Regular".into()),
            crate::enums::enum_name("FontStyle", *style as f64).unwrap_or_else(|_| "Normal".into()),
        ]),
        _ => json!(["rbxasset://fonts/families/SourceSansPro.json", "Regular", "Normal"]),
    }
}

/// One SurfaceGui sub-array: `[Name, Face, SizingMode, CanvasSize[2],
/// PixelsPerStud, LightInfluence, Brightness, AlwaysOnTop, ZOffset,
/// ClipsDescendants, Elements]`.
fn surface_gui_row(doc: &Document, gui: &crate::model::Node) -> Result<J> {
    let p = &gui.props;
    Ok(json!([
        gui.name(),
        enum_or(p, "Face", "NormalId", "Front"),
        enum_or(p, "SizingMode", "SurfaceGuiSizingMode", "FixedSize"),
        tuple(p, "CanvasSize", &[800.0, 600.0])?,
        numf(p, "PixelsPerStud", 50.0),
        numf(p, "LightInfluence", 1.0),
        numf(p, "Brightness", 1.0),
        get_bool(p, "AlwaysOnTop", false),
        numf(p, "ZOffset", 0.0),
        get_bool(p, "ClipsDescendants", true),
        gui_elements(doc, gui)?,
    ]))
}

/// The visible GUI elements directly under `parent`, in file order.
fn gui_elements(doc: &Document, parent: &crate::model::Node) -> Result<J> {
    let mut out = Vec::new();
    for child in parent.children.iter().filter_map(|r| doc.nodes.get(r)) {
        let Some(class) = gui_class(&child.class) else { continue };
        if get_bool(&child.props, "Visible", true) {
            out.push(gui_element_row(doc, child, class)?);
        }
    }
    Ok(J::Array(out))
}

/// One element: `[ClassName, Name, Size(UDim2), Position(UDim2),
/// AnchorPoint[2], Rotation, BackgroundColor3[3], BackgroundTransparency,
/// BorderColor3[3], BorderSizePixel, ZIndex, ClipsDescendants,
/// CornerRadius(UDim)|false, Detail, Children]`. UDim2s are `[x.scale,
/// x.offset, y.scale, y.offset]`. Detail is per class:
/// * TextLabel: `[Text, TextColor3[3], TextSize, TextScaled, TextWrapped,
///   TextXAlignment, TextYAlignment, Font[family, weight, style],
///   TextTransparency, TextStrokeColor3[3], TextStrokeTransparency, RichText,
///   LineHeight]`
/// * ImageLabel: `[Image, ImageColor3[3], ImageTransparency, ScaleType,
///   ImageRectOffset[2], ImageRectSize[2]]`
/// * CanvasGroup: `[GroupTransparency]`
/// * Frame: `false`
fn gui_element_row(doc: &Document, el: &crate::model::Node, class: &str) -> Result<J> {
    let p = &el.props;
    let corner = match el
        .children
        .iter()
        .filter_map(|r| doc.nodes.get(r))
        .find(|c| c.class == "UICorner")
    {
        Some(c) => tuple(&c.props, "CornerRadius", &[0.0, 8.0])?,
        None => J::Bool(false),
    };
    let detail = match class {
        "TextLabel" => {
            json!([
                content(p, &["Text"]),
                tuple(p, "TextColor3", &[0.0, 0.0, 0.0])?,
                numf(p, "TextSize", 14.0),
                get_bool(p, "TextScaled", false),
                get_bool(p, "TextWrapped", false),
                enum_or(p, "TextXAlignment", "TextXAlignment", "Center"),
                enum_or(p, "TextYAlignment", "TextYAlignment", "Center"),
                font(p),
                numf(p, "TextTransparency", 0.0),
                tuple(p, "TextStrokeColor3", &[0.0, 0.0, 0.0])?,
                numf(p, "TextStrokeTransparency", 1.0),
                get_bool(p, "RichText", false),
                numf(p, "LineHeight", 1.0),
            ])
        }
        "ImageLabel" => json!([
            content(p, &["Image", "ImageContent"]),
            tuple(p, "ImageColor3", &[1.0, 1.0, 1.0])?,
            numf(p, "ImageTransparency", 0.0),
            enum_or(p, "ScaleType", "ScaleType", "Stretch"),
            tuple(p, "ImageRectOffset", &[0.0, 0.0])?,
            tuple(p, "ImageRectSize", &[0.0, 0.0])?,
        ]),
        "CanvasGroup" => json!([numf(p, "GroupTransparency", 0.0)]),
        _ => J::Bool(false),
    };
    Ok(json!([
        class,
        el.name(),
        tuple(p, "Size", &[0.0, 100.0, 0.0, 100.0])?,
        tuple(p, "Position", &[0.0, 0.0, 0.0, 0.0])?,
        tuple(p, "AnchorPoint", &[0.0, 0.0])?,
        numf(p, "Rotation", 0.0),
        tuple(p, "BackgroundColor3", &[1.0, 1.0, 1.0])?,
        numf(p, "BackgroundTransparency", 0.0),
        tuple(p, "BorderColor3", &[0.105882, 0.164706, 0.207843])?,
        numf(p, "BorderSizePixel", 1.0),
        numf(p, "ZIndex", 1.0),
        get_bool(p, "ClipsDescendants", false),
        corner,
        detail,
        gui_elements(doc, el)?,
    ]))
}

/// Identity CFrame (position, then rotation) for an Attachment without one.
const IDENTITY: [f64; 12] = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];

/// One light sub-array: `[ClassName, Name, Color[3], Brightness, Range,
/// Shadows, Enabled, Angle, Face, AttachmentCFrame(12)|false]`. Angle and Face
/// only apply to SpotLight/SurfaceLight. Defaults are Roblox's own.
fn light_row(light: &crate::model::Node, attachment: Option<&[f64]>) -> Result<J> {
    let lp = &light.props;
    let range_default = if light.class == "PointLight" { 8 } else { 16 };
    let color = if has_any(lp, &["Color"]) {
        vecf(&vector(lp, &["Color"], None, 3)?)
    } else {
        veci(&[1, 1, 1])
    };
    Ok(J::Array(vec![
        json!(light.class),
        json!(light.name()),
        color,
        num_field(lp, "Brightness", 1),
        num_field(lp, "Range", range_default),
        json!(get_bool(lp, "Shadows", false)),
        json!(get_bool(lp, "Enabled", true)),
        num_field(lp, "Angle", 90),
        json!(crate::enums::enum_name("NormalId", token(lp, &["Face"], 5.0))?),
        attachment.map(vecf).unwrap_or(J::Bool(false)),
    ]))
}

/// Assemble the manifest JSON object the loader expects from a `GET
/// /v1/manifest`.
pub fn manifest_json(map: &MapData) -> J {
    let mut obj = Map::new();
    obj.insert("schema".into(), json!(1));
    obj.insert("id".into(), json!(map.id));
    obj.insert("name".into(), json!(map.root_path));
    obj.insert("total".into(), json!(map.items.len()));
    obj.insert(
        "origin".into(),
        vecf(&[map.origin[0], map.origin[1], map.origin[2]]),
    );
    J::Object(obj)
}

fn sha256_hex12(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut s = String::with_capacity(12);
    for b in digest.iter().take(6) {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn num_field_defaults_nonfinite_and_keeps_finite() {
        let mut props = Props::new();
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            props.insert("Transparency", Value::Num(bad));
            assert_eq!(num_field(&props, "Transparency", 0), json!(0));
        }
        props.insert("Transparency", Value::Num(0.25));
        assert_eq!(num_field(&props, "Transparency", 0), json!(0.25));
        // A present value of the wrong type still falls back, as before.
        props.insert("Transparency", Value::Bool(true));
        assert_eq!(num_field(&props, "Transparency", 7), json!(7));
    }

    const LIT_PART: &str = r#"<roblox version="4">
<Item class="Part" referent="RBX1"><Properties>
  <string name="Name">Lamp</string>
  <CoordinateFrame name="CFrame"><X>10</X><Y>5</Y><Z>0</Z></CoordinateFrame>
  <Vector3 name="size"><X>2</X><Y>2</Y><Z>2</Z></Vector3>
</Properties>
  <Item class="PointLight" referent="RBX2"><Properties>
    <float name="Brightness">3</float>
    <Color3 name="Color"><R>1</R><G>0</G><B>0</B></Color3>
  </Properties></Item>
  <Item class="Attachment" referent="RBX3"><Properties>
    <CoordinateFrame name="CFrame"><X>0</X><Y>1</Y><Z>0</Z></CoordinateFrame>
  </Properties>
    <Item class="SpotLight" referent="RBX4"><Properties>
      <float name="Angle">45</float>
      <token name="Face">3</token>
      <bool name="Shadows">true</bool>
    </Properties></Item>
  </Item>
</Item>
<Item class="Part" referent="RBX5"><Properties>
  <CoordinateFrame name="CFrame"><X>0</X><Y>0</Y><Z>0</Z></CoordinateFrame>
  <Vector3 name="size"><X>1</X><Y>1</Y><Z>1</Z></Vector3>
</Properties></Item>
</roblox>"#;

    #[test]
    fn the_maps_own_lighting_is_read() {
        let lit = LIT_PART.replace(
            "<Item class=\"Part\" referent=\"RBX5\">",
            r#"<Item class="Lighting" referent="RBX9"><Properties>
  <Color3 name="Ambient"><R>0</R><G>0</G><B>0</B></Color3>
  <Color3 name="OutdoorAmbient"><R>0.2</R><G>0.2</G><B>0.2</B></Color3>
  <float name="ExposureCompensation">0.5</float>
</Properties></Item>
<Item class="Part" referent="RBX5">"#,
        );
        let map = crate::load(lit.as_bytes(), Some("Lamp"), UnionMode::Skip, MeshCollision::Box).unwrap();
        let lighting = map.lighting.unwrap();
        assert_eq!((lighting.ambient, lighting.exposure), ([0.0; 3], 0.5));
        assert!((lighting.outdoor_ambient[1] - 0.2).abs() < 1e-6);
        // None saved: none known.
        assert_eq!(crate::load(LIT_PART.as_bytes(), Some("Lamp"), UnionMode::Skip, MeshCollision::Box).unwrap().lighting, None);
    }

    #[test]
    fn lights_on_parts_and_attachments() {
        let bytes = LIT_PART.as_bytes();
        let map = crate::load(bytes, Some("Lamp"), UnionMode::Skip, MeshCollision::Box).unwrap();
        assert_eq!(map.lights, 2);
        let row = map.items[0].as_array().unwrap();
        assert_eq!(row.len(), 17);
        assert_eq!(
            row[14],
            json!([
                ["PointLight", "PointLight", [1.0, 0.0, 0.0], 3.0, 8, false, true, 90, "Front", false],
                ["SpotLight", "SpotLight", [1, 1, 1], 1, 16, true, true, 45.0, "Left",
                 [0.0, 1.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]]
            ])
        );
    }

    #[test]
    fn unlit_ungrouped_rows_are_empty() {
        let bytes = LIT_PART.replace("Lamp", "Unlit");
        let map = crate::load(bytes.as_bytes(), Some("Part"), UnionMode::Skip, MeshCollision::Box).unwrap();
        assert_eq!(map.lights, 0);
        let row = map.items[0].as_array().unwrap();
        assert_eq!(row.len(), 17);
        assert_eq!((&row[14], &row[15]), (&json!([]), &json!(0)));
        assert!(map.groups.is_empty());
    }

    /// A tiny XML part (1-stud cube at the origin) named `name`.
    fn part(name: &str, inner: &str) -> String {
        format!(
            r#"<Item class="Part" referent="{name}"><Properties>
  <string name="Name">{name}</string>
  <CoordinateFrame name="CFrame"><X>0</X><Y>0</Y><Z>0</Z></CoordinateFrame>
  <Vector3 name="size"><X>1</X><Y>1</Y><Z>1</Z></Vector3>
</Properties>{inner}</Item>"#
        )
    }

    fn container(class: &str, name: &str, inner: &str) -> String {
        format!(
            r#"<Item class="{class}" referent="{name}"><Properties><string name="Name">{name}</string></Properties>{inner}</Item>"#
        )
    }

    #[test]
    fn groups_follow_models_and_folders() {
        // Map(Folder) > [Loose, House(Model) > [Wall, Stuff(Folder) > Chair,
        // Tool > Hammer, Empty(Model), Wall > Knob], Unused(Model)]
        let tree = container(
            "Folder",
            "Map",
            &[
                part("Loose", ""),
                container(
                    "Model",
                    "House",
                    &[
                        part("Wall", &part("Knob", "")),
                        container("Folder", "Stuff", &part("Chair", "")),
                        container("Tool", "Tool", &part("Hammer", "")),
                        container("Model", "Empty", ""),
                    ]
                    .concat(),
                ),
                container("Model", "Unused", ""),
            ]
            .concat(),
        );
        let xml = format!(r#"<roblox version="4">{tree}</roblox>"#);
        let map = crate::load(xml.as_bytes(), Some("Map"), UnionMode::Skip, MeshCollision::Box).unwrap();

        // Only groups holding parts exist; parents come before children.
        assert_eq!(
            map.groups,
            vec![
                json!(["Map", "Folder", 0]),
                json!(["House", "Model", 1]),
                json!(["Stuff", "Folder", 2]),
            ]
        );
        let placed: Vec<(String, u64)> = map
            .items
            .iter()
            .map(|r| (r[0].as_str().unwrap().to_string(), r[15].as_u64().unwrap()))
            .collect();
        let expect = [
            ("Loose", 1),
            ("Wall", 2),
            ("Knob", 2),   // parts inside parts go to the part's group
            ("Chair", 3),
            ("Hammer", 2), // non-group containers are looked through
        ];
        let expect: Vec<(String, u64)> = expect.iter().map(|(n, g)| (n.to_string(), *g)).collect();
        assert_eq!(placed, expect);
    }

    #[test]
    fn workspace_root_is_not_a_group() {
        let tree = container("Workspace", "Workspace", &[
            part("Floor", ""),
            container("Model", "Tree", &part("Trunk", "")),
        ].concat());
        let xml = format!(r#"<roblox version="4">{tree}</roblox>"#);
        let map = crate::load(xml.as_bytes(), None, UnionMode::Skip, MeshCollision::Box).unwrap();
        assert_eq!(map.groups, vec![json!(["Tree", "Model", 0])]);
        assert_eq!(map.items[0][15], json!(0));
        assert_eq!(map.items[1][15], json!(1));
    }

    #[test]
    fn custom_materials_become_tiled_textures() {
        let variant = |parent: &str, map: &str| {
            format!(
                r#"<Item class="{parent}" referent="{parent}{map}"><Properties><string name="Name">{parent}</string></Properties>
<Item class="MaterialVariant" referent="V{parent}{map}"><Properties>
  <string name="Name">Floor</string>
  <token name="BaseMaterial">1088</token>
  <Content name="ColorMap"><url>rbxassetid://{map}</url></Content>
  <float name="StudsPerTile">8</float>
</Properties></Item></Item>"#
            )
        };
        let floor = r#"<Item class="Part" referent="P"><Properties>
  <string name="Name">Floor</string>
  <CoordinateFrame name="CFrame"><X>0</X><Y>0</Y><Z>0</Z></CoordinateFrame>
  <Vector3 name="size"><X>8</X><Y>1</Y><Z>8</Z></Vector3>
  <token name="Material">1088</token>
  <string name="MaterialVariantSerialized">Floor</string>
</Properties></Item>
<Item class="MeshPart" referent="M"><Properties>
  <string name="Name">Pipe</string>
  <CoordinateFrame name="CFrame"><X>0</X><Y>5</Y><Z>0</Z></CoordinateFrame>
  <Vector3 name="size"><X>2</X><Y>2</Y><Z>2</Z></Vector3>
  <Vector3 name="InitialSize"><X>1</X><Y>1</Y><Z>1</Z></Vector3>
  <Content name="MeshId"><url>rbxassetid://5</url></Content>
  <token name="Material">1088</token>
  <string name="MaterialVariantSerialized">Floor</string>
</Properties></Item>
<Item class="Part" referent="U"><Properties>
  <string name="Name">Unknown</string>
  <CoordinateFrame name="CFrame"><X>20</X><Y>0</Y><Z>0</Z></CoordinateFrame>
  <Vector3 name="size"><X>8</X><Y>1</Y><Z>8</Z></Vector3>
  <token name="Material">1088</token>
  <string name="MaterialVariantSerialized">Not In The File</string>
</Properties></Item>"#;
        // A stray copy elsewhere loses to the one in MaterialService.
        let xml = format!(
            r#"<roblox version="4">{}{}{}</roblox>"#,
            variant("Folder", "111"),
            variant("MaterialService", "222"),
            container("Workspace", "Workspace", floor)
        );
        let map = crate::load(xml.as_bytes(), None, UnionMode::Skip, MeshCollision::Box).unwrap();
        let part = &map.items[0];
        assert_eq!(part[5], "SmoothPlastic");
        let decals = part[12].as_array().unwrap();
        assert_eq!(decals.len(), 6);
        assert_eq!((&decals[0][0], &decals[0][2], &decals[0][6]), (&json!("Texture"), &json!("rbxassetid://222"), &json!(8.0)));
        // The mesh keeps its material and wears the colour map instead.
        let mesh = &map.items[1];
        assert_eq!((&mesh[5], &mesh[11][3], mesh[12].as_array().unwrap().len()), (&json!("Metal"), &json!("rbxassetid://222"), 0));
        assert_eq!(map.issue_counts.get("material_variant_textured"), Some(&2));
        // A custom material the file doesn't have: plain colour, not Metal.
        let unknown = &map.items[2];
        assert_eq!((&unknown[5], unknown[12].as_array().unwrap().len()), (&json!("SmoothPlastic"), 0));
        assert_eq!(map.issue_counts.get("material_variant"), Some(&1));
    }

    #[test]
    fn material_service_replaces_whole_materials() {
        // MaterialService draws Concrete (816) with "Rough" (named by its
        // ConcreteName) and Brick (848) with a variant named "Brick" (the
        // default name); "Rough" made from another material doesn't count.
        let variant = |name: &str, base: u32, map: u32| {
            format!(
                r#"<Item class="MaterialVariant" referent="V{map}"><Properties>
  <string name="Name">{name}</string>
  <token name="BaseMaterial">{base}</token>
  <Content name="ColorMap"><url>rbxassetid://{map}</url></Content>
  <float name="StudsPerTile">6</float>
</Properties></Item>"#
            )
        };
        let service = format!(
            r#"<Item class="MaterialService" referent="S"><Properties>
  <string name="Name">MaterialService</string>
  <string name="ConcreteName">Rough</string>
</Properties>{}{}{}</Item>"#,
            variant("Rough", 816, 1),
            variant("Brick", 848, 2),
            variant("Rough", 1088, 3)
        );
        let part = |name: &str, x: u32, material: u32| {
            format!(
                r#"<Item class="Part" referent="{name}"><Properties>
  <string name="Name">{name}</string>
  <CoordinateFrame name="CFrame"><X>{x}</X><Y>0</Y><Z>0</Z></CoordinateFrame>
  <Vector3 name="size"><X>4</X><Y>4</Y><Z>4</Z></Vector3>
  <token name="Material">{material}</token>
</Properties></Item>"#
            )
        };
        let parts = [part("Wall", 0, 816), part("Chimney", 10, 848), part("Pipe", 20, 1088)].concat();
        let xml = format!(r#"<roblox version="4">{service}{}</roblox>"#, container("Workspace", "Workspace", &parts));
        let map = crate::load(xml.as_bytes(), None, UnionMode::Skip, MeshCollision::Box).unwrap();
        let texture = |row: &J| (row[5].clone(), row[12].as_array().unwrap().first().map(|d| d[2].clone()));
        assert_eq!(texture(&map.items[0]), (json!("SmoothPlastic"), Some(json!("rbxassetid://1"))));
        assert_eq!(texture(&map.items[1]), (json!("SmoothPlastic"), Some(json!("rbxassetid://2"))));
        assert_eq!(map.items[0][12][0][6], json!(6.0));
        // Metal isn't replaced: MetalName is unset and no variant is named "Metal".
        assert_eq!(texture(&map.items[2]), (json!("Metal"), None));
        assert_eq!(map.issue_counts.get("material_service_textured"), Some(&2));
    }

    #[test]
    fn flat_meshes_scale_and_unsized_meshes_are_skipped() {
        let mesh = |name: &str, initial: &str| {
            format!(
                r#"<Item class="MeshPart" referent="{name}"><Properties>
  <string name="Name">{name}</string>
  <CoordinateFrame name="CFrame"><X>0</X><Y>0</Y><Z>0</Z></CoordinateFrame>
  <Vector3 name="size"><X>4</X><Y>2</Y><Z>0.002</Z></Vector3>
  <Content name="MeshId"><url>rbxassetid://5</url></Content>
  {initial}
</Properties></Item>"#
            )
        };
        let tree = container(
            "Folder",
            "Map",
            &[
                // A sheet: no thickness of its own.
                mesh("Sheet", r#"<Vector3 name="InitialSize"><X>2</X><Y>1</Y><Z>0</Z></Vector3>"#),
                mesh("Unknown", ""),
                part("Floor", ""),
            ]
            .concat(),
        );
        let xml = format!(r#"<roblox version="4">{tree}</roblox>"#);
        let map = crate::load(xml.as_bytes(), None, UnionMode::Skip, MeshCollision::Box).unwrap();
        let names: Vec<&str> = map.items.iter().map(|r| r[0].as_str().unwrap()).collect();
        assert_eq!(names, ["Sheet", "Floor"]);
        assert_eq!(map.items[0][11][4], json!([2.0, 2.0, 1.0]));
        assert_eq!(map.issue_counts.get("mesh_size_unknown"), Some(&1));
    }

    /// `PhysicalConfigData` (version 6) holding `hulls` (each a box, low and
    /// high corners), base64 for an XML file.
    fn physics_blob(hulls: &[([f32; 3], [f32; 3])]) -> String {
        let mut data = b"CSGPHS".to_vec();
        data.extend(6u32.to_le_bytes());
        data.extend([0u8; 40]);
        for (lo, hi) in hulls {
            data.extend(16u32.to_le_bytes());
            data.extend([0u8; 16]);
            data.extend(16u32.to_le_bytes());
            for f in [0.0f32, 0.0, 0.0, 1.0] {
                data.extend(f.to_le_bytes());
            }
            data.extend(24u32.to_le_bytes());
            data.extend(4u32.to_le_bytes());
            for y in [lo[1], hi[1]] {
                for (x, z) in [(lo[0], lo[2]), (hi[0], lo[2]), (hi[0], hi[2]), (lo[0], hi[2])] {
                    for c in [x, y, z] {
                        data.extend(c.to_le_bytes());
                    }
                }
            }
            data.extend(0u32.to_le_bytes());
        }
        let table = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in data.chunks(3) {
            let n = chunk.iter().enumerate().fold(0u32, |n, (i, b)| n | (u32::from(*b) << (16 - 8 * i)));
            for i in 0..4 {
                out.push(if i <= chunk.len() { table[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
            }
        }
        out
    }

    #[test]
    fn gain_gate_is_decided_before_boxes_are_coalesced() {
        let mesh = || {
            r#"<Item class="MeshPart" referent="Mesh"><Properties>
  <string name="Name">Mesh</string>
  <CoordinateFrame name="CFrame"><X>0</X><Y>0</Y><Z>0</Z></CoordinateFrame>
  <Vector3 name="size"><X>10</X><Y>10</Y><Z>10</Z></Vector3>
  <Vector3 name="InitialSize"><X>10</X><Y>10</Y><Z>10</Z></Vector3>
  <Content name="MeshId"><url>rbxassetid://5</url></Content>
  <SharedString name="PhysicalConfigData">shape</SharedString>
</Properties></Item>"#
        };
        let load = |hulls: &[([f32; 3], [f32; 3])]| {
            let blob = physics_blob(hulls);
            let xml = format!(
                r#"<roblox version="4"><SharedStrings><SharedString md5="shape">{blob}</SharedString></SharedStrings>{}</roblox>"#,
                container("Workspace", "Workspace", mesh())
            );
            crate::load(xml.as_bytes(), None, UnionMode::Skip, MeshCollision::Shape).unwrap()
        };
        // Each slab is 300 studs cubed: together 600, exactly the no-gain
        // threshold. Their union is only 500, but coalescing must not turn a
        // formerly box-colliding part into a shape-colliding one.
        let boxed = load(&[([0.0, 0.0, 0.0], [3.0, 10.0, 10.0]), ([2.0, 0.0, 0.0], [5.0, 10.0, 10.0])]);
        assert_eq!(boxed.items.len(), 1);
        assert_eq!(boxed.items[0][8], json!(true));
        assert!(!boxed.issue_counts.contains_key("shape_collider_boxes"));

        // Below the threshold, the same exact join becomes one collider.
        let shaped = load(&[([0.0, 0.0, 0.0], [2.0, 10.0, 10.0]), ([1.5, 0.0, 0.0], [3.5, 10.0, 10.0])]);
        assert_eq!(shaped.items.len(), 2, "{:?}", shaped.issue_counts);
        assert_eq!(shaped.items[0][8], json!(false));
        assert_eq!(shaped.items[1][0], json!("Collider"));
        assert_eq!(shaped.items[1][3], json!([3.5, 10.0, 10.0]));
        assert_eq!(shaped.issue_counts.get("shape_collider_boxes"), Some(&1));
    }

    #[test]
    fn hollow_meshes_and_unions_collide_as_their_shape() {
        // An arch: two walls, 1 stud thick at x = -5 and 5 of a 10-stud mesh,
        // made twice as big and turned a quarter about Y.
        let walls = physics_blob(&[([-5.0, -5.0, -5.0], [-4.0, 5.0, 5.0]), ([4.0, -5.0, -5.0], [5.0, 5.0, 5.0])]);
        let turned = "<X>100</X><Y>0</Y><Z>0</Z><R00>0</R00><R01>0</R01><R02>1</R02><R10>0</R10><R11>1</R11><R12>0</R12><R20>-1</R20><R21>0</R21><R22>0</R22>";
        let item = |class: &str, name: &str, extra: &str| {
            format!(
                r#"<Item class="{class}" referent="{name}"><Properties>
  <string name="Name">{name}</string>
  <CoordinateFrame name="CFrame">{turned}</CoordinateFrame>
  <Vector3 name="size"><X>20</X><Y>20</Y><Z>20</Z></Vector3>
  <Vector3 name="InitialSize"><X>10</X><Y>10</Y><Z>10</Z></Vector3>
  <SharedString name="PhysicalConfigData">walls</SharedString>
  {extra}
</Properties></Item>"#
            )
        };
        let arch = item("MeshPart", "Arch", r#"<Content name="MeshId"><url>rbxassetid://5</url></Content>"#);
        let loose = item("UnionOperation", "Loose", "");
        let linked = item("UnionOperation", "Linked", r#"<Content name="AssetId"><url>rbxassetid://7</url></Content>"#);
        let xml = format!(
            r#"<roblox version="4"><SharedStrings><SharedString md5="walls">{walls}</SharedString></SharedStrings>{}</roblox>"#,
            container("Workspace", "Workspace", &[arch, loose, linked].concat())
        );
        let map = crate::load(xml.as_bytes(), None, UnionMode::Box, MeshCollision::Shape).unwrap();
        let names: Vec<&str> = map.items.iter().map(|r| r[0].as_str().unwrap()).collect();
        assert_eq!(names, ["Arch", "Collider", "Collider", "Loose", "Collider", "Collider", "Linked"]);
        // The arch itself doesn't collide; its walls do, where they are: the
        // one at -9 along its X is at +9 along the world's Z.
        assert_eq!(map.items[0][8], json!(false));
        let nums = |v: &J| -> Vec<f64> { v.as_array().unwrap().iter().map(|x| x.as_f64().unwrap()).collect() };
        let walls: Vec<(Vec<f64>, Vec<f64>)> =
            map.items[1..3].iter().map(|r| (nums(&r[2])[..3].to_vec(), nums(&r[3]))).collect();
        for (at, size) in &walls {
            assert!((at[0] - 100.0).abs() < 1e-4 && at[1].abs() < 1e-4 && (at[2].abs() - 9.0).abs() < 1e-4, "{at:?}");
            assert!((size[0] - 2.0).abs() < 1e-4 && (size[1] - 20.0).abs() < 1e-4 && (size[2] - 20.0).abs() < 1e-4, "{size:?}");
        }
        assert!(map.items[1..3].iter().all(|r| r[8] == json!(true) && r[6] == json!(1)));
        // A union with nothing to rebuild it from stays a box, not colliding.
        assert_eq!(map.items[3][8], json!(false));
        // One that may be rebuilt keeps its box colliding until it's known
        // it stays one.
        assert_eq!(map.items[6][8], json!(true));
        assert_eq!(map.unions[0].stand_ins.len(), 2);
        let (kept, given) = crate::unions::keep_boxes(map.items.clone(), &map.unions);
        assert_eq!((kept.len(), given), (9, 1));
        assert_eq!(kept[6][8], json!(false));
        assert_eq!(map.issue_counts.get("mesh_shape_colliders"), Some(&1));
        assert_eq!(map.issue_counts.get("union_shape_colliders"), Some(&1));
        // As boxes, as before.
        let map = crate::load(xml.as_bytes(), None, UnionMode::Box, MeshCollision::Box).unwrap();
        assert_eq!(map.items.len(), 3);
        assert!(map.items.iter().all(|r| r[8] == json!(true)) && map.unions[0].stand_ins.is_empty());
    }

    #[test]
    fn root_is_the_workspace_or_f3x_folder_that_holds_parts() {
        let load = |children: &[String]| {
            let tree = container("Workspace", "Workspace", &children.concat());
            let xml = format!(r#"<roblox version="4">{tree}</roblox>"#);
            crate::load(xml.as_bytes(), None, UnionMode::Skip, MeshCollision::Box).unwrap().root_path
        };
        // A place saved from an SCP:RP server: the game's own Map is empty.
        let laser = part("Laser", "");
        let map = container("Folder", "Map", "");
        let built = container("Folder", "F3XBuilt", &part("Wall", ""));
        assert_eq!(load(&[laser.clone(), map, built.clone()]), "Workspace/F3XBuilt");
        // A map beside its Map folder is part of it too.
        let map = container("Folder", "Map", &part("Floor", ""));
        assert_eq!(load(&[laser.clone(), map.clone()]), "Workspace");
        assert_eq!(load(&[laser, map, built]), "Workspace");
    }

    #[test]
    fn unions_become_boxes_and_negates_are_dropped() {
        let solid = |class: &str, name: &str| {
            format!(
                r#"<Item class="{class}" referent="{name}"><Properties>
  <string name="Name">{name}</string>
  <CoordinateFrame name="CFrame"><X>4</X><Y>2</Y><Z>0</Z></CoordinateFrame>
  <Vector3 name="size"><X>8</X><Y>4</Y><Z>1</Z></Vector3>
  <token name="Material">1088</token>
</Properties></Item>"#
            )
        };
        let tree = container(
            "Folder",
            "Map",
            &[solid("UnionOperation", "Wall"), solid("NegateOperation", "Hole"), part("Floor", "")].concat(),
        );
        let xml = format!(r#"<roblox version="4">{tree}</roblox>"#);

        let map = crate::load(xml.as_bytes(), Some("Map"), Default::default(), MeshCollision::Box).unwrap();
        let names: Vec<&str> = map.items.iter().map(|r| r[0].as_str().unwrap()).collect();
        assert_eq!(names, ["Wall", "Floor"]);
        let wall = map.items[0].as_array().unwrap();
        assert_eq!((&wall[1], &wall[3], &wall[10], &wall[11]), (&json!("Part"), &json!([8.0, 4.0, 1.0]), &json!("Block"), &json!(false)));
        assert_eq!(map.issue_counts.get("union_box"), Some(&1));
        assert_eq!(map.issue_counts.get("negate_skipped"), Some(&1));
        assert_eq!(map.skipped_parts, 1);

        let map = crate::load(xml.as_bytes(), Some("Map"), UnionMode::Skip, MeshCollision::Box).unwrap();
        assert_eq!(map.items.len(), 1);
        assert_eq!(map.skipped_parts, 2);
    }

    #[test]
    fn surface_guis_on_parts() {
        let gui = r#"<Item class="SurfaceGui" referent="G"><Properties>
  <string name="Name">Sign</string>
  <token name="Face">3</token>
  <Vector2 name="CanvasSize"><X>420</X><Y>110</Y></Vector2>
</Properties>
  <Item class="Frame" referent="F"><Properties>
    <UDim2 name="Size"><XS>1</XS><XO>0</XO><YS>1</YS><YO>-4</YO></UDim2>
    <Color3 name="BackgroundColor3"><R>0</R><G>0</G><B>0</B></Color3>
  </Properties>
    <Item class="UICorner" referent="C"><Properties>
      <UDim name="CornerRadius"><S>0.5</S><O>2</O></UDim>
    </Properties></Item>
    <Item class="TextButton" referent="T"><Properties>
      <string name="Text">PRISON AREA</string>
      <Font name="FontFace"><Family><url>rbxasset://fonts/families/Arial.json</url></Family><Weight>700</Weight><Style>Italic</Style></Font>
      <token name="TextXAlignment">0</token>
    </Properties></Item>
    <Item class="ImageLabel" referent="I"><Properties>
      <bool name="Visible">false</bool>
    </Properties></Item>
  </Item>
</Item>
<Item class="SurfaceGui" referent="Off"><Properties><bool name="Enabled">false</bool></Properties></Item>"#;
        let xml = format!(r#"<roblox version="4">{}</roblox>"#, part("Board", gui));
        let map = crate::load(xml.as_bytes(), None, UnionMode::Skip, MeshCollision::Box).unwrap();
        assert_eq!(map.surface_guis, 1);

        let guis = &map.items[0][16];
        let g = &guis[0];
        assert_eq!((&g[0], &g[1], &g[2], &g[3]), (&json!("Sign"), &json!("Left"), &json!("FixedSize"), &json!([420.0, 110.0])));
        let frame = &g[10][0];
        assert_eq!((&frame[0], &frame[2], &frame[6]), (&json!("Frame"), &json!([1.0, 0.0, 1.0, -4.0]), &json!([0.0, 0.0, 0.0])));
        assert_eq!(frame[12], json!([0.5, 2.0]));
        // The hidden ImageLabel is dropped; the button comes back as a label.
        let kids = frame[14].as_array().unwrap();
        assert_eq!(kids.len(), 1);
        let text = &kids[0];
        assert_eq!(text[0], json!("TextLabel"));
        assert_eq!(text[13][0], json!("PRISON AREA"));
        assert_eq!(text[13][5], json!("Left"));
        assert_eq!(text[13][7], json!(["rbxasset://fonts/families/Arial.json", "Bold", "Italic"]));
    }

    #[test]
    fn embedded_unions_keep_nested_asset_ids_for_later_resolution() {
        let cf = r#"<CoordinateFrame name="CFrame"><X>0</X><Y>0</Y><Z>0</Z><R00>1</R00><R01>0</R01><R02>0</R02><R10>0</R10><R11>1</R11><R12>0</R12><R20>0</R20><R21>0</R21><R22>1</R22></CoordinateFrame>"#;
        let inner = format!(
            r#"<roblox version="4"><Item class="UnionOperation" referent="Inner"><Properties>
  {cf}
  <Vector3 name="Size"><X>4</X><Y>2</Y><Z>4</Z></Vector3>
  <Vector3 name="InitialSize"><X>4</X><Y>2</Y><Z>4</Z></Vector3>
  <Content name="AssetId"><url>rbxassetid://42</url></Content>
</Properties></Item></roblox>"#
        );
        let escaped = inner.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
        let union = format!(
            r#"<Item class="UnionOperation" referent="Outer"><Properties>
  <string name="Name">Outer</string>
  {cf}
  <Vector3 name="Size"><X>10</X><Y>2</Y><Z>10</Z></Vector3>
  <Vector3 name="InitialSize"><X>10</X><Y>2</Y><Z>10</Z></Vector3>
  <string name="ChildData">{escaped}</string>
</Properties></Item>"#
        );
        let xml = format!(r#"<roblox version="4">{}</roblox>"#, container("Folder", "Map", &union));
        let map = crate::load(xml.as_bytes(), Some("Map"), Default::default(), MeshCollision::Box).unwrap();

        // Discovery: the embedded union is deferred with a local id, and the
        // asset id buried in its ChildData is still visible to the fetcher.
        assert_eq!(map.unions.len(), 1);
        let u = &map.unions[0];
        assert!(crate::unions::is_embedded_asset_id(&u.asset_id));
        assert_eq!(u.row, 0);
        let embedded = map.embedded_unions.get(&u.asset_id).unwrap();
        assert_eq!(embedded.nested_ids(), vec!["42".to_string()]);
        assert_eq!(map.issue_counts.get("union_box"), Some(&1));
        // Deferred unions are counted at the bot's rebuild, not here: no
        // nested counter may be added twice.
        assert!(map.issue_counts.keys().all(|k| !k.starts_with("union_nested_")), "{:?}", map.issue_counts);

        // Before the fetch, the nested union is a box: the id is discovered
        // but there is no shape to apply yet.
        let pending = map.embedded_unions.clone();
        let rows = crate::unions::expand_union(&map.items[u.row], u, &pending).unwrap();
        assert!(rows.iter().any(|r| r[10] == json!("Block")));

        // After the fetch, the same row resolves all the way to the nested
        // asset's part, with the union's transform and no extra box.
        let nested = crate::unions::UnionPart {
            class: "Part".into(),
            cframe: [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
            size: [4.0, 2.0, 4.0],
            color: None,
            material: "Plastic".into(),
            shape: "Cylinder".into(),
            mesh: json!(false),
            surfaces: std::array::from_fn(|_| "Smooth".to_string()),
            nested: None,
            complex: false,
        };
        let mut assets = pending;
        assets.insert("42".into(), crate::unions::UnionAsset { parts: vec![nested], ..Default::default() });
        let rows = crate::unions::expand_union(&map.items[u.row], u, &assets).unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0][10], json!("Cylinder"));
        assert_eq!(rows[0][3], json!([4.0, 2.0, 4.0]));
        let cf: Vec<f64> = rows[0][2].as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect();
        assert_eq!(cf, vec![0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]);
    }

    #[test]
    fn direct_load_still_expands_embedded_unions_without_nested_refs() {
        let cf = r#"<CoordinateFrame name="CFrame"><X>0</X><Y>0</Y><Z>0</Z><R00>1</R00><R01>0</R01><R02>0</R02><R10>0</R10><R11>1</R11><R12>0</R12><R20>0</R20><R21>0</R21><R22>1</R22></CoordinateFrame>"#;
        let plain_child = format!(
            r#"<roblox version="4"><Item class="Part" referent="P"><Properties>
  {cf}
  <Vector3 name="Size"><X>3</X><Y>1</Y><Z>3</Z></Vector3>
</Properties></Item></roblox>"#
        );
        let nested_child = format!(
            r#"<roblox version="4"><Item class="UnionOperation" referent="U"><Properties>
  {cf}
  <Vector3 name="Size"><X>2</X><Y>1</Y><Z>2</Z></Vector3>
  <Vector3 name="InitialSize"><X>2</X><Y>1</Y><Z>2</Z></Vector3>
  <Content name="AssetId"><url>rbxassetid://42</url></Content>
</Properties></Item></roblox>"#
        );
        let union = |name: &str, size: &str, child: &str| {
            let escaped = child.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
            format!(
                r#"<Item class="UnionOperation" referent="{name}"><Properties>
  <string name="Name">{name}</string>
  {cf}
  <Vector3 name="Size">{size}</Vector3>
  <Vector3 name="InitialSize">{size}</Vector3>
  <string name="ChildData">{escaped}</string>
</Properties></Item>"#
            )
        };
        let tree = container(
            "Folder",
            "Map",
            &format!(
                "{}{}",
                union("Plain", "<X>6</X><Y>2</Y><Z>6</Z>", &plain_child),
                union("Deferred", "<X>8</X><Y>2</Y><Z>8</Z>", &nested_child)
            ),
        );
        let xml = format!(r#"<roblox version="4">{tree}</roblox>"#);
        let map = crate::load(xml.as_bytes(), Some("Map"), Default::default(), MeshCollision::Box).unwrap();

        // The union with no nested refs is expanded during conversion: a
        // direct `load` caller sees its parts and never its box.
        assert!(map.items.iter().any(|r| r[0] == "Plain" && r[3] == json!([3.0, 1.0, 3.0])));
        assert!(!map.items.iter().any(|r| r[0] == "Plain" && r[3] == json!([6.0, 2.0, 6.0])));
        // The other one is deferred, and its row number is still the index
        // of the box row that was kept, after the expanded parts.
        assert_eq!(map.unions.len(), 1);
        let u = &map.unions[0];
        assert_eq!(map.items[u.row][0], json!("Deferred"));
        assert_eq!(map.items[u.row][3], json!([8.0, 2.0, 8.0]));
        assert_eq!(map.embedded_unions.len(), 1);
        assert_eq!(map.embedded_unions[&u.asset_id].nested_ids(), vec!["42".to_string()]);
        assert_eq!(map.issue_counts.get("union_rebuilt"), Some(&1));
        assert_eq!(map.issue_counts.get("union_box"), Some(&1));
    }

    #[test]
    fn eager_embedded_union_issues_reach_issue_counts() {
        let cf = r#"<CoordinateFrame name="CFrame"><X>0</X><Y>0</Y><Z>0</Z><R00>1</R00><R01>0</R01><R02>0</R02><R10>0</R10><R11>1</R11><R12>0</R12><R20>0</R20><R21>0</R21><R22>1</R22></CoordinateFrame>"#;
        let inner = format!(
            r#"<roblox version="4"><Item class="UnionOperation" referent="Bad"><Properties>
  {cf}
  <Vector3 name="Size"><X>4</X><Y>2</Y><Z>4</Z></Vector3>
  <Vector3 name="InitialSize"><X>0</X><Y>2</Y><Z>4</Z></Vector3>
</Properties></Item></roblox>"#
        );
        let escaped = inner.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
        let union = format!(
            r#"<Item class="UnionOperation" referent="Outer"><Properties>
  <string name="Name">Outer</string>
  {cf}
  <Vector3 name="Size"><X>10</X><Y>2</Y><Z>10</Z></Vector3>
  <Vector3 name="InitialSize"><X>10</X><Y>2</Y><Z>10</Z></Vector3>
  <string name="ChildData">{escaped}</string>
</Properties></Item>"#
        );
        let xml = format!(r#"<roblox version="4">{}</roblox>"#, container("Folder", "Map", &union));
        let map = crate::load(xml.as_bytes(), Some("Map"), Default::default(), MeshCollision::Box).unwrap();
        // No nested asset to fetch, so this was expanded eagerly in convert.
        assert!(map.unions.is_empty());
        assert_eq!(map.issue_counts.get("union_nested_invalid_size"), Some(&1), "{:?}", map.issue_counts);
        assert_eq!(map.issue_counts.get("union_nested_unresolved"), Some(&1), "{:?}", map.issue_counts);
    }

    /// Reference place: with no API key, exactly the 273 deferred embedded
    /// unions whose nested asset (452342536) can't be fetched are unresolved.
    /// The check runs when the local reference file is present.
    #[test]
    fn reference_map_has_exactly_273_unresolved_nested_unions_without_a_key() {
        let Some(path) = std::env::var_os("MAP")
            .or_else(|| std::env::var_os("SCPRP_REFERENCE_MAP"))
            .map(std::path::PathBuf::from)
        else {
            eprintln!("set MAP to a reference map file, skipping");
            return;
        };
        let Ok(bytes) = std::fs::read(&path) else {
            eprintln!("reference map not present at {}, skipping", path.display());
            return;
        };
        let map = crate::load(&bytes, None, Default::default(), Default::default()).unwrap();
        assert_eq!(map.unions.len(), 1115);
        let mut issues = crate::unions::UnionIssues::default();
        for u in &map.unions {
            if !crate::unions::is_embedded_asset_id(&u.asset_id) {
                continue;
            }
            if !map.embedded_unions.contains_key(&u.asset_id) {
                continue;
            }
            // Only the embedded assets are available: no key, no downloads.
            crate::unions::expand_union_with_issues(&map.items[u.row], u, &map.embedded_unions, &mut issues);
        }
        let counts = issues.counts();
        assert_eq!(counts.get("union_nested_unresolved"), Some(&273), "{counts:?}");
    }
}

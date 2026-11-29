//! Rebuilding CSG unions from the parts they were made of.
//!
//! A saved map only stores a union's `AssetId`. That asset (downloaded
//! separately, see the bot) is a `PartOperationAsset` whose `ChildData` is a
//! whole model file holding the union's original parts in the union's own
//! space, plus `NegateOperation`s (cut-outs) and nested unions: newer ones
//! point at their own asset (`AssetId`), older ones embed their parts in their
//! own `ChildData`. [`expand_union`] turns a union's box row into rows for those
//! parts, placed and scaled like the union. Cut-outs are carved out of the
//! parts where plain parts can do it (see [`crate::slab`]); a union whose
//! parts would still fill a cut-out, or that holds something that can't be
//! rebuilt, loads as its own finished shape instead (see
//! [`crate::csg::union_shape`]), its parts colliding for it.

use crate::error::{Error, Result};
use crate::model::{Document, Node, Value};
use crate::slab::{carve, Solid};
use serde_json::{json, Value as J};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// The fixed reasons a nested union could not be rebuilt. No text from the
/// place is ever carried into a report: these are literals chosen here, and
/// the values written to `MapData::issue_counts` are plain `usize`s.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Code {
    /// A shared budget (branches or cut pieces) ran out.
    Budget,
    /// A nesting bound was exceeded.
    Depth,
    /// A union's `InitialSize` was zero, negative, non-finite or missing.
    InvalidSize,
    /// A nested asset was unavailable, or a reference cycle was found.
    Unresolved,
    /// A union loaded as its shape kept decals, on a holder at its box (see
    /// [`crate::lights::detached_holders`]).
    DecalsHeld,
    /// A union loaded as its shape dropped decals: their face isn't covered
    /// flat by the shape, so on a holder they would float off it.
    DecalsDropped,
}

impl Code {
    /// The one literal key reported for this reason.
    pub fn key(self) -> &'static str {
        match self {
            Code::Budget => "union_nested_budget",
            Code::Depth => "union_nested_depth",
            Code::InvalidSize => "union_nested_invalid_size",
            Code::Unresolved => "union_nested_unresolved",
            Code::DecalsHeld => "union_decals_held",
            Code::DecalsDropped => "union_decals_dropped",
        }
    }
}

/// Issue counters for a conversion, deduplicated by `(union row, reason)`.
///
/// Many failing branches inside one union — or one asset shared by several
/// branches — collapse to a single increment, so a wide tree cannot inflate
/// the report and a shared asset is counted once per affected union.
#[derive(Clone, Debug, Default)]
pub struct UnionIssues {
    seen: HashMap<usize, BTreeSet<Code>>,
}

impl UnionIssues {
    /// Record one reason for one union row. Repeated notes are harmless.
    pub fn note(&mut self, row: usize, code: Code) {
        self.seen.entry(row).or_default().insert(code);
    }

    /// Record every reason in `codes` for one union row.
    pub fn note_all(&mut self, row: usize, codes: impl IntoIterator<Item = Code>) {
        let mut codes = codes.into_iter().peekable();
        if codes.peek().is_some() {
            self.seen.entry(row).or_default().extend(codes);
        }
    }

    /// Add another accumulator's counts (used after a parallel expansion).
    pub fn merge(&mut self, other: &UnionIssues) {
        for (row, codes) in &other.seen {
            self.seen.entry(*row).or_default().extend(codes.iter().copied());
        }
    }

    /// Whether nothing was recorded.
    pub fn is_empty(&self) -> bool {
        self.seen.values().all(BTreeSet::is_empty)
    }

    /// The `BTreeMap<String, usize>` shape used by `MapData::issue_counts`.
    pub fn counts(&self) -> BTreeMap<String, usize> {
        let mut out = BTreeMap::new();
        for codes in self.seen.values() {
            for code in codes {
                *out.entry(code.key().to_string()).or_insert(0) += 1;
            }
        }
        out
    }
}

/// A union in the converted map: which row is its box, and what's needed to
/// rebuild it.
#[derive(Clone, Debug)]
pub struct UnionRef {
    /// Index of the union's (box) row in `MapData::items`.
    pub row: usize,
    /// Numeric asset id of the union's CSG data.
    pub asset_id: String,
    /// The union's size when it was made; its parts are stored at that scale.
    pub initial_size: [f64; 3],
    /// Paint every part in the union's own colour.
    pub use_part_color: bool,
    /// Invisible boxes standing in for its collision shape should it stay a
    /// box (see `with_stand_ins`); none if its box is fine.
    pub stand_ins: Vec<J>,
}

/// A union's box `row` as it stays, with the boxes standing in for its
/// collision shape (see `crate::physics`): the box then doesn't collide, they
/// do. A union's box would wall off everything in its bounds (a doorway, an
/// arch, the room inside).
pub fn with_stand_ins(mut row: J, stand_ins: &[J]) -> Vec<J> {
    if stand_ins.is_empty() {
        return vec![row];
    }
    row[8] = J::Bool(false);
    std::iter::once(row).chain(stand_ins.iter().cloned()).collect()
}

/// `items` with every one of `unions` left a box (see `with_stand_ins`),
/// and how many got stand-ins.
pub fn keep_boxes(items: Vec<J>, unions: &[UnionRef]) -> (Vec<J>, usize) {
    let by_row: HashMap<usize, &UnionRef> = unions.iter().map(|u| (u.row, u)).collect();
    let mut given = 0;
    let mut out = Vec::with_capacity(items.len());
    for (i, item) in items.into_iter().enumerate() {
        match by_row.get(&i) {
            Some(u) if !u.stand_ins.is_empty() => {
                given += 1;
                out.extend(with_stand_ins(item, &u.stand_ins));
            }
            _ => out.push(item),
        }
    }
    (out, given)
}

/// One part of a union, in the union's space.
#[derive(Clone, Debug)]
pub struct UnionPart {
    pub class: String,
    pub cframe: [f64; 12],
    pub size: [f64; 3],
    /// Absent when the part has neither a Color nor a known BrickColor.
    pub color: Option<[f64; 3]>,
    pub material: String,
    pub shape: String,
    /// The part's mesh (e.g. a CylinderMesh on a block, as old unions used for
    /// round shapes) as a row mesh sub-array, or `false`.
    pub mesh: J,
    pub surfaces: [String; 6],
    /// Set when this part is itself a union: its parts, and its size when it
    /// was made.
    pub nested: Option<(Nested, [f64; 3])>,
    /// Set on the pieces of a cut-out made from a union that held only other
    /// negates (see [`negate_shape`]). Such a cut-out can need many pieces to
    /// apply, so a generated mesh is preferred over that expansion.
    pub complex: bool,
}

/// Where a nested union's parts are.
#[derive(Clone, Debug)]
pub enum Nested {
    /// In another asset, which has to be downloaded too.
    Asset(String),
    /// Embedded in the union itself.
    Inline(UnionAsset),
    /// Not available: the oldest unions only store a key (`CSGK...`) into
    /// Roblox's old CSG storage, which can't be downloaded. Built as a box.
    Missing,
}

/// A parsed union asset.
#[derive(Clone, Debug, Default)]
pub struct UnionAsset {
    pub parts: Vec<UnionPart>,
    /// The union's cut-outs (NegateOperations), in the same space.
    pub cutouts: Vec<UnionPart>,
    /// Its finished shape, when the asset has one (see [`crate::csg`]).
    pub mesh: Option<std::sync::Arc<crate::csg::CsgMesh>>,
    /// Parts and cut-outs in it that can't be rebuilt (a MeshPart, a
    /// cut-out whose shape can't be worked out), so its parts don't make it
    /// as it looks.
    pub dropped: usize,
    /// Why its finished shape (`MeshData`) couldn't be read, if it has one
    /// that couldn't (an unknown format version).
    pub mesh_problem: Option<String>,
    /// Reasons rejected while parsing this asset (a nested union's bad
    /// `InitialSize`, or an embedded model nested too deeply). They travel
    /// with the asset and are charged to each union that expands it.
    pub issues: BTreeSet<Code>,
}

impl UnionAsset {
    /// Asset ids of nested unions (at any depth), which have to be downloaded
    /// too. Deduplicated and depth-bounded: a malformed set of references
    /// must neither fetch the same asset repeatedly nor recurse forever.
    pub fn nested_ids(&self) -> Vec<String> {
        let mut ids = Vec::new();
        let mut seen = HashSet::new();
        self.collect_nested_ids(&mut ids, &mut seen, 0);
        ids
    }

    fn collect_nested_ids(&self, out: &mut Vec<String>, seen: &mut HashSet<String>, depth: usize) {
        if depth > MAX_NESTED_ID_DEPTH {
            return;
        }
        for part in self.parts.iter().chain(&self.cutouts) {
            match &part.nested {
                Some((Nested::Asset(id), _)) => {
                    if seen.insert(id.clone()) {
                        out.push(id.clone());
                    }
                }
                Some((Nested::Inline(inner), _)) => inner.collect_nested_ids(out, seen, depth + 1),
                Some((Nested::Missing, _)) | None => {}
            }
        }
    }
}

/// How deep [`UnionAsset::nested_ids`] follows embedded assets. Parsing already
/// bounds embedded models (see `parse_child_data`); this is a generous outer
/// bound for assets assembled by hand or by a future parser.
const MAX_NESTED_ID_DEPTH: usize = 16;

/// Synthetic id for a union whose parts are embedded in the place file
/// (`ChildData`) instead of a separate Roblox asset. It is an in-process key
/// into `MapData::embedded_unions`, never sent to Roblox.
pub fn embedded_asset_id(row: usize) -> String {
    format!("@embedded:{row}")
}

/// Whether an asset id is a local, embedded-union key rather than a Roblox id.
pub fn is_embedded_asset_id(id: &str) -> bool {
    id.starts_with("@embedded:")
}

/// Parse a union's own `ChildData` (an older place keeps its parts in the
/// file), or `None` when it has none or only a key into Roblox's old CSG
/// storage. The returned asset is kept for expansion *after* any nested
/// assets have been fetched: resolving it now would lose their ids.
pub fn parse_embedded(node: &Node) -> Option<UnionAsset> {
    let bytes = child_data(node)?;
    if bytes.starts_with(b"CSGK") {
        return None;
    }
    parse_child_data(&bytes, 0).ok()
}

/// The numeric id in an asset reference such as
/// `https://www.roblox.com//asset/?id=123` or `rbxassetid://123`.
pub fn asset_id(reference: &str) -> Option<String> {
    let digits: String = reference
        .rsplit(|c: char| !c.is_ascii_digit())
        .find(|s| !s.is_empty())?
        .to_string();
    (!digits.is_empty()).then_some(digits)
}

/// [`parse_union_asset`]'s error for an old-style union, whose asset only holds
/// a key (`CSGK...`) into Roblox's old CSG storage instead of its parts. That
/// storage can't be downloaded, so such a union can't be rebuilt.
pub const LEGACY_UNION: &str =
    "old-style union: its parts are only a key (CSGK...) into Roblox's old CSG storage, which can't be downloaded";

/// Parse a downloaded union asset (a binary model holding one
/// `PartOperationAsset`).
pub fn parse_union_asset(bytes: &[u8]) -> Result<UnionAsset> {
    let outer = crate::read_place(bytes)?;
    let node = outer.nodes_in_order().find(|n| n.class == "PartOperationAsset");
    let parsed = node.and_then(|n| match n.props.get("MeshData") {
        Some(Value::Bytes(b)) if !b.starts_with(b"CSGK") => Some(crate::csg::parse(b)),
        _ => None,
    });
    let mesh_problem = parsed.as_ref().and_then(|m| m.as_ref().err()).map(ToString::to_string);
    let mesh = parsed.and_then(Result::ok).map(std::sync::Arc::new);
    let child_data = node.and_then(child_data).ok_or_else(|| Error::format("union asset has no ChildData"))?;
    if child_data.starts_with(b"CSGK") {
        // No parts to rebuild it from, but maybe its shape.
        return match mesh {
            Some(mesh) => Ok(UnionAsset { mesh: Some(mesh), ..Default::default() }),
            None if mesh_problem.is_some() => Err(Error::format(format!("old-style union: {}", mesh_problem.unwrap_or_default()))),
            None => Err(Error::format(LEGACY_UNION)),
        };
    }
    let mut asset = parse_child_data(&child_data, 0)?;
    asset.mesh = mesh;
    asset.mesh_problem = mesh_problem;
    Ok(asset)
}

/// A union's embedded parts: `ChildData`, or in newer files the shared-string
/// `ChildData2`. `None` when both are empty.
fn child_data(n: &Node) -> Option<Vec<u8>> {
    ["ChildData", "ChildData2"].iter().find_map(|k| match n.props.get(*k) {
        Some(Value::Bytes(b)) if !b.is_empty() => Some(b.to_vec()),
        Some(Value::Str(s)) if !s.is_empty() => Some(s.as_bytes().to_vec()),
        _ => None,
    })
}

/// The parts in a union's `ChildData` (a whole model file).
fn parse_child_data(bytes: &[u8], depth: usize) -> Result<UnionAsset> {
    if depth > 8 {
        return Err(Error::format("unions nested too deeply"));
    }
    let doc = crate::read_place(bytes)?;
    let mut asset = UnionAsset::default();
    // Rejections found while parsing travel with the asset: a nested union
    // whose `InitialSize` can't be a divisor is kept as a box, but the reason
    // must still reach the union that owns it.
    let mut issues = BTreeSet::new();
    for n in doc.nodes_in_order().filter(|n| n.parent.is_none()) {
        if n.class == "NegateOperation" {
            let cut = negate_parts(&doc, n, depth, &mut issues);
            asset.dropped += usize::from(cut.is_empty());
            asset.cutouts.extend(cut);
        } else {
            match union_part(&doc, n, depth, &mut issues) {
                Some(part) => asset.parts.push(part),
                None => asset.dropped += usize::from(n.class.ends_with("Part") || n.class.ends_with("Operation")),
            }
        }
    }
    asset.issues = issues;
    Ok(asset)
}

/// A cut-out's shape. A negate with neither `ChildData` nor an `AssetId` is
/// a plain negated block: its box. Otherwise it's the part(s) it was made
/// from (so a negated wedge or cylinder cuts its real shape), including every
/// part of a negated union. Newer negates keep those parts in an asset of
/// their own: then the cut-out waits for it (`nested`, see [`negate_shape`]).
/// When the shape can't be worked out (it has cut-outs of its own, or refers
/// to data we don't have), the cut-out is left out (empty): leaving the part
/// filled there is better than cutting away too much.
fn negate_parts(doc: &Document, n: &Node, depth: usize, issues: &mut BTreeSet<Code>) -> Vec<UnionPart> {
    let mut solid = n.clone();
    solid.class = "Part".into();
    let Some(outline) = union_part(doc, &solid, depth, issues) else { return vec![] };
    let initial = match n.props.get("InitialSize") {
        Some(Value::Vec(v)) if valid_initial(v) => [v[0], v[1], v[2]],
        _ => outline.size,
    };
    let Some(bytes) = child_data(n) else {
        return match n.props.get("AssetId") {
            Some(Value::Str(s)) if asset_id(s).is_some() => {
                vec![UnionPart { nested: Some((Nested::Asset(asset_id(s).unwrap_or_default()), initial)), ..outline }]
            }
            _ => vec![outline],
        };
    };
    if depth + 1 > 8 {
        issues.insert(Code::Depth);
    }
    let Ok(original) = parse_child_data(&bytes, depth + 1) else { return vec![] };
    // A nested union in this negate's parts lives in another asset, which has
    // not been fetched at parse time. Resolving the shape now would flatten
    // those parts and drop their asset ids, so neither the id nor the cut
    // would survive. Keep the original attached instead: `nested_ids` then
    // finds the ids for the fetch rounds, and `add_parts` resolves the shape
    // with every asset present.
    if !original.nested_ids().is_empty() {
        return vec![UnionPart { nested: Some((Nested::Inline(original), initial)), ..outline }];
    }
    let mut codes = BTreeSet::new();
    let shape = negate_shape_with_issues(&outline, initial, &original, None, &mut codes).unwrap_or_default();
    issues.extend(codes);
    shape
}

/// The parts a negate (`outline`: its place and size; made at `initial`)
/// cuts away, from the parts it was made of (`original`), or `None` if that
/// can't be worked out (with `assets`, nested unions in other assets are
/// followed).
#[cfg(test)]
fn negate_shape(outline: &UnionPart, initial: [f64; 3], original: &UnionAsset, assets: Option<&HashMap<String, UnionAsset>>) -> Option<Vec<UnionPart>> {
    let mut codes = BTreeSet::new();
    negate_shape_with_issues(outline, initial, original, assets, &mut codes)
}

/// [`negate_shape`] with the reason codes collected on every rejecting guard.
fn negate_shape_with_issues(
    outline: &UnionPart,
    initial: [f64; 3],
    original: &UnionAsset,
    assets: Option<&HashMap<String, UnionAsset>>,
    codes: &mut BTreeSet<Code>,
) -> Option<Vec<UnionPart>> {
    negate_shape_at(outline, initial, original, assets, 0, &mut Vec::new(), &mut NegateBudget::with_codes(codes))
}

/// How deep nested negates may be followed. `flatten` and `add_parts` use the
/// same bound; a malformed cycle of asset references must not recurse forever.
const MAX_NEGATE_DEPTH: usize = 8;
/// Total branches one `negate_shape` call may resolve across the whole tree.
/// Each level can multiply its branches, so depth alone still permits an
/// exponential number of visits before the per-carve piece cap is reached.
const MAX_NEGATE_STEPS: usize = 512;
/// Total cut pieces one `negate_shape` tree may construct. A single carve
/// caps its own pieces; this caps their sum across every nested branch.
const MAX_NEGATE_PIECES: usize = 256;

/// A budget shared by every branch of one `negate_shape` expansion. Every
/// branch draws from the same counters *before* it recurses or builds cuts,
/// so a crafted set of nested assets cannot multiply work into a huge `cuts`
/// vector. Exhaustion fails the whole expansion closed: the cut-out is left
/// out and the part stays filled, never over-cut.
struct NegateBudget<'a> {
    steps: usize,
    pieces: usize,
    /// Reasons seen by any branch, deduplicated across the whole tree.
    codes: Option<&'a mut BTreeSet<Code>>,
}

impl<'a> NegateBudget<'a> {
    /// A budget that spends silently (used by direct callers and tests).
    #[cfg(test)]
    fn new() -> Self {
        Self { steps: MAX_NEGATE_STEPS, pieces: MAX_NEGATE_PIECES, codes: None }
    }
    /// A budget that also records why its guards fired.
    fn with_codes(codes: &'a mut BTreeSet<Code>) -> Self {
        Self { steps: MAX_NEGATE_STEPS, pieces: MAX_NEGATE_PIECES, codes: Some(codes) }
    }
    fn note(&mut self, code: Code) {
        if let Some(codes) = &mut self.codes {
            codes.insert(code);
        }
    }
    /// Charge one branch visit before following it.
    fn step(&mut self) -> bool {
        if self.steps == 0 {
            self.note(Code::Budget);
            return false;
        }
        self.steps -= 1;
        true
    }
    /// Charge `n` pieces before constructing or emitting them.
    fn take(&mut self, n: usize) -> bool {
        if n > self.pieces {
            self.note(Code::Budget);
            return false;
        }
        self.pieces -= n;
        true
    }
}

/// Sizes in a union's own space are divisors when nested shapes are placed:
/// a zero, negative, NaN or infinite one makes scales meaningless. Refuse
/// them instead of letting them spread into geometry.
fn valid_initial(initial: &[f64]) -> bool {
    initial.len() == 3 && initial.iter().all(|x| x.is_finite() && *x > 0.0)
}

fn negate_shape_at(
    outline: &UnionPart,
    initial: [f64; 3],
    original: &UnionAsset,
    assets: Option<&HashMap<String, UnionAsset>>,
    depth: usize,
    // Asset ids on *this* branch only. Siblings may reference the same
    // asset; only an id already on the path is a cycle.
    path: &mut Vec<String>,
    // Shared across the whole tree: see `NegateBudget`.
    budget: &mut NegateBudget,
) -> Option<Vec<UnionPart>> {
    if depth > MAX_NEGATE_DEPTH {
        budget.note(Code::Depth);
        return None;
    }
    if !valid_initial(&initial) {
        budget.note(Code::InvalidSize);
        return None;
    }
    if !budget.step() {
        return None;
    }
    let scale = [0, 1, 2].map(|i| outline.size[i] / initial[i]);
    if !scale.iter().all(|x| x.is_finite()) {
        budget.note(Code::InvalidSize);
        return None;
    }
    // A negate made from one part *is* that part: the part keeps the negate's
    // axes (its stored rotation is from before it was negated), so only its
    // shape (e.g. which half of a wedge is solid) and scale come from it.
    if let [only] = original.parts.as_slice() {
        if only.nested.is_none()
            && original.cutouts.is_empty()
            && original.dropped == 0
            && (0..3).all(|i| (only.size[i] - initial[i]).abs() < 1e-3)
        {
            let size = [0, 1, 2].map(|i| only.size[i] * scale[i]);
            if !size.iter().all(|x| x.is_finite()) {
                budget.note(Code::InvalidSize);
                return None;
            }
            if !budget.take(1) {
                return None;
            }
            return Some(vec![UnionPart { cframe: outline.cframe, size, nested: None, ..only.clone() }]);
        }
    }
    // A negate made from a union that held only other negates: the box is
    // stored on the negate itself and only its child negates are in
    // `ChildData`. The shape to cut is that box less the children, not the
    // whole box.
    if only_negatives(original) {
        return negate_of_negates(outline, initial, original, assets, depth, path, budget);
    }
    let mut parts = Vec::new();
    let frame = Frame::from_cframe(&outline.cframe, &outline.size, &initial);
    // `flatten` charges the shared allowance for each part *before* it
    // appends it, so a wide tree cannot materialise thousands of parts only
    // to be rejected here. It spends exactly the allowance this check used
    // to, so the total charge (and thus the result) is unchanged.
    if !flatten(original, frame, assets, &mut parts, 0, budget) {
        return None;
    }
    Some(parts)
}

/// Whether `asset` is a negate's original made up only of other negates:
/// there is no positive part to flatten, its own box is the positive.
fn only_negatives(asset: &UnionAsset) -> bool {
    asset.parts.is_empty() && !asset.cutouts.is_empty() && asset.dropped == 0
}

/// The shape of a negate whose original held only negates: its own `outline`
/// box minus the shapes of those children (see [`negate_shape`]). Returns
/// `None` rather than cutting more than we can work out. Only shapes that the
/// carver can represent within a bounded piece count are accepted.
fn negate_of_negates(
    outline: &UnionPart,
    initial: [f64; 3],
    original: &UnionAsset,
    assets: Option<&HashMap<String, UnionAsset>>,
    depth: usize,
    path: &mut Vec<String>,
    budget: &mut NegateBudget,
) -> Option<Vec<UnionPart>> {
    if original.cutouts.len() > MAX_NEGATE_PIECES {
        budget.note(Code::Budget);
        return None;
    }
    let frame = Frame::from_cframe(&outline.cframe, &outline.size, &initial);
    let mut cuts = Vec::new();
    for c in &original.cutouts {
        let shape = match &c.nested {
            None => vec![c.clone()],
            Some((nested, init)) => {
                let branch = match nested {
                    Nested::Asset(id) => {
                        // Only an id already on this branch is a cycle:
                        // siblings may legitimately use the same asset.
                        if path.contains(id) {
                            budget.note(Code::Unresolved);
                            return None;
                        }
                        let Some(asset) = assets.and_then(|a| a.get(id)) else {
                            budget.note(Code::Unresolved);
                            return None;
                        };
                        path.push(id.clone());
                        let shape = negate_shape_at(c, *init, asset, assets, depth + 1, path, budget);
                        path.pop(); // always, including when the branch failed
                        shape?
                    }
                    Nested::Inline(inner) => negate_shape_at(c, *init, inner, assets, depth + 1, path, budget)?,
                    Nested::Missing => {
                        budget.note(Code::Unresolved);
                        return None;
                    }
                };
                branch
            }
        };
        // Charge the whole branch before constructing its cuts: without a
        // shared allowance a wide tree could ask for thousands of pieces
        // before this single carve ever applied its own cap.
        if !budget.take(shape.len()) {
            return None;
        }
        for p in shape {
            let (cframe, size) = frame.place(&p.cframe, &p.size);
            if !size.iter().all(|x| x.is_finite()) {
                budget.note(Code::InvalidSize);
                return None;
            }
            cuts.push(Solid::new(&cframe, size, &p.class, &p.shape, &p.mesh));
        }
    }
    let row = json!([
        "Negate", outline.class, outline.cframe, outline.size, outline.color, outline.material,
        0, 0, true, true, outline.shape, outline.mesh
    ]);
    // These pieces are subtractive solids, not loaded rows; a bounded but
    // generous carve keeps every groove instead of leaving some filled.
    let pieces = crate::slab::carve_with(&row, &cuts, MAX_NEGATE_PIECES, MAX_NEGATE_PIECES);
    if pieces.len() == 1 && pieces[0] == row || pieces.is_empty() {
        return None; // nothing representable: do not cut the whole box
    }
    let part = |piece: &J| -> Option<UnionPart> {
        let cf: Vec<f64> = piece.get(2)?.as_array()?.iter().map(J::as_f64).collect::<Option<Vec<_>>>()?;
        let size: Vec<f64> = piece.get(3)?.as_array()?.iter().map(J::as_f64).collect::<Option<Vec<_>>>()?;
        Some(UnionPart {
            class: piece.get(1)?.as_str()?.to_string(),
            cframe: cf.try_into().ok()?,
            size: size.try_into().ok()?,
            color: outline.color,
            material: outline.material.clone(),
            shape: piece.get(10).and_then(J::as_str).unwrap_or("Block").to_string(),
            mesh: piece.get(11).cloned().unwrap_or(J::Bool(false)),
            surfaces: outline.surfaces.clone(),
            nested: None,
            complex: true,
        })
    };
    pieces.iter().map(part).collect()
}

/// The positive parts of `asset` placed by `frame`, following nested unions
/// (inline, or with `assets` in other assets). `false` if the shape also
/// needs cut-outs or data we don't have, or if the shared piece allowance
/// runs out. Every part is charged from `budget` *before* it is appended, so
/// the number of `UnionPart`s ever built here cannot exceed the allowance.
fn flatten(
    asset: &UnionAsset,
    frame: Frame,
    assets: Option<&HashMap<String, UnionAsset>>,
    out: &mut Vec<UnionPart>,
    depth: usize,
    budget: &mut NegateBudget,
) -> bool {
    if depth > MAX_NEGATE_DEPTH {
        budget.note(Code::Depth);
        return false;
    }
    if !asset.issues.is_empty() {
        for code in &asset.issues {
            budget.note(*code);
        }
    }
    if !asset.cutouts.is_empty() || asset.dropped > 0 {
        return false;
    }
    for part in &asset.parts {
        let (cframe, size) = frame.place(&part.cframe, &part.size);
        let inner = match &part.nested {
            None => {
                // Charge before cloning/appending: an over-budget tree must
                // fail closed without materialising the parts that would be
                // thrown away by the caller.
                if !budget.take(1) {
                    return false;
                }
                out.push(UnionPart { cframe, size, ..part.clone() });
                continue;
            }
            Some((Nested::Inline(inner), initial)) => (inner, initial),
            Some((Nested::Asset(id), initial)) => match assets.and_then(|a| a.get(id)) {
                Some(inner) => (inner, initial),
                None => {
                    budget.note(Code::Unresolved);
                    return false;
                }
            },
            Some((Nested::Missing, _)) => {
                budget.note(Code::Unresolved);
                return false;
            }
        };
        if !valid_initial(inner.1) {
            budget.note(Code::InvalidSize);
        }
        if !flatten(inner.0, Frame::from_cframe(&cframe, &size, inner.1), assets, out, depth + 1, budget) {
            return false;
        }
    }
    true
}

fn union_part(doc: &Document, n: &Node, depth: usize, issues: &mut BTreeSet<Code>) -> Option<UnionPart> {
    let class = match n.class.as_str() {
        "Part" | "WedgePart" | "CornerWedgePart" | "TrussPart" => n.class.clone(),
        // An intersect's own box is where its parts overlap (exactly, for
        // blocks turned the same way).
        "Seat" | "VehicleSeat" | "SpawnLocation" | "IntersectOperation" => "Part".into(),
        "UnionOperation" => "UnionOperation".into(),
        _ => return None, // NegateOperation, meshes, anything else
    };
    let p = &n.props;
    let vec_of = |keys: &[&str], len: usize| {
        keys.iter().find_map(|k| match p.get(*k) {
            Some(Value::Vec(v)) if v.len() == len && v.iter().all(|x| x.is_finite()) => Some(v.clone()),
            _ => None,
        })
    };
    let cframe: [f64; 12] = vec_of(&["CFrame"], 12)?.try_into().ok()?;
    let size: [f64; 3] = vec_of(&["Size", "size"], 3)?.try_into().ok()?;
    let color = vec_of(&["Color", "Color3uint8"], 3)
        .and_then(|v| v.try_into().ok())
        .or_else(|| match p.get("BrickColor") {
            Some(Value::Num(x)) => crate::enums::brick_color(*x),
            _ => None,
        });
    let token = |keys: &[&str], default: f64| {
        keys.iter()
            .find_map(|k| match p.get(*k) {
                Some(Value::Num(x)) => Some(*x),
                _ => None,
            })
            .unwrap_or(default)
    };
    let name = |group: &str, value: f64, default: &str| {
        crate::enums::enum_name(group, value).unwrap_or_else(|_| default.to_string())
    };
    let surfaces = ["Top", "Bottom", "Left", "Right", "Front", "Back"]
        .map(|side| name("SurfaceType", token(&[&format!("{side}Surface")], 0.0), "Smooth"));
    let nested = if class == "UnionOperation" {
        // A nested union's parts are stored in its own space, divided by
        // InitialSize when placed. A missing InitialSize uses the current
        // size as before; a present but non-positive/non-finite one must
        // never be a divisor, so keep the union a box instead.
        let initial = match p.get("InitialSize") {
            Some(Value::Vec(v)) if valid_initial(v) => [v[0], v[1], v[2]],
            _ => size,
        };
        let expandable = match p.get("InitialSize") {
            None => true,
            Some(Value::Vec(v)) => valid_initial(v),
            Some(_) => false,
        };
        let parts = if !expandable {
            issues.insert(Code::InvalidSize);
            Nested::Missing
        } else {
            match (p.get("AssetId"), child_data(n)) {
                (Some(Value::Str(s)), _) if asset_id(s).is_some() => Nested::Asset(asset_id(s)?),
                (_, Some(bytes)) => {
                    if depth + 1 > 8 {
                        issues.insert(Code::Depth);
                    }
                    parse_child_data(&bytes, depth + 1).map_or(Nested::Missing, Nested::Inline)
                }
                _ => Nested::Missing,
            }
        };
        Some((parts, initial))
    } else {
        None
    };
    Some(UnionPart {
        class,
        cframe,
        size,
        color,
        material: name("Material", token(&["Material"], 256.0), "Plastic"),
        shape: name("PartType", token(&["Shape", "shape"], 1.0), "Block"),
        mesh: part_mesh(doc, n),
        surfaces,
        nested,
        complex: false,
    })
}

/// A part's first SpecialMesh/BlockMesh/CylinderMesh child as a row mesh
/// sub-array (`[ClassName, MeshType, MeshId, TextureId, Scale, Offset,
/// VertexColor]`), or `false`.
fn part_mesh(doc: &Document, n: &Node) -> J {
    let Some(m) = n
        .children
        .iter()
        .filter_map(|r| doc.nodes.get(r))
        .find(|c| matches!(c.class.as_str(), "SpecialMesh" | "BlockMesh" | "CylinderMesh"))
    else {
        return J::Bool(false);
    };
    let p = &m.props;
    let vec3 = |key: &str, default: [f64; 3]| match p.get(key) {
        Some(Value::Vec(v)) if v.len() == 3 && v.iter().all(|x| x.is_finite()) => json!(v),
        _ => json!(default),
    };
    let text = |key: &str| match p.get(key) {
        Some(Value::Str(s)) => s.clone(),
        _ => String::new(),
    };
    let mesh_type = match p.get("MeshType") {
        Some(Value::Num(x)) => crate::enums::enum_name("MeshType", *x).unwrap_or_else(|_| "Head".into()),
        _ => "Head".into(),
    };
    json!([
        m.class,
        mesh_type,
        text("MeshId"),
        text("TextureId"),
        vec3("Scale", [1.0, 1.0, 1.0]),
        vec3("Offset", [0.0, 0.0, 0.0]),
        vec3("VertexColor", [1.0, 1.0, 1.0]),
    ])
}

/// Where a union's parts go: position, rotation (row-major, columns are the
/// local axes) and the per-axis scale from the union's original size.
#[derive(Clone, Copy)]
struct Frame {
    pos: [f64; 3],
    rot: [f64; 9],
    scale: [f64; 3],
}

impl Frame {
    fn from_cframe(cf: &[f64], size: &[f64; 3], initial: &[f64; 3]) -> Frame {
        let scale = [0, 1, 2].map(|i| if initial[i] > 0.0 { size[i] / initial[i] } else { 1.0 });
        Frame {
            pos: [cf[0], cf[1], cf[2]],
            rot: cf[3..12].try_into().unwrap(),
            scale,
        }
    }

    /// A part's world CFrame and scaled size.
    fn place(&self, cf: &[f64; 12], size: &[f64; 3]) -> ([f64; 12], [f64; 3]) {
        let r = &self.rot;
        let local = [0, 1, 2].map(|i| cf[i] * self.scale[i]);
        let pos = [0, 1, 2].map(|i| self.pos[i] + (0..3).map(|j| r[i * 3 + j] * local[j]).sum::<f64>());
        let c = &cf[3..12];
        let mut rot = [0.0; 9];
        for i in 0..3 {
            for j in 0..3 {
                rot[i * 3 + j] = (0..3).map(|k| r[i * 3 + k] * c[k * 3 + j]).sum();
            }
        }
        // Each of the part's axes stretches by the union's scale along it.
        let size = [0, 1, 2].map(|j| {
            let axis = [0, 1, 2].map(|k| c[k * 3 + j] * self.scale[k]);
            size[j] * axis.iter().map(|a| a * a).sum::<f64>().sqrt()
        });
        let mut out = [0.0; 12];
        out[..3].copy_from_slice(&pos);
        out[3..].copy_from_slice(&rot);
        (out, size)
    }
}

/// Rows for a union whose parts are stored in the map itself (older places
/// keep them in the union's own `ChildData`), replacing its box `row`, or
/// `None` if it has none (or only a key into Roblox's old CSG storage).
///
/// Offline convenience for callers with no fetch stage: nested unions that
/// point at an asset stay boxes. The converter keeps the parsed asset instead
/// (see [`parse_embedded`] and `MapData::embedded_unions`) so the bot can fetch
/// those ids and expand the union once they are available.
pub fn expand_embedded(row: &J, node: &Node, initial_size: [f64; 3], use_part_color: bool) -> Option<Vec<J>> {
    expand_embedded_asset(row, parse_embedded(node)?, initial_size, use_part_color)
}

/// Expand already-parsed embedded parts, with no asset map to consult. Used
/// at conversion time for a union whose parts contain no asset references:
/// direct `rbx_map::load` callers get parts, not a box, without a fetch stage.
pub fn expand_embedded_asset(
    row: &J,
    asset: UnionAsset,
    initial_size: [f64; 3],
    use_part_color: bool,
) -> Option<Vec<J>> {
    let mut issues = UnionIssues::default();
    expand_embedded_asset_with_issues(row, asset, initial_size, use_part_color, &mut issues)
}

/// [`expand_embedded_asset`] with its issue counters collected for the caller
/// to merge into `MapData::issue_counts`.
pub fn expand_embedded_asset_with_issues(
    row: &J,
    asset: UnionAsset,
    initial_size: [f64; 3],
    use_part_color: bool,
    issues: &mut UnionIssues,
) -> Option<Vec<J>> {
    let assets = HashMap::from([(String::new(), asset)]);
    expand_union_with_issues(
        row,
        &UnionRef { row: 0, asset_id: String::new(), initial_size, use_part_color, stand_ins: Vec::new() },
        &assets,
        issues,
    )
}

/// Rows for a union's parts, replacing its box `row`, or `None` if the union
/// (or everything in it) can't be rebuilt from `assets`.
///
/// The parts take the union's name, group, material, transparency,
/// reflectance, collision and shadow settings (a union is drawn in one
/// material, its main part's: Roblox's solid modeling docs); the first part
/// also carries the union's decals, lights and SurfaceGuis. Colour comes from the part unless the
/// union uses its own colour (or the part only has a legacy BrickColor).
pub fn expand_union(row: &J, union: &UnionRef, assets: &HashMap<String, UnionAsset>) -> Option<Vec<J>> {
    let mut issues = UnionIssues::default();
    expand_union_with_issues(row, union, assets, &mut issues)
}

/// [`expand_union`] with the reasons for this union's rejected nested parts
/// recorded in `issues`, once per `(union row, reason)`.
pub fn expand_union_with_issues(
    row: &J,
    union: &UnionRef,
    assets: &HashMap<String, UnionAsset>,
    issues: &mut UnionIssues,
) -> Option<Vec<J>> {
    let fields = row.as_array()?;
    let cf: Vec<f64> = fields.get(2)?.as_array()?.iter().filter_map(J::as_f64).collect();
    let size: [f64; 3] = fields.get(3)?.as_array()?.iter().filter_map(J::as_f64).collect::<Vec<_>>().try_into().ok()?;
    if cf.len() != 12 {
        return None;
    }
    let union_color = fields.get(4)?.clone();
    let frame = Frame::from_cframe(&cf, &size, &union.initial_size);
    let asset = assets.get(&union.asset_id)?;
    let mut rows = Vec::new();
    let mut loss = Loss::default();
    let mut codes = BTreeSet::new();
    add_parts(fields, asset, frame, union.use_part_color, &union_color, assets, &[], &[], false, 0, &mut rows, &mut loss, &mut codes);
    // Notes are taken from `codes` where each return leaves, once the decal
    // holder has had its say (a holder is a reason too).
    let note = |issues: &mut UnionIssues, codes: &BTreeSet<Code>| issues.note_all(union.row, codes.iter().copied());
    note(issues, &codes);
    // Whether it collides at all. A union hidden to see through (its source
    // transparent) is a collider, not a thing drawn: it never gains collision
    // from a stand-in, and is never shown (see below).
    let collides = fields.get(8) == Some(&J::Bool(true));
    let shown = fields.get(6).and_then(J::as_f64).is_none_or(|t| t < 0.99);
    // Its own shape, with what stands in for its collision: the boxes from
    // its collision shape, else (if it collides and can be seen) boxes filling
    // its shape, or `parts` made invisible if that takes too many. The boxes
    // come from the shape's cells, never from its box: a collider is boxes
    // within the shape.
    let shape = |instead: &[J], parts: &[J]| -> Option<J> {
        let mesh = asset.mesh.as_ref()?;
        let colliders: Vec<J> = if !collides || !shown {
            Vec::new()
        } else if !union.stand_ins.is_empty() {
            union.stand_ins.clone()
        } else {
            shape_colliders(row, union.initial_size, mesh, parts)
        };
        let mut m = crate::csg::union_shape(row, union.initial_size, union.use_part_color, mesh, instead, &colliders)?;
        if !colliders.is_empty() {
            // Pieces of the shape don't collide: what stands in for it does.
            m[8] = J::Bool(false);
            for more in m[11][7]["with"].as_array_mut().into_iter().flatten() {
                if more.get(11).and_then(|m| m.get(7)).is_some() {
                    more[8] = J::Bool(false);
                }
            }
        }
        Some(m)
    };
    if rows.is_empty() {
        // An old-style union has no parts to rebuild it from, so it keeps the
        // union's box (which carries its decals, lights and GUIs) as the row
        // that loads instead of a mesh: a part wearing a FileMesh would wrap
        // every decal over the whole shape.
        let mut m = shape(&with_stand_ins(row.clone(), &union.stand_ins), &[])?;
        let held = hold_decals(&mut m, asset.mesh.as_ref()?);
        held_decals(&mut codes, held);
        note(issues, &codes);
        return Some(vec![m]);
    }
    // Keep what was attached to the union on its first part, except lights:
    // they get a holder the size and place of the union, so they shine from
    // where (and, for a SurfaceLight, from the face) they did.
    if let Some(J::Array(first)) = rows.first_mut() {
        for i in [12, 16] {
            if let Some(v) = fields.get(i) {
                first[i] = v.clone();
            }
        }
    }
    if let Some(lights) = fields.get(14).and_then(J::as_array).filter(|l| !l.is_empty()) {
        rows.push(crate::lights::holder(row, &cf, size, lights.clone()));
    }
    // Pieces that fill an opening the union's own shape leaves (a cut-out no
    // piecewise carving takes): they stand in for open space. Where the union
    // is its own shape, that shape's cells collide instead, so no collider
    // spans the opening; one that can't be seen keeps its box's collision
    // out of it altogether.
    let refilled = collides && shown && asset.mesh.as_ref().is_some_and(|mesh| match crate::colliders::shape_of(row, union.initial_size, mesh) {
        Some((plan, whole)) => pieces_refill(&plan, &whole, &rows),
        None => false,
    });
    // The union's own decals and SurfaceGuis ride its first part (below) or
    // the holder its shape needs; `meshed_union` builds from `row`, so they
    // are put back on the shape row before `hold_decals` reads it.
    // A small one as one part wearing its shape (keeping its lights, decals
    // and SurfaceGuis), the parts to fall back on.
    if let Some(mesh) = &asset.mesh {
        if let Some(mut m) = crate::csg::meshed_union(row, union.initial_size, union.use_part_color, mesh, &rows) {
            // `meshed_union` builds the row from `row`, not from `rows`, so
            // put the union's own decals (and GUIs) back on it for the holder.
            // Copied in, not assigned the row's array: the row is the source
            // the holders are built from, and it must not be the one
            // `hold_decals` empties.
            for i in [12, 16] {
                if !m[i].is_array() {
                    m[i] = json!([]);
                }
                for item in fields.get(i).and_then(J::as_array).into_iter().flatten() {
                    if !m[i].as_array().is_some_and(|at| at.contains(item)) {
                        if let Some(at) = m[i].as_array_mut() {
                            at.push(item.clone());
                        }
                    }
                }
            }
            // Before the colliders go in `with`: the holders are appended to
            // it, and assigning the colliders' list over it would lose them.
            let held = hold_decals(&mut m, mesh);
            held_decals(&mut codes, held);
            note(issues, &codes);
            // Not shown, or can't collide: it never collides but as the mesh
            // itself, which is not the union's box.
            if !collides || !shown {
                m[8] = J::Bool(false);
            } else if m[8] == J::Bool(false) {
                // Too hollow to collide as its box (a railing, a small arch):
                // boxes standing in for its shape do, loaded with it.
                let colliders = if union.stand_ins.is_empty() {
                    shape_colliders(row, union.initial_size, mesh, &rows)
                } else {
                    union.stand_ins.clone()
                };
                if !colliders.is_empty() {
                    // Ahead of the holders: the fallback loads these instead.
                    // Written through the row's array, not `m[11][7]["with"] =
                    // …`, which would read `m` as a key and land in no row.
                    let with = m.as_array().and_then(|fields| fields.get(11)).and_then(|mesh| mesh.as_array()).and_then(|mesh| mesh.get(7)).and_then(|extra| extra.get("with")).and_then(J::as_array).cloned().unwrap_or_default();
                    if let Some(extra) = m.as_array_mut().and_then(|fields| fields.get_mut(11)).and_then(|mesh| mesh.as_array_mut()).and_then(|mesh| mesh.get_mut(7)).and_then(J::as_object_mut) {
                        extra.insert("with".to_string(), json!([colliders, with].concat()));
                    }
                }
            }
            return Some(vec![m]);
        }
    }
    // One its parts can't make as it looks (a cut-out left filled, a nested
    // union left a box, a part no addon loads): its own shape, at any size,
    // colliding as boxes of it (where its box isn't the shape). Its shape is
    // `meshed_union`'s (the row itself), so the decal holder is built here
    // against that mesh; `hold_decals` only reads `mesh`.
    if (loss.too_much(size) || refilled) && shown {
        if let (Some(mut m), Some(mesh)) = (shape(std::slice::from_ref(row), &rows), &asset.mesh) {
            let held = hold_decals(&mut m, mesh);
            held_decals(&mut codes, held);
            note(issues, &codes);
            return Some(vec![m]);
        }
    }
    Some(rows)
}

/// Whether any of `pieces` (the parts carved from `row`) fills a cell the
/// union's own shape (`plan`, `whole`) leaves open: a piece left in a
/// cut-out, where the pieces should be the union less its cut-outs. Each
/// piece is read where it is, in the union's own axes, and is solid where it
/// stands.
fn pieces_refill(plan: &crate::shape::Shape, whole: &crate::shape::Pixels, pieces: &[J]) -> bool {
    // Only the union's own shape's cells count: no piece fills the union's
    // inside, only the openings its shape has.
    let openings: Vec<(usize, usize)> = (0..whole.grid.n[1])
        .flat_map(|b| (0..whole.grid.n[0]).map(move |a| (a, b)))
        .filter(|&(a, b)| whole.full[whole.grid.at(a, b)] && !whole.rest[whole.grid.at(a, b)])
        .collect();
    if openings.is_empty() {
        return false;
    }
    pieces.iter().filter_map(crate::slab::row_solid).filter_map(|piece| plan.within(&piece)).any(|part| {
        let pixels = crate::shape::Pixels::of(&part, &[]);
        openings.iter().any(|&(a, b)| pixels.fills_cell(whole, a, b))
    })
}

/// Boxes within `row`'s union shape `mesh` filling it, to stand in for its
/// collision, or `None` when its own box is its shape (no boxes needed), or
/// the shape takes too many.
fn own_shape_boxes(row: &J, initial_size: [f64; 3], mesh: &crate::csg::CsgMesh) -> Option<Vec<J>> {
    let (plan, pixels) = crate::colliders::shape_of(row, initial_size, mesh)?;
    crate::colliders::colliders(row, initial_size, mesh, &plan, &pixels)
}

/// What stands in for a union's collision when a part wearing its shape
/// `mesh` does not collide as its box: the boxes of its shape
/// ([`own_shape_boxes`]); its own box when that box *is* the shape (a closed
/// shape, too hollow for the mesh's own collider, collides as exactly that
/// box); or failing both, its `parts` made invisible.
///
/// `parts` are rows to fall back on, which can include a holder the union's
/// attachments need (see [`crate::lights::holder`]): a holder is not a part of
/// the union and never stands in for its collision, so what carries decals,
/// lights or SurfaceGuis is left out.
fn shape_colliders(row: &J, initial_size: [f64; 3], mesh: &crate::csg::CsgMesh, parts: &[J]) -> Vec<J> {
    // Boxes cut from the shape win: they are its collision, exactly. An empty
    // list is not a result (the shape could not be cut into boxes), so it
    // falls through like `None`.
    if let Some(boxes) = own_shape_boxes(row, initial_size, mesh).filter(|boxes| !boxes.is_empty()) {
        return boxes;
    }
    // Failing that, its own box where that box is the shape (a closed shape
    // too hollow for the mesh's own collider collides as exactly that box):
    // its parts only stand in where its box is not the shape, or else they
    // would collide inside it twice over.
    if let Some(size) = crate::colliders::size_of(row).filter(|size| crate::csg::collides_as_box(*size, mesh)) {
        return vec![collider_box(row, size)];
    }
    // Its parts stand in, where they collide (`invisible` takes only those):
    // a holder the union's attachments need never does, as it is built not to
    // collide.
    parts.iter().filter_map(invisible).collect()
}

/// The union's own box `row` as the collider standing in for it (see
/// [`invisible`]): at the union's place, `size` across, group and colour.
fn collider_box(row: &J, size: [f64; 3]) -> J {
    let mut boxed = row.clone();
    boxed[0] = json!("Collider");
    boxed[1] = json!("Part");
    boxed[3] = json!(size);
    boxed[6] = json!(1);
    boxed[8] = J::Bool(true);
    boxed[9] = J::Bool(false);
    boxed[10] = json!("Block");
    if boxed.get(11).and_then(|m| m.get(7)).is_some() {
        boxed[11] = J::Bool(false);
    }
    for i in [12, 14, 16] {
        if boxed.get(i).is_some() {
            boxed[i] = json!([]);
        }
    }
    boxed
}

/// Decals on a face its shape covers flat to at least this share...
#[cfg(test)]
pub(crate) const DECAL_COVER: f64 = 0.5;

/// Moves the decals of `meshed` (a part wearing a union's shape `mesh`, the
/// first of its pieces) onto an invisible part its size and place that
/// loads with it, and returns `(held, dropped)`.
///
/// On a part wearing a FileMesh a decal isn't put on its face: it's wrapped
/// over the whole mesh by the mesh's UVs, like a second texture. A union's
/// own decals are box-mapped onto the faces looking that way (Roblox's solid
/// modeling docs), so they go on a holder the size of the union's box, whose
/// face is where the union's was; whether the carved shape covers that face
/// flat enough to reach the decal matters only to what it shows (a decal on a
/// face the shape leaves open has some of it over air, exactly where the
/// union put it). A decal on a face that is not one of its box's six cannot be
/// placed anywhere and is dropped: on the mesh it would smear over all of it.
fn hold_decals(meshed: &mut J, mesh: &crate::csg::CsgMesh) -> (usize, usize) {
    let Some(decals) = meshed.get(12).and_then(J::as_array).filter(|d| !d.is_empty()).cloned() else {
        return (0, 0);
    };
    // The holder takes the union's box as `meshed` has it: its place and its
    // size, which is the box the decals were put on (a `meshed` that has been
    // swapped out for its fallback part is the same box).
    let cframe: Vec<f64> = meshed.get(2).and_then(J::as_array).and_then(|a| a.iter().map(J::as_f64).collect()).unwrap_or_default();
    let size: Vec<f64> = meshed.get(3).and_then(J::as_array).and_then(|a| a.iter().map(J::as_f64).collect()).unwrap_or_default();
    // The holders are built from this row, not from the mesh row once its
    // decals are swept into them (they would take those too).
    let box_row = meshed.clone();
    // A decal goes on the holder at the union's box when its face lines up
    // with the box; a face the shape does not cover flat is still held there
    // (it would float only if placed on the mesh, which never happens), and a
    // face that is not a box face at all cannot be placed and is dropped.
    let faces = ["Top", "Bottom", "Right", "Left", "Back", "Front"];
    // A decal on a face of the box can be held; any other has no face to sit on.
    let placeable = decals.iter().any(|d| d.get(3).and_then(J::as_str).is_some_and(|f| faces.contains(&f)));
    if !placeable {
        // A FileMesh row carries no decal: only a holder can keep one.
        meshed[12] = json!([]);
        return (0, decals.len());
    }
    // The holders take the row's decals: a decal on a face of the box once,
    // and no other. The mesh row is cleared once they have them, so the
    // FileMesh keeps none (it would wrap them over the whole shape).
    let holders = match (cframe.len(), size.len()) {
        (12, 3) => {
            crate::lights::detached_holders(std::slice::from_mut(meshed), &box_row, &cframe, [size[0], size[1], size[2]], Some(mesh))
        }
        // Without a box to place them on, they stay in the cell: nothing goes
        // to a holder.
        _ => return (0, decals.len()),
    };
    // What the holder took is what was kept: only a decal on one of the box's
    // faces (any other cannot be placed and is dropped).
    let kept = holders.iter().find(|h| h[0] == "Decals").and_then(|h| h[12].as_array()).map(|a| a.len()).unwrap_or(0);
    let dropped = decals.len().saturating_sub(kept);
    // Only the holder keeps one: the mesh row is a FileMesh and would wrap
    // every decal over the whole shape.
    meshed[12] = json!([]);
    // The mesh's own fields, reached through the row's array rather than a
    // `Value`: `extra["with"] = …` on a `Value` would read `extra` as a string
    // key and write into `Value::Null`'s placeholder instead of `extra`.
    let Some(extra) = meshed.as_array_mut().and_then(|fields| fields.get_mut(11)).and_then(|m| m.as_array_mut()).and_then(|mesh| mesh.get_mut(7)).and_then(J::as_object_mut) else {
        // A shape with no mesh field, or a plain `false` for a part with no
        // mesh: `holders` is then left to the caller.
        return (0, decals.len());
    };
    match extra.get_mut("with").and_then(J::as_array_mut) {
        Some(with) => with.extend(holders),
        None => {
            extra.insert("with".to_string(), json!(holders));
        }
    }
    (kept, dropped)
}

/// Records what [`hold_decals`] did with a union's decals: one note per union
/// that kept some, and one per union that lost some (see [`Code`]).
fn held_decals(codes: &mut BTreeSet<Code>, (held, dropped): (usize, usize)) {
    if held > 0 {
        codes.insert(Code::DecalsHeld);
    }
    if dropped > 0 {
        codes.insert(Code::DecalsDropped);
    }
}

/// What rebuilding a union from its parts gets wrong.
#[derive(Default, Debug)]
struct Loss {
    /// Cubic studs left filled where cut-outs should have taken them out.
    filled: f64,
    /// Nested unions left boxes, and parts or cut-outs that couldn't be read.
    missing: usize,
}

/// Cut-outs left filled up to this share of the union's box, at most
/// `LOSS_STUDS` cubic studs, are let go (a sliver along a round hole's edge,
/// a small groove): its parts keep collision and material textures, which
/// its shape doesn't.
const LOSS_SHARE: f64 = 0.002;
const LOSS_STUDS: f64 = 0.5;

impl Loss {
    fn too_much(&self, size: [f64; 3]) -> bool {
        self.missing > 0 || self.filled > LOSS_STUDS.min(LOSS_SHARE * size.iter().product::<f64>())
    }
}

/// `row` as an invisible part that only collides (no shadow, decals, lights
/// or SurfaceGuis; a carved part as its whole shape), or `None` if it
/// doesn't collide. It is named `Collider`: it stands in for a union's
/// collision (see `convert::collider_row`), not for a part of it, and a loaded
/// map should read so.
fn invisible(row: &J) -> Option<J> {
    if row.get(8) != Some(&J::Bool(true)) {
        return None;
    }
    let mut row = row.clone();
    row[0] = json!("Collider");
    row[6] = json!(1);
    row[9] = J::Bool(false);
    if row.get(11).and_then(|m| m.get(7)).is_some() {
        row[11] = J::Bool(false);
    }
    for i in [12, 14, 16] {
        if row.get(i).is_some() {
            row[i] = json!([]);
        }
    }
    Some(row)
}

#[allow(clippy::too_many_arguments)]
fn add_parts(
    union_row: &[J],
    asset: &UnionAsset,
    frame: Frame,
    use_part_color: bool,
    union_color: &J,
    assets: &HashMap<String, UnionAsset>,
    inherited: &[Solid],
    simple_inherited: &[Solid],
    complex_inherited: bool,
    depth: usize,
    out: &mut Vec<J>,
    loss: &mut Loss,
    codes: &mut BTreeSet<Code>,
) {
    // Parse-time rejections in this asset (and in the inline assets under it)
    // are charged to the union being expanded, not to the shared asset.
    codes.extend(asset.issues.iter().copied());
    // Guard against a union that (somehow) contains itself.
    if depth > 8 {
        codes.insert(Code::Depth);
        return;
    }
    loss.missing += asset.dropped;
    // This union's cut-outs, in the world, cut its parts and nested unions'.
    let mut cuts = inherited.to_vec();
    let mut simple_cuts = simple_inherited.to_vec();
    let mut complex = complex_inherited;
    for c in &asset.cutouts {
        let shape = match &c.nested {
            None => vec![c.clone()],
            // A negate whose parts are in an asset of its own.
            Some((nested, initial)) => {
                let original = match nested {
                    Nested::Asset(id) => assets.get(id),
                    Nested::Inline(inner) => Some(inner),
                    Nested::Missing => None,
                };
                if original.is_none() {
                    codes.insert(Code::Unresolved);
                }
                match original.and_then(|o| negate_shape_with_issues(c, *initial, o, Some(assets), codes)) {
                    Some(parts) => parts,
                    None => {
                        loss.missing += 1;
                        continue;
                    }
                }
            }
        };
        for c in shape {
            complex |= c.complex;
            let (cframe, size) = frame.place(&c.cframe, &c.size);
            let solid = Solid::new(&cframe, size, &c.class, &c.shape, &c.mesh);
            if !c.complex {
                simple_cuts.push(solid.clone());
            }
            cuts.push(solid);
        }
    }
    for part in &asset.parts {
        let (cframe, size) = frame.place(&part.cframe, &part.size);
        if let Some((nested, initial)) = &part.nested {
            let inner_asset = match nested {
                Nested::Asset(id) => assets.get(id),
                Nested::Inline(inner) => Some(inner),
                Nested::Missing => None,
            };
            if inner_asset.is_none() {
                codes.insert(Code::Unresolved);
            }
            if !valid_initial(initial) {
                codes.insert(Code::InvalidSize);
            }
            let before = out.len();
            if let Some(inner_asset) = inner_asset {
                let inner = Frame::from_cframe(&cframe, &size, initial);
                add_parts(union_row, inner_asset, inner, use_part_color, union_color, assets, &cuts, &simple_cuts, complex, depth + 1, out, loss, codes);
            }
            if out.len() > before {
                continue;
            }
            // Nothing to rebuild it from: keep the nested union as a box.
            loss.missing += 1;
        }
        let (class, shape, mesh) = if part.nested.is_some() {
            ("Part", "Block", J::Bool(false))
        } else {
            (part.class.as_str(), part.shape.as_str(), part.mesh.clone())
        };
        let color = match (&part.color, use_part_color) {
            (Some(c), false) => json!(c),
            _ => union_color.clone(),
        };
        let field = |i: usize| union_row.get(i).cloned().unwrap_or(J::Null);
        let row = json!([
            field(0),               // name: the union's
            class,
            cframe,
            size,
            color,
            field(5),               // material: the union's (a union is drawn in one)
            field(6),               // transparency
            field(7),               // reflectance
            field(8),               // collision
            field(9),               // shadow
            shape,
            mesh,
            [],                     // decals (the first part gets the union's)
            part.surfaces,
            [],                     // lights (likewise)
            field(15),              // group
            [],                     // SurfaceGuis (likewise)
        ]);
        let mut pieces = carve(&row, &cuts);
        // A nested-negative cut-out can need dozens of wedges. Rather than
        // expanding those into dozens of parts (or dropping the cut-out),
        // wear the carved shape as a generated mesh, with the original part
        // to fall back on if the mesh can't be uploaded.
        if complex && !cuts.is_empty() {
            const MAX_CUT_PIECES: usize = 256;
            const MAX_MESH_CUTS: usize = 64;
            const MAX_COLLIDERS: usize = 64;
            const MAX_GLTF_BYTES: usize = 1_000_000;
            // Eight or more parts for one nested cut-out is already more
            // than a mesh (and its fallback part) needs to show the shape.
            const MESH_FROM_PIECES: usize = 8;
            let full = crate::slab::carve_with(&row, &cuts, MAX_CUT_PIECES, MAX_CUT_PIECES);
            // One row is not necessarily a bailout: check it is the *same*
            // row before treating it as one.
            let unchanged = full.len() == 1 && full[0] == row;
            let mut meshed_it = false;
            if cuts.len() <= MAX_MESH_CUTS && (full.len() >= MESH_FROM_PIECES || unchanged) {
                let solid = Solid::new(&cframe, size, class, shape, &mesh);
                if let Some(k) = crate::slab::mesh_axis(&solid, &cuts) {
                    let walkable = crate::slab::mesh_walkable(&solid, k, &cuts);
                    // Named `Collider`, not after the union's part they are
                    // (see `invisible`): they stand in for the part's
                    // collision, and `instead` is still the part to load.
                    let colliders: Vec<J> =
                        if unchanged { Vec::new() } else { full.iter().filter_map(invisible).collect() };
                    if !walkable || (!colliders.is_empty() && colliders.len() <= MAX_COLLIDERS) {
                        // On upload failure the fallback must not seal a
                        // walkable opening. Carved pieces stay visible and
                        // leave the hole open; only when no such pieces exist
                        // do we fall back to a non-colliding box (visually
                        // filled, but passable). Narrow cuts keep the original
                        // part as fallback: there is no opening to seal.
                        let mut instead = if unchanged { vec![row.clone()] } else { full.clone() };
                        if walkable && unchanged {
                            instead[0][8] = J::Bool(false);
                        }
                        if let Some(mut meshed) =
                            crate::slab::carved_mesh(&row, &solid, k, &cuts, &instead)
                        {
                            if !meshed[11][7]["gltf"].as_str().is_some_and(|s| s.len() > MAX_GLTF_BYTES) {
                                if walkable {
                                    meshed[8] = J::Bool(false);
                                    if !colliders.is_empty() {
                                        meshed[11][7]["with"] = json!(colliders);
                                    }
                                }
                                pieces = vec![meshed];
                                meshed_it = true;
                            }
                        }
                    }
                }
            }
            // The nested cut-out has no representable shape here. Keep the
            // cuts we can still carve so this doesn't cost the other cut-outs
            // their geometry; the nested one stays filled, as before.
            if !meshed_it && unchanged && !simple_cuts.is_empty() {
                pieces = carve(&row, &simple_cuts);
            }
        }
        loss.filled += crate::slab::left_filled(&row, &pieces, &cuts);
        out.extend(pieces);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(x: f64, size: [f64; 3], shape: &str) -> UnionPart {
        UnionPart {
            class: "Part".into(),
            cframe: [x, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
            size,
            color: Some([1.0, 0.0, 0.0]),
            material: "Neon".into(),
            shape: shape.into(),
            mesh: J::Bool(false),
            surfaces: ["Smooth".to_string(), "Smooth".into(), "Smooth".into(), "Smooth".into(), "Smooth".into(), "Smooth".into()],
            nested: None,
            complex: false,
        }
    }

    fn union_row() -> J {
        // At (10, 0, 0), rotated 90 degrees about Y, stretched to 2x along X.
        json!([
            "Bollard", "Part", [10, 0, 0, 0, 0, 1, 0, 1, 0, -1, 0, 0], [8, 2, 2], [0.5, 0.5, 0.5],
            "Wood", 0, 0, true, true, "Block", false, [["Decal"]], [], [["PointLight"]], 3, [["SurfaceGui"]]
        ])
    }

    #[test]
    fn keeps_part_meshes() {
        let mut round = part(0.0, [1.0, 2.0, 1.0], "Block");
        round.mesh = json!(["CylinderMesh", "Head", "", "", [1, 1, 1], [0, 0, 0], [1, 1, 1]]);
        let mut assets = HashMap::new();
        assets.insert("1".to_string(), UnionAsset { parts: vec![round], cutouts: vec![], mesh: None, dropped: 0, mesh_problem: None, issues: Default::default() });
        let union = UnionRef { row: 0, asset_id: "1".into(), initial_size: [8.0, 2.0, 2.0], use_part_color: false, stand_ins: Vec::new() };
        let rows = expand_union(&union_row(), &union, &assets).unwrap();
        assert_eq!(rows[0][11][0], json!("CylinderMesh"));
    }

    #[test]
    fn cutouts_are_carved_through_nested_unions() {
        let mut top = part(0.0, [8.0, 0.2, 8.0], "Block");
        top.cframe = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        let corner = |x: f64, z: f64| UnionPart {
            cframe: [x, 0.0, z, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
            size: [2.0, 0.2, 2.0],
            ..part(0.0, [1.0, 1.0, 1.0], "Block")
        };
        let inner = UnionAsset { parts: vec![top], cutouts: vec![corner(4.0, 4.0), corner(-4.0, -4.0)], mesh: None, dropped: 0, mesh_problem: None, issues: Default::default() };
        let mut nested = part(0.0, [8.0, 0.2, 8.0], "Block");
        nested.class = "UnionOperation".into();
        nested.nested = Some((Nested::Inline(inner), [8.0, 0.2, 8.0]));
        let mut assets = HashMap::new();
        assets.insert("1".to_string(), UnionAsset { parts: vec![nested], cutouts: vec![], mesh: None, dropped: 0, mesh_problem: None, issues: Default::default() });
        let flat = json!(["Table", "Part", [0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1], [8, 0.2, 8], [0.5, 0.5, 0.5],
            "DiamondPlate", 0, 0, true, true, "Block", false, [], [], [], 0, []]);
        let union = UnionRef { row: 0, asset_id: "1".into(), initial_size: [8.0, 0.2, 8.0], use_part_color: false, stand_ins: Vec::new() };
        let rows = expand_union(&flat, &union, &assets).unwrap();
        assert!(rows.len() > 1, "{rows:?}");
        let area: f64 = rows.iter().map(|r| r[3][0].as_f64().unwrap() * r[3][2].as_f64().unwrap()).sum();
        assert!((area - (64.0 - 2.0)).abs() < 1e-6, "{area}"); // two 1x1 corners off
    }

    #[test]
    fn asset_ids() {
        assert_eq!(asset_id("https://www.roblox.com//asset/?id=9601369298").as_deref(), Some("9601369298"));
        assert_eq!(asset_id("rbxassetid://18236912874").as_deref(), Some("18236912874"));
        assert_eq!(asset_id(""), None);
    }

    #[test]
    fn places_and_scales_parts() {
        let mut assets = HashMap::new();
        assets.insert("1".to_string(), UnionAsset { parts: vec![part(1.0, [2.0, 2.0, 2.0], "Cylinder"), part(-1.0, [1.0, 1.0, 1.0], "Block")], cutouts: vec![], mesh: None, dropped: 0, mesh_problem: None, issues: Default::default() });
        let union = UnionRef { row: 0, asset_id: "1".into(), initial_size: [4.0, 2.0, 2.0], use_part_color: false, stand_ins: Vec::new() };
        let rows = expand_union(&union_row(), &union, &assets).unwrap();
        // Two parts, and a holder for the union's light.
        assert_eq!(rows.len(), 3);
        let first = rows[0].as_array().unwrap();
        // Local x=1 scaled 2x -> 2, rotated so local X points along world -Z.
        let cf: Vec<f64> = first[2].as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect();
        assert!((cf[0] - 10.0).abs() < 1e-9 && (cf[2] + 2.0).abs() < 1e-9, "{cf:?}");
        assert_eq!(first[3], json!([4.0, 2.0, 2.0]));
        // Its own colour, the union's material (a union is drawn in the
        // material of the part it was made from first).
        assert_eq!((&first[0], &first[4], &first[5], &first[10]), (&json!("Bollard"), &json!([1.0, 0.0, 0.0]), &json!("Wood"), &json!("Cylinder")));
        // Group kept; decals and GUIs only on the first part.
        assert_eq!((&first[15], &first[12], &first[14], &first[16]), (&json!(3), &json!([["Decal"]]), &json!([]), &json!([["SurfaceGui"]])));
        assert_eq!(rows[1][12], json!([]));
        // The light sits on an invisible holder where the union was.
        let holder = &rows[2];
        assert_eq!((&holder[14], &holder[2], &holder[3], &holder[6], &holder[15]), (
            &json!([["PointLight"]]),
            &json!([10.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 1.0, 0.0, -1.0, 0.0, 0.0]),
            &json!([8.0, 2.0, 2.0]),
            &json!(1),
            &json!(3)
        ));

        // UsePartColor paints parts in the union's colour.
        let painted = UnionRef { use_part_color: true, ..union };
        assert_eq!(expand_union(&union_row(), &painted, &assets).unwrap()[0][4], json!([0.5, 0.5, 0.5]));
    }

    #[test]
    fn nested_unions_and_missing_assets() {
        let mut nested = part(0.0, [2.0, 2.0, 2.0], "Block");
        nested.class = "UnionOperation".into();
        nested.nested = Some((Nested::Asset("2".into()), [1.0, 1.0, 1.0]));
        let mut assets = HashMap::new();
        assets.insert("1".to_string(), UnionAsset { parts: vec![nested], cutouts: vec![], mesh: None, dropped: 0, mesh_problem: None, issues: Default::default() });
        assets.insert("2".to_string(), UnionAsset { parts: vec![part(0.25, [1.0, 1.0, 1.0], "Ball")], cutouts: vec![], mesh: None, dropped: 0, mesh_problem: None, issues: Default::default() });
        let union = UnionRef { row: 0, asset_id: "1".into(), initial_size: [8.0, 2.0, 2.0], use_part_color: false, stand_ins: Vec::new() };
        let rows = expand_union(&union_row(), &union, &assets).unwrap();
        assert_eq!(rows.len(), 2); // and the light's holder
        // The nested union was 2 studs, made at 1: its part doubles.
        assert_eq!(rows[0][3], json!([2.0, 2.0, 2.0]));
        assert_eq!(rows[0][10], json!("Ball"));

        let missing = UnionRef { asset_id: "9".into(), ..union.clone() };
        assert!(expand_union(&union_row(), &missing, &assets).is_none());

        // Older unions embed nested unions' parts instead of pointing at an asset.
        let mut inline = part(0.0, [2.0, 2.0, 2.0], "Block");
        inline.class = "UnionOperation".into();
        inline.nested = Some((Nested::Inline(UnionAsset { parts: vec![part(0.0, [1.0, 1.0, 1.0], "Cylinder")], cutouts: vec![], mesh: None, dropped: 0, mesh_problem: None, issues: Default::default() }), [1.0, 1.0, 1.0]));
        assets.insert("3".to_string(), UnionAsset { parts: vec![inline], cutouts: vec![], mesh: None, dropped: 0, mesh_problem: None, issues: Default::default() });
        let old = UnionRef { asset_id: "3".into(), ..union };
        let old_ref = old.clone();
        let rows = expand_union(&union_row(), &old, &assets).unwrap();
        assert_eq!((rows.len(), &rows[0][10]), (2, &json!("Cylinder")));
        assert!(assets["3"].nested_ids().is_empty());

        // The oldest unions can't be rebuilt; a nested one stays a box.
        let mut lost = part(0.0, [2.0, 2.0, 2.0], "Cylinder");
        lost.class = "UnionOperation".into();
        lost.nested = Some((Nested::Missing, [2.0, 2.0, 2.0]));
        assets.insert("4".to_string(), UnionAsset { parts: vec![lost], cutouts: vec![], mesh: None, dropped: 0, mesh_problem: None, issues: Default::default() });
        let rows = expand_union(&union_row(), &UnionRef { asset_id: "4".into(), ..old_ref }, &assets).unwrap();
        assert_eq!((&rows[0][1], &rows[0][10], &rows[0][3]), (&json!("Part"), &json!("Block"), &json!([2.0, 2.0, 2.0])));
    }

    #[test]
    fn old_style_assets_are_reported_as_such() {
        let xml = r#"<roblox version="4"><Item class="PartOperationAsset" referent="A"><Properties>
  <string name="ChildData">CSGKda749d54d3d1aada076c09c388329eb9</string>
</Properties></Item></roblox>"#;
        let e = parse_union_asset(xml.as_bytes()).unwrap_err();
        assert_eq!(e.to_string(), LEGACY_UNION);
    }

    /// A closed box `size` across, as a union's finished shape.
    fn box_mesh(size: [f64; 3]) -> crate::csg::CsgMesh {
        let positions: Vec<[f64; 3]> =
            (0..8).map(|i| [0, 1, 2].map(|d| if i >> d & 1 == 1 { size[d] / 2.0 } else { -size[d] / 2.0 })).collect();
        let quads = [[0, 2, 6, 4], [1, 5, 7, 3], [0, 4, 5, 1], [2, 3, 7, 6], [0, 1, 3, 2], [4, 6, 7, 5]];
        crate::csg::CsgMesh {
            normals: vec![[0.0, 1.0, 0.0]; 8],
            colors: vec![[9, 9, 9]; 8],
            triangles: quads.iter().flat_map(|q: &[u32; 4]| [[q[0], q[1], q[2]], [q[0], q[2], q[3]]]).collect(),
            positions,
        }
    }

    /// A union shape `size` across, built from the boxes in `pieces` (each
    /// `[lo, hi]` in the shape's own space), so [`crate::csg::flat_faces`]
    /// measures the sides the shape really reaches.
    fn pieces_mesh(pieces: &[([f64; 3], [f64; 3])]) -> crate::csg::CsgMesh {
        let mut mesh = crate::csg::CsgMesh::default();
        for (lo, hi) in pieces {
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
    fn unions_their_parts_cant_make_load_as_their_shape() {
        // A ball (not carved) with a hole through it, in a union 8 long.
        let ball = part(0.0, [2.0, 2.0, 2.0], "Ball");
        let mut hole = part(0.0, [0.5, 3.0, 0.5], "Block");
        hole.color = None;
        let shape = std::sync::Arc::new(box_mesh([8.0, 2.0, 2.0]));
        let asset = |cutouts: Vec<UnionPart>| UnionAsset {
            parts: vec![ball.clone()],
            cutouts,
            mesh: Some(shape.clone()),
            dropped: 0,
            mesh_problem: None,
            issues: Default::default(),
        };
        let mut union = UnionRef { row: 0, asset_id: "1".into(), initial_size: [8.0, 2.0, 2.0], use_part_color: false, stand_ins: Vec::new() };

        // Without the hole its parts make it: they stay.
        let assets = HashMap::from([("1".to_string(), asset(vec![]))]);
        let rows = expand_union(&union_row(), &union, &assets).unwrap();
        assert!(rows.iter().all(|r| r[11].get(7).is_none()), "{rows:?}");

        // With it: its shape, not colliding; a box filling its shape (a
        // closed 8 x 2 x 2 box) collides for it, loaded only with the
        // shape; the parts to fall back on.
        let assets = HashMap::from([("1".to_string(), asset(vec![hole.clone()]))]);
        let sign = json!(["Decal", "Sign", "rbxassetid://1", "Front", 0, [1, 1, 1], 2, 2, 0, 0]);
        let mut signed = union_row();
        signed[12] = json!([sign]);
        let rows = expand_union(&signed, &union, &assets).unwrap();
        assert_eq!(rows.len(), 1);
        let extra = &rows[0][11][7];
        assert_eq!(extra["whole"], json!(true));
        assert_eq!(rows[0][8], json!(false));
        let with = extra["with"].as_array().unwrap();
        // Rows that load with the shape: its collision (the collider box),
        // then a holder for the union's decals and one for its light (the
        // `PointLight` on `union_row`). A decal or a light cannot ride the
        // FileMesh itself (it would wrap the decal over the shape and turn
        // the light with the mesh), so each rides a holder of the union's box.
        assert_eq!(with.len(), 3);
        assert_eq!((with[0][0].clone(), with[0][6].clone(), with[0][8].clone()), (json!("Collider"), json!(1), json!(true)));
        assert_eq!(with[0][3], json!([8.0, 2.0, 2.0]));
        // Its decals on an invisible part its size (none drawn on a mesh).
        assert_eq!(rows[0][12], json!([]));
        let decals = with.iter().position(|h| h[0] == "Decals").expect("no Decals holder");
        assert_eq!((with[decals][12].clone(), with[decals][6].clone(), with[decals][8].clone(), with[decals][11].clone()), (json!([sign]), json!(1), json!(false), json!(false)));
        // The holder is the union's box: same place and size as the row it
        // was made from, whatever numbers that row was written with.
        // Placement, not integer-vs-float JSON spelling: compare the numbers.
        let numbers = |value: &J| value.as_array().map(|a| a.iter().filter_map(J::as_f64).collect::<Vec<_>>());
        assert_eq!((numbers(&with[decals][2]), numbers(&with[decals][3])), (numbers(&signed[2]), numbers(&signed[3])));
        // The light keeps its own, where a SurfaceLight can still face the box.
        let light = with.iter().position(|h| h[0] == "Light").expect("no Light holder");
        assert_eq!((with[light][14].clone(), numbers(&with[light][3])), (json!([["PointLight"]]), numbers(&rows[0][3])));
        assert_eq!(extra["instead"], json!([signed.clone()]));

        // A shape that isn't closed: its parts, invisible, collide instead.
        let mut open = box_mesh([8.0, 2.0, 2.0]);
        open.triangles.drain(4..6); // its bottom
        let leaky = UnionAsset { mesh: Some(std::sync::Arc::new(open)), ..asset(vec![hole.clone()]) };
        let rows = expand_union(&union_row(), &union, &HashMap::from([("1".to_string(), leaky)])).unwrap();
        let with = rows[0][11][7]["with"].as_array().unwrap();
        assert_eq!((with[0][6].clone(), with[0][8].clone(), with[0][10].clone()), (json!(1), json!(true), json!("Ball")));

        // Boxes from its collision shape collide instead, when it has them.
        union.stand_ins = vec![json!(["Collider"])];
        let rows = expand_union(&union_row(), &union, &assets).unwrap();
        assert_eq!(rows[0][11][7]["with"][0], json!(["Collider"]));

        // A nested union with nothing to rebuild it from counts too.
        let mut nested = part(0.0, [1.0, 1.0, 1.0], "Block");
        nested.nested = Some((Nested::Missing, [1.0, 1.0, 1.0]));
        let mut boxed = asset(vec![]);
        boxed.parts.push(nested);
        let rows = expand_union(&union_row(), &union, &HashMap::from([("1".to_string(), boxed)])).unwrap();
        assert_eq!(rows[0][11][7]["whole"], json!(true));
    }

    #[test]
    fn negates_kept_in_an_asset_of_their_own_cut_their_real_shape() {
        // A wall 10 x 10 x 1 with a negated cylinder 6 across through it (its
        // length, local X, along the wall's Z), the cylinder in asset 2.
        let cf = |r: [i32; 9]| {
            let names = ["R00", "R01", "R02", "R10", "R11", "R12", "R20", "R21", "R22"];
            let r: String = names.iter().zip(r).map(|(n, v)| format!("<{n}>{v}</{n}>")).collect();
            format!(r#"<CoordinateFrame name="CFrame"><X>0</X><Y>0</Y><Z>0</Z>{r}</CoordinateFrame>"#)
        };
        let v3 = |name: &str, v: [f64; 3]| format!(r#"<Vector3 name="{name}"><X>{}</X><Y>{}</Y><Z>{}</Z></Vector3>"#, v[0], v[1], v[2]);
        let child = format!(
            r#"<roblox version="4">
<Item class="Part" referent="W"><Properties>{}{}</Properties></Item>
<Item class="NegateOperation" referent="N"><Properties>{}{}{}<Content name="AssetId"><url>rbxassetid://2</url></Content></Properties></Item>
</roblox>"#,
            cf([1, 0, 0, 0, 1, 0, 0, 0, 1]),
            v3("size", [10.0, 10.0, 1.0]),
            cf([0, 0, -1, 0, 1, 0, 1, 0, 0]),
            v3("size", [1.2, 6.0, 6.0]),
            v3("InitialSize", [1.2, 6.0, 6.0]),
        );
        let wall = parse_child_data(child.as_bytes(), 0).unwrap();
        assert_eq!(wall.nested_ids(), vec!["2".to_string()]);
        let cylinder = UnionAsset { parts: vec![part(0.0, [1.2, 6.0, 6.0], "Cylinder")], ..Default::default() };
        let union = UnionRef { row: 0, asset_id: "1".into(), initial_size: [10.0, 10.0, 1.0], use_part_color: false, stand_ins: Vec::new() };
        let mut row = union_row();
        row[2] = json!([0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1]);
        row[3] = json!([10, 10, 1]);
        let solid = |shape: &str| {
            let r = [0.0, 0.0, 0.0, 0.0, 0.0, -1.0, 0.0, 1.0, 0.0, 1.0, 0.0, 0.0];
            Solid::new(&r, [1.2, 6.0, 6.0], "Part", shape, &J::Bool(false))
        };
        let whole = json!(["Wall", "Part", [0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1], [10, 10, 1], [1, 0, 0], "Neon", 0, 0, true, true, "Block", false, [], [], [], 0, []]);

        // Cut as a cylinder: nothing left in the round hole, but the corners
        // of its box stay.
        let assets = HashMap::from([("1".to_string(), wall.clone()), ("2".to_string(), cylinder)]);
        let rows = expand_union(&row, &union, &assets).unwrap();
        // (Not the part holding the union's lights.)
        let rows: Vec<J> = rows.into_iter().filter(|r| r[0] != "Light").collect();
        assert!(rows.len() > 1);
        assert!(crate::slab::left_filled(&whole, &rows, &[solid("Cylinder")]) < 0.5);
        let corners = crate::slab::left_filled(&whole, &rows, &[solid("Block")]);
        assert!(corners > 3.0);

        // Without its asset the cut-out can't be known: not cut as a box.
        let assets = HashMap::from([("1".to_string(), wall)]);
        let rows: Vec<J> = expand_union(&row, &union, &assets).unwrap().into_iter().filter(|r| r[0] != "Light").collect();
        assert!(crate::slab::left_filled(&whole, &rows, &[solid("Block")]) > 20.0);
    }

    /// A negate's own box with four crossing slots at a quarter turn apart,
    /// parameterised so they can be narrow or walkable.
    fn cross_cut(size: [f64; 3], slot_width: f64) -> (UnionPart, UnionAsset) {
        let cf = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        let slot = |a: f64| {
            let (c, s) = (a.cos(), a.sin());
            UnionPart {
                cframe: [0.0, 0.0, 0.0, c, 0.0, s, 0.0, 1.0, 0.0, -s, 0.0, c],
                size: [slot_width, size[1] / 3.0, size[0] * 1.1],
                ..part(0.0, [1.0, 1.0, 1.0], "Block")
            }
        };
        let original = UnionAsset {
            parts: vec![],
            cutouts: [0.0, std::f64::consts::FRAC_PI_4, std::f64::consts::FRAC_PI_2, 3.0 * std::f64::consts::FRAC_PI_4]
                .map(slot)
                .to_vec(),
            ..Default::default()
        };
        let outline = UnionPart { cframe: cf, size, ..part(0.0, [size[0], size[1] / 3.0, size[2]], "Block") };
        (outline, original)
    }

    #[test]
    fn nested_negative_cuts_its_box_less_its_grooves() {
        // A 12x12 plate with a cross-shaped negative union (two slots),
        // negated as a whole: the stored box is the positive.
        let cf = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        let slot = |size: [f64; 3]| UnionPart { cframe: cf, size, ..part(0.0, [1.0, 1.0, 1.0], "Block") };
        let original = UnionAsset { parts: vec![], cutouts: vec![slot([2.0, 1.0, 12.0]), slot([12.0, 1.0, 2.0])], ..Default::default() };
        let outline = UnionPart { cframe: cf, size: [12.0, 3.0, 12.0], ..part(0.0, [12.0, 1.0, 12.0], "Block") };
        let shape = negate_shape(&outline, [12.0, 1.0, 12.0], &original, None).unwrap();
        assert_eq!(shape.len(), 4, "{shape:?}");
        assert!(shape.iter().all(|p| p.complex));
        let area: f64 = shape.iter().map(|p| p.size[0] * p.size[2]).sum();
        assert!((area - 100.0).abs() < 1e-6, "{area}");
        let row = |p: &UnionPart| json!(["Piece", p.class, p.cframe, p.size, [1, 0, 0], "Plastic", 0, 0, true, true, p.shape, p.mesh]);
        let rows: Vec<J> = shape.iter().map(row).collect();
        let outline_row = row(&outline);
        let fill = |cut: &Solid| crate::slab::left_filled(&outline_row, &rows, std::slice::from_ref(cut));
        // The slots themselves are empty; the corners between them are solid.
        for size in [[2.0, 3.0, 12.0], [12.0, 3.0, 2.0]] {
            assert!(fill(&Solid::new(&cf, size, "Part", "Block", &J::Bool(false))) < 0.5);
        }
        let mut corner_cf = cf;
        corner_cf[..3].copy_from_slice(&[4.0, 0.0, 4.0]);
        assert!(fill(&Solid::new(&corner_cf, [3.0, 3.0, 3.0], "Part", "Block", &J::Bool(false))) > 8.0);

        // Small enough to stay parts: no generated mesh for a simple cut.
        let plate = UnionPart { cframe: cf, size: [10.0, 1.0, 10.0], ..part(0.0, [10.0, 1.0, 10.0], "Block") };
        let assets = HashMap::from([("1".to_string(), UnionAsset { parts: vec![plate], cutouts: shape, ..Default::default() })]);
        let union = UnionRef { row: 0, asset_id: "1".into(), initial_size: [10.0, 1.0, 10.0], ..union_row_ref() };
        let mut row = union_row();
        row[2] = json!(cf);
        row[3] = json!([10.0, 1.0, 10.0]);
        row[14] = json!([]);
        let rows = expand_union(&row, &union, &assets).unwrap();
        assert!(rows.iter().all(|r| r[11].get(7).is_none()), "{rows:?}");
        let volume: f64 = rows.iter().map(|r| r[3][0].as_f64().unwrap() * r[3][1].as_f64().unwrap() * r[3][2].as_f64().unwrap()).sum();
        assert!((volume - 36.0).abs() < 1e-6, "{volume}");
    }

    fn union_row_ref() -> UnionRef {
        UnionRef { row: 0, asset_id: "1".into(), initial_size: [8.0, 2.0, 2.0], use_part_color: false, stand_ins: Vec::new() }
    }

    #[test]
    fn complex_nested_negative_uses_one_mesh_not_dozens_of_parts() {
        // Four rotated slots make dozens of wedges when carved. Without a
        // generated mesh the plate would need as many parts; the mesh is one
        // part with the same place and box.
        let initial = [12.0, 1.0, 12.0];
        let (outline, original) = cross_cut([12.0, 3.0, 12.0], 1.2);
        let shape = negate_shape(&outline, initial, &original, None).unwrap();
        assert!(shape.len() > 24, "{} pieces", shape.len());
        let plate = UnionPart { cframe: outline.cframe, size: [10.0, 0.7, 10.0], ..part(0.0, [10.0, 0.7, 10.0], "Block") };
        let assets = HashMap::from([("1".to_string(), UnionAsset { parts: vec![plate], cutouts: shape, ..Default::default() })]);
        let union = UnionRef { row: 0, asset_id: "1".into(), initial_size: [10.0, 0.7, 10.0], use_part_color: false, stand_ins: Vec::new() };
        let mut row = union_row();
        row[2] = json!(outline.cframe);
        row[3] = json!([10.0, 0.7, 10.0]);
        row[14] = json!([]);
        let rows = expand_union(&row, &union, &assets).unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        let mesh = &rows[0][11];
        assert_eq!(rows[0][1], json!("Part"));
        assert_eq!(mesh[0], json!("SpecialMesh"));
        assert_eq!(mesh[1], json!("FileMesh"));
        assert!(mesh[7]["gltf"].as_str().is_some_and(|s| s.contains("POSITION")));
        // Upload failure loads carved pieces, not the uncarved box: the
        // visible fallback keeps the grooves and their collision.
        let instead = mesh[7]["instead"].as_array().unwrap();
        assert!(instead.len() > 1, "fallback must not be one filled box");
        let mut corner_cf = outline.cframe;
        corner_cf[..3].copy_from_slice(&[4.5, 0.0, 0.9]);
        let corner = Solid::new(&corner_cf, [0.6, 2.0, 0.6], "Part", "Block", &J::Bool(false));
        assert!(crate::slab::left_filled(&row, instead, std::slice::from_ref(&corner)) < 1.0,
            "fallback lost the carved grooves");
        assert_eq!(rows[0][2], row[2]);
        assert_eq!(rows[0][3], row[3]);
        // The crossing slots are narrow: the mesh keeps collision like the
        // original part, so one mesh replaces the many-piece expansion.
        assert_eq!(rows[0][8], json!(true));
        assert!(mesh[7].get("with").is_none());
        assert_eq!(mesh[5].as_array().unwrap().len(), 3);
    }

    #[test]
    fn walkable_nested_cut_keeps_collision_with_stand_ins() {
        // A nested-negative cut-out that is complex to apply and leaves a
        // walkable opening: the mesh cannot collide as its whole box.
        let cf = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        let mut pieces = Vec::new();
        let mut door = part(0.0, [6.0, 3.0, 6.0], "Block");
        let (dc, ds) = (0.1f64.cos(), 0.1f64.sin());
        door.cframe = [0.0, 0.0, 0.0, dc, 0.0, ds, 0.0, 1.0, 0.0, -ds, 0.0, dc];
        door.complex = true;
        pieces.push(door);
        for i in 0..4 {
            let mut notch = part(0.0, [0.6, 3.0, 1.2], "Block");
            let a = (i as f64 + 0.5) * 0.26;
            let (c, s) = (a.cos(), a.sin());
            let (x, z) = (5.0 * c, 5.0 * s);
            notch.cframe = [x, 0.0, z, c, 0.0, s, 0.0, 1.0, 0.0, -s, 0.0, c];
            notch.complex = true;
            pieces.push(notch);
        }
        let plate = UnionPart { cframe: cf, size: [14.0, 1.0, 14.0], ..part(0.0, [14.0, 1.0, 14.0], "Block") };
        let assets = HashMap::from([("1".to_string(), UnionAsset { parts: vec![plate], cutouts: pieces, ..Default::default() })]);
        let union = UnionRef { row: 0, asset_id: "1".into(), initial_size: [14.0, 1.0, 14.0], ..union_row_ref() };
        let mut row = union_row();
        row[2] = json!(cf);
        row[3] = json!([14.0, 1.0, 14.0]);
        row[14] = json!([]);
        let rows = expand_union(&row, &union, &assets).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][8], json!(false));
        let with = rows[0][11][7]["with"].as_array().unwrap();
        assert!(!with.is_empty() && with.iter().all(|c| c[8] == json!(true) && c[6] == json!(1)));
    }

    #[test]
    fn unknown_nested_assets_are_never_cut_as_their_box() {
        let cf = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        let (_, mut original) = cross_cut([12.0, 3.0, 12.0], 1.2);
        original.cutouts[0].nested = Some((Nested::Missing, [1.2, 1.0, 13.2]));
        assert!(negate_shape(&UnionPart { cframe: cf, size: [12.0, 1.0, 12.0], ..part(0.0, [12.0, 1.0, 12.0], "Block") },
            [12.0, 1.0, 12.0], &original, None).is_none());
        // A cut-out in another asset that can't be fetched: keep the part
        // filled, don't turn the missing union into an over-broad cut.
        let mut asset = UnionAsset::default();
        let mut cut = part(0.0, [4.0, 1.0, 4.0], "Block");
        cut.cframe = cf;
        cut.nested = Some((Nested::Asset("missing".into()), [4.0, 1.0, 4.0]));
        asset.cutouts.push(cut);
        asset.parts.push(UnionPart { cframe: cf, size: [10.0, 1.0, 10.0], ..part(0.0, [10.0, 1.0, 10.0], "Block") });
        let union = UnionRef { row: 0, asset_id: "1".into(), initial_size: [10.0, 1.0, 10.0], ..union_row_ref() };
        let mut row = union_row();
        row[2] = json!(cf);
        row[3] = json!([10.0, 1.0, 10.0]);
        let assets = HashMap::from([("1".to_string(), asset)]);
        let rows = expand_union(&row, &union, &assets).unwrap();
        assert!(!rows.is_empty());
        // No meshed part from an unknown shape.
        assert!(rows.iter().all(|r| r[11].get(7).is_none()));
    }

    #[test]
    fn nested_negative_in_another_asset_is_resolved_or_dropped() {
        // A negate's original can live in a separate asset. The shape is
        // taken from that asset when it's available, never from its box.
        let (_, original) = cross_cut([12.0, 3.0, 12.0], 1.2);
        let cf = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        let mut cut = part(0.0, [12.0, 3.0, 12.0], "Block");
        cut.cframe = cf;
        cut.nested = Some((Nested::Asset("2".into()), [12.0, 1.0, 12.0]));
        let assets = HashMap::from([("2".to_string(), original)]);
        let row = UnionPart { cframe: cf, size: [12.0, 3.0, 12.0], ..part(0.0, [12.0, 1.0, 12.0], "Block") };
        let shape = negate_shape(&row, [12.0, 1.0, 12.0], &UnionAsset { parts: vec![cut.clone()], ..Default::default() }, Some(&assets));
        assert!(shape.is_none(), "a positive nested union is not a nested-negative cut");
        // The asset resolves through the negate's own ChildData at parse time;
        // when it is missing the cut-out is dropped instead of guessed.
        let mut asset_cut = UnionAsset { parts: vec![], cutouts: Vec::new(), ..Default::default() };
        asset_cut.cutouts = assets["2"].cutouts.clone();
        let resolved = negate_shape(&row, [12.0, 1.0, 12.0], &asset_cut, Some(&assets)).unwrap();
        assert!(resolved.len() > 1 && resolved.iter().all(|p| p.complex));
        let missing = UnionRef { row: 0, asset_id: "1".into(), initial_size: [12.0, 1.0, 12.0], ..union_row_ref() };
        let mut missing_asset = UnionAsset::default();
        let mut unknown = cut;
        unknown.nested = Some((Nested::Asset("absent".into()), [12.0, 1.0, 12.0]));
        missing_asset.cutouts.push(unknown);
        missing_asset.parts.push(UnionPart { cframe: cf, size: [10.0, 1.0, 10.0], ..part(0.0, [10.0, 1.0, 10.0], "Block") });
        let mut map = HashMap::new();
        map.insert("1".to_string(), missing_asset);
        let mut urow = union_row();
        urow[2] = json!(cf);
        urow[3] = json!([10.0, 1.0, 10.0]);
        urow[14] = json!([]);
        let rows = expand_union(&urow, &missing, &map).unwrap();
        assert!(rows.iter().all(|r| r[11].get(7).is_none()), "unknown asset must not produce a mesh cut");
    }

    #[test]
    fn nested_negative_carve_is_bounded() {
        // A shape the carver can't represent (no through cut along any axis)
        // is rejected rather than expanding without bound or over-cutting.
        let cf = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        let mut child = part(0.0, [2.0, 2.0, 2.0], "Block");
        child.cframe = cf;
        child.class = "WedgePart".into();
        let original = UnionAsset { parts: vec![], cutouts: vec![child], ..Default::default() };
        let outline = UnionPart { cframe: cf, size: [12.0, 1.0, 12.0], ..part(0.0, [12.0, 1.0, 12.0], "Block") };
        assert!(negate_shape(&outline, [12.0, 1.0, 12.0], &original, None).is_none());
    }

    #[test]
    fn walkable_mesh_fallback_keeps_the_opening() {
        // An upload failure must not turn a walkable mesh back into one
        // colliding box: the fallback is the carved pieces themselves.
        let cf = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        let mut door = part(0.0, [6.0, 3.0, 6.0], "Block");
        door.cframe = cf;
        door.complex = true;
        let mut notch = part(0.0, [0.6, 3.0, 1.2], "Block");
        let k = std::f64::consts::FRAC_1_SQRT_2;
        notch.cframe = [4.0, 0.0, 4.0, k, 0.0, k, 0.0, 1.0, 0.0, -k, 0.0, k];
        notch.complex = true;
        let plate = UnionPart { cframe: cf, size: [14.0, 1.0, 14.0], ..part(0.0, [14.0, 1.0, 14.0], "Block") };
        let assets = HashMap::from([("1".to_string(), UnionAsset {
            parts: vec![plate], cutouts: vec![door, notch], ..Default::default()
        })]);
        let union = UnionRef { row: 0, asset_id: "1".into(), initial_size: [14.0, 1.0, 14.0], ..union_row_ref() };
        let mut row = union_row();
        row[2] = json!(cf);
        row[3] = json!([14.0, 1.0, 14.0]);
        row[14] = json!([]);
        let rows = expand_union(&row, &union, &assets).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][8], json!(false));
        let mesh = &rows[0][11];
        let instead = mesh[7]["instead"].as_array().unwrap();
        let hole = Solid::new(&cf, [3.0, 2.0, 3.0], "Part", "Block", &J::Bool(false));
        assert!(crate::slab::left_filled(&row, instead, std::slice::from_ref(&hole)) < 1.0,
            "fallback refilled the walkable opening");
        assert!(instead.iter().any(|r| r[8] == json!(true)), "fallback should still be solid where the shape is");
    }

    #[test]
    fn cyclic_nested_negates_are_rejected() {
        // Two assets whose negates point at each other must stop, not recurse
        // until the stack runs out.
        let cf = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        let mut cut = part(0.0, [4.0, 1.0, 4.0], "Block");
        cut.cframe = cf;
        let mut a = UnionAsset::default();
        let mut b = UnionAsset::default();
        let mut to_b = cut.clone();
        to_b.nested = Some((Nested::Asset("b".into()), [4.0, 1.0, 4.0]));
        let mut to_a = cut;
        to_a.nested = Some((Nested::Asset("a".into()), [4.0, 1.0, 4.0]));
        a.cutouts.push(to_b);
        b.cutouts.push(to_a);
        let assets = HashMap::from([("a".to_string(), a.clone()), ("b".to_string(), b)]);
        let shape = negate_shape(&UnionPart { cframe: cf, size: [4.0, 1.0, 4.0], ..part(0.0, [4.0, 1.0, 4.0], "Block") },
            [4.0, 1.0, 4.0], &a, Some(&assets));
        assert!(shape.is_none(), "a cycle must not be cut as a box");

        // A chain longer than the depth bound is rejected too.
        let mut assets = HashMap::new();
        for i in 0..MAX_NEGATE_DEPTH + 3 {
            let mut asset = UnionAsset::default();
            let mut child = part(0.0, [4.0, 1.0, 4.0], "Block");
            child.cframe = cf;
            child.nested = Some((Nested::Asset(format!("n{}", i + 1)), [4.0, 1.0, 4.0]));
            asset.cutouts.push(child);
            assets.insert(format!("n{i}"), asset);
        }
        let shape = negate_shape(&UnionPart { cframe: cf, size: [4.0, 1.0, 4.0], ..part(0.0, [4.0, 1.0, 4.0], "Block") },
            [4.0, 1.0, 4.0], &assets["n0"], Some(&assets));
        assert!(shape.is_none(), "deep chain exceeded the bound");
    }

    #[test]
    fn sibling_negates_sharing_an_asset_are_not_a_cycle() {
        let cf = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        // The parent original holds only negates; both siblings use asset
        // "2", which is a plain block (not a cycle). A path-local cycle
        // check must resolve both, not reject the second as a repeat.
        let sibling = |x: f64| {
            let mut p = part(x, [2.0, 1.0, 2.0], "Block");
            p.nested = Some((Nested::Asset("2".into()), [2.0, 1.0, 2.0]));
            p
        };
        let original = UnionAsset { parts: vec![], cutouts: vec![sibling(-2.5), sibling(2.5)], ..Default::default() };
        let shared = UnionAsset { parts: vec![part(0.0, [2.0, 1.0, 2.0], "Block")], ..Default::default() };
        let assets = HashMap::from([("2".to_string(), shared)]);
        let outline = UnionPart { cframe: cf, size: [12.0, 1.0, 12.0], ..part(0.0, [12.0, 1.0, 12.0], "Block") };
        let shape = negate_shape(&outline, [12.0, 1.0, 12.0], &original, Some(&assets))
            .expect("two siblings using the same asset must both resolve");
        assert!(shape.len() > 1, "{shape:?}");
        let row: J = json!(["Negate", "Part", cf, [12.0, 1.0, 12.0], [1, 0, 0], "Plastic", 0, 0, true, true, "Block", false]);
        let rows: Vec<J> = shape.iter().map(|p| json!(["Piece", p.class, p.cframe, p.size, [1, 0, 0], "Plastic", 0, 0, true, true, p.shape, p.mesh])).collect();
        let filled = |x: f64| {
            let mut probe = cf;
            probe[0] = x;
            crate::slab::left_filled(&row, &rows, std::slice::from_ref(&Solid::new(&probe, [2.0, 2.0, 2.0], "Part", "Block", &J::Bool(false))))
        };
        assert!(filled(-2.5) < 0.5 && filled(2.5) < 0.5, "both sibling cuts must be empty");
        assert!(filled(0.0) > 3.0, "the solid between them must remain");

        // A real cycle through a sibling still stops. "root" has two
        // siblings pointing at "a"; "a" points back at "root".
        let mut root_cuts = vec![sibling(-2.5), sibling(2.5)];
        for c in &mut root_cuts {
            c.nested = Some((Nested::Asset("a".into()), [2.0, 1.0, 2.0]));
        }
        let root = UnionAsset { cutouts: root_cuts, ..Default::default() };
        let mut a_cuts = vec![sibling(0.0)];
        a_cuts[0].nested = Some((Nested::Asset("root".into()), [2.0, 1.0, 2.0]));
        let a = UnionAsset { cutouts: a_cuts, ..Default::default() };
        let assets = HashMap::from([("root".to_string(), root.clone()), ("a".to_string(), a)]);
        assert!(negate_shape(&outline, [12.0, 1.0, 12.0], &root, Some(&assets)).is_none());
    }

    #[test]
    fn too_many_nested_negatives_are_rejected() {
        let cf = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        let mut original = UnionAsset::default();
        for i in 0..300 {
            let mut cut = part(-5.0 + i as f64 * 0.03, [0.2, 1.0, 0.2], "Block");
            cut.cframe = cf;
            original.cutouts.push(cut);
        }
        let outline = UnionPart { cframe: cf, size: [12.0, 1.0, 12.0], ..part(0.0, [12.0, 1.0, 12.0], "Block") };
        assert!(negate_shape(&outline, [12.0, 1.0, 12.0], &original, None).is_none());
    }

    #[test]
    fn dense_aligned_cuts_stay_bounded() {
        // A pathological number of aligned cuts must not build a 512^3 grid.
        let cf = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        let wall = json!(["Wall", "Part", cf, [100.0, 1.0, 100.0], [1, 0, 0], "Plastic", 0, 0,
            true, true, "Block", false, [], [], [], 0, []]);
        let cuts: Vec<Solid> = (0..256)
            .map(|i| {
                let mut c = cf;
                c[0] = -49.0 + i as f64 * 0.38;
                Solid::new(&c, [0.2, 3.0, 100.0], "Part", "Block", &J::Bool(false))
            })
            .collect();
        let pieces = carve(&wall, &cuts);
        assert!(pieces.len() <= 257, "{}", pieces.len());
    }

    #[test]
    fn one_row_carve_is_not_treated_as_a_mesh_bailout() {
        // A cut that clips one edge leaves a single, changed row: that is a
        // successful carve, not a reason to replace it with a mesh.
        let cf = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        let mut cut = part(4.0, [4.0, 3.0, 20.0], "Block");
        cut.cframe = cf;
        cut.complex = true;
        let plate = UnionPart { cframe: cf, size: [10.0, 1.0, 10.0], ..part(0.0, [10.0, 1.0, 10.0], "Block") };
        let assets = HashMap::from([("1".to_string(), UnionAsset {
            parts: vec![plate], cutouts: vec![cut], ..Default::default()
        })]);
        let union = UnionRef { row: 0, asset_id: "1".into(), initial_size: [10.0, 1.0, 10.0], ..union_row_ref() };
        let mut row = union_row();
        row[2] = json!(cf);
        row[3] = json!([10.0, 1.0, 10.0]);
        row[14] = json!([]);
        let rows = expand_union(&row, &union, &assets).unwrap();
        assert!(rows.len() <= 2, "{rows:?}");
        assert!(rows.iter().all(|r| r[11].get(7).is_none()), "one-piece carve was meshed");
        assert!(rows[0][3][0].as_f64().unwrap() < 8.0, "edge cut was not applied");
    }

    #[test]
    fn small_hollow_unions_collide_as_their_shape() {
        // A doorway 4 x 4 x 1: two pillars under a lintel, too hollow to
        // collide as its box.
        let mut mesh = crate::csg::CsgMesh::default();
        for (lo, hi) in [([-2.0, -2.0, -0.5], [-1.0, 1.0, 0.5]), ([1.0, -2.0, -0.5], [2.0, 1.0, 0.5]), ([-2.0, 1.0, -0.5], [2.0, 2.0, 0.5])] {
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
        let asset = UnionAsset { parts: vec![part(0.0, [4.0, 4.0, 1.0], "Block")], mesh: Some(std::sync::Arc::new(mesh)), ..Default::default() };
        let assets = HashMap::from([("1".to_string(), asset)]);
        let union = UnionRef { row: 0, asset_id: "1".into(), initial_size: [4.0, 4.0, 1.0], use_part_color: false, stand_ins: Vec::new() };
        let mut row = union_row();
        row[3] = json!([4, 4, 1]);
        // A sign on its front (covered flat by the pillars and lintel) is
        // kept; one with no face is dropped.
        let sign = |face: &str| json!(["Decal", "Sign", "rbxassetid://1", face, 0, [1, 1, 1], 2, 2, 0, 0]);
        row[12] = json!([sign("Front"), ["Decal"]]);
        let rows = expand_union(&row, &union, &assets).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][8], json!(false));
        let with = rows[0][11][7]["with"].as_array().unwrap();
        let colliders: Vec<&J> = with.iter().filter(|c| c[0] == "Collider").collect();
        assert!(!colliders.is_empty() && colliders.iter().all(|c| c[8] == json!(true)));
        assert!(with.iter().any(|c| c[0] == "Decals" && c[12] == json!([sign("Front")])));
        // Not colliding at all: nothing stands in.
        row[8] = json!(false);
        let rows = expand_union(&row, &union, &assets).unwrap();
        assert_eq!(rows.len(), 1);
        let with = rows[0][11][7]["with"].as_array().unwrap();
        assert!(with.iter().all(|c| c[0] != "Collider"));
    }

    /// A doorway 4 wide, 4 tall and 1 deep: two thin pillars under a lintel.
    /// Its Front and Back are only ~45% covered (the opening) while its Top
    /// and Right are fully covered, so a decal on Front would float off the
    /// shape and one on Top sits on it.
    fn doorway_mesh() -> crate::csg::CsgMesh {
        pieces_mesh(&[
            ([-2.0, -2.0, -0.5], [-1.8, 2.0, 0.5]),
            ([1.8, -2.0, -0.5], [2.0, 2.0, 0.5]),
            ([-2.0, 0.6, -0.5], [2.0, 2.0, 0.5]),
        ])
    }

    /// A union that loads as its shape (`mesh`), with `decals` on its box:
    /// its one row and the issue counters the expansion reported.
    fn shaped_with_decals(mesh: crate::csg::CsgMesh, size: [f64; 3], decals: Vec<J>) -> (J, BTreeMap<String, usize>) {
        let asset = UnionAsset { parts: vec![part(0.0, size, "Block")], mesh: Some(std::sync::Arc::new(mesh)), ..Default::default() };
        let assets = HashMap::from([("1".to_string(), asset)]);
        let union = UnionRef { row: 0, asset_id: "1".into(), initial_size: size, use_part_color: false, stand_ins: Vec::new() };
        let mut row = union_row();
        row[2] = json!([0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1]);
        row[3] = json!(size.to_vec());
        row[12] = json!(decals);
        let mut issues = UnionIssues::default();
        let rows = expand_union_with_issues(&row, &union, &assets, &mut issues).unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        (rows.into_iter().next().unwrap(), issues.counts())
    }

    #[test]
    fn a_decal_the_shape_does_not_cover_flat_is_held_at_the_union_box() {
        // A doorway: Front only ~45% covered, so a decal on it would float
        // off the shape; Top and Right are fully covered.
        let cover = crate::csg::flat_faces(&doorway_mesh());
        assert!(cover[0] >= DECAL_COVER && cover[2] >= DECAL_COVER, "{cover:?}");
        assert!(cover[5] < DECAL_COVER, "{cover:?}");
        let sign = |face: &str| json!(["Decal", "Sign", "rbxassetid://1", face, 0, [1, 1, 1], 2, 2, 0, 0]);
        let (row, counts) = shaped_with_decals(doorway_mesh(), [4.0, 4.0, 1.0], vec![sign("Front")]);
        // The mesh itself carries no decal: on a FileMesh it would wrap over
        // the whole shape. It rides a holder at the union's box instead.
        assert_eq!(row[12], json!([]), "mesh kept the decal");
        let holders: Vec<&J> = row[11][7]["with"].as_array().into_iter().flatten().collect();
        let holder = holders.iter().copied().find(|h| h[0] == "Decals").expect("no Decals holder");
        // Held at the union's box, invisible, non-colliding, no shadow.
        assert_eq!((&holder[12], &holder[2], &holder[3], &holder[6], &holder[8], &holder[9]), (
            &json!([sign("Front")]),
            &json!([0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]),
            &json!([4.0, 4.0, 1.0]),
            &json!(1),
            &json!(false),
            &json!(false),
        ));
        // Part + plain shape only, and it loads with the mesh.
        assert_eq!((&holder[1], &holder[10], &holder[11]), (&json!("Part"), &json!("Block"), &json!(false)));
        // The union put one decal on Front and the holder has it: one held
        // (the union row and its first part can both carry it, and a holder
        // takes each decal once).
        assert_eq!(counts.get("union_decals_held"), Some(&1), "{counts:?}");
        // A face that is not a box face cannot be placed anywhere and is lost.
        let (_, counts) = shaped_with_decals(doorway_mesh(), [4.0, 4.0, 1.0], vec![json!(["Decal", "Sign", "rbxassetid://1", "Sideways", 0, [1, 1, 1], 2, 2, 0, 0])]);
        assert_eq!(counts.get("union_decals_dropped"), Some(&1), "{counts:?}");
    }

    #[test]
    fn a_decal_the_shape_covers_flat_stays_on_the_mesh() {
        // The doorway's Top is fully covered: a decal on it sits on the
        // shape, so it is held (on the box, where its face matches) and none
        // of it is lost.
        let cover = crate::csg::flat_faces(&doorway_mesh());
        assert!(cover[0] >= DECAL_COVER, "{cover:?}");
        let sign = |face: &str| json!(["Decal", "Sign", "rbxassetid://1", face, 0, [1, 1, 1], 2, 2, 0, 0]);
        let (row, counts) = shaped_with_decals(doorway_mesh(), [4.0, 4.0, 1.0], vec![sign("Top")]);
        // Never left on the FileMesh, which would wrap it over the whole shape.
        assert_eq!(row[12], json!([]));
        let with = row[11][7]["with"].as_array().expect("shape has no `with`");
        let holder = with.iter().find(|h| h[0] == "Decals").expect("no Decals holder");
        assert_eq!((&holder[12], &holder[3]), (&json!([sign("Top")]), &json!([4.0, 4.0, 1.0])));
        // Nothing lost.
        assert_eq!(counts.get("union_decals_held"), Some(&1), "{counts:?}");
        assert!(!counts.contains_key("union_decals_dropped"), "{counts:?}");
    }

    /// XML for a wall with a negate whose *inner* `ChildData` is a union
    /// pointing at `asset_id`, not an AssetId on the negate itself. This is
    /// the shape the older negate-eager-resolution path lost.
    fn negate_with_embedded_nested_asset(asset_id: &str) -> String {
        let cf = |r: [i32; 9]| {
            let names = ["R00", "R01", "R02", "R10", "R11", "R12", "R20", "R21", "R22"];
            let r: String = names.iter().zip(r).map(|(n, v)| format!("<{n}>{v}</{n}>")).collect();
            format!(r#"<CoordinateFrame name="CFrame"><X>0</X><Y>0</Y><Z>0</Z>{r}</CoordinateFrame>"#)
        };
        let v3 = |name: &str, v: [f64; 3]| format!(r#"<Vector3 name="{name}"><X>{}</X><Y>{}</Y><Z>{}</Z></Vector3>"#, v[0], v[1], v[2]);
        let escape = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
        let inner = format!(
            r#"<roblox version="4">
<Item class="UnionOperation" referent="C"><Properties>{}{}{}<Content name="AssetId"><url>rbxassetid://{asset_id}</url></Content></Properties></Item>
</roblox>"#,
            cf([1, 0, 0, 0, 1, 0, 0, 0, 1]),
            v3("Size", [1.2, 6.0, 6.0]),
            v3("InitialSize", [1.2, 6.0, 6.0]),
        );
        format!(
            r#"<roblox version="4">
<Item class="Part" referent="W"><Properties>{}{}</Properties></Item>
<Item class="NegateOperation" referent="N"><Properties>{}{}{}<string name="ChildData">{}</string></Properties></Item>
</roblox>"#,
            cf([1, 0, 0, 0, 1, 0, 0, 0, 1]),
            v3("size", [10.0, 10.0, 1.0]),
            cf([0, 0, -1, 0, 1, 0, 1, 0, 0]),
            v3("size", [1.2, 6.0, 6.0]),
            v3("InitialSize", [1.2, 6.0, 6.0]),
            escape(&inner),
        )
    }

    #[test]
    fn inline_negate_keeps_its_nested_asset_id_and_resolves_after_fetch() {
        let wall = parse_child_data(negate_with_embedded_nested_asset("2").as_bytes(), 0).unwrap();
        // Discovery: the id survives parsing even though the cut cannot yet
        // be worked out. A previous eager `negate_shape(None)` dropped both.
        assert_eq!(wall.nested_ids(), vec!["2".to_string()]);
        assert_eq!(wall.cutouts.len(), 1);
        assert!(matches!(wall.cutouts[0].nested, Some((Nested::Inline(_), _))));

        let cylinder = UnionAsset { parts: vec![part(0.0, [1.2, 6.0, 6.0], "Cylinder")], ..Default::default() };
        let union = UnionRef { row: 0, asset_id: "1".into(), initial_size: [10.0, 10.0, 1.0], use_part_color: false, stand_ins: Vec::new() };
        let mut row = union_row();
        row[2] = json!([0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1]);
        row[3] = json!([10, 10, 1]);
        let solid = || Solid::new(&[0.0, 0.0, 0.0, 0.0, 0.0, -1.0, 0.0, 1.0, 0.0, 1.0, 0.0, 0.0], [1.2, 6.0, 6.0], "Part", "Cylinder", &J::Bool(false));
        let whole = json!(["Wall", "Part", [0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1], [10, 10, 1], [1, 0, 0], "Neon", 0, 0, true, true, "Block", false, [], [], [], 0, []]);

        // Before the fetch, the cut is unknown: the wall stays filled, but
        // the id is already available for the fetch rounds.
        let pending = HashMap::from([("1".to_string(), wall.clone())]);
        let rows: Vec<J> = expand_union(&row, &union, &pending).unwrap().into_iter().filter(|r| r[0] != "Light").collect();
        assert!(crate::slab::left_filled(&whole, &rows, &[solid()]) > 20.0);

        // After the fetch, the deferred negate resolves through the asset and
        // cuts its real (round) shape, not its box.
        let assets = HashMap::from([("1".to_string(), wall), ("2".to_string(), cylinder)]);
        let rows: Vec<J> = expand_union(&row, &union, &assets).unwrap().into_iter().filter(|r| r[0] != "Light").collect();
        assert!(rows.len() > 1, "{rows:?}");
        assert!(crate::slab::left_filled(&whole, &rows, &[solid()]) < 0.5);
        // The corners of its box are still there.
        let corner = Solid::new(&[0.0, 0.0, 0.0, 0.0, 0.0, -1.0, 0.0, 1.0, 0.0, 1.0, 0.0, 0.0], [1.2, 6.0, 6.0], "Part", "Block", &J::Bool(false));
        assert!(crate::slab::left_filled(&whole, &rows, &[corner]) > 3.0);
    }

    #[test]
    fn discovered_ids_are_deduped_and_depth_bounded() {
        // A repeated id is queued once.
        let nested = |id: &str| {
            let mut p = part(0.0, [1.0, 1.0, 1.0], "Block");
            p.nested = Some((Nested::Asset(id.into()), [1.0, 1.0, 1.0]));
            p
        };
        let asset = UnionAsset { parts: vec![nested("7"), nested("7"), nested("8")], ..Default::default() };
        assert_eq!(asset.nested_ids(), vec!["7".to_string(), "8".to_string()]);

        // A chain deeper than the bound stops instead of recursing forever.
        let mut deep = UnionAsset {
            parts: vec![nested("9")],
            ..Default::default()
        };
        for _ in 0..MAX_NESTED_ID_DEPTH + 4 {
            let mut p = part(0.0, [1.0, 1.0, 1.0], "Block");
            p.nested = Some((Nested::Inline(deep), [1.0, 1.0, 1.0]));
            deep = UnionAsset { parts: vec![p], ..Default::default() };
        }
        assert!(deep.nested_ids().is_empty());
    }

    /// A wide tree multiplies its cuts at every level: two 256-way levels
    /// would otherwise build tens of thousands of shapes before any carve
    /// budget is consulted. The shared allowance must stop it first.
    #[test]
    fn branching_nested_negates_hit_a_global_budget() {
        let cf = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        let leaf = || UnionPart { cframe: cf, ..part(0.0, [1.0, 1.0, 1.0], "Block") };
        let cut = |nested: Nested| UnionPart { cframe: cf, nested: Some((nested, [1.0, 1.0, 1.0])), ..leaf() };
        let c = UnionAsset { parts: (0..MAX_NEGATE_PIECES).map(|_| leaf()).collect(), ..Default::default() };
        let b = UnionAsset { cutouts: (0..MAX_NEGATE_PIECES).map(|_| cut(Nested::Inline(c.clone()))).collect(), ..Default::default() };
        let a = UnionAsset { cutouts: (0..MAX_NEGATE_PIECES).map(|_| cut(Nested::Asset("b".into()))).collect(), ..Default::default() };
        let assets = HashMap::from([("b".to_string(), b)]);
        let outline = UnionPart { cframe: cf, size: [12.0, 1.0, 12.0], ..leaf() };
        assert!(negate_shape(&outline, [12.0, 1.0, 12.0], &a, Some(&assets)).is_none());
    }

    /// An all-inline union tree with `branches` children per level: following
    /// every nested union yields `branches.pow(levels)` leaf parts.
    fn wide_inline_tree(branches: usize, levels: usize) -> UnionAsset {
        let mut asset = UnionAsset {
            parts: (0..branches).map(|_| part(0.0, [1.0, 1.0, 1.0], "Block")).collect(),
            ..Default::default()
        };
        for _ in 1..levels {
            let parts = (0..branches)
                .map(|_| {
                    let mut p = part(0.0, [1.0, 1.0, 1.0], "Block");
                    p.class = "UnionOperation".into();
                    p.nested = Some((Nested::Inline(asset.clone()), [1.0, 1.0, 1.0]));
                    p
                })
                .collect();
            asset = UnionAsset { parts, ..Default::default() };
        }
        asset
    }

    #[test]
    fn flatten_charges_the_budget_before_building_parts() {
        let cf = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        let frame = Frame::from_cframe(&cf, &[1.0, 1.0, 1.0], &[1.0, 1.0, 1.0]);
        let outline = UnionPart { cframe: cf, size: [4.0, 1.0, 4.0], ..part(0.0, [4.0, 1.0, 4.0], "Block") };

        // Under budget: all leaves are still built and spent from the same
        // allowance the caller used to charge afterwards, so the result and
        // the total charge are unchanged.
        let small = wide_inline_tree(3, 5); // 243 leaves
        let mut budget = NegateBudget::new();
        let mut out = Vec::new();
        assert!(flatten(&small, frame, None, &mut out, 0, &mut budget));
        assert_eq!((out.len(), budget.pieces), (243, MAX_NEGATE_PIECES - 243));
        assert_eq!(negate_shape(&outline, [4.0, 1.0, 4.0], &small, None).unwrap().len(), 243);

        // Over budget: 729 leaves want to be built, but the allowance runs
        // out at 256 and the other 473 are never materialised. The public
        // entry point still fails closed on the same tree.
        let huge = wide_inline_tree(3, 6); // 729 leaves
        let mut budget = NegateBudget::new();
        let mut out = Vec::new();
        assert!(!flatten(&huge, frame, None, &mut out, 0, &mut budget));
        assert_eq!(out.len(), MAX_NEGATE_PIECES, "parts were built past the allowance");
        assert_eq!(budget.pieces, 0);
        assert!(negate_shape(&outline, [4.0, 1.0, 4.0], &huge, None).is_none());
    }

    #[test]
    fn deep_branching_nested_negates_are_bounded() {
        let cf = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        let mut assets = HashMap::new();
        for i in 0..MAX_NEGATE_DEPTH + 12 {
            let mut cut = part(0.0, [1.0, 1.0, 1.0], "Block");
            cut.cframe = cf;
            cut.nested = Some((Nested::Asset(format!("n{}", i + 1)), [1.0, 1.0, 1.0]));
            assets.insert(format!("n{i}"), UnionAsset { cutouts: vec![cut.clone(), cut], ..Default::default() });
        }
        let outline = UnionPart { cframe: cf, size: [4.0, 1.0, 4.0], ..part(0.0, [4.0, 1.0, 4.0], "Block") };
        assert!(negate_shape(&outline, [4.0, 1.0, 4.0], &assets["n0"], Some(&assets)).is_none());
    }

    #[test]
    fn zero_initial_sizes_fail_closed() {
        let cf = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        let outline = UnionPart { cframe: cf, size: [4.0, 1.0, 4.0], ..part(0.0, [4.0, 1.0, 4.0], "Block") };
        let original = UnionAsset { parts: vec![part(0.0, [1.0, 1.0, 1.0], "Block")], ..Default::default() };
        for bad in [0.0, -1.0] {
            assert!(negate_shape(&outline, [bad, 1.0, 1.0], &original, None).is_none(), "{bad}");
        }
        // A nested union with a zero InitialSize stays a box: no asset id is
        // discovered from it and no zero divisor is ever used to place it.
        let xml = r#"<roblox version="4"><Item class="UnionOperation" referent="U"><Properties>
  <CoordinateFrame name="CFrame"><X>0</X><Y>0</Y><Z>0</Z><R00>1</R00><R01>0</R01><R02>0</R02><R10>0</R10><R11>1</R11><R12>0</R12><R20>0</R20><R21>0</R21><R22>1</R22></CoordinateFrame>
  <Vector3 name="size"><X>4</X><Y>1</Y><Z>4</Z></Vector3>
  <Vector3 name="InitialSize"><X>0</X><Y>1</Y><Z>1</Z></Vector3>
  <Content name="AssetId"><url>rbxassetid://9</url></Content>
</Properties></Item></roblox>"#;
        let asset = parse_child_data(xml.as_bytes(), 0).unwrap();
        assert_eq!(asset.parts.len(), 1);
        assert!(matches!(asset.parts[0].nested, Some((Nested::Missing, _))), "{:?}", asset.parts[0]);
        assert!(asset.nested_ids().is_empty());
    }

    #[test]
    fn nonfinite_initial_sizes_fail_closed() {
        let cf = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        let outline = UnionPart { cframe: cf, size: [4.0, 1.0, 4.0], ..part(0.0, [4.0, 1.0, 4.0], "Block") };
        let original = UnionAsset { parts: vec![part(0.0, [1.0, 1.0, 1.0], "Block")], ..Default::default() };
        for bad in [f64::INFINITY, f64::NEG_INFINITY, f64::NAN] {
            assert!(negate_shape(&outline, [bad, 1.0, 1.0], &original, None).is_none(), "{bad}");
        }
        // A non-finite outline size must not leak NaN into the returned part.
        let bad_outline = UnionPart { size: [f64::INFINITY, 1.0, 1.0], ..outline };
        assert!(negate_shape(&bad_outline, [1.0, 1.0, 1.0], &original, None).is_none());
        // A nested union whose InitialSize parses as infinity stays a box.
        let xml = r#"<roblox version="4"><Item class="UnionOperation" referent="U"><Properties>
  <CoordinateFrame name="CFrame"><X>0</X><Y>0</Y><Z>0</Z><R00>1</R00><R01>0</R01><R02>0</R02><R10>0</R10><R11>1</R11><R12>0</R12><R20>0</R20><R21>0</R21><R22>1</R22></CoordinateFrame>
  <Vector3 name="size"><X>4</X><Y>1</Y><Z>4</Z></Vector3>
  <Vector3 name="InitialSize"><X>1e999</X><Y>1</Y><Z>1</Z></Vector3>
  <Content name="AssetId"><url>rbxassetid://9</url></Content>
</Properties></Item></roblox>"#;
        let asset = parse_child_data(xml.as_bytes(), 0).unwrap();
        assert!(matches!(asset.parts[0].nested, Some((Nested::Missing, _))), "{:?}", asset.parts[0]);
    }

    // ---- nested-CSG issue counters --------------------------------------

    fn issue_union(row: usize) -> UnionRef {
        UnionRef { row, ..union_row_ref() }
    }

    fn issue_asset(parts: Vec<UnionPart>, cutouts: Vec<UnionPart>) -> UnionAsset {
        UnionAsset { parts, cutouts, ..Default::default() }
    }

    #[test]
    fn issue_cycle_is_counted_once_per_union() {
        let cf = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        let mut cut = part(0.0, [4.0, 1.0, 4.0], "Block");
        cut.cframe = cf;
        let to = |id: &str| UnionPart { nested: Some((Nested::Asset(id.into()), [4.0, 1.0, 4.0])), ..cut.clone() };
        let a = issue_asset(vec![], vec![to("b")]);
        let b = issue_asset(vec![], vec![to("a")]);
        let assets = HashMap::from([("1".to_string(), a.clone()), ("a".to_string(), a), ("b".to_string(), b)]);
        let mut issues = UnionIssues::default();
        expand_union_with_issues(&union_row(), &issue_union(0), &assets, &mut issues);
        assert_eq!(issues.counts(), BTreeMap::from([("union_nested_unresolved".to_string(), 1)]));
    }

    #[test]
    fn many_invalid_branches_count_once() {
        let mut asset = UnionAsset::default();
        for _ in 0..8 {
            let mut p = part(0.0, [1.0, 1.0, 1.0], "Block");
            p.class = "UnionOperation".into();
            // An invalid divisor that parsing never saw: the guard in
            // `add_parts` itself must record it, and only once.
            p.nested = Some((Nested::Inline(UnionAsset::default()), [0.0, 1.0, 1.0]));
            asset.parts.push(p);
        }
        let assets = HashMap::from([("1".to_string(), asset)]);
        let mut issues = UnionIssues::default();
        expand_union_with_issues(&union_row(), &issue_union(0), &assets, &mut issues);
        assert_eq!(issues.counts(), BTreeMap::from([("union_nested_invalid_size".to_string(), 1)]));
    }

    #[test]
    fn parse_time_rejections_travel_with_the_asset() {
        let cf = r#"<CoordinateFrame name="CFrame"><X>0</X><Y>0</Y><Z>0</Z><R00>1</R00><R01>0</R01><R02>0</R02><R10>0</R10><R11>1</R11><R12>0</R12><R20>0</R20><R21>0</R21><R22>1</R22></CoordinateFrame>"#;
        let xml = format!(
            r#"<roblox version="4"><Item class="UnionOperation" referent="U"><Properties>
  {cf}
  <Vector3 name="size"><X>4</X><Y>1</Y><Z>4</Z></Vector3>
  <Vector3 name="InitialSize"><X>0</X><Y>1</Y><Z>1</Z></Vector3>
  <Content name="AssetId"><url>rbxassetid://9</url></Content>
</Properties></Item></roblox>"#
        );
        let asset = parse_child_data(xml.as_bytes(), 0).unwrap();
        assert!(asset.issues.contains(&Code::InvalidSize), "{:?}", asset.issues);
        let assets = HashMap::from([("1".to_string(), asset)]);
        let mut issues = UnionIssues::default();
        expand_union_with_issues(&union_row(), &issue_union(0), &assets, &mut issues);
        // One union, one reason, even though the bad size also left it a box.
        assert_eq!(issues.counts().get("union_nested_invalid_size"), Some(&1));
    }

    #[test]
    fn issue_budget_exhaustion_counts_once_even_with_wide_branching() {
        let cf = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        let leaf = || UnionPart { cframe: cf, ..part(0.0, [1.0, 1.0, 1.0], "Block") };
        let cut = |nested: Nested| UnionPart { cframe: cf, nested: Some((nested, [1.0, 1.0, 1.0])), ..leaf() };
        let c = issue_asset((0..MAX_NEGATE_PIECES).map(|_| leaf()).collect(), vec![]);
        let b = issue_asset(vec![], (0..MAX_NEGATE_PIECES).map(|_| cut(Nested::Inline(c.clone()))).collect());
        let a = issue_asset(vec![], (0..MAX_NEGATE_PIECES).map(|_| cut(Nested::Asset("b".into()))).collect());
        let assets = HashMap::from([("1".to_string(), a), ("b".to_string(), b)]);
        let mut issues = UnionIssues::default();
        let started = std::time::Instant::now();
        expand_union_with_issues(&union_row(), &issue_union(0), &assets, &mut issues);
        assert!(started.elapsed() < std::time::Duration::from_secs(2), "the traversal was not bounded");
        assert_eq!(issues.counts(), BTreeMap::from([("union_nested_budget".to_string(), 1)]));
    }

    #[test]
    fn shared_asset_used_by_two_unions_counts_two() {
        let mut cut = part(0.0, [4.0, 1.0, 4.0], "Block");
        cut.nested = Some((Nested::Asset("missing".into()), [4.0, 1.0, 4.0]));
        let assets = HashMap::from([("1".to_string(), issue_asset(vec![], vec![cut]))]);
        let mut issues = UnionIssues::default();
        expand_union_with_issues(&union_row(), &issue_union(0), &assets, &mut issues);
        expand_union_with_issues(&union_row(), &issue_union(1), &assets, &mut issues);
        assert_eq!(issues.counts(), BTreeMap::from([("union_nested_unresolved".to_string(), 2)]));
    }

    #[test]
    fn two_codes_on_one_union_count_once_each() {
        let mut bad = part(0.0, [1.0, 1.0, 1.0], "Block");
        bad.class = "UnionOperation".into();
        bad.nested = Some((Nested::Inline(UnionAsset::default()), [-1.0, 1.0, 1.0]));
        let mut cut = part(0.0, [4.0, 1.0, 4.0], "Block");
        cut.nested = Some((Nested::Asset("absent".into()), [4.0, 1.0, 4.0]));
        let assets = HashMap::from([("1".to_string(), issue_asset(vec![bad], vec![cut]))]);
        let mut issues = UnionIssues::default();
        expand_union_with_issues(&union_row(), &issue_union(0), &assets, &mut issues);
        assert_eq!(issues.counts(), BTreeMap::from([
            ("union_nested_invalid_size".to_string(), 1),
            ("union_nested_unresolved".to_string(), 1),
        ]));
    }

    #[test]
    fn clean_success_has_no_counters() {
        let assets = HashMap::from([("1".to_string(), issue_asset(vec![part(0.0, [1.0, 1.0, 1.0], "Block")], vec![]))]);
        let mut issues = UnionIssues::default();
        assert!(expand_union_with_issues(&union_row(), &issue_union(0), &assets, &mut issues).is_some());
        assert!(issues.is_empty(), "{:?}", issues.counts());
        assert_eq!(issues.counts(), BTreeMap::new());
        assert_eq!(serde_json::to_string(&issues.counts()).unwrap(), "{}");
    }

    #[test]
    fn issue_reports_contain_only_fixed_keys_and_integers() {
        let allowed: BTreeSet<&str> = [Code::Budget, Code::Depth, Code::InvalidSize, Code::Unresolved]
            .iter().map(|c| c.key()).collect();
        assert_eq!(allowed, BTreeSet::from([
            "union_nested_budget", "union_nested_depth", "union_nested_invalid_size", "union_nested_unresolved"
        ]));
        let mut cut = part(0.0, [4.0, 1.0, 4.0], "Block");
        // Text from a place never reaches the report: this id is deliberately
        // hostile, but only the fixed reason string can be emitted.
        cut.nested = Some((Nested::Asset("evil-name/with\ntext".into()), [4.0, 1.0, 4.0]));
        let assets = HashMap::from([("1".to_string(), issue_asset(vec![], vec![cut]))]);
        let mut issues = UnionIssues::default();
        expand_union_with_issues(&union_row(), &issue_union(0), &assets, &mut issues);
        let json: J = serde_json::from_str(&serde_json::to_string(&issues.counts()).unwrap()).unwrap();
        let obj = json.as_object().unwrap();
        assert!(obj.keys().all(|k| allowed.contains(k.as_str())), "{obj:?}");
        assert!(obj.values().all(J::is_u64));
    }

    #[test]
    fn issue_depth_bound_counts_once() {
        let assets = HashMap::from([("1".to_string(), wide_inline_tree(1, MAX_NEGATE_DEPTH + 4))]);
        let mut issues = UnionIssues::default();
        expand_union_with_issues(&union_row(), &issue_union(0), &assets, &mut issues);
        assert_eq!(issues.counts(), BTreeMap::from([("union_nested_depth".to_string(), 1)]));
    }
}

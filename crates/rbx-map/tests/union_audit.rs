//! Audit what a map's unions would emit *after* the bot's rebuild stage, for
//! every possible outcome of fetching a union's asset:
//!
//! * every asset present (`all`),
//! * nothing fetched at all (`none`),
//! * each union's own asset missing, its nested ones present (`own`),
//! * each union's nested assets missing, its own present (`nested`).
//!
//! A union's asset is simulated as its `ChildData` (embedded parts) when the
//! map carries them, else as a real CSG shape downloaded to
//! `--assets <dir>` in `<id>.rbxm` form. Every union with a shape is made to
//! take the whole-shape path (`dropped = 1`: it has something that can't be
//! rebuilt), which is the case that can turn a see-through union into a solid.
//!
//! A row counts as *rendered* unless it is invisible (transparency 1) or is a
//! collider-only stand-in. A see-through source union whose rows are all
//! rendered counts as *rendered opaque* when no rendered row keeps its
//! (partial) transparency, and *collider-only* when it renders nothing at all.
//!
//! usage: MAP=<map.rbxl> cargo test -p rbx-map --release --test union_audit
//!        -- --ignored --nocapture
//!
//! `ASSETS=<dir>` reads downloaded union shapes from `<dir>/<id>.rbxm`.

use rbx_map::unions::{expand_union, parse_union_asset, UnionAsset};
use serde_json::Value as J;
use std::collections::HashMap;

fn t(row: &J) -> f64 {
    row.get(6).and_then(J::as_f64).unwrap_or(0.0)
}

/// A row the player can see: not invisible, and not an invisible collider.
fn rendered(row: &J) -> bool {
    t(row) < 0.99
}

fn source(row: &J) -> (f64, String) {
    (t(row), row.get(5).and_then(J::as_str).unwrap_or("").to_string())
}

#[derive(Default)]
struct Audit {
    /// See-through unions (0 < transparency < 0.99), by count.
    see_through_at_conversion: usize,
    see_through: usize,
    clear: usize,
    /// See-through unions whose whole shape came out visible and opaque.
    opaque_shapes: usize,
    /// See-through unions whose whole shape came out visible but transparent.
    faded_shapes: usize,
    /// See-through unions whose whole shape came out with nothing visible.
    hidden_shapes: usize,
    /// See-through unions left as their (visible) box.
    boxed: usize,
    /// See-through unions now rendered as nothing but invisible colliders.
    collider_only: usize,
    /// See-through unions with a piece whose class can't be spawned as is.
    bad_class: usize,
    examples: Vec<String>,
}

fn audit(name: &str, map: &rbx_map::MapData, assets: &HashMap<String, UnionAsset>) {
    let mut a = Audit::default();
    for u in &map.unions {
        let row = &map.items[u.row];
        let (source_t, material) = source(row);
        if source_t >= 0.99 {
            a.clear += 1;
        } else if source_t > 0.0 {
            a.see_through_at_conversion += 1;
        }
        if source_t <= 0.0 || source_t >= 0.99 {
            continue;
        }
        a.see_through += 1;
        let Some(rows) = expand_union(row, u, assets) else {
            // Stays its box: what the rebuild stage keeps.
            let kept: Vec<&J> = rbx_map::unions::with_stand_ins(row.clone(), &u.stand_ins).iter().map(|_| row).collect();
            let _ = kept;
            let shown: Vec<&J> = std::iter::once(row).collect();
            if shown.iter().any(|r| rendered(r) && (t(r) - source_t).abs() < 1e-9) {
                a.boxed += 1;
            }
            continue;
        };
        if rows.iter().any(|r| r[1] == "WedgePart" || r[1] == "MeshPart") {
            a.bad_class += 1;
        }
        let shown: Vec<&J> = rows.iter().filter(|r| rendered(r)).collect();
        if shown.is_empty() {
            a.hidden_shapes += 1;
            a.collider_only += 1;
        } else if shown.iter().all(|r| t(r) >= source_t) {
            a.opaque_shapes += 1;
        } else {
            // Every remaining mixture of showing and not showing at the
            // source transparency is "faded": either some rows are opaque
            // where the source is not, or none are and all are.
            a.faded_shapes += 1;
        }
        if a.examples.len() < 8 {
            a.examples.push(format!(
                "{} [{material}] t={source_t:.2} -> {} row(s), rendered {}: {}",
                row[0].as_str().unwrap_or(""),
                rows.len(),
                shown.len(),
                rows.iter().take(3).map(|r| format!("{}/{}", r[1].as_str().unwrap_or("?"), t(r))).collect::<Vec<_>>().join(" ")
            ));
        }
    }
    println!("== {name}");
    println!("  unions at conversion: see-through {} clear {}", a.see_through_at_conversion, a.clear);
    println!("  see-through unions rebuilt: {}", a.see_through);
    println!("  whole shape rendered opaque: {}", a.opaque_shapes);
    println!("  whole shape rendered transparent: {}", a.faded_shapes);
    println!("  whole shape rendered hidden / collider-only: {}", a.hidden_shapes);
    println!("  left a visible box: {}", a.boxed);
    println!("  emitted an unspawnable class: {}", a.bad_class);
}

#[test]
#[ignore]
fn union_audit() {
    let path = std::env::var("MAP").expect("set MAP to a map file");
    let dir: Option<std::path::PathBuf> = std::env::var_os("ASSETS").map(std::path::PathBuf::from);
    let bytes = std::fs::read(&path).unwrap();
    let map = rbx_map::load(&bytes, None, Default::default(), Default::default()).unwrap();
    println!("unions: {} (issue counts {:?})", map.unions.len(), map.issue_counts);

    // Each union's own asset: its embedded parts, or a downloaded shape.
    let mut own: HashMap<String, UnionAsset> = HashMap::new();
    let mut nested_ids: HashMap<String, Vec<String>> = HashMap::new();
    for (id, embedded) in &map.embedded_unions {
        nested_ids.insert(id.clone(), embedded.nested_ids());
        own.insert(id.clone(), embedded.clone());
    }
    let mut shape_count = 0usize;
    if let Some(dir) = &dir {
        for u in &map.unions {
            if rbx_map::unions::is_embedded_asset_id(&u.asset_id) || own.contains_key(&u.asset_id) {
                continue;
            }
            let file = dir.join(format!("{}.rbxm", u.asset_id));
            let Ok(bytes) = std::fs::read(&file) else { continue };
            if let Ok(mut asset) = parse_union_asset(&bytes) {
                if asset.mesh.is_some() {
                    shape_count += 1;
                    asset.dropped += 1; // force the whole-shape path
                }
                nested_ids.insert(u.asset_id.clone(), asset.nested_ids());
                own.insert(u.asset_id.clone(), asset);
            }
        }
        println!("shapes: {shape_count} of {} assets read from {}", map.unions.len(), dir.display());
    }

    let all = own.clone();
    audit("all assets present", &map, &all);
    audit("nothing fetched", &map, &HashMap::new());

    // Every union's own asset missing, nested ones present.
    let mut without_own = all.clone();
    for u in &map.unions {
        without_own.remove(&u.asset_id);
    }
    audit("own asset missing, nested present", &map, &without_own);

    // Every union's nested assets missing, its own present.
    let ids: std::collections::HashSet<String> = nested_ids.values().flatten().cloned().collect();
    let mut without_nested = all.clone();
    for id in ids {
        without_nested.remove(&id);
    }
    audit("nested assets missing, own present", &map, &without_nested);

    // Where the stand-ins would stand: conversion-time boxes with a collision
    // shape (MeshCollision::Shape), which keep their stand-ins when nothing
    // can rebuild them.
    let shaped = rbx_map::load(&bytes, None, Default::default(), rbx_map::MeshCollision::Shape).unwrap();
    let with_stand_ins = shaped.unions.iter().filter(|u| !u.stand_ins.is_empty()).count();
    let see_through_stand_ins = shaped
        .unions
        .iter()
        .filter(|u| !u.stand_ins.is_empty() && t(&shaped.items[u.row]) > 0.0 && t(&shaped.items[u.row]) < 0.99)
        .count();
    println!("== stand-ins (MeshCollision::Shape)");
    println!("  unions with colliders: {with_stand_ins}, of them see-through: {see_through_stand_ins}");

}

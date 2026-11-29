//! Audit what attached to unions (lights, decals, SurfaceGuis) survives a
//! union rebuild, per union path.
//!
//! usage: MAP=<map.rbxl> cargo test -p rbx-map --release
//!        --test union_attachments_audit -- --ignored --nocapture
//!
//! `UNION_CACHE_DIR=<dir>` reads union assets from `<dir>/<id>.rbxm`.
//!
//! Every union is rebuilt exactly as the converter would (embedded parts, and
//! no fetched assets: the same offline view `rbx_map::load` gives) and the
//! rows are walked for what the union carried: "houses" count unions that
//! carried each attachment and lost it, "items" count the attachments lost.

use serde_json::Value as J;
use std::collections::HashMap;

fn arr_len(row: &J, i: usize) -> usize {
    row.get(i).and_then(J::as_array).map(Vec::len).unwrap_or(0)
}

/// The attachments in a row's field `i`, found on the row itself and on
/// everything it loads with (`with`), not counting the fallbacks
/// (`instead`: those load only if a mesh can't be uploaded).
fn attached(rows: &[J], i: usize) -> usize {
    fn reach(row: &J, i: usize, out: &mut usize) {
        *out += arr_len(row, i);
        if let Some(with) = row.get(11).and_then(|m| m.get(7)).and_then(|x| x.get("with")).and_then(J::as_array) {
            for more in with {
                reach(more, i, out);
            }
        }
    }
    let mut n = 0;
    for row in rows {
        reach(row, i, &mut n);
    }
    n
}

fn class(row: &J) -> String {
    row.get(1).and_then(J::as_str).unwrap_or("").to_string()
}

#[test]
#[ignore]
fn union_attachments_audit() {
    let path = std::env::var("MAP").expect("set MAP to a map file");
    let bytes = std::fs::read(&path).unwrap();
    let map = rbx_map::load(&bytes, None, Default::default(), Default::default()).unwrap();
    let mut unions = map.unions.clone();
    let mut assets: HashMap<String, rbx_map::unions::UnionAsset> = map.embedded_unions.clone();
    // Assets sitting in a bot cache (ASSET_CACHE_DIR/unions/<id>.rbxm), if any.
    if let Ok(dir) = std::env::var("UNION_CACHE_DIR") {
        for id in unions.iter().map(|u| u.asset_id.clone()).filter(|id| !rbx_map::unions::is_embedded_asset_id(id)) {
            let file = std::path::Path::new(&dir).join(format!("{id}.rbxm"));
            if let Ok(b) = std::fs::read(&file) {
                if let Ok(a) = rbx_map::unions::parse_union_asset(&b) {
                    assets.insert(id, a);
                }
            }
        }
    }
    // Nested assets not downloaded: their unions stay boxes, as in the converter.
    let mut missing = 0usize;
    for u in &unions {
        if !assets.contains_key(&u.asset_id) {
            missing += 1;
        }
    }

    let (mut houses, mut lost) = ([0usize; 3], [0usize; 3]);
    let (mut carried, mut kept) = ([0usize; 3], [0usize; 3]);
    let mut classes: HashMap<String, usize> = HashMap::new();
    let mut meshed_lights = 0usize;
    let mut rebuilt = 0usize;
    let _ = &mut unions;
    for u in &map.unions {
        let row = &map.items[u.row];
        let had = [arr_len(row, 12), arr_len(row, 14), arr_len(row, 16)];
        let Some(rows) = rbx_map::unions::expand_union(row, u, &assets) else {
            // Stays a box, with its attachments.
            continue;
        };
        rebuilt += 1;
        for r in &rows {
            *classes.entry(class(r)).or_insert(0) += 1;
            if r[11].get(7).is_some() && arr_len(r, 14) > 0 {
                meshed_lights += arr_len(r, 14);
            }
        }
        for i in 0..3 {
            let got = attached(&rows, [12, 14, 16][i]);
            carried[i] += had[i];
            kept[i] += got.min(had[i]);
            if got < had[i] {
                houses[i] += 1;
                lost[i] += had[i] - got;
            }
        }
    }
    println!("unions in map: {}", map.unions.len());
    println!("  assets available locally: {}; unions left boxes (no asset): {missing}", assets.len());
    println!("  rebuilt: {rebuilt}");
    for (i, name) in ["decals", "lights", "SurfaceGuis"].iter().enumerate() {
        println!("{name}: carried {} on {} unions; kept {}; LOST {} items on {} unions", carried[i], map.unions.len(), kept[i], lost[i], houses[i]);
    }
    println!("lights on rows wearing a mesh (they will not follow a FileMesh): {meshed_lights}");
    let mut classes: Vec<(String, usize)> = classes.into_iter().collect();
    classes.sort();
    println!("emitted row classes: {classes:?}");
    println!("issue_counts: {:?}", map.issue_counts);
}

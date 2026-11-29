//! Simulate the HTTP manifest + batch pagination against a real map and assert
//! every page satisfies the loader's invariants. Mirrors the algorithm in the
//! bot's http module (which can't compile on this sandbox's old Rust).

const PAGE_MAX: usize = 500;

fn main() {
    let path = std::env::args().nth(1).expect("usage: serve_check <map.rbxl>");
    let bytes = std::fs::read(&path).unwrap();
    let mut map = rbx_map::load(&bytes, None, Default::default(), Default::default()).unwrap();
    // The bot serves the terrain's parts after the map's (here as blocks).
    if let Some(terrain) = &map.terrain {
        map.items.extend(terrain.blocks(false));
    }
    let total = map.items.len();

    // Manifest.
    let manifest = rbx_map::manifest_json(&map);
    println!("manifest: {manifest}");
    assert_eq!(manifest["schema"], 1);
    assert!(manifest["id"].is_string());
    assert_eq!(manifest["total"].as_u64().unwrap() as usize, total);
    assert!(manifest["origin"].is_array());

    // Walk all batches exactly as the addon would.
    let mut start = 0usize;
    let mut pages = 0usize;
    let mut served = 0usize;
    loop {
        let limit = PAGE_MAX;
        assert!(start < total, "addon would never request start >= total");
        let end = (start + limit).min(map.items.len());
        let slice = &map.items[start..end];
        let next = start + slice.len();
        let done = next == total;

        // Invariants the addon checks on every page.
        assert!(!slice.is_empty(), "page must never be empty");
        assert!(slice.len() <= PAGE_MAX, "page must be <= PAGE");
        assert!(next <= total, "next must be <= total");
        assert_eq!(next, start + slice.len(), "next must equal start + #items");
        assert_eq!(done, next == total, "done must equal (next == total)");

        served += slice.len();
        pages += 1;
        start = next;
        if done {
            break;
        }
    }
    assert_eq!(served, total, "must serve every item exactly once");
    println!("PASS — {total} items over {pages} pages, all invariants hold.");
}

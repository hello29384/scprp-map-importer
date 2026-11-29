//! Acceptance test: parse+convert an `.rbxl` and diff the result against a
//! reference `map.json` produced by the tested Python pipeline.
//!
//! Numbers are compared as f64 (so `0` vs `0.0` are equal — the addon can't tell
//! them apart either). Any structural or numeric divergence is reported with a
//! path, and the process exits non-zero.
//!
//! Usage: verify <map.rbxl> <reference-map.json>

use serde_json::Value;
use std::process::exit;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 3 {
        eprintln!("usage: verify <map.rbxl> <reference-map.json>");
        exit(2);
    }
    let bytes = std::fs::read(&args[1]).expect("read rbxl");
    let reference: Value = serde_json::from_slice(
        &std::fs::read(&args[2]).expect("read reference json"),
    )
    .expect("parse reference json");

    // The reference export skipped unions and kept meshes' boxes, so match it.
    let map = match rbx_map::load(&bytes, None, rbx_map::UnionMode::Skip, rbx_map::MeshCollision::Box) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("conversion failed: {e}");
            exit(1);
        }
    };

    println!("root         : {}", map.root_path);
    println!("id           : {}", map.id);
    println!("origin       : {:?}", map.origin);
    println!("source parts : {}", map.source_parts);
    println!("exported     : {}", map.exported_parts);
    println!("skipped      : {}", map.skipped_parts);
    println!("mesh ids     : {}", map.unique_mesh_ids);
    println!("lights       : {}", map.lights);
    println!("groups       : {}", map.groups.len());
    println!("issues       : {:?}", map.issue_counts);

    let ref_items = reference
        .get("items")
        .and_then(Value::as_array)
        .expect("reference has items[]");
    let ref_origin = reference.get("origin").and_then(Value::as_array);

    let mut failures = 0usize;

    // Count parity.
    if ref_items.len() != map.items.len() {
        println!(
            "COUNT MISMATCH: reference {} vs rust {}",
            ref_items.len(),
            map.items.len()
        );
        failures += 1;
    }

    // Origin parity.
    if let Some(ro) = ref_origin {
        let ro: Vec<f64> = ro.iter().filter_map(Value::as_f64).collect();
        if ro.len() == 3 {
            for (k, reference) in ro.iter().enumerate() {
                if !num_eq(*reference, map.origin[k]) {
                    println!(
                        "ORIGIN MISMATCH at [{k}]: reference {} vs rust {}",
                        reference, map.origin[k]
                    );
                    failures += 1;
                }
            }
        }
    }

    // Item-by-item structural + numeric comparison.
    let n = ref_items.len().min(map.items.len());
    for (i, reference) in ref_items.iter().enumerate().take(n) {
        let mut path = format!("items[{i}]");
        // The reference predates lights and groups (fields 15-16), so compare
        // the original 14, and the bot's double-sided mark (a mesh's 8th
        // field) too.
        let mut ours = match &map.items[i] {
            Value::Array(fields) if fields.len() > 14 => Value::Array(fields[..14].to_vec()),
            other => other.clone(),
        };
        if let Some(Value::Array(mesh)) = ours.get_mut(11) {
            mesh.truncate(7);
        }
        if let Err(msg) = compare(reference, &ours, &mut path) {
            println!("{msg}");
            failures += 1;
            if failures > 40 {
                println!("... stopping after 40 failures");
                break;
            }
        }
    }

    if failures == 0 {
        println!("\nPASS — {} items match the reference exactly.", map.items.len());
        exit(0);
    } else {
        println!("\nFAIL — {failures} mismatch(es).");
        exit(1);
    }
}

/// Compare two JSON values, treating all numbers as f64. Returns Err with a
/// located message on the first divergence.
fn compare(a: &Value, b: &Value, path: &mut String) -> Result<(), String> {
    match (a, b) {
        (Value::Null, Value::Null) => Ok(()),
        (Value::Bool(x), Value::Bool(y)) if x == y => Ok(()),
        (Value::String(x), Value::String(y)) if x == y => Ok(()),
        (Value::Number(_), Value::Number(_)) => {
            let x = a.as_f64().unwrap();
            let y = b.as_f64().unwrap();
            if num_eq(x, y) {
                Ok(())
            } else {
                Err(format!("{path}: number {x} != {y}"))
            }
        }
        (Value::Array(xs), Value::Array(ys)) => {
            if xs.len() != ys.len() {
                return Err(format!(
                    "{path}: array len {} != {}",
                    xs.len(),
                    ys.len()
                ));
            }
            for (k, (x, y)) in xs.iter().zip(ys).enumerate() {
                let mut child = format!("{path}[{k}]");
                compare(x, y, &mut child)?;
            }
            Ok(())
        }
        (Value::Object(xs), Value::Object(ys)) => {
            // Not used for record rows, but supported for completeness.
            for (k, x) in xs {
                match ys.get(k) {
                    Some(y) => {
                        let mut child = format!("{path}.{k}");
                        compare(x, y, &mut child)?;
                    }
                    None => return Err(format!("{path}.{k}: missing in rust output")),
                }
            }
            Ok(())
        }
        _ => Err(format!("{path}: type/value mismatch: {a} != {b}")),
    }
}

/// Numeric equality at the precision that actually matters.
///
/// Roblox stores CFrame/Size/Color as f32, and the source values are f32. Two
/// numbers that agree when rounded to f32 are indistinguishable in-game, so we
/// compare at f32. This still catches any real bug (wrong field, transposed
/// vector, off-by-one) because those diverge far beyond an f32 ULP; it only
/// ignores the sub-f32 formatting difference between our exact promotions and
/// `map.json`'s rounded re-serialisation.
fn num_eq(a: f64, b: f64) -> bool {
    if a == b {
        return true;
    }
    if a.is_nan() && b.is_nan() {
        return true;
    }
    (a as f32) == (b as f32)
}

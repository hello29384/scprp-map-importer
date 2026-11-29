//! Parts wearing an uploaded mesh of their shape: small unions (see
//! `rbx_map::csg`) and narrow carved cylinders (see `rbx_map`'s union
//! carving).
//!
//! Such a part comes out of the converter with its shape as a glTF in an 8th
//! mesh field, `{"gltf", "palette"?, "instead", "union"?}`. The bot uploads
//! each distinct shape once (cached by content, like terrain pieces) and puts
//! its id in; a `palette` becomes a small texture (uploaded the same way)
//! for a union of several colours. Without an API key, or if an upload
//! fails, the part loads as `instead`: the parts it was rebuilt from. Rows
//! in `with` (the rest of a union's shape split into several meshes, the
//! invisible parts colliding for it) load only alongside it.

use crate::config::Config;
use crate::progress::{Counter, Progress};
use crate::terrain_assets::{
    gltf_triangles, Uploader, MODEL_BATCH_BYTES, MODEL_BATCH_ITEMS, MODEL_BATCH_TRIANGLES,
};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

/// Uploads in flight at once. 34 shapes become only a couple of Model
/// batches (well below Roblox's create rate limit), so raising this buys no
/// extra waves: one Model costs four requests and a single slot from start
/// to finish. Six leaves room for palettes and other maps' uploads without
/// more 429s.
const PARALLEL: usize = 6;

/// How a map's meshed parts went.
#[derive(Default)]
pub struct Report {
    /// Unions that got their mesh.
    pub unions: usize,
    /// Of those, big ones their parts couldn't make as they look (see
    /// `rbx_map::csg::union_shape`).
    pub whole_unions: usize,
    /// Carved parts that got their mesh.
    pub carved: usize,
    /// Meshed parts loaded as their parts instead.
    pub fell_back: usize,
    /// Why uploads failed, if any did.
    pub error: Option<String>,
}

/// A marked part's shape.
fn extra(row: &Value) -> Option<&Value> {
    row.get(11)?.get(7).filter(|e| e.get("gltf").is_some())
}

/// A palette's texture.
fn palette_png(palette: &Value) -> Option<Vec<u8>> {
    let colors: Vec<[u8; 3]> = serde_json::from_value(palette.clone()).ok()?;
    Some(rbx_map::csg::palette_png(&colors))
}

/// Upload the marked parts' meshes (and palettes) and put their ids in, or
/// swap the parts for what they were rebuilt from.
pub async fn apply(config: &Config, items: &mut Vec<Value>, progress: &Progress) -> Report {
    let mut report = Report::default();
    let uploader = match (items.iter().any(|r| extra(r).is_some()), config.roblox_api_key.clone()) {
        (false, _) => return report,
        (true, None) => None,
        (true, Some(key)) => match Uploader::connect(config, &key).await {
            Ok(uploader) => Some(Arc::new(uploader)),
            Err(e) => {
                report.error = Some(e);
                None
            }
        },
    };
    apply_with(uploader, items, progress, report).await
}

/// [`apply`] with `uploader` (none: everything falls back).
async fn apply_with(uploader: Option<Arc<Uploader>>, items: &mut Vec<Value>, progress: &Progress, mut report: Report) -> Report {
    // A part's fallback can hold meshed parts of its own (a union's carved
    // pipe), so go again until none are left.
    while items.iter().any(|r| extra(r).is_some()) {
        let mut shapes = BTreeSet::new();
        let mut palettes = BTreeSet::new();
        for e in items.iter().filter_map(extra) {
            shapes.insert(e["gltf"].as_str().unwrap_or_default().to_string());
            if let Some(p) = e.get("palette") {
                palettes.insert(p.to_string());
            }
        }
        let (mut meshes, mut images) = (HashMap::new(), HashMap::new());
        if let Some(uploader) = &uploader {
            let counter = progress.counter(
                "Uploading union and pipe meshes",
                shapes.len() + palettes.len(),
            );
            let mut jobs: Vec<(String, Job)> = Vec::new();
            let mut batches: Vec<Vec<(String, String)>> = Vec::new();
            let mut batch: Vec<(String, String)> = Vec::new();
            let mut batch_bytes = 0usize;
            let mut batch_triangles = 0usize;
            for (index, shape) in shapes.into_iter().enumerate() {
                if let Some(id) = uploader.remembered_mesh(shape.as_bytes()).await {
                    counter.tick();
                    meshes.insert(shape, id);
                    continue;
                }
                let bytes = shape.as_bytes();
                let triangles = gltf_triangles(bytes).ok();
                let fits = bytes.len() <= MODEL_BATCH_BYTES
                    && triangles.is_some_and(|t| t <= MODEL_BATCH_TRIANGLES);
                let batch_fits = fits
                    && triangles.is_some_and(|t| {
                        batch_triangles.saturating_add(t) <= MODEL_BATCH_TRIANGLES
                    })
                    && batch_bytes.saturating_add(bytes.len()) <= MODEL_BATCH_BYTES;
                if !batch_fits {
                    if !batch.is_empty() {
                        batches.push(std::mem::take(&mut batch));
                        batch_bytes = 0;
                        batch_triangles = 0;
                    }
                    jobs.push((shape.clone(), Job::Mesh(shape)));
                    continue;
                }
                if batch.len() >= MODEL_BATCH_ITEMS {
                    batches.push(std::mem::take(&mut batch));
                    batch_bytes = 0;
                    batch_triangles = 0;
                }
                batch_bytes = batch_bytes.saturating_add(bytes.len());
                batch_triangles = batch_triangles.saturating_add(triangles.unwrap_or(0));
                batch.push((index.to_string(), shape));
            }
            if !batch.is_empty() {
                batches.push(batch);
            }
            for palette in palettes {
                jobs.push((palette.clone(), Job::Palette(palette)));
            }
            let (mut done, error) = upload_all(uploader.clone(), jobs, counter.clone()).await;
            if report.error.is_none() {
                report.error = error;
            }
            let (batched, error) = upload_batches(uploader.clone(), batches, counter).await;
            if report.error.is_none() {
                report.error = error;
            }
            done.extend(batched);
            for (key, (kind, id)) in done {
                match kind {
                    Kind::Mesh => meshes.insert(key, id),
                    Kind::Image => images.insert(key, id),
                };
            }
        }
        let mut out = Vec::with_capacity(items.len());
        for mut row in items.drain(..) {
            let Some(e) = extra(&row) else {
                out.push(row);
                continue;
            };
            let mesh = e["gltf"].as_str().and_then(|g| meshes.get(g)).cloned();
            let texture = match e.get("palette") {
                Some(p) => images.get(&p.to_string()).cloned().map(Some),
                None => Some(None),
            };
            let union = e.get("union").is_some();
            let (more, whole) = (e.get("more").is_some(), e.get("whole").is_some());
            match (mesh, texture) {
                (Some(mesh), Some(texture)) => {
                    let with = row[11][7]["with"].take();
                    let m = row[11].as_array_mut().expect("meshed parts' meshes are arrays");
                    m.truncate(7);
                    m[2] = Value::from(format!("rbxassetid://{mesh}"));
                    if let Some(texture) = texture {
                        m[3] = Value::from(format!("rbxassetid://{texture}"));
                    }
                    if !more {
                        *if union { &mut report.unions } else { &mut report.carved } += 1;
                        report.whole_unions += usize::from(whole);
                    }
                    out.push(row);
                    // The shape's other pieces go next round.
                    out.extend(with.as_array().cloned().unwrap_or_default());
                }
                _ => {
                    let instead = row[11][7]["instead"].take();
                    out.extend(instead.as_array().cloned().unwrap_or_default());
                    report.fell_back += usize::from(!more);
                }
            }
        }
        *items = out;
    }
    if uploader.is_none() && report.fell_back > 0 && report.error.is_none() {
        report.error = Some("no ROBLOX_API_KEY".into());
    }
    report
}

enum Job {
    Mesh(String),
    Palette(String),
}

enum Kind {
    Mesh,
    Image,
}

/// Run `jobs` (keyed): each key's uploaded id, and the first error.
async fn upload_all(
    uploader: Arc<Uploader>,
    jobs: Vec<(String, Job)>,
    counter: Counter,
) -> (HashMap<String, (Kind, String)>, Option<String>) {
    let limit = Arc::new(tokio::sync::Semaphore::new(PARALLEL));
    let mut tasks = tokio::task::JoinSet::new();
    for (key, job) in jobs {
        let (uploader, limit) = (uploader.clone(), limit.clone());
        tasks.spawn(async move {
            let _permit = limit.acquire_owned().await;
            let result = match job {
                Job::Mesh(gltf) => uploader.model_mesh(gltf.as_bytes()).await.map(|id| (Kind::Mesh, id)),
                Job::Palette(palette) => {
                    let png = serde_json::from_str(&palette).ok().and_then(|p: Value| palette_png(&p));
                    match png {
                        Some(png) => uploader.image(&png).await.map(|id| (Kind::Image, id)),
                        None => Err("bad union palette".to_string()),
                    }
                }
            };
            (key, result)
        });
    }
    let (mut done, mut first_error) = (HashMap::new(), None);
    while let Some(finished) = tasks.join_next().await {
        counter.tick();
        match finished {
            Ok((key, Ok(id))) => {
                done.insert(key, id);
            }
            Ok((_, Err(e))) => {
                first_error.get_or_insert(e);
            }
            Err(e) => {
                first_error.get_or_insert(e.to_string());
            }
        }
    }
    (done, first_error)
}

/// Upload several union/pipe glTFs as one Model. Each shape's position in the
/// sorted set is its node label, so the ids Roblox gives come back mapped to
/// the exact shape. Only a batch refused before any POST (invalid local
/// input) sends its shapes through the singleton path; once a POST is sent,
/// no second create is allowed by Roblox's lack of an idempotency guarantee.
async fn upload_batches(
    uploader: Arc<Uploader>,
    batches: Vec<Vec<(String, String)>>,
    counter: Counter,
) -> (HashMap<String, (Kind, String)>, Option<String>) {
    let limit = Arc::new(tokio::sync::Semaphore::new(PARALLEL));
    let mut tasks = tokio::task::JoinSet::new();
    for batch in batches {
        let (uploader, limit, counter) = (uploader.clone(), limit.clone(), counter.clone());
        tasks.spawn(async move {
            let _permit = limit.acquire_owned().await;
            let inputs: Vec<(String, Vec<u8>)> = batch
                .iter()
                .map(|(label, gltf)| (label.clone(), gltf.as_bytes().to_vec()))
                .collect();
            match uploader.model_meshes_typed(inputs).await {
                Ok(mapped)
                    if mapped.len() == batch.len()
                        && mapped
                            .iter()
                            .zip(&batch)
                            .all(|((label, _), (want, _))| label == want) =>
                {
                    let mut done = Vec::with_capacity(batch.len());
                    for ((_, gltf), (_, id)) in batch.into_iter().zip(mapped) {
                        uploader.remember_mesh(gltf.as_bytes(), &id).await;
                        counter.tick();
                        done.push((gltf, (Kind::Mesh, id)));
                    }
                    (done, None)
                }
                Ok(_) => {
                    // The Model exists and is remembered: only another read of
                    // that id could help. Re-POSTing would duplicate it.
                    for _ in 0..batch.len() {
                        counter.tick();
                    }
                    (
                        Vec::new(),
                        Some("batch mesh ids did not match their shapes".into()),
                    )
                }
                Err(e) if e.may_repost() => {
                    let mut singles = tokio::task::JoinSet::new();
                    for (_, gltf) in batch {
                        let uploader = uploader.clone();
                        singles.spawn(async move {
                            let result = uploader.model_mesh(gltf.as_bytes()).await;
                            (gltf, result)
                        });
                    }
                    let mut done = Vec::new();
                    let mut error = None;
                    while let Some(finished) = singles.join_next().await {
                        counter.tick();
                        match finished {
                            Ok((gltf, Ok(id))) => done.push((gltf, (Kind::Mesh, id))),
                            Ok((_, Err(e))) => {
                                error.get_or_insert(e);
                            }
                            Err(e) => {
                                error.get_or_insert(e.to_string());
                            }
                        }
                    }
                    (done, error)
                }
                Err(e) => {
                    // A POST was dispatched: no singleton re-post.
                    for _ in 0..batch.len() {
                        counter.tick();
                    }
                    (Vec::new(), Some(e.message))
                }
            }
        });
    }
    let (mut done, mut first_error) = (HashMap::new(), None);
    while let Some(finished) = tasks.join_next().await {
        match finished {
            Ok((results, error)) => {
                for (key, value) in results {
                    done.insert(key, value);
                }
                if let Some(e) = error {
                    first_error.get_or_insert(e);
                }
            }
            Err(e) => {
                first_error.get_or_insert(e.to_string());
            }
        }
    }
    (done, first_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Instant;

    fn meshed(instead: Vec<Value>) -> Value {
        json!(["Top", "Part", [], [], [], "Wood", 0, 0, true, true, "Block",
            ["SpecialMesh", "FileMesh", "", "", [1, 1, 1], [0, 0, 0], [1, 1, 1], {"gltf": "{}", "instead": instead}]])
    }

    /// Distinct union shapes in the exact compact glTF form the converter
    /// makes, so they can share one Model (see `merge_model_gltfs`).
    fn shaped(count: u64) -> Vec<Value> {
        (1..=count)
            .map(|id| {
                let gltf = String::from_utf8(
                    rbx_map::mesh::double_sided_gltf(&crate::terrain_assets::tests::source_mesh(id))
                        .unwrap(),
                )
                .unwrap();
                let mut row = meshed(vec![]);
                row[11][7]["gltf"] = json!(gltf);
                row[11][7]["union"] = json!(true);
                row
            })
            .collect()
    }

    /// The sorted shapes (their index in this order is their Model label).
    fn shapes_of(items: &[Value]) -> Vec<String> {
        let mut shapes: Vec<String> = items
            .iter()
            .map(|row| row[11][7]["gltf"].as_str().unwrap().to_string())
            .collect();
        shapes.sort();
        shapes.dedup();
        shapes
    }

    #[tokio::test]
    async fn without_a_key_meshed_parts_load_as_their_parts() {
        // A union whose fallback holds a meshed (carved) part of its own.
        let boxes = vec![json!(["Ring", "Part"]), json!(["Ring", "Part"])];
        let plain = json!(["Wall", "Part"]);
        let union = meshed(vec![plain.clone(), meshed(boxes.clone())]);
        let mut items = vec![plain.clone(), union, plain.clone()];
        let config = crate::config::Config {
            discord_token: String::new(),
            public_base_url: String::new(),
            http_bind: String::new(),
            http_max_inflight: 8,
            data_dir: "./unused".into(),
            asset_cache_dir: "./unused".into(),
            allowed_ips: None,
            trusted_proxies: vec![],
            client_ip_header: String::new(),
            handler_role_id: 0,
            handler_roles: Default::default(),
            upload_max_bytes: 0,
            storage_max_bytes: 0,
            max_maps: 0,
            guild_storage_max_bytes: 0,
            guild_max_maps: 0,
            user_max_maps: 0,
            upload_queue: 0,
            rate_limit_per_min: 0,
            roblox_api_key: None,
            upload_proxy_url: None,
            upload_proxy_token: None,
            roblox_creator_group_id: None,
            terrain_colliders: Default::default(),
            terrain_pieces: Default::default(),
            terrain_textures: Default::default(),
            mesh_collision: Default::default(),
            light_boost: 1.0,
        };
        let report = apply(&config, &mut items, &Progress::default()).await;
        assert_eq!((report.unions, report.carved, report.fell_back), (0, 0, 2));
        assert_eq!(items, vec![plain.clone(), plain.clone(), boxes[0].clone(), boxes[1].clone(), plain.clone()]);

        // A union's shape whose other pieces and colliders ride along: none
        // of them load when it falls back.
        let mut whole = meshed(vec![plain.clone()]);
        whole[11][7]["with"] = json!([meshed(vec![]), ["Collider"]]);
        let mut items = vec![whole];
        let report = apply(&config, &mut items, &Progress::default()).await;
        assert_eq!(report.fell_back, 1);
        assert_eq!(items, vec![plain]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_union_shape_loads_with_its_pieces_and_colliders() {
        use crate::terrain_assets::tests::{config, serve};
        let mock = serve(20).await;
        let dir = std::env::temp_dir().join(format!("scprp-union-shape-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let base = mock.base.lock().unwrap().clone();
        let uploader = Arc::new(Uploader::connect_to(&config(dir.clone()), "key", &base).await.unwrap());
        let gltf = |n: u64| {
            String::from_utf8(
                rbx_map::mesh::double_sided_gltf(&crate::terrain_assets::tests::source_mesh(n))
                    .unwrap(),
            )
            .unwrap()
        };
        let shaped = |n: u64, instead: Vec<Value>| {
            json!(["Shape", "Part", [], [], [], "Wood", 0, 0, false, true, "Block",
                ["SpecialMesh", "FileMesh", "", "", [1, 1, 1], [0, 0, 0], [1, 1, 1], {"gltf": gltf(n), "instead": instead, "union": true}]])
        };
        let mut first = shaped(1, vec![json!(["Part"])]);
        first[11][7]["whole"] = json!(true);
        let mut second = shaped(2, vec![]);
        second[11][7]["more"] = json!(true);
        first[11][7]["with"] = json!([second, ["Collider"]]);
        let mut items = vec![first];
        let report = apply_with(Some(uploader), &mut items, &Progress::default(), Report::default()).await;
        assert_eq!((report.unions, report.whole_unions, report.fell_back), (1, 1, 0));
        assert!(report.error.is_none(), "{:?}", report.error);
        // The shape in `with` is a nested piece: it arrives in the next
        // round, so each of the two rounds batches its own single shape.
        assert_eq!(mock.created(), 2);
        assert_eq!(mock.model_downloads(), 2);
        // Both pieces with their mesh, and the collider.
        assert_eq!(items.len(), 3, "{items:?}");
        assert!(items[..2].iter().all(|r| r[11][2].as_str().unwrap().starts_with("rbxassetid://") && r[11].as_array().unwrap().len() == 7));
        assert_eq!(items[2], json!(["Collider"]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn union_shapes_share_a_few_models_and_keep_their_ids() {
        use crate::terrain_assets::tests::{config as mock_config, serve};
        let mock = serve(100).await;
        let dir =
            std::env::temp_dir().join(format!("scprp-carved-batch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let base = mock.base.lock().unwrap().clone();
        let uploader = Arc::new(
            Uploader::connect_to(&mock_config(dir.clone()), "key", &base)
                .await
                .unwrap(),
        );
        // The profile's 34 shapes: two 20-item Models, one Roblox wave.
        let count = 34u64;
        let mut items = shaped(count);
        items[0][11][7]["palette"] = json!([[255, 0, 0]]);
        let originals: Vec<String> = items
            .iter()
            .map(|row| row[11][7]["gltf"].as_str().unwrap().to_string())
            .collect();
        let shapes = shapes_of(&items);
        let started = Instant::now();
        let report = apply_with(
            Some(uploader.clone()),
            &mut items,
            &Progress::default(),
            Report::default(),
        )
        .await;
        assert_eq!(report.unions, count as usize);
        assert!(report.error.is_none(), "{:?}", report.error);
        assert_eq!(mock.created(), 3, "two Models and one palette image");
        assert_eq!(mock.model_downloads(), 2);
        assert_eq!(uploader.uploads(), 3);

        let created: Vec<(u64, Option<Value>)> = (1000..1003)
            .map(|id| (id, mock.gltf(&id.to_string())))
            .collect();
        let models: Vec<(u64, Value)> = created
            .iter()
            .filter_map(|(id, gltf)| gltf.clone().map(|gltf| (*id, gltf)))
            .collect();
        let image = created
            .iter()
            .find(|(_, gltf)| gltf.is_none())
            .map(|(id, _)| *id)
            .unwrap();
        assert_eq!(models.len(), 2);
        let mut ids = HashMap::new();
        for (model_id, gltf) in &models {
            let names: Vec<String> = gltf["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|node| {
                    node["mesh"]
                        .as_u64()
                        .map(|_| node["name"].as_str().unwrap().to_string())
                })
                .collect();
            for (position, label) in names.iter().enumerate() {
                let shape = &shapes[label.parse::<usize>().unwrap()];
                assert!(ids
                    .insert(
                        shape.clone(),
                        format!("rbxassetid://{}", model_id * 1000 + position as u64 + 1),
                    )
                    .is_none());
            }
        }
        assert_eq!(ids.len(), count as usize);
        for (original, row) in originals.iter().zip(&items) {
            assert_eq!(row[11][2], ids[original], "shape {original}");
        }
        assert_eq!(items[0][11][3], format!("rbxassetid://{image}"));

        // The second map with the same shapes uses the cache, not Roblox.
        let mut again = shaped(count);
        again[0][11][7]["palette"] = json!([[255, 0, 0]]);
        let cached = Arc::new(
            Uploader::connect_to(&mock_config(dir.clone()), "key", &base)
                .await
                .unwrap(),
        );
        let report = apply_with(
            Some(cached),
            &mut again,
            &Progress::default(),
            Report::default(),
        )
        .await;
        assert_eq!(report.unions, count as usize);
        assert!(report.error.is_none(), "{:?}", report.error);
        assert_eq!(again, items);
        assert_eq!(mock.created(), 3);
        println!("{count} shapes in two Models and one image in {:?}", started.elapsed());
        assert!(!format!("{items:?}").contains("signed-url"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_dispatched_carved_batch_is_not_reposted_without_leaking_a_secret() {
        use crate::terrain_assets::tests::{config as mock_config, serve};
        let mock = serve(100).await;
        let dir = std::env::temp_dir().join(format!("scprp-carved-fallback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let base = mock.base.lock().unwrap().clone();
        let uploader = Arc::new(
            Uploader::connect_to(&mock_config(dir.clone()), "key", &base)
                .await
                .unwrap(),
        );
        let count = 5u64;
        let mut items = shaped(count);
        let shapes = shapes_of(&items);
        let secret = "signed-url-that-must-not-be-persisted";
        mock.fail_next_create_with_body(secret);
        let report = apply_with(
            Some(uploader.clone()),
            &mut items,
            &Progress::default(),
            Report::default(),
        )
        .await;
        assert_eq!(report.unions, 0);
        assert!(report.error.is_some(), "{:?}", report.error);
        assert_eq!(mock.failed_creates(), 1);
        assert_eq!(
            mock.create_attempts(),
            1,
            "no singleton re-post after a 400"
        );
        assert_eq!(mock.created(), 0);
        assert_eq!(uploader.uploads(), 0);
        for shape in &shapes {
            let path = dir.join("terrain_assets/user-1").join(format!(
                "{}.id",
                crate::terrain_assets::content_key(shape.as_bytes())
            ));
            assert!(!path.exists(), "no singleton was uploaded");
        }
        assert!(!format!("{items:?} {:?}", report.error).contains(secret));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

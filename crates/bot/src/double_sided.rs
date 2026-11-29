//! Double-sided meshes (see `rbx_map::mesh`).
//!
//! A DoubleSided MeshPart becomes a SpecialMesh, which only shows its
//! triangles' front, so walls made of one-sided meshes vanish from behind.
//! For each such mesh the converter marks (an 8th mesh field, `true`), the
//! bot downloads it, uploads a copy with every triangle also facing back, and
//! swaps that copy's id in. Copies are uploaded together in small Model
//! batches, falling back to the singleton path only when the batch was
//! refused before any POST (a dispatched create may have made an asset, and
//! Roblox gives no idempotency guarantee). Remembered per mesh id, so each
//! mesh is done once across all maps. Needs the same API key permissions as
//! terrain; a mesh that can't be read or doubled stays one-sided.

use crate::config::Config;
use crate::progress::{Counter, Progress};
use crate::terrain_assets::{Uploader, MODEL_BATCH_BYTES, MODEL_BATCH_TRIANGLES, UPLOAD_PARALLEL};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::{mpsc, Mutex};

/// Downloads and mesh conversions in flight at once. These are independent
/// of Roblox's slower upload/moderation slots.
const PREPARE_PARALLEL: usize = 32;
/// Converted glTFs allowed to wait for an upload worker. Together with the
/// fixed workers this bounds both task count and retained mesh data.
const PREPARED_BUFFER: usize = 16;
/// Most single-mesh glTFs sent in one Roblox Model create operation.
const BATCH_ITEMS: usize = 20;

/// Swap double-sided copies into the marked meshes of `items` (and drop the
/// marks). Returns how many distinct meshes were made double-sided.
pub async fn apply(config: &Config, items: &mut [Value], progress: &Progress) -> usize {
    let marked = |row: &Value| {
        row.get(11)
            .and_then(Value::as_array)
            .is_some_and(|m| m.get(7) == Some(&Value::Bool(true)))
    };
    let ids: BTreeSet<String> = items
        .iter()
        .filter(|row| marked(row))
        .filter_map(|row| row[11][2].as_str().and_then(rbx_map::unions::asset_id))
        .collect();
    let mut doubled: HashMap<String, String> = HashMap::new();
    if !ids.is_empty() {
        if let Some(key) = config.roblox_api_key.clone() {
            match Uploader::connect(config, &key).await {
                Ok(uploader) => {
                    let counter = progress.counter("Making double-sided meshes", ids.len());
                    let (copies, error) = double_all(Arc::new(uploader), ids, counter).await;
                    doubled = copies;
                    if let Some(e) = error {
                        eprintln!("some double-sided meshes stay one-sided, first: {e}");
                    }
                }
                Err(e) => eprintln!("double-sided meshes skipped: {e}"),
            }
        }
    }
    for row in items.iter_mut() {
        if !marked(row) {
            continue;
        }
        let mesh = row[11].as_array_mut().expect("marked meshes are arrays");
        mesh.truncate(7);
        let id = mesh[2].as_str().and_then(rbx_map::unions::asset_id);
        if let Some(copy) = id.and_then(|id| doubled.get(&id)) {
            mesh[2] = Value::from(format!("rbxassetid://{copy}"));
        }
    }
    doubled.len()
}

/// Original mesh id -> double-sided copy's mesh id, for those that worked,
/// plus the first safe error to log. Downloads and conversions run ahead of
/// uploads through bounded queues; prepared glTFs are sent to Roblox in
/// batches, with singleton uploads only for a batch refused before any POST.
async fn double_all(
    uploader: Arc<Uploader>,
    ids: BTreeSet<String>,
    counter: Counter,
) -> (HashMap<String, String>, Option<String>) {
    enum Prepared {
        Remembered(String),
        Gltf(Vec<u8>),
    }

    enum Work {
        Single(String, Vec<u8>),
        Batch(Vec<(String, Vec<u8>)>),
    }

    #[derive(Default)]
    struct Results {
        doubled: HashMap<String, String>,
        first_error: Option<String>,
    }

    impl Results {
        fn finish(&mut self, id: String, copy: Result<String, String>) {
            match copy {
                Ok(copy) => {
                    self.doubled.insert(id, copy);
                }
                Err(e) => {
                    self.first_error.get_or_insert(e);
                }
            }
        }
    }

    async fn prepare(uploader: &Uploader, id: &str) -> Result<Prepared, String> {
        let key = format!("double-sided-{id}");
        if let Some(copy) = uploader.remembered_id(&key).await {
            return Ok(Prepared::Remembered(copy));
        }
        let bytes = uploader.download(id).await?;
        let gltf = tokio::task::spawn_blocking(move || rbx_map::mesh::double_sided_gltf(&bytes))
            .await
            .map_err(|_| format!("mesh {id}: conversion task failed"))?
            .map_err(|e| format!("mesh {id}: {e}"))?;
        Ok(Prepared::Gltf(gltf))
    }

    /// A cheap sizing pass for the bounded batch queue. Full glTF validation
    /// still happens in `Uploader::model_meshes` before any network activity.
    fn triangle_count(gltf: &[u8]) -> Result<usize, String> {
        let doc: Value = serde_json::from_slice(gltf).map_err(|e| e.to_string())?;
        let primitive = &doc["meshes"][0]["primitives"][0];
        let index = primitive["indices"]
            .as_u64()
            .and_then(|index| usize::try_from(index).ok())
            .ok_or("glTF has no indices accessor")?;
        let count = doc["accessors"][index]["count"]
            .as_u64()
            .and_then(|count| usize::try_from(count).ok())
            .ok_or("glTF has no index count")?;
        if count == 0 || count % 3 != 0 {
            return Err("glTF indices do not form whole triangles".into());
        }
        Ok(count / 3)
    }

    async fn singleton(
        uploader: Arc<Uploader>,
        id: String,
        gltf: Vec<u8>,
    ) -> (String, Result<String, String>) {
        let copy = match uploader.model_mesh(&gltf).await {
            Ok(copy) => {
                uploader
                    .remember_id(&format!("double-sided-{id}"), &copy)
                    .await;
                Ok(copy)
            }
            Err(error) => Err(error),
        };
        (id, copy)
    }

    async fn queue_batch(tx: &mpsc::Sender<Work>, batch: Vec<(String, Vec<u8>)>) -> bool {
        batch.is_empty() || tx.send(Work::Batch(batch)).await.is_ok()
    }

    async fn upload_work(
        uploader: Arc<Uploader>,
        work: Work,
    ) -> Vec<(String, Result<String, String>)> {
        match work {
            Work::Single(id, gltf) => vec![singleton(uploader, id, gltf).await],
            Work::Batch(items) => {
                let batch = items
                    .iter()
                    .map(|(label, gltf)| (label.clone(), gltf.clone()))
                    .collect();
                match uploader.model_meshes_typed(batch).await {
                    Ok(mapped)
                        if mapped.len() == items.len()
                            && mapped
                                .iter()
                                .zip(&items)
                                .all(|((label, _), (id, _))| label == id) =>
                    {
                        let mut done = Vec::with_capacity(items.len());
                        for ((id, _), (_, copy)) in items.into_iter().zip(mapped) {
                            uploader
                                .remember_id(&format!("double-sided-{id}"), &copy)
                                .await;
                            done.push((id, Ok(copy)));
                        }
                        done
                    }
                    Ok(_) => {
                        // The Model exists and is remembered: a bad mapping is
                        // a post-create failure, so no singleton re-post.
                        items
                            .into_iter()
                            .map(|(id, _)| {
                                (id, Err("batch mesh ids did not match their meshes".into()))
                            })
                            .collect()
                    }
                    Err(e) if e.may_repost() => {
                        // Only a refusal before any POST may go back to the
                        // old singleton path.
                        let mut tasks = tokio::task::JoinSet::new();
                        for (id, gltf) in items {
                            let uploader = uploader.clone();
                            tasks.spawn(async move { singleton(uploader, id, gltf).await });
                        }
                        let mut done = Vec::with_capacity(tasks.len());
                        while let Some(result) = tasks.join_next().await {
                            if let Ok(result) = result {
                                done.push(result);
                            }
                        }
                        done
                    }
                    Err(e) => items
                        .into_iter()
                        .map(|(id, _)| (id, Err(e.message.clone())))
                        .collect(),
                }
            }
        }
    }

    let (ids_tx, ids_rx) = mpsc::channel::<String>(PREPARE_PARALLEL);
    let ids_rx = Arc::new(Mutex::new(ids_rx));
    let (prepared_tx, prepared_rx) =
        mpsc::channel::<(String, Result<Prepared, String>)>(PREPARED_BUFFER);
    let prepared_rx = Arc::new(Mutex::new(prepared_rx));
    let (batch_tx, batch_rx) = mpsc::channel::<Work>(UPLOAD_PARALLEL);
    let batch_rx = Arc::new(Mutex::new(batch_rx));
    let results = Arc::new(StdMutex::new(Results::default()));

    let mut preparation = tokio::task::JoinSet::new();
    for _ in 0..PREPARE_PARALLEL {
        let (uploader, ids_rx, prepared_tx) =
            (uploader.clone(), ids_rx.clone(), prepared_tx.clone());
        preparation.spawn(async move {
            loop {
                let id = {
                    let mut ids = ids_rx.lock().await;
                    ids.recv().await
                };
                let Some(id) = id else { break };
                let prepared = prepare(&uploader, &id).await;
                if prepared_tx.send((id, prepared)).await.is_err() {
                    break;
                }
            }
        });
    }
    drop(prepared_tx);

    let mut uploading = tokio::task::JoinSet::new();
    for _ in 0..UPLOAD_PARALLEL {
        let (uploader, batch_rx, results, counter) = (
            uploader.clone(),
            batch_rx.clone(),
            results.clone(),
            counter.clone(),
        );
        uploading.spawn(async move {
            loop {
                let work = {
                    let mut batch = batch_rx.lock().await;
                    batch.recv().await
                };
                let Some(work) = work else { break };
                for (id, copy) in upload_work(uploader.clone(), work).await {
                    counter.tick();
                    results
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .finish(id, copy);
                }
            }
        });
    }

    let (batch_results, counter, prepared_rx, batch_tx) =
        (results.clone(), counter.clone(), prepared_rx, batch_tx);
    let batching = tokio::spawn(async move {
        let mut batch = Vec::new();
        let mut batch_bytes = 0usize;
        let mut batch_triangles = 0usize;
        loop {
            let work = {
                let mut prepared = prepared_rx.lock().await;
                prepared.recv().await
            };
            let Some((id, prepared)) = work else { break };
            match prepared {
                Ok(Prepared::Remembered(copy)) => {
                    counter.tick();
                    batch_results
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .finish(id, Ok(copy));
                }
                Err(error) => {
                    counter.tick();
                    batch_results
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .finish(id, Err(error));
                }
                Ok(Prepared::Gltf(gltf)) => {
                    let sized = triangle_count(&gltf).ok().filter(|triangles| {
                        *triangles <= MODEL_BATCH_TRIANGLES && gltf.len() <= MODEL_BATCH_BYTES
                    });
                    let Some(triangles) = sized else {
                        if !queue_batch(&batch_tx, std::mem::take(&mut batch)).await {
                            break;
                        }
                        batch_bytes = 0;
                        batch_triangles = 0;
                        if batch_tx.send(Work::Single(id, gltf)).await.is_err() {
                            break;
                        }
                        continue;
                    };
                    if !batch.is_empty()
                        && (batch.len() >= BATCH_ITEMS
                            || batch_bytes.saturating_add(gltf.len()) > MODEL_BATCH_BYTES
                            || batch_triangles.saturating_add(triangles) > MODEL_BATCH_TRIANGLES)
                    {
                        if !queue_batch(&batch_tx, std::mem::take(&mut batch)).await {
                            break;
                        }
                        batch_bytes = 0;
                        batch_triangles = 0;
                    }
                    batch_bytes = batch_bytes.saturating_add(gltf.len());
                    batch_triangles = batch_triangles.saturating_add(triangles);
                    batch.push((id, gltf));
                }
            }
        }
        let _ = queue_batch(&batch_tx, batch).await;
    });

    for id in ids {
        if ids_tx.send(id).await.is_err() {
            break;
        }
    }
    drop(ids_tx);
    while preparation.join_next().await.is_some() {}
    let _ = batching.await;
    while uploading.join_next().await.is_some() {}

    let mut results = results.lock().unwrap_or_else(|e| e.into_inner());
    let first_error = results.first_error.take();
    let doubled = std::mem::take(&mut results.doubled);
    (doubled, first_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terrain_assets::tests::{config as mock_config, serve, Mock};
    use serde_json::json;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    fn row(mesh: Value) -> Value {
        let mut row = vec![json!("Wall"); 11];
        row.push(mesh);
        Value::Array(row)
    }

    fn mesh(id: &str, marked: bool) -> Value {
        let mut m = vec![
            json!("SpecialMesh"),
            json!("FileMesh"),
            json!(id),
            json!(""),
            json!([1, 1, 1]),
            json!([0, 0, 0]),
            json!([1, 1, 1]),
        ];
        if marked {
            m.push(json!(true));
        }
        Value::Array(m)
    }

    fn config(data_dir: std::path::PathBuf, roblox_api_key: Option<String>) -> Config {
        Config {
            discord_token: String::new(),
            public_base_url: String::new(),
            http_bind: String::new(),
            http_max_inflight: 8,
            data_dir: data_dir.clone(),
            asset_cache_dir: data_dir,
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
            roblox_api_key,
            upload_proxy_url: None,
            upload_proxy_token: None,
            roblox_creator_group_id: None,
            terrain_colliders: Default::default(),
            terrain_pieces: Default::default(),
            terrain_textures: Default::default(),
            mesh_collision: Default::default(),
            light_boost: 1.0,
        }
    }

    fn test_dir(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("scprp-double-{name}-{}", std::process::id()))
    }

    fn ids(count: usize) -> BTreeSet<String> {
        (1..=count).map(|id| id.to_string()).collect()
    }

    async fn wait_for(mock: &Mock, downloads: usize, uploads: usize) -> bool {
        tokio::time::timeout(Duration::from_secs(4), async {
            while mock.source_downloads.load(Ordering::Relaxed) < downloads
                || mock.uploads_peak.load(Ordering::Relaxed) < uploads
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .is_ok()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn preparation_runs_ahead_of_batched_moderation() {
        let mock = serve(100).await;
        let dir = test_dir("pipeline");
        let _ = std::fs::remove_dir_all(&dir);
        let base = mock.base.lock().unwrap().clone();
        let uploader = Arc::new(
            Uploader::connect_to(&mock_config(dir.clone()), "key", &base)
                .await
                .unwrap(),
        );
        let total = 40;
        mock.processing_held.store(true, Ordering::Relaxed);
        let started = Instant::now();
        let running = tokio::spawn(double_all(
            uploader,
            ids(total),
            Progress::default().counter("test", total),
        ));

        assert!(
            wait_for(&mock, total, 2).await,
            "only {} downloaded and {} uploads started while moderation was held",
            mock.source_downloads.load(Ordering::Relaxed),
            mock.uploads_peak.load(Ordering::Relaxed)
        );
        assert_eq!(mock.uploads_done.load(Ordering::Relaxed), 0);
        mock.processing_held.store(false, Ordering::Relaxed);
        let (doubled, error) = running.await.unwrap();
        let took = started.elapsed();
        assert_eq!(doubled.len(), total);
        assert!(error.is_none(), "{error:?}");
        assert_eq!(
            mock.created(),
            2,
            "40 meshes should use two 20-mesh batches"
        );
        // Preparation still runs ahead while both batch operations are held.
        assert!(took < Duration::from_secs(6), "{took:?}");
        println!(
            "{total} double-sided meshes in {took:?}, peak {} uploads",
            mock.uploads_peak.load(Ordering::Relaxed)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn rate_limited_batches_are_not_reposted() {
        let mock = serve(100).await;
        let dir = test_dir("pace");
        let _ = std::fs::remove_dir_all(&dir);
        let base = mock.base.lock().unwrap().clone();
        let uploader = Arc::new(
            Uploader::connect_to(&mock_config(dir.clone()), "key", &base)
                .await
                .unwrap(),
        );
        // One batch, one explicit 429: a rate limit is still a dispatched
        // POST, so it must not be retried as a batch or as singletons.
        mock.fail_next_create_with_status(429);
        let (doubled, error) =
            double_all(uploader, ids(3), Progress::default().counter("test", 3)).await;
        assert_eq!(doubled.len(), 0);
        let error = error.expect("the rate-limited batch must report an error");
        assert!(error.contains("429"), "{error}");
        assert_eq!(mock.failed_creates(), 1);
        assert_eq!(mock.create_attempts(), 1, "one POST per batch, no retries");
        assert_eq!(mock.created(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn remembered_double_sided_ids_skip_download_and_upload() {
        let mock = serve(100).await;
        let dir = test_dir("cache");
        let _ = std::fs::remove_dir_all(&dir);
        let base = mock.base.lock().unwrap().clone();
        let uploader = Arc::new(
            Uploader::connect_to(&mock_config(dir.clone()), "key", &base)
                .await
                .unwrap(),
        );
        let wanted = ids(3);
        let counter = Progress::default().counter("test", wanted.len());
        let (first, error) = double_all(uploader.clone(), wanted.clone(), counter).await;
        assert!(error.is_none(), "{error:?}");
        assert_eq!(first.len(), 3);
        assert_eq!(mock.source_downloads.load(Ordering::Relaxed), 3);
        assert_eq!(mock.created(), 1);

        let (second, error) =
            double_all(uploader, wanted, Progress::default().counter("test", 3)).await;
        assert!(error.is_none(), "{error:?}");
        assert_eq!(second, first);
        assert_eq!(mock.source_downloads.load(Ordering::Relaxed), 3);
        assert_eq!(mock.created(), 1);
        for id in 1..=3 {
            let cached = std::fs::read_to_string(
                dir.join(format!("terrain_assets/user-1/double-sided-{id}.id")),
            )
            .unwrap();
            assert_eq!(cached, first[&id.to_string()]);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn one_failed_mesh_does_not_block_the_others_or_leak_its_response() {
        let mock = serve(100).await;
        let dir = test_dir("failure");
        let _ = std::fs::remove_dir_all(&dir);
        let base = mock.base.lock().unwrap().clone();
        let uploader = Arc::new(
            Uploader::connect_to(&mock_config(dir.clone()), "key", &base)
                .await
                .unwrap(),
        );
        let secret = "signed-url-that-must-not-be-logged";
        mock.fail_mesh("2", secret);
        let (doubled, error) =
            double_all(uploader, ids(3), Progress::default().counter("test", 3)).await;
        assert_eq!(doubled.len(), 2);
        assert!(doubled.contains_key("1") && doubled.contains_key("3"));
        assert!(!doubled.contains_key("2"));
        let error = error.expect("the failed mesh supplies the first error");
        assert!(error.contains("asset 2: HTTP 400"), "{error}");
        assert!(!error.contains(secret), "{error}");
        assert_eq!(mock.created(), 1);
        assert!(!dir.join("terrain_assets/user-1/double-sided-2.id").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_rejected_batch_is_not_reposted_as_singletons() {
        let mock = serve(100).await;
        let dir = test_dir("batch-fallback");
        let _ = std::fs::remove_dir_all(&dir);
        let base = mock.base.lock().unwrap().clone();
        let uploader = Arc::new(
            Uploader::connect_to(&mock_config(dir.clone()), "key", &base)
                .await
                .unwrap(),
        );
        mock.fail_next_create();
        let (doubled, error) = double_all(
            uploader.clone(),
            ids(3),
            Progress::default().counter("test", 3),
        )
        .await;
        assert_eq!(doubled.len(), 0);
        assert!(error.is_some(), "{error:?}");
        assert_eq!(mock.failed_creates(), 1);
        assert_eq!(mock.create_attempts(), 1, "no singleton re-post after 400");
        assert_eq!(mock.created(), 0);
        for id in 1..=3 {
            assert!(!dir
                .join(format!("terrain_assets/user-1/double-sided-{id}.id"))
                .exists());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn marks_are_dropped_without_a_key() {
        let mut items = vec![
            row(mesh("rbxassetid://5", true)),
            row(mesh("rbxassetid://6", false)),
            row(json!(false)),
        ];
        assert_eq!(
            apply(
                &config("./unused".into(), None),
                &mut items,
                &Progress::default()
            )
            .await,
            0
        );
        assert_eq!(items[0][11], mesh("rbxassetid://5", false));
        assert_eq!(items[1][11], mesh("rbxassetid://6", false));
        assert_eq!(items[2][11], json!(false));
    }

    /// Uploads a real double-sided copy: needs ROBLOX_API_KEY and
    /// DOUBLE_SIDED_MESH (a mesh id); caches in ./data like the bot.
    #[tokio::test]
    #[ignore]
    async fn uploads_a_double_sided_copy() {
        let key = std::env::var("ROBLOX_API_KEY").expect("ROBLOX_API_KEY");
        let id = std::env::var("DOUBLE_SIDED_MESH").expect("DOUBLE_SIDED_MESH");
        let mut items = vec![row(mesh(&format!("rbxassetid://{id}"), true))];
        let data = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data");
        assert_eq!(
            apply(&config(data, Some(key)), &mut items, &Progress::default()).await,
            1
        );
        let swapped = items[0][11][2].as_str().unwrap();
        assert_ne!(swapped, format!("rbxassetid://{id}"));
        println!("{id} -> {swapped}");
    }
}

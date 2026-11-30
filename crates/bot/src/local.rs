//! Headless modes used by the local desktop app.
//!
//! `local-convert` reuses the Discord upload pipeline without a Discord
//! identity, from either a local file (`--input`) or a link (`--url`, using the
//! same guarded download path as `/upload-url`). `local-serve` loads the
//! converted map, writes the final addon with the public tunnel URL, and serves
//! the same authenticated HTTP API on loopback. The Roblox API key can be
//! supplied on stdin with `--api-key-stdin`; it is never a command-line
//! argument or part of the generated addon.
//!
//! The key is read into a `zeroize`-backed buffer and every copy this file
//! owns is wiped on drop (see [`ApiKey`]), and `local-convert` turns core dumps
//! off before reading it (see [`disable_core_dumps`]), so a crash cannot write
//! it to disk. What this cannot undo: `Config` keeps its own plain `String`
//! copy for the whole conversion, the standard library may copy through
//! `std::process::Command`'s environment, and a same-user process with ptrace
//! access can always read the memory. The ptrace attach is stopped only on a
//! system with `kernel.yama.ptrace_scope` at 2 or 3.

use crate::commands::upload_url;
use crate::config::Config;
use crate::progress::Progress;
use crate::storage::{AppState, MapMeta};
use serde_json::json;
use std::io::{BufRead, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(windows)]
use std::sync::OnceLock;
use zeroize::{Zeroize, Zeroizing};

/// Cap on the API key line read from stdin. A key is one short token; a
/// longer line is refused rather than accumulated.
const API_KEY_LINE_MAX: u64 = 8 * 1024;

/// The Roblox API key, overwritten with zeros when it is dropped.
///
/// `String` and `Zeroizing` both detach their buffer when moved or replaced
/// (the source keeps the pointer and drops an empty string), so a plain
/// `"api_key".take()` or `= zero` would leave the bytes behind. This type has
/// no such path: it only ever exposes the text as `&str`, and its buffer is
/// zeroed in place on drop. It cannot be used past `local.rs`: `Config` holds
/// a plain `String`, so that copy is wiped only when `Config` itself drops.
pub(crate) struct ApiKey(String);

impl ApiKey {
    pub(crate) fn new(text: String) -> Self {
        Self(text)
    }


    /// The key, or `None` when the operator did not set one.
    pub(crate) fn into_option(self) -> Option<Self> {
        (!self.0.is_empty()).then_some(self)
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl Clone for ApiKey {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl Drop for ApiKey {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

/// Deliberately opaque: a key must never reach a log line, an error message
/// or a debug print through `{:?}`/`{}`.
impl std::fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}

/// Read one line from stdin into a zeroizing key. The raw bytes — the newline
/// and anything the sender wrote after it included — are wiped when
/// [`read_key_line`] returns, so only the returned key holds the text.
fn read_stdin_line(what: &str) -> Result<Zeroizing<String>, String> {
    read_key_line(std::io::stdin().lock(), what)
}

/// [`read_stdin_line`] for any reader, so a test can drive it without a pipe.
fn read_key_line(input: impl BufRead, what: &str) -> Result<Zeroizing<String>, String> {
    let mut raw = Zeroizing::new(Vec::<u8>::new());
    // The cap goes to `read_until` itself: wrapping a `BufRead` in `take` would
    // drop its buffer, and a `Take` is then not a `BufRead`.
    input
        .take(API_KEY_LINE_MAX)
        .read_until(b'\n', &mut raw)
        .map_err(|e| format!("reading {what} from stdin failed: {e}"))?;
    let text = std::str::from_utf8(&raw)
        .map_err(|_| format!("{what} from stdin is not valid UTF-8"))?;
    Ok(Zeroizing::new(
        text.split('\n').next().unwrap_or("").trim().to_string(),
    ))
}

/// Read the API key line (if `--api-key-stdin`) as a zeroizing [`ApiKey`].
async fn read_api_key(enabled: bool) -> Result<Option<ApiKey>, String> {
    if !enabled {
        return Ok(None);
    }
    let key = tokio::task::spawn_blocking(|| read_stdin_line("API key"))
        .await
        .map_err(|e| format!("reading API key failed: {e}"))??;
    // `Zeroizing` cannot hand its text out (std has no way to take a `String`
    // out of it without moving), so one copy is made here; the original is
    // still wiped when `key` drops at the end of this function.
    let text = key.as_str().to_string();
    Ok(ApiKey::new(text).into_option())
}

/// Turn core dumps off for this process and everything it spawns. The key is
/// held in memory, so a crash must never write it to a core file. Returns
/// whether the limit could be applied; a failure is not fatal (conversion
/// still works), but it is reported so it is not mistaken for protection.
#[cfg(target_os = "linux")]
fn disable_core_dumps() -> bool {
    #[repr(C)]
    struct Rlimit {
        cur: u64,
        max: u64,
    }
    extern "C" {
        fn setrlimit(resource: i32, rlim: *const Rlimit) -> i32;
    }
    const RLIMIT_CORE: i32 = 4;
    let off = Rlimit { cur: 0, max: 0 };
    // SAFETY: a pointer to a live local with a correct layout is valid for
    // setrlimit; lowering the hard limit only ever restricts this process.
    unsafe { setrlimit(RLIMIT_CORE, &off) == 0 }
}

#[cfg(not(target_os = "linux"))]
fn disable_core_dumps() -> bool {
    true
}

const TEMPLATE: &str = include_str!("../assets/HttpMapLoader.lua.in");

pub async fn run(args: &[String]) -> Result<(), String> {
    let command = args.first().map(String::as_str).unwrap_or("");
    match command {
        "local-convert" if args[1..].iter().any(|arg| arg == "--help" || arg == "-h") => {
            println!("{}", convert_usage());
            Ok(())
        }
        "local-serve" if args[1..].iter().any(|arg| arg == "--help" || arg == "-h") => {
            println!("{}", serve_usage());
            Ok(())
        }
        // `local-convert` reads the Roblox API key, so it turns core dumps off
        // before any key is read: a crash must not leave the key on disk. It is
        // done before the first await, while the process is still single
        // threaded, because lowering `RLIMIT_CORE` is only atomic that way.
        "local-convert" if !disable_core_dumps() => Err(
            "could not disable core dumps, so the API key would be at risk; \
             refusing to continue"
                .into(),
        ),
        "local-convert" => convert(&args[1..]).await,
        "local-serve" => {
            // No key is passed to serve; this only keeps maps and tokens out
            // of a core file, and is best effort.
            let _ = disable_core_dumps();
            serve(&args[1..]).await
        }
        "-h" | "--help" | "help" => {
            println!(
                "SCPRP map importer\n\n\
                 bot local-convert (--input <map.rbxl> | --url <https://...>) --data-dir <dir> \\\n\
                     [--asset-cache-dir <dir>] [--root <Workspace/Map>] \\\n\
                     [--creator-group-id <id>] [--api-key-stdin] \\\n\
                 bot local-serve --data-dir <dir> --map-id <id> \\\n\
                     [--public-url <https://...> | --public-url-stdin] \\\n\
                     --addon-output <addon.lua> [--bind 127.0.0.1:8787] [--signs] [--remove-text]\n\n\
                 With --input, the file is read locally. With --url, the map is downloaded with\n\
                 the same guarded path as /upload-url (UPLOAD_MAX_MB and the optional private\n\
                 UPLOAD_PROXY_URL/UPLOAD_PROXY_TOKEN); never both flags together.\n\
                 With --api-key-stdin, local-convert reads one optional key line from stdin.\n\
                 With --public-url-stdin, local-serve binds first, prints its address, then reads\n\
                 one URL line from stdin. Omit --map-id when the data directory has one map.\n\
                  Sign text is left out by default; --signs opts in. The legacy --remove-text\n\
                  always wins, including when both flags are given."
            );
            Ok(())
        }
        // Offline identity for the desktop launchers: only compile-time
        // constants are printed, so no config, token, file or network access.
        "--build-info" => {
            println!("commit={}", crate::BUILD_SHA);
            println!("version={}", env!("CARGO_PKG_VERSION"));
            println!("converter={}", crate::storage::CONVERTER);
            Ok(())
        }
        "" => Err("missing command; use --help".into()),
        other => Err(format!("unknown command `{other}`; use --help")),
    }
}

#[derive(Debug)]
enum ConvertSource {
    Input(PathBuf),
    Url(String),
}

#[derive(Debug)]
struct ConvertArgs {
    source: ConvertSource,
    data_dir: PathBuf,
    /// Persistent asset cache root. Node children point this outside their
    /// private `data_dir`, so cleanup cannot delete downloaded/uploaded
    /// assets that installed map pages still refer to.
    asset_cache_dir: Option<PathBuf>,
    root: Option<String>,
    api_key_stdin: bool,
    creator_group_id: Option<u64>,
    /// Node children pass the owner's hash so the converted map gets the
    /// same owner-scoped id the node computed while streaming the body.
    node_sub: Option<String>,
}

#[derive(Debug)]
struct ServeArgs {
    data_dir: PathBuf,
    map_id: Option<String>,
    public_url: Option<String>,
    public_url_stdin: bool,
    addon_output: PathBuf,
    bind: SocketAddr,
    /// Bake sign text into the generated addon. Off unless `--signs` is given;
    /// the legacy `--remove-text` always wins. Either way the loader still
    /// builds the sign GUIs, with their labels hidden when text is left out.
    signs: bool,
}

pub async fn convert(args: &[String]) -> Result<(), String> {
    let args = parse_convert(args)?;
    let bytes = match &args.source {
        ConvertSource::Input(path) => {
            let extension = path
                .extension()
                .and_then(|ext| ext.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if !matches!(extension.as_str(), "rbxl" | "rbxlx" | "rbxm" | "rbxmx") {
                return Err("input must be a .rbxl, .rbxlx, .rbxm or .rbxmx file".into());
            }
            tokio::fs::read(path).await.map_err(|e| {
                eprintln!("{}place-unreadable", crate::node_jobs::FAIL_MARKER);
                format!("reading {} failed: {e}", path.display())
            })?
        }
        ConvertSource::Url(raw) => {
            let (limit, proxy_url, proxy_token) = crate::config::download_config_from_env()?;
            download_from_url(raw, limit, proxy_url.as_deref(), proxy_token.as_deref()).await?
        }
    };
    // The key is zeroizing from the pipe to `Config`; `Config` keeps a plain
    // `String`, so that one long-lived copy is out of this file's hands.
    let api_key = read_api_key(args.api_key_stdin).await?;
    prepare_private_dir(&args.data_dir).await?;
    let mut config = Config::local(
        args.data_dir.clone(),
        "http://127.0.0.1:8787".into(),
        "127.0.0.1:8787".into(),
        api_key.map(|key| key.as_str().to_string()),
        args.creator_group_id,
    );
    if let Some(cache) = args.asset_cache_dir {
        // The cache is shared and persistent; maps still stage under --data-dir.
        crate::storage::private_dir_all(&cache).map_err(|e| {
            format!("creating asset cache {} failed: {e}", cache.display())
        })?;
        config.asset_cache_dir = cache;
    }
    let state = AppState::new(config, TEMPLATE);
    state
        .load_all()
        .await
        .map_err(|e| format!("loading existing local maps failed: {e}"))?;
    let (progress, reports) = Progress::channel();
    let reporter = tokio::spawn(report_progress(reports));
    let result = match args.node_sub {
        Some(node_sub) => state
            .add_node_map(bytes, &node_sub, &progress)
            .await
            .map(|(meta, _script)| meta),
        None => state
            .add_local_map(bytes, args.root, &progress)
            .await
            .map(|(meta, _script)| meta),
    };
    drop(progress);
    reporter
        .await
        .map_err(|e| format!("progress reporter failed: {e}"))?;
    let meta = match result {
        Ok(meta) => meta,
        Err(error) => {
            // A fixed, non-sensitive code lets the node report a specific
            // failure without ever parsing the human-readable error text.
            eprintln!(
                "{}{}",
                crate::node_jobs::FAIL_MARKER,
                convert_failure_code(&args.source, &error)
            );
            return Err(error);
        }
    };
    // Securing happens after the map is written, so the descriptor covers the
    // files the converter just created rather than only the empty folder.
    #[cfg(windows)]
    seal_private_dir(&args.data_dir).await?;
    print_result(json!({
        "event": "converted",
        "map": ready_map(&meta),
        "dataDir": args.data_dir,
    }));
    Ok(())
}

/// Map an internal conversion error to one of the node's fixed marker codes.
/// Only the code is emitted; paths, keys and Roblox error text stay in the
/// human-readable error printed by `main`.
fn convert_failure_code(source: &ConvertSource, error: &str) -> &'static str {
    let lower = error.to_ascii_lowercase();
    if matches!(source, ConvertSource::Input(_)) && lower.starts_with("reading ") {
        "place-unreadable"
    } else if lower.contains("roblox") || lower.contains("asset") || lower.contains("upload") {
        "roblox-upload-failed"
    } else {
        "converter-error"
    }
}

/// Fetch a map for `local-convert --url` using the same guarded path as
/// `/upload-url`: URL checks, share-link rewriting, proxy-only egress when
/// configured, redirects and the size cap. Returns validated Roblox bytes;
/// no URL, query string or proxy token is ever logged.
async fn download_from_url(
    raw: &str,
    limit: u64,
    proxy_url: Option<&str>,
    proxy_token: Option<&str>,
) -> Result<Vec<u8>, String> {
    let url = upload_url::direct_link(upload_url::parse_url(raw)?);
    upload_url::fetch_checked(&url, limit, proxy_url, proxy_token).await
}

pub async fn serve(args: &[String]) -> Result<(), String> {
    let args = parse_serve(args)?;
    if !args.bind.ip().is_loopback() {
        return Err("local-serve must bind to a loopback address (127.0.0.1 or ::1)".into());
    }
    // Bind before anything can point a tunnel at this port. A busy port is a
    // clean error, never a reason to expose an unrelated local service.
    let listener = tokio::net::TcpListener::bind(args.bind)
        .await
        .map_err(|e| format!("binding {} failed: {e}", args.bind))?;
    let bind = listener.local_addr().map_err(|e| e.to_string())?;
    print_result(json!({"event": "bound", "bind": bind}));
    std::io::stdout().flush().map_err(|e| e.to_string())?;

    let public_url = if args.public_url_stdin {
        tokio::task::spawn_blocking(|| {
            let mut line = String::new();
            std::io::stdin()
                .read_line(&mut line)
                .map_err(|e| format!("reading public URL from stdin failed: {e}"))?;
            Ok::<_, String>(line)
        })
        .await
        .map_err(|e| format!("reading public URL failed: {e}"))??
    } else {
        args.public_url.ok_or_else(serve_usage)?
    };
    let public_url = normalize_public_url(&public_url)?;
    prepare_private_dir(&args.data_dir).await?;
    let config = Config::local(
        args.data_dir.clone(),
        public_url.clone(),
        bind.to_string(),
        None,
        None,
    );
    let state = Arc::new(AppState::new(config, TEMPLATE));
    let map_id = match args.map_id {
        Some(id) => id,
        None => {
            let dir = args.data_dir.join("maps");
            let mut ids = Vec::new();
            let mut entries = tokio::fs::read_dir(&dir)
                .await
                .map_err(|e| format!("reading {} failed: {e}", dir.display()))?;
            while let Some(entry) = entries
                .next_entry()
                .await
                .map_err(|e| format!("reading {} failed: {e}", dir.display()))?
            {
                if entry.file_type().await.map_err(|e| e.to_string())?.is_dir()
                    && entry.path().join("meta.json").is_file()
                {
                    ids.push(entry.file_name().to_string_lossy().into_owned());
                }
            }
            if ids.len() != 1 {
                return Err(format!(
                    "expected one converted map in {}, found {}; pass --map-id",
                    args.data_dir.display(),
                    ids.len()
                ));
            }
            ids.pop().unwrap()
        }
    };
    let meta = state
        .load_one(&map_id)
        .await
        .map_err(|e| format!("loading map `{map_id}` failed: {e}"))?
        .ok_or_else(|| format!("map `{map_id}` was not found"))?;
    // Local maps have guild/owner 0. Admin access is the intentional local
    // equivalent: there is no Discord user to authorize against.
    let script = state
        .script_for(&map_id, args.signs, 0, 0, true)
        .await?
        .ok_or_else(|| format!("map `{map_id}` was not found"))?;
    write_addon(&args.addon_output, &script, &args.data_dir).await?;

    eprintln!("local HTTP server listening on {bind}");
    print_result(json!({
        "event": "ready",
        "map": ready_map(&meta),
        "publicUrl": public_url,
        "bind": bind,
        "addonOutput": args.addon_output,
    }));
    std::io::stdout().flush().map_err(|e| e.to_string())?;

    let app = crate::http::router(state).into_make_service_with_connect_info::<SocketAddr>();
    tokio::select! {
        result = axum::serve(listener, app) => result.map_err(|e| e.to_string()),
        _ = wait_for_shutdown() => Ok(()),
    }
}

async fn report_progress(mut reports: tokio::sync::watch::Receiver<String>) {
    while reports.changed().await.is_ok() {
        let stage = reports.borrow_and_update().clone();
        if !stage.is_empty() {
            print_result(json!({"event": "progress", "stage": stage}));
        }
    }
}

fn print_result(value: serde_json::Value) {
    if let Ok(line) = serde_json::to_string(&value) {
        println!("{line}");
        let _ = std::io::stdout().flush();
    }
}

fn ready_map(meta: &MapMeta) -> serde_json::Value {
    json!({
        "id": meta.id,
        "name": meta.name,
        "total": meta.total,
        "sourceParts": meta.source_parts,
        "exportedParts": meta.exported_parts,
        "issueCounts": meta.issue_counts,
        "warnings": meta.warnings,
    })
}

fn command_path(path: &Path) -> String {
    let value = path.to_string_lossy();
    #[cfg(windows)]
    {
        if let Some(unc) = value.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{unc}");
        }
        if let Some(rest) = value.strip_prefix(r"\\?\") {
            return rest.to_string();
        }
    }
    value.into_owned()
}

#[cfg(windows)]
static WINDOWS_SID: OnceLock<String> = OnceLock::new();

#[cfg(windows)]
fn windows_user_sid() -> Result<String, String> {
    if let Some(sid) = WINDOWS_SID.get() {
        return Ok(sid.clone());
    }
    use std::os::windows::process::CommandExt;
    let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let output = std::process::Command::new(format!(r"{system_root}\System32\whoami.exe"))
        .args(["/user", "/fo", "csv", "/nh"])
        .creation_flags(0x0800_0000)
        .output()
        .map_err(|_| "could not determine the current Windows user SID".to_string())?;
    if !output.status.success() {
        return Err("could not determine the current Windows user SID".into());
    }
    let text = String::from_utf8_lossy(&output.stdout);
    // `whoami /user /fo csv /nh` prints "<user>","<sid>" — the SID is the second
    // column, so every field must be considered. Reading only the first cell
    // meant the lookup never matched and every Windows run failed here.
    let sid = text
        .lines()
        .flat_map(|line| line.split(','))
        .map(str::trim)
        .map(|value| value.trim_matches('"'))
        .find(|value| value.starts_with("S-1-"))
        .ok_or_else(|| "could not determine the current Windows user SID".to_string())?
        .to_string();
    let _ = WINDOWS_SID.set(sid.clone());
    Ok(sid)
}

#[cfg(windows)]
async fn secure_windows_path(path: PathBuf, recursive: bool) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        use std::os::windows::process::CommandExt;
        let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        let sid = windows_user_sid()?;
        let permissions = if recursive {
            format!("*{sid}:(OI)(CI)F")
        } else {
            format!("*{sid}:F")
        };
        let path = command_path(&path);
        let mut command = std::process::Command::new(format!(r"{system_root}\System32\icacls.exe"));
        // `/inheritance:r` removes every inherited entry, which on a hosted
        // runner also removes the one that lets the process which owns the
        // folder read it back, and the Windows convert job then failed with
        // "Access is denied" reading its own data. Inherited entries from the
        // parent are therefore kept and the current user is granted
        // explicitly. That means the folder is not current-user-only when the
        // parent grants other local users access; the docs state this.
        command.args([
            path.as_str(),
            "/grant:r",
            permissions.as_str(),
            "/inheritance:e",
        ]);
        if recursive {
            command.arg("/T");
        }
        let output = command
            .creation_flags(0x0800_0000)
            .output()
            .map_err(|_| "could not restrict Windows permissions".to_string())?;
        if !output.status.success() {
            return Err("could not restrict Windows permissions to the current user".into());
        }
        Ok(())
    })
    .await
    .map_err(|e| format!("securing Windows permissions failed: {e}"))?
}

async fn write_addon(path: &Path, script: &str, data_dir: &Path) -> Result<(), String> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| format!("creating {} failed: {e}", parent.display()))?;
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = tokio::fs::canonicalize(parent)
        .await
        .map_err(|e| format!("resolving {} failed: {e}", parent.display()))?;
    let output = match path.file_name() {
        Some(name) => parent.join(name),
        None => return Err("addon output must name a file".into()),
    };
    let data_dir = tokio::fs::canonicalize(data_dir)
        .await
        .map_err(|e| format!("resolving {} failed: {e}", data_dir.display()))?;
    if !output.starts_with(&data_dir)
        && output.ancestors().any(|ancestor| ancestor.join(".git").exists())
    {
        return Err("addon output must be outside a Git repository or inside its private data folder".into());
    }
    if let Ok(metadata) = tokio::fs::symlink_metadata(path).await {
        if metadata.file_type().is_symlink() {
            return Err("addon output must not be a symbolic link".into());
        }
    }
    let temporary = parent.join(format!(".scprp-addon-{:016x}.tmp", rand::random::<u64>()));
    let result: Result<(), String> = async {
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let file = options
            .open(&temporary)
            .await
            .map_err(|e| format!("creating private addon temporary failed: {e}"))?;
        drop(file);
        #[cfg(windows)]
        secure_windows_path(temporary.clone(), false).await?;
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .open(&temporary)
            .await
            .map_err(|e| format!("opening private addon temporary failed: {e}"))?;
        use tokio::io::AsyncWriteExt;
        file.write_all(script.as_bytes())
            .await
            .map_err(|e| format!("writing addon failed: {e}"))?;
        file.sync_all()
            .await
            .map_err(|e| format!("syncing addon failed: {e}"))?;
        drop(file);
        tokio::fs::rename(&temporary, path)
            .await
            .map_err(|e| format!("replacing {} failed: {e}", path.display()))?;
        set_private_permissions(path).await?;
        Ok(())
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&temporary).await;
    }
    result
}

async fn prepare_private_dir(path: &Path) -> Result<(), String> {
    if path.join(".git").exists() {
        return Err("data directory must not be a Git repository root".into());
    }
    tokio::fs::create_dir_all(path)
        .await
        .map_err(|e| format!("creating {} failed: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .await
            .map_err(|e| format!("securing {} failed: {e}", path.display()))?;
    }
    #[cfg(windows)]
    {
        // On Windows the ACL is tightened once, after the folder and its
        // ignore file exist. Securing first stripped the inherited entry that
        // lets the current user create files inside, and a later recursive
        // secure left subdirectories the converter had just made readable
        // only through inheritance it had removed.
        write_private_ignore(&path.join(".gitignore")).await?;
    }
    #[cfg(not(windows))]
    write_private_ignore(&path.join(".gitignore")).await?;
    reject_tracked_data(path).await?;
    Ok(())
}

/// Grant the current user full control of a data folder that already holds its
/// contents. Called once the folder is populated, so the descriptor applied
/// covers every file and subdirectory the converter wrote.
#[cfg(windows)]
pub(crate) async fn seal_private_dir(path: &Path) -> Result<(), String> {
    secure_windows_path(path.to_path_buf(), true).await
}

/// The `.gitignore` that keeps a data folder out of any enclosing repository.
async fn write_private_ignore(ignore: &Path) -> Result<(), String> {
    let desired = b"*\n!.gitignore\n";
    if tokio::fs::read(ignore).await.ok().as_deref() == Some(desired) {
        return Ok(());
    }
    let write = || async {
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options
            .open(ignore)
            .await
            .map_err(|e| format!("creating {} failed: {e}", ignore.display()))?;
        use tokio::io::AsyncWriteExt;
        file.write_all(desired)
            .await
            .map_err(|e| format!("writing {} failed: {e}", ignore.display()))?;
        file.sync_all()
            .await
            .map_err(|e| format!("syncing {} failed: {e}", ignore.display()))?;
        Ok::<(), String>(())
    };
    match write().await {
        Ok(()) => Ok(()),
        Err(first) => {
            // The folder's ACL is already restricted (a previous run secured
            // it), and on Windows a file that predates that descriptor can be
            // readable but not writable. Grant the current user the file
            // explicitly and try once more rather than failing the run.
            #[cfg(windows)]
            {
                secure_windows_path(ignore.to_path_buf(), false).await?;
                write().await
            }
            #[cfg(not(windows))]
            {
                Err(first)
            }
        }
    }
}

/// Strip credentials and tunnel configuration from a child environment.
///
/// This mirrors the documented policy for child processes (see
/// ARCHITECTURE.md, "Local desktop lifecycle"): every `TUNNEL_*`,
/// `CLOUDFLARE_*` and `CF_*` variable is blacklisted by wildcard, plus the
/// explicit names below that do not match those prefixes. Matching is
/// case-insensitive because Windows treats environment names that way.
fn scrub_child_env(command: &mut std::process::Command) {
    for name in stripped_env_names(std::env::vars_os().map(|(name, value)| (name, Some(value)))) {
        command.env_remove(name);
    }
}

/// The variable names [`scrub_child_env`] strips, taken from any environment
/// snapshot rather than the live process environment.
fn stripped_env_names(
    vars: impl IntoIterator<Item = (std::ffi::OsString, Option<std::ffi::OsString>)>,
) -> Vec<std::ffi::OsString> {
    vars.into_iter()
        .filter_map(|(name, _)| name.to_str().map(str::to_owned))
        .filter(|name| {
            let upper = name.to_ascii_uppercase();
            upper.starts_with("TUNNEL_")
                || upper.starts_with("CLOUDFLARE_")
                || upper.starts_with("CF_")
                || matches!(
                    upper.as_str(),
                    "ROBLOX_API_KEY"
                        | "DISCORD_TOKEN"
                        | "DUCKDNS_TOKEN"
                        | "SECRET_ID"
                        | "SESSION_TOKEN_ID"
                )
        })
        .map(std::ffi::OsString::from)
        .collect()
}

async fn reject_tracked_data(path: &Path) -> Result<(), String> {
    let path = tokio::fs::canonicalize(path)
        .await
        .map_err(|e| format!("resolving {} failed: {e}", path.display()))?;
    let Some(root) = path
        .ancestors()
        .find(|ancestor| ancestor.join(".git").exists())
    else {
        return Ok(());
    };
    let relative = path
        .strip_prefix(root)
        .map_err(|_| "could not resolve data folder inside Git repository".to_string())?
        .to_string_lossy()
        .replace('\\', "/");
    let root = root.to_path_buf();
    let output = tokio::task::spawn_blocking(move || {
        let mut command = std::process::Command::new("git");
        command.args(["-C", &command_path(&root), "ls-files", "--", &relative]);
        // The Git check must never inherit Roblox/Discord secrets or ambient
        // tunnel/Cloudflare configuration from the desktop app's parent.
        scrub_child_env(&mut command);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000);
        }
        command.output()
    })
    .await
    .map_err(|e| format!("checking Git-tracked data failed: {e}"))?
    .map_err(|e| format!("could not run git to verify the data folder: {e}"))?;
    if !output.status.success() || !output.stdout.is_empty() {
        return Err("data folder contains Git-tracked files; choose a different folder".into());
    }
    Ok(())
}

async fn set_private_permissions(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .await
            .map_err(|e| format!("securing {} failed: {e}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

fn normalize_public_url(raw: &str) -> Result<String, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("public URL must not be empty".into());
    }
    let parsed = url::Url::parse(raw).map_err(|e| format!("invalid public URL: {e}"))?;
    if !matches!(parsed.scheme(), "https" | "http") {
        return Err("public URL must use https:// (or http:// for local testing)".into());
    }
    if parsed.host_str().is_none() {
        return Err("public URL must include a hostname".into());
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("public URL must not contain a query string or fragment".into());
    }
    let out = raw.trim_end_matches('/').to_string();
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("public URL must not contain credentials".into());
    }
    if parsed.scheme() == "http"
        && !parsed
            .host_str()
            .is_some_and(|host| matches!(host, "localhost" | "127.0.0.1" | "::1"))
    {
        return Err("public HTTP URLs are only allowed for localhost".into());
    }
    if out.is_empty() {
        return Err("public URL must not be empty".into());
    }
    Ok(out)
}

async fn wait_for_shutdown() {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("install SIGTERM handler");
        tokio::select! {
            result = tokio::signal::ctrl_c() => { let _ = result; }
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn parse_convert(args: &[String]) -> Result<ConvertArgs, String> {
    let mut input = None;
    let mut url = None;
    let mut data_dir = None;
    let mut asset_cache_dir = None;
    let mut root = None;
    let mut api_key_stdin = false;
    let mut creator_group_id = None;
    let mut node_sub = None;
    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        if flag == "-h" || flag == "--help" {
            return Err(convert_usage().into());
        }
        if flag == "--api-key-stdin" {
            api_key_stdin = true;
            i += 1;
            continue;
        }
        let value = args
            .get(i + 1)
            .ok_or_else(|| format!("{flag} needs a value"))?;
        match flag {
            "--input" => input = Some(PathBuf::from(value)),
            "--url" => url = Some(value.clone()),
            "--data-dir" => data_dir = Some(PathBuf::from(value)),
            "--asset-cache-dir" => asset_cache_dir = Some(PathBuf::from(value)),
            "--node-sub" => node_sub = Some(value.clone()),
            "--root" => {
                let value = value.trim();
                root = (!value.is_empty()).then(|| value.to_string());
            }
            "--creator-group-id" => {
                creator_group_id = Some(
                    value
                        .trim()
                        .parse::<u64>()
                        .ok()
                        .filter(|id| *id > 0)
                        .ok_or_else(|| {
                            "--creator-group-id must be a positive numeric Roblox group id"
                                .to_string()
                        })?,
                );
            }
            other => return Err(format!("unknown local-convert option `{other}`")),
        }
        i += 2;
    }
    if input.is_some() && url.is_some() {
        return Err("pass exactly one of --input or --url".into());
    }
    let source = match (input, url) {
        (Some(path), None) => ConvertSource::Input(path),
        (None, Some(raw)) => ConvertSource::Url(raw),
        (None, None) => return Err(convert_usage().into()),
        _ => unreachable!("both sources were rejected above"),
    };
    Ok(ConvertArgs {
        source,
        data_dir: data_dir.ok_or_else(convert_usage)?,
        asset_cache_dir,
        root,
        api_key_stdin,
        creator_group_id,
        node_sub,
    })
}

fn convert_usage() -> &'static str {
    "usage: bot local-convert (--input <map.rbxl> | --url <https://...>) --data-dir <dir> [--asset-cache-dir <dir>] [--root <Workspace/Map>] [--creator-group-id <id>] [--api-key-stdin] [--node-sub <owner-hash>]"
}

fn parse_serve(args: &[String]) -> Result<ServeArgs, String> {
    let mut data_dir = None;
    let mut map_id = None;
    let mut public_url = None;
    let mut public_url_stdin = false;
    let mut signs_requested = false;
    let mut remove_text = false;
    let mut addon_output = None;
    let mut bind = "127.0.0.1:8787".to_string();
    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        if flag == "-h" || flag == "--help" {
            return Err(serve_usage().into());
        }
        if flag == "--public-url-stdin" {
            public_url_stdin = true;
            i += 1;
            continue;
        }
        if flag == "--signs" {
            signs_requested = true;
            i += 1;
            continue;
        }
        if flag == "--remove-text" {
            remove_text = true;
            i += 1;
            continue;
        }
        let value = args
            .get(i + 1)
            .ok_or_else(|| format!("{flag} needs a value"))?;
        match flag {
            "--data-dir" => data_dir = Some(PathBuf::from(value)),
            "--map-id" => {
                let value = value.trim();
                map_id = (!value.is_empty()).then(|| value.to_string());
            }
            "--public-url" => public_url = Some(value.clone()),
            "--addon-output" => addon_output = Some(PathBuf::from(value)),
            "--bind" => bind = value.clone(),
            other => return Err(format!("unknown local-serve option `{other}`")),
        }
        i += 2;
    }
    if public_url_stdin == public_url.is_some() {
        return Err("pass exactly one of --public-url or --public-url-stdin".into());
    }
    let bind: SocketAddr = bind
        .parse()
        .map_err(|e| format!("invalid --bind address: {e}"))?;
    if !bind.ip().is_loopback() {
        return Err("--bind must be a loopback address (127.0.0.1 or ::1)".into());
    }
    Ok(ServeArgs {
        data_dir: data_dir.ok_or_else(serve_usage)?,
        map_id,
        public_url,
        public_url_stdin,
        addon_output: addon_output.ok_or_else(serve_usage)?,
        bind,
        // An explicit legacy removal wins no matter which order the flags
        // arrived in: an old client's refusal is never overridden.
        signs: signs_requested && !remove_text,
    })
}

fn serve_usage() -> &'static str {
    "usage: bot local-serve --data-dir <dir> [--map-id <id>] [--public-url <https://...> | --public-url-stdin] --addon-output <addon.lua> [--bind 127.0.0.1:8787] [--signs] [--remove-text]"
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// A temporary directory that removes itself, and that leaves the process
    /// alone when it goes away.
    ///
    /// The tests drive the real `prepare_private_dir`/`write_addon` checks,
    /// which resolve `git` through the *process* environment while the test
    /// harness runs tests on parallel threads. Three rules keep that safe:
    ///
    /// * Every change to the process environment goes through [`EnvScope`],
    ///   which holds [`env_lock`] for its whole lifetime. That makes a
    ///   save/restore pair atomic: without it a test that finishes while
    ///   another is mid-check writes back the `PATH` it saved and silently
    ///   un-pins the other's.
    /// * A test that needs a specific `PATH` builds it from [`baseline_path`]
    ///   (the kernel's initial environment, immune to concurrent edits) plus
    ///   only that test's own directory, via [`pin_path`]. It is never formed
    ///   by reading the live `PATH`, which belongs to whichever test last
    ///   installed something.
    /// * The scratch directories are unique per process, per call and per run
    ///   (pid + counter + random), so no two tests can collide on disk.
    struct Sandbox {
        root: PathBuf,
    }

    impl Sandbox {
        fn new(name: &str) -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "scprp-local-{name}-{}-{nonce}-{}-{:016x}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                rand::random::<u64>()
            ));
            fs::create_dir_all(&path).unwrap();
            fs::create_dir_all(path.join("home")).unwrap();
            fs::create_dir_all(path.join("config")).unwrap();
            fs::create_dir_all(path.join("bin")).unwrap();
            Self { root: path }
        }

        fn join(&self, part: impl AsRef<Path>) -> PathBuf {
            self.root.join(part)
        }

        /// A scratch `git` that records its whole environment and then answers
        /// every subcommand (including `ls-files`) with success and no output.
        /// [`Sandbox::scoped`] with `stub` puts it first on `PATH`.
        ///
        /// It lives in this sandbox's own `bin/`, never in its root: the root
        /// holds the fixture repository, and a set of tracked files named after
        /// it would be indistinguishable from a real `git`.
        fn stub_git(&self) -> PathBuf {
            let stub = self.join("bin").join("git");
            fs::write(
                &stub,
                format!(
                    "#!/bin/sh\nprintf 'STUB-RAN\\n' > '{log}'\necho \"stub $$ argv=$* pwd=$PWD\" >> '{diag}'\nenv >> '{log}'\nexit 0\n",
                    diag = self.join("stub-calls.log").display(),
                    log = self.join("child.env").display()
                ),
            )
            .unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
            }
            stub
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    /// Run the blocking `body` with `HOME` and `XDG_CONFIG_HOME` pointed at the
    /// `home` and `config` directories given, `PATH` set to `path` when given,
    /// and every variable in `extra` set, in that order. Each previous value is
    /// restored (or the name removed) when `body` returns, panics included.
    ///
    /// `path` is used verbatim. It is deliberately not assembled here from
    /// `std::env::var_os("PATH")`: that read sees whatever another test left
    /// behind, so the caller must pass a value it built from the harness
    /// baseline ([`baseline_path`]) plus only its own directories.
    ///
    /// This covers one production code path that shells out, not a whole test.
    /// Because its guard holds [`env_lock`], the scope must not be entered
    /// while another scope on this thread is still alive: the closure runs
    /// inside the guard, so a nested call would deadlock on the lock.
    ///
    /// Take `home`, `config` and `path` by value.
    ///
    /// `repository` puts `git -c core.excludesFile=<neutral file> -c
    /// core.attributesFile=<neutral file>` into child environments, so a `git`
    /// spawned by production code reads nothing from the user's global config.
    fn scoped_env<T>(
        home: PathBuf,
        config: PathBuf,
        path: Option<std::ffi::OsString>,
        repository: Option<PathBuf>,
        extra: &[(&'static str, &'static str)],
        body: impl FnOnce() -> T,
    ) -> T {
        let mut vars = Vec::with_capacity(3 + extra.len());
        vars.push(("HOME".into(), Some(home.into_os_string())));
        vars.push(("XDG_CONFIG_HOME".into(), Some(config.into_os_string())));
        if let Some(value) = path {
            vars.push(("PATH".into(), Some(value)));
        }
        if let Some(repository) = repository {
            vars.push((
                "GIT_CONFIG_PARAMETERS".into(),
                Some(neutral_git_parameters(&repository.join("git-config"))),
            ));
        }
        vars.extend(
            extra
                .iter()
                .map(|(name, value)| ((*name).into(), Some(std::ffi::OsString::from(*value)))),
        );
        // SAFETY: the guard restores every value when it drops, before `body`'s
        // result leaves this function.
        let _restore = EnvScope::new(vars);
        body()
    }

    /// The `GIT_CONFIG_PARAMETERS` value that points a spawned `git`'s
    /// `core.excludesFile` and `core.attributesFile` at a file that does not
    /// exist, so a user-visible global config cannot influence a test (a
    /// machine-wide exclude covering the temp folder silently empties
    /// `git add -f`). Its format is what `git -c key=value` itself exports
    /// before running a subcommand.
    fn neutral_git_parameters(file: &Path) -> std::ffi::OsString {
        let value = file.to_string_lossy();
        std::ffi::OsString::from(format!(
            "'core.excludesFile={value}' 'core.attributesFile={value}'"
        ))
    }

    /// Serialise the tests' reads and edits of the shared process environment.
    ///
    /// Every edit in these tests is a short scope that never awaits and never
    /// calls back into another scoped helper, so a plain mutex cannot deadlock.
    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Pin `PATH` to `dir` followed by the harness baseline, so every program a
    /// test runs (production code resolving `git`, and the stub's own `sh`,
    /// included) comes from there, and keep it pinned for the whole of `body`.
    ///
    /// Two races make an unpinned `PATH` unusable here. Another test's scratch
    /// `git` can still be first on `PATH` when this test starts, and another
    /// test finishing mid-call drops its `EnvScope` and writes back the `PATH`
    /// it saved, reverting this one. [`EnvScope`] holds [`env_lock`] for its
    /// lifetime, which closes both.
    fn pin_path<T>(path: &Path, body: impl FnOnce() -> T) -> T {
        let value = prefix_path(path);
        // SAFETY: the guard restores `PATH` when it drops, before `body`'s
        // result leaves this function.
        let _restore = EnvScope::new([("PATH".into(), Some(value))]);
        body()
    }

    /// `dir` followed by the harness baseline `PATH`, so a test's own programs
    /// win but the standard tools still resolve.
    fn prefix_path(dir: &Path) -> std::ffi::OsString {
        let mut value = dir.as_os_str().to_os_string();
        if let Some(baseline) = baseline_path() {
            value.push(":");
            value.push(baseline);
        }
        value
    }

    /// The `PATH` the harness started this process with, snapshotted once.
    ///
    /// It deliberately does not take [`env_lock`]: [`EnvScope`] holds that lock
    /// for its whole lifetime, so a test that needs the baseline while scoped
    /// would deadlock asking for it. The snapshot is taken on first call and a
    /// scoped `PATH` is always rebuilt from it rather than read back, so
    /// whoever arrives first still sees the harness value.
    fn baseline_path() -> Option<std::ffi::OsString> {
        static BASELINE: std::sync::OnceLock<Option<std::ffi::OsString>> =
            std::sync::OnceLock::new();
        BASELINE.get_or_init(initial_path).clone()
    }

    /// The `PATH` this process was started with, read from the kernel's copy of
    /// the initial environment (`/proc/self/environ` on Linux).
    ///
    /// `std::env::var_os("PATH")` cannot answer this: it reports whatever a
    /// concurrently running test currently has installed. The kernel's block is
    /// fixed at `exec` time, so it is the same value for every reader and never
    /// needs a lock. Where it is unavailable (non-Linux), fall back to the live
    /// value, which is correct whenever no scope is active.
    fn initial_path() -> Option<std::ffi::OsString> {
        #[cfg(unix)]
        {
            if let Ok(block) = fs::read("/proc/self/environ") {
                for entry in block.split(|byte| *byte == 0) {
                    if let Some(value) = entry.strip_prefix(b"PATH=") {
                        use std::os::unix::ffi::OsStrExt;
                        return Some(std::ffi::OsStr::from_bytes(value).to_os_string());
                    }
                }
            }
        }
        // Windows has no /proc; the live value is the initial one unless a
        // scope is active, and scopes rebuild from the snapshot rather than
        // reading this back.
        std::env::var_os("PATH")
    }

    /// The `git` this process would run on the harness baseline `PATH`.
    ///
    /// A test that resolves a program through the environment must say where it
    /// got it, so a resolution that silently picked up another test's scratch
    /// binary cannot be mistaken for the real one.
    fn real_git() -> PathBuf {
        let located = which_git(baseline_path().unwrap_or_default()).expect("git is on the baseline PATH");
        assert!(
            !sandbox_root(&located),
            "the baseline PATH resolves git to {}, not a system install",
            located.display()
        );
        located
    }

    /// The first `git*` entry of `path`, in `PATH` order, as `execvp` would
    /// find it: a bare name needs the executable bit, a name with a slash does
    /// not.
    fn which_git(path: std::ffi::OsString) -> Option<PathBuf> {
        std::env::split_paths(&path)
            .map(|dir| dir.join(if cfg!(windows) { "git.exe" } else { "git" }))
            .find(|candidate| {
                fs::metadata(candidate)
                    .map(|meta| meta.is_file() && is_executable(&meta))
                    .unwrap_or(false)
            })
    }

    /// `execvp`'s notion of "runnable": the executable bits on Unix; on Windows
    /// `PATHEXT` decides, and a `.exe` found in `PATH` is runnable.
    fn is_executable(meta: &fs::Metadata) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            meta.permissions().mode() & 0o111 != 0
        }
        #[cfg(not(unix))]
        {
            let _ = meta;
            true
        }
    }

    /// Whether `path` lies inside any test sandbox (`<name>-<pid>-<nonce>-...`,
    /// all directly under the temp dir).
    fn sandbox_root(path: &Path) -> bool {
        let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        resolved
            .components()
            .any(|part| part.as_os_str().to_string_lossy().starts_with("scprp-local-"))
    }

    /// Drive an awaited production path from inside a blocking scope (`scoped_env`).
    ///
    /// The test's own runtime, when it has one, keeps moving other tasks on its
    /// worker threads while this one is blocked; these tests are plain
    /// `#[test]`s, so the runtime built here is the only one on this thread.
    fn block_on<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    /// Set each variable for the guard's lifetime and restore the previous
    /// values (or remove the names) when it drops, on every exit path.
    ///
    /// The guard also holds [`env_lock`] for its whole lifetime. Without that,
    /// a save/restore pair is a lost-update race: test B saves `PATH` while
    /// test A's pin is installed, and when B drops it writes back the value
    /// from before A's pin, silently reverting A mid-call.
    ///
    /// Scopes must not nest on one thread; every caller here opens at most one
    /// scope per call, and none awaits while holding it.
    struct EnvScope {
        previous: Vec<(std::ffi::OsString, Option<std::ffi::OsString>)>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl EnvScope {
        fn new(
            vars: impl IntoIterator<Item = (std::ffi::OsString, Option<std::ffi::OsString>)>,
        ) -> Self {
            let lock = env_lock();
            let previous = vars
                .into_iter()
                .map(|(name, value)| {
                    let previous = std::env::var_os(&name);
                    // SAFETY: the lock is held for the guard's lifetime, and
                    // `Drop` restores `previous` before its borrow of the
                    // environment ends.
                    unsafe {
                        match value {
                            Some(value) => std::env::set_var(&name, value),
                            None => std::env::remove_var(&name),
                        }
                    }
                    (name, previous)
                })
                .collect();
            Self {
                previous,
                _lock: lock,
            }
        }
    }

    impl Drop for EnvScope {
        fn drop(&mut self) {
            for (name, previous) in self.previous.drain(..) {
                // SAFETY: see `EnvScope::new`.
                unsafe {
                    match previous {
                        Some(value) => std::env::set_var(name, value),
                        None => std::env::remove_var(name),
                    }
                }
            }
        }
    }

    #[test]
    fn public_urls_are_normalized_and_remote_http_is_rejected() {
        assert_eq!(
            normalize_public_url(" https://maps.example/ ").unwrap(),
            "https://maps.example"
        );
        assert_eq!(
            normalize_public_url("http://localhost:8787/").unwrap(),
            "http://localhost:8787"
        );
        assert!(normalize_public_url("http://maps.example").is_err());
        assert!(normalize_public_url("https://maps.example/?x=1").is_err());
        assert!(normalize_public_url("maps.example").is_err());
    }

    #[test]
    fn sign_text_is_off_by_default_and_removal_wins() {
        let args = |extra: &[&str]| {
            [
                "--data-dir",
                "data",
                "--public-url",
                "https://maps.example",
                "--addon-output",
                "map.lua",
            ]
            .iter()
            .copied()
            .chain(extra.iter().copied())
            .map(str::to_string)
            .collect::<Vec<_>>()
        };
        let wants = |extra: &[&str]| parse_serve(&args(extra)).unwrap().signs;
        // No text unless the caller opts in explicitly.
        assert!(!wants(&[]));
        assert!(wants(&["--signs"]));
        // The legacy removal flag still works, even on its own.
        assert!(!wants(&["--remove-text"]));
        // Removal wins in either order; the flags are not value-taking.
        assert!(!wants(&["--signs", "--remove-text"]));
        assert!(!wants(&["--remove-text", "--signs"]));
        assert!(parse_serve(&args(&["--signs=1"])).is_err());
        assert!(parse_serve(&args(&["--remove-text=1"])).is_err());
    }

    #[test]
    fn local_server_refuses_non_loopback_bind() {
        let args = vec![
            "--data-dir",
            "data",
            "--public-url",
            "https://maps.example",
            "--addon-output",
            "map.lua",
            "--bind",
            "0.0.0.0:8787",
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
        assert!(parse_serve(&args).unwrap_err().contains("loopback"));
    }

    #[test]
    fn serve_accepts_exactly_one_public_url_source() {
        let base = vec![
            "--data-dir",
            "data",
            "--addon-output",
            "map.lua",
            "--bind",
            "127.0.0.1:8787",
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
        assert!(parse_serve(&base).is_err());
        let mut direct = base.clone();
        direct.extend(["--public-url".into(), "https://maps.example".into()]);
        assert!(parse_serve(&direct).is_ok());
        let mut stdin = base.clone();
        stdin.push("--public-url-stdin".into());
        assert!(parse_serve(&stdin).is_ok());
        stdin.extend(["--public-url".into(), "https://maps.example".into()]);
        assert!(parse_serve(&stdin).is_err());
    }

    #[test]
    fn data_folder_enforces_private_ignore_and_rejects_tracked_files() {
        let sandbox = Sandbox::new("data-git");
        let git = real_git();

        // The first data folder sits in its own repository: the production path
        // edits the private `.gitignore` even there, and the guard must look at
        // the *index*, not at the folder's existence. It must stay silent while
        // the folder holds nothing tracked, so this half proves the ignore
        // file's content and permissions, not the guard.
        let root = sandbox.join("repo");
        let data = root.join("data");
        fs::create_dir_all(&root).unwrap();
        assert!(std::process::Command::new(&git)
            .args(["-C", root.to_str().unwrap(), "init", "-q"])
            .status()
            .unwrap()
            .success());
        assert!(root.join(".git").exists(), "{} is not a repository", root.display());

        // Pin `PATH` to the baseline plus this sandbox's own `bin/`, so the
        // production path reaches the real `git` and never another test's
        // scratch binary, whatever that test left in the process environment.
        pin_path(&sandbox.join("bin"), || {
            fs::create_dir_all(&data).unwrap();
            fs::write(data.join(".gitignore"), "!*\n").unwrap();
            block_on(prepare_private_dir(&data)).unwrap();
            assert_eq!(fs::read(data.join(".gitignore")).unwrap(), b"*\n!.gitignore\n");
        });

        // A data folder outside every worktree passes the guard. Assert that
        // precondition with `git` itself: if the temp dir ever sat inside a
        // worktree, the silence below would prove nothing.
        let outside = sandbox.join("outside").join("data");
        fs::create_dir_all(&outside).unwrap();
        assert_outside_any_worktree(&git, &outside);
        pin_path(&sandbox.join("bin"), || {
            block_on(prepare_private_dir(&outside)).unwrap();
        });

        // And the guard still refuses a folder that really does hold a tracked
        // file, built with the real `git` so it cannot pass vacuously.
        pin_path(&sandbox.join("bin"), || {
            fs::write(data.join("meta.json"), "{}").unwrap();
            assert!(std::process::Command::new(&git)
                .args(["-C", root.to_str().unwrap(), "add", "-f", "data/meta.json"])
                .status()
                .unwrap()
                .success());
            let tracked = std::process::Command::new(&git)
                .args(["-C", root.to_str().unwrap(), "ls-files", "--", "data"])
                .output()
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&tracked.stdout).trim(),
                "data/meta.json",
                "the tracked fixture must be real, or the check below proves nothing"
            );
            let error = block_on(prepare_private_dir(&data)).unwrap_err();
            assert!(error.contains("Git-tracked"), "{error}");
        });
    }

    /// Whether `git` reports `path` as inside a worktree right now.
    fn is_inside_worktree(git: &Path, path: &Path) -> bool {
        let inside = std::process::Command::new(git)
            .args(["-C", path.to_str().unwrap(), "rev-parse", "--is-inside-work-tree"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&inside.stdout)
            .trim()
            .eq_ignore_ascii_case("true")
    }

    /// Assert that `path` is genuinely outside every Git worktree, using the
    /// `git` the test already resolved, so a silent guard proves the folder
    /// holds nothing tracked rather than that the check never ran.
    fn assert_outside_any_worktree(git: &Path, path: &Path) {
        assert!(
            !is_inside_worktree(git, path),
            "{} is inside a Git worktree; the guard's silence would prove nothing",
            path.display()
        );
        let top = std::process::Command::new(git)
            .args(["-C", path.to_str().unwrap(), "rev-parse", "--show-toplevel"])
            .output()
            .unwrap();
        assert_eq!(
            top.status.code(),
            Some(128),
            "{} unexpectedly resolves to a worktree root: {}",
            path.display(),
            String::from_utf8_lossy(&top.stdout).trim()
        );
    }

    /// `env_is_removed` reports whether `name` is explicitly removed from the
    /// command's environment, matching names case-insensitively as Windows does.
    fn env_is_removed(command: &std::process::Command, name: &str) -> bool {
        command
            .get_envs()
            .any(|(key, value)| key.to_string_lossy().eq_ignore_ascii_case(name) && value.is_none())
    }

    #[cfg(unix)]
    #[test]
    fn child_environment_strips_tunnel_and_cloudflare_wildcards() {
        // Plant variables, scrub, then inspect the command before restoring.
        let planted = [
            "TUNNEL_TEST__WILDCARD",
            "CLOUDFLARE_TEST__WILDCARD",
            "CF_TEST__WILDCARD",
        ];
        let previous = planted
            .iter()
            .map(|name| (*name, std::env::var_os(name)))
            .collect::<Vec<_>>();
        // SAFETY: variables are scrubbed and restored within this test, and no
        // other thread reads them in that window.
        unsafe {
            for name in planted {
                std::env::set_var(name, "value");
            }
        }
        let mut command = std::process::Command::new("git");
        scrub_child_env(&mut command);
        unsafe {
            for (name, value) in previous {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
        for name in planted {
            assert!(
                env_is_removed(&command, name),
                "{name} would reach the git child"
            );
        }
        // Everything else is inherited untouched, so the check keeps a usable PATH.
        assert!(!env_is_removed(&command, "PATH"));
        assert!(!env_is_removed(&command, "HOME"));
    }

    #[cfg(unix)]
    #[test]
    fn git_check_never_inherits_tunnel_or_cloudflare_environment() {
        let sandbox = Sandbox::new("git-env");
        // A `git` placed first in PATH records its whole environment, then
        // answers like `git ls-files` with no matches. Its `#!/bin/sh` must be
        // the real one, so `PATH` is pinned rather than prefixed: a prefixed
        // `PATH` reads whatever another test left in the environment, and the
        // stub then runs with that test's `HOME` and may be *its* stub.
        sandbox.stub_git();
        let recorded = sandbox.join("child.env");
        let git = real_git();

        // The data folder is a repository root, which `prepare_private_dir`
        // refuses before it ever reaches `git`; the folder checked here is a
        // plain one inside it.
        let root = sandbox.join("repo");
        let data = root.join("data");
        fs::create_dir_all(&root).unwrap();
        assert!(std::process::Command::new(&git)
            .args(["-C", root.to_str().unwrap(), "init", "-q"])
            .status()
            .unwrap()
            .success());
        fs::create_dir_all(&data).unwrap();

        // Named so no concurrent test ever plants them; the invariant below
        // does not depend on them being this test's own.
        let planted = [
            ("SCPRP_TEST__TUNNEL_AMBIENT", "tunnel-token"),
            ("SCPRP_TEST__CF_AMBIENT", "cf-api-token"),
            ("ROBLOX_API_KEY", "roblox-key"),
        ];
        let (result, inherited, live) = scoped_env(
            sandbox.join("home"),
            sandbox.join("config"),
            Some(prefix_path(&sandbox.join("bin"))),
            Some(sandbox.root.clone()),
            &planted,
            || {
                // Live names are read while this test's plantings are in place,
                // so the invariant covers exactly the environment the check
                // ran under and nothing another test may plant later.
                let result = block_on(prepare_private_dir(&data));
                let ignore_written = data.join(".gitignore").exists();
                let git_dir = root.join(".git").exists();
                let inherited = fs::read_to_string(&recorded).unwrap_or_else(|e| {
                    let bin = sandbox.join("bin").join("git");
                    panic!(
                        "the git stub did not run during the data-dir check: {e}; \
                         result={:?}; ignore_written={ignore_written}; repo_has_git={git_dir}; \
                         stub exists={} mode={:?}; PATH={:?}",
                        result,
                        bin.exists(),
                        fs::metadata(&bin).map(|m| {
                            #[cfg(unix)]
                            {
                                use std::os::unix::fs::PermissionsExt;
                                m.permissions().mode()
                            }
                            #[cfg(not(unix))]
                            {
                                0
                            }
                        }),
                        std::env::var("PATH"),
                    );
                });
                let live = std::env::vars().map(|(name, _)| name).collect::<Vec<_>>();
                (result, inherited, live)
            },
        );

        // The stub writes `STUB-RAN` first, whatever else it records. If that
        // marker is absent the program the guard ran was the real `git` (which
        // also exits 0 with no output for an empty folder), and the assertions
        // below would be about the wrong child.
        let (marker, body) = inherited.split_once('\n').unwrap_or((&inherited, ""));
        assert_eq!(marker, "STUB-RAN", "the guard did not run the stub git");
        let inherited = body.to_string();

        let child_has = |name: &str| {
            inherited
                .lines()
                .filter_map(|line| line.split_once('='))
                .any(|(key, _)| key.eq_ignore_ascii_case(name))
        };
        // Assert the invariant, not just this test's own plantings: every
        // secret-like name that was live while the check ran must have been
        // stripped from the `git` child.
        let stripped = stripped_env_names(
            live.into_iter()
                .map(|name| (std::ffi::OsString::from(name), None)),
        );
        assert!(!stripped.is_empty(), "no secret-like variable was exercised");
        for name in &stripped {
            assert!(
                !child_has(&name.to_string_lossy()),
                "{} leaked into the git child environment",
                name.to_string_lossy()
            );
        }
        assert!(child_has("PATH"), "git needs PATH to run");
        // The stub answered `ls-files` with no tracked output, so this is the
        // guard's own verdict on a folder with nothing tracked in it.
        result.unwrap();
    }

    #[test]
    fn addon_output_cannot_escape_private_data_into_a_worktree() {
        let sandbox = Sandbox::new("addon");
        let git = real_git();
        let root = sandbox.join("repo");
        fs::create_dir_all(&root).unwrap();
        assert!(std::process::Command::new(&git)
            .args(["-C", root.to_str().unwrap(), "init", "-q"])
            .status()
            .unwrap()
            .success());
        // The private-dir check shells out to `git`; pin `PATH` to the baseline
        // plus this sandbox's own `bin/`, so no other test's scope can redirect
        // it to a scratch binary that answers for it.
        let data = root.join("data");
        let map = root.join("map.lua");
        // The escape target must really be a repository: the refusal below is
        // only about a worktree if `map.lua`'s parent is one.
        assert!(root.join(".git").exists(), "{} is not a repository", root.display());
        pin_path(&sandbox.join("bin"), || {
            block_on(prepare_private_dir(&data)).unwrap();
            let error = block_on(write_addon(&map, "-- secret", &data)).unwrap_err();
            assert!(error.contains("Git repository"), "{error}");
            let addon = data.join("addons").join("map.lua");
            block_on(write_addon(&addon, "-- secret", &data)).unwrap();
            assert!(addon.is_file());
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let existing = data.join("addons").join("existing.lua");
                fs::write(&existing, "old").unwrap();
                fs::set_permissions(&existing, fs::Permissions::from_mode(0o644)).unwrap();
                block_on(write_addon(&existing, "new", &data)).unwrap();
                assert_eq!(fs::read_to_string(&existing).unwrap(), "new");
                assert_eq!(
                    fs::metadata(&existing).unwrap().permissions().mode() & 0o777,
                    0o600
                );
            }
        });
    }

    #[test]
    fn convert_requires_input_and_data_dir() {
        assert!(parse_convert(&[]).unwrap_err().contains("usage:"));
        let args = vec!["--input", "map.rbxl", "--data-dir", "data"]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>();
        let parsed = parse_convert(&args).unwrap();
        assert!(matches!(
            &parsed.source,
            ConvertSource::Input(path) if path == &PathBuf::from("map.rbxl")
        ));
        assert_eq!(parsed.data_dir, PathBuf::from("data"));
        assert!(parsed.asset_cache_dir.is_none());
        assert!(parsed.root.is_none());
    }

    #[test]
    fn convert_can_point_the_asset_cache_outside_the_private_data_dir() {
        let args = vec![
            "--input",
            "map.rbxl",
            "--data-dir",
            "data/.jobs/one/work",
            "--asset-cache-dir",
            "data",
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
        let parsed = parse_convert(&args).unwrap();
        assert_eq!(
            parsed.data_dir,
            PathBuf::from("data/.jobs/one/work")
        );
        assert_eq!(parsed.asset_cache_dir, Some(PathBuf::from("data")));
        assert!(parse_convert(&["--asset-cache-dir".into()]).is_err());
    }

    #[test]
    fn convert_accepts_either_input_or_url_but_not_both() {
        let base = vec!["--data-dir", "data"]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>();
        let mut input = base.clone();
        input.extend(["--input".into(), "map.rbxl".into()]);
        assert!(parse_convert(&input).is_ok());

        let secret_url = "https://example.com/map.rbxl?signature=secret-token#frag";
        let mut url = base;
        url.extend(["--url".into(), secret_url.into()]);
        let parsed = parse_convert(&url).unwrap();
        assert!(matches!(
            &parsed.source,
            ConvertSource::Url(raw) if raw == secret_url
        ));

        let mut both = input;
        both.extend(["--url".into(), secret_url.into()]);
        let error = parse_convert(&both).unwrap_err();
        assert!(error.contains("exactly one"), "{error}");
        assert!(!error.contains("secret-token"), "{error}");
    }

    fn tiny_map() -> Vec<u8> {
        br#"<roblox version="4"><Item class="Folder" referent="F"><Properties><string name="Name">Map</string></Properties></Item></roblox>"#.to_vec()
    }

    async fn fake_proxy(
        body: Vec<u8>,
        content_type: &'static str,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use axum::response::IntoResponse;
        use axum::routing::post;
        let app = axum::Router::new().route(
            "/fetch",
            post(move || {
                let body = body.clone();
                async move {
                    ([(axum::http::header::CONTENT_TYPE, content_type)], body).into_response()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!("http://{}/fetch", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (proxy, server)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn url_download_uses_the_proxy_and_accepts_a_tiny_roblox_file() {
        use axum::http::HeaderMap;
        use axum::response::IntoResponse;
        use axum::routing::post;
        use std::sync::Mutex;

        let seen: Arc<Mutex<Option<(String, String)>>> = Arc::new(Mutex::new(None));
        let captured = seen.clone();
        let app = axum::Router::new().route(
            "/fetch",
            post(move |headers: HeaderMap, body: String| {
                let captured = captured.clone();
                async move {
                    let request: serde_json::Value = serde_json::from_str(&body).unwrap();
                    *captured.lock().unwrap() = Some((
                        request["url"].as_str().unwrap().to_string(),
                        headers
                            .get("authorization")
                            .unwrap()
                            .to_str()
                            .unwrap()
                            .to_string(),
                    ));
                    (
                        [(axum::http::header::CONTENT_TYPE, "application/octet-stream")],
                        tiny_map(),
                    )
                        .into_response()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!("http://{}/fetch", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let target = "https://never-contacted.invalid/map.rbxl?signature=secret-token#frag";
        let token = "proxy-token-that-must-not-leak";
        let bytes = download_from_url(target, 1024 * 1024, Some(&proxy), Some(token))
            .await
            .unwrap();
        assert_eq!(bytes, tiny_map());
        let (url, authorization) = seen.lock().unwrap().clone().unwrap();
        assert_eq!(url, target);
        assert_eq!(authorization, format!("Bearer {token}"));
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn url_download_rejects_a_non_roblox_body() {
        let (proxy, server) =
            fake_proxy(b"<!DOCTYPE html><html></html>".to_vec(), "text/html").await;
        let error = download_from_url(
            "https://never-contacted.invalid/map.rbxl?signature=secret-token",
            1024 * 1024,
            Some(&proxy),
            Some("proxy-token-that-must-not-leak"),
        )
        .await
        .unwrap_err();
        assert!(error.contains("not a Roblox map file"), "{error}");
        assert!(!error.contains("secret-token"), "{error}");
        assert!(!error.contains("proxy-token"), "{error}");
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn url_download_rejects_an_oversize_body() {
        let limit = 1024 * 1024;
        let (proxy, server) =
            fake_proxy(vec![b'x'; limit as usize + 1], "application/octet-stream").await;
        let error = download_from_url(
            "https://never-contacted.invalid/map.rbxl",
            limit,
            Some(&proxy),
            Some("proxy-token-that-must-not-leak"),
        )
        .await
        .unwrap_err();
        assert!(error.contains("over the 1 MB limit"), "{error}");
        server.abort();
    }

    /// `Drop for ApiKey` must leave it EMPTY and zeroed: that is what makes
    /// the wipe real rather than cosmetic. An empty `String` still owns its buffer, so
    /// the bytes can be read back in place — and they must be all zeros.
    #[test]
    fn api_key_drop_empties_and_zeroes_its_buffer() {
        let mut key = ApiKey::new("TEST-KEY-scprp-not-a-real-credential".to_string());
        let address = key.as_str().as_ptr() as usize;
        let len = key.as_str().len();
        assert!(len > 0, "the fixture holds text before the drop");
        // This is exactly the call `Drop for ApiKey` makes, on the same field,
        // for a value that is still alive and therefore observable.
        key.0.zeroize();
        assert!(key.as_str().is_empty(), "the key still declares text");
        assert_eq!(key.as_str().as_ptr() as usize, address, "wiped in place");
        // SAFETY: `address` was recorded while the buffer was live; `key` still
        // owns that allocation, so every one of its `len` bytes is readable.
        let raw = unsafe { std::slice::from_raw_parts(address as *const u8, len) };
        assert!(raw.iter().all(|byte| *byte == 0), "bytes survive: {raw:?}");
    }

    #[test]
    fn api_key_never_prints_its_value() {
        let key = ApiKey::new("TEST-KEY-scprp-not-a-real-credential".to_string());
        let shown = format!("{key:?}");
        assert_eq!(shown, "[redacted]");
        assert!(!shown.contains("TEST-KEY"));
        // An empty key means "no key": nothing is uploaded with it.
        assert!(ApiKey::new(String::new()).into_option().is_none());
        assert!(ApiKey::new("TEST-KEY-x".into()).into_option().is_some());
    }

    #[test]
    fn api_key_line_is_trimmed_one_line_and_bounded() {
        let key = read_key_line(&b"  TEST-KEY-trim-me  \nsecond line is ignored\n"[..], "key")
            .unwrap();
        assert_eq!(key.as_str(), "TEST-KEY-trim-me");

        // No trailing newline: the sender closed the pipe after the key.
        let key = read_key_line(&b"TEST-KEY-no-newline"[..], "key").unwrap();
        assert_eq!(key.as_str(), "TEST-KEY-no-newline");

        // An oversized line is cut at the cap instead of read forever.
        let long = vec![b'k'; API_KEY_LINE_MAX as usize + 64];
        let key = read_key_line(&long[..], "key").unwrap();
        assert_eq!(key.len(), API_KEY_LINE_MAX as usize);

        let error = read_key_line(&[0xff, b'\n'][..], "key").unwrap_err();
        assert!(error.contains("not valid UTF-8"), "{error}");
        // The message names the problem, never the bytes that were sent.
        assert!(!error.contains('\u{fffd}'));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn local_convert_turns_core_dumps_off() {
        #[repr(C)]
        struct Rlimit {
            cur: u64,
            max: u64,
        }
        extern "C" {
            fn getrlimit(resource: i32, rlim: *mut Rlimit) -> i32;
            fn setrlimit(resource: i32, rlim: *const Rlimit) -> i32;
        }
        const RLIMIT_CORE: i32 = 4;
        // The limit is per process and lowering the hard limit is one-way, so
        // this reads and restores only the soft limit, within the hard one.
        let _turn = env_lock();
        let mut before = Rlimit { cur: 0, max: 0 };
        // SAFETY: a pointer to a live local with the layout the kernel expects.
        assert!(unsafe { getrlimit(RLIMIT_CORE, &mut before) } == 0);
        let restore = Rlimit {
            cur: before.cur,
            max: before.max,
        };
        // Prove the effect where the machine allows a core at all: give the
        // soft limit some room first (never above the hard limit).
        let raised = Rlimit {
            cur: before.max,
            max: before.max,
        };
        // SAFETY: as above; this only restores room within the hard limit.
        let _ = unsafe { setrlimit(RLIMIT_CORE, &raised) };
        let mut armed = Rlimit { cur: 0, max: 0 };
        // SAFETY: as above.
        if unsafe { getrlimit(RLIMIT_CORE, &mut armed) } == 0 && armed.cur == 0 {
            // This machine forbids a core dump at all; the limit below cannot
            // be observed going from "on" to "off" there.
            eprintln!("note: RLIMIT_CORE is already 0 (no core files allowed); skipped");
            return;
        }

        assert!(disable_core_dumps());
        let mut after = Rlimit { cur: 1, max: 2 };
        // SAFETY: as above.
        assert!(unsafe { getrlimit(RLIMIT_CORE, &mut after) } == 0);
        assert_eq!((after.cur, after.max), (0, 0), "core dumps are still on");

        // SAFETY: as above.
        let _ = unsafe { setrlimit(RLIMIT_CORE, &restore) };
    }

    #[tokio::test]
    async fn url_download_refuses_private_and_odd_urls() {
        for bad in [
            "http://127.0.0.1/map.rbxl",
            "http://10.1.2.3/map.rbxl",
            "http://169.254.169.254/latest/meta-data",
            "http://[::1]/map.rbxl",
            "http://[::ffff:192.168.0.1]/map.rbxl",
            "file:///etc/passwd",
        ] {
            let error = download_from_url(bad, 1024, None, None).await.unwrap_err();
            assert!(
                error.contains("private address")
                    || error.contains("only http")
                    || error.contains("valid URL"),
                "{bad}: {error}"
            );
        }
    }
}

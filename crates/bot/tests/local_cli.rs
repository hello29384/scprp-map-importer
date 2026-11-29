//! End-to-end checks for the headless desktop modes. These use the real binary,
//! converter, addon builder and HTTP router, but a tiny synthetic map and no
//! Roblox credentials.

use serde_json::Value;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "scprp-local-cli-{name}-{}-{nonce}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn bot_command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_bot"));
    for name in [
        "ROBLOX_API_KEY",
        "ROBLOX_CREATOR_GROUP_ID",
        "TUNNEL_TOKEN",
        "TUNNEL_TOKEN_FILE",
        "TUNNEL_CRED_FILE",
        "TUNNEL_CRED_CONTENTS",
        "CLOUDFLARE_API_TOKEN",
        "CLOUDFLARE_API_KEY",
        "CF_API_TOKEN",
        "DISCORD_TOKEN",
        "DUCKDNS_TOKEN",
    ] {
        command.env_remove(name);
    }
    command
}

fn tiny_map() -> Vec<u8> {
    br#"<roblox version="4"><Item class="Folder" referent="F"><Properties><string name="Name">Map</string></Properties><Item class="Part" referent="P"><Properties><string name="Name">TestPart</string><CoordinateFrame name="CFrame"><X>0</X><Y>0</Y><Z>0</Z></CoordinateFrame><Vector3 name="size"><X>4</X><Y>4</Y><Z>4</Z></Vector3></Properties></Item></Item></roblox>"#.to_vec()
}

/// A one-part map whose part carries a SurfaceGui with a TextLabel. The text
/// marker lets an end-to-end test see whether the addon baked it in.
fn signed_map(text: &str) -> Vec<u8> {
    format!(
        r#"<roblox version="4"><Item class="Folder" referent="F"><Properties><string name="Name">Map</string></Properties><Item class="Part" referent="P"><Properties><string name="Name">Board</string><CoordinateFrame name="CFrame"><X>0</X><Y>0</Y><Z>0</Z></CoordinateFrame><Vector3 name="size"><X>4</X><Y>1</Y><Z>4</Z></Vector3></Properties><Item class="SurfaceGui" referent="G"><Properties><string name="Name">Sign</string><token name="Face">3</token><Vector2 name="CanvasSize"><X>420</X><Y>110</Y></Vector2></Properties><Item class="TextLabel" referent="T"><Properties><string name="Text">{text}</string></Properties></Item></Item></Item></Item></roblox>"#
    )
    .into_bytes()
}

fn converted(output: &std::process::Output) -> Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|value| value["event"] == "converted")
        .unwrap_or_else(|| {
            panic!(
                "no converted event in stdout: {stdout}\nstderr: {}",
                String::from_utf8_lossy(&output.stderr)
            )
        })
}

#[test]
fn local_convert_then_serve_authenticates_and_keeps_the_api_key_out() {
    let scratch = Scratch::new("roundtrip");
    let input = scratch.0.join("tiny.rbxlx");
    let data = scratch.0.join("data");
    let addon = scratch.0.join("tiny.lua");
    fs::write(&input, tiny_map()).unwrap();
    let api_key = "local-test-key-that-must-never-leak";
    let inherited_key = "inherited-key-that-must-never-leak";
    let mut converter = bot_command()
        .args([
            "local-convert",
            "--input",
            input.to_str().unwrap(),
            "--data-dir",
            data.to_str().unwrap(),
            "--creator-group-id",
            "123456789",
            "--api-key-stdin",
        ])
        .env("ROBLOX_API_KEY", inherited_key)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    converter
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{api_key}\n").as_bytes())
        .unwrap();
    let output = converter.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let converted = converted(&output);
    let map = &converted["map"];
    let id = map["id"].as_str().unwrap();
    assert_eq!(map["total"], 1);
    assert!(map.get("token").is_none(), "conversion output leaked a bearer token");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stdout.contains(api_key));
    assert!(!stdout.contains(inherited_key));
    assert!(!stderr.contains(api_key));
    assert!(!stderr.contains(inherited_key));
    let stored: Value = serde_json::from_str(
        &fs::read_to_string(data.join("maps").join(id).join("meta.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(fs::read_to_string(data.join(".gitignore")).unwrap(), "*\n!.gitignore\n");
    let token = stored["token"].as_str().unwrap();

    let mut server = Server(
        bot_command()
            .args([
                "local-serve",
                "--data-dir",
                data.to_str().unwrap(),
                "--map-id",
                id,
                "--public-url-stdin",
                "--addon-output",
                addon.to_str().unwrap(),
                "--bind",
                "127.0.0.1:0",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut stdin = server.0.stdin.take().unwrap();
    let stdout = server.0.stdout.take().unwrap();
    let stderr = server.0.stderr.take().unwrap();
    std::thread::spawn(move || {
        let mut logs = String::new();
        let _ = BufReader::new(stderr).read_to_string(&mut logs);
    });
    let (send, recv) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Ok(value) = serde_json::from_str::<Value>(&line) {
                if value["event"] == "bound" || value["event"] == "ready" {
                    let _ = send.send(value);
                }
            }
        }
    });
    let bound = recv
        .recv_timeout(Duration::from_secs(15))
        .expect("server never bound");
    assert_eq!(bound["event"], "bound");
    let bound: SocketAddr = bound["bind"].as_str().unwrap().parse().unwrap();
    assert!(bound.ip().is_loopback());
    writeln!(stdin, "https://maps.example").unwrap();
    stdin.flush().unwrap();
    let ready = recv
        .recv_timeout(Duration::from_secs(15))
        .expect("server never became ready");
    assert_eq!(ready["event"], "ready");
    let bind: SocketAddr = ready["bind"].as_str().unwrap().parse().unwrap();
    assert_eq!(bind, bound);
    assert_eq!(ready["publicUrl"], "https://maps.example");

    let script = fs::read_to_string(&addon).unwrap();
    assert!(script.contains("https://maps.example"));
    assert!(script.contains(token));
    assert!(!script.contains(api_key));
    assert!(!script.contains(inherited_key));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&data).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(&addon).unwrap().permissions().mode() & 0o777, 0o600);
    }

    let (status, body) = request(bind, "/v1/manifest", None);
    assert_eq!(status, 401, "{body}");
    let (status, body) = request(bind, "/v1/manifest", Some("wrong"));
    assert_eq!(status, 401, "{body}");
    let (status, body) = request(bind, "/v1/manifest", Some(token));
    assert_eq!(status, 200, "{body}");
    let manifest: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(manifest["id"], id);
    assert_eq!(manifest["total"], 1);

    let batch_path = format!("/v1/batch?id={id}&start=0&limit=2000&v=2");
    let (status, body) = request(bind, &batch_path, Some(token));
    assert_eq!(status, 200, "{body}");
    let batch: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(batch["items"].as_array().unwrap().len(), 1);
    assert_eq!(batch["done"], true);
}

#[test]
fn local_convert_refuses_a_repository_root_as_data_dir() {
    let scratch = Scratch::new("git-root");
    fs::create_dir(scratch.0.join(".git")).unwrap();
    let input = scratch.0.join("tiny.rbxlx");
    fs::write(&input, tiny_map()).unwrap();
    let output = bot_command()
        .args([
            "local-convert",
            "--input",
            input.to_str().unwrap(),
            "--data-dir",
            scratch.0.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Git repository root"));
}

/// A data folder inside a Git repository passes when it is untracked, and the
/// `git ls-files` check it runs never sees ambient tunnel/Cloudflare secrets
/// from the parent environment.
#[cfg(unix)]
#[test]
fn local_convert_git_check_strips_tunnel_and_cloudflare_environment() {
    use std::os::unix::fs::PermissionsExt;

    let scratch = Scratch::new("git-env");
    // A `git` placed first in PATH records its environment and answers like
    // `git ls-files` with no matches.
    let recorded = scratch.0.join("child.env");
    let stub = scratch.0.join("git");
    fs::write(
        &stub,
        format!("#!/bin/sh\nenv > '{}'\nexit 0\n", recorded.display()),
    )
    .unwrap();
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
    let repo = scratch.0.join("repo");
    fs::create_dir(&repo).unwrap();
    assert!(Command::new("git")
        .args(["-C", repo.to_str().unwrap(), "init", "-q"])
        .status()
        .unwrap()
        .success());
    let input = scratch.0.join("tiny.rbxlx");
    fs::write(&input, tiny_map()).unwrap();
    let data = repo.join("data");
    let path = format!(
        "{}:{}",
        scratch.0.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let output = bot_command()
        .args([
            "local-convert",
            "--input",
            input.to_str().unwrap(),
            "--data-dir",
            data.to_str().unwrap(),
        ])
        .env("PATH", &path)
        .env("TUNNEL_INTEGRATION_TOKEN", "tunnel-token")
        .env("TUNNEL_INTEGRATION_LOGFILE", "/tmp/tunnel.log")
        .env("CLOUDFLARE_INTEGRATION_TOKEN", "cloudflare-token")
        .env("CF_INTEGRATION_ACCOUNT", "account-id")
        .env("SCPRP_INTEGRATION_KEEP", "kept")
        .output()
        .unwrap();

    let inherited = fs::read_to_string(&recorded)
        .expect("the git stub did not run during the data-dir check");
    let child_has = |name: &str| {
        inherited
            .lines()
            .filter_map(|line| line.split_once('='))
            .any(|(key, _)| key.eq_ignore_ascii_case(name))
    };
    for name in [
        "TUNNEL_INTEGRATION_TOKEN",
        "TUNNEL_INTEGRATION_LOGFILE",
        "CLOUDFLARE_INTEGRATION_TOKEN",
        "CF_INTEGRATION_ACCOUNT",
    ] {
        assert!(!child_has(name), "{name} leaked into the git child environment");
    }
    assert!(!inherited.contains("tunnel-token"), "tunnel value leaked");
    assert!(child_has("PATH"), "git needs PATH to run");
    // Unrelated variables are still inherited, so the check is not over-broad.
    assert!(child_has("SCPRP_INTEGRATION_KEEP"));
    // The normal untracked data folder is accepted: the run gets past the
    // tracked-files guard (whether the conversion itself succeeds is not the
    // concern here; no Roblox credentials are configured).
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("Git-tracked"), "untracked folder was rejected: {stderr}");
}

#[test]
fn local_convert_rejects_an_invalid_creator_group() {
    let scratch = Scratch::new("group");
    let input = scratch.0.join("tiny.rbxlx");
    fs::write(&input, tiny_map()).unwrap();
    let output = bot_command()
        .args([
            "local-convert",
            "--input",
            input.to_str().unwrap(),
            "--data-dir",
            scratch.0.join("data").to_str().unwrap(),
            "--creator-group-id",
            "0",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("positive numeric"));
}

#[test]
fn local_convert_url_is_mutually_exclusive_with_input() {
    let scratch = Scratch::new("url-exclusive");
    let input = scratch.0.join("tiny.rbxlx");
    fs::write(&input, tiny_map()).unwrap();
    let data = scratch.0.join("data");
    let secret_url = "https://maps.example/map.rbxl?signature=secret-token";
    let output = bot_command()
        .args([
            "local-convert",
            "--input",
            input.to_str().unwrap(),
            "--url",
            secret_url,
            "--data-dir",
            data.to_str().unwrap(),
        ])
        .env_remove("UPLOAD_PROXY_URL")
        .env_remove("UPLOAD_PROXY_TOKEN")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("exactly one"), "{stderr}");
    assert!(!stderr.contains("secret-token"), "{stderr}");
}

#[test]
fn local_convert_refuses_a_private_url() {
    let scratch = Scratch::new("url-private");
    let data = scratch.0.join("data");
    let output = bot_command()
        .args([
            "local-convert",
            "--url",
            "http://169.254.169.254/latest/meta-data",
            "--data-dir",
            data.to_str().unwrap(),
        ])
        .env_remove("UPLOAD_PROXY_URL")
        .env_remove("UPLOAD_PROXY_TOKEN")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("private address"), "{stderr}");
}

#[test]
fn local_server_rejects_a_public_bind() {
    let scratch = Scratch::new("bind");
    let output = bot_command()
        .args([
            "local-serve",
            "--data-dir",
            scratch.0.to_str().unwrap(),
            "--public-url",
            "https://maps.example",
            "--addon-output",
            scratch.0.join("map.lua").to_str().unwrap(),
            "--bind",
            "0.0.0.0:8787",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("loopback"));
}

#[test]
fn local_server_refuses_a_busy_loopback_port() {
    let scratch = Scratch::new("busy");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let bind = listener.local_addr().unwrap();
    let output = bot_command()
        .args([
            "local-serve",
            "--data-dir",
            scratch.0.to_str().unwrap(),
            "--public-url-stdin",
            "--addon-output",
            scratch.0.join("map.lua").to_str().unwrap(),
            "--bind",
            &bind.to_string(),
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("binding"));
    assert!(!String::from_utf8_lossy(&output.stdout).contains("\"event\":\"bound\""));
}

#[test]
fn build_info_is_offline_and_ignores_runtime_environment() {
    let secret_stamp = "not-a-sha-secret-token";
    let output = bot_command()
        .args(["--build-info"])
        .env("SCPRP_BUILD_SHA", secret_stamp)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains(secret_stamp), "runtime env leaked: {stdout}");
    assert!(!stdout.contains("config error"), "build-info loaded config: {stdout}");

    let mut fields = std::collections::HashMap::new();
    for line in stdout.lines() {
        if let Some((key, value)) = line.split_once('=') {
            fields.insert(key, value);
        }
    }
    let commit = fields.get("commit").copied().expect("commit field");
    assert!(
        commit == "local"
            || (commit.len() == 40 && commit.bytes().all(|byte| byte.is_ascii_hexdigit())),
        "unexpected provenance stamp: {commit}"
    );
    assert!(fields.contains_key("version"), "missing version: {stdout}");
    assert!(fields.contains_key("converter"), "missing converter: {stdout}");
}

/// Run one `local-serve` against a converted map, wait for it to write the
/// addon, then stop it and return the generated Lua source. `extra` carries
/// the sign flags under test; the public URL is supplied directly so no stdin
/// handshake is needed.
fn serve_addon(data: &std::path::Path, id: &str, addon: &std::path::Path, extra: &[&str]) -> String {
    let mut args = vec![
        "local-serve",
        "--data-dir",
        data.to_str().unwrap(),
        "--map-id",
        id,
        "--public-url",
        "https://maps.example",
        "--addon-output",
        addon.to_str().unwrap(),
        "--bind",
        "127.0.0.1:0",
    ];
    args.extend_from_slice(extra);
    let mut server = Server(
        bot_command()
            .args(&args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stdout = server.0.stdout.take().unwrap();
    let stderr = server.0.stderr.take().unwrap();
    std::thread::spawn(move || {
        let _ = BufReader::new(stderr).read_to_string(&mut String::new());
    });
    let (send, recv) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Ok(value) = serde_json::from_str::<Value>(&line) {
                if value["event"] == "ready" {
                    let _ = send.send(());
                }
            }
        }
    });
    recv.recv_timeout(Duration::from_secs(15))
        .expect("server never became ready");
    // Dropping `Server` kills the process before the next invocation binds.
    fs::read_to_string(addon).unwrap()
}

#[test]
fn local_serve_leaves_sign_text_out_unless_opted_in() {
    const MARKER: &str = "SCPRP-SIGN-TEXT-MARKER-7f3a21";
    let scratch = Scratch::new("sign-default");
    let input = scratch.0.join("signed.rbxlx");
    fs::write(&input, signed_map(MARKER)).unwrap();
    let data = scratch.0.join("data");
    let output = bot_command()
        .args([
            "local-convert",
            "--input",
            input.to_str().unwrap(),
            "--data-dir",
            data.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let id = converted(&output)["map"]["id"].as_str().unwrap().to_string();
    let stored: Value = serde_json::from_str(
        &fs::read_to_string(data.join("maps").join(&id).join("meta.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(stored["signs"], 1, "the synthetic map must actually have a sign");

    let plain = serve_addon(&data, &id, &scratch.0.join("plain.lua"), &[]);
    assert!(!plain.contains(MARKER), "sign text was baked in by default");
    let opted = serve_addon(&data, &id, &scratch.0.join("opted.lua"), &["--signs"]);
    assert!(opted.contains(MARKER), "--signs did not opt the text back in");
    let removed = serve_addon(
        &data,
        &id,
        &scratch.0.join("removed.lua"),
        &["--signs", "--remove-text"],
    );
    assert!(!removed.contains(MARKER), "legacy --remove-text must win");
}

fn request(addr: SocketAddr, path: &str, token: Option<&str>) -> (u16, String) {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let auth = token
        .map(|token| format!("Authorization: Bearer {token}\r\n"))
        .unwrap_or_default();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\n{auth}Connection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    let status = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (status, body.to_string())
}

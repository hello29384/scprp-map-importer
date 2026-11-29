//! Entry point. Loads config, restores stored maps, then runs the HTTP API and
//! the Discord gateway client concurrently. Both share one `AppState`.

mod carved_meshes;
mod commands;
mod config;
mod double_sided;
mod http;
mod local;
mod node;
mod node_jobs;
mod pace;
mod preview;
mod progress;
mod storage;
mod sign_text;
mod terrain_assets;
mod union_assets;

use serenity::all::*;
use std::sync::Arc;
use storage::AppState;

/// The addon template is embedded so the binary is self-contained.
const TEMPLATE: &str = include_str!("../assets/HttpMapLoader.lua.in");

/// Compile-time provenance stamp set by `build.rs` from the optional
/// `SCPRP_BUILD_SHA` environment variable. `local` means a custom build made
/// without that stamp, never a runtime environment value.
pub const BUILD_SHA: &str = env!("SCPRP_BUILD_SHA");

struct Handler {
    state: Arc<AppState>,
}

#[serenity::async_trait]
impl EventHandler for Handler {
    async fn ready(&self, ctx: Context, ready: Ready) {
        eprintln!("connected to Discord as {}", ready.user.name);
        match commands::register(&ctx.http).await {
            Ok(()) => eprintln!("slash commands registered"),
            Err(e) => eprintln!("failed to register commands: {e}"),
        }
    }

    async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
        if let Interaction::Command(cmd) = interaction {
            commands::dispatch(&ctx, &cmd, &self.state).await;
        }
    }
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if matches!(
        args.first().map(String::as_str),
        Some("local-convert" | "local-serve" | "--build-info" | "--help" | "-h" | "help")
    ) {
        if let Err(e) = local::run(&args).await {
            eprintln!("{e}");
            std::process::exit(1);
        }
        return;
    }
    // Revoke a compromised session token / jti prefix (node admin CLI).
    if args.first().map(String::as_str) == Some("node-revoke") {
        if let Err(e) = node::revoke(&args[1..]).await {
            eprintln!("{e}");
            std::process::exit(1);
        }
        return;
    }
    // Headless map host: no Discord token, config or gateway is touched.
    if args.first().map(String::as_str) == Some("node") {
        if let Err(e) = node::run(&args[1..]).await {
            eprintln!("{e}");
            std::process::exit(1);
        }
        return;
    }
    let check_only = args.iter().any(|arg| arg == "--check");
    let config = match config::Config::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("config error: {e}");
            eprintln!("see .env.example for the required variables");
            std::process::exit(1);
        }
    };
    if !check_only && config.upload_proxy_url.is_none() {
        eprintln!(
            "warning: /upload-url fetches directly from this server; configure UPLOAD_PROXY_URL and UPLOAD_PROXY_TOKEN to hide its IP"
        );
    }
    if check_only {
        eprintln!(
            "config ok: public URL {} | data {} | HTTP {} | upload queue {} | \
             guild caps {:.0} MB / {} maps | user cap {} maps | \
             {} guild handler role(s)",
            config.public_base_url,
            config.data_dir.display(),
            config.http_bind,
            if config.upload_queue == 0 {
                "unlimited".to_string()
            } else {
                config.upload_queue.to_string()
            },
            config.guild_storage_max_bytes as f64 / 1048576.0,
            if config.guild_max_maps == 0 {
                "unlimited".to_string()
            } else {
                config.guild_max_maps.to_string()
            },
            if config.user_max_maps == 0 {
                "unlimited".to_string()
            } else {
                config.user_max_maps.to_string()
            },
            config.handler_roles.len(),
        );
        return;
    }
    eprintln!(
        "public base URL: {}  |  data dir: {}",
        config.public_base_url,
        config.data_dir.display()
    );
    match &config.allowed_ips {
        Some(list) => eprintln!(
            "HTTP allowlist: {} ranges; client IP from `{}` when proxied via {} trusted range(s)",
            list.len(),
            config.client_ip_header,
            config.trusted_proxies.len()
        ),
        None => eprintln!("HTTP allowlist: DISABLED (ALLOWED_IPS=any) — any IP is accepted"),
    }

    let bind = config.http_bind.clone();
    let discord_token = config.discord_token.clone();

    let state = Arc::new(AppState::new(config, TEMPLATE));
    if let Err(e) = state.load_all().await {
        eprintln!("warning: failed to load existing maps: {e}");
    }

    // Bind before starting anything else, so a taken port stops the process
    // (instead of leaving a bot that answers Discord but serves no maps).
    let listener = match tokio::net::TcpListener::bind(&bind).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("failed to bind {bind}: {e}");
            std::process::exit(1);
        }
    };
    eprintln!("HTTP server listening on {bind}");

    // HTTP server on its own task. Connect info gives the IP allowlist the
    // socket peer address.
    let http_state = state.clone();
    let mut server = tokio::spawn(async move {
        let app = http::router(http_state).into_make_service_with_connect_info::<std::net::SocketAddr>();
        axum::serve(listener, app).await
    });

    // Discord gateway client. Interactions are delivered without privileged
    // intents, so an empty intent set is enough for slash commands.
    let mut client = match Client::builder(&discord_token, GatewayIntents::empty())
        .event_handler(Handler {
            state: state.clone(),
        })
        .await
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("failed to create Discord client: {e}");
            std::process::exit(1);
        }
    };

    // Either half dying makes the process exit, so the supervisor
    // (run-bot.sh / systemd) restarts them together.
    let stopped = tokio::select! {
        result = client.start() => format!("Discord client stopped: {result:?}"),
        result = &mut server => match result {
            Ok(Ok(())) => "HTTP server stopped".to_string(),
            Ok(Err(e)) => format!("HTTP server error: {e}"),
            Err(e) => format!("HTTP server task failed: {e}"),
        },
    };
    eprintln!("{stopped}");
    server.abort();
    std::process::exit(1);
}

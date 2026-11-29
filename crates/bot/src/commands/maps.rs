//! `/maps` — list the maps currently stored.

use crate::storage::AppState;
use serenity::all::*;
use std::sync::Arc;

pub fn register() -> CreateCommand {
    CreateCommand::new("maps").description("List uploaded maps")
}

pub async fn run(
    ctx: &Context,
    cmd: &CommandInteraction,
    state: &Arc<AppState>,
) -> Result<(), String> {
    cmd.defer(&ctx.http)
        .await
        .map_err(|e| e.to_string())?;

    let (user, guild, admin) = crate::commands::caller(cmd);
    let all = state.all_meta_for(guild, user, admin).await;
    let used = state.storage_bytes_for(guild, user, admin).await;
    let guild_used = state.guild_bytes(guild).await;
    let guild_count = state.guild_map_count(guild).await;
    let guild_cap = state.config.guild_storage_max_bytes;
    let usage = if guild_cap > 0 {
        format!(
            "{:.1} / {:.1} MB",
            guild_used as f64 / 1048576.0,
            guild_cap as f64 / 1048576.0
        )
    } else {
        format!("{:.1} MB", guild_used as f64 / 1048576.0)
    };
    let server_line = format!(
        "This server: {} map(s), storage {usage}.",
        guild_count
    );
    let own_usage = format!("{:.1} MB", used as f64 / 1048576.0);
    let body = if all.is_empty() {
        format!("No maps uploaded yet. Your storage: {own_usage}. {server_line}")
    } else {
        let mut s = String::from(if admin {
            "**Uploaded maps (admin view):**\n"
        } else {
            "**Your maps:**\n"
        });
        for m in all.iter().take(25) {
            s.push_str(&format!("• `{}` — {} ({} parts)\n", m.id, m.name, m.total));
        }
        if all.len() > 25 {
            s.push_str(&format!("…and {} more\n", all.len() - 25));
        }
        s.push_str(&format!(
            "\n{} visible, your storage {own_usage}. {server_line}",
            all.len()
        ));
        s
    };

    cmd.create_followup(
        &ctx.http,
        CreateInteractionResponseFollowup::new()
            .content(body),
    )
    .await
    .map_err(|e| format!("reply failed: {e}"))?;
    Ok(())
}

//! `/map-info` — show a stored map's metadata without exposing its token.

use crate::storage::{AppState, PAGE};
use serenity::all::*;
use std::sync::Arc;

pub fn register() -> CreateCommand {
    CreateCommand::new("map-info")
        .description("Show details for a stored map")
        .add_option(
            CreateCommandOption::new(CommandOptionType::String, "id", "The map id")
                .required(true),
        )
}

pub async fn run(
    ctx: &Context,
    cmd: &CommandInteraction,
    state: &Arc<AppState>,
) -> Result<(), String> {
    cmd.defer(&ctx.http).await.map_err(|e| e.to_string())?;

    let id = cmd
        .data
        .options()
        .into_iter()
        .find_map(|o| match o.value {
            ResolvedValue::String(s) => Some(s.to_string()),
            _ => None,
        })
        .ok_or_else(|| "no id given".to_string())?;

    let (user, guild, admin) = crate::commands::caller(cmd);
    let Some(meta) = state.meta(&id).await.filter(|m| m.can_manage(guild, user, admin)) else {
        cmd.create_followup(
            &ctx.http,
            CreateInteractionResponseFollowup::new().content(format!("No map with id `{id}`.")),
        )
        .await
        .map_err(|e| format!("reply failed: {e}"))?;
        return Ok(());
    };

    let bytes = state.map_bytes(&id).await;
    let pages = meta.total.div_ceil(PAGE);
    let converter = if meta.converter.is_empty() {
        "unknown".to_string()
    } else {
        meta.converter.clone()
    };
    let notes = if meta.issue_counts.is_empty() {
        String::new()
    } else {
        let items: Vec<String> = meta
            .issue_counts
            .iter()
            .take(6)
            .map(|(key, count)| format!("{key}: {count}"))
            .collect();
        format!("\n• Notes: {}", items.join(", "))
    };
    let warnings = if meta.warnings.is_empty() {
        String::new()
    } else {
        let items: Vec<String> = meta.warnings.iter().take(3).cloned().collect();
        format!("\n• ⚠️ {}", items.join("; "))
    };
    let body = format!(
        "**Map `{}`** — `{}`\n\
         • Parts: **{}** ({:.1} MB stored)\n\
         • Source: {} read, {} exported, {} skipped\n\
         • Pages: **{}**, signs: **{}**, surface GUIs: **{}**\n\
         • Mesh assets: **{}**, lights: **{}**, groups: **{}**\n\
         • Created: <t:{}:R>; converter: `{}`{notes}{warnings}",
        meta.id,
        meta.name,
        meta.total,
        bytes as f64 / 1048576.0,
        meta.source_parts,
        meta.exported_parts,
        meta.skipped_parts,
        pages,
        meta.signs,
        meta.surface_guis,
        meta.unique_mesh_ids,
        meta.lights,
        meta.groups,
        meta.created_at,
        converter,
    );

    cmd.create_followup(
        &ctx.http,
        CreateInteractionResponseFollowup::new().content(body),
    )
    .await
    .map_err(|e| format!("reply failed: {e}"))?;
    Ok(())
}

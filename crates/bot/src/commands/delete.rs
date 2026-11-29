//! `/delete` — delete a stored map and invalidate its token.
//!
//! Same operation as `/revoke`, with the clearer name people reach for.

use crate::storage::AppState;
use serenity::all::*;
use std::sync::Arc;

pub fn register() -> CreateCommand {
    CreateCommand::new("delete")
        .description("Delete a stored map and invalidate its token")
        .add_option(
            CreateCommandOption::new(CommandOptionType::String, "id", "The map id to delete")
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
    let Some(_meta) = state.meta(&id).await.filter(|m| m.can_manage(guild, user, admin)) else {
        cmd.create_followup(
            &ctx.http,
            CreateInteractionResponseFollowup::new().content(format!("No map with id `{id}`.")),
        )
        .await
        .map_err(|e| format!("reply failed: {e}"))?;
        return Ok(());
    };
    let existed = state.revoke(&id).await?;
    let msg = if existed {
        format!("Deleted map `{id}`. Its token no longer works.")
    } else {
        format!("No map with id `{id}`.")
    };

    cmd.create_followup(
        &ctx.http,
        CreateInteractionResponseFollowup::new().content(msg),
    )
    .await
    .map_err(|e| format!("reply failed: {e}"))?;
    Ok(())
}

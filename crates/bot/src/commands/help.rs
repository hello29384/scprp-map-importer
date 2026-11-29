//! `/help` — list the map importer commands.

use serenity::all::*;

pub fn register() -> CreateCommand {
    CreateCommand::new("help").description("List the map importer commands")
}

pub async fn run(ctx: &Context, cmd: &CommandInteraction) -> Result<(), String> {
    cmd.defer_ephemeral(&ctx.http)
        .await
        .map_err(|e| e.to_string())?;

    let body = "**SCP:RP map importer**\n\
        • `/upload file:<.rbxl>` — convert + store a map, get its loader addon\n\
        • `/upload-url url:<link>` — same, downloading the map from a link\n\
        • `/maps` — list stored maps and storage usage\n\
        • `/map-info id:<id>` — details for one map\n\
        • `/script id:<id> [signs:True]` — rebuild the loader addon for a stored map\n\
        • `/rotate id:<id> [signs:True]` — replace the token and get a new addon\n\
        • Sign text is left out by default; legacy `no-signs:True` still wins\n\
        • `/delete id:<id>` (or `/revoke id:<id>`) — delete a map and invalidate its token";

    cmd.create_followup(
        &ctx.http,
        CreateInteractionResponseFollowup::new()
            .ephemeral(true)
            .content(body),
    )
    .await
    .map_err(|e| format!("reply failed: {e}"))?;
    Ok(())
}

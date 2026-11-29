//! Slash command registration and dispatch.
//!
//! Commands only exist in servers (not DMs) and only members with the handler
//! role (`HANDLER_ROLE_ID`) may run them. Replies are public.

use crate::storage::AppState;
use serenity::all::*;
use std::sync::Arc;

pub mod delete;
pub mod help;
pub mod info;
pub mod maps;
pub mod revoke;
pub mod rotate;
pub mod script;
pub mod upload;
pub mod upload_url;

/// Register all global slash commands (visible in every guild the bot is in,
/// never in DMs).
// serenity's error type is large; it's returned from one start-up call only.
#[allow(clippy::result_large_err)]
pub async fn register(http: &Http) -> serenity::Result<()> {
    let commands = [
        upload::register(),
        upload_url::register(),
        maps::register(),
        info::register(),
        script::register(),
        rotate::register(),
        delete::register(),
        revoke::register(),
        help::register(),
    ]
        .into_iter()
        .map(|c| c.contexts(vec![InteractionContext::Guild]))
        .collect();
    Command::set_global_commands(http, commands).await?;
    Ok(())
}

/// Route an incoming command interaction to its handler.
pub async fn dispatch(ctx: &Context, cmd: &CommandInteraction, state: &Arc<AppState>) {
    if let Some(reason) = denied(cmd, state) {
        // Only the person who tried sees this, so it doesn't clutter the channel.
        let _ = cmd
            .create_response(
                &ctx.http,
                CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .ephemeral(true)
                        .content(reason),
                ),
            )
            .await;
        return;
    }

    let result = match cmd.data.name.as_str() {
        "upload" => upload::run(ctx, cmd, state).await,
        "upload-url" => upload_url::run(ctx, cmd, state).await,
        "maps" => maps::run(ctx, cmd, state).await,
        "map-info" => info::run(ctx, cmd, state).await,
        "script" => script::run(ctx, cmd, state).await,
        "revoke" => revoke::run(ctx, cmd, state).await,
        "rotate" => rotate::run(ctx, cmd, state).await,
        "delete" => delete::run(ctx, cmd, state).await,
        "help" => help::run(ctx, cmd).await,
        other => Err(format!("unknown command: {other}")),
    };
    if let Err(e) = result {
        eprintln!("command {} failed: {e}", cmd.data.name);
        // Each handler defers first, so the error takes the place of its
        // message (and of an upload's progress); once that can't be edited
        // any more (15 minutes), it's posted in the channel.
        let text = format!("Error: {e}");
        let edit = EditInteractionResponse::new().content(text.clone());
        if cmd.edit_response(&ctx.http, edit).await.is_err() {
            let message = CreateMessage::new().content(format!("<@{}> {text}", cmd.user.id));
            let _ = cmd.channel_id.send_message(&ctx.http, message).await;
        }
    }
}

/// Why the caller may not run commands, if they may not. Discord already hides
/// the commands in DMs; this also covers stale registrations.
fn denied(cmd: &CommandInteraction, state: &AppState) -> Option<&'static str> {
    let Some(member) = cmd.member.as_ref().filter(|_| cmd.guild_id.is_some()) else {
        return Some("These commands can only be used in a server.");
    };
    let guild_id = cmd.guild_id.map(|guild| guild.get()).unwrap_or(0);
    let handler_role = state
        .config
        .handler_roles
        .get(&guild_id)
        .copied()
        .unwrap_or(state.config.handler_role_id);
    if may_run(&member.roles, member.permissions, handler_role) {
        None
    } else {
        Some("Only handlers can use this command.")
    }
}

/// The caller's Discord user id, guild id, and whether they are a server admin.
pub fn caller(cmd: &CommandInteraction) -> (u64, u64, bool) {
    let admin = cmd
        .member
        .as_ref()
        .and_then(|m| m.permissions)
        .is_some_and(|p| p.contains(Permissions::ADMINISTRATOR));
    (
        cmd.user.id.get(),
        cmd.guild_id.map(|guild| guild.get()).unwrap_or(0),
        admin,
    )
}

/// Whether a member may run commands: the handler role, or server admin.
fn may_run(roles: &[RoleId], permissions: Option<Permissions>, handler_role_id: u64) -> bool {
    roles.contains(&RoleId::new(handler_role_id))
        || permissions.is_some_and(|p| p.contains(Permissions::ADMINISTRATOR))
}

#[cfg(test)]
mod tests {
    use super::may_run;
    use serenity::model::Permissions;
    use serenity::model::id::RoleId;

    #[test]
    fn handler_role_or_admin_may_run() {
        let handler = 42;
        assert!(may_run(&[RoleId::new(handler)], None, handler));
        assert!(may_run(&[], Some(Permissions::ADMINISTRATOR), handler));
        assert!(!may_run(&[], Some(Permissions::SEND_MESSAGES), handler));
        assert!(!may_run(&[], None, handler));
        assert!(!may_run(&[RoleId::new(7)], None, handler));
    }
}

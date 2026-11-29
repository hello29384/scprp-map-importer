//! `/rotate` — replace a map's token without deleting the stored map.
//!
//! The old addon stops working immediately; the reply carries a freshly built
//! script with the new token.

use crate::commands::upload::{no_signs_option, signs_option, wants_signs};
use crate::storage::AppState;
use serenity::all::*;
use std::sync::Arc;

pub fn register() -> CreateCommand {
    CreateCommand::new("rotate")
        .description("Rotate a map's token and get a new addon script")
        .add_option(
            CreateCommandOption::new(CommandOptionType::String, "id", "The map id to rotate")
                .required(true),
        )
        .add_option(signs_option())
        .add_option(no_signs_option())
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

    let signs = wants_signs(cmd);
    let (user, guild, admin) = crate::commands::caller(cmd);
    let Some((meta, script)) = state.rotate(&id, signs, guild, user, admin).await? else {
        cmd.create_followup(
            &ctx.http,
            CreateInteractionResponseFollowup::new().content(format!("No map with id `{id}`.")),
        )
        .await
        .map_err(|e| format!("reply failed: {e}"))?;
        return Ok(());
    };

    let file = CreateAttachment::bytes(
        script.into_bytes(),
        format!("HttpMapLoader_{}.lua", meta.id),
    );
    cmd.create_followup(
        &ctx.http,
        CreateInteractionResponseFollowup::new()
            .content(format!(
                "Rotated token for map `{}` ({} parts). The old script no longer works; the new one is attached.",
                meta.id, meta.total
            ))
            .add_file(file),
    )
    .await
    .map_err(|e| format!("reply failed: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rotate_registers_both_sign_options() {
        let json = serde_json::to_value(register()).unwrap();
        let names: Vec<&str> = json["options"]
            .as_array()
            .unwrap()
            .iter()
            .map(|option| option["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"signs"), "{names:?}");
        assert!(names.contains(&"no-signs"), "{names:?}");
    }

    #[test]
    fn legacy_no_signs_wins_for_rotate_too() {
        // The shared option reader is what `/rotate` calls; pin the combined
        // case here so a future local change cannot silently reverse it.
        let flag = |name: &str| json!({ "name": name, "type": 5, "value": true });
        let interaction: CommandInteraction = serde_json::from_value(json!({
            "id": "1",
            "application_id": "2",
            "data": {
                "id": "3",
                "name": "rotate",
                "type": 1,
                "options": [flag("signs"), flag("no-signs")]
            },
            "channel_id": "4",
            "token": "test-token",
            "version": 1,
            "locale": "en-US",
            "entitlements": [],
            "attachment_size_limit": 1
        }))
        .unwrap();
        assert!(!wants_signs(&interaction));
    }
}

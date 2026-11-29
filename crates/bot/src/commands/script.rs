//! `/script` — return the loader addon for a stored map.
//!
//! Useful after losing the attachment, or after `/rotate` changes the token:
//! the script is rebuilt from the stored map with the current token.

use crate::commands::upload::{no_signs_option, signs_option, wants_signs};
use crate::storage::AppState;
use serenity::all::*;
use std::sync::Arc;

pub fn register() -> CreateCommand {
    CreateCommand::new("script")
        .description("Get the loader addon for a stored map")
        .add_option(
            CreateCommandOption::new(CommandOptionType::String, "id", "The map id")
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
    let Some(script) = state.script_for(&id, signs, guild, user, admin).await? else {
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
        format!("HttpMapLoader_{id}.lua"),
    );
    cmd.create_followup(
        &ctx.http,
        CreateInteractionResponseFollowup::new()
            .content(format!(
                "Loader addon for map `{id}`, built with its current token."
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
    fn registers_required_id_then_both_optional_sign_flags() {
        let command = serde_json::to_value(register()).unwrap();
        let options = command["options"].as_array().unwrap();
        let names: Vec<&str> = options
            .iter()
            .map(|option| option["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["id", "signs", "no-signs"], "{names:?}");
        assert_eq!(options[0]["required"], json!(true), "id must stay required");
        for option in &options[1..] {
            assert_eq!(
                option["required"], json!(false),
                "sign flags must stay optional"
            );
        }
    }
}

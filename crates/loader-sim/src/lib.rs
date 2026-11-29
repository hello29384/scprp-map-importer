//! Runs the real generated addon under a mocked Roblox/SCP:RP sandbox.
//!
//! The template is not reimplemented here: `build_addon` fills the same
//! template the bot hands out, and `assets/mock.lua` supplies just enough
//! `Instance`, `CFrame`, `Vector3`, `Enum`, `http`, `event` and `task`
//! behaviour to exercise the loader in CI.

use mlua::Result;

pub use mlua::Lua;

/// The addon template the bot embeds.
pub const TEMPLATE: &str = include_str!("../../bot/assets/HttpMapLoader.lua.in");

const MOCK: &str = include_str!("../assets/mock.lua");

/// A fresh mocked Lua/Luau sandbox.
pub fn sandbox() -> Result<Lua> {
    let lua = Lua::new();
    lua.load(MOCK).exec()?;
    Ok(lua)
}

/// Fill and load the real addon into `lua`.
///
/// `has_signs` is the upload-time choice: false builds a no-text addon whose
/// cosmetic `Name` writes are gated off, true keeps the original naming.
pub fn load_addon(
    lua: &Lua,
    base_url: &str,
    token: &str,
    signs: &str,
    has_signs: bool,
) -> Result<()> {
    let addon = lua_obfuscate::build_addon(TEMPLATE, base_url, token, signs, has_signs)
        .map_err(mlua::Error::RuntimeError)?;
    load_script(lua, &addon)
}

/// Fill and load the addon the way `storage::build_script` does: obfuscate the
/// template first, then splice the sign table in. Exercised in CI so a change
/// to the late-insertion path can't silently stop startup signs from building.
pub fn load_addon_late_signs(
    lua: &Lua,
    base_url: &str,
    token: &str,
    signs: String,
    has_signs: bool,
) -> Result<()> {
    let addon = lua_obfuscate::build_addon_late_signs(TEMPLATE, base_url, token, signs, has_signs)
        .map_err(mlua::Error::RuntimeError)?;
    load_script(lua, &addon)
}

/// Load an already-generated addon — including a merged live build — into
/// the mocked sandbox, so the same name-write instrumentation applies.
pub fn load_script(lua: &Lua, script: &str) -> Result<()> {
    lua.load(script).set_name("addon").exec()
}

/// Run queued `task.spawn` jobs until the queue is empty. Returns how many
/// jobs ran. Panics after a large number of jobs, which catches loader loops.
pub fn drain(lua: &Lua) -> Result<usize> {
    lua.load("return _drain()").eval()
}

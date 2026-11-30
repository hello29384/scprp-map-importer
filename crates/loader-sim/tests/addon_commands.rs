//! Regression tests for the individual `:addoncommands` buttons.
//!
//! `registerAddonCommand` is the SCP:RP addon-panel API. Every map action must
//! have its own button (in addition to the combined `map` button), and every
//! button must refuse a player who is not the host. The old chat listener is
//! deliberately not used here: these tests drive the registered callbacks
//! directly, the way the addon panel does.

use loader_sim::{load_addon, sandbox, Lua};

/// Exact button set the addon panel must expose, in the sorted order the mock
/// harness reports it.
const EXPECTED_IDS: &[&str] = &[
    "map",
    "mapclear",
    "mapdebug",
    "mapdiagnose",
    "mapgoto",
    "maphere",
    "maporiginal",
    "mapstatus",
    "mapstop",
    "mapungroup",
];

const MAP_FIXTURE: &str = r#"
MOCK_MANIFEST = { schema=1, id="cmds", name="Workspace", total=1, origin={3,4,5} }
MOCK_BATCHES = { [0] = {
  schema=1, id="cmds", start=0, next=1, done=true, groups={},
  items = { {
    "CmdPart", "Part",
    {0,0,0,1,0,0,0,1,0,0,0,1}, {2,1,2}, {1,1,1}, "Plastic",
    0, 0, true, true, "Block", false, {},
    {"Smooth","Smooth","Smooth","Smooth","Smooth","Smooth"},
    {}, 0, {}
  } }
} }
"#;

/// `isHost` accepts UserId 1 (or the name "Host"). A stranger must get nothing.
const PLAYERS: &str = r#"
HOST = { UserId = 1, Name = "Host" }
GUEST = { UserId = 2, Name = "Guest" }
"#;

/// A map left by a named-ref build, used to prove the ungroup buttons really
/// recognise and unwind a group instead of merely running without error.
const NAMED_GROUP_FIXTURE: &str = r#"
root = Instance.new("Folder")
-- The addon's checkpoint fallback only recognises a hex-suffixed root name.
root.Name = "HTTPMAP_abc123"
root.Parent = workspace
local cp = Instance.new("Part"); cp.Name = "HTTPMAP_CHECKPOINT"; cp.Parent = root
local group = Instance.new("Folder"); group.Name = "Live Group"; group.Parent = root
local part = Instance.new("Part"); part.Name = "Live Part"; part.Parent = root
local gref = Instance.new("ObjectValue"); gref.Name = "Group_1"
gref.Value, gref.Parent = group, root
local pref = Instance.new("ObjectValue"); pref.Name = "Part_2"
pref.Value, pref.Parent = part, root
"#;

fn with_map() -> Lua {
    let lua = sandbox().expect("sandbox");
    lua.load(MAP_FIXTURE).exec().expect("map fixture");
    load_addon(&lua, "https://example.test", "token123", "{}", true).expect("addon");
    lua.load(PLAYERS).exec().expect("players");
    lua
}

#[test]
fn failed_registration_does_not_block_later_buttons_or_chat() {
    let lua = sandbox().expect("sandbox");
    lua.load(MAP_FIXTURE).exec().expect("map fixture");
    lua.load(
        r#"
        local original = registerAddonCommand
        function registerAddonCommand(id, title, callback)
          if id == "mapdebug" then error("registration rejected") end
          return original(id, title, callback)
        end
        "#,
    )
    .exec()
    .expect("registration override");
    load_addon(&lua, "https://example.test", "token123", "{}", true).expect("addon");
    let registered: bool = lua
        .load("return _addon_commands.map ~= nil and _addon_commands.maporiginal ~= nil")
        .eval()
        .expect("later registration");
    assert!(registered);
    lua.load(r#"_fire("chatted", {Value={{UserId=1, Name="Host"},"!mapload"}}); _drain()"#)
        .exec()
        .expect("chat fallback");
    let loaded: bool = lua
        .load(r#"return _find("CmdPart") ~= nil"#)
        .eval()
        .expect("lookup");
    assert!(loaded);
}

fn with_named_group() -> Lua {
    let lua = sandbox().expect("sandbox");
    lua.load(NAMED_GROUP_FIXTURE).exec().expect("group fixture");
    load_addon(&lua, "https://example.test", "token123", "{}", true).expect("addon");
    lua.load(PLAYERS).exec().expect("players");
    lua
}

fn run(lua: &Lua, code: &str) {
    lua.load(code).exec().expect("addon command");
}

fn pcall(lua: &Lua, code: &str) -> (bool, String) {
    lua.load(code).eval().expect("protected command")
}

fn last_notice(lua: &Lua) -> String {
    lua.load("return _notices[#_notices]").eval().expect("notice")
}

fn last_checkpoint(lua: &Lua) -> String {
    lua.load(
        r#"local m = _progress_markers[#_progress_markers]
           return m[1] .. "," .. m[2] .. "," .. m[3]"#,
    )
    .eval()
    .expect("checkpoint marker")
}

fn origin(lua: &Lua) -> Vec<f64> {
    // The mock records the marker position as the array {x, y, z}.
    lua.load("return _origin_marker").eval().expect("origin marker")
}

#[test]
fn every_map_action_is_registered_as_an_addon_command() {
    let lua = with_map();

    let ids: Vec<String> = lua.load("return _addon_command_ids()").eval().expect("ids");
    let expected: Vec<String> = EXPECTED_IDS.iter().map(|s| (*s).to_string()).collect();
    assert_eq!(ids, expected, "the :addoncommands button set changed");

    let rows: Vec<String> = lua
        .load(
            r#"
            local out = {}
            for _, id in ipairs(_addon_command_ids()) do
                local c = _addon_commands[id]
                out[#out + 1] = id .. "|" .. tostring(c.title) .. "|" .. type(c.callback)
            end
            return out
            "#,
        )
        .eval()
        .expect("registrations");
    assert_eq!(rows.len(), EXPECTED_IDS.len());
    for row in rows {
        let fields: Vec<&str> = row.split('|').collect();
        assert_eq!(fields.len(), 3, "malformed registration: {row}");
        assert_eq!(fields[2], "function", "button has no callback: {row}");
        assert!(fields[1].starts_with("Map:"), "button has no title: {row}");
    }
}

#[test]
fn mapdebug_and_mapdiagnose_buttons_report_through_errors() {
    let lua = with_map();

    let (ok, report): (bool, String) = lua
        .load(r#"local ok, err = pcall(_command, "mapdebug", HOST) return ok, tostring(err)"#)
        .eval()
        .expect("debug report");
    assert!(!ok, "the mapdebug button stopped reporting");
    assert!(report.contains("parts a of a"), "debug report changed: {report}");
    assert!(!report.chars().any(|c| c.is_ascii_digit()), "digits leaked: {report}");

    let (ok, report): (bool, String) = lua
        .load(r#"local ok, err = pcall(_command, "mapdiagnose", HOST) return ok, tostring(err)"#)
        .eval()
        .expect("diagnose report");
    assert!(!ok, "the mapdiagnose button stopped reporting");
    assert!(report.contains("http=function"), "diagnose lost the http probe: {report}");
    assert!(report.contains("keys="), "diagnose lost the key count: {report}");
    assert!(!report.contains("example.test"), "a url leaked into diagnose: {report}");
    assert!(!report.chars().any(|c| c.is_ascii_digit()), "digits leaked: {report}");
}

#[test]
fn status_stop_and_clear_buttons_drive_the_import() {
    let lua = with_map();
    run(&lua, r#"_command("map", HOST); _drain()"#);
    let built: bool = lua.load(r#"return _find("CmdPart") ~= nil"#).eval().expect("part");
    assert!(built, "the fixture did not load");

    run(&lua, r#"_command("mapstatus", HOST); _drain()"#);
    assert_eq!(last_notice(&lua), "100", "the status button changed");

    run(&lua, r#"_command("mapstop", HOST); _drain()"#);
    assert_eq!(last_checkpoint(&lua), "1,9,0", "the stop button did not publish code 9");

    run(&lua, r#"_command("mapclear", HOST); _drain()"#);
    let gone: bool = lua
        .load(r#"return _find("HTTPMAP_cmds") == nil"#)
        .eval()
        .expect("cleared");
    assert!(gone, "the clear button left the import behind");
}

#[test]
fn mapgoto_button_fetches_the_requested_map() {
    let lua = with_map();
    run(&lua, r#"_command("mapgoto", HOST, "cmds"); _drain()"#);
    let position: Vec<f64> = lua
        .load(r#"return {_player_position.x, _player_position.y, _player_position.z}"#)
        .eval()
        .expect("position");
    assert_eq!(
        position,
        vec![3.0, 10.0, 5.0],
        "the goto button did not teleport to the requested map origin: {position:?}"
    );
}

#[test]
fn ungroup_button_unwinds_a_live_group() {
    let lua = with_named_group();
    run(&lua, r#"_command("mapungroup", HOST); _drain()"#);
    assert_ungrouped(&lua, "the ungroup button");
}

fn assert_ungrouped(lua: &Lua, actor: &str) {
    let (group_gone, part_moved): (bool, bool) = lua
        .load(
            r#"
            local root = _find("HTTPMAP_abc123")
            local g = root and root:FindFirstChild("Group_1")
            local p = root and root:FindFirstChild("Part_2")
            return g == nil, p ~= nil and p.Value ~= nil and p.Value.Parent == workspace
            "#,
        )
        .eval()
        .expect("ungroup inspection");
    assert!(group_gone, "{actor} did not remove the group ref");
    assert!(part_moved, "{actor} did not move the part out of the group");
}

#[test]
fn here_and_original_buttons_choose_the_next_load_origin() {
    let here = with_map();
    run(&here, r#"_MOCK_PLAYER_POSITION = {10, 8, 10}"#);
    run(&here, r#"_command("maphere", HOST)"#);
    run(&here, r#"_command("map", HOST); _drain()"#);
    assert_eq!(
        origin(&here),
        vec![10.0, 8.0, 10.0],
        "the maphere button was ignored"
    );

    let original = with_map();
    run(&original, r#"_MOCK_PLAYER_POSITION = {10, 8, 10}"#);
    run(&original, r#"_command("maporiginal", HOST)"#);
    run(&original, r#"_command("map", HOST); _drain()"#);
    assert_eq!(
        origin(&original),
        vec![3.0, 4.0, 5.0],
        "the maporiginal button was ignored"
    );
}

#[test]
fn map_button_retains_every_typed_action() {
    let lua = with_map();
    run(&lua, r#"_command("map", HOST); _drain()"#);
    let built: bool = lua.load(r#"return _find("CmdPart") ~= nil"#).eval().expect("part");
    assert!(built, "the default map action stopped loading");

    run(&lua, r#"_command("map", HOST, "status"); _drain()"#);
    assert_eq!(last_notice(&lua), "100", "typed status action changed");

    let (ok, report): (bool, String) = lua
        .load(r#"local ok, err = pcall(_command, "map", HOST, "debug") return ok, tostring(err)"#)
        .eval()
        .expect("typed debug");
    assert!(!ok && report.contains("parts b of b"), "typed debug action changed: {report}");

    let (ok, report): (bool, String) = lua
        .load(r#"local ok, err = pcall(_command, "map", HOST, "diagnose") return ok, tostring(err)"#)
        .eval()
        .expect("typed diagnose");
    assert!(!ok && report.contains("keys="), "typed diagnose action changed: {report}");

    // diagnose leaves a deliberately failing spawn on the queue; absorb it
    // before the next drain so it cannot mask the later assertions.
    let (drained, _): (bool, String) = pcall(
        &lua,
        r#"local ok, err = pcall(_drain) return ok, tostring(err)"#,
    );
    assert!(!drained, "diagnose did not queue its spawn probe");

    run(&lua, r#"_command("map", HOST, "stop"); _drain()"#);
    assert_eq!(last_checkpoint(&lua), "1,9,0", "typed stop action changed");

    run(&lua, r#"_command("map", HOST, "clear"); _drain()"#);
    let gone: bool = lua
        .load(r#"return _find("HTTPMAP_cmds") == nil"#)
        .eval()
        .expect("cleared");
    assert!(gone, "typed clear action changed");

    // The `map` button takes one action string; the goto id is part of it.
    // A fresh sandbox also keeps the request-rate gap out of the way.
    let goto = with_map();
    run(&goto, r#"_command("map", HOST, "goto cmds"); _drain()"#);
    let position: Vec<f64> = goto
        .load(r#"return {_player_position.x, _player_position.y, _player_position.z}"#)
        .eval()
        .expect("position");
    assert_eq!(position, vec![3.0, 10.0, 5.0], "typed goto action changed: {position:?}");

    let grouped = with_named_group();
    run(&grouped, r#"_command("map", HOST, "ungroup"); _drain()"#);
    assert_ungrouped(&grouped, "typed ungroup action");

    let here = with_map();
    run(&here, r#"_MOCK_PLAYER_POSITION = {10, 8, 10}"#);
    run(&here, r#"_command("map", HOST, "here")"#);
    run(&here, r#"_command("map", HOST); _drain()"#);
    assert_eq!(origin(&here), vec![10.0, 8.0, 10.0], "typed here action changed");

    let original = with_map();
    run(&original, r#"_MOCK_PLAYER_POSITION = {10, 8, 10}"#);
    run(&original, r#"_command("map", HOST, "original")"#);
    run(&original, r#"_command("map", HOST); _drain()"#);
    assert_eq!(
        origin(&original),
        vec![3.0, 4.0, 5.0],
        "typed original action changed"
    );
}

#[test]
fn every_button_checks_host_authorization() {
    let lua = with_map();
    lua.load(
        r#"
        _auth_checks = 0
        local realGetHost = getHost
        getHost = function(...)
            _auth_checks = _auth_checks + 1
            return realGetHost(...)
        end
        "#,
    )
    .exec()
    .expect("auth probe");

    // `isHost` is the only caller of `getHost` in the addon, so one increment
    // per callback proves every button runs the guard before doing its work.
    for id in EXPECTED_IDS {
        lua.load(format!(
            "_auth_checks = 0; pcall(_command, \"{id}\", HOST)"
        ))
        .exec()
        .expect("button call");
        let checks: usize = lua.load("return _auth_checks").eval().expect("auth count");
        assert_eq!(checks, 1, "`{id}` did not check host authorization");
    }
}

#[test]
fn a_non_host_cannot_drive_any_addon_command() {
    // Report buttons stay silent for a stranger, including the typed `map`
    // actions that used to be the only way to reach them.
    let lua = with_map();
    for code in [
        r#"local ok, err = pcall(_command, "mapdebug", GUEST) return ok, tostring(err)"#,
        r#"local ok, err = pcall(_command, "mapdiagnose", GUEST) return ok, tostring(err)"#,
        r#"local ok, err = pcall(_command, "map", GUEST, "debug") return ok, tostring(err)"#,
        r#"local ok, err = pcall(_command, "map", GUEST, "diagnose") return ok, tostring(err)"#,
    ] {
        let (ok, report) = pcall(&lua, code);
        assert!(ok, "a guest ran a report button: {report}");
    }

    // Broadcast and goto buttons do nothing for a stranger.
    let lua2 = with_map();
    run(&lua2, r#"_command("mapstatus", GUEST); _drain()"#);
    let notices: usize = lua2.load("return #_notices").eval().expect("notices");
    assert_eq!(notices, 0, "a guest got a status broadcast");
    run(&lua2, r#"_command("mapgoto", GUEST, "cmds"); _drain()"#);
    let moved: bool = lua2.load("return _player_position ~= nil").eval().expect("goto");
    assert!(!moved, "a guest teleported through the goto button");

    // Stop/clear buttons cannot touch a guest's loaded map.
    let lua3 = with_map();
    run(&lua3, r#"_command("map", HOST); _drain()"#);
    let checkpoint = last_checkpoint(&lua3);
    run(&lua3, r#"_command("mapstop", GUEST); _drain()"#);
    assert_eq!(last_checkpoint(&lua3), checkpoint, "a guest stopped the map");
    run(&lua3, r#"_command("mapclear", GUEST); _drain()"#);
    let alive: bool = lua3
        .load(r#"return _find("HTTPMAP_cmds") ~= nil"#)
        .eval()
        .expect("root");
    assert!(alive, "a guest cleared the map");

    // A guest cannot retarget the next load through here/original.
    let lua4 = with_map();
    run(&lua4, r#"_MOCK_PLAYER_POSITION = {10, 8, 10}"#);
    run(&lua4, r#"_command("maphere", GUEST)"#);
    run(&lua4, r#"_command("maporiginal", GUEST)"#);
    run(&lua4, r#"_command("map", HOST); _drain()"#);
    assert_eq!(
        origin(&lua4),
        vec![10.0, 68.0, 10.0],
        "a guest changed the load origin"
    );

    let lua5 = with_named_group();
    run(&lua5, r#"_command("mapungroup", GUEST); _drain()"#);
    let (group_gone, part_moved): (bool, bool) = lua5
        .load(
            r#"
            local root = _find("HTTPMAP_abc123")
            local g = root and root:FindFirstChild("Group_1")
            local p = root and root:FindFirstChild("Part_2")
            return g == nil, p ~= nil and p.Value ~= nil and p.Value.Parent == workspace
            "#,
        )
        .eval()
        .expect("ungroup inspection");
    assert!(!group_gone, "a guest ungrouped a live group");
    assert!(!part_moved, "a guest moved a grouped part");
}

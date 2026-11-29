use loader_sim::{load_script, sandbox};

/// Opt-in validation of a merged/live generated addon:
/// `SCPRP_LIVE_ADDON=/path/to/addon.lua cargo test -p loader-sim --test live_addon_names`
///
/// The mock's `http` ignores the script's URL and serves this fixture, so the
/// live script's own manifest/page handling is exercised unchanged.
const FIXTURE: &str = r#"
MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=1, origin={0,0,0} }
MOCK_BATCHES = { [0] = {
  schema=1, id="abc123", start=0, next=1, done=true, groups={},
  items = { {
    "Live Source Name", "Part",
    {0,0,0,1,0,0,0,1,0,0,0,1},
    {4,1,4}, {1,1,1}, "Plastic", 0, 0, true, true,
    "Block", false, {},
    {"Smooth","Smooth","Smooth","Smooth","Smooth","Smooth"},
    {}, 0, {}
  } }
} }
"#;

#[test]
fn merged_live_addon_writes_only_recovery_names() {
    let Some(path) = std::env::var_os("SCPRP_LIVE_ADDON") else {
        return;
    };
    let script = std::fs::read_to_string(&path).expect("read live addon");
    let lua = sandbox().expect("sandbox");
    lua.load(FIXTURE).exec().expect("fixture");
    load_script(&lua, &script).expect("live addon loads");
    lua.load(
        r#"
        local host = { UserId = 1, Name = "Host" }
        _fire("chatted", { Value = { host, "!mapload" } })
        _drain()
        "#,
    )
    .exec()
    .expect("load run");

    let bad: Vec<String> = lua
        .load(
            r#"
            local bad = {}
            local function allowed(n)
              return n == "HTTPMAP_CHECKPOINT"
                or n == "HTTPMAP_PROGRESS_V1" or n == "HTTPMAP_ORIGIN_V1"
                or string.match(n, "^HTTPMAP_%x+$") ~= nil
                or string.match(n, "^Part_%d+$") ~= nil
                or string.match(n, "^Pending_%d+$") ~= nil
                or string.match(n, "^Group_%d+$") ~= nil
                or string.match(n, "^Ungroup_%d+$") ~= nil
                or n == "HTTPMAP_PROGRESS_TRACK_V1"
                or n == "HTTPMAP_PROGRESS_FILL_V1"
            end
            for _, n in ipairs(_name_writes) do
              if not allowed(n) then bad[#bad+1] = n end
            end
            if _name_writes[#_name_writes] == "Live Source Name" then
              bad[#bad+1] = "source name leaked"
            end
            return bad
            "#,
        )
        .eval()
        .expect("inspection");
    assert!(bad.is_empty(), "live addon wrote non-metadata names: {bad:?}");
}

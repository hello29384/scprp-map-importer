//! Same-id replacement safety.
//!
//! A map may be reconverted under the same id and bearer token (desktop/local
//! reconversion). The manifest now carries a content fingerprint which the
//! loader stores in the progress marker's Z. A changed fingerprint is code 29:
//! refuse before touching geometry, and require an explicit !mapclear.

use loader_sim::{load_addon, sandbox, Lua};

const ROW_HELPER: &str = r#"
local function row(name)
  return {
    name, "Part",
    {0,0,0,1,0,0,0,1,0,0,0,1}, {2,1,2}, {1,1,1}, "Plastic", 0, 0, true, true,
    "Block", false, {},
    {"Smooth","Smooth","Smooth","Smooth","Smooth","Smooth"},
    {}, 0, {}
  }
end
function _rows(from, to)
  local out = {}
  for i = from, to do out[#out + 1] = row("Row " .. i) end
  return out
end
function _row_named(name) return row(name) end
"#;

/// Plain-data snapshot/restore of the mocked workspace, so a test can start a
/// genuinely fresh addon over the very same map instances.
const TREE_IO: &str = r#"
function _snapshot_tree()
  local ids, order = {}, {}
  local function collect(obj)
    if ids[obj] then return end
    ids[obj] = #order + 1
    order[#order + 1] = obj
    for _, child in ipairs(obj:GetChildren()) do collect(child) end
  end
  collect(workspace)
  local out = {}
  for i, obj in ipairs(order) do
    local cf = rawget(obj, "_cframe")
    local p = cf and cf.Position
    local target = 0
    if obj.ClassName == "ObjectValue" and obj.Value then target = ids[obj.Value] or 0 end
    local kids = {}
    for _, child in ipairs(obj:GetChildren()) do kids[#kids + 1] = tostring(ids[child]) end
    local value = rawget(obj, "Value")
    out[i] = table.concat({
      tostring(i), obj.ClassName, rawget(obj, "_name") or obj.ClassName,
      cf and "1" or "0",
      p and tostring(p.x) or "0", p and tostring(p.y) or "0", p and tostring(p.z) or "0",
      tostring(target), value == nil and "nil" or tostring(value),
      table.concat(kids, ";")
    }, ",")
  end
  return table.concat(out, "|")
end

function _restore_tree(s)
  for _, child in ipairs(workspace:GetChildren()) do child:Destroy() end
  local rows, objects = {}, {}
  for row in string.gmatch(s, "[^|]+") do
    local fields = {}
    for field in string.gmatch(row, "[^,]+") do fields[#fields + 1] = field end
    rows[#rows + 1] = fields
  end
  for _, fields in ipairs(rows) do
    local id = tonumber(fields[1])
    local obj = id == 1 and workspace or Instance.new(fields[2])
    rawset(obj, "_name", fields[3])
    if fields[4] == "1" then
      rawset(obj, "_cframe", CFrame.new(tonumber(fields[5]), tonumber(fields[6]), tonumber(fields[7])))
    end
    objects[id] = obj
  end
  for _, fields in ipairs(rows) do
    local obj = objects[tonumber(fields[1])]
    local target = tonumber(fields[8])
    if target and target > 0 then
      obj.Value = objects[target]
    elseif fields[9] ~= "nil" then
      if fields[2] == "NumberValue" then obj.Value = tonumber(fields[9])
      elseif fields[2] == "BoolValue" then obj.Value = fields[9] == "true"
      elseif fields[2] ~= "ObjectValue" then obj.Value = fields[9] end
    end
    for id in string.gmatch(fields[10] or "", "[^;]+") do
      objects[tonumber(id)].Parent = obj
    end
  end
end
"#;

fn fire(lua: &Lua, command: &str) {
    lua.load(format!(
        "local host = {{ UserId = 1, Name = 'Host' }} \
         _fire('chatted', {{ Value = {{ host, '{}' }} }}) _drain()",
        command
    ))
    .exec()
    .expect("command run");
}

fn report(lua: &Lua) -> String {
    lua.load(
        r#"local ok, err = pcall(_command, "mapdebug", "Host")
           return tostring(err)"#,
    )
    .eval()
    .expect("debug report")
}

fn committed_cursors(lua: &Lua) -> Vec<i64> {
    lua.load(
        "local out = {} for _, m in ipairs(_resume_markers) do \
         if m[1] < 0 then out[#out+1] = m[2] end end return out",
    )
    .eval()
    .expect("committed cursors")
}

/// Geometry, refs and cursor: what must not change on a code 29 refusal. The
/// checkpoint's diagnostic CFrame is deliberately excluded — it records the
/// refusal code and is expected to change.
fn geometry(lua: &Lua) -> (usize, usize, Vec<i64>, Vec<String>) {
    let parts: usize = lua.load("return _made_parts").eval().expect("parts");
    let refs: usize = lua
        .load(
            r#"local n = 0 local root = _find("HTTPMAP_abc123")
               if root then for _, e in ipairs(root:GetChildren()) do
                 if e.ClassName == "ObjectValue" then n = n + 1 end
               end end return n"#,
        )
        .eval()
        .expect("refs");
    let names: Vec<String> = lua
        .load(
            r#"local out = {} local function walk(o)
                 for _, c in ipairs(o:GetChildren()) do
                   if c.ClassName == "Part" then out[#out+1] = tostring(c.Name) end
                   walk(c)
                 end
               end walk(workspace) table.sort(out) return out"#,
        )
        .eval()
        .expect("part names");
    (parts, refs, committed_cursors(lua), names)
}

fn marker_version(lua: &Lua) -> f64 {
    lua.load(
        r#"local p = _find("HTTPMAP_abc123"):FindFirstChild("HTTPMAP_PROGRESS_V1").CFrame.Position
           return p.Z or p.z"#,
    )
    .eval()
    .expect("marker version")
}

fn restarted(map: &str) -> Lua {
    let lua = sandbox().expect("fresh sandbox");
    lua.load(TREE_IO).exec().expect("tree io");
    lua.load(format!("_restore_tree({})", lua_obfuscate::lua_quote(map)))
        .exec()
        .expect("restore workspace");
    lua
}

fn load(lua: &Lua) {
    // Keep cosmetic names so tests can identify individual rows by name.
    load_addon(lua, "https://example.test", "token", "{}", true).expect("addon loads");
}

fn assert_refused(lua: &Lua) {
    let text = report(lua);
    assert!(text.contains("code cj"), "expected code 29: {text}");
}

#[test]
fn same_id_smaller_total_with_a_new_version_is_refused_without_touching_the_map() {
    let lua = sandbox().expect("sandbox");
    lua.load(ROW_HELPER).exec().expect("rows");
    lua.load(
        r#"
        MOCK_MANIFEST = {schema=1,id="abc123",name="Workspace",total=3,origin={0,0,0},version=11}
        MOCK_BATCHES = {[0]={schema=1,id="abc123",start=0,next=3,done=true,
          items=_rows(1,3),groups={}}}
        "#,
    )
    .exec()
    .expect("fixture");
    load(&lua);
    fire(&lua, "!mapload");
    let before = geometry(&lua);

    // The desktop re-conversion replaced the map under the same id/token with
    // fewer rows and a new content fingerprint.
    lua.load(
        r#"
        MOCK_MANIFEST = {schema=1,id="abc123",name="Workspace",total=1,origin={0,0,0},version=12}
        MOCK_BATCHES = {[0]={schema=1,id="abc123",start=0,next=1,done=true,
          items={_row_named("REPLACEMENT")},groups={}}}
        "#,
    )
    .exec()
    .expect("replacement fixture");
    fire(&lua, "!mapload");

    assert_refused(&lua);
    assert_eq!(geometry(&lua), before, "code 29 mutated the old import");
    assert_eq!(marker_version(&lua), 11.0, "refusal rewrote the old version");
    assert!(report(&lua).contains("parts d of b"), "cursor was not stale: {}", report(&lua));

    // Only an explicit clear may install the replacement.
    fire(&lua, "!mapclear");
    fire(&lua, "!mapload");
    let found: bool = lua.load(r#"return _find("REPLACEMENT") ~= nil"#).eval().expect("replacement");
    assert!(found, "explicit clear did not allow the replacement to load: {}", report(&lua));
    assert_eq!(marker_version(&lua), 12.0, "new version was not adopted after clear");
    assert!(!report(&lua).contains("code cj"), "clear left the refusal behind: {}", report(&lua));
}

#[test]
fn same_id_larger_total_with_a_new_version_is_refused_without_merging_rows() {
    let lua = sandbox().expect("sandbox");
    lua.load(ROW_HELPER).exec().expect("rows");
    lua.load(
        r#"
        MOCK_MANIFEST = {schema=1,id="abc123",name="Workspace",total=2,origin={0,0,0},version=21}
        MOCK_BATCHES = {[0]={schema=1,id="abc123",start=0,next=2,done=true,
          items=_rows(1,2),groups={}}}
        "#,
    )
    .exec()
    .expect("fixture");
    load(&lua);
    fire(&lua, "!mapload");
    let before = geometry(&lua);

    lua.load(
        r#"
        MOCK_MANIFEST = {schema=1,id="abc123",name="Workspace",total=4,origin={0,0,0},version=22}
        MOCK_BATCHES = {
          [0]={schema=1,id="abc123",start=0,next=2,done=false,items=_rows(1,2),groups={}},
          [2]={schema=1,id="abc123",start=2,next=4,done=true,items={
            _row_named("NEW3"), _row_named("NEW4")},groups={}}
        }
        "#,
    )
    .exec()
    .expect("larger replacement");
    fire(&lua, "!mapload");

    assert_refused(&lua);
    assert_eq!(geometry(&lua), before, "old and new rows were mixed");
    assert!(!lua.load(r#"return _find("NEW3") ~= nil"#).eval::<bool>().expect("new3"));
    assert!(!lua.load(r#"return _find("NEW4") ~= nil"#).eval::<bool>().expect("new4"));
}

#[test]
fn same_id_same_total_different_rows_are_refused_by_the_content_fingerprint() {
    let lua = sandbox().expect("sandbox");
    lua.load(ROW_HELPER).exec().expect("rows");
    lua.load(
        r#"
        MOCK_MANIFEST = {schema=1,id="abc123",name="Workspace",total=2,origin={0,0,0},version=31}
        MOCK_BATCHES = {[0]={schema=1,id="abc123",start=0,next=2,done=true,
          items=_rows(1,2),groups={}}}
        "#,
    )
    .exec()
    .expect("fixture");
    load(&lua);
    fire(&lua, "!mapload");
    let before = geometry(&lua);

    // Total is unchanged; only row content (and the fingerprint) differs.
    lua.load(
        r#"
        MOCK_MANIFEST = {schema=1,id="abc123",name="Workspace",total=2,origin={0,0,0},version=32}
        MOCK_BATCHES = {[0]={schema=1,id="abc123",start=0,next=2,done=true,
          items={_row_named("CHANGED1"), _row_named("CHANGED2")},groups={}}}
        "#,
    )
    .exec()
    .expect("changed rows");
    fire(&lua, "!mapload");

    assert_refused(&lua);
    assert_eq!(geometry(&lua), before, "rows from the new export leaked in");
}

#[test]
fn a_manifest_without_a_version_still_loads_and_adopts_the_first_real_version() {
    let lua = sandbox().expect("sandbox");
    lua.load(ROW_HELPER).exec().expect("rows");
    lua.load(
        r#"
        MOCK_MANIFEST = {schema=1,id="abc123",name="Workspace",total=2,origin={0,0,0}}
        MOCK_BATCHES = {
          [0]={schema=1,id="abc123",start=0,next=1,done=false,items=_rows(1,1),groups={}}
        }
        "#,
    )
    .exec()
    .expect("legacy fixture");
    load(&lua);
    fire(&lua, "!mapload");
    assert_eq!(committed_cursors(&lua), vec![0, 1], "legacy load stalled");
    assert_eq!(marker_version(&lua), 0.0, "a legacy manifest invented a version");

    // A server upgrade starts sending versions. The legacy import adopts the
    // current one and resumes rather than failing every existing map.
    lua.load(
        r#"
        MOCK_MANIFEST = {schema=1,id="abc123",name="Workspace",total=2,
          origin={0,0,0},version=41}
        MOCK_BATCHES[1] = {schema=1,id="abc123",start=1,next=2,done=true,
          items=_rows(2,2),groups={}}
        "#,
    )
    .exec()
    .expect("versioned manifest");
    fire(&lua, "!mapload");
    // Adoption persists the version with an extra write of the same cursor;
    // no row is rebuilt and the resume still reaches row 2.
    assert_eq!(committed_cursors(&lua).last(), Some(&2), "adoption blocked the resume");
    assert_eq!(marker_version(&lua), 41.0, "adopted version was not persisted");
    assert!(!report(&lua).contains("code cj"), "adoption was treated as a change: {}", report(&lua));
}

#[test]
fn a_version_persists_across_a_restart_and_a_reconversion_after_it_is_refused() {
    let first = sandbox().expect("first sandbox");
    first.load(TREE_IO).exec().expect("tree io");
    first.load(ROW_HELPER).exec().expect("rows");
    first.load(
        r#"
        MOCK_MANIFEST = {schema=1,id="abc123",name="Workspace",total=2,origin={0,0,0},version=51}
        MOCK_BATCHES = {[0]={schema=1,id="abc123",start=0,next=2,done=true,
          items=_rows(1,2),groups={}}}
        "#,
    )
    .exec()
    .expect("fixture");
    load(&first);
    fire(&first, "!mapload");
    assert_eq!(marker_version(&first), 51.0, "fresh load did not persist its version");

    // Only map instances cross the addon restart; the Lua locals do not.
    let map: String = first.load("return _snapshot_tree()").eval().expect("snapshot");
    let second = restarted(&map);
    second.load(ROW_HELPER).exec().expect("rows");
    second.load(
        r#"
        MOCK_MANIFEST = {schema=1,id="abc123",name="Workspace",total=2,origin={0,0,0},version=51}
        MOCK_BATCHES = {[0]={schema=1,id="abc123",start=0,next=2,done=true,
          items=_rows(1,2),groups={}}}
        "#,
    )
    .exec()
    .expect("same fixture");
    load(&second);
    assert_eq!(marker_version(&second), 51.0, "restart lost the stored version");

    let before = geometry(&second);
    second.load(
        r#"
        MOCK_MANIFEST = {schema=1,id="abc123",name="Workspace",total=2,origin={0,0,0},version=52}
        MOCK_BATCHES = {[0]={schema=1,id="abc123",start=0,next=2,done=true,
          items={_row_named("AFTER-RESTART"), _rows(2,2)[1]},groups={}}}
        "#,
    )
    .exec()
    .expect("reconversion fixture");
    fire(&second, "!mapload");

    assert_refused(&second);
    assert_eq!(geometry(&second), before, "restarted resume mixed the reconverted rows");
    assert_eq!(marker_version(&second), 51.0, "refusal overwrote the persisted version");
}

#[test]
fn a_shrunk_total_after_a_restart_is_code_29_not_a_bad_resume() {
    let first = sandbox().expect("first sandbox");
    first.load(TREE_IO).exec().expect("tree io");
    first.load(ROW_HELPER).exec().expect("rows");
    first.load(
        r#"
        MOCK_MANIFEST = {schema=1,id="abc123",name="Workspace",total=3,origin={0,0,0},version=61}
        MOCK_BATCHES = {[0]={schema=1,id="abc123",start=0,next=3,done=true,
          items=_rows(1,3),groups={}}}
        "#,
    )
    .exec()
    .expect("fixture");
    load(&first);
    fire(&first, "!mapload");

    let map: String = first.load("return _snapshot_tree()").eval().expect("snapshot");
    let second = restarted(&map);
    second.load(ROW_HELPER).exec().expect("rows");
    second.load(
        r#"
        MOCK_MANIFEST = {schema=1,id="abc123",name="Workspace",total=1,origin={0,0,0},version=62}
        MOCK_BATCHES = {[0]={schema=1,id="abc123",start=0,next=1,done=true,
          items=_rows(1,1),groups={}}}
        "#,
    )
    .exec()
    .expect("shorter replacement");
    load(&second);
    let before = geometry(&second);
    fire(&second, "!mapload");

    // The cursor (3) exceeds the new total (1). Without the version check this
    // is either code 14 or a silently empty load; with it, it is code 29.
    assert_refused(&second);
    assert_eq!(geometry(&second), before, "shrunk map mutated the old import");
}

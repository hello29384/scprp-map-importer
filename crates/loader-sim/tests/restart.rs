//! Cross-restart parity tests.
//!
//! A same-sandbox second `!mapload` is not a restart: the addon's Lua locals
//! (root, meta, cursor) survive it. These tests snapshot the mocked workspace
//! and rebuild it in a *fresh* sandbox before reloading the generated addon,
//! so only the map instances carry state across the boundary — exactly what a
//! server addon restart does.

use loader_sim::{load_addon, sandbox, Lua};
use mlua::{Error, UserData, Value};
use serde_json::Value as JValue;

const JSON_MANIFEST: &str = r#"{"schema":1,"id":"abc","name":"Workspace","total":1,"origin":[0,0,0]}"#;
const JSON_ROW: &str = r#"["P","Part",[0,0,0,1,0,0,0,1,0,0,0,1],[4,1,4],[1,1,1],"Plastic",0,0,true,true,"Block",false,[],["Smooth","Smooth","Smooth","Smooth","Smooth","Smooth"],[],0,[]]"#;

fn json_batch(row: &str) -> String {
    format!(r#"{{"schema":1,"id":"abc","start":0,"next":1,"done":true,"items":[{row}],"groups":[]}}"#)
}

/// Plain-data snapshot/restore of the mocked workspace. ObjectValue targets
/// are stored as ids so identity survives the transfer.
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
    local text = rawget(obj, "_text")
    out[i] = table.concat({
      tostring(i), obj.ClassName, rawget(obj, "_name") or obj.ClassName,
      cf and "1" or "0",
      p and tostring(p.x) or "0", p and tostring(p.y) or "0", p and tostring(p.z) or "0",
      tostring(target), value == nil and "nil" or tostring(value),
      text and string.gsub(tostring(text), "[,|]", function(c)
        return string.format("%%%02X", string.byte(c))
      end) or "nil",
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
    -- The global `workspace` is id 1 in every snapshot; rebuild into it.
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
    if fields[10] ~= "nil" then
      rawset(obj, "_text", string.gsub(fields[10], "%%(%x%x)", function(hex)
        return string.char(tonumber(hex, 16))
      end))
    end
    for id in string.gmatch(fields[11] or "", "[^;]+") do
      objects[tonumber(id)].Parent = obj
    end
  end
end
"#;

/// Sanitized stand-in for the deployed V1 loader's ref scan: it validates X
/// and then destroys every ObjectValue whose NumberValue has no readable
/// BoolValue flags (which is how it reads a packed ref: as pending).
const V1_SCAN: &str = r#"
function _v1_scan(rootName, total)
  local root = f(rootName)
  local marker = root and root:FindFirstChild("HTTPMAP_PROGRESS_V1")
  if not marker or not marker.CFrame then return "no-marker" end
  local p = marker.CFrame.Position
  local x = p.X or p.x
  if type(x) ~= "number" or x < 0 or x > total or x ~= math.floor(x) then
    return "refused"
  end
  local destroyed = 0
  for _, entry in ipairs(root:GetChildren()) do
    if entry.ClassName == "ObjectValue" then
      local index, flags = nil, 0
      for _, child in ipairs(entry:GetChildren()) do
        if child.ClassName == "NumberValue" then index = child.Value
        elseif child.ClassName == "BoolValue" then flags = flags + 1 end
      end
      if type(index) == "number" and flags == 0 then
        if entry.Value then entry.Value:Destroy() end
        entry:Destroy()
        destroyed = destroyed + 1
      end
    end
  end
  return "scanned:" .. destroyed
end
"#;

const ROW_HELPER: &str = r#"
local function row(i)
  return {
    "Row " .. i, "Part",
    {0,0,0,1,0,0,0,1,0,0,0,1}, {2,1,2}, {1,1,1}, "Plastic", 0, 0, true, true,
    "Block", false, {},
    {"Smooth","Smooth","Smooth","Smooth","Smooth","Smooth"},
    {}, 0, {}
  }
end
function _rows(from, to)
  local out = {}
  for i = from, to do out[#out + 1] = row(i) end
  return out
end
"#;

fn snapshot(lua: &Lua) -> String {
    lua.load("return _snapshot_tree()").eval().expect("snapshot")
}

fn restarted(map: &str) -> Lua {
    let lua = sandbox().expect("fresh sandbox");
    lua.load(TREE_IO).exec().expect("tree io");
    lua.load(format!("_restore_tree({})", lua_obfuscate::lua_quote(map)))
        .exec()
        .expect("restore workspace");
    lua
}

fn fire(lua: &Lua, command: &str) {
    lua.load(format!(
        "local host = {{ UserId = 1, Name = 'Host' }} \
         _fire('chatted', {{ Value = {{ host, '{}' }} }}) _drain()",
        command
    ))
    .exec()
    .expect("command run");
}

/// Cursors committed through the guarded marker: X is the -1 format sentinel,
/// Y is the real cursor. The marker's own creation write (X = 0) is skipped.
fn committed_cursors(lua: &Lua) -> Vec<i64> {
    lua.load(
        "local out = {} for _, m in ipairs(_resume_markers) do \
         if m[1] < 0 then out[#out+1] = m[2] end end return out",
    )
    .eval()
    .expect("committed cursors")
}

fn ref_info(lua: &Lua) -> (usize, usize, usize, usize) {
    lua.load(
        r#"
        local pending, done, groups, total = 0, 0, 0, 0
        local root = _find("HTTPMAP_abc123")
        for _, entry in ipairs(root:GetChildren()) do
          if entry.ClassName == "ObjectValue" then
            total = total + 1
            local value
            for _, child in ipairs(entry:GetChildren()) do
              if child.ClassName == "NumberValue" then value = child.Value end
            end
            local state = value and value % 4 or -1
            if state == 0 then pending = pending + 1
            elseif state == 1 then done = done + 1
            elseif state == 2 then groups = groups + 1 end
          end
        end
        return pending, done, groups, total
        "#,
    )
    .eval()
    .expect("ref info")
}

#[test]
fn fresh_sandbox_resumes_from_the_persisted_numeric_cursor() {
    let first_fixture = r#"
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=30, origin={0,0,0} }
        MOCK_BATCHES = {
          [0] = { schema=1, id="abc123", start=0, next=25, done=false, items=_rows(1,25), groups={} }
        }
    "#;
    let both_fixtures = r#"
        MOCK_BATCHES[25] = {
          schema=1, id="abc123", start=25, next=30, done=true, items=_rows(26,30), groups={}
        }
    "#;

    let first = sandbox().expect("first sandbox");
    first.load(TREE_IO).exec().expect("tree io");
    first.load(ROW_HELPER).exec().expect("rows");
    first.load(first_fixture).exec().expect("fixture");
    load_addon(&first, "https://example.test", "token", "{}", false).expect("addon loads");
    fire(&first, "!mapload");

    assert_eq!(committed_cursors(&first), (0..=25).collect::<Vec<_>>());
    let first_parts: usize = first.load("return _made_parts").eval().expect("parts");
    assert_eq!(first_parts, 30, "25 rows + checkpoint + track + fill + 2 markers");

    // A genuinely fresh addon execution over the same map instances.
    let snap = snapshot(&first);
    let second = restarted(&snap);
    second.load(ROW_HELPER).exec().expect("rows");
    second.load(first_fixture).exec().expect("fixture");
    second.load(both_fixtures).exec().expect("second page");
    load_addon(&second, "https://example.test", "token", "{}", false).expect("addon loads");
    fire(&second, "!mapload");

    // Restored instances are created with rawset, so only new writes are
    // logged: the resumed run must persist rows 26-30 exactly once.
    assert_eq!(
        committed_cursors(&second),
        (26..=30).collect::<Vec<_>>(),
        "fresh addon did not resume at the persisted row"
    );
    let (pending, done, groups, total) = ref_info(&second);
    assert_eq!((pending, done, groups, total), (0, 30, 0, 30), "restart duplicated or lost refs");
    let second_parts: usize = second.load("return _made_parts").eval().expect("parts");
    assert_eq!(second_parts, 35, "restart rebuilt committed rows");
    // Restored names are rawset (not logged) and the resumed load writes none
    // of its own: no Part_N / Group_N text was spent on this resume.
    let names: Vec<String> = second.load("return _name_writes").eval().expect("names");
    assert!(names.is_empty(), "restart wrote per-part names: {names:?}");
}

#[test]
fn fresh_sandbox_resumes_three_child_numeric_refs() {
    // A map left by the previous loader build: three-child numeric refs and
    // persisted markers, but no packed metadata and no named refs.
    let seeded = r#"
        local function old_ref(index, first, second, target)
          local ref = Instance.new("ObjectValue")
          f(ref)
          local n = Instance.new("NumberValue"); n.Value = index; n.Parent = ref
          local a = Instance.new("BoolValue"); a.Value = first; a.Parent = ref
          local b = Instance.new("BoolValue"); b.Value = second; b.Parent = ref
          ref.Value = target
          ref.Parent = root
          return ref
        end
        root = Instance.new("Folder"); root.Name = "HTTPMAP_abc123"; f(root)
        local function marker(name, x, y, z)
          local p = Instance.new("Part"); p.Name = name
          p.CFrame = CFrame.new(x, y, z); p.Parent = root
        end
        marker("HTTPMAP_PROGRESS_V1", 2, 0, 0)
        marker("HTTPMAP_ORIGIN_V1", 0, 68, 0)
        marker("HTTPMAP_CHECKPOINT", 3, 1, 0)
        for i = 1, 2 do
          local p = Instance.new("Part"); p.Name = "Row " .. i; p.Parent = root
          old_ref(i, true, false, p)
        end
        -- A half-built row must be cleaned and then rebuilt, not counted.
        local stray = Instance.new("Part"); stray.Name = "Stale"; stray.Parent = root
        old_ref(3, false, false, stray)
    "#;

    let seed = sandbox().expect("seed sandbox");
    seed.load(TREE_IO).exec().expect("tree io");
    seed.load(seeded).exec().expect("seeded map");
    let second = restarted(&snapshot(&seed));

    second.load(ROW_HELPER).exec().expect("rows");
    second.load(
        r#"
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=5, origin={0,0,0} }
        MOCK_BATCHES = { [2] = {
          schema=1, id="abc123", start=2, next=5, done=true, items=_rows(3,5), groups={}
        } }
        "#,
    )
    .exec()
    .expect("fixture");
    load_addon(&second, "https://example.test", "token", "{}", false).expect("addon loads");
    fire(&second, "!mapload");

    let rows: Vec<String> = second
        .load(
            r#"
            local out = {}
            local root = _find("HTTPMAP_abc123")
            for _, entry in ipairs(root:GetChildren()) do
              if entry.ClassName == "Part" and string.sub(entry.Name, 1, 4) == "Row " then
                out[#out+1] = entry.Name
              end
            end
            table.sort(out); return out
            "#,
        )
        .eval()
        .expect("seeded rows");
    assert_eq!(rows, vec!["Row 1", "Row 2"], "seeded rows were not preserved: {rows:?}");
    let stale: bool = second.load(r#"return _find("Stale") ~= nil"#).eval().expect("stale");
    assert!(!stale, "pending row from the legacy ref was not cleaned");
    assert_eq!(committed_cursors(&second), (2..=5).collect::<Vec<_>>());
    // Two refs keep the old three-child layout; three new ones are packed.
    // Only the count of refs and the absence of pending leftovers matter here.
    let (pending, _, _, total) = ref_info(&second);
    assert_eq!((pending, total), (0, 5), "legacy resume ref count wrong");
    let (ok, report): (bool, String) = second
        .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug");
    assert!(!ok && report.contains("parts f of f"), "legacy resume stalled: {report}");
}

#[test]
fn fresh_sandbox_resumes_named_refs_from_the_deployed_addon() {
    let seeded = r#"
        local function named(name, target)
          local ref = Instance.new("ObjectValue"); ref.Name = name; ref.Value = target; ref.Parent = root
        end
        root = Instance.new("Folder"); root.Name = "HTTPMAP_abc123"; f(root)
        for _, name in ipairs({"HTTPMAP_PROGRESS_V1", "HTTPMAP_ORIGIN_V1", "HTTPMAP_CHECKPOINT",
                               "HTTPMAP_PROGRESS_TRACK_V1", "HTTPMAP_PROGRESS_FILL_V1"}) do
          local p = Instance.new("Part"); p.Name = name; p.Parent = root
        end
        local progress = root:FindFirstChild("HTTPMAP_PROGRESS_V1")
        progress.CFrame = CFrame.new(2, 0, 0)
        root:FindFirstChild("HTTPMAP_ORIGIN_V1").CFrame = CFrame.new(0, 68, 0)
        for i = 1, 2 do
          local p = Instance.new("Part"); p.Name = "Row " .. i; p.Parent = root
          named("Part_" .. i, p)
        end
    "#;

    let seed = sandbox().expect("seed sandbox");
    seed.load(TREE_IO).exec().expect("tree io");
    seed.load(seeded).exec().expect("seeded map");
    let second = restarted(&snapshot(&seed));

    second.load(ROW_HELPER).exec().expect("rows");
    second.load(
        r#"
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=4, origin={0,0,0} }
        MOCK_BATCHES = { [2] = {
          schema=1, id="abc123", start=2, next=4, done=true, items=_rows(3,4), groups={}
        } }
        "#,
    )
    .exec()
    .expect("fixture");
    load_addon(&second, "https://example.test", "token", "{}", false).expect("addon loads");
    fire(&second, "!mapload");

    assert_eq!(committed_cursors(&second), (2..=4).collect::<Vec<_>>());
    let refs: usize = second
        .load(
            r#"
            local n = 0
            for _, entry in ipairs(_find("HTTPMAP_abc123"):GetChildren()) do
              if entry.ClassName == "ObjectValue" then n = n + 1 end
            end
            return n
            "#,
        )
        .eval()
        .expect("refs");
    assert_eq!(refs, 4, "named refs were duplicated or lost: {refs}");
    let (ok, report): (bool, String) = second
        .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug");
    assert!(!ok && report.contains("parts e of e"), "named-ref resume stalled: {report}");
}

#[test]
fn fresh_sandbox_restart_keeps_a_failed_row_tombstone_without_retry() {
    let fixture = r#"
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=3, origin={0,0,0} }
        MOCK_BATCHES = { [0] = {
          schema=1, id="abc123", start=0, next=3, done=true,
          items={_rows(1,1)[1], (function()
            local bad = _rows(2,2)[1]; bad[5] = { 0.98765, 0, 0 }; return bad
          end)(), _rows(3,3)[1]}, groups={}
        } }
        row_fail_calls = 0
        local realColor = Color3.new
        Color3.new = function(r, g, b)
          if type(r) == "number" and r == 0.98765 then
            row_fail_calls = row_fail_calls + 1
            error("LEAK /srv/scprp https://secret.example token=secret-token", 0)
          end
          return realColor(r, g, b)
        end
    "#;

    let first = sandbox().expect("first sandbox");
    first.load(TREE_IO).exec().expect("tree io");
    first.load(ROW_HELPER).exec().expect("rows");
    first.load(fixture).exec().expect("fixture");
    load_addon(&first, "https://example.test", "token", "{}", false).expect("addon loads");
    fire(&first, "!mapload");
    assert_eq!(committed_cursors(&first), (0..=3).collect::<Vec<_>>());
    let calls: usize = first.load("return row_fail_calls").eval().expect("calls");
    assert_eq!(calls, 1, "the first load did not fail exactly once");

    let second = restarted(&snapshot(&first));
    second.load(ROW_HELPER).exec().expect("rows");
    second.load(
        r#"
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=3, origin={0,0,0} }
        MOCK_BATCHES = { [0] = {
          schema=1, id="abc123", start=0, next=3, done=true, items=_rows(1,3), groups={}
        } }
        row_fail_calls = 0
        "#,
    )
    .exec()
    .expect("fixture without failure injection");
    load_addon(&second, "https://example.test", "token", "{}", false).expect("addon loads");
    fire(&second, "!mapload");

    let calls: usize = second.load("return row_fail_calls").eval().expect("calls");
    assert_eq!(calls, 0, "fresh addon retried the failed row");
    let (tombstones, done): (usize, usize) = second
        .load(
            r#"
            local tombstones, done = 0, 0
            for _, entry in ipairs(_find("HTTPMAP_abc123"):GetChildren()) do
              if entry.ClassName == "ObjectValue" then
                local value
                for _, child in ipairs(entry:GetChildren()) do
                  if child.ClassName == "NumberValue" then value = child.Value end
                end
                if value and value < 0 then tombstones = tombstones + 1
                elseif value and value % 4 == 1 and entry.Value then done = done + 1 end
              end
            end
            return tombstones, done
            "#,
        )
        .eval()
        .expect("tombstones");
    assert_eq!((tombstones, done), (1, 2), "restart lost the failed-row bookmark: {tombstones}/{done}");
}

#[test]
fn fresh_sandbox_reuses_persistent_signs_and_clear_removes_them() {
    // One sign row with baked text, in the same shape the bot embeds.
    const SIGNS: &str = r#"{[1]={"SignBoard","Part",{0,0,0,1,0,0,0,1,0,0,0,1},{6,1,1},{1,1,1},
      "Plastic",0,0,true,true,"Block",false,{},
      {"Smooth","Smooth","Smooth","Smooth","Smooth","Smooth"},{},0,
      {{"SurfaceGui","Front","FixedSize",{800,600},50,1,1,false,0,true,
        {{"TextLabel","Label",{0,1,0,1},{0,0,0,0},{0,0},0,{1,1,1},0,{0,0,0},1,1,false,false,
          {"SIGN-TEXT-abc",{0,0,0},14,false,false,"Center","Center",{"Arial","Normal","Normal"},
            0,{0,0,0},1,false,1},{}}}}}}}"#;

    let first = sandbox().expect("first sandbox");
    first.load(TREE_IO).exec().expect("tree io");
    load_addon(&first, "https://example.test", "token", SIGNS, true).expect("addon loads");
    let folder: bool = first.load(r#"return _find("HTTPMAP_SIGNS_V1") ~= nil"#).eval().expect("folder");
    assert!(folder, "startup signs were not persisted in a folder");
    let parts: usize = first.load("return _made_parts").eval().expect("parts");
    assert_eq!(parts, 1, "startup built more than one sign part");

    let second = restarted(&snapshot(&first));
    load_addon(&second, "https://example.test", "token", SIGNS, true).expect("addon loads");
    let parts: usize = second.load("return _made_parts").eval().expect("parts");
    assert_eq!(parts, 1, "restart duplicated the startup sign");
    let text: bool = second
        .load(
            r#"
            local folder = _find("HTTPMAP_SIGNS_V1")
            local ref = folder and folder:FindFirstChild("Sign_1")
            local part = ref and ref.Value
            local gui = part and part:FindFirstChild("SurfaceGui")
            local label = gui and gui:FindFirstChild("Label")
            return label ~= nil and label.Text == "SIGN-TEXT-abc"
            "#,
        )
        .eval()
        .expect("sign text");
    assert!(text, "restart lost the sign's baked text");

    second.load(r#"_command("map", "Host", "clear") _drain()"#).exec().expect("clear");
    let gone: bool = second.load(r#"return _find("HTTPMAP_SIGNS_V1") == nil"#).eval().expect("cleared");
    assert!(gone, "clear left the persisted sign folder behind");
}

#[test]
fn a_lost_done_ref_fails_closed_and_only_explicit_clear_rebuilds() {
    // A completed ref with no live target is broken geometry, not a skipped
    // row. Code 27 must fail closed without destroying the root: row objects
    // live at root.Parent and an automatic rebuild could leave ghosts or
    // delete foreign children. Only an explicit `!mapclear` removes it.
    let seeded = r#"
        root = Instance.new("Folder"); root.Name = "HTTPMAP_abc123"; f(root)
        for _, name in ipairs({"HTTPMAP_PROGRESS_V1", "HTTPMAP_ORIGIN_V1", "HTTPMAP_CHECKPOINT"}) do
          local p = Instance.new("Part"); p.Name = name; p.Parent = root
        end
        root:FindFirstChild("HTTPMAP_PROGRESS_V1").CFrame = CFrame.new(3, 0, 0)
        root:FindFirstChild("HTTPMAP_ORIGIN_V1").CFrame = CFrame.new(0, 68, 0)
        local refs = {}
        for i = 1, 3 do
          local p = Instance.new("Part"); p.Parent = root
          local ref = Instance.new("ObjectValue"); f(ref)
          local n = Instance.new("NumberValue"); n.Value = i * 4 + 1; n.Parent = ref
          ref.Value = p; ref.Parent = root
          refs[i] = ref
        end
        refs[2].Value:Destroy()
    "#;

    let seed = sandbox().expect("seed sandbox");
    seed.load(TREE_IO).exec().expect("tree io");
    seed.load(seeded).exec().expect("seeded map");
    let second = restarted(&snapshot(&seed));

    second.load(ROW_HELPER).exec().expect("rows");
    second.load(
        r#"
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=3, origin={0,0,0} }
        MOCK_BATCHES = { [0] = {
          schema=1, id="abc123", start=0, next=3, done=true, items=_rows(1,3), groups={}
        } }
        "#,
    )
    .exec()
    .expect("fixture");
    load_addon(&second, "https://example.test", "token", "{}", false).expect("addon loads");
    fire(&second, "!mapload");

    let (ok, report): (bool, String) = second
        .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug");
    assert!(!ok && report.contains("code ch"), "lost target was not rejected: {report}");
    let intact: bool = second.load(r#"return _find("HTTPMAP_abc123") ~= nil"#).eval().expect("root");
    assert!(intact, "code 27 destroyed the import instead of failing closed");
    let refs: usize = second
        .load(
            r#"local n = 0 local root = _find("HTTPMAP_abc123")
               for _, e in ipairs(root:GetChildren()) do
                 if e.ClassName == "ObjectValue" then n = n + 1 end
               end return n"#,
        )
        .eval()
        .expect("refs");
    assert_eq!(refs, 3, "code 27 mutated the map's refs");

    // A retry refuses again rather than silently rebuilding over the gap.
    fire(&second, "!mapload");
    let (ok, report): (bool, String) = second
        .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug");
    assert!(!ok && report.contains("code ch"), "code 27 auto-rebuilt the import: {report}");

    second.load(r#"_command("map", "Host", "clear") _drain()"#).exec().expect("clear");
    let cleared: bool = second.load(r#"return _find("HTTPMAP_abc123") == nil"#).eval().expect("cleared");
    assert!(cleared, "explicit clear did not remove the stale import");

    fire(&second, "!mapload");
    let (ok, report): (bool, String) = second
        .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug");
    assert!(!ok && report.contains("parts d of d"), "rebuild after clear stalled: {report}");
    let (tombstones, done): (usize, usize) = second
        .load(
            r#"
            local tombstones, done = 0, 0
            for _, entry in ipairs(_find("HTTPMAP_abc123"):GetChildren()) do
              if entry.ClassName == "ObjectValue" then
                local value
                for _, child in ipairs(entry:GetChildren()) do
                  if child.ClassName == "NumberValue" then value = child.Value end
                end
                if value and value < 0 then tombstones = tombstones + 1
                elseif value and value % 4 == 1 and entry.Value then done = done + 1 end
              end
            end
            return tombstones, done
            "#,
        )
        .eval()
        .expect("rebuilt refs");
    assert_eq!((tombstones, done), (0, 3), "rebuild did not restore real geometry");
}

#[test]
fn tombstone_survives_restart_and_reports_a_skip() {
    let fixture = r#"
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=3, origin={0,0,0} }
        MOCK_BATCHES = { [0] = {
          schema=1, id="abc123", start=0, next=3, done=true,
          items={_rows(1,1)[1], (function()
            local bad = _rows(2,2)[1]; bad[5] = { 0.98765, 0, 0 }; return bad
          end)(), _rows(3,3)[1]}, groups={}
        } }
        local realColor = Color3.new
        Color3.new = function(r, g, b)
          if type(r) == "number" and r == 0.98765 then error("no secrets stored", 0) end
          return realColor(r, g, b)
        end
    "#;

    let first = sandbox().expect("first sandbox");
    first.load(TREE_IO).exec().expect("tree io");
    first.load(ROW_HELPER).exec().expect("rows");
    first.load(fixture).exec().expect("fixture");
    load_addon(&first, "https://example.test", "token", "{}", false).expect("addon loads");
    fire(&first, "!mapload");

    let second = restarted(&snapshot(&first));
    second.load(ROW_HELPER).exec().expect("rows");
    second.load(
        r#"
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=3, origin={0,0,0} }
        MOCK_BATCHES = { [0] = {
          schema=1, id="abc123", start=0, next=3, done=true, items=_rows(1,3), groups={}
        } }
        "#,
    )
    .exec()
    .expect("fixture without failure injection");
    load_addon(&second, "https://example.test", "token", "{}", false).expect("addon loads");
    fire(&second, "!mapload");

    let (ok, report): (bool, String) = second
        .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug");
    assert!(!ok, "debug report missing after tombstone restart: {report}");
    assert!(report.contains("parts d of d"), "cursor moved on restart: {report}");
    assert!(report.contains("parts failed b cause b"), "skip count was lost on restart: {report}");
}

#[test]
fn fresh_sandbox_name_gate_sign_enabled_versus_no_text() {
    const SIGNS: &str = r#"{[1]={"SignBoard","Part",{0,0,0,1,0,0,0,1,0,0,0,1},{6,1,1},{1,1,1},
      "Plastic",0,0,true,true,"Block",false,{},
      {"Smooth","Smooth","Smooth","Smooth","Smooth","Smooth"},{},0,
      {{"SurfaceGui","Front","FixedSize",{800,600},50,1,1,false,0,true,
        {{"TextLabel","Label",{0,1,0,1},{0,0,0,0},{0,0},0,{1,1,1},0,{0,0,0},1,1,false,false,
          {"GATED-TEXT",{0,0,0},14,false,false,"Center","Center",{"Arial","Normal","Normal"},
            0,{0,0,0},1,false,1},{}}}}}}}"#;

    let enabled = sandbox().expect("sign-enabled sandbox");
    enabled.load(TREE_IO).exec().expect("tree io");
    load_addon(&enabled, "https://example.test", "token", SIGNS, true).expect("addon loads");
    let names: Vec<String> = enabled.load("return _name_writes").eval().expect("names");
    for name in ["SignBoard", "SurfaceGui", "Label", "Sign_1"] {
        assert!(names.iter().any(|n| n == name), "sign-enabled addon skipped `{name}`: {names:?}");
    }
    let restarted_enabled = restarted(&snapshot(&enabled));
    load_addon(&restarted_enabled, "https://example.test", "token", SIGNS, true).expect("reload");
    let new_names: Vec<String> = restarted_enabled.load("return _name_writes").eval().expect("names");
    assert!(new_names.is_empty(), "restart rewrote sign names: {new_names:?}");

    let plain = sandbox().expect("no-text sandbox");
    plain.load(TREE_IO).exec().expect("tree io");
    load_addon(&plain, "https://example.test", "token", "{}", false).expect("addon loads");
    let names: Vec<String> = plain.load("return _name_writes").eval().expect("names");
    assert!(names.is_empty(), "no-text startup wrote names: {names:?}");
    let folder: bool = plain.load(r#"return _find("HTTPMAP_SIGNS_V1") ~= nil"#).eval().expect("folder");
    assert!(!folder, "no-text addon created a sign folder");
}

/// A ref in the exact three-child layout the deployed V1 loader wrote: a
/// plain NumberValue holding the row index plus two BoolValue kind flags.
/// `true, false` is a completed part; `false, false` is a pending/half-built
/// row. This is deliberately *not* the packed index * 4 + state encoding.
const V1_REF_FN: &str = r#"
function _v1_ref(parent, index, first, second, target)
  local ref = Instance.new("ObjectValue"); f(ref)
  local n = Instance.new("NumberValue"); n.Value = index; n.Parent = ref
  local a = Instance.new("BoolValue"); a.Value = first; a.Parent = ref
  local b = Instance.new("BoolValue"); b.Value = second; b.Parent = ref
  ref.Value = target
  ref.Parent = parent
  return ref
end
"#;

const SIGN_ROW_FN: &str = r#"
function _sign_row()
  return {"SignBoard","Part",{0,0,0,1,0,0,0,1,0,0,0,1},{6,1,1},{1,1,1},
    "Plastic",0,0,true,true,"Block",false,{},
    {"Smooth","Smooth","Smooth","Smooth","Smooth","Smooth"},{},0,
    {{"SurfaceGui","Front","FixedSize",{800,600},50,1,1,false,0,true,
      {{"TextLabel","Label",{0,1,0,1},{0,0,0,0},{0,0},0,{1,1,1},0,{0,0,0},1,1,false,false,
        {"SIGN-TEXT-abc",{0,0,0},14,false,false,"Center","Center",{"Arial","Normal","Normal"},
          0,{0,0,0},1,false,1},{}}}}}}
end
"#;

const SIGNS_WITH_ROW: &str = r#"{[1]={"SignBoard","Part",{0,0,0,1,0,0,0,1,0,0,0,1},{6,1,1},{1,1,1},
  "Plastic",0,0,true,true,"Block",false,{},
  {"Smooth","Smooth","Smooth","Smooth","Smooth","Smooth"},{},0,
  {{"SurfaceGui","Front","FixedSize",{800,600},50,1,1,false,0,true,
    {{"TextLabel","Label",{0,1,0,1},{0,0,0,0},{0,0},0,{1,1,1},0,{0,0,0},1,1,false,false,
      {"SIGN-TEXT-abc",{0,0,0},14,false,false,"Center","Center",{"Arial","Normal","Normal"},
        0,{0,0,0},1,false,1},{}}}}}}}"#;

#[test]
fn code27_is_non_destructive_and_explicit_clear_rebuilds_safely() {
    let first = sandbox().expect("first sandbox");
    first.load(TREE_IO).exec().expect("tree io");
    first.load(ROW_HELPER).exec().expect("rows");
    first.load(SIGN_ROW_FN).exec().expect("sign row");
    first.load(
        r#"
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=3, origin={0,0,0} }
        MOCK_BATCHES = { [0] = {
          schema=1, id="abc123", start=0, next=3, done=true,
          items={_sign_row(), (function()
            local bad = _rows(2,2)[1]; bad[5] = { 0.98765, 0, 0 }; return bad
          end)(), _rows(3,3)[1]}, groups={ {1,"G","Folder",0} }
        } }
        local realColor = Color3.new
        Color3.new = function(r, g, b)
          if type(r) == "number" and r == 0.98765 then error("no secrets stored", 0) end
          return realColor(r, g, b)
        end
        -- An unrelated part must never be touched by recovery.
        local unrelated = Instance.new("Part"); unrelated.Name = "UNRELATED"; f(unrelated)
        "#,
    )
    .exec()
    .expect("fixture");
    load_addon(&first, "https://example.test", "token", SIGNS_WITH_ROW, true).expect("addon loads");
    fire(&first, "!mapload");

    // Row 1 is a baked sign, so the first packed ref (and the guard) is row 2.
    assert_eq!(committed_cursors(&first), (1..=3).collect::<Vec<_>>());
    let second = restarted(&snapshot(&first));
    second.load(ROW_HELPER).exec().expect("rows");
    second.load(SIGN_ROW_FN).exec().expect("sign row");
    second.load(
        r#"
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=3, origin={0,0,0} }
        MOCK_BATCHES = { [0] = {
          schema=1, id="abc123", start=0, next=3, done=true,
          items={_sign_row(), (function()
            local bad = _rows(2,2)[1]; bad[5] = { 0.98765, 0, 0 }; bad[16] = 1; return bad
          end)(), (function()
            local r = _rows(3,3)[1]; r[16] = 1; return r
          end)()}, groups={ {1,"G","Folder",0} }
        } }
        local realColor = Color3.new
        Color3.new = function(r, g, b)
          if type(r) == "number" and r == 0.98765 then error("no secrets stored", 0) end
          return realColor(r, g, b)
        end
        -- Row 3 was committed, but its geometry is lost. Row 1 is a baked
        -- sign and row 2 is an intentional skip, both before the missing ref.
        local root = _find("HTTPMAP_abc123")
        for _, entry in ipairs(root:GetChildren()) do
          if entry.ClassName == "ObjectValue" then
            for _, child in ipairs(entry:GetChildren()) do
              if child.ClassName == "NumberValue" and child.Value == 3 * 4 + 1 then
                if entry.Value then entry.Value:Destroy() end
              end
            end
          end
        end
        "#,
    )
    .exec()
    .expect("fixture with lost target");
    load_addon(&second, "https://example.test", "token", SIGNS_WITH_ROW, true).expect("addon loads");
    fire(&second, "!mapload");

    let (ok, report): (bool, String) = second
        .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug");
    assert!(!ok && report.contains("code ch"), "lost geometry was not rejected: {report}");

    // Nothing was destroyed: baked signs, the unrelated part, the stale
    // import and its progress bar all survive a non-destructive code 27.
    let sign_text: bool = second
        .load(
            r#"
            local folder = _find("HTTPMAP_SIGNS_V1")
            local ref = folder and folder:FindFirstChild("Sign_1")
            local part = ref and ref.Value
            local gui = part and part:FindFirstChild("SurfaceGui")
            local label = gui and gui:FindFirstChild("Label")
            return label ~= nil and label.Text == "SIGN-TEXT-abc"
            "#,
        )
        .eval()
        .expect("sign text");
    assert!(sign_text, "recovery destroyed the baked signs");
    let unrelated: bool = second.load(r#"return _find("UNRELATED") ~= nil"#).eval().expect("unrelated");
    assert!(unrelated, "recovery destroyed an unrelated part");
    let old_root: bool = second.load(r#"return _find("HTTPMAP_abc123") ~= nil"#).eval().expect("old root");
    assert!(old_root, "code 27 destroyed the stale import");
    let old_bar: bool = second.load(r#"return _find("HTTPMAP_PROGRESS_TRACK_V1") ~= nil"#).eval().expect("bar");
    assert!(old_bar, "code 27 removed the progress bar");

    // Retrying without an explicit clear keeps refusing; it never rebuilds
    // over a gap in committed geometry.
    fire(&second, "!mapload");
    let (ok, report): (bool, String) = second
        .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug");
    assert!(!ok && report.contains("code ch"), "code 27 auto-rebuilt: {report}");

    second.load(r#"_command("map", "Host", "clear") _drain()"#).exec().expect("clear");
    fire(&second, "!mapload");
    let (ok, report): (bool, String) = second
        .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug");
    assert!(!ok, "debug report missing after rebuild: {report}");
    assert!(report.contains("parts d of d"), "rebuild stalled: {report}");
    assert!(report.contains("parts failed b cause b"), "failure count was not reset before rebuild: {report}");
    let groups: usize = second
        .load(
            r#"
            local n = 0
            for _, e in ipairs(_find("HTTPMAP_abc123"):GetChildren()) do
              if e.ClassName == "ObjectValue" then
                for _, c in ipairs(e:GetChildren()) do
                  if c.ClassName == "NumberValue" and c.Value and c.Value >= 0 and c.Value % 4 == 2 then n = n + 1 end
                end
              end
            end
            return n
            "#,
        )
        .eval()
        .expect("groups");
    assert_eq!(groups, 1, "stale groupInfo duplicated groups: {groups}");
    // An explicit clear removes the stale sign folder; baked text cannot be
    // recreated in this session, so the rebuilt map has no sign row.
    let folder: bool = second.load(r#"return _find("HTTPMAP_SIGNS_V1") ~= nil"#).eval().expect("folder");
    assert!(!folder, "clear left stale signs behind");
}

#[test]
fn destroy_removes_every_child_of_a_folder() {
    // Destroy mutates _children as it recurses. Iterating that same table
    // skips children, so snapshots after a clear can contain ghosts.
    let lua = sandbox().expect("sandbox");
    let live: usize = lua
        .load(
            r#"
        local all = {}
        local function mk(class)
          local o = Instance.new(class); all[#all+1] = o; return o
        end
        local parent = mk("Folder")
        for i = 1, 6 do
          local child = mk("Part"); child.Parent = parent
          for j = 1, 3 do
            local leaf = mk("Part"); leaf.Parent = child
          end
        end
        parent:Destroy()
        local live = 0
        for _, o in ipairs(all) do if o.Parent then live = live + 1 end end
        return live
        "#,
        )
        .eval()
        .expect("live objects");
    assert_eq!(live, 0, "Destroy skipped children while mutating _children");
}

#[test]
fn an_old_v1_loader_refuses_a_guarded_import_without_touching_geometry() {
    let lua = sandbox().expect("sandbox");
    lua.load(V1_SCAN).exec().expect("v1 fixture");
    lua.load(ROW_HELPER).exec().expect("rows");
    lua.load(
        r#"
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=1, origin={0,0,0} }
        MOCK_BATCHES = { [0] = {
          schema=1, id="abc123", start=0, next=1, done=true, items=_rows(1,1), groups={}
        } }
        "#,
    )
    .exec()
    .expect("fixture");
    load_addon(&lua, "https://example.test", "token", "{}", true).expect("addon loads");
    fire(&lua, "!mapload");

    let x: f64 = lua
        .load(r#"local p = _find("HTTPMAP_PROGRESS_V1").CFrame.Position return p.X or p.x"#)
        .eval()
        .expect("marker X");
    assert!(x < 0.0, "packed refs were written without the downgrade guard");
    let verdict: String = lua.load(r#"return _v1_scan("HTTPMAP_abc123", 1)"#).eval().expect("v1 scan");
    assert_eq!(verdict, "refused", "old loader was allowed to scan a guarded map");
    let part: bool = lua.load(r#"return _find("Row 1") ~= nil"#).eval().expect("geometry");
    assert!(part, "old loader scan destroyed geometry");
}

#[test]
fn an_unreadable_flag_never_becomes_a_pending_ref() {
    // nil is ambiguous; false is a valid flag. A BoolValue with a nil value
    // used to leave an array hole and make the packed decoder call the ref
    // "pending", whose target prepareRefs destroyed before validation.
    let seeded = r#"
        root = Instance.new("Folder"); root.Name = "HTTPMAP_abc123"; f(root)
        for _, name in ipairs({"HTTPMAP_PROGRESS_V1", "HTTPMAP_ORIGIN_V1", "HTTPMAP_CHECKPOINT"}) do
          local p = Instance.new("Part"); p.Name = name; p.Parent = root
        end
        root:FindFirstChild("HTTPMAP_PROGRESS_V1").CFrame = CFrame.new(1, 0, 0)
        root:FindFirstChild("HTTPMAP_ORIGIN_V1").CFrame = CFrame.new(0, 68, 0)
        local p = Instance.new("Part"); p.Name = "Row 1"; p.Parent = root
        local ref = Instance.new("ObjectValue"); f(ref)
        local n = Instance.new("NumberValue"); n.Value = 0; n.Parent = ref
        for _ = 1, 2 do
          local b = Instance.new("BoolValue"); b.Value = nil; b.Parent = ref
        end
        ref.Value, ref.Parent = p, root
    "#;
    let seed = sandbox().expect("seed sandbox");
    seed.load(TREE_IO).exec().expect("tree io");
    seed.load(seeded).exec().expect("seeded map");
    let second = restarted(&snapshot(&seed));
    second.load(
        r#"MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=1, origin={0,0,0} }"#,
    )
    .exec()
    .expect("fixture");
    load_addon(&second, "https://example.test", "token", "{}", true).expect("addon loads");
    fire(&second, "!mapload");

    let (ok, report): (bool, String) = second
        .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug");
    assert!(!ok && report.contains("code ch"), "ambiguous ref was accepted: {report}");
    let part: bool = second.load(r#"return _find("Row 1") ~= nil"#).eval().expect("geometry");
    assert!(part, "ambiguous ref was cleaned up destructively");
}

#[test]
fn a_failed_guard_write_is_fail_closed() {
    // A marker that cannot be switched to the guarded encoding must abort
    // before any packed ref is created, without changing the map.
    let seeded = r#"
        root = Instance.new("Folder"); root.Name = "HTTPMAP_abc123"; f(root)
        for _, name in ipairs({"HTTPMAP_PROGRESS_V1", "HTTPMAP_ORIGIN_V1", "HTTPMAP_CHECKPOINT"}) do
          local p = Instance.new("Part"); p.Name = name; p.Parent = root
        end
        root:FindFirstChild("HTTPMAP_PROGRESS_V1").CFrame = CFrame.new(0, 0, 0)
        root:FindFirstChild("HTTPMAP_ORIGIN_V1").CFrame = CFrame.new(0, 68, 0)
    "#;
    let seed = sandbox().expect("seed sandbox");
    seed.load(TREE_IO).exec().expect("tree io");
    seed.load(seeded).exec().expect("seeded map");
    let second = restarted(&snapshot(&seed));
    second.load(ROW_HELPER).exec().expect("rows");
    second.load(
        r#"
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=1, origin={0,0,0} }
        MOCK_BATCHES = { [0] = {
          schema=1, id="abc123", start=0, next=1, done=true, items=_rows(1,1), groups={}
        } }
        local marker = _find("HTTPMAP_PROGRESS_V1")
        local mt = getmetatable(marker)
        setmetatable(marker, {
          __index = mt.__index,
          __newindex = function(self, key, value)
            if key == "CFrame" then error("guard blocked", 0) end
            mt.__newindex(self, key, value)
          end,
        })
        "#,
    )
    .exec()
    .expect("fixture");
    load_addon(&second, "https://example.test", "token", "{}", false).expect("addon loads");
    fire(&second, "!mapload");

    let (ok, report): (bool, String) = second
        .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug");
    assert!(!ok && report.contains("code be"), "guard failure was not fatal: {report}");
    assert!(!report.contains("guard blocked"), "raw error text leaked: {report}");
    assert!(committed_cursors(&second).is_empty(), "cursor was committed without a guard");
    let refs: usize = second
        .load(r#"local n = 0 for _, e in ipairs(_find("HTTPMAP_abc123"):GetChildren()) do if e.ClassName == "ObjectValue" then n = n + 1 end end return n"#)
        .eval()
        .expect("refs");
    assert_eq!(refs, 0, "a packed ref was created without a guard");
}

#[test]
fn clear_resets_point_code_and_format_for_the_next_load() {
    let lua = sandbox().expect("sandbox");
    lua.load(ROW_HELPER).exec().expect("rows");
    lua.load(
        r#"
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=1, origin={0,0,0} }
        MOCK_BATCHES = { [0] = {
          schema=1, id="abc123", start=0, next=1, done=true,
          items={ (function()
            local r = _rows(1,1)[1]; r[5] = {0.98765,0,0}; return r
          end)() }, groups={}
        } }
        local realColor = Color3.new
        Color3.new = function(r, g, b)
          if r == 0.98765 then error("no secrets", 0) end
          return realColor(r, g, b)
        end
        "#,
    )
    .exec()
    .expect("fixture");
    load_addon(&lua, "https://example.test", "token", "{}", false).expect("addon loads");
    fire(&lua, "!mapload");
    let (_, before): (bool, String) = lua
        .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug");
    assert!(before.contains("code ci"), "failure code not published: {before}");

    lua.load(r#"_command("map", "Host", "clear") _drain()"#).exec().expect("clear");
    let (_, after): (bool, String) = lua
        .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug");
    assert!(after.contains("code a"), "clear left a stale failure code: {after}");
    assert!(!after.contains("no secrets"), "raw error text leaked: {after}");
}

struct RobloxVector3 {
    x: f64,
    y: f64,
}

impl UserData for RobloxVector3 {
    fn add_fields<F: mlua::UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("X", |_, v| Ok(v.x));
        fields.add_field_method_get("Y", |_, v| Ok(v.y));
        fields.add_field_method_get("Z", |_, _| Ok(0.0));
        fields.add_field_method_get("x", |_, v| Ok(v.x));
        fields.add_field_method_get("y", |_, v| Ok(v.y));
        fields.add_field_method_get("z", |_, _| Ok(0.0));
    }
}

/// Make the progress marker's CFrame.Position a Vector3 userdata, as in Roblox,
/// for the next addon load. The mock otherwise uses plain tables.
fn userdata_marker_position(lua: &Lua, x: f64, y: f64) {
    let pos = lua.create_userdata(RobloxVector3 { x, y }).expect("userdata");
    lua.globals().set("UD_POS", pos).expect("UD_POS");
    lua.load(
        r#"
        local mt = getmetatable(Instance.new("Part"))
        local old = mt.__newindex
        mt.__newindex = function(self, key, value)
          if key == "CFrame" and value and rawget(self, "_name") == "HTTPMAP_PROGRESS_V1" then
            value = setmetatable({ _p = UD_POS, _m = rawget(value, "_m") }, getmetatable(value))
          end
          return old(self, key, value)
        end
        "#,
    )
    .exec()
    .expect("cframe wrapper");
}

#[test]
fn a_fresh_load_builds_with_a_vector3_userdata_marker_position() {
    let lua = sandbox().expect("sandbox");
    lua.load(ROW_HELPER).exec().expect("rows");
    lua.load(
        r#"
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=1, origin={0,0,0} }
        MOCK_BATCHES = { [0] = {
          schema=1, id="abc123", start=0, next=1, done=true, items=_rows(1,1), groups={}
        } }
        "#,
    )
    .exec()
    .expect("fixture");
    userdata_marker_position(&lua, 0.0, 0.0);
    load_addon(&lua, "https://example.test", "token", "{}", true).expect("addon loads");
    fire(&lua, "!mapload");

    let part: bool = lua.load(r#"return _find("Row 1") ~= nil"#).eval().expect("part");
    assert!(part, "a userdata position blocked the packed-ref guard on fresh load");
    let errors: usize = lua.load("return #_errors").eval().expect("errors");
    assert_eq!(errors, 0, "guard failed with a userdata position");
}

#[test]
fn a_resume_reads_a_vector3_userdata_marker_position() {
    // V2 marker: X < 0 sentinel, Y = committed cursor 1. With a userdata
    // position, markerPosition must still read both so resume proceeds.
    let lua = sandbox().expect("sandbox");
    lua.load(ROW_HELPER).exec().expect("rows");
    let pos = lua.create_userdata(RobloxVector3 { x: -1.0, y: 1.0 }).expect("userdata");
    lua.globals().set("UD_POS", pos).expect("UD_POS");
    lua.load(
        r#"
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=2, origin={0,0,0} }
        MOCK_BATCHES = { [1] = {
          schema=1, id="abc123", start=1, next=2, done=true, items=_rows(2,2), groups={}
        } }
        local root = Instance.new("Folder"); root.Name = "HTTPMAP_abc123"; f(root)
        local prog = Instance.new("Part"); prog.Name = "HTTPMAP_PROGRESS_V1"; prog.Parent = root
        local origin = Instance.new("Part"); origin.Name = "HTTPMAP_ORIGIN_V1"; origin.Parent = root
        root:FindFirstChild("HTTPMAP_ORIGIN_V1").CFrame = CFrame.new(0, 68, 0)
        rawset(prog, "_cframe", setmetatable({
          _p = UD_POS, _m = {1,0,0,0,1,0,0,0,1}
        }, getmetatable(CFrame.new())))
        local p1 = Instance.new("Part"); p1.Name = "Row 1"; p1.Parent = workspace
        local ref = Instance.new("ObjectValue"); f(ref)
        local num = Instance.new("NumberValue"); num.Value = 5; num.Parent = ref
        ref.Value, ref.Parent = p1, root
        "#,
    )
    .exec()
    .expect("persisted import");
    load_addon(&lua, "https://example.test", "token", "{}", true).expect("addon loads");
    fire(&lua, "!mapload");

    let part: bool = lua.load(r#"return _find("Row 2") ~= nil"#).eval().expect("part");
    assert!(part, "resume failed with a Roblox-style userdata marker position");
    assert_eq!(committed_cursors(&lua), vec![2], "resumed cursor was not committed");
}

#[test]
fn a_native_vector_marker_position_keeps_the_guard_sentinel() {
    // Every CFrame written on the progress marker is transcoded to a native
    // Luau vector position, so the real sentinel is observable here (unlike
    // the fixed-position userdata interception in the other userdata tests).
    let lua = sandbox().expect("sandbox");
    lua.load(ROW_HELPER).exec().expect("rows");
    lua.load(
        r#"
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=2, origin={0,0,0} }
        MOCK_BATCHES = { [0] = {
          schema=1, id="abc123", start=0, next=2, done=true, items=_rows(1,2), groups={}
        } }
        local mt = getmetatable(Instance.new("Part"))
        local old = mt.__newindex
        mt.__newindex = function(self, key, value)
          if key == "CFrame" and value then
            local p = value.Position
            local x = p.X; if type(x) ~= "number" then x = p.x end
            local y = p.Y; if type(y) ~= "number" then y = p.y end
            value = setmetatable({ _p = vector.create(x, y, 0), _m = rawget(value, "_m") }, getmetatable(value))
          end
          return old(self, key, value)
        end
        "#,
    )
    .exec()
    .expect("native-vector fixture");
    load_addon(&lua, "https://example.test", "token", "{}", true).expect("addon loads");
    fire(&lua, "!mapload");

    assert_eq!(committed_cursors(&lua), vec![0, 1, 2], "guard sentinel was not written");
    let refs: usize = lua
        .load(r#"local n = 0 for _, e in ipairs(_find("HTTPMAP_abc123"):GetChildren()) do if e.ClassName == "ObjectValue" then n = n + 1 end end return n"#)
        .eval()
        .expect("refs");
    assert_eq!(refs, 2, "rows were not built with native-vector positions");
}

#[test]
fn a_throwing_cframe_or_position_accessor_fails_closed() {
    for throw_key in ["CFrame", "Position"] {
        let seeded = r#"
            root = Instance.new("Folder"); root.Name = "HTTPMAP_abc123"; f(root)
            for _, name in ipairs({"HTTPMAP_PROGRESS_V1", "HTTPMAP_ORIGIN_V1", "HTTPMAP_CHECKPOINT"}) do
              local p = Instance.new("Part"); p.Name = name; p.Parent = root
            end
            root:FindFirstChild("HTTPMAP_PROGRESS_V1").CFrame = CFrame.new(0, 0, 0)
            root:FindFirstChild("HTTPMAP_ORIGIN_V1").CFrame = CFrame.new(0, 68, 0)
        "#;
        let seed = sandbox().expect("seed sandbox");
        seed.load(TREE_IO).exec().expect("tree io");
        seed.load(seeded).exec().expect("seeded map");
        let second = restarted(&snapshot(&seed));
        second.load(ROW_HELPER).exec().expect("rows");
        second.load(format!(
            r#"
            MOCK_MANIFEST = {{ schema=1, id="abc123", name="Workspace", total=1, origin={{0,0,0}} }}
            MOCK_BATCHES = {{ [0] = {{
              schema=1, id="abc123", start=0, next=1, done=true, items=_rows(1,1), groups={{}}
            }} }}
            local marker = _find("HTTPMAP_PROGRESS_V1")
            local mt = getmetatable(marker)
            local throw_key = "{throw_key}"
            setmetatable(marker, {{
              __index = function(self, key)
                if throw_key == "CFrame" and key == "CFrame" then error("no read", 0) end
                if throw_key == "Position" and key == "CFrame" then
                  local cf = mt.__index(self, key)
                  return setmetatable({{}}, {{
                    __index = function(_, k)
                      if k == "Position" then error("no position", 0) end
                      return mt.__index(cf, k)
                    end
                  }})
                end
                return mt.__index(self, key)
              end,
              __newindex = mt.__newindex,
            }})
            "#,
            throw_key = throw_key
        ))
        .exec()
        .expect("throwing accessor fixture");
        load_addon(&second, "https://example.test", "token", "{}", false).expect("addon loads");
        fire(&second, "!mapload");

        let (ok, report): (bool, String) = second
            .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
            .eval()
            .expect("debug");
        assert!(!ok && report.contains("code be"), "{throw_key} did not fail closed: {report}");
        assert!(!report.contains("no read") && !report.contains("no position"), "error text leaked: {report}");
        let refs: usize = second
            .load(r#"local n = 0 for _, e in ipairs(_find("HTTPMAP_abc123"):GetChildren()) do if e.ClassName == "ObjectValue" then n = n + 1 end end return n"#)
            .eval()
            .expect("refs");
        assert_eq!(refs, 0, "{throw_key}: packed ref was created without a readable marker");
    }
}

/// Decode with serde_json so the test decoder is strict and standards-complete.
/// Fixture convention: JSON null maps to Lua nil (table keys / array entries
/// are omitted). This is a fixture choice, not a claim about Roblox's
/// HttpService:JSONDecode semantics; no fixture below relies on null.
fn real_json_decode(lua: &Lua, value: Value) -> mlua::Result<Value> {
    let text = match value {
        Value::String(s) => s.to_str()?.to_owned(),
        other => return Ok(other),
    };
    let parsed: JValue = serde_json::from_str(&text)
        .map_err(|e| Error::RuntimeError(format!("invalid JSON: {e}")))?;
    json_to_lua(lua, parsed)
}

fn json_to_lua(lua: &Lua, json: JValue) -> mlua::Result<Value> {
    Ok(match json {
        JValue::Null => Value::Nil,
        JValue::Bool(b) => Value::Boolean(b),
        JValue::Number(n) => Value::Number(n.as_f64().unwrap_or(0.0)),
        JValue::String(s) => Value::String(lua.create_string(s)?),
        JValue::Array(items) => {
            let table = lua.create_table()?;
            for (i, item) in items.into_iter().enumerate() {
                table.set(i + 1, json_to_lua(lua, item)?)?;
            }
            Value::Table(table)
        }
        JValue::Object(fields) => {
            let table = lua.create_table()?;
            for (key, value) in fields {
                table.set(key, json_to_lua(lua, value)?)?;
            }
            Value::Table(table)
        }
    })
}

fn json_body_setup(manifest: &str, batch: &str) -> Lua {
    let lua = sandbox().expect("sandbox");
    lua.globals()
        .set("jsonDecode", lua.create_function(real_json_decode).expect("decoder"))
        .expect("decoder global");
    lua.globals().set("MOCK_MANIFEST", manifest).expect("manifest");
    let batches = lua.create_table().expect("batch table");
    batches.set(0, batch).expect("batch body");
    lua.globals().set("MOCK_BATCHES", batches).expect("batches");
    load_addon(&lua, "https://example.test", "token", "{}", true).expect("addon loads");
    lua
}

#[test]
fn a_json_string_body_decodes_and_builds() {
    let lua = json_body_setup(JSON_MANIFEST, &json_batch(JSON_ROW));
    lua.load(r#"local h={UserId=1,Name="Host"} _fire("chatted",{Value={h,"!mapload"}}) _drain()"#)
        .exec()
        .expect("load run");
    let part: bool = lua.load(r#"return _find("P") ~= nil"#).eval().expect("part");
    assert!(part, "a real JSON-string Body did not build the row");
}

#[test]
fn malformed_json_body_is_a_clean_fatal_problem() {
    let lua = json_body_setup(r#"{"schema":1,"#, &json_batch(JSON_ROW));
    lua.load(r#"local h={UserId=1,Name="Host"} _fire("chatted",{Value={h,"!mapload"}}) _drain()"#)
        .exec()
        .expect("malformed JSON must not throw out of the load");
    let part: bool = lua.load(r#"return _find("P") ~= nil"#).eval().expect("part");
    assert!(!part, "a malformed Body built geometry");
    let (ok, report): (bool, String) = lua
        .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug");
    assert!(!ok && report.contains("code ba"), "malformed JSON was not problem 10: {report}");
    assert!(!report.contains("expected JSON string"), "decoder text leaked: {report}");
}

#[test]
fn a_scalar_json_body_is_a_clean_fatal_problem() {
    let lua = json_body_setup("123", &json_batch(JSON_ROW));
    lua.load(r#"local h={UserId=1,Name="Host"} _fire("chatted",{Value={h,"!mapload"}}) _drain()"#)
        .exec()
        .expect("scalar Body must not throw out of the load");
    let part: bool = lua.load(r#"return _find("P") ~= nil"#).eval().expect("part");
    assert!(!part, "a scalar Body built geometry");
    let (ok, report): (bool, String) = lua
        .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug");
    assert!(!ok && report.contains("code ba"), "scalar Body was not problem 10: {report}");
}

#[test]
fn json_string_body_decodes_unicode_and_escapes() {
    // Literal UTF-8 and \uXXXX escapes must both reach Lua as the same text.
    let manifest = r#"{"schema":1,"id":"abc","name":"Wörld","total":1,"origin":[0,0,0]}"#;
    let row = r#"["Pé\u00e9中文","Part",[0,0,0,1,0,0,0,1,0,0,0,1],[4,1,4],[1,1,1],"Plastic",0,0,true,true,"Block",false,[],["Smooth","Smooth","Smooth","Smooth","Smooth","Smooth"],[],0,[]]"#;
    let lua = json_body_setup(manifest, &json_batch(row));
    lua.load(r#"local h={UserId=1,Name="Host"} _fire("chatted",{Value={h,"!mapload"}}) _drain()"#)
        .exec()
        .expect("load run");
    let part: bool = lua.load(r#"return _find("Péé中文") ~= nil"#).eval().expect("part");
    assert!(part, "Unicode / escaped names were not decoded faithfully");
}

#[test]
fn invalid_json_number_or_escape_is_a_clean_fatal_problem() {
    for manifest in [
        r#"{"schema":1,"id":"abc","name":"W","total":01,"origin":[0,0,0]}"#,
        r#"{"schema":1,"id":"abc\u00zz","name":"W","total":1,"origin":[0,0,0]}"#,
    ] {
        let lua = json_body_setup(manifest, &json_batch(JSON_ROW));
        lua.load(r#"local h={UserId=1,Name="Host"} _fire("chatted",{Value={h,"!mapload"}}) _drain()"#)
            .exec()
            .expect("invalid JSON must not throw out of the load");
        let part: bool = lua.load(r#"return _find("P") ~= nil"#).eval().expect("part");
        assert!(!part, "invalid JSON built geometry: {manifest}");
        let (_, report): (bool, String) = lua
            .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
            .eval()
            .expect("debug");
        assert!(report.contains("code ba"), "invalid JSON was not problem 10: {report}");
    }
}

#[test]
fn a_malformed_json_batch_is_a_clean_fatal_problem() {
    let lua = json_body_setup(JSON_MANIFEST, r#"{"schema":1,"id":"abc","#);
    lua.load(r#"local h={UserId=1,Name="Host"} _fire("chatted",{Value={h,"!mapload"}}) _drain()"#)
        .exec()
        .expect("malformed batch must not throw out of the load");
    let part: bool = lua.load(r#"return _find("P") ~= nil"#).eval().expect("part");
    assert!(!part, "a malformed batch built geometry");
    let (_, report): (bool, String) = lua
        .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug");
    assert!(report.contains("code ba"), "malformed batch was not problem 10: {report}");
}

#[test]
fn a_failed_clear_collect_keeps_baked_signs() {
    let lua = sandbox().expect("sandbox");
    lua.load(
        r#"
        local folder = Instance.new("Folder")
        folder.Name = "HTTPMAP_SIGNS_V1"
        f(folder)
        local ref = Instance.new("ObjectValue")
        local sign = Instance.new("Part"); sign.Parent = folder
        ref.Name, ref.Value, ref.Parent = "Sign_1", sign, folder
        local root = Instance.new("Folder")
        root.Name = "HTTPMAP_abc123"; f(root)
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=1, origin={0,0,0} }
        MOCK_BATCHES = {}
        -- Make collectImport fail before removeSigns can run.
        local mt = getmetatable(root)
        setmetatable(root, {
          __index = function(self, key)
            if key == "GetChildren" then error("collect failed", 0) end
            return mt.__index(self, key)
          end,
          __newindex = mt.__newindex,
        })
        "#,
    )
    .exec()
    .expect("stale signs and failing root");
    load_addon(&lua, "https://example.test", "token", SIGNS_WITH_ROW, true).expect("addon loads");
    fire(&lua, "!mapload"); // sets meta; the seeded root has no markers to resume
    lua.load(r#"_command("map", "Host", "clear") _drain()"#).exec().expect("clear attempt");

    let folder: bool = lua.load(r#"return _find("HTTPMAP_SIGNS_V1") ~= nil"#).eval().expect("folder");
    assert!(folder, "failed collect irreversibly removed baked signs");
}

#[test]
fn code27_with_lost_sign_fails_without_destroying_anything() {
    let first = sandbox().expect("first sandbox");
    first.load(TREE_IO).exec().expect("tree io");
    first.load(SIGN_ROW_FN).exec().expect("sign row");
    first.load(
        r#"
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=1, origin={0,0,0} }
        MOCK_BATCHES = { [0] = {
          schema=1, id="abc123", start=0, next=1, done=true, items={_sign_row()}, groups={}
        } }
        "#,
    )
    .exec()
    .expect("fixture");
    load_addon(&first, "https://example.test", "token", SIGNS_WITH_ROW, true).expect("addon loads");
    fire(&first, "!mapload");
    let root: bool = first.load(r#"return _find("HTTPMAP_abc123") ~= nil"#).eval().expect("root");
    assert!(root, "first load did not create the import");
    let seed = snapshot(&first);

    let second = restarted(&seed);
    second.load(SIGN_ROW_FN).exec().expect("sign row");
    second.load(
        r#"
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=1, origin={0,0,0} }
        MOCK_BATCHES = { [0] = {
          schema=1, id="abc123", start=0, next=1, done=true, items={_sign_row()}, groups={}
        } }
        local folder = _find("HTTPMAP_SIGNS_V1")
        local ref = folder:FindFirstChild("Sign_1")
        if ref and ref.Value then ref.Value:Destroy() end
        "#,
    )
    .exec()
    .expect("fixture with lost sign");
    load_addon(&second, "https://example.test", "token", SIGNS_WITH_ROW, true).expect("addon loads");
    fire(&second, "!mapload");

    let (ok, report): (bool, String) = second
        .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug");
    assert!(!ok && report.contains("code ch"), "lost sign was not rejected: {report}");
    let root: bool = second.load(r#"return _find("HTTPMAP_abc123") ~= nil"#).eval().expect("root");
    assert!(root, "non-destructive failure removed the import");
    let folder: bool = second.load(r#"return _find("HTTPMAP_SIGNS_V1") ~= nil"#).eval().expect("folder");
    assert!(folder, "non-destructive failure removed the sign folder");
}

#[test]
fn a_done_ref_lost_past_the_cursor_aborts_instead_of_being_skipped() {
    // Row 2's ref was written but its progress-marker write failed, so the
    // persisted cursor is 1 and resume validation never examines row 2. Its
    // target is gone: spawnRows must treat code 27 as fatal rather than
    // counting it as a skipped row and committing the cursor over it.
    let seeded = r#"
        root = Instance.new("Folder"); root.Name = "HTTPMAP_abc123"; f(root)
        for _, name in ipairs({"HTTPMAP_PROGRESS_V1", "HTTPMAP_ORIGIN_V1", "HTTPMAP_CHECKPOINT"}) do
          local p = Instance.new("Part"); p.Name = name; p.Parent = root
        end
        root:FindFirstChild("HTTPMAP_PROGRESS_V1").CFrame = CFrame.new(1, 0, 0)
        root:FindFirstChild("HTTPMAP_ORIGIN_V1").CFrame = CFrame.new(0, 68, 0)
        for i = 1, 2 do
          local p = Instance.new("Part"); p.Parent = root
          local ref = Instance.new("ObjectValue"); f(ref)
          local n = Instance.new("NumberValue"); n.Value = i * 4 + 1; n.Parent = ref
          ref.Value = p; ref.Parent = root
          if i == 2 then p:Destroy() end
        end
    "#;

    let seed = sandbox().expect("seed sandbox");
    seed.load(TREE_IO).exec().expect("tree io");
    seed.load(seeded).exec().expect("seeded map");
    let second = restarted(&snapshot(&seed));

    second.load(ROW_HELPER).exec().expect("rows");
    second.load(
        r#"
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=3, origin={0,0,0} }
        MOCK_BATCHES = { [1] = {
          schema=1, id="abc123", start=1, next=3, done=true, items=_rows(2,3), groups={}
        } }
        "#,
    )
    .exec()
    .expect("fixture");
    load_addon(&second, "https://example.test", "token", "{}", false).expect("addon loads");
    fire(&second, "!mapload");

    let (ok, report): (bool, String) = second
        .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug");
    assert!(!ok && report.contains("code ch"), "lost ref past the cursor was skipped: {report}");
    assert_eq!(
        committed_cursors(&second),
        vec![1],
        "cursor was not guarded or was committed over missing geometry"
    );
    // Restored refs are still there, but no new ref for row 3 was committed.
    let (pending, done, groups, total) = ref_info(&second);
    assert_eq!((pending, done, groups, total), (0, 2, 0, 2), "a fatal row advanced the refs");
}

#[test]
fn a_failed_tombstone_is_fatal_and_never_commits_the_row() {
    // The row cannot be built and the skip marker cannot be written either.
    // With no tombstone the row must be retried, so code 27 has to abort
    // before the cursor write instead of being consumed as a skip.
    let lua = sandbox().expect("sandbox");
    lua.load(ROW_HELPER).exec().expect("rows");
    lua.load(
        r#"
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=1, origin={0,0,0} }
        MOCK_BATCHES = { [0] = {
          schema=1, id="abc123", start=0, next=1, done=true, items={_rows(1,1)[1]}, groups={}
        } }
        local realNew = Instance.new
        ref_creates = 0
        Instance.new = function(class, parent)
          if class == "ObjectValue" then
            ref_creates = ref_creates + 1
            error("refs blocked", 0)
          end
          return realNew(class, parent)
        end
        "#,
    )
    .exec()
    .expect("fixture");
    load_addon(&lua, "https://example.test", "token", "{}", false).expect("addon loads");
    fire(&lua, "!mapload");

    let calls: usize = lua.load("return ref_creates").eval().expect("ref attempts");
    assert!(calls >= 2, "tombstone creation was never attempted: {calls}");
    let (ok, report): (bool, String) = lua
        .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug");
    assert!(!ok && report.contains("code ch"), "failed tombstone was counted as a skip: {report}");
    // The only marker write is the marker's own creation at X = 0; the row
    // cursor itself was never committed.
    assert_eq!(committed_cursors(&lua), vec![0], "row was committed without a usable ref");
}

#[test]
fn a_sign_ref_without_a_live_target_fails_instead_of_creating_late_text() {
    // Startup text cannot be recreated after the addon yields. A stale Sign_N
    // ref with no target must fail explicitly, never build a second,
    // invisible text-bearing sign mid-session.
    let lua = sandbox().expect("sandbox");
    lua.load(
        r#"
        local folder = Instance.new("Folder")
        folder.Name = "HTTPMAP_SIGNS_V1"
        f(folder)
        local ref = Instance.new("ObjectValue")
        ref.Name, ref.Parent = "Sign_1", folder
        "#,
    )
    .exec()
    .expect("stale sign folder");
    load_addon(&lua, "https://example.test", "token", SIGNS_WITH_ROW, true).expect("addon loads");

    let parts: usize = lua.load("return _made_parts").eval().expect("parts");
    assert_eq!(parts, 0, "addon built a replacement sign after startup");
    let texts: Vec<String> = lua.load("return _text_writes").eval().expect("text writes");
    assert!(texts.is_empty(), "addon wrote late sign text: {texts:?}");

    fire(&lua, "!mapload");
    let (ok, report): (bool, String) = lua
        .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug");
    assert!(!ok && report.contains("code ch"), "broken sign was not reported: {report}");
    let root: bool = lua.load(r#"return _find("HTTPMAP_abc123") ~= nil"#).eval().expect("root");
    assert!(!root, "a broken sign still started a map load");

    // Clearing removes the stale folder and lifts the failure so this session
    // can load another map (without trying to recreate baked text).
    lua.load(r#"_command("map", "Host", "clear") _drain()"#).exec().expect("clear");
    let gone: bool = lua.load(r#"return _find("HTTPMAP_SIGNS_V1") == nil"#).eval().expect("cleared");
    assert!(gone, "clear could not remove the stale sign folder");
}

#[test]
fn only_the_first_failed_row_publishes_a_checkpoint_code() {
    // failedRows is cleared after every row, so testing it for `== 1` inside
    // the row loop writes the failure code once per bad row. The checkpoint
    // must carry the first failure only; the count still covers both rows.
    let lua = sandbox().expect("sandbox");
    lua.load(
        r#"
        local function row(name, colour)
          return {
            name, "Part",
            {0,0,0,1,0,0,0,1,0,0,0,1},
            {2,1,2}, colour, "Plastic", 0, 0, true, true,
            "Block", false, {},
            {"Smooth","Smooth","Smooth","Smooth","Smooth","Smooth"},
            {}, 0, {}
          }
        end
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=3, origin={0,0,0} }
        MOCK_BATCHES = { [0] = {
          schema=1, id="abc123", start=0, next=3, done=true,
          items={row("Bad1","bad-1"), row("Bad2","bad-2"), row("Good",{1,1,1})}, groups={}
        } }
        local realColor = Color3.new
        Color3.new = function(r, g, b)
          if r == "bad-1" or r == "bad-2" then error("no secrets stored", 0) end
          return realColor(r, g, b)
        end
        "#,
    )
    .exec()
    .expect("fixture");
    load_addon(&lua, "https://example.test", "token", "{}", false).expect("addon loads");
    fire(&lua, "!mapload");

    let failure_marks: usize = lua
        .load(
            r#"
            local n = 0
            for _, m in ipairs(_progress_markers) do if m[3] == 15 then n = n + 1 end end
            return n
            "#,
        )
        .eval()
        .expect("failure checkpoints");
    assert_eq!(failure_marks, 1, "each bad row rewrote the failure checkpoint: {failure_marks}");
    let (ok, report): (bool, String) = lua
        .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug");
    assert!(!ok && report.contains("parts failed c cause b"), "one skip was lost: {report}");
    assert!(!report.contains("no secrets"), "raw error text leaked: {report}");
}

#[test]
fn a_legacy_named_skip_survives_a_restart_and_is_counted() {
    // Addons built with named refs wrote skipped rows as Skip_N with no
    // NumberValue child. A restart must keep the tombstone and its failure
    // count instead of rebuilding the row or dropping the skip.
    let seeded = r#"
        root = Instance.new("Folder"); root.Name = "HTTPMAP_abc123"; f(root)
        for _, name in ipairs({"HTTPMAP_PROGRESS_V1", "HTTPMAP_ORIGIN_V1", "HTTPMAP_CHECKPOINT"}) do
          local p = Instance.new("Part"); p.Name = name; p.Parent = root
        end
        root:FindFirstChild("HTTPMAP_PROGRESS_V1").CFrame = CFrame.new(3, 0, 0)
        root:FindFirstChild("HTTPMAP_ORIGIN_V1").CFrame = CFrame.new(0, 68, 0)
        local function named(name, target)
          local ref = Instance.new("ObjectValue")
          ref.Name, ref.Value, ref.Parent = name, target, root
        end
        for _, i in ipairs({1, 3}) do
          local p = Instance.new("Part"); p.Name = "Row " .. i; p.Parent = root
          named("Part_" .. i, p)
        end
        named("Skip_2", nil)
    "#;

    let seed = sandbox().expect("seed sandbox");
    seed.load(TREE_IO).exec().expect("tree io");
    seed.load(seeded).exec().expect("seeded map");
    let second = restarted(&snapshot(&seed));
    second.load(
        r#"MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=3, origin={0,0,0} }"#,
    )
    .exec()
    .expect("fixture");
    load_addon(&second, "https://example.test", "token", "{}", false).expect("addon loads");
    fire(&second, "!mapload");

    let (ok, report): (bool, String) = second
        .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug");
    assert!(!ok && report.contains("parts d of d"), "legacy skip stalled the resume: {report}");
    assert!(report.contains("parts failed b cause b"), "named skip count was lost: {report}");
    let tombstone: bool = second.load(r#"return _find("Skip_2") ~= nil"#).eval().expect("tombstone");
    assert!(tombstone, "legacy Skip_N ref was not preserved");
    let rebuilt: bool = second.load(r#"return _find("Row 2") ~= nil"#).eval().expect("rebuild");
    assert!(!rebuilt, "a legacy skip was rebuilt on resume");
}

#[test]
fn a_failed_progress_marker_write_is_fatal_code_24() {
    // The progress marker is the commit point for a row. If the write fails,
    // loadNext must abort with code 24 rather than advance the in-memory
    // cursor and report a completed load on the next check.
    let seeded = r#"
        root = Instance.new("Folder"); root.Name = "HTTPMAP_abc123"; f(root)
        for _, name in ipairs({"HTTPMAP_PROGRESS_V1", "HTTPMAP_ORIGIN_V1", "HTTPMAP_CHECKPOINT"}) do
          local p = Instance.new("Part"); p.Name = name; p.Parent = root
        end
        -- Already guarded (X < 0, cursor in Y), so no format write is needed
        -- and only the per-row commit can fail.
        root:FindFirstChild("HTTPMAP_PROGRESS_V1").CFrame = CFrame.new(-1, 0, 0)
        root:FindFirstChild("HTTPMAP_ORIGIN_V1").CFrame = CFrame.new(0, 68, 0)
    "#;
    let seed = sandbox().expect("seed sandbox");
    seed.load(TREE_IO).exec().expect("tree io");
    seed.load(seeded).exec().expect("seeded map");
    let second = restarted(&snapshot(&seed));
    second.load(ROW_HELPER).exec().expect("rows");
    second.load(
        r#"
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=1, origin={0,0,0} }
        MOCK_BATCHES = { [0] = {
          schema=1, id="abc123", start=0, next=1, done=true, items=_rows(1,1), groups={}
        } }
        -- Refuse only the loader's per-row commit, not the marker's own
        -- creation or the resume read of its CFrame.
        local marker = _find("HTTPMAP_PROGRESS_V1")
        local mt = getmetatable(marker)
        local previous = mt.__newindex
        setmetatable(marker, {
          __index = mt.__index,
          __newindex = function(self, key, value)
            if key == "CFrame" then error("marker blocked", 0) end
            previous(self, key, value)
          end,
        })
        "#,
    )
    .exec()
    .expect("fixture");
    load_addon(&second, "https://example.test", "token", "{}", false).expect("addon loads");
    fire(&second, "!mapload");

    let (ok, report): (bool, String) = second
        .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug");
    assert!(!ok && report.contains("code ce"), "marker write failure was not fatal 24: {report}");
    assert!(!report.contains("marker blocked"), "raw error text leaked: {report}");
    assert!(
        committed_cursors(&second).is_empty(),
        "cursor was committed after a failed marker write"
    );
    // The row was built before the failed commit: its ref stays done, so a
    // retry is idempotent, but the cursor was never advanced over it.
    let (pending, done, _, _) = ref_info(&second);
    assert_eq!((pending, done), (0, 1), "failed commit lost the built row's ref");
}

#[test]
fn on_to_on_sign_restart_loads_without_a_false_code27() {
    let first = sandbox().expect("first sandbox");
    first.load(TREE_IO).exec().expect("tree io");
    first.load(ROW_HELPER).exec().expect("rows");
    first.load(SIGN_ROW_FN).exec().expect("sign row");
    first.load(
        r#"
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=1, origin={0,0,0} }
        MOCK_BATCHES = { [0] = {
          schema=1, id="abc123", start=0, next=1, done=true, items={_sign_row()}, groups={}
        } }
        "#,
    )
    .exec()
    .expect("fixture");
    load_addon(&first, "https://example.test", "token", SIGNS_WITH_ROW, true).expect("addon loads");
    fire(&first, "!mapload");

    let second = restarted(&snapshot(&first));
    second.load(ROW_HELPER).exec().expect("rows");
    second.load(SIGN_ROW_FN).exec().expect("sign row");
    second.load(
        r#"
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=1, origin={0,0,0} }
        MOCK_BATCHES = { [0] = {
          schema=1, id="abc123", start=0, next=1, done=true, items={_sign_row()}, groups={}
        } }
        "#,
    )
    .exec()
    .expect("fixture");
    load_addon(&second, "https://example.test", "token", SIGNS_WITH_ROW, true).expect("reload");
    fire(&second, "!mapload");

    let (ok, report): (bool, String) = second
        .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug");
    assert!(!ok && report.contains("parts b of b"), "sign restart stalled: {report}");
    assert!(!report.contains("code ch"), "live sign ref was read as geometry: {report}");
    let text: bool = second
        .load(
            r#"
            local folder = _find("HTTPMAP_SIGNS_V1")
            local ref = folder and folder:FindFirstChild("Sign_1")
            local part = ref and ref.Value
            local gui = part and part:FindFirstChild("SurfaceGui")
            local label = gui and gui:FindFirstChild("Label")
            return label ~= nil and label.Text == "SIGN-TEXT-abc"
            "#,
        )
        .eval()
        .expect("sign text");
    assert!(text, "restart lost the baked sign");
}

#[test]
fn off_to_on_sign_toggle_refuses_without_duplicating_geometry() {
    let first = sandbox().expect("first sandbox");
    first.load(TREE_IO).exec().expect("tree io");
    first.load(ROW_HELPER).exec().expect("rows");
    first.load(
        r#"
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=1, origin={0,0,0} }
        MOCK_BATCHES = { [0] = {
          schema=1, id="abc123", start=0, next=1, done=true, items=_rows(1,1), groups={}
        } }
        "#,
    )
    .exec()
    .expect("fixture");
    load_addon(&first, "https://example.test", "token", "{}", false).expect("no-text addon");
    fire(&first, "!mapload");

    let second = restarted(&snapshot(&first));
    second.load(ROW_HELPER).exec().expect("rows");
    second.load(
        r#"
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=1, origin={0,0,0} }
        MOCK_BATCHES = { [0] = {
          schema=1, id="abc123", start=0, next=1, done=true, items=_rows(1,1), groups={}
        } }
        "#,
    )
    .exec()
    .expect("fixture");
    load_addon(&second, "https://example.test", "token", SIGNS_WITH_ROW, true).expect("sign addon");

    let folder: bool = second.load(r#"return _find("HTTPMAP_SIGNS_V1") ~= nil"#).eval().expect("folder");
    assert!(!folder, "toggle to signs created late text over existing geometry");
    fire(&second, "!mapload");
    let (ok, report): (bool, String) = second
        .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug");
    assert!(!ok && report.contains("code ch"), "no-text -> text toggle was not refused: {report}");
    let root: bool = second.load(r#"return _find("HTTPMAP_abc123") ~= nil"#).eval().expect("root");
    assert!(root, "the toggle destroyed the existing import");
}

#[test]
fn on_to_off_sign_toggle_refuses_without_claiming_text_is_gone() {
    let first = sandbox().expect("first sandbox");
    first.load(TREE_IO).exec().expect("tree io");
    first.load(ROW_HELPER).exec().expect("rows");
    first.load(SIGN_ROW_FN).exec().expect("sign row");
    first.load(
        r#"
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=1, origin={0,0,0} }
        MOCK_BATCHES = { [0] = {
          schema=1, id="abc123", start=0, next=1, done=true, items={_sign_row()}, groups={}
        } }
        "#,
    )
    .exec()
    .expect("fixture");
    load_addon(&first, "https://example.test", "token", SIGNS_WITH_ROW, true).expect("sign addon");
    fire(&first, "!mapload");

    let second = restarted(&snapshot(&first));
    second.load(ROW_HELPER).exec().expect("rows");
    second.load(SIGN_ROW_FN).exec().expect("sign row");
    second.load(
        r#"
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=1, origin={0,0,0} }
        MOCK_BATCHES = { [0] = {
          schema=1, id="abc123", start=0, next=1, done=true, items={_sign_row()}, groups={}
        } }
        "#,
    )
    .exec()
    .expect("fixture");
    load_addon(&second, "https://example.test", "token", "{}", false).expect("no-text addon");
    fire(&second, "!mapload");

    let (ok, report): (bool, String) = second
        .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug");
    assert!(!ok && report.contains("code ch"), "text -> no-text toggle loaded silently: {report}");
    let still: bool = second
        .load(
            r#"
            local folder = _find("HTTPMAP_SIGNS_V1")
            local ref = folder and folder:FindFirstChild("Sign_1")
            local part = ref and ref.Value
            local gui = part and part:FindFirstChild("SurfaceGui")
            local label = gui and gui:FindFirstChild("Label")
            return label ~= nil and label.Text == "SIGN-TEXT-abc"
            "#,
        )
        .eval()
        .expect("text still present");
    assert!(still, "the toggle destroyed baked text instead of refusing");
    second.load(r#"_command("map", "Host", "clear") _drain()"#).exec().expect("clear");
    let gone: bool = second.load(r#"return _find("HTTPMAP_SIGNS_V1") == nil"#).eval().expect("cleared");
    assert!(gone, "explicit clear did not remove the stale signs");
}

#[test]
fn v1_row_one_ref_fails_the_sign_toggle_closed_without_mutating_the_map() {
    // The deployed V1 loader wrote row 1 as NumberValue.Value = 1 with two
    // BoolValue flags. occupiedRows used to decode every NumberValue with
    // floor(v / 4), reading that as row 0: OFF->ON baked a second sign over
    // the committed geometry and the load reported success.
    let seeded = r#"
        root = Instance.new("Folder"); root.Name = "HTTPMAP_abc123"; f(root)
        for _, name in ipairs({"HTTPMAP_PROGRESS_V1", "HTTPMAP_ORIGIN_V1", "HTTPMAP_CHECKPOINT"}) do
          local p = Instance.new("Part"); p.Name = name; p.Parent = root
        end
        root:FindFirstChild("HTTPMAP_PROGRESS_V1").CFrame = CFrame.new(1, 0, 0)
        root:FindFirstChild("HTTPMAP_ORIGIN_V1").CFrame = CFrame.new(0, 68, 0)
        local row = Instance.new("Part"); row.Name = "Row 1"; row.Parent = root
        _v1_ref(root, 1, true, false, row)
    "#;

    let seed = sandbox().expect("seed sandbox");
    seed.load(TREE_IO).exec().expect("tree io");
    seed.load(V1_REF_FN).exec().expect("v1 ref helper");
    seed.load(seeded).exec().expect("seeded v1 map");
    let second = restarted(&snapshot(&seed));

    second.load(ROW_HELPER).exec().expect("rows");
    second.load(
        r#"
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=1, origin={0,0,0} }
        MOCK_BATCHES = { [0] = {
          schema=1, id="abc123", start=0, next=1, done=true, items=_rows(1,1), groups={}
        } }
        "#,
    )
    .exec()
    .expect("fixture");
    load_addon(&second, "https://example.test", "token", SIGNS_WITH_ROW, true).expect("sign addon");

    // The addon must refuse at startup: no late text and no sign folder.
    let folder: bool = second.load(r#"return _find("HTTPMAP_SIGNS_V1") ~= nil"#).eval().expect("folder");
    assert!(!folder, "V1 row-1 ref was read as row 0 and a duplicate sign was baked");
    let texts: Vec<String> = second.load("return _text_writes").eval().expect("text writes");
    assert!(texts.is_empty(), "toggle wrote late sign text: {texts:?}");

    fire(&second, "!mapload");
    let (ok, report): (bool, String) = second
        .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug");
    assert!(!ok && report.contains("code ch"), "V1 row-1 ref did not fail closed: {report}");
    assert!(committed_cursors(&second).is_empty(), "a load started despite the occupied V1 row");

    // Non-destructive: committed geometry, its V1 ref and the import survive.
    let row: bool = second.load(r#"return _find("Row 1") ~= nil"#).eval().expect("row");
    assert!(row, "fail-closed toggle destroyed the committed row");
    let root: bool = second.load(r#"return _find("HTTPMAP_abc123") ~= nil"#).eval().expect("root");
    assert!(root, "fail-closed toggle destroyed the import");
    let (number, flags): (String, usize) = second
        .load(
            r#"
            local number, flags = "none", 0
            local root = _find("HTTPMAP_abc123")
            for _, e in ipairs(root:GetChildren()) do
              if e.ClassName == "ObjectValue" then
                for _, c in ipairs(e:GetChildren()) do
                  if c.ClassName == "NumberValue" then number = tostring(c.Value) end
                  if c.ClassName == "BoolValue" then flags = flags + 1 end
                end
              end
            end
            return number, flags
            "#,
        )
        .eval()
        .expect("v1 ref intact");
    assert_eq!((number.as_str(), flags), ("1", 2), "fail-closed toggle mutated the V1 ref");
}

#[test]
fn v1_row_five_ref_does_not_false_positive_on_the_sign_row() {
    // floor(5 / 4) = 1 made a committed V1 row-5 ref look like row 1, so a
    // legitimate sign-enabled map was refused. refInfo reads the index
    // directly, leaving row 1 free for its baked sign.
    let seeded = r#"
        root = Instance.new("Folder"); root.Name = "HTTPMAP_abc123"; f(root)
        for _, name in ipairs({"HTTPMAP_PROGRESS_V1", "HTTPMAP_ORIGIN_V1", "HTTPMAP_CHECKPOINT"}) do
          local p = Instance.new("Part"); p.Name = name; p.Parent = root
        end
        root:FindFirstChild("HTTPMAP_PROGRESS_V1").CFrame = CFrame.new(0, 0, 0)
        root:FindFirstChild("HTTPMAP_ORIGIN_V1").CFrame = CFrame.new(0, 68, 0)
        local row = Instance.new("Part"); row.Name = "Row 5"; row.Parent = root
        _v1_ref(root, 5, true, false, row)
    "#;

    let seed = sandbox().expect("seed sandbox");
    seed.load(TREE_IO).exec().expect("tree io");
    seed.load(V1_REF_FN).exec().expect("v1 ref helper");
    seed.load(seeded).exec().expect("seeded v1 map");
    let second = restarted(&snapshot(&seed));

    second.load(ROW_HELPER).exec().expect("rows");
    second.load(SIGN_ROW_FN).exec().expect("sign row");
    second.load(
        r#"
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=5, origin={0,0,0} }
        MOCK_BATCHES = { [0] = {
          schema=1, id="abc123", start=0, next=5, done=true,
          items={_sign_row(), _rows(2,2)[1], _rows(3,3)[1], _rows(4,4)[1], _rows(5,5)[1]}, groups={}
        } }
        "#,
    )
    .exec()
    .expect("fixture");
    load_addon(&second, "https://example.test", "token", SIGNS_WITH_ROW, true).expect("sign addon");
    fire(&second, "!mapload");

    let text: bool = second
        .load(
            r#"
            local folder = _find("HTTPMAP_SIGNS_V1")
            local ref = folder and folder:FindFirstChild("Sign_1")
            local part = ref and ref.Value
            local gui = part and part:FindFirstChild("SurfaceGui")
            local label = gui and gui:FindFirstChild("Label")
            return label ~= nil and label.Text == "SIGN-TEXT-abc"
            "#,
        )
        .eval()
        .expect("sign text");
    assert!(text, "a V1 row-5 ref blocked the legitimate row-1 sign");

    let (ok, report): (bool, String) = second
        .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug");
    assert!(!ok && report.contains("parts f of f"), "legitimate map stalled: {report}");
    assert!(!report.contains("code ch"), "V1 row-5 ref false-positived as row 1: {report}");
    let row_five: usize = second
        .load(
            r#"
            local n = 0
            local function walk(o)
              for _, c in ipairs(o:GetChildren()) do
                if c.ClassName == "Part" and c.Name == "Row 5" then n = n + 1 end
                walk(c)
              end
            end
            walk(workspace)
            return n
            "#,
        )
        .eval()
        .expect("row 5 count");
    assert_eq!(row_five, 1, "committed V1 row was rebuilt or duplicated");
}

fn player_position(lua: &Lua) -> Vec<f64> {
    lua.load("local p = _player_position return {p.x, p.y, p.z}")
        .eval()
        .expect("player position")
}

fn origin_marker(lua: &Lua) -> Vec<f64> {
    lua.load(r#"local p = _find("HTTPMAP_ORIGIN_V1").CFrame.Position return {p.x, p.y, p.z}"#)
        .eval()
        .expect("origin marker")
}

const ONE_ROW_FIXTURE: &str = r#"
    MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=1, origin={0,0,0} }
    MOCK_BATCHES = { [0] = {
      schema=1, id="abc123", start=0, next=1, done=true, items=_rows(1,1), groups={}
    } }
"#;

#[test]
fn a_load_after_clear_lifts_off_from_the_new_player_position() {
    let lua = sandbox().expect("sandbox");
    lua.load(ROW_HELPER).exec().expect("rows");
    lua.load(ONE_ROW_FIXTURE).exec().expect("fixture");
    lua.load(r#"_MOCK_PLAYER_POSITION = {10, 20, 30}"#).exec().expect("player");
    load_addon(&lua, "https://example.test", "token", "{}", false).expect("addon loads");
    fire(&lua, "!mapload");
    assert_eq!(origin_marker(&lua), vec![10.0, 80.0, 30.0], "first origin was not player + 60");

    lua.load(r#"_command("map", "Host", "clear") _drain()"#).exec().expect("clear");
    lua.load(r#"_MOCK_PLAYER_POSITION = {100, 5, 200}"#).exec().expect("move player");
    fire(&lua, "!mapload");

    assert_eq!(
        origin_marker(&lua),
        vec![100.0, 65.0, 200.0],
        "clear left the old origin target in place"
    );
    // A no-text addon does not name its row parts, so locate the imported
    // geometry by excluding the fixed progress instances.
    let placed: Vec<f64> = lua
        .load(
            r#"
            for _, e in ipairs(workspace:GetChildren()) do
              if e.ClassName == "Part" and string.sub(tostring(e.Name), 1, 8) ~= "HTTPMAP_" then
                local p = e.CFrame.Position
                return {p.x, p.y, p.z}
              end
            end
            return {-1, -1, -1}
            "#,
        )
        .eval()
        .expect("row placement");
    assert_eq!(
        placed,
        vec![100.0, 65.0, 200.0],
        "new geometry was not shifted to the new player position"
    );
}

#[test]
fn goto_after_a_restart_uses_the_persisted_origin_marker() {
    let first = sandbox().expect("first sandbox");
    first.load(TREE_IO).exec().expect("tree io");
    first.load(ROW_HELPER).exec().expect("rows");
    first.load(ONE_ROW_FIXTURE).exec().expect("fixture");
    first.load(r#"_MOCK_PLAYER_POSITION = {10, 20, 30}"#).exec().expect("player");
    load_addon(&first, "https://example.test", "token", "{}", false).expect("addon loads");
    fire(&first, "!mapload");
    assert_eq!(origin_marker(&first), vec![10.0, 80.0, 30.0]);

    // A genuinely fresh addon: meta/root/target are gone, only the marker lives.
    let second = restarted(&snapshot(&first));
    load_addon(&second, "https://example.test", "token", "{}", false).expect("addon reloads");
    let before = snapshot(&second);
    fire(&second, "!mapgoto");

    assert_eq!(
        player_position(&second),
        vec![10.0, 86.0, 30.0],
        "goto after restart ignored the persisted origin"
    );
    assert_eq!(snapshot(&second), before, "goto must not start a map import");
}

#[test]
fn goto_with_a_map_id_after_a_restart_fetches_that_manifest() {
    let first = sandbox().expect("first sandbox");
    first.load(TREE_IO).exec().expect("tree io");
    first.load(ROW_HELPER).exec().expect("rows");
    first.load(ONE_ROW_FIXTURE).exec().expect("fixture");
    load_addon(&first, "https://example.test", "token", "{}", false).expect("addon loads");
    fire(&first, "!mapload");

    let second = restarted(&snapshot(&first));
    second.load(
        r#"MOCK_MANIFEST = { schema=1, id="other", name="Workspace", total=1, origin={100,200,300} }"#,
    ).exec().expect("other map fixture");
    load_addon(&second, "https://example.test", "token", "{}", false).expect("addon reloads");
    let before = snapshot(&second);
    fire(&second, "!mapgoto other");

    assert_eq!(
        player_position(&second),
        vec![100.0, 206.0, 300.0],
        "goto <id> did not teleport to the fetched manifest origin"
    );
    assert_eq!(snapshot(&second), before, "goto <id> must not import the other map");
}

#[test]
fn goto_after_a_restart_never_guesses_when_the_marker_is_unreadable() {
    // Seed only a progress marker: no origin means no trustworthy destination.
    let seed = sandbox().expect("seed sandbox");
    seed.load(TREE_IO).exec().expect("tree io");
    seed.load(
        r#"
        root = Instance.new("Folder"); root.Name = "HTTPMAP_abc123"; f(root)
        local p = Instance.new("Part"); p.Name = "HTTPMAP_PROGRESS_V1"
        p.CFrame = CFrame.new(1, 0, 0); p.Parent = root
        "#,
    ).exec().expect("seeded map");
    let second = restarted(&snapshot(&seed));
    load_addon(&second, "https://example.test", "token", "{}", false).expect("addon loads");
    fire(&second, "!mapgoto");
    let called: bool = second.load("return _player_position ~= nil").eval().expect("teleport");
    assert!(!called, "goto teleported without a readable origin");
}

/// A persisted cursor of 2 over a map whose only live done refs are rows 1
/// and 3: row 2 is a committed hole that resume validation must catch.
const GAP_SEED: &str = r#"
    root = Instance.new("Folder"); root.Name = "HTTPMAP_abc123"; f(root)
    for _, name in ipairs({"HTTPMAP_PROGRESS_V1", "HTTPMAP_ORIGIN_V1", "HTTPMAP_CHECKPOINT"}) do
      local p = Instance.new("Part"); p.Name = name; p.Parent = root
    end
    root:FindFirstChild("HTTPMAP_PROGRESS_V1").CFrame = CFrame.new(2, 0, 0)
    root:FindFirstChild("HTTPMAP_ORIGIN_V1").CFrame = CFrame.new(0, 68, 0)
    local function done(i)
      local p = Instance.new("Part"); p.Parent = root
      local ref = Instance.new("ObjectValue"); f(ref)
      local n = Instance.new("NumberValue"); n.Value = i * 4 + 1; n.Parent = ref
      ref.Value = p; ref.Parent = root
    end
    done(1); done(3)
"#;

fn gap_map() -> Lua {
    let seed = sandbox().expect("seed sandbox");
    seed.load(TREE_IO).exec().expect("tree io");
    seed.load(GAP_SEED).exec().expect("gap seed");
    restarted(&snapshot(&seed))
}

fn gap_fixture(lua: &Lua) {
    lua.load(ROW_HELPER).exec().expect("rows");
    lua.load(
        r#"
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=3, origin={0,0,0} }
        MOCK_BATCHES = { [0] = {
          schema=1, id="abc123", start=0, next=3, done=true, items=_rows(1,3), groups={}
        } }
        "#,
    )
    .exec()
    .expect("fixture");
    load_addon(lua, "https://example.test", "token", "{}", false).expect("addon loads");
}

fn assert_fatal27(lua: &Lua) {
    let (ok, report): (bool, String) = lua
        .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug");
    assert!(!ok && report.contains("code ch"), "expected code 27: {report}");
}

fn ref_count(lua: &Lua) -> usize {
    lua.load(
        r#"local n = 0 local root = _find("HTTPMAP_abc123")
           for _, e in ipairs(root:GetChildren()) do
             if e.ClassName == "ObjectValue" then n = n + 1 end
           end return n"#,
    )
    .eval()
    .expect("ref count")
}

#[test]
fn code27_with_cursor_below_total_refuses_a_retry_without_building_any_parts() {
    let lua = gap_map();
    gap_fixture(&lua);
    fire(&lua, "!mapload");
    assert_fatal27(&lua);

    let parts: usize = lua.load("return _made_parts").eval().expect("parts");
    let refs = ref_count(&lua);
    let cursors = committed_cursors(&lua);
    let (_, before): (bool, String) = lua
        .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug");
    assert!(before.contains("parts c of d"), "cursor was not below total: {before}");

    // The first code 27 left root and the cursor intact. A second !mapload
    // must re-prove the committed rows, not page from the cursor and claim
    // the map is complete over the hole at row 2.
    fire(&lua, "!mapload");
    assert_fatal27(&lua);
    let after_parts: usize = lua.load("return _made_parts").eval().expect("parts after retry");
    assert_eq!(after_parts, parts, "retry built parts over the known gap");
    assert_eq!(ref_count(&lua), refs, "retry mutated the map's refs");
    assert_eq!(committed_cursors(&lua), cursors, "retry moved the cursor");
}

#[test]
fn code27_then_explicit_clear_then_load_rebuilds_normally() {
    let lua = gap_map();
    gap_fixture(&lua);
    fire(&lua, "!mapload");
    assert_fatal27(&lua);

    lua.load(r#"_command("map", "Host", "clear") _drain()"#)
        .exec()
        .expect("clear");
    let cleared: bool = lua.load(r#"return _find("HTTPMAP_abc123") == nil"#).eval().expect("cleared");
    assert!(cleared, "explicit clear left the stale import");

    fire(&lua, "!mapload");
    let (ok, report): (bool, String) = lua
        .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug");
    assert!(!ok && report.contains("parts d of d"), "rebuild after clear stalled: {report}");
    assert!(!report.contains("code ch"), "rebuild after clear repeated code 27: {report}");
    let (pending, done, groups, total) = ref_info(&lua);
    assert_eq!((pending, done, groups, total), (0, 3, 0, 3), "rebuild did not restore real geometry");
}

#[test]
fn code27_refusal_survives_an_addon_restart_with_cursor_below_total() {
    let first = gap_map();
    gap_fixture(&first);
    fire(&first, "!mapload");
    assert_fatal27(&first);

    // Snapshot the map after the fatal refusal, then start a fresh addon over
    // it: only map instances survive, so the refusal must be derived from the
    // persisted cursor and refs, not from a Lua-local flag.
    let second = restarted(&snapshot(&first));
    gap_fixture(&second);
    let parts: usize = second.load("return _made_parts").eval().expect("parts");
    let refs = ref_count(&second);
    let cursors = committed_cursors(&second);

    fire(&second, "!mapload");
    assert_fatal27(&second);
    let (_, report): (bool, String) = second
        .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug");
    assert!(report.contains("parts c of d"), "restart moved the cursor: {report}");
    let after_parts: usize = second.load("return _made_parts").eval().expect("parts after retry");
    assert_eq!(after_parts, parts, "restarted retry built parts over the gap");
    assert_eq!(ref_count(&second), refs, "restarted retry mutated the map's refs");
    assert_eq!(committed_cursors(&second), cursors, "restarted retry moved the cursor");
}

/// `!mapdebug` report text, which is the addon's only fixed-code channel.
fn mapdebug_report(lua: &Lua) -> (bool, String) {
    lua.load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug")
}

/// Add an ObjectValue the clear pass genuinely cannot remove: two NumberValue
/// children make `entryAmbiguous` true, so `clearEntry` fails closed with an
/// error before touching the ref or its target. The entry stays in place until
/// the test removes it, so every retry hits the same defect.
///
/// This used to corrupt `Value` into the string `"not-an-instance"` and rely on
/// `Destroy` on that string raising. `clearRef` now drops a ref whose target is
/// not an instance instead (a corrupted target has nothing to remove), so that
/// shape clears successfully and never reaches the failure path.
fn add_bad_ref(lua: &Lua) {
    lua.load(
        r#"
        local root = _find("HTTPMAP_abc123")
        local ref = Instance.new("ObjectValue"); f(ref)
        local index = Instance.new("NumberValue"); index.Value = 0; index.Parent = ref
        local extra = Instance.new("NumberValue"); extra.Value = 1; extra.Parent = ref
        ref.Value = nil
        ref.Parent = root
        "#,
    )
    .exec()
    .expect("bad ref");
}

fn bad_ref_present(lua: &Lua) -> bool {
    lua.load(
        r#"
        local root = _find("HTTPMAP_abc123")
        if not root then return false end
        for _, entry in ipairs(root:GetChildren()) do
          if entry.ClassName == "ObjectValue" then
            local numbers = 0
            for _, child in ipairs(entry:GetChildren()) do
              if child.ClassName == "NumberValue" then numbers = numbers + 1 end
            end
            if numbers > 1 then return true end
          end
        end
        return false
        "#,
    )
    .eval()
    .expect("bad ref lookup")
}

#[test]
fn a_failed_clear_reports_a_fixed_code_and_does_not_wedge_the_loader() {
    // Regression for the stuck `needsClear` lock: beginMaintenance("clear")
    // raises needsClear and maintainNext previously returned on a failed entry
    // without clearing it, so start() refused every later load forever.
    let lua = sandbox().expect("sandbox");
    lua.load(ROW_HELPER).exec().expect("rows");
    lua.load(ONE_ROW_FIXTURE).exec().expect("fixture");
    load_addon(&lua, "https://example.test", "token", "{}", false).expect("addon loads");
    fire(&lua, "!mapload");
    let before_parts: usize = lua.load("return _made_parts").eval().expect("parts");
    assert_eq!(ref_count(&lua), 1, "the one-row load did not commit its ref");
    add_bad_ref(&lua);

    lua.load(r#"_command("map", "Host", "clear") _drain()"#).exec().expect("clear");

    // (1) The failure is reported as a fixed code (30, spelled `da`).
    let (ok, report) = mapdebug_report(&lua);
    assert!(!ok && report.contains("code da"), "clear failure was not reported as code 30: {report}");
    // Non-destructive: the map was not cleared and the bad entry stays put.
    let root: bool = lua.load(r#"return _find("HTTPMAP_abc123") ~= nil"#).eval().expect("root");
    assert!(root, "a failed clear removed the map it could not finish");
    assert!(bad_ref_present(&lua), "a failed clear removed the entry that failed");

    // Once the offending entry is gone, an explicit clear succeeds.
    lua.load(
        r#"
        local root = _find("HTTPMAP_abc123")
        for _, entry in ipairs(root:GetChildren()) do
          local numbers = 0
          for _, child in ipairs(entry:GetChildren()) do
            if child.ClassName == "NumberValue" then numbers = numbers + 1 end
          end
          if numbers > 1 then entry:Destroy() end
        end
        "#,
    )
    .exec()
    .expect("remove bad entry");
    lua.load(r#"_command("map", "Host", "clear") _drain()"#).exec().expect("retry clear");
    let (ok, report) = mapdebug_report(&lua);
    assert!(!ok && report.contains("parts a of a"), "clear retry stalled: {report}");
    let cleared: bool = lua.load(r#"return _find("HTTPMAP_abc123") == nil"#).eval().expect("cleared");
    assert!(cleared, "clear after removing the bad entry did not remove the map");

    // (3) An ordinary load is not permanently blocked either: it runs and
    // rebuilds from a clean slate.
    fire(&lua, "!mapload");
    let (ok, report) = mapdebug_report(&lua);
    assert!(!ok && report.contains("parts b of b"), "load after a failed clear stayed blocked: {report}");
    let after_parts: usize = lua.load("return _made_parts").eval().expect("parts after");
    assert!(after_parts > before_parts, "the load after the failed clear built nothing");
    assert_eq!(ref_count(&lua), 1, "the rebuild did not leave exactly one ref");
}

#[test]
fn a_load_after_a_failed_clear_is_not_blocked_and_replaces_the_stale_map() {
    // The lock is the only thing that matters here: `!mapload` must reach
    // start() after a failed clear. A stale import is replaced under the same
    // id, so the load itself must not silently do nothing.
    let lua = sandbox().expect("sandbox");
    lua.load(ROW_HELPER).exec().expect("rows");
    lua.load(ONE_ROW_FIXTURE).exec().expect("fixture");
    load_addon(&lua, "https://example.test", "token", "{}", false).expect("addon loads");
    fire(&lua, "!mapload");
    add_bad_ref(&lua);
    lua.load(r#"_command("map", "Host", "clear") _drain()"#).exec().expect("clear");
    let (ok, report) = mapdebug_report(&lua);
    assert!(!ok && report.contains("code da"), "expected code 30 before load: {report}");

    fire(&lua, "!mapload");
    let (ok, report) = mapdebug_report(&lua);
    assert!(!ok && report.contains("parts b of b"), "load after failed clear was blocked: {report}");
}

#[test]
fn goto_with_cursor_zero_uses_the_persisted_origin_marker() {
    // cursor 0 with markers on disk: the loader has planned an origin
    // (`target`) but committed no row. `!mapgoto` used to be a silent no-op.
    let lua = sandbox().expect("sandbox");
    lua.load(ROW_HELPER).exec().expect("rows");
    lua.load(ONE_ROW_FIXTURE).exec().expect("fixture");
    lua.load(r#"_MOCK_PLAYER_POSITION = {10, 20, 30}"#).exec().expect("player");
    load_addon(&lua, "https://example.test", "token", "{}", false).expect("addon loads");
    fire(&lua, "!mapload");
    assert_eq!(origin_marker(&lua), vec![10.0, 80.0, 30.0]);
    // Rewind the cursor to 0 and move the player away: only the persisted
    // marker still says where the map sits.
    lua.load(
        r#"
        local p = _find("HTTPMAP_PROGRESS_V1")
        p.CFrame = CFrame.new(-1, 0, 0)
        _player_position = nil
        "#,
    )
    .exec()
    .expect("rewind cursor");
    fire(&lua, "!mapgoto");
    assert_eq!(
        player_position(&lua),
        vec![10.0, 86.0, 30.0],
        "goto with cursor 0 ignored the persisted origin marker"
    );
}

#[test]
fn maporiginal_after_clear_loads_at_the_authored_manifest_origin() {
    let lua = sandbox().expect("sandbox");
    lua.load(ROW_HELPER).exec().expect("rows");
    lua.load(
        r#"
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=1, origin={5,5,5} }
        -- Put the source row at the authored origin, so a lift is visible in
        -- the geometry as well as in the origin marker.
        local a = _rows(1,1)[1]
        a[3] = {5,5,5,1,0,0,0,1,0,0,0,1}
        MOCK_BATCHES = { [0] = {
          schema=1, id="abc123", start=0, next=1, done=true, items={a}, groups={}
        } }
        "#,
    )
    .exec()
    .expect("fixture");
    lua.load(r#"_MOCK_PLAYER_POSITION = {10, 20, 30}"#).exec().expect("player");
    load_addon(&lua, "https://example.test", "token", "{}", false).expect("addon loads");

    fire(&lua, "!mapload");
    assert_eq!(origin_marker(&lua), vec![10.0, 80.0, 30.0], "first load did not lift");

    lua.load(r#"_command("map", "Host", "clear") _drain()"#).exec().expect("clear");
    lua.load(r#"_command("map", "Host", "original") _drain()"#).exec().expect("original");
    fire(&lua, "!mapload");

    // A nonzero manifest origin makes the default lift observable: if the
    // clear/origin sequence had left `target` unset, the marker and geometry
    // would land at the player's position + 60 instead.
    assert_eq!(
        origin_marker(&lua),
        vec![5.0, 5.0, 5.0],
        "!maporiginal did not choose the authored origin"
    );
    let placed: Vec<f64> = lua
        .load(
            r#"
            for _, e in ipairs(workspace:GetChildren()) do
              if e.ClassName == "Part" and string.sub(tostring(e.Name), 1, 8) ~= "HTTPMAP_" then
                local p = e.CFrame.Position
                return {p.x, p.y, p.z}
              end
            end
            return {-1, -1, -1}
            "#,
        )
        .eval()
        .expect("row placement");
    assert_eq!(placed, vec![5.0, 5.0, 5.0], "geometry was not placed at the authored origin");
}

#[test]
fn restore_import_reads_an_origin_marker_with_only_lowercase_p() {
    let lua = sandbox().expect("sandbox");
    lua.load(ROW_HELPER).exec().expect("rows");
    lua.load(
        r#"
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=1, version=7, origin={0,0,0} }
        MOCK_BATCHES = { [0] = {
          schema=1, id="abc123", start=0, next=1, done=true, items=_rows(1,1), groups={}
        } }
        "#,
    )
    .exec()
    .expect("fixture");
    // A persisted import whose origin marker has no `CFrame.Position` at all:
    // the position is exposed only as lowercase `p` with lowercase components.
    lua.load(
        r#"
        local root = Instance.new("Folder"); root.Name = "HTTPMAP_abc123"; f(root)
        local progress = Instance.new("Part"); progress.Name = "HTTPMAP_PROGRESS_V1"
        progress.CFrame = CFrame.new(-1, 0, 7); progress.Parent = root
        local origin = Instance.new("Part"); origin.Name = "HTTPMAP_ORIGIN_V1"
        rawset(origin, "_cframe", { p = { x = 5, y = 6, z = 7 } })
        origin.Parent = root
        "#,
    )
    .exec()
    .expect("seeded map");
    // A far-away player proves the resumed origin came from the marker, not
    // from the first-load lift.
    lua.load(r#"_MOCK_PLAYER_POSITION = {100, 200, 300}"#).exec().expect("player");
    load_addon(&lua, "https://example.test", "token", "{}", false).expect("addon loads");
    fire(&lua, "!mapload");

    let placed: Vec<f64> = lua
        .load(
            r#"
            for _, e in ipairs(workspace:GetChildren()) do
              if e.ClassName == "Part" and string.sub(tostring(e.Name), 1, 8) ~= "HTTPMAP_" then
                local p = e.CFrame.Position
                return {p.x, p.y, p.z}
              end
            end
            return {-1, -1, -1}
            "#,
        )
        .eval()
        .expect("row placement");
    assert_eq!(
        placed,
        vec![5.0, 6.0, 7.0],
        "restoreImport ignored the origin marker's lowercase p"
    );
}

#[test]
fn zz_scratch_vec() {
    let lua = sandbox().expect("sandbox");
    let out: String = lua.load(r#"
        local a = {5,5,5}
        local ok, err = pcall(function() return Vector3.new(a[1], a[2], a[3]) end)
        local src = tostring(Vector3.new)
        return tostring(ok) .. " | " .. tostring(err) .. " | " .. src
    "#).eval().expect("probe");
    eprintln!("VEC: {out}");
}

#[test]
fn zz_scratch_origin7() {
    let lua = sandbox().expect("sandbox");
    lua.load(ROW_HELPER).exec().expect("rows");
    lua.load(
        r#"
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=1, origin={5,5,5} }
        MOCK_BATCHES = { [0] = {
          schema=1, id="abc123", start=0, next=1, done=true, items=_rows(1,1), groups={}
        } }
        "#,
    ).exec().expect("fixture");
    lua.load(r#"_MOCK_PLAYER_POSITION = {10, 20, 30}"#).exec().expect("player");
    load_addon(&lua, "https://example.test", "token", "{}", false).expect("addon loads");
    fire(&lua, "!mapload");
    lua.load(r#"_command("map", "Host", "clear") _drain()"#).exec().expect("clear");
    lua.load(r#"_command("map", "Host", "original") _drain()"#).exec().expect("orig");
    let state: String = lua.load(r#"
        return tostring(_find("HTTPMAP_abc123") ~= nil)
    "#).eval().expect("state");
    eprintln!("ROOT AFTER ORIG: {state}");
    fire(&lua, "!mapload");
    let d: String = lua.load(r#"
        local root = _find("HTTPMAP_abc123")
        local t = {"errors=" .. #_errors}
        for _, e in ipairs(workspace:GetChildren()) do
          local p = e.CFrame and e.CFrame.Position
          t[#t+1] = "ws:" .. tostring(e.Name) .. "@" .. (p and (p.x..","..p.y..","..p.z) or "none")
        end
        for _, e in ipairs(root:GetChildren()) do
          local p = e.CFrame and e.CFrame.Position
          t[#t+1] = "root:" .. tostring(e.Name) .. "@" .. (p and (p.x..","..p.y..","..p.z) or "none")
        end
        t[#t+1] = tostring(_errors[1] and _errors[1]:sub(1,300))
        return table.concat(t, " ;; ")
    "#).eval().expect("d");
    eprintln!("ORIG7: {d}");
}

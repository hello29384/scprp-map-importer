use loader_sim::{load_addon, sandbox};

/// A load row whose *every* user-visible name is deliberately cosmetic:
/// part, decal, light, SurfaceGui, GUI element and group.
const COSMETIC_ROW: &str = r#"
MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=1, origin={0,0,0} }
MOCK_BATCHES = { [0] = {
  schema=1, id="abc123", start=0, next=1, done=true,
  groups = { {1,"Celestial Group","Folder",0} },
  items = { {
    "Celestial Part", "Part",
    {0,0,0,1,0,0,0,1,0,0,0,1},
    {4,1,4}, {1,1,1}, "Plastic", 0, 0, true, true,
    "Block", false,
    { { "Decal", "Celestial Decal", "rbxassetid://1", "Top", 0, {1,1,1} } },
    {"Smooth","Smooth","Smooth","Smooth","Smooth","Smooth"},
    { { "PointLight", "Celestial Light", {1,1,1}, 1, 8, false, true } },
    1,
    { {
      "SurfaceGui", "Front", "FixedSize", {800,600}, 50, 1, 1, false, 0, true,
      { {
        "Frame", "Celestial Frame", {0,1,0,1}, {0,0,0,0}, {0,0}, 0,
        {1,1,1}, 0, {0,0,0}, 1, 1, false, false, {}, {}, {}
      } }
    } }
  } }
} }
"#;

/// Introspects the numeric metadata refs the no-text loader creates instead
/// of named Part_N / Group_N / Pending_N instances. Each ref holds exactly one
/// NumberValue encoding `index * 4 + state` (0 pending, 1 part, 2 group,
/// 3 ungroup).
const REF_SUMMARY: &str = r#"
function _ref_summary()
  local counts = { pending = 0, part = 0, group = 0, ungroup = 0, skip = 0, total = 0 }
  local root = _find("HTTPMAP_abc123")
  if not root then return counts end
  for _, entry in ipairs(root:GetChildren()) do
    if entry.ClassName == "ObjectValue" then
      local value = nil
      for _, child in ipairs(entry:GetChildren()) do
        if child.ClassName == "NumberValue" then value = child.Value end
      end
      if type(value) == "number" then
        counts.total = counts.total + 1
        if value < 0 then
          -- Negative packed values are deliberate tombstones.
          counts.skip = counts.skip + 1
        else
          local state = value % 4
          if state == 0 then counts.pending = counts.pending + 1
          elseif state == 1 then counts.part = counts.part + 1
          elseif state == 2 then counts.group = counts.group + 1
          elseif state == 3 then counts.ungroup = counts.ungroup + 1 end
        end
      end
    end
  end
  _skip_count = counts.skip
  return counts
end
function _ref_tuple()
  local c = _ref_summary()
  return c.pending, c.part, c.group, c.ungroup, c.total
end
function _metadata_counts()
  local numbers, bools, refs = 0, 0, 0
  local root = _find("HTTPMAP_abc123")
  if not root then return numbers, bools, refs end
  for _, entry in ipairs(root:GetChildren()) do
    if entry.ClassName == "ObjectValue" then
      refs = refs + 1
      for _, child in ipairs(entry:GetChildren()) do
        if child.ClassName == "NumberValue" then numbers = numbers + 1
        elseif child.ClassName == "BoolValue" then bools = bools + 1 end
      end
    end
  end
  return numbers, bools, refs
end
function _metadata_values()
  local values = {}
  local root = _find("HTTPMAP_abc123")
  if not root then return "" end
  for _, entry in ipairs(root:GetChildren()) do
    if entry.ClassName == "ObjectValue" then
      for _, child in ipairs(entry:GetChildren()) do
        if child.ClassName == "NumberValue" then values[#values + 1] = tostring(child.Value) end
      end
    end
  end
  table.sort(values)
  return table.concat(values, ",")
end
"#;

const FIXED_NAMES: [&str; 6] = [
    "HTTPMAP_CHECKPOINT",
    "HTTPMAP_ORIGIN_V1",
    "HTTPMAP_PROGRESS_FILL_V1",
    "HTTPMAP_PROGRESS_TRACK_V1",
    "HTTPMAP_PROGRESS_V1",
    "HTTPMAP_abc123",
];

fn name_log(lua: &loader_sim::Lua) -> Vec<String> {
    lua.load("return _name_writes").eval().expect("name log")
}

#[test]
fn no_text_addon_writes_only_fixed_marker_names_and_keeps_debug() {
    let lua = sandbox().expect("sandbox");
    lua.load(COSMETIC_ROW).exec().expect("fixtures");
    lua.load(REF_SUMMARY).exec().expect("ref helper");
    load_addon(&lua, "https://example.test", "token", "{}", false).expect("addon loads");

    lua.load(
        r#"
        local host = { UserId = 1, Name = "Host" }
        _fire("chatted", { Value = { host, "!mapload" } })
        _drain()
        "#,
    )
    .exec()
    .expect("load run");

    // Only the fixed markers may ever be named. No Part_1, Group_1,
    // Pending_1 or any source name is written. The progress/origin markers
    // are part of the persisted resume state.
    let names = name_log(&lua);
    let mut unique = names.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique, FIXED_NAMES, "unexpected Name writes: {names:?}");
    assert_eq!(names.len(), FIXED_NAMES.len(), "a Name was written more than once: {names:?}");

    let (pending, parts, groups, ungroup, total): (usize, usize, usize, usize, usize) = lua
        .load("return _ref_tuple()")
        .eval()
        .expect("ref summary");
    assert_eq!((pending, parts, groups, ungroup, total), (0, 1, 1, 0, 2));

    let widths: Vec<f64> = lua.load("return _progress_widths").eval().expect("progress widths");
    assert!(!widths.is_empty(), "progress bar was never sized");
    assert!((widths.last().unwrap() - 20.0).abs() < 1e-9, "bar did not reach 100%: {widths:?}");
    for pair in widths.windows(2) {
        assert!(pair[1] >= pair[0], "progress went backwards: {widths:?}");
    }

    let text: usize = lua.load("return #_text_writes").eval().expect("text count");
    assert_eq!(text, 0, "no-text addon wrote Text");
    let notices: usize = lua.load("return #_notices").eval().expect("notice count");
    assert_eq!(notices, 0, "no-text addon broadcast shared text");

    // The host's debug error is deliberately kept in no-text addons.
    let (ok, report): (bool, String) = lua
        .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug run");
    assert!(!ok, "!mapdebug no longer errors");
    assert!(report.contains("parts b of b"), "debug report changed: {report}");
}

#[test]
fn metadata_refs_use_one_number_value_and_no_bool_values() {
    let lua = sandbox().expect("sandbox");
    lua.load(COSMETIC_ROW).exec().expect("fixtures");
    lua.load(REF_SUMMARY).exec().expect("ref helper");
    load_addon(&lua, "https://example.test", "token", "{}", false).expect("addon loads");
    lua.load(
        r#"
        local host = { UserId = 1, Name = "Host" }
        _fire("chatted", { Value = { host, "!mapload" } })
        _drain()
        "#,
    )
    .exec()
    .expect("load run");

    // Two refs (one part, one group) used to need two NumberValues and four
    // BoolValues. The packed encoding needs exactly one NumberValue per ref
    // and no BoolValue at all.
    let (numbers, bools, refs): (usize, usize, usize) =
        lua.load("return _metadata_counts()").eval().expect("metadata counts");
    assert_eq!((numbers, bools, refs), (2, 0, 2), "metadata instance count did not drop");

    // Part 1 done -> 1 * 4 + 1 = 5; group 1 -> 1 * 4 + 2 = 6.
    let values: String = lua.load("return _metadata_values()").eval().expect("encoded values");
    assert_eq!(values, "5,6", "unexpected packed metadata values: {values}");
}

#[test]
fn every_name_write_is_observed_after_reassignment() {
    // Resume builds used to name a ref Pending_N then Part_N; both writes
    // must be observable if a template still does that.
    let lua = sandbox().expect("sandbox");
    lua.load(
        r#"
        _ref = Instance.new("ObjectValue")
        _ref.Name = "Pending_1"
        _ref.Name = "Part_1"
        "#,
    )
    .exec()
    .expect("writes");
    let writes: String = lua
        .load("return table.concat(_name_writes, ',')")
        .eval()
        .expect("write log");
    assert_eq!(writes, "Pending_1,Part_1");
    let current: String = lua.load("return _ref.Name").eval().expect("current name");
    assert_eq!(current, "Part_1");
}

fn many_parts(count: usize) -> String {
    format!(
        r#"
        local items = {{}}
        for i = 1, {count} do
          items[i] = {{
            "Source " .. i, "Part",
            {{0,0,0,1,0,0,0,1,0,0,0,1}},
            {{2,1,2}}, {{1,1,1}}, "Plastic", 0, 0, true, true,
            "Block", false, {{}},
            {{"Smooth","Smooth","Smooth","Smooth","Smooth","Smooth"}},
            {{}}, 0, {{}}
          }}
        end
        MOCK_MANIFEST = {{ schema=1, id="abc123", name="Workspace", total={count}, origin={{0,0,0}} }}
        MOCK_BATCHES = {{ [0] = {{
          schema=1, id="abc123", start=0, next={count}, done=true, items=items, groups={{}}
        }} }}
        "#
    )
}

#[test]
fn progress_bar_is_monotonic_and_name_writes_do_not_scale_with_parts() {
    let lua = sandbox().expect("sandbox");
    lua.load(many_parts(20)).exec().expect("fixtures");
    lua.load(REF_SUMMARY).exec().expect("ref helper");
    load_addon(&lua, "https://example.test", "token", "{}", false).expect("addon loads");
    lua.load(
        r#"
        local host = { UserId = 1, Name = "Host" }
        _fire("chatted", { Value = { host, "!mapload" } })
        _drain()
        "#,
    )
    .exec()
    .expect("load run");

    let widths: Vec<f64> = lua.load("return _progress_widths").eval().expect("widths");
    assert!(widths.len() >= 2, "bar was not updated: {widths:?}");
    for pair in widths.windows(2) {
        assert!(pair[1] >= pair[0], "progress went backwards: {widths:?}");
    }
    for w in &widths {
        assert!((0.05..=20.0).contains(w), "width outside 0-100: {w}");
    }
    assert!((widths.last().unwrap() - 20.0).abs() < 1e-9, "bar never reached 100%");

    // 20 source parts + checkpoint + track + fill + progress + origin marker:
    // no instance per update.
    let parts: usize = lua.load("return _made_parts").eval().expect("part count");
    assert_eq!(parts, 25, "progress updates created instances");

    // Twenty parts still write only the fixed marker names.
    let names = name_log(&lua);
    assert_eq!(names.len(), FIXED_NAMES.len(), "names scaled with parts: {names:?}");
    let (pending, made, _, _, total): (usize, usize, usize, usize, usize) =
        lua.load("return _ref_tuple()").eval().expect("ref summary");
    assert_eq!((pending, made, total), (0, 20, 20));
    let text: usize = lua.load("return #_text_writes").eval().expect("text count");
    assert_eq!(text, 0, "progress wrote Text");
    let notices: usize = lua.load("return #_notices").eval().expect("notice count");
    assert_eq!(notices, 0, "progress broadcast shared text");
}

#[test]
fn resume_marker_is_persisted_per_row_and_final_code_is_clean() {
    let lua = sandbox().expect("sandbox");
    lua.load(many_parts(30)).exec().expect("fixtures");
    load_addon(&lua, "https://example.test", "token", "{}", false).expect("addon loads");
    lua.load(
        r#"
        local host = { UserId = 1, Name = "Host" }
        _fire("chatted", { Value = { host, "!mapload" } })
        _drain()
        "#,
    )
    .exec()
    .expect("load run");

    // The live loader persists the exact committed cursor after every row,
    // not a batched approximation. A restart therefore resumes at row 30.
    let marks: Vec<i64> = lua
        .load(
            r#"
            local out = {}
            for _, m in ipairs(_resume_markers) do
              if m[1] < 0 then out[#out+1] = m[2] end
            end
            return out
            "#,
        )
        .eval()
        .expect("resume markers");
    // Index 0 is the marker's initial position at creation.
    assert_eq!(marks, (0..=30).collect::<Vec<_>>(), "cursor was not persisted per row: {marks:?}");

    // The checkpoint only carries the initial position and the clean final
    // code; no row failed, so code 28 must not appear.
    let fatal: String = lua
        .load(
            r#"
            local out = {}
            for _, m in ipairs(_progress_markers) do
              out[#out+1] = m[1] .. "," .. m[2] .. "," .. m[3]
            end
            return table.concat(out, ";")
            "#,
        )
        .eval()
        .expect("checkpoint markers");
    assert_eq!(fatal, "1,0,0;30,8,0", "unexpected fatal code: {fatal}");

    let origin: Vec<f64> = lua.load("return _origin_marker").eval().expect("origin marker");
    // The host's load position is (0, 8, 0) + the 60-stud lift in start().
    assert_eq!(origin, vec![0.0, 68.0, 0.0], "origin was not persisted: {origin:?}");

    let (ok, report): (bool, String) = lua
        .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug run");
    assert!(!ok);
    assert!(report.contains("parts da of da"), "all rows were not committed: {report}");
}

#[test]
fn resume_from_a_marker_boundary_keeps_rows_and_refs_correct() {
    let lua = sandbox().expect("sandbox");
    lua.load(
        r#"
        local function row(i)
          return {
            "Row " .. i, "Part",
            {0,0,0,1,0,0,0,1,0,0,0,1}, {2,1,2}, {1,1,1}, "Plastic", 0, 0, true, true,
            "Block", false, {},
            {"Smooth","Smooth","Smooth","Smooth","Smooth","Smooth"},
            {}, 0, {}
          }
        end
        local first = {}
        for i = 1, 25 do first[i] = row(i) end
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=30, origin={0,0,0} }
        MOCK_BATCHES = { [0] = {
          schema=1, id="abc123", start=0, next=25, done=false, items=first, groups={}
        } }
        "#,
    )
    .exec()
    .expect("fixtures");
    lua.load(REF_SUMMARY).exec().expect("ref helper");
    load_addon(&lua, "https://example.test", "token", "{}", false).expect("addon loads");
    let fire = r#"
        local host = { UserId = 1, Name = "Host" }
        _fire("chatted", { Value = { host, "!mapload" } })
        _drain()
    "#;
    lua.load(fire).exec().expect("first load");

    // The first page stops at row 25. Each committed row wrote its exact
    // cursor to the progress marker; the prefetch of the missing next page
    // also published fatal code 5 on the checkpoint.
    let rows: Vec<i64> = lua
        .load("local out = {} for _, m in ipairs(_resume_markers) do if m[1] < 0 then out[#out+1] = m[2] end end return out")
        .eval()
        .expect("first-page cursor");
    assert_eq!(rows, (0..=25).collect::<Vec<_>>(), "per-row cursor was not persisted: {rows:?}");
    let marks: String = lua
        .load(
            r#"
            local out = {}
            for _, m in ipairs(_progress_markers) do out[#out+1] = m[1] .. "," .. m[2] .. "," .. m[3] end
            return table.concat(out, ";")
            "#,
        )
        .eval()
        .expect("first-page markers");
    assert_eq!(marks, "1,0,0;26,1,5", "partial marker missing: {marks}");
    let before_parts: usize = lua.load("return _made_parts").eval().expect("parts");
    assert_eq!(before_parts, 30, "25 rows + checkpoint + track + fill + 2 markers expected");

    // Publish the remaining page and resume the interrupted load.
    lua.load(
        r#"
        local function row(i)
          return {
            "Row " .. i, "Part",
            {0,0,0,1,0,0,0,1,0,0,0,1}, {2,1,2}, {1,1,1}, "Plastic", 0, 0, true, true,
            "Block", false, {},
            {"Smooth","Smooth","Smooth","Smooth","Smooth","Smooth"},
            {}, 0, {}
          }
        end
        local second = {}
        for i = 26, 30 do second[i - 25] = row(i) end
        MOCK_BATCHES[25] = {
          schema=1, id="abc123", start=25, next=30, done=true, items=second, groups={}
        }
        "#,
    )
    .exec()
    .expect("second page");
    lua.load(fire).exec().expect("resume");

    let marks: String = lua
        .load(
            r#"
            local out = {}
            for _, m in ipairs(_progress_markers) do out[#out+1] = m[1] .. "," .. m[2] .. "," .. m[3] end
            return table.concat(out, ";")
            "#,
        )
        .eval()
        .expect("final markers");
    assert_eq!(
        marks,
        "1,0,0;26,1,5;30,8,0",
        "resume did not publish the exact final row: {marks}"
    );
    let rows: Vec<i64> = lua
        .load("local out = {} for _, m in ipairs(_resume_markers) do if m[1] < 0 then out[#out+1] = m[2] end end return out")
        .eval()
        .expect("final cursor");
    assert_eq!(rows, (0..=30).collect::<Vec<_>>(), "resume cursor was not contiguous: {rows:?}");

    let (pending, parts, _, _, total): (usize, usize, usize, usize, usize) =
        lua.load("return _ref_tuple()").eval().expect("refs after resume");
    assert_eq!((pending, parts, total), (0, 30, 30), "resume duplicated or missed refs");
    let after_parts: usize = lua.load("return _made_parts").eval().expect("parts after resume");
    assert_eq!(after_parts, 35, "resume rebuilt committed rows");
    assert_eq!(name_log(&lua).len(), FIXED_NAMES.len(), "resume wrote extra names");
}

#[test]
fn fatal_codes_still_write_the_checkpoint_immediately() {
    let lua = sandbox().expect("sandbox");
    // Manifest says one row but no page exists: the fatal data error writes
    // its code through `mark`, which must not be delayed by marker batching.
    lua.load(
        r#"
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=1, origin={0,0,0} }
        MOCK_BATCHES = {}
        "#,
    )
    .exec()
    .expect("fixtures");
    load_addon(&lua, "https://example.test", "token", "{}", false).expect("addon loads");
    lua.load(
        r#"
        local host = { UserId = 1, Name = "Host" }
        _fire("chatted", { Value = { host, "!mapload" } })
        _drain()
        "#,
    )
    .exec()
    .expect("load run");

    let last: String = lua
        .load("local m = _progress_markers[#_progress_markers] return m[1] .. ',' .. m[2] .. ',' .. m[3]")
        .eval()
        .expect("last marker");
    assert_eq!(last, "1,1,5", "fatal code was not published: {last}");
}

#[test]
fn a_second_load_is_idempotent_and_pending_refs_are_cleaned() {
    let lua = sandbox().expect("sandbox");
    // Two parts in the manifest, only one in the page: the run ends with
    // cursor=1, so a second !mapload re-enters prepare and can clean up.
    lua.load(many_parts(1)).exec().expect("fixtures");
    lua.load(
        r#"
        MOCK_MANIFEST.total = 2
        MOCK_BATCHES[0].next = 1
        MOCK_BATCHES[0].done = false
        "#,
    )
    .exec()
    .expect("partial manifest");
    lua.load(REF_SUMMARY).exec().expect("ref helper");
    load_addon(&lua, "https://example.test", "token", "{}", false).expect("addon loads");
    let fire = r#"
        local host = { UserId = 1, Name = "Host" }
        _fire("chatted", { Value = { host, "!mapload" } })
        _drain()
    "#;
    lua.load(fire).exec().expect("first load");

    let before_names = name_log(&lua).len();

    // Simulate an interrupted part: a pending numeric ref holding a stray part.
    lua.load(
        r#"
        local root = _find("HTTPMAP_abc123")
        _stray = Instance.new("Part")
        local ref = Instance.new("ObjectValue")
        ref.Value = _stray
        -- Packed pending state: 999 * 4 + 0 (no extra bool children).
        local num = Instance.new("NumberValue"); num.Value = 999 * 4; num.Parent = ref
        ref.Parent = root
        "#,
    )
    .exec()
    .expect("pending ref");
    let (pending, _, _, _, _): (usize, usize, usize, usize, usize) =
        lua.load("return _ref_tuple()").eval().expect("pending before");
    assert_eq!(pending, 1, "fixture pending ref missing");
    // Count after creating the stray part, so it does not skew the comparison.
    let before_parts: usize = lua.load("return _made_parts").eval().expect("parts");

    lua.load(fire).exec().expect("resume");
    let (pending, made, _, _, total): (usize, usize, usize, usize, usize) =
        lua.load("return _ref_tuple()").eval().expect("pending after");
    assert_eq!((pending, made, total), (0, 1, 1), "pending ref was not cleaned");
    let stray_alive: bool = lua.load("return _stray.Parent ~= nil").eval().expect("stray");
    assert!(!stray_alive, "pending part survived cleanup");
    let after_parts: usize = lua.load("return _made_parts").eval().expect("parts");
    assert_eq!(after_parts, before_parts, "resume rebuilt parts");
    assert_eq!(name_log(&lua).len(), before_names, "resume wrote more names");
}

#[test]
fn failed_rows_do_not_leave_names_or_pending_refs() {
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
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=2, origin={0,0,0} }
        MOCK_BATCHES = { [0] = {
          schema=1, id="abc123", start=0, next=2, done=true,
          items = { row("Broken", "bad-colour"), row("Good", {1,1,1}) }, groups={}
        } }
        "#,
    )
    .exec()
    .expect("fixtures");
    lua.load(REF_SUMMARY).exec().expect("ref helper");
    load_addon(&lua, "https://example.test", "token", "{}", false).expect("addon loads");
    lua.load(
        r#"
        local host = { UserId = 1, Name = "Host" }
        _fire("chatted", { Value = { host, "!mapload" } })
        _drain()
        "#,
    )
    .exec()
    .expect("load run");

    let (pending, made, _, _, total): (usize, usize, usize, usize, usize) =
        lua.load("return _ref_tuple()").eval().expect("ref summary");
    // One real part, one distinctly encoded tombstone: a failed row is not
    // the same as a done part whose target disappeared.
    let skips: usize = lua.load("return _skip_count or 0").eval().expect("skips");
    assert_eq!((pending, made, skips, total), (0, 1, 1, 2), "failed-row bookmark wrong");
    let names = name_log(&lua);
    assert_eq!(names.len(), FIXED_NAMES.len(), "failed row wrote names: {names:?}");
    let (ok, report): (bool, String) = lua
        .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug run");
    assert!(!ok);
    assert!(report.contains("parts failed b cause b"), "failure not counted: {report}");
}

#[test]
fn forced_legacy_fallback_loads_resumes_and_clears() {
    let lua = sandbox().expect("sandbox");
    lua.load(COSMETIC_ROW).exec().expect("fixtures");
    lua.load("_force_no_value_classes = true").exec().expect("unsupported classes");
    load_addon(&lua, "https://example.test", "token", "{}", false).expect("addon loads");
    let fire = r#"
        local host = { UserId = 1, Name = "Host" }
        _fire("chatted", { Value = { host, "!mapload" } })
        _drain()
    "#;
    lua.load(fire).exec().expect("first load");

    let names = name_log(&lua);
    assert!(names.iter().any(|n| n == "Part_1"), "fallback part ref missing: {names:?}");
    assert!(names.iter().any(|n| n == "Group_1"), "fallback group ref missing: {names:?}");
    let numeric_child: bool = lua
        .load(
            r#"
            local root = _find("HTTPMAP_abc123")
            local ref = root and root:FindFirstChild("Part_1")
            if not ref then return true end
            for _, child in ipairs(ref:GetChildren()) do
              if child.ClassName == "NumberValue" then return true end
            end
            return false
            "#,
        )
        .eval()
        .expect("ref shape");
    assert!(!numeric_child, "fallback still used numeric metadata");

    // Resume must not duplicate or rename anything.
    let before = name_log(&lua).len();
    lua.load(fire).exec().expect("resume");
    assert_eq!(name_log(&lua).len(), before, "resume wrote more names");

    // Clear removes the whole import, including legacy named refs.
    lua.load(r#"_command("map", "Host", "clear") _drain()"#)
        .exec()
        .expect("clear");
    let gone: bool = lua.load(r#"return _find("HTTPMAP_abc123") == nil"#).eval().expect("cleared");
    assert!(gone, "legacy clear left the import behind");

    // A fresh load after clear still works on the fallback path.
    lua.load(fire).exec().expect("reload");
    let rebuilt: bool = lua
        .load(
            r#"
            local root = _find("HTTPMAP_abc123")
            local ref = root and root:FindFirstChild("Part_1")
            return ref ~= nil and ref.Value ~= nil
            "#,
        )
        .eval()
        .expect("rebuilt");
    assert!(rebuilt, "fallback did not rebuild after clear");
}

#[test]
fn live_named_refs_are_readable_after_an_addon_upgrade() {
    // The deployed addon writes Part_N / Group_N ObjectValues with no numeric
    // children. A map left in the server by that build must still be readable
    // by a numeric-ref addon: clear/ungroup must recognise a group ref as a
    // group instead of treating it as an ordinary part ref.
    let lua = sandbox().expect("sandbox");
    lua.load(
        r#"
        local function named(name, target)
          local ref = Instance.new("ObjectValue")
          ref.Name = name
          ref.Value = target
          ref.Parent = root
          return ref
        end
        root = Instance.new("Folder")
        root.Name = "HTTPMAP_abc123"
        root.Parent = workspace
        local cp = Instance.new("Part")
        cp.Name = "HTTPMAP_CHECKPOINT"
        cp.Parent = root
        local group = Instance.new("Folder")
        group.Name = "Live Group"
        group.Parent = root
        local part = Instance.new("Part")
        part.Name = "Live Part"
        part.Parent = root
        named("Group_1", group)
        named("Part_2", part)
        "#,
    )
    .exec()
    .expect("fixtures");
    load_addon(&lua, "https://example.test", "token", "{}", false).expect("addon loads");
    lua.load(r#"_command("map", "Host", "ungroup") _drain()"#)
        .exec()
        .expect("ungroup");

    let (group_gone, part_moved): (bool, bool) = lua
        .load(
            r#"
            local root = _find("HTTPMAP_abc123")
            local g = root:FindFirstChild("Group_1")
            local p = root:FindFirstChild("Part_2")
            return g == nil, p ~= nil and p.Value ~= nil and p.Value.Parent == workspace
            "#,
        )
        .eval()
        .expect("inspection");
    assert!(group_gone, "live-named group ref was not recognised as a group");
    assert!(part_moved, "live-named part ref was not moved out");
}

#[test]
fn first_failed_row_publishes_a_fixed_code_on_the_checkpoint() {
    // The live loader surfaces the first skipped row on the checkpoint. The
    // stable loader must do the same without echoing error text (which can
    // contain a node URL, path or credential).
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
        MOCK_MANIFEST = { schema=1, id="abc123", name="Workspace", total=2, origin={0,0,0} }
        MOCK_BATCHES = { [0] = {
          schema=1, id="abc123", start=0, next=2, done=true,
          items = { row("Broken", "bad-colour"), row("Good", {1,1,1}) }, groups={}
        } }
        local realColor = Color3.new
        Color3.new = function(r, g, b)
          if r == "bad-colour" then
            error("LEAK /srv/scprp https://secret.example token=secret-token", 0)
          end
          return realColor(r, g, b)
        end
        "#,
    )
    .exec()
    .expect("fixtures");
    load_addon(&lua, "https://example.test", "token", "{}", false).expect("addon loads");
    lua.load(
        r#"
        local host = { UserId = 1, Name = "Host" }
        _fire("chatted", { Value = { host, "!mapload" } })
        _drain()
        "#,
    )
    .exec()
    .expect("load run");

    let marks: String = lua
        .load(
            r#"
            local out = {}
            for _, m in ipairs(_progress_markers) do out[#out+1] = m[1] .. "," .. m[2] .. "," .. m[3] end
            return table.concat(out, ";")
            "#,
        )
        .eval()
        .expect("markers");
    assert!(
        marks.contains(",15"),
        "failed row was not published on the checkpoint: {marks}"
    );
    let (ok, report): (bool, String) = lua
        .load(r#"local ok, err = pcall(_command, "mapdebug", "Host") return ok, tostring(err)"#)
        .eval()
        .expect("debug run");
    assert!(!ok);
    for secret in ["LEAK", "/srv/scprp", "secret.example", "secret-token"] {
        assert!(!report.contains(secret), "debug report leaked `{secret}`: {report}");
    }
    assert!(report.contains("parts failed b cause b"), "failure not counted: {report}");
}

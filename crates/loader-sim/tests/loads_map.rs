use loader_sim::{load_addon, load_addon_late_signs, sandbox};

/// A complete sign row in the loader's field order, with one TextLabel.
const SIGN_ROW_FIXTURE: &str = r#"
function makeSignRow(text)
  return {
    "SignBoard", "Part",
    { 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1 },
    { 6, 1, 1 }, { 1, 1, 1 }, "Plastic", 0, 0, true, true,
    "Block", false, {},
    { "Smooth", "Smooth", "Smooth", "Smooth", "Smooth", "Smooth" },
    {}, 0,
    { { "SurfaceGui", "Front", "FixedSize", { 800, 600 }, 50, 1, 1, false, 0, true,
        { { "TextLabel", "Label", { 0, 1, 0, 1 }, { 0, 0, 0, 0 }, { 0, 0 }, 0,
            { 1, 1, 1 }, 0, { 0, 0, 0 }, 1, 1, false, false,
            { text, { 0, 0, 0 }, 14, false, false, "Center", "Center",
              { "Arial", "Normal", "Normal" }, 0, { 0, 0, 0 }, 1, false, 1 },
            {} } } } }
  }
end
"#;

#[test]
fn the_real_addon_loads_one_part_from_a_mocked_page() {
    let lua = sandbox().expect("sandbox");
    lua.load(
        r#"
        MOCK_MANIFEST = { schema = 1, id = "abc123", name = "Workspace", total = 1, origin = { 0, 0, 0 } }
        MOCK_BATCHES = {
            [0] = {
                schema = 1, id = "abc123", start = 0, next = 1, done = true,
                items = {
                    {
                        "TestPart", "Part",
                        { 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1 },
                        { 4, 1, 4 }, { 0.2, 0.8, 0.4 }, "Plastic", 0, 0, true, true,
                        "Block", false, {},
                        { "Smooth", "Smooth", "Smooth", "Smooth", "Smooth", "Smooth" },
                        {}, 0, {}
                    }
                },
                groups = {}
            }
        }
        "#,
    )
    .exec()
    .expect("fixtures");

    load_addon(&lua, "https://example.test", "token123", "{}", true).expect("addon loads");

    let jobs: usize = lua
        .load(
            r#"
            local host = { UserId = 1, Name = "Host" }
            _fire("chatted", { Value = { host, "!mapload" } })
            return _drain()
            "#,
        )
        .eval()
        .expect("load run");
    assert!(jobs > 0, "the loader queued no work");

    let found: bool = lua
        .load(r#"return _find("TestPart") ~= nil"#)
        .eval()
        .expect("lookup");
    if !found {
        let info: String = lua
            .load(r#"
            return ("parts made=" .. tostring(_made_parts) .. " cursor=" .. tostring(cursor) ..
                " busy=" .. tostring(busy) .. " notices=" .. tostring(#_notices) ..
                " last=" .. tostring(_notices[#_notices]) ..
                " errors=" .. tostring(#_errors) .. " first=" .. tostring(_errors[1]) .. "\n" .. _dump())
            "#)
            .eval()
            .unwrap();
        panic!("the imported part was not created; {info}");
    }
}

#[test]
fn addon_commands_trigger_the_same_load_as_a_chat_command() {
    let lua = sandbox().expect("sandbox");
    lua.load(
        r#"
        MOCK_MANIFEST = { schema = 1, id = "cmd", name = "Workspace", total = 1, origin = { 0, 0, 0 } }
        MOCK_BATCHES = {
            [0] = {
                schema = 1, id = "cmd", start = 0, next = 1, done = true,
                items = {
                    {
                        "CommandPart", "Part",
                        { 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1 },
                        { 4, 1, 4 }, { 0.2, 0.8, 0.4 }, "Plastic", 0, 0, true, true,
                        "Block", false, {},
                        { "Smooth", "Smooth", "Smooth", "Smooth", "Smooth", "Smooth" },
                        {}, 0, {}
                    }
                },
                groups = {}
            }
        }
        "#,
    )
    .exec()
    .expect("fixtures");
    load_addon(&lua, "https://example.test", "token123", "{}", true).expect("addon loads");

    let ids: Vec<String> = lua
        .load("return _addon_command_ids()")
        .eval()
        .expect("commands registered");
    // Every map action is exposed as its own button, including `maphere`.
    for id in [
        "map", "mapclear", "mapdebug", "mapdiagnose", "mapgoto", "maphere",
        "maporiginal", "mapstatus", "mapstop", "mapungroup",
    ] {
        assert!(ids.iter().any(|found| found == id), "missing button `{id}`: {ids:?}");
    }

    // The combined button still defaults to loading when no action is supplied.
    lua.load(r#"_command("map", "Host")"#)
        .exec()
        .expect("dispatcher runs");
    let jobs: usize = lua.load("return _drain()").eval().expect("load drain");
    assert!(jobs > 0, "the command queued no work");
    let found: bool = lua
        .load(r#"return _find("CommandPart") ~= nil"#)
        .eval()
        .expect("lookup");
    assert!(found, "the addon command did not import the part");
}

#[test]
fn a_missing_page_fails_without_a_part() {
    let lua = sandbox().expect("sandbox");
    lua.load(
        r#"
        MOCK_MANIFEST = { schema = 1, id = "abc123", name = "Workspace", total = 1, origin = { 0, 0, 0 } }
        MOCK_BATCHES = {}
        "#,
    )
    .exec()
    .expect("fixtures");
    load_addon(&lua, "https://example.test", "token123", "{}", true).expect("addon loads");
    lua.load(
        r#"
        local host = { UserId = 1, Name = "Host" }
        _fire("chatted", { Value = { host, "!mapload" } })
        return _drain()
        "#,
    )
    .exec()
    .expect("run");
    let found: bool = lua
        .load(r#"return _find("TestPart") ~= nil"#)
        .eval()
        .unwrap();
    assert!(!found);
}

#[test]
fn grouped_parts_create_their_model_tree() {
    let lua = sandbox().expect("sandbox");
    lua.load(
        r#"
        MOCK_MANIFEST = { schema = 1, id = "abc123", name = "Workspace", total = 1, origin = { 0, 0, 0 } }
        MOCK_BATCHES = {
            [0] = {
                schema = 1, id = "abc123", start = 0, next = 1, done = true,
                items = {
                    {
                        "CratePart", "Part",
                        { 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1 },
                        { 4, 1, 4 }, { 0.5, 0.5, 0.5 }, "Wood", 0, 0, true, true,
                        "Block", false, {},
                        { "Smooth", "Smooth", "Smooth", "Smooth", "Smooth", "Smooth" },
                        {}, 1, {}
                    }
                },
                groups = { { 1, "Crate", "Model", 0 } }
            }
        }
        "#,
    )
    .exec()
    .expect("fixtures");
    load_addon(&lua, "https://example.test", "token123", "{}", true).expect("addon loads");
    lua.load(
        r#"
        local host = { UserId = 1, Name = "Host" }
        _fire("chatted", { Value = { host, "!mapload" } })
        return _drain()
        "#,
    )
    .eval::<usize>()
    .expect("load run");
    let group: bool = lua.load(r#"return _find("Crate") ~= nil"#).eval().unwrap();
    let part: bool = lua
        .load(r#"return _find("CratePart") ~= nil"#)
        .eval()
        .unwrap();
    assert!(group && part, "group/part tree was not built");
}

#[test]
fn spans_multiple_batches() {
    let lua = sandbox().expect("sandbox");
    lua.load(
        r#"
        local function row(name)
            return {
                name, "Part",
                { 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1 },
                { 4, 1, 4 }, { 0.4, 0.4, 0.4 }, "Plastic", 0, 0, true, true,
                "Block", false, {},
                { "Smooth", "Smooth", "Smooth", "Smooth", "Smooth", "Smooth" },
                {}, 0, {}
            }
        end
        MOCK_MANIFEST = { schema = 1, id = "multi", name = "Workspace", total = 2001, origin = { 0, 0, 0 } }
        local first = {}
        for i = 1, 2000 do first[i] = row("P" .. i) end
        MOCK_BATCHES = {
            [0] = { schema = 1, id = "multi", start = 0, next = 2000, done = false, items = first, groups = {} },
            [2000] = { schema = 1, id = "multi", start = 2000, next = 2001, done = true, items = { row("P2001") }, groups = {} }
        }
        "#,
    )
    .exec()
    .expect("fixtures");
    load_addon(&lua, "https://example.test", "token123", "{}", true).expect("addon loads");
    lua.load(
        r#"
        local host = { UserId = 1, Name = "Host" }
        _fire("chatted", { Value = { host, "!mapload" } })
        return _drain()
        "#,
    )
    .eval::<usize>()
    .expect("load run");
    let both: bool = lua
        .load(r#"return _find("P1") ~= nil and _find("P2000") ~= nil and _find("P2001") ~= nil"#)
        .eval()
        .unwrap();
    assert!(both, "a batch boundary lost parts");
}

#[test]
fn mesh_decals_keep_original_decal_uvs_and_face() {
    let lua = sandbox().expect("sandbox");
    lua.load(
        r#"
        MOCK_MANIFEST = { schema = 1, id = "decal", name = "Workspace", total = 1, origin = { 0, 0, 0 } }
        MOCK_BATCHES = {
            [0] = {
                schema = 1, id = "decal", start = 0, next = 1, done = true,
                items = {
                    {
                        "MeshFloorStrip", "Part",
                        { 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1 },
                        { 9.26, 0.093, 73.69 }, { 1, 1, 1 }, "Plastic", 0, 0, true, true,
                        "Block",
                        { "SpecialMesh", "FileMesh", "rbxassetid://10", "", {1,1,1}, {0,0,0}, {1,1,1} },
                        { { "Decal", "Logo", "rbxassetid://456420746", "Bottom", 0, {1,1,1}, 1, 1, 0, 0 } },
                        { "Smooth", "Smooth", "Smooth", "Smooth", "Smooth", "Smooth" },
                        {}, 0, {}
                    }
                },
                groups = {}
            }
        }
        "#,
    )
    .exec()
    .expect("fixtures");
    load_addon(&lua, "https://example.test", "token123", "{}", true).expect("addon loads");
    lua.load(
        r#"
        local host = { UserId = 1, Name = "Host" }
        _fire("chatted", { Value = { host, "!mapload" } })
        return _drain()
        "#,
    )
    .eval::<usize>()
    .expect("load run");
    let class: String = lua
        .load(r#"local d = _find("Logo"); return d and d.ClassName or "missing""#)
        .eval()
        .unwrap();
    if class != "Decal" {
        let info: String = lua
            .load(r#"return tostring(#_errors) .. ":" .. tostring(_errors[1])"#)
            .eval()
            .unwrap();
        panic!("mesh decal class={class}; {info}");
    }
    let (face, texture): (String, String) = lua
        .load(r#"return tostring(_find("Logo").Face), _find("Logo").Texture"#)
        .eval()
        .unwrap();
    assert_eq!((face.as_str(), texture.as_str()), ("Bottom", "rbxassetid://456420746"));
    let guis: usize = lua
        .load(r#"local p=_find("MeshFloorStrip"); local n=0; for _,c in ipairs(p:GetChildren()) do if c.ClassName=="SurfaceGui" then n=n+1 end end; return n"#)
        .eval()
        .unwrap();
    assert_eq!(guis, 0, "mesh decal must not be clipped to a SurfaceGui canvas");
}

#[test]
fn a_failed_row_is_skipped_without_retry_and_progress_stays_coherent() {
    let lua = sandbox().expect("sandbox");
    lua.load(
        r#"
        MOCK_MANIFEST = { schema = 1, id = "skip", name = "Workspace", total = 4, origin = { 0, 0, 0 } }
        local function row(name, color)
            return {
                name, "Part",
                { 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1 },
                { 4, 1, 4 }, color or { 0.4, 0.4, 0.4 }, "Plastic", 0, 0, true, true,
                "Block", false, {},
                { "Smooth", "Smooth", "Smooth", "Smooth", "Smooth", "Smooth" },
                {}, 0, {}
            }
        end
        MOCK_BATCHES = {
            [0] = {
                schema = 1, id = "skip", start = 0, next = 3, done = false,
                items = { row("First"), row("Bad", { 0.98765, 0, 0 }), row("Third") },
                groups = {}
            },
            [3] = {
                schema = 1, id = "skip", start = 3, next = 4, done = true,
                items = { row("Fourth") }, groups = {}
            }
        }
        -- stylePart calls Color3.new for the part colour; fail just one row.
        row_fail_calls = 0
        local realColor = Color3.new
        Color3.new = function(r, g, b)
            if r == 0.98765 then
                row_fail_calls = row_fail_calls + 1
                error("row-build-failure secret-url", 0)
            end
            return realColor(r, g, b)
        end
        "#,
    )
    .exec()
    .expect("fixtures");
    load_addon(&lua, "https://example.test", "token123", "{}", true).expect("addon loads");

    let jobs: usize = lua
        .load(
            r#"
            local host = { UserId = 1, Name = "Host" }
            _fire("chatted", { Value = { host, "!mapload" } })
            return _drain()
            "#,
        )
        .eval()
        .expect("load run");
    assert!(jobs > 0, "the loader queued no work");

    let parts: Vec<bool> = lua
        .load(
            r#"return { _find("First") ~= nil, _find("Bad") ~= nil,
                       _find("Third") ~= nil, _find("Fourth") ~= nil }"#,
        )
        .eval()
        .expect("part lookup");
    assert_eq!(
        parts,
        vec![true, false, true, true],
        "the bad row was kept or a good row was lost across the batch boundary"
    );

    // Failed rows still count as processed, so progress reaches 100 even
    // though one part is missing.
    lua.load(r#"_command("map", "Host", "status"); return _drain()"#)
        .exec()
        .expect("status");
    let status: String = lua
        .load(r#"return _notices[#_notices]"#)
        .eval()
        .expect("status notice");
    assert_eq!(status, "100", "progress was not coherent after a skipped row");

    let (ok, report): (bool, String) = lua
        .load(
            r#"
            local ok, err = pcall(_command, "mapdebug", "Host")
            return ok, tostring(err)
            "#,
        )
        .eval()
        .expect("debug report");
    assert!(!ok);
    assert!(report.contains("parts e of e"), "cursor stalled: {report}");
    assert!(report.contains("busy false"), "load did not finish: {report}");
    assert!(
        report.contains("parts failed b cause b"),
        "one failed part was not reported: {report}"
    );
    assert!(!report.chars().any(|c| c.is_ascii_digit()), "digits leaked: {report}");
    assert!(!report.contains("secret-url"), "raw error text leaked: {report}");

    // A second load re-reads the manifest (so a same-id replacement can be
    // refused) but never re-fetches the skipped row behind the cursor.
    let calls_before: usize = lua.load("return row_fail_calls").eval().expect("calls before");
    let jobs_again: usize = lua
        .load(r#"_command("map", "Host"); return _drain()"#)
        .eval()
        .expect("second load");
    let calls_after: usize = lua.load("return row_fail_calls").eval().expect("calls after");
    assert!(jobs_again > 0, "the manifest was not rechecked on a completed load");
    assert_eq!(
        (calls_before, calls_after),
        (1, 1),
        "the failed row was retried on resume"
    );
}

#[test]
fn embedded_signs_build_text_at_addon_startup() {
    let lua = sandbox().expect("sandbox");
    lua.load(SIGN_ROW_FIXTURE).exec().expect("sign fixture");
    lua.load(
        r#"
        MOCK_MANIFEST = { schema = 1, id = "signs", name = "Workspace", total = 1, origin = { 0, 0, 0 } }
        MOCK_BATCHES = {}
        "#,
    )
    .exec()
    .expect("fixtures");

    load_addon(
        &lua,
        "https://example.test",
        "token123",
        r#"{[1]=makeSignRow("EXIT-SIGN-TEXT")}"#,
        true,
    )
    .expect("addon loads");

    // No map load has run: the sign, its SurfaceGui and its label were all
    // created while the addon started, which is what SCP:RP needs for text.
    let state: String = lua
        .load(
            r#"
            local part = _find("SignBoard")
            if not part then return "no sign part" end
            local gui = part:FindFirstChild("SurfaceGui")
            if not gui then return "no surface gui" end
            local label = gui:FindFirstChild("Label")
            if not label then return "no label" end
            return tostring(label.Text) .. "|" .. tostring(label.Size.XO) ..
                "|" .. tostring(label.TextTransparency) .. "|" .. tostring(_made_parts)
            "#,
        )
        .eval()
        .expect("sign inspection");
    assert_eq!(state, "EXIT-SIGN-TEXT|1|0|1", "startup sign was wrong: {state}");
}

#[test]
fn late_inserted_signs_build_text_at_addon_startup() {
    // The bot splices signs in after obfuscation to keep large tables cheap.
    // That path must build exactly the same startup sign as the normal one.
    let lua = sandbox().expect("sandbox");
    lua.load(SIGN_ROW_FIXTURE).exec().expect("sign fixture");
    lua.load(
        r#"
        MOCK_MANIFEST = { schema = 1, id = "signs", name = "Workspace", total = 1, origin = { 0, 0, 0 } }
        MOCK_BATCHES = {}
        "#,
    )
    .exec()
    .expect("fixtures");

    load_addon_late_signs(
        &lua,
        "https://example.test",
        "token123",
        // The bot wraps rows onto new lines at 120 columns; that whitespace
        // must stay valid Lua after the late splice.
        "{__mapid=\"m\",\n[1]=makeSignRow(\"LATE-INSERT-SIGN-TEXT\"),\n[2]=makeSignRow(\"SECOND\")}"
            .to_string(),
        true,
    )
    .expect("addon loads");

    let state: String = lua
        .load(
            r#"
            local part = _find("SignBoard")
            if not part then return "no sign part" end
            local gui = part:FindFirstChild("SurfaceGui")
            if not gui then return "no surface gui" end
            local label = gui:FindFirstChild("Label")
            if not label then return "no label" end
            return tostring(label.Text) .. "|" .. tostring(label.Size.XO) ..
                "|" .. tostring(label.TextTransparency) .. "|" .. tostring(_made_parts)
            "#,
        )
        .eval()
        .expect("sign inspection");
    assert_eq!(state, "LATE-INSERT-SIGN-TEXT|1|0|2", "startup sign was wrong: {state}");
}

#[test]
fn without_embedded_text_the_loader_keeps_gui_shapes_and_hides_labels() {
    let lua = sandbox().expect("sandbox");
    lua.load(SIGN_ROW_FIXTURE).exec().expect("sign fixture");
    lua.load(
        r#"
        MOCK_MANIFEST = { schema = 1, id = "signs", name = "Workspace", total = 1, origin = { 0, 0, 0 } }
        MOCK_BATCHES = {
            [0] = {
                schema = 1, id = "signs", start = 0, next = 1, done = true,
                items = { makeSignRow("HIDDEN-SIGN-TEXT") },
                groups = {}
            }
        }
        "#,
    )
    .exec()
    .expect("fixtures");

    load_addon(&lua, "https://example.test", "token123", "{}", true).expect("addon loads");
    let before: usize = lua.load("return _made_parts").eval().expect("startup count");
    assert_eq!(before, 0, "an empty SIGNS table must not build signs at startup");

    lua.load(
        r#"
        local host = { UserId = 1, Name = "Host" }
        _fire("chatted", { Value = { host, "!mapload" } })
        return _drain()
        "#,
    )
    .eval::<usize>()
    .expect("load run");

    let state: String = lua
        .load(
            r#"
            local part = _find("SignBoard")
            if not part then return "no sign part" end
            local gui = part:FindFirstChild("SurfaceGui")
            if not gui then return "no surface gui" end
            local label = gui:FindFirstChild("Label")
            if not label then return "no label" end
            return tostring(label.Text) .. "|" .. tostring(label.Size.XO) ..
                "|" .. tostring(label.ClassName)
            "#,
        )
        .eval()
        .expect("sign inspection");
    assert_eq!(state, "nil|1|Frame", "sign GUI was lost or a text label remains: {state}");
}

#[test]
fn lights_keep_their_converted_values_and_generated_addon_has_no_light_scale() {
    // The delivered addon must not carry a global multiplier: removing the
    // desktop brightness selector also removed the marker it rewrote.
    let addon = lua_obfuscate::build_addon(
        loader_sim::TEMPLATE,
        "https://example.test",
        "token",
        "{}",
        false,
    )
    .expect("build addon");
    assert!(
        !addon.contains("LIGHT_SCALE"),
        "a global light multiplier survived into the generated addon"
    );

    let lua = sandbox().expect("sandbox");
    lua.load(
        r#"
        MOCK_MANIFEST = { schema = 1, id = "lights", name = "Workspace", total = 1, origin = { 0, 0, 0 } }
        MOCK_BATCHES = { [0] = {
          schema = 1, id = "lights", start = 0, next = 1, done = true, groups = {}, items = { {
            "Lamppost", "Part",
            { 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1 },
            { 1, 1, 1 }, { 1, 1, 1 }, "Plastic", 0, 0, true, true,
            "Block", false, {}, 0,
            {
              { "SpotLight", "Warm", { 1, 0.5, 0.25 }, 1.25, 12, true, true, 45, "Top" },
              { "PointLight", "Cold", { 0.1, 0.2, 0.9 }, 7.75, 3.5, false, false },
              { "SurfaceLight", "Side", { 0, 1, 0 }, 0.3, 20, true, true, 60, "Front" }
            }, 0, {}
          } }
        } }
        "#,
    )
    .exec()
    .expect("fixtures");
    load_addon(&lua, "https://example.test", "token", "{}", true).expect("load addon");
    lua.load(r#"_command("map", "Host"); _drain()"#)
        .exec()
        .expect("load run");

    let actual: String = lua
        .load(
            r#"
            local part = _find("Lamppost")
            local function show(name)
              local l = part:FindFirstChild(name)
              if not l then return name .. "=missing" end
              return table.concat({
                name,
                l.ClassName,
                string.format("%.6f", l.Brightness),
                string.format("%.6f", l.Range),
                string.format("%.6f", l.Color.R),
                string.format("%.6f", l.Color.G),
                string.format("%.6f", l.Color.B),
                tostring(l.Shadows), tostring(l.Enabled),
                tostring(l.Angle), tostring(l.Face)
              }, "|")
            end
            return table.concat({show("Warm"), show("Cold"), show("Side")}, ";")
            "#,
        )
        .eval()
        .expect("light inspection");
    assert_eq!(
        actual,
        concat!(
            "Warm|SpotLight|1.250000|12.000000|1.000000|0.500000|0.250000|true|true|45|Top;",
            "Cold|PointLight|7.750000|3.500000|0.100000|0.200000|0.900000|false|false|nil|nil;",
            "Side|SurfaceLight|0.300000|20.000000|0.000000|1.000000|0.000000|true|true|60|Front"
        ),
        "light values were rescaled or lost"
    );
}

#[test]
fn startup_signs_are_parented_through_the_sandbox_f_helper() {
    // SCP:RP forbids parenting a new Instance straight to Workspace; the
    // documented way to put it in the map is f(instance). Startup signs must
    // use it or their TextLabels never render in a live server.
    let lua = sandbox().expect("sandbox");
    lua.load(SIGN_ROW_FIXTURE).exec().expect("sign fixture");
    lua.load(
        r#"
        MOCK_MANIFEST = { schema = 1, id = "signs", name = "Workspace", total = 1, origin = { 0, 0, 0 } }
        MOCK_BATCHES = {}
        f_parented_parts = {}
        local realF = f
        f = function(v)
          if type(v) == "table" and rawget(v, "_class") == "Part" then
            f_parented_parts[#f_parented_parts + 1] = v
          end
          return realF(v)
        end
        "#,
    )
    .exec()
    .expect("fixtures");

    load_addon(
        &lua,
        "https://example.test",
        "token123",
        r#"{[1]=makeSignRow("EXIT-SIGN-TEXT")}"#,
        true,
    )
    .expect("addon loads");

    let found: bool = lua
        .load(
            r#"
            for _, obj in ipairs(f_parented_parts) do
              local gui = obj:FindFirstChild("SurfaceGui")
              local label = gui and gui:FindFirstChild("Label")
              if label and label.Text == "EXIT-SIGN-TEXT" then return true end
            end
            return false
            "#,
        )
        .eval()
        .expect("inspection");
    assert!(found, "startup sign was not parented through f()");
}

#[test]
fn diagnose_reports_only_the_response_key_count() {
    let lua = sandbox().expect("sandbox");
    lua.load(
        r#"
        local realHttp = http
        http = function(url, ...)
          if string.find(url, "/v1/manifest", 1, true) then
            return { Success = true, StatusCode = 200, Body = {
              ["SECRET-KEY-https://secret.example/token=abc"] = { error = "private-key-value" }
            } }
          end
          return realHttp(url, ...)
        end
        "#,
    )
    .exec()
    .expect("secret response fixture");
    load_addon(&lua, "https://secret.example", "secret-token", "{}", true).expect("addon loads");

    let (ok, report): (bool, String) = lua
        .load(
            r#"
            local ok, err = pcall(_command, "map", "Host", "diagnose")
            return ok, tostring(err)
            "#,
        )
        .eval()
        .expect("diagnose report");
    assert!(!ok, "diagnose did not report through an error");
    for secret in [
        "SECRET-KEY",
        "https://secret.example",
        "token=abc",
        "private-key-value",
        "secret-token",
    ] {
        assert!(!report.contains(secret), "{secret} leaked into diagnose: {report}");
    }
    // The mock response has Success/StatusCode/Body; keys are counted, never
    // concatenated. `d` is the spelled digit 3.
    assert!(report.contains("keys=d"), "key count missing from diagnose: {report}");
    assert!(!report.chars().any(|c| c.is_ascii_digit()), "digits leaked: {report}");
}

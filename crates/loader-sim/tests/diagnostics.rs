use loader_sim::{load_addon, sandbox};

#[test]
fn host_diagnostics_are_explicit_and_do_not_leak() {
    let lua = sandbox().unwrap();
    lua.load(r#"
      MOCK_MANIFEST={schema=1,id="diag",name="Workspace",total=1,origin={0,0,0}}
      MOCK_BATCHES={[0]={schema=1,id="diag",start=0,next=1,done=true,groups={},items={{
        "Part","Part",{0,0,0,1,0,0,0,1,0,0,0,1},{1,1,1},{1,1,1},
        "Plastic",0,0,true,true,"Block",false,{},0,
        {{"PointLight","Light",{0.12345,0,0},1,8,false,true}},0,{}
      }}}}
      local old = Color3.new
      Color3.new = function(r,g,b)
        if r == 0.12345 then error("secret-token /private/path https://secret.example",0) end
        return old(r,g,b)
      end
    "#).exec().unwrap();
    load_addon(&lua, "https://secret.example", "secret-token", "{}", true).unwrap();
    lua.load(r#"_command("map","Host"); _drain()"#).exec().unwrap();
    assert_eq!(lua.load("return #_notices").eval::<usize>().unwrap(), 0);
    lua.load(r#"_command("map","Host","status"); _drain()"#).exec().unwrap();
    assert_eq!(lua.load("return _notices[1]").eval::<String>().unwrap(), "100");
    let (ok, report): (bool, String) = lua.load(r#"
      local ok, err = pcall(_command, "mapdebug", "Host")
      return ok, tostring(err)
    "#).eval().unwrap();
    assert!(!ok);
    assert!(report.contains("failed b cause b"), "{report}");
    assert!(!report.chars().any(|c| c.is_ascii_digit()));
    for secret in ["secret-token", "/private/path", "https://secret.example"] {
        assert!(!report.contains(secret));
    }
}

#[test]
fn fatal_data_and_server_errors_are_not_counted_as_failed_parts() {
    // Missing page: a data error aborts the run without touching the cursor.
    let lua = sandbox().unwrap();
    lua.load(r#"
      MOCK_MANIFEST={schema=1,id="fatal",name="Workspace",total=1,origin={0,0,0}}
      MOCK_BATCHES={}
    "#).exec().unwrap();
    load_addon(&lua, "https://example.test", "token", "{}", true).unwrap();
    lua.load(r#"local host={UserId=1,Name="Host"} _fire("chatted",{Value={host,"!mapload"}}) return _drain()"#).exec().unwrap();
    let (lost_page_ok, lost_page): (bool, String) = lua.load(r#"
      local ok, err = pcall(_command, "mapdebug", "Host")
      return ok, tostring(err)
    "#).eval().unwrap();
    assert!(!lost_page_ok);
    assert!(lost_page.contains("parts a of b"), "cursor advanced on a fatal page error: {lost_page}");
    assert!(lost_page.contains("parts failed a cause a"), "data error counted as a part failure: {lost_page}");

    // Server/network failure: the batch endpoint returns 503 and retries are
    // exhausted. Still fatal, still no part failures counted.
    let lua2 = sandbox().unwrap();
    lua2.load(r#"
      MOCK_MANIFEST={schema=1,id="down",name="Workspace",total=1,origin={0,0,0}}
      MOCK_BATCHES={[0]={schema=1,id="down",start=0,next=1,done=true,groups={},items={
        "Part","Part",{0,0,0,1,0,0,0,1,0,0,0,1},{1,1,1},{1,1,1},
        "Plastic",0,0,true,true,"Block",false,{},0,{},0
      }}}
      local realHttp = http
      http = function(url, ...)
        if string.find(url, "/v1/batch", 1, true) then
          return { Success = false, StatusCode = 503, Body = { error = "down" } }
        end
        return realHttp(url, ...)
      end
    "#).exec().unwrap();
    load_addon(&lua2, "https://example.test", "token", "{}", true).unwrap();
    lua2.load(r#"local host={UserId=1,Name="Host"} _fire("chatted",{Value={host,"!mapload"}}) return _drain()"#).exec().unwrap();
    let found: bool = lua2.load(r#"return _find("Part") ~= nil"#).eval().unwrap();
    assert!(!found, "a part was built from a failed batch");
    let (down_ok, down): (bool, String) = lua2.load(r#"
      local ok, err = pcall(_command, "mapdebug", "Host")
      return ok, tostring(err)
    "#).eval().unwrap();
    assert!(!down_ok);
    assert!(down.contains("code h"), "503 was not reported as the fatal code: {down}");
    assert!(down.contains("parts failed a cause a"), "server error counted as a part failure: {down}");
}

#[test]
fn local_addon_uses_original_light_brightness() {
    let lua = sandbox().unwrap();
    lua.load(r#"
      MOCK_MANIFEST={schema=1,id="light",name="Workspace",total=1,origin={0,0,0}}
      MOCK_BATCHES={[0]={schema=1,id="light",start=0,next=1,done=true,groups={},items={{
        "LitPart","Part",{0,0,0,1,0,0,0,1,0,0,0,1},{1,1,1},{1,1,1},
        "Plastic",0,0,true,true,"Block",false,{},0,
        {{"PointLight","Lamp",{1,1,1},2,8,false,true}},0,{}
      }}}}
    "#).exec().unwrap();
    load_addon(&lua, "https://example.test", "token", "{}", true).unwrap();
    lua.load(r#"_command("map","Host"); _drain()"#).exec().unwrap();
    let brightness: f64 = lua.load(r#"return _find("LitPart"):FindFirstChild("Lamp").Brightness"#).eval().unwrap();
    assert!((brightness - 2.0).abs() < 1e-9, "brightness was multiplied: {brightness}");
}

#[test]
fn no_text_import_never_constructs_text_bearing_gui_classes() {
    let lua = sandbox().unwrap();
    lua.load(r#"
      local function element(class, name)
        local d = {class == "ImageLabel" and "" or "TEXT", {1,1,1}, 14, false, false,
          "Center", "Center", {"Arial","Normal","Normal"}, 0, {1,1,1}, 0,
          false, 0, {0,0,0}}
        return {class,name,{0,1,0,1},{0,0,0,0},{0,0},0,{1,1,1},0,{1,1,1},0,1,false,false,d,{}}
      end
      MOCK_MANIFEST={schema=1,id="textfree",name="Workspace",total=1,origin={0,0,0}}
      MOCK_BATCHES={[0]={schema=1,id="textfree",start=0,next=1,done=true,groups={},items={{
        "Board","Part",{0,0,0,1,0,0,0,1,0,0,0,1},{1,1,1},{1,1,1},
        "Plastic",0,0,true,true,"Block",false,{},0,{},0,
        {{"SurfaceGui","Front","FixedSize",{800,600},50,1,1,false,0,true,
          {element("TextLabel","Label"),element("TextButton","Button")}}}
      }}}}
      local old = Instance.new
      text_classes_created = 0
      text_constructors = {}
      Instance.new = function(class, parent)
        if class == "TextLabel" or class == "TextButton" then
          text_classes_created = text_classes_created + 1
          text_constructors[class] = (text_constructors[class] or 0) + 1
        end
        return old(class, parent)
      end
    "#).exec().unwrap();
    load_addon(&lua, "https://example.test", "token", "{}", true).unwrap();
    lua.load(r#"_command("map","Host"); _drain()"#).exec().unwrap();
    let (count, classes): (usize, String) = lua.load(r#"
      local board=_find("Board"); local gui=board:FindFirstChild("SurfaceGui")
      if not board or not gui then return text_classes_created, tostring(text_constructors.TextLabel) .. ":" .. tostring(text_constructors.TextButton) .. "\n" .. _dump() .. "\n" .. table.concat(_errors,"\n") end
      local label=gui:FindFirstChild("Label"); local button=gui:FindFirstChild("Button")
      if not label or not button then return text_classes_created, _dump() .. "\n" .. table.concat(_errors,"\n") end
      local trace = {}
      for k,v in pairs(text_constructors) do trace[#trace+1]=k..":"..tostring(v) end
      if button.ClassName ~= "Frame" then return text_classes_created, table.concat(trace,",") .. "\n" .. _dump() .. "\n" .. table.concat(_errors,"\n") end
      return text_classes_created, label.ClassName .. "," .. button.ClassName
    "#).eval().unwrap();
    assert_eq!(classes, "Frame,Frame", "GUI: {classes}");
    assert_eq!(count, 0);
    assert_eq!(classes, "Frame,Frame");
}

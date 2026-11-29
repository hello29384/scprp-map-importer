-- Minimal mock of the SCP:RP addon sandbox. Not Roblox: enough to exercise
-- the generated loader's control flow and page/part handling in CI.

local function kind(t, k) rawset(t, "_kind", k); return t end
local function vector(kind_name, x, y, z)
  local v = kind({ x = x or 0, y = y or 0, z = z or 0 }, kind_name)
  return setmetatable(v, {
    __add = function(a, b) return vector(kind_name, a.x + b.x, a.y + b.y, a.z + b.z) end,
    __sub = function(a, b) return vector(kind_name, a.x - b.x, a.y - b.y, a.z - b.z) end,
  })
end

Vector3 = { new = function(x, y, z) return vector("Vector3", x, y, z) end }
Vector2 = { new = function(x, y) return kind({ x = x or 0, y = y or 0 }, "Vector2") end }
Color3 = { new = function(r, g, b) return kind({ R = r or 0, G = g or 0, B = b or 0 }, "Color3") end }
UDim = { new = function(s, o) return kind({ Scale = s or 0, Offset = o or 0 }, "UDim") end }
UDim2 = { new = function(xs, xo, ys, yo) return kind({ XS = xs or 0, XO = xo or 0, YS = ys or 0, YO = yo or 0 }, "UDim2") end }
Font = { new = function(family, weight, style) return kind({ Family = family, Weight = weight, Style = style }, "Font") end }

local function matrix_mul(a, b)
  local out = {}
  for r = 0, 2 do
    for c = 0, 2 do
      out[1 + r * 3 + c] = a[1 + r * 3] * b[1 + c]
        + a[2 + r * 3] * b[4 + c]
        + a[3 + r * 3] * b[7 + c]
    end
  end
  return out
end

local function matrix_apply(m, v)
  return Vector3.new(
    m[1] * v.x + m[2] * v.y + m[3] * v.z,
    m[4] * v.x + m[5] * v.y + m[6] * v.z,
    m[7] * v.x + m[8] * v.y + m[9] * v.z
  )
end

local CFrame = {}
CFrame.__index = function(self, key)
  if key == "Position" or key == "p" then return rawget(self, "_p") end
  if key == "X" then return rawget(self, "_p").x end
  if key == "Y" then return rawget(self, "_p").y end
  if key == "Z" then return rawget(self, "_p").z end
  return CFrame[key]
end
CFrame.__mul = function(a, b)
  local p = a._p + matrix_apply(a._m, b._p)
  return setmetatable({ _kind = "CFrame", _p = p, _m = matrix_mul(a._m, b._m) }, CFrame)
end
local function cframe(p, m)
  return setmetatable({ _kind = "CFrame", _p = p, _m = m or { 1, 0, 0, 0, 1, 0, 0, 0, 1 } }, CFrame)
end
CFrame.new = function(...)
  local a = { ... }
  if #a == 1 and type(a[1]) == "table" and a[1]._kind == "Vector3" then
    return cframe(a[1])
  end
  if #a >= 12 then
    return cframe(Vector3.new(a[1], a[2], a[3]), { a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12] })
  end
  return cframe(Vector3.new(a[1] or 0, a[2] or 0, a[3] or 0))
end
CFrame.fromEulerAnglesXYZ = function() return cframe(Vector3.new()) end
_G.CFrame = CFrame

local enum_cache = {}
Enum = setmetatable({}, {
  __index = function(_, category)
    local c = enum_cache[category]
    if not c then
      c = setmetatable({}, { __index = function(_, key) return key end })
      enum_cache[category] = c
    end
    return c
  end,
})

local instance_mt = {}
instance_mt.__index = function(self, key)
  if key == "ClassName" then return rawget(self, "_class") end
  -- Name and Text live in hidden raw keys. __newindex only fires when the
  -- *raw* key is absent, so never store them under their public names: a
  -- second assignment (Pending_N -> Part_N on a live resume) must be seen too.
  if key == "Name" then return rawget(self, "_name") or rawget(self, "_class") end
  if key == "Text" then return rawget(self, "_text") end
  if key == "Size" then return rawget(self, "_size") end
  if key == "CFrame" then return rawget(self, "_cframe") end
  if key == "Parent" then return rawget(self, "_parent") end
  if key == "GetChildren" then
    return function(me)
      local out = {}
      for i, child in ipairs(rawget(me, "_children")) do out[i] = child end
      return out
    end
  end
  if key == "FindFirstChild" then
    return function(me, name, recursive)
      for _, child in ipairs(rawget(me, "_children")) do
        if child.Name == name then return child end
      end
      if recursive then
        for _, child in ipairs(rawget(me, "_children")) do
          local found = child:FindFirstChild(name, true)
          if found then return found end
        end
      end
      return nil
    end
  end
  if key == "Destroy" then
    return function(me)
      -- Roblox raises for a non-instance target (`"x":Destroy()`); the mock
      -- must too, or a ref with a corrupted Value silently "clears".
      if type(me) ~= "table" then error("Destroy called on a non-instance", 0) end
      local parent = rawget(me, "_parent")
      if parent then
        local children = rawget(parent, "_children")
        for i = #children, 1, -1 do
          if children[i] == me then table.remove(children, i) end
        end
      end
      rawset(me, "_parent", nil)
      -- Destroying a child removes it from _children, so iterate a copy:
      -- mutating the table ipairs walks would skip every other child.
      local children = {}
      for i, child in ipairs(rawget(me, "_children")) do children[i] = child end
      for _, child in ipairs(children) do child:Destroy() end
    end
  end
  return rawget(self, key)
end
instance_mt.__newindex = function(self, key, value)
  if key == "Parent" then
    local old = rawget(self, "_parent")
    if old then
      local children = rawget(old, "_children")
      for i = #children, 1, -1 do
        if children[i] == self then table.remove(children, i) end
      end
    end
    rawset(self, "_parent", value)
    if value then table.insert(rawget(value, "_children"), self) end
    return
  end
  if key == "Name" then
    table.insert(_name_writes, tostring(value))
    rawset(self, "_name", value)
    return
  end
  if key == "Text" then
    table.insert(_text_writes, tostring(value))
    rawset(self, "_text", value)
    return
  end
  if key == "Size" then
    -- Size is reassigned as the bar grows, so it must never be a raw public
    -- key either: every write has to reach this metamethod.
    if rawget(self, "_name") == "HTTPMAP_PROGRESS_FILL_V1" then
      table.insert(_progress_widths, value.x)
    end
    rawset(self, "_size", value)
    return
  end
  if key == "CFrame" then
    -- The checkpoint CFrame carries fatal codes; HTTPMAP_PROGRESS_V1's X is
    -- the committed row cursor. Record both so tests can see exact writes.
    if value and value.Position then
      local p = value.Position
      if rawget(self, "_name") == "HTTPMAP_CHECKPOINT" then
        table.insert(_progress_markers, {p.x, p.y, p.z})
      elseif rawget(self, "_name") == "HTTPMAP_PROGRESS_V1" then
        table.insert(_resume_markers, {p.x, p.y, p.z})
      elseif rawget(self, "_name") == "HTTPMAP_ORIGIN_V1" then
        _origin_marker = {p.x, p.y, p.z}
      end
    end
    rawset(self, "_cframe", value)
    return
  end
  -- Value objects (ObjectValue/NumberValue/BoolValue/StringValue): keep the
  -- assignment as a raw field so `rawget` and `type(obj.Value)` see the value
  -- that was set, exactly as Roblox's property read would.
  if key == "Value" then rawset(self, "Value", value); return end
  rawset(self, key, value)
end

Instance = {}
function Instance.new(class, parent)
  -- Set by tests to simulate a sandbox that does not expose NumberValue or
  -- BoolValue: the addon's startup probe must then choose named legacy refs.
  if _force_no_value_classes and (class == "NumberValue" or class == "BoolValue") then
    error("unsupported value class " .. class)
  end
  local object = setmetatable({
    _class = class,
    _children = {},
  }, instance_mt)
  if class == "Part" then _made_parts = _made_parts + 1 end
  if parent then object.Parent = parent end
  return object
end

workspace = Instance.new("Workspace")
_made_parts = 0
_name_writes = {}
_text_writes = {}
_progress_widths = {}
_progress_markers = {}
_resume_markers = {}
_origin_marker = nil
_force_no_value_classes = false
_notices = {}
_events = {}
_queue = {}
_clock = 0

function f(value)
  if type(value) == "string" then return workspace:FindFirstChild(value, true) end
  if type(value) == "table" and rawget(value, "_class") then
    if not rawget(value, "_parent") then value.Parent = workspace end
    return true
  end
  return false
end

function sideinfo(_, message) table.insert(_notices, message) end
function getHost() return 1, "Host" end
-- Tests move the player by setting _MOCK_PLAYER_POSITION = {x, y, z}.
function getPlayerPosition()
  if _MOCK_PLAYER_POSITION then
    return Vector3.new(_MOCK_PLAYER_POSITION[1], _MOCK_PLAYER_POSITION[2], _MOCK_PLAYER_POSITION[3])
  end
  return Vector3.new(0, 8, 0)
end
function setPlayerPosition(_, p) _player_position = p end
function jsonDecode(value) return value end

function event(name, handler) _events[name] = handler end

_addon_commands = {}
function registerAddonCommand(id, title, callback)
  if type(id) == "table" then return end
  if type(callback) ~= "function" then return end
  _addon_commands[id] = {title = title, callback = callback}
end
function _command(id, player, ...)
  local command = _addon_commands[id]
  if not command then error("no addon command " .. id) end
  return command.callback(player, ...)
end
function _addon_command_ids()
  local ids = {}
  for id in pairs(_addon_commands) do ids[#ids + 1] = id end
  table.sort(ids)
  return ids
end

function _fire(name, arg)
  local handler = _events[name]
  if not handler then error("no event handler for " .. name) end
  return handler(arg)
end

function _find(name)
  return workspace:FindFirstChild(name, true)
end

local function dump(instance, depth)
  local out = string.rep(" ", depth) .. tostring(instance.Name) .. "[" .. tostring(instance.ClassName) .. "]"
  for _, child in ipairs(instance:GetChildren()) do
    out = out .. "\n" .. dump(child, depth + 1)
  end
  return out
end
function _dump() return dump(workspace, 0) end

function _drain()
  local ran = 0
  while #_queue > 0 do
    local job = table.remove(_queue, 1)
    ran = ran + 1
    if ran > 100000 then error("task queue did not settle") end
    job[1](table.unpack(job[2]))
  end
  return ran
end

_errors = {}
local real_pcall = pcall
pcall = function(fn, ...)
  local ok, err = real_pcall(fn, ...)
  if not ok then
    local text = tostring(err)
    if debug and debug.traceback then text = text .. "\n" .. debug.traceback("", 2) end
    table.insert(_errors, text)
  end
  return ok, err
end

task = {
  spawn = function(fn, ...) table.insert(_queue, { fn, { ... } }) end,
  wait = function(_) _clock = _clock + 0.01 end,
}
function tick() _clock = _clock + 0.01; return _clock end

local function response(body)
  return { Success = true, StatusCode = 200, Body = body }
end
function http(url)
  local start = tonumber(string.match(url, "start=(%d+)"))
  if string.find(url, "/v1/manifest", 1, true) then
    if not MOCK_MANIFEST then return { Success = false, StatusCode = 404, Body = { error = "Unknown endpoint" } } end
    return response(MOCK_MANIFEST)
  end
  if string.find(url, "/v1/batch", 1, true) then
    local page = MOCK_BATCHES and MOCK_BATCHES[start or 0]
    if not page then return { Success = false, StatusCode = 404, Body = { error = "Unknown endpoint" } } end
    return response(page)
  end
  return { Success = false, StatusCode = 404, Body = { error = "Unknown endpoint" } }
end

function typeof(value)
  if type(value) == "table" then
    if rawget(value, "_class") then return "Instance" end
    if rawget(value, "_kind") then return rawget(value, "_kind") end
  end
  return type(value)
end

unpack = table.unpack

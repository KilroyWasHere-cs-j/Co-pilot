-- =============================================================================
-- copilot_export.lua  -  DCS side of the C-130J co-pilot
--
-- WHAT IT DOES
--   OUT (DCS -> co-pilot, UDP 127.0.0.1:7777, one JSON object, 4 Hz):
--     * flight data (altitude, speed, attitude ...) and position/ground speed
--     * cockpit switch positions (the ARGS table below)
--     * every 2 s: the mission route (waypoint positions + active waypoint)
--     * every 0.5 s: the raw on-screen text of selected indicators (CNI-MU screen, overhead
--       digital gauges) via list_indication()   -- which indicators is chosen by the co-pilot
--   IN  (co-pilot -> DCS, UDP 127.0.0.1:7778, plain text lines):
--       press <device> <command>   press and release one cockpit button (queued, paced)
--       act <device> <command> <value> [<release command> <value>]   set a switch, or press with a value
--       ind <id,id,...>            which indicator ids to read back
--
-- INSTALL
--   1. Copy this file to   %USERPROFILE%\Saved Games\DCS\Scripts\
--   2. Add this line to the END of   Saved Games\DCS\Scripts\Export.lua
--        dofile(lfs.writedir().."Scripts\\copilot_export.lua")
--   (We deliberately do NOT replace Export.lua: you may have other export scripts.)
--
-- HOW IT HOOKS IN
--   DCS calls a global function named LuaExportAfterNextFrame() after every rendered
--   frame. Several scripts may want that hook, so we save whatever function was already
--   installed (`prev_next`) and call it first, then do our work.
--
-- EVERYTHING BELOW IS WRITTEN DEFENSIVELY: each DCS API call is wrapped in pcall so a
-- missing function or an unexpected value can never break the sim's export loop.
-- UNVERIFIED IN A LIVE SESSION: list_indication output, LoGetRoute field names, and
-- performClickableAction from the export environment. See docs/TECHNICAL.md section 12.
-- =============================================================================

-- LuaSocket ships with DCS but is only on the search path once some script adds it; add it ourselves so
-- we do not depend on another export script having run first.
package.path  = package.path  .. ";.\\LuaSocket\\?.lua"
package.cpath = package.cpath .. ";.\\LuaSocket\\?.dll"
local socket = require("socket")

-- OUT socket. UDP is "fire and forget": if the co-pilot isn't running, packets are
-- silently dropped and DCS is not affected.
local udp = socket.udp()
udp:settimeout(0)                      -- never block the sim waiting on the network
udp:setpeername("127.0.0.1", 7777)     -- must match the address in src/main.rs

-- IN socket: commands from the co-pilot. Non-blocking; if the port is taken we just
-- run without it (telemetry still works).
local cmd_sock = socket.udp()
cmd_sock:settimeout(0)
local cmd_ok = pcall(function() assert(cmd_sock:setsockname("127.0.0.1", 7778)) end)

-- -----------------------------------------------------------------------------
-- Cockpit arguments: name -> argument number.
--
-- Every animated cockpit part (switch, lever, gauge needle) has a numbered
-- "argument" whose value is its position, usually 0..1 (or -1..1 for 3-way switches).
-- The numbers below come from the module's own definitions:
--   <DCS>/Mods/aircraft/C130J/Cockpit/Scripts/clickabledata.lua
--
-- Value meanings (from the module's Input/*/default.lua key bindings):
--   engine control switch (eng1..4): MOTOR -0.33, STOP 0.0, RUN 0.5, START 1.0
--   gear lever:                      DOWN 0.0, UP 1.0
--   landing lights:                  OFF 0, ON 1
--   apu_bleed (arg 355):             UNVERIFIED - it is a push button, so the value may be momentary
--   nacelle shutoff valve:           INFERRED CLOSE -1 / AUTO 0 / OPEN 1  (verify with
--                                    `cargo run -- watch`)
--   flap_lever: 0..1 continuous; percent mapping not yet calibrated
--
-- To export another control: find its element in clickabledata.lua, take the
-- arg number (the number in the element name, e.g. "PNT_ENGSTART_1_310" -> 310),
-- add a line here, then use  cockpit.<name>  in a checklist `auto` rule.
-- -----------------------------------------------------------------------------
local ARGS = {
  eng1 = 310, eng2 = 311, eng3 = 312, eng4 = 313,
  nacelle1 = 390, nacelle2 = 391, nacelle3 = 392, nacelle4 = 393,
  apu_bleed = 355, gear_lever = 126, flap_lever = 16, parking_brake = 29,
  landing_left = 32, landing_right = 33, taxi_lights = 34,
  battery = 371, ext_power = 467,
  ap_engage = 52,
  gen1 = 341, gen2 = 342, gen3 = 343, gen4 = 344,
}

local prev_next = LuaExportAfterNextFrame  -- whatever hook existed before us (may be nil)
local last = 0                              -- sim time of our last transmission
local last_ind = -10                        -- ... of the last indicator read
local last_route = -10                      -- ... of the last route read

-- Co-pilot-controlled state
local watch_ids = {}                        -- indicator ids to read (set by the "ind" command)
local queue = {}                            -- pending actions {dev, cmd, value, release cmd, release value}
local active = nil                          -- the action currently held {dev, ucmd, uval, t}
local gap_until = 0                         -- earliest sim time the next press may start
local PRESS_TIME = 0.08                     -- seconds a key is held
local PRESS_GAP = 0.08                      -- seconds between keys

-- JSON string literal. Control characters become spaces so list_indication's multi-line
-- text can never produce invalid JSON.
local function jstr(s)
  s = tostring(s)
  s = s:gsub('[%c"\\]', function(c)
    if c == '"' then return '\\"' elseif c == '\\' then return '\\\\' elseif c == '\n' then return '\\n' end
    return ' '
  end)
  return '"' .. s .. '"'
end

local act_error                             -- why the last click failed, if it did

-- Presses/releases one clickable cockpit part. Two call styles exist in the wild, so try
-- the per-device form first and fall back to the main-panel form.
local function perform(dev, cmd, val)
  local ok, err = pcall(function() GetDevice(dev):performClickableAction(cmd, val) end)
  if not ok then ok = pcall(function() GetDevice(0):performClickableAction(dev, cmd, val) end) end
  act_error = not ok and tostring(err) or nil   -- reported in telemetry
end

-- Parses one line from the co-pilot.
local function handle_line(line)
  local d, c = line:match("^press%s+(%d+)%s+(%d+)")
  if d then
    if #queue < 200 then queue[#queue + 1] = {tonumber(d), tonumber(c), 1, tonumber(c), 0} end   -- cap: never grow without bound
    return
  end
  local ad, ac, av, rest = line:match("^act%s+(%d+)%s+(%d+)%s+(-?[%d%.]+)(.*)$")
  if ad then
    local uc, uv = rest:match("^%s+(%d+)%s+(-?[%d%.]+)")     -- absent for switches that stay put
    if #queue < 200 then queue[#queue + 1] = {tonumber(ad), tonumber(ac), tonumber(av), tonumber(uc), tonumber(uv)} end
    return
  end
  local ids = line:match("^ind%s+([%d,]+)")
  if ids then
    watch_ids = {}
    for n in ids:gmatch("%d+") do watch_ids[#watch_ids + 1] = tonumber(n) end
  end
end

-- Reads all waiting command datagrams.
local function poll_commands()
  if not cmd_ok then return end
  for _ = 1, 20 do                                   -- at most 20 datagrams per frame
    local data = cmd_sock:receive()
    if not data then return end
    for line in data:gmatch("[^\r\n]+") do pcall(handle_line, line) end
  end
end

-- Runs the press queue: hold a key PRESS_TIME, release, wait PRESS_GAP, next key.
-- Paced in simulation time so keys are never dropped by being sent faster than the sim reads them.
local function run_queue(t)
  if active then
    if t - active.t >= PRESS_TIME then
      if active.ucmd then perform(active.dev, active.ucmd, active.uval) end   -- release
      active = nil
      gap_until = t + PRESS_GAP
    end
  elseif #queue > 0 and t >= gap_until then
    local k = table.remove(queue, 1)
    perform(k[1], k[2], k[3])                        -- press / set
    active = {dev = k[1], ucmd = k[4], uval = k[5], t = t}
  end
end

-- ,"cockpit":{"eng1":0.500,...}  or "" if the cockpit isn't available (map screen etc.).
local function cockpit_json()
  local ok, dev = pcall(GetDevice, 0)                -- the "main panel" device owns all cockpit arguments
  if not ok or not dev then return "" end
  local parts = {}
  for name, arg in pairs(ARGS) do
    local ok2, v = pcall(dev.get_argument_value, dev, arg)
    if ok2 and type(v) == "number" then parts[#parts + 1] = string.format('"%s":%.3f', name, v) end
  end
  if #parts == 0 then return "" end
  return ',"cockpit":{' .. table.concat(parts, ",") .. '}'
end

-- -----------------------------------------------------------------------------
-- Engine parameters: the module's own engine display (HDD ENGINE STATUS page, see
-- Cockpit/Scripts/HDD/pages/eng_status.lua) is driven by NAMED PARAMETERS, e.g. "eng_1_ng".
-- get_param_handle(name):get() reads one. The page treats these as real percentages / units
-- (it colours NP yellow/white/red by comparing eng_N_np against 70, 99, 102, 106), so no scaling.
--   ng  gas generator speed %      np  propeller speed %       mgt  measured gas temp (C)
--   ff  fuel flow                  hp  horsepower              oil_temp / oil_qty
-- Sent as "engine":{"ng1":..,"np1":..,...}; checklists use  engine.ng3  etc.
-- UNVERIFIED in a live session: confirm with `cargo run -- dump` while starting an engine.
-- -----------------------------------------------------------------------------
local ENGINE_PARAMS = {
  ng = "eng_%d_ng", np = "eng_%d_np", mgt = "eng_%d_mgt", ff = "eng_%d_ff",
  hp = "eng_%d_hp", oil_temp = "eng_%d_oil_temp", oil_qty = "eng_%d_oil_qty",
}
local handles = {}                          -- cache: creating a handle every frame would be wasteful

local function engine_json()
  if not get_param_handle then return "" end
  local parts = {}
  for key, fmt in pairs(ENGINE_PARAMS) do
    for n = 1, 4 do
      local pname = string.format(fmt, n)
      local ok, v = pcall(function()
        handles[pname] = handles[pname] or get_param_handle(pname)
        return handles[pname]:get()
      end)
      if ok and type(v) == "number" then parts[#parts + 1] = string.format('"%s%d":%.2f', key, n, v) end
    end
  end
  if #parts == 0 then return "" end
  return ',"engine":{' .. table.concat(parts, ",") .. '}'
end

-- ,"ind":{"33":"raw text",...}  raw list_indication() text for each watched indicator.
local ind_turn = 0
local function ind_json()
  if #watch_ids == 0 or not list_indication then return "" end
  local parts, size = {}, 0
  ind_turn = ind_turn + 1
  for k = 0, #watch_ids - 1 do
    -- Start somewhere new each time, so screens left out for size get their turn next.
    local id = watch_ids[(ind_turn + k) % #watch_ids + 1]
    local ok, s = pcall(list_indication, id)
    if ok and type(s) == "string" and #s > 0 then
      local part = string.format('"%d":%s', id, jstr(s))
      -- One UDP packet holds 64 KB; going over would lose the whole packet.
      if size + #part < 55000 then parts[#parts + 1] = part; size = size + #part end
    end
  end
  if #parts == 0 then return "" end
  return ',"ind":{' .. table.concat(parts, ",") .. '}'
end

-- Any plain Lua value as JSON, for data whose shape we don't know yet. Depth-limited, and NaN/infinity
-- become null: either would make the whole packet unreadable.
local function jany(v, depth)
  local kind = type(v)
  if kind == "number" then
    if v ~= v or v == math.huge or v == -math.huge then return "null" end
    return string.format("%.6g", v)
  end
  if kind == "boolean" then return tostring(v) end
  if kind == "string" then return jstr(v) end
  if kind ~= "table" or depth > 4 then return "null" end
  local parts = {}
  for k, x in pairs(v) do
    if #parts >= 64 then break end
    parts[#parts + 1] = jstr(tostring(k)) .. ":" .. jany(x, depth + 1)
  end
  return "{" .. table.concat(parts, ",") .. "}"
end

-- Threat warning data: DCS's radar warning export and the countermeasure counts. "sensor_export" is
-- false when the server forbids it. What the C-130J actually fills in is not yet known.
local function threat_json()
  local function get(fn)
    if not fn then return "null" end
    local ok, v = pcall(fn)
    return ok and jany(v, 0) or "null"
  end
  return ',"tws":' .. get(LoGetTWSInfo) .. ',"snares":' .. get(LoGetSnares) .. ',"sensor_export":' .. get(LoIsSensorExportAllowed)
end

-- ,"route":{"goto":3,"pts":[[x,z],...]}  the mission route. World coordinates are metres,
-- x = north, z = east. LoGetRoute's exact field names vary, so accept the common shapes.
local function route_json()
  if not LoGetRoute then return "" end
  local ok, r = pcall(LoGetRoute)
  if not ok or type(r) ~= "table" then return ',"route_debug":' .. jstr("LoGetRoute gave: " .. tostring(r)) end
  local list = r.route or r
  local pts = {}
  for _, p in ipairs(list) do
    local w = p.world_point or p
    if type(w) == "table" and w.x and (w.z or w.y) then
      pts[#pts + 1] = string.format("[%.1f,%.1f]", w.x, w.z or w.y)
    end
  end
  if #pts == 0 then
    -- No usable waypoints: report what DCS actually returned so `dump` can show why.
    local keys = {}
    for k in pairs(r) do keys[#keys + 1] = tostring(k) end
    return ',"route_debug":' .. jstr("keys: " .. table.concat(keys, " ") .. " / entries: " .. #list)
  end
  local g = r.goto_point and (r.goto_point.this_point_num or r.goto_point.point_num)
  return string.format(',"route":{"goto":%s,"pts":[%s]}', tostring(tonumber(g) or "null"), table.concat(pts, ","))
end

function LuaExportAfterNextFrame()
  if prev_next then prev_next() end        -- keep any other export script working

  local t = LoGetModelTime()

  -- Button presses are paced every frame (not throttled) so key timing stays accurate.
  pcall(poll_commands)
  pcall(run_queue, t)

  -- Throttle telemetry to 4 Hz using simulation time (not frame count), so the rate is
  -- independent of your FPS.
  if t - last < 0.25 then return end
  last = t

  local sd = LoGetSelfData() or {}         -- own-aircraft data: heading/pitch/bank in radians
  local pos = sd.Position or {}            -- world position in metres: x north, z east
  local vok, vel = pcall(LoGetVectorVelocity)
  vel = (vok and type(vel) == "table") and vel or {}
  local gs = math.sqrt((vel.x or 0) ^ 2 + (vel.z or 0) ^ 2)   -- ground speed m/s
  -- Position is omitted (not sent as 0,0) when unavailable, so navigation never computes from a fake origin.
  local posj = pos.x and string.format(',"pos_x":%.1f,"pos_z":%.1f,"gs_ms":%.1f', pos.x, pos.z, gs) or ""

  -- LoGetMechInfo reports gear/flaps for some aircraft; it may return nothing for the C-130J.
  -- We only add the fields when present, because a fake 0 would look like "gear up".
  local mech = LoGetMechInfo and LoGetMechInfo() or nil
  local extra = ""
  if mech and mech.gear  and mech.gear.value  then extra = extra .. string.format(',"gear":%.2f',  mech.gear.value)  end
  if mech and mech.flaps and mech.flaps.value then extra = extra .. string.format(',"flaps":%.2f', mech.flaps.value) end

  -- Slower-changing data is attached only every so often; the co-pilot keeps the last copy.
  local slow = ""
  if t - last_ind >= 0.5 then last_ind = t; slow = slow .. ind_json() end
  if t - last_route >= 2.0 then last_route = t; slow = slow .. route_json() end

  -- Units are SI as DCS provides them: metres, metres/second, radians.
  -- (The assistant converts to feet/knots when it speaks.)
  if act_error then slow = slow .. ',"act_error":' .. jstr(act_error) end

  -- "exporter" tells the co-pilot which version of this script DCS loaded; bump it when commands change.
  local snap = string.format(
    '{"exporter":3,"t":%.1f,"alt_msl_m":%.1f,"alt_agl_m":%.1f,"ias_ms":%.1f,"mach":%.3f,"heading_rad":%.4f,"pitch_rad":%.4f,"bank_rad":%.4f,"vs_ms":%.2f%s%s%s%s%s}',
    t,
    LoGetAltitudeAboveSeaLevel() or 0,
    LoGetAltitudeAboveGroundLevel and LoGetAltitudeAboveGroundLevel() or 0,  -- radar altitude (m)
    LoGetIndicatedAirSpeed() or 0,
    LoGetMachNumber() or 0,
    sd.Heading or 0, sd.Pitch or 0, sd.Bank or 0,
    LoGetVerticalVelocity() or 0,
    posj, extra, cockpit_json(), engine_json(), threat_json() .. slow)

  udp:send(snap)
end

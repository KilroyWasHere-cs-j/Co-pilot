-- =============================================================================
-- copilot_export.lua  -  DCS side of the C-130J co-pilot
--
-- WHAT IT DOES
--   Four times a second, sends one UDP packet containing a JSON object to the
--   co-pilot program at 127.0.0.1:7777. The packet has basic flight data plus the
--   position of selected cockpit switches. The Rust program (src/telemetry.rs)
--   keeps only the newest packet.
--
-- INSTALL
--   1. Copy this file to   %USERPROFILE%\Saved Games\DCS\Scripts\
--   2. Add this line to the END of   Saved Games\DCS\Scripts\Export.lua
--        dofile(lfs.writedir().."Scripts\\copilot_export.lua")
--   (We deliberately do NOT replace Export.lua: you may have other export scripts.)
--
-- HOW IT HOOKS IN
--   DCS calls a global function named LuaExportAfterNextFrame() after every
--   rendered frame. Several scripts may want that hook, so we save whatever
--   function was already installed (`prev_next`) and call it first, then do our work.
-- =============================================================================

-- `socket` is LuaSocket, which ships with DCS. UDP is "fire and forget": if the
-- co-pilot isn't running, packets are silently dropped and DCS is not affected.
local socket = require("socket")
local udp = socket.udp()
udp:settimeout(0)                      -- never block the sim waiting on the network
udp:setpeername("127.0.0.1", 7777)     -- must match the address in src/main.rs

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
  gen1 = 341, gen2 = 342, gen3 = 343, gen4 = 344,
}

local prev_next = LuaExportAfterNextFrame  -- whatever hook existed before us (may be nil)
local last = 0                              -- sim time of our last transmission

-- Builds the  ,"cockpit":{"eng1":0.500,...}  fragment, or "" if the cockpit isn't
-- available (e.g. you are on the map screen or outside the aircraft).
local function cockpit_json()
  -- GetDevice(0) is the "main panel" device that owns all cockpit arguments.
  -- pcall = protected call: any error is caught instead of breaking the sim's export loop.
  local ok, dev = pcall(GetDevice, 0)
  if not ok or not dev then return "" end
  local parts = {}
  for name, arg in pairs(ARGS) do
    local ok2, v = pcall(dev.get_argument_value, dev, arg)
    if ok2 and type(v) == "number" then
      parts[#parts + 1] = string.format('"%s":%.3f', name, v)
    end
  end
  if #parts == 0 then return "" end
  return ',"cockpit":{' .. table.concat(parts, ",") .. '}'
end

function LuaExportAfterNextFrame()
  if prev_next then prev_next() end        -- keep any other export script working

  -- Throttle to 4 Hz using simulation time (not frame count), so the rate is
  -- independent of your FPS.
  local t = LoGetModelTime()
  if t - last < 0.25 then return end
  last = t

  local sd = LoGetSelfData() or {}         -- own-aircraft data: heading/pitch/bank in radians

  -- LoGetMechInfo reports gear/flaps for some aircraft; it may return nothing for
  -- the C-130J. We only add the fields when present, because a fake 0 would look
  -- like "gear up" to the checklist logic. (The cockpit.* values are the reliable ones.)
  local mech = LoGetMechInfo and LoGetMechInfo() or nil
  local extra = ""
  if mech and mech.gear  and mech.gear.value  then extra = extra .. string.format(',"gear":%.2f',  mech.gear.value)  end
  if mech and mech.flaps and mech.flaps.value then extra = extra .. string.format(',"flaps":%.2f', mech.flaps.value) end

  -- Units are SI as DCS provides them: metres, metres/second, radians.
  -- (The assistant converts to feet/knots when it speaks.)
  local snap = string.format(
    '{"t":%.1f,"alt_msl_m":%.1f,"alt_agl_m":%.1f,"ias_ms":%.1f,"mach":%.3f,"heading_rad":%.4f,"pitch_rad":%.4f,"bank_rad":%.4f,"vs_ms":%.2f%s%s}',
    t,
    LoGetAltitudeAboveSeaLevel() or 0,
    LoGetAltitudeAboveGroundLevel and LoGetAltitudeAboveGroundLevel() or 0,  -- radar altitude (m)
    LoGetIndicatedAirSpeed() or 0,
    LoGetMachNumber() or 0,
    sd.Heading or 0, sd.Pitch or 0, sd.Bank or 0,
    LoGetVerticalVelocity() or 0,
    extra, cockpit_json())

  udp:send(snap)
end

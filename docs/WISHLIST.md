# Wishlist

What is **not done yet**. For what exists today see [USER_GUIDE.md](USER_GUIDE.md); for how it's built see
[TECHNICAL.md](TECHNICAL.md).

Legend: `[~]` partly done. **Needs:** what must exist first.

---

## 0. Confirm in the sim first

- [ ] **Sending to the aircraft:** switch clicks, CNI keys, "CNI direct to", autopilot, flaps, pressurization and
  air conditioning. None has been confirmed working yet.
- [ ] **Threat recording:** run `cargo run -- threats` against a radar SAM and an infrared threat.
- [ ] **Callouts in flight**, including the leg, fuel, gear / flap and speed calls.
- [ ] **Calibrate the inferred values:** nacelle shutoff valve (CLOSE / AUTO / OPEN), flap lever to percent,
  APU bleed button.

## 1. Wanted next

- [~] **Autopilot.** Engage, disengage and mode buttons are built. **Left:** set heading, altitude and speed by
  number; read the mode annunciator so a toggle button's state is known.
- [~] **Waypoint stepping.** New legs are announced and "go direct to X" is built. **Left:** move and edit
  waypoints in the CNI-MU.
- [ ] **CARP setup.** Walk CARP INIT 1/5 to 5/5 and the PROG pages (manual p.292-307): enter drop zone, wind and
  load data, read each page back, and stop before EXEC for your OK. **Needs:** `cargo run -- dump` captures of
  those pages.
- [~] **Airdrop run.** A loadmaster countdown is built. **Left:** crosstrack and altitude deviation warnings and a
  post-drop summary. **Needs:** CARP state from the CNI-MU.
- [ ] **Threat calls** ("Missile, eight o'clock"), honouring `mute`. **Needs:** the threat recording above.

## 2. Smaller ideas

- [ ] **Authoritative checklists.** Replace draft items with official wording. **Needs:** your SOP.
- [ ] **More checklists:** hydraulic and bleed air procedures, engine failure on takeoff, APU fire, smoke in the
  cargo bay, go-around.
- [ ] **More auto-checked switches.** Add controls to `ARGS` in `lua/copilot_export.lua`.
- [ ] **Flap-aware landing check.** **Needs:** flap lever calibration.
- [ ] **More callouts:** off the selected altitude, decaying airspeed, approach speed.
- [ ] **Callout memory,** so "why did you say that?" works.
- [ ] **Hands-free checklist flow.** The co-pilot does the items itself and reports.
- [ ] **HOTAS push-to-talk** read directly, without mapping a button to a key.
- [ ] **Faster AI answers:** keep one `claude` process running.
- [ ] **Backend fallback:** CLI to API when one fails.
- [ ] **Status panel** or kneeboard page, useful in VR.
- [ ] **Fuller flight log:** the debrief covers the last landing and skipped items only.
- [ ] **Other aircraft:** make the module-specific parts swappable.

## 3. Housekeeping

- [ ] Trim conversation history on the API backend.
- [ ] Retry on API errors.
- [ ] A key press while a question is being processed is ignored.
- [ ] Replay a recorded flight as an end-to-end test.

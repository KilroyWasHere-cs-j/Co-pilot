# Wishlist

Ideas that are **not built yet**, collected in one place. Roughly ordered by effort within each group.
For what exists today see [USER_GUIDE.md](USER_GUIDE.md); for how it's built see [TECHNICAL.md](TECHNICAL.md).

Legend - **Needs:** what must exist first.

---

## 0. Verification debts (not features, but everything below depends on them)

- [ ] **First live-sim session.** Install the Lua, run `cargo run -- watch`, and confirm every exported value
  moves when you flip the control. Never yet run in DCS.
- [ ] **Calibrate the inferred values:** nacelle shutoff valve (CLOSE / AUTO / OPEN), flap lever -> percent,
  APU bleed button (355, may be momentary), battery / generator / external-power switch polarity, parking brake.
- [ ] **Confirm radar altitude** (`alt_agl_m`) and the gear lever value are actually reported for the C-130J.
- [ ] **Real `claude` login test** of the CLI backend (`claude auth login`), then check flag compatibility and latency.
- [ ] **Exercise voice on hardware:** microphone capture, global push-to-talk key, and spoken replies.

## 1. Easy - data or config only

- [ ] **More checklists.** Done so far: Electrical Power-Up, APU Start, Engine Start 1-4, Before Takeoff,
  Before Landing, Engine Shutdown, Engine Fire 1-4, Airdrop Setup, Airdrop Run. Still missing:
  after takeoff, cruise, descent / approach, after landing, hydraulic / bleed air / pressurization
  procedures, engine failure on takeoff, APU fire, smoke in the cargo bay, go-around, and any procedure from a
  real SOP. **Needs:** your SOP text (the manual has no checklists, so these are all drafts).
- [ ] **Authoritative checklists.** Replace draft items with official wording and drop the `draft = true` flag.
- [ ] **More auto-checked switches.** Add controls to `ARGS` in `lua/copilot_export.lua` (generators, APU,
  lights, hydraulic pumps, fire handles, pressurization) and use `cockpit.<name>` in `auto` rules.
  **Needs:** calibrated values (section 0).
- [ ] **Callout tuning.** Thresholds and V1 / Vr in `callouts.toml`.

## 2. Medium

- [~] **Read the gauges.** *Built, unverified in a live sim.* Engine NG / NP / MGT / fuel flow / oil come from the
  module's named engine parameters; APU RPM/EGT, fuel and hydraulic pressure from the overhead digital gauges.
  Engine Start (NG) and APU Start (RPM) auto-verify from them. **Left:** confirm with `cargo run -- dump`, then add
  rules for light-off (MGT) and the start timer.
- [ ] **Flap callouts and a flap-aware landing check.** **Needs:** flap lever -> percent calibration.
- [ ] **Better callouts.**
  - altitude-deviation call when off a selected altitude
  - airspeed-trend ("airspeed decaying") and approach-speed deviation
  - bank / pitch awareness beyond what the aircraft already announces
  - engine-out and fuel-state calls
  **Needs:** more telemetry (selected altitude / speed from the REF/MODE panel) and a longer packet history in `Monitor`.
- [ ] **Callout memory.** Tell the AI what was said, so "why did you say that?" works. (Append each callout to the
  conversation / prompt history.)
- [ ] **Smarter manual search.** Today it is keyword-only. Options: stemming and synonyms, BM25, or embeddings; also
  splitting pages into sections and boosting headings. Only `knowledge.rs` changes.
- [ ] **Airdrop / CARP assistance.** Live callouts during the run ("one minute to release", "green light", red
  light), crosstrack / altitude deviation warnings, and a post-drop summary. **Needs:** CARP state from the CNI-MU or
  at least the release time and the aircraft's position.
- [ ] **Faster answers on the CLI backend.** Keep one long-lived `claude` process (stream-json input) instead of
  starting one per question; trim the prompt; consider the user-level hooks that `--setting-sources user` still loads.
- [ ] **Backend fallback.** Try the CLI, fall back to the API (or the other way) on failure or usage limits.
- [ ] **Configurable voice and speed.** Speech rate, volume, and a voice picker; a "quiet mode" for callouts only.

## 3. Bigger

- [ ] **Cockpit actions.** The co-pilot flips switches ("set the nacelle valves to AUTO", "start engine 3").
  **Needs:** a return channel into DCS (a Lua UDP listener calling `performClickableAction` with the device and
  command IDs from the module's `command_defs.lua` / `devices.lua`) and a confirm-before-act step. Highest value
  and highest risk; do it after the read-only side is verified.
- [ ] **Hands-free checklist flow.** The co-pilot performs the checklist items itself and reports, instead of
  only reading them out.
- [ ] **Joystick / HOTAS push-to-talk.** Read a DirectInput button directly instead of needing it mapped to a key.
- [~] **Navigation help.** *Built, unverified in a live sim.* Distance / bearing / ETE / ground speed to the active
  waypoint of the MISSION route, 10 nm and 1 nm callouts, CNI-MU key presses and "CNI direct to ...".
  **Left:** follow the CNI-MU's own flight plan (cockpit route edits are not seen), fuel-at-waypoint, and a
  confirm step before EXEC.
- [ ] **Status panel.** A small on-screen window (or kneeboard page) showing the current checklist, recent
  callouts and key state. Useful in VR, where the terminal isn't visible.
- [ ] **Flight logging and debrief.** Record telemetry, callouts and questions; give a summary afterwards
  (approach stability, checklist completion, missed items).
- [ ] **Multi-crew roles.** Separate "loadmaster" and "flight engineer" voices and responsibilities.
- [ ] **Other modules.** Make the module-specific parts (Lua arguments, checklists, manual) swappable so the same
  co-pilot works for other aircraft.

## 4. Housekeeping

- [ ] Conversation history is unbounded on the API backend; add summarising or trimming.
- [ ] Retry / back-off on API errors.
- [ ] Voice loop is half-duplex: a key press while a question is being processed is ignored.
- [ ] Commit the manual PDF or keep it out of git? (Currently left out: it's a commercial document.)
- [ ] Automated end-to-end test using a recorded telemetry file (replay a landing and assert the callouts).

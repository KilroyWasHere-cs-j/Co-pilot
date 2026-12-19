# C-130J AI Co-pilot - Technical Reference

For people changing the code. User-level instructions are in [USER_GUIDE.md](USER_GUIDE.md).
Source files are heavily commented; this document gives the big picture and the contracts between parts.

---

## 1. Architecture

```
 ┌───────────────── DCS World ─────────────────┐
 │  copilot_export.lua (called each frame)     │
 │   reads flight data + cockpit arguments     │
 └───────────────┬─────────────────────────────┘
                 │ UDP JSON, 4 Hz, 127.0.0.1:7777
                 ▼
 ┌──────────────────────── copilot (Rust, tokio) ─────────────────────────┐
 │ telemetry.rs ──► SharedState (Arc<RwLock<serde_json::Value>>, newest   │
 │                  packet only)                                          │
 │                       │ read                                           │
 │  voice.rs             ▼                                                │
 │  PTT key ► mic ► whisper-cli ► text ──► query_model.rs ◄── knowledge.rs│
 │                                          Conversation      (manual)    │
 │  Windows TTS ◄── reply text ◄──────────┐   │  ▲ tool results           │
 │  (PowerShell/SAPI)                     │   ▼  │                        │
 │                                        │  Claude API ◄─► checklist.rs  │
 │  text mode: stdin/stdout ──────────────┘  (HTTPS)         (Runner)     │
 └────────────────────────────────────────────────────────────────────────┘
```

Design principles:

1. **Claude is the conversationalist; code is the source of truth.** Anything that must be *correct*
   (checklist order, switch checks, manual text, live numbers) is computed by deterministic Rust and
   handed to Claude as tool results. Claude decides what to call and how to phrase it.
2. **Telemetry is free-form JSON.** New values need only a Lua edit.
3. **Degrade, don't break.** Missing telemetry makes checklist items verbal; a failed question prints
   an error and the loop continues; UDP loss is harmless.

## 2. Repository layout

| Path | Purpose |
|---|---|
| `src/main.rs` | Entry point; mode selection (`text` / `voice` / `watch` / `dump` / `threats`). |
| `src/telemetry.rs` | UDP listener -> `SharedState`; `watch` diagnostic. |
| `src/knowledge.rs` | Manual loader + BM25 search. |
| `src/callouts.rs` | Proactive callouts: config, pure `Monitor` state machine, background task, tests. |
| `src/checklist.rs` | Checklist loading, rule evaluation, `Runner` state machine, tests. |
| `src/query_model.rs` | Claude API client, tool definitions, tool dispatch, tool-use loop. |
| `src/voice.rs` | Push-to-talk, mic capture, whisper subprocess, TTS subprocess, voice loop. |
| `lua/copilot_export.lua` | DCS-side exporter. Installed into the user's Saved Games. |
| `src/assistant.rs`, `src/intents.rs` | Routes what was said: rule-matched command, or the AI. |
| `src/cli_brain.rs` | Claude Code CLI backend, prompt building, personality. |
| `src/cni.rs`, `src/controls.rs`, `src/autopilot.rs` | Sending to the aircraft: CNI keys, switches, autopilot phrases. |
| `src/module_map.rs` | Device, command and indicator ids read from the module's Lua. |
| `src/derive.rs`, `src/nav.rs`, `src/fuel.rs`, `src/debrief.rs` | Values worked out from telemetry. |
| `checklists/*.toml` | Checklist data. |
| `personality.md`, `acknowledgements.txt` | Editable tone and "standby" lines. |
| `callouts.toml` | Callout thresholds (optional; defaults built in). |
| `data/c130j_manual.txt` | Generated from the PDF (gitignored). |
| `tools/` | Downloaded whisper.cpp + model (gitignored). |
| `module_manuals/` | Source PDF. |

Dependencies (`Cargo.toml`): `tokio` (async runtime), `reqwest` (HTTP, rustls), `serde`/`serde_json`/`toml`,
`anyhow`, `cpal` (mic), `hound` (WAV), `windows-sys` (`GetAsyncKeyState`).

## 3. Telemetry protocol

**Transport:** UDP datagram, UTF-8 JSON object, one per packet, sent by Lua to `127.0.0.1:7777`,
~4 Hz. Receiver keeps the latest valid packet; malformed packets are ignored; no sequencing/acks.

**Schema** (all optional; consumers must tolerate absence):

| Key | Unit | Source |
|---|---|---|
| `t` | s | `LoGetModelTime()` |
| `alt_msl_m` | m | `LoGetAltitudeAboveSeaLevel()` |
| `alt_agl_m` | m | `LoGetAltitudeAboveGroundLevel()` (radar altitude) |
| `ias_ms` | m/s | `LoGetIndicatedAirSpeed()` |
| `mach` | - | `LoGetMachNumber()` |
| `heading_rad`, `pitch_rad`, `bank_rad` | rad | `LoGetSelfData()` |
| `vs_ms` | m/s | `LoGetVerticalVelocity()` |
| `gear`, `flaps` | 0..1 | `LoGetMechInfo()` - **only present if the module supplies it** |
| `cockpit.<name>` | raw arg value | `GetDevice(0):get_argument_value(arg)` |

Claude receives the raw JSON from `get_flight_state` and does unit conversion itself (the system prompt
could be extended to require ft/kt if it proves unreliable).

### Cockpit arguments

`copilot_export.lua`'s `ARGS` table maps friendly names to argument numbers taken from the module:
`<DCS>/Mods/aircraft/C130J/Cockpit/Scripts/clickabledata.lua`. The number is the 4th parameter of the
element constructor and is also embedded in the element name (`PNT_ENGSTART_1_310` -> 310).
Value meanings come from `Input/C-130J/{keyboard,joystick}/default.lua` (`value_down`/`value_up`):

| Control | Values |
|---|---|
| Engine control switch (310-313) | MOTOR -0.33, STOP 0.0, RUN 0.5, START 1.0 |
| Gear lever (126) | DOWN 0.0, UP 1.0 |
| Landing lights (32, 33) | OFF 0, ON 1 |
| APU bleed (355) | **unverified**: a push button, so the value may be momentary rather than the valve state |
| Nacelle shutoff (390-393) | **inferred** CLOSE -1, AUTO 0, OPEN 1 |
| Flap lever (16) | continuous 0..1; % mapping uncalibrated |

Use `cargo run -- watch` to observe the true values for any control.

**Caveat:** `get_argument_value` from the export environment is the standard community technique
(used by DCS-BIOS) but is unverified against this specific module in a live session.

## 4. The model loop (`query_model.rs`)

`Conversation::ask(text)`:

1. Append `{"role":"user","content":text}` to `messages`.
2. `POST /v1/messages` with `model`, `system`, full `messages`, and `tools`.
3. Append the assistant `content` blocks verbatim.
4. If it has no `tool_use` blocks -> return the concatenated text blocks.
5. Otherwise run each tool via `run_tool`, append **one** user message holding all `tool_result` blocks
   (each referencing its `tool_use_id`), and loop. Max 6 rounds.

`messages` grows for the lifetime of the process (cost grows with it). A summarize/trim step would be the
natural next improvement.

### Tools

| Tool | Args | Returns |
|---|---|---|
| `get_flight_state` | - | Latest telemetry JSON, or "No telemetry received". |
| `search_manual` | `query` | Top-3 pages as `[page N]\n...`. |
| `list_checklists` | - | One line per checklist. |
| `start_checklist` | `name` | Start text + first item that needs the pilot. |
| `complete_item` | `skipped?` | Next item, or COMPLETE + log. |
| `checklist_status` | - | Progress, log, current item. |
| `abort_checklist` | - | Confirmation. |

To add a tool: (1) add its schema to the `tools` array in `call()`, (2) add a match arm in `run_tool()`,
(3) mention when to use it in the schema description (and `SYSTEM` if behaviour needs steering).
Tool results are plain text; their wording is effectively a prompt to Claude (e.g. "Warn the pilot.").

Errors inside tools are returned as `Error: ...` text so Claude can recover conversationally.
HTTP/API failures bubble up as `Err` and are printed by the caller.

## 5. Checklists (`checklist.rs`)

### File format (`checklists/*.toml`)

```toml
name = "Before Landing"          # required
description = "..."              # optional, shown by list_checklists
draft = true                     # optional; assistant states "draft, not official" once
variants = ["1","2","3","4"]     # optional; see below

[[items]]                        # one per line, in order
challenge = "Landing gear"       # required - what is called
response  = "DOWN"               # required - expected answer
note   = "..."                   # optional - extra detail Claude may mention
source = "manual p.41"           # optional - citation
auto = [                         # optional - telemetry rules, ALL must pass
  { key = "cockpit.gear_lever", op = "<=", value = 0.01 },
]
```

- `op` is one of `>= <= > < ==`; `==` passes within ±0.02.
- `key` is a dotted path into the telemetry JSON.
- **Variants:** if `variants` is set, the file text is parsed once per value with every `{n}` replaced
  (textual substitution *before* TOML parsing, so it also works inside `key`) and the name becomes
  `"<name> <value>"`.

### Item outcomes (`eval_auto`)

| Result | Meaning | Runner action |
|---|---|---|
| `None` | no rules / key missing / bad op | treat as **verbal** (stop and ask) |
| `Some((true, _))` | all rules pass | **auto-verify**, continue to next item |
| `Some((false, why))` | data present, rule fails | stop; append `TELEMETRY DISAGREES: why` |

### Runner state machine

`Runner { lists, active: Option<Active{list, next, log}> }`. Only one run at a time; `start` replaces it.
`advance()` is the single place that moves forward: it loops over items, auto-verifying while rules pass,
and stops at the first item needing the pilot, or finishes (clearing `active`) and returns the log.
Auto-verification is re-evaluated each time `advance` runs, i.e. on `start` and on every `complete_item`
(there is no background polling, so an item that becomes true *later* is noticed at the next call).

### Tests

`cargo test` exercises loading, variant expansion, auto-verify, disagreement, and the no-telemetry fallback
against the real files in `checklists/`.

## 6. Manual search (`knowledge.rs`)

One page per form feed. BM25 ranking with light stemming, a small table mapping pilot phrasing to manual wording
(`SYNONYMS`), and contents pages left out. The CLI backend sends the best 4 pages (each capped in length); the API
backend asks for 3 per search. When a question finds the wrong pages, add the phrasing to `SYNONYMS`.

## 7. Voice pipeline (`voice.rs`)

| Stage | Implementation | Notes |
|---|---|---|
| Trigger | `GetAsyncKeyState(vk) & 0x8000`, polled every 20 ms | Global; works while DCS is focused. Key from `COPILOT_PTT_KEY`. |
| Capture | `cpal` default input device; f32/i16/u16 -> mono f32 | Stream opened once on a dedicated parked thread (`cpal::Stream` is `!Send`). Samples are only stored while the `recording` atomic is true. |
| Save | `hound` -> 16-bit mono WAV at the mic's native rate, `%TEMP%\copilot_ptt.wav` | whisper-cli resamples to 16 kHz itself. |
| STT | `tools/whisper/Release/whisper-cli.exe -m ggml-base.en.bin -f <wav> -nt -np -t 4 --prompt <jargon>` | CPU only (avoid contention with DCS GPU). ~1 s/phrase measured. Output of `[...]`/`(...)` = no speech -> ignored. |
| LLM | `Conversation::ask` | Same path as text mode. |
| TTS | One persistent `powershell` child running a read-lines-and-`Speak()` loop on `System.Speech` | Stdin = utterance queue. Interrupt = drop (kill) the child; respawned lazily. Voice via `COPILOT_VOICE`. |

Control flow in `voice::run` is a single sequential loop: press edge -> `tts.stop()` + `rec.begin()`;
release edge -> `rec.end()` -> if held >= 300 ms -> `handle_utterance` (blocking the loop while transcribing
and asking, so presses during that time are missed by design).

Threads: tokio runtime (main loop, UDP task, subprocess I/O), the cpal audio thread (driver callback ->
mutex-protected `Vec<f32>`), and the parked owner thread.

**Verification status:** whisper transcription was verified on synthesized speech
("Run the before landing checklist. Nacelle shutoff valve, auto." -> correct). The mic capture, PTT
polling, and TTS child were compiled but **not yet exercised on real hardware**.

## 8. Extending

| Goal | Where |
|---|---|
| New checklist | Add a `.toml` in `checklists/`. |
| Verify a new switch automatically | Add to `ARGS` in the Lua; use `cockpit.<name>` in an `auto` rule; calibrate with `watch`. |
| New assistant ability | New tool in `query_model.rs` (section 4). |
| Better STT accuracy | Bigger model file + `WHISPER_MODEL` constant. |
| Proactive callouts (altitude/speed/config) | New module with a loop reading `SharedState`, speaking via `Speaker`; keep it rule-based (no LLM) for latency/cost. |
| **Cockpit actions** (Claude flips switches) | Needs a *reverse* channel: Lua listening on a UDP socket and calling `GetDevice(device_id):performClickableAction(command, value)`. Device/command IDs are in the module's `command_defs.lua`/`devices.lua`; values as in section 3. Recommend a confirm-before-act step. |
| Joystick PTT | Replace `is_down` with a DirectInput/XInput poll. |

> Planned and not-yet-built work is tracked in [WISHLIST.md](WISHLIST.md).

### Later additions

* **Speech:** Piper (`tools/piper`, voice in `tools/models`) if present, else Windows System.Speech. Callouts
  starting `Loadmaster: ` go to a second speaker. A random acknowledgement plays if an answer takes over 400 ms.
* **Pilot settings** (`muted`, `bingo_lb`) and derived records (`debrief`, `fuel_burn_pph`, `cni_leg`) live in
  the shared state; DCS never sends those keys, so the telemetry merge keeps them.
* **Fuel burn** comes from the fall of the total-fuel gauge over 60 to 180 s; engine fuel flow isn't readable.
* **Autopilot** phrases match whole utterances and press the module's own bindings. Engage is checked against
  cockpit arg 52 (`ap_engage`). Mode buttons toggle and their lights are not read.
* **Flaps** send a position to `MECH_INTERFACE.flap_axis` and read `flap_lever` back. Whether the lever takes an
  absolute position is unconfirmed.
* **Extra controls** without key bindings (temperatures, outflow valve, landing altitude, pressurization rate) are
  listed in `controls.rs` (`EXTRA`). Emergency depressurize is excluded.
* **Threat recorder** (`threats` mode): the Lua always sends `tws`, `snares` and `sensor_export`; the recorder
  watches the HUD and head-down display indicators and writes changes to `data/threats.txt`.

## 9. Known issues / risks

- Sending to the sim (CNI keys, switch clicks) is unconfirmed in a live session; `LoGetMechInfo` may not support the C-130J.
- Nacelle-valve and flap values inferred, not observed.
- Conversation history is unbounded.
- Manual search is lexical: wording far from the manual's can still miss.
- Voice loop is half-duplex and single-threaded.
- API key is read from the environment only; there is no retry/backoff on API errors.

## 10. Proactive callouts (`callouts.rs`)

**Why rules, not the LLM:** latency (no HTTPS round trip), cost (zero API calls), determinism (testable).
Claude is not told about callouts; it can't answer "why did you say that?" (possible future work: append each
callout to `Conversation.messages`).

**Why these callouts:** the module already voices ACAWS/TAWS alerts (manual p.155-160: BANK ANGLE, SINK RATE,
TOO LOW GEAR/FLAPS, OVERSPEED, 1,000 TO GO ...). We only add calls it doesn't make, to avoid double-talk.

### Data flow

```
SharedState --(poll 100 ms, only NEW `t`)--> Monitor::update(&Value) -> Vec<Callout>
   -> mpsc::UnboundedSender --> text mode: println task
                           \--> voice mode: drained each 20 ms tick in voice::run
```

`spawn()` skips packets whose sim-time `t` equals the last processed one (we poll 10 Hz, DCS sends ~4 Hz;
reprocessing a stale packet would look like "no change" and corrupt edge detection).

### `Monitor` semantics

- **Snapshot (`Snap`):** SI telemetry converted to ft / kt / fpm. Every field is `Option`; a rule that needs a
  missing field silently doesn't fire. `gear_up` = `cockpit.gear_lever > 0.5` (UP=1.0 per the module's key bindings;
  the equivalence of the *argument* value to the *command* value is an assumption to verify with `watch`).
- **Edge detection:** `crossed_down(prev, cur, thr)` = `prev > thr && cur <= thr` (and `crossed_up`). Only the
  previous packet is kept.
- **Guards:** time going backwards or a gap > 5 s sim-time resets (pause/slew/restart cannot fake a crossing);
  approach calls require AGL > 50 ft **and** vs < -200 fpm; takeoff calls require AGL < 100 ft;
  a per-key 15 s sim-time cooldown suppresses threshold jitter.
- **Merging:** all parts firing at one altitude (altitude call + gear warning + sink warning) are joined into a
  single `Callout`, so an urgent warning can't cut off its own altitude call. `urgent` if any part is.
- **Delivery contract:** `urgent` -> `Speaker::stop()` then say; otherwise queued behind current speech. Callouts
  arriving while PTT is held are dropped.

### Rules

| Rule | Trigger | Config |
|---|---|---|
| Radar altitude | descending through each of `altitude.radar_callouts_ft` | default 1000, 500 |
| Gear check | descending through `approach.gear_check_agl_ft` with gear lever UP -> urgent | 1000 |
| Stable approach | descending through `approach.stable_check_agl_ft` with sink > `max_sink_fpm` -> urgent | 500, 1000 fpm |
| Altitude passing | MSL crossing `altitude.passing_ft`, either direction | 10000 |
| Takeoff speeds | IAS rising through `takeoff.alive_kt` / `v1_kt` / `vr_kt` while AGL < 100 ft | 80; v1/vr unset |

All thresholds are preferences, not manual figures; the TOML says so. `Config` uses `#[serde(default)]`
throughout, so a partial or absent file is fine; a malformed file is a startup error.

### Adding a callout

1. Make sure the needed value is in the telemetry (`copilot_export.lua`) and in `Snap`.
2. Add a method like `approach_calls` and call it from `Monitor::update`.
3. Add config fields (with defaults) if it has thresholds.
4. Unit-test it by feeding `pkt(...)` sequences to a `Monitor` (see `callouts::tests`) - no sim needed.

### Limits

- Needs `alt_agl_m` from the updated Lua; `LoGetAltitudeAboveGroundLevel` behaviour for this module is unverified.
- Only the last packet is remembered, so slow trends (e.g. "airspeed decaying") aren't detectable yet.
- No flap-state callouts: the lever-to-percent mapping is uncalibrated.
- Voice mode drains callouts only between utterances, so one arriving mid-LLM-call is delivered afterwards.

## 11. Brain backends and the instant command path

```
text/voice ─► Assistant::ask ─► intents::parse ─hit─► Runner (Reply.spoken)        instant, no network
                                      │ miss
                                      ▼
                              Brain::Cli(CliBrain)   default; `claude -p`, uses the Claude plan
                              Brain::Api(Conversation)   COPILOT_BRAIN=api; Messages API + tool loop
```

**Motivation:** the Claude API bills separately from a Claude app subscription. The default backend therefore
shells out to the Claude Code CLI, and the most frequent interactions (checklist commands) bypass any model.

### `assistant.rs`
`Assistant { brain, checklists: Arc<Mutex<Runner>>, state }`. `ask()` tries `try_intent` first (holds the std
`Mutex` only synchronously, never across `.await`), else `brain.ask()`. `Brain` is an enum, not a trait object,
to avoid `async_trait`.

### `intents.rs`
Pure `parse(text, &Runner) -> Option<Intent>` over normalized words (lowercase, punctuation stripped, number
words -> digits). Deliberately strict so ordinary questions aren't hijacked:
- Start: needs the word "checklist" or a leading `run`/`begin`; all non-digit words of a checklist name must
  appear; a spoken digit narrows variants; several survivors -> `Which`.
- While a checklist runs: abort / skip (<=3 words) / repeat phrases / **acknowledgement** = <=4 words, each in the
  `ACK` list or a word of the current item's challenge/response (so "gear down" answers "Landing gear / DOWN").
- List: "what checklists ...".
Tests cover hijack-resistance (`"how do I start engine 3"` -> `None`).

### `checklist::Reply`
Every runner operation returns `Reply { llm, spoken }`: `llm` is the instruction-laden text the API backend feeds
back as a tool result; `spoken` is short natural text read directly (e.g. "Landing gear confirmed. Flaps.").

### `cli_brain.rs`
One `claude -p` process per question; prompt on **stdin** (can be many KB; Windows argv limits). Flags:
`--model <haiku|...> --tools "" --strict-mcp-config --disable-slash-commands --no-session-persistence
--setting-sources user --system-prompt <SYSTEM>`, `cwd = %TEMP%` (no project/CLAUDE.md discovery). `--bare` is
**not** used: it skips keychain/OAuth auth, which is how a plan login works.

Because there are no tools, context is *pre-fetched* into the prompt: `<live_state>` (raw telemetry JSON),
`<checklist>` (`Runner::status().llm`), `<manual_excerpts>` (top 2 pages, each capped at 3500 chars, searched with
the question plus the previous one), then the last 4 Pilot/Co-pilot exchanges, then the new question. 60 s timeout.
"Not logged in" in stdout/stderr -> a clear error.

**Verification status:** prompt building and process plumbing are unit-tested against a stand-in `.cmd`
program, and the full text mode was run end to end with it. The real `claude` binary could **not** be exercised:
the bundled CLI wasn't logged in (`claude auth status` -> `loggedIn: false`). Flag compatibility was checked
against `claude --help` (v2.1.347) only. Expect to adjust on first real use (e.g. user-level hooks in
`~/.claude/settings.json` are still loaded by `--setting-sources user` and add latency).

### Related fixes made along the way
- `Manual::load` now tolerates non-UTF-8 bytes (the earlier `read_to_string` would have failed at startup on
  `pdftotext` output); docs now use `pdftotext -enc UTF-8`.
- Manual search ignores common stopwords so spoken questions ("what does the ... do") don't match every page.

## 12. Gauges, navigation and CNI-MU control

**Status:** reading (switches, position, gauges, CNI screen, LEGS page) has worked in a live session. Sending
(CNI keys, switch clicks) has not yet been confirmed there. Use `cargo run -- dump` to see what DCS sends.

### Data flow
```text
DCS Lua exporter --UDP 7777--> telemetry.rs --merge--> SharedState --derive::apply--> adds nav / gauge / cni
        ^                                                                  (read by callouts, intents, brains)
        +------UDP 7778-- cni.rs  ("press <dev> <cmd>", "ind <ids>") <-- assistant (explicit commands only)
```
* Packets are **merged** key by key: the Lua attaches slow data (`ind` every 0.5 s, `route` every 2 s) to only some
  packets, so the previous copy must survive (tested in `telemetry::tests`).
* Engine values (`engine.ng1` .. `engine.mgt4`, plus np, ff, hp, oil) are read in the Lua with
  `get_param_handle("eng_N_ng")` etc. Those are the names the module's own ENGINE STATUS HDD page uses
  (`Cockpit/Scripts/HDD/pages/eng_status.lua`), which colours NP by comparing the raw value with 70/99/102/106, so
  they are plain percentages.
  **Live result: every one reads 0 from the export environment**, so `derive.rs` drops the block and
  engine items are confirmed by voice.
* Overhead digital gauges (APU RPM/EGT, fuel, hydraulic, ...) are read as text with `list_indication(id)`;
  `derive.rs` takes the first number and stores `gauge.<name>` (name from `Overhead/init_<name>.lua`).
  The HDD pages are drawn graphically, so they can't be read that way.

### `module_map.rs`
Device, command and indicator numbers are not hard-coded; they are parsed from the module's `devices.lua`,
`command_defs.lua` and `device_init.lua` (device = position of its `counter()`; command = section base 3000 +
position, `increment_section` adds 1000; indicator = order of `indicators[#indicators + 1]`). Cross-checked by hand
against the files: `P_CNI` = device 25, `LEGS` = 3019, `KBD_K` = 3052, CNI screen = indicator 8. A test checks the
parsed indicator count equals the file's. Path: `COPILOT_DCS_DIR` or the default install folder. If the module
can't be read the program still starts, with CNI control and indicator gauges disabled.

### `nav.rs`
`pos_x` (north) / `pos_z` (east) in metres, heading, ground speed and the mission route (`LoGetRoute`) give distance,
bearing, relative bearing, ETE and remaining route length to the active waypoint. When the sim gives no route, it
uses the active leg read from LEGS page 1 on the pilot's CNI (`cni_legs`), remembered with its age. Callouts at the distances in `callouts.toml [navigation]`.

### `cni.rs` and the Lua command channel
* CNI keys are momentary buttons: press (1), hold 80 ms, release (0), 80 ms gap, queued in the Lua and paced by sim
  time via `GetDevice(dev):performClickableAction(cmd, value)` (with a fallback call form).
* Presses come **only** from rule-matched pilot phrases beginning "CNI" (`intents::parse_cni`). The AI cannot press CNI keys. EXEC is always its own explicit command.
* "CNI direct to X": DIR, wait 1.2 s, check the screen shows DIRECT TO and the scratchpad is empty, type X, press
  L6 (`DIRECT_TO_KEY`, from the module's `pages/dir_intc.lua`).
* "click <name>" (`controls.rs`): names, devices, commands and values come from the module's
  `Input/C-130J/keyboard/default.lua`; sent as `act <dev> <cmd> <value> [<release cmd> <value>]`. Only utterances
  starting with "click"/"flip", "turn"/"switch" with on/off, or otherwise clearly naming a control reach it;
  unclear names press nothing.
* The Lua sends `"exporter":2` in telemetry. Without it the co-pilot says DCS is running an old script instead of
  pretending to press anything.
* `ind <ids>` tells the Lua which indicators to read; it is resent every 3 s so a late-started DCS still gets it.

### First live session (startup to taxi)
Worked: telemetry, switch positions, position, CNI screen text, overhead gauges (once the indicator parser
stopped counting a commented-out entry). Failed: engine parameters (all 0), mission route (none received),
and the CNI pages do not split into 29 blocks, so the first "CNI direct to" stopped after typing (since replaced by the fixed L6 key).

### Unverified: check first in a live sim
1. `list_indication` output format (block layout; first-number extraction for gauges).
2. `performClickableAction` working from the export environment, and the key pacing.
3. `LoGetRoute` field names (the Lua accepts a few shapes).
4. Engine parameter names and scale (watch `dump` while starting an engine).
5. "CNI direct to", "click", autopilot, flaps and air controls in the live sim.
6. What `LoGetTWSInfo` and the warning displays report under threat.

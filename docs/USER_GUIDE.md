# C-130J AI Co-pilot - User Guide

An AI "right-seat" co-pilot for the **DCS World C-130J**. You talk to it (or type), and it can:

- **Answer questions** from the DCS C-130J manual ("What does the nacelle shutoff valve switch do?").
- **Read your live aircraft state** ("What's my airspeed and altitude?").
- **Run checklists with you**, reading each challenge, waiting for your response, and **checking your cockpit switches itself** where it can.

> **Status: early / draft.** The checklists are *drafts built from the DCS manual*, not official
> procedures. Some switch values are unverified (see [Known limits](#known-limits)).

---

## 1. One-time setup

You need: Windows, DCS World with the C-130J module, [Rust](https://rustup.rs), and either Claude Code (uses your Claude plan) or an Anthropic API key.

### 1.1 Get the program

```powershell
git clone https://github.com/KilroyWasHere-cs-j/Co-pilot.git
cd Co-pilot
cargo build
```

### 1.2 Connect the AI brain (uses your Claude plan)

Questions that aren't simple checklist commands go to Claude through the **Claude Code command-line tool**, so they
count against your Claude subscription instead of separate API billing.

1. Make sure the `claude` command exists in a terminal (`claude --version`). If not, install Claude Code
   (see Anthropic's Claude Code docs), or point the program at a copy with
   `$env:COPILOT_CLAUDE_PATH = "C:\path\to\claude.exe"`.
2. Log in **once**: `claude auth login` (it opens your browser). The Claude desktop app's own login is
   separate, so the terminal tool needs this step even if the app is signed in.
3. Optional: pick the model with `$env:COPILOT_CLI_MODEL = "sonnet"` (default `haiku`: fastest and lightest on
   your plan limits).

> **Plan usage:** each AI answer is one headless Claude Code run and uses your plan's allowance. Checklist
> commands, callouts and `watch` use **no** AI and cost nothing. Check that this use fits your plan's terms.

**Prefer the API instead?** Set `$env:COPILOT_BRAIN = "api"` and `$env:ANTHROPIC_API_KEY = "sk-ant-..."`
(billed separately; you can set a monthly spend cap in the Anthropic Console).

### 1.3 Make the manual searchable

The program reads a plain-text copy of the manual. Create it once from your own copy of the PDF, placed in `module_manuals/` (it is not included):

```powershell
New-Item -ItemType Directory -Force data | Out-Null
pdftotext -enc UTF-8 -layout "module_manuals\DCS C-130J User Manual.pdf" data\c130j_manual.txt
```

(`pdftotext` comes with Poppler / MSYS2. The `data/` text file is not committed to git.)

### 1.4 Connect DCS (live data)

This is what lets the co-pilot see your airspeed and cockpit switches.

1. Copy `lua\copilot_export.lua` into `C:\Users\<you>\Saved Games\DCS\Scripts\`.
2. Open `Saved Games\DCS\Scripts\Export.lua` and add this line at the **very end**:
   ```lua
   pcall(function() local l=require('lfs'); dofile(l.writedir()..[[Scripts\copilot_export.lua]]) end)
   ```
3. Restart DCS. Re-copy the file whenever it changes, then start a mission or rejoin the server: DCS only loads it
   then. Besides sending data it reads gauges and the CNI-MU screen, and takes key and switch presses from the
   co-pilot on UDP port 7778.

Nothing else in your Export.lua is changed, so other export scripts keep working. If the co-pilot
program isn't running, DCS just ignores it.

### 1.5 Voice setup (optional - only for voice mode)

Voice needs a speech-recognition engine, downloaded into the (git-ignored) `tools/` folder:

```powershell
New-Item -ItemType Directory -Force tools\whisper, tools\models | Out-Null
Invoke-WebRequest https://github.com/ggml-org/whisper.cpp/releases/download/b5907/whisper-bin-x64.zip -OutFile tools\whisper.zip
Expand-Archive tools\whisper.zip tools\whisper
Invoke-WebRequest https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base.en.bin -OutFile tools\models\ggml-base.en.bin
```

That is about 10 MB + 150 MB. Speech recognition runs **locally on your CPU**; your voice is not
sent anywhere. Only the recognized *text* goes to Claude. Spoken replies use Windows' built-in voices.

---

## 2. Running it

| Command | What it does |
|---|---|
| `cargo run` | **Text mode** - type questions at a `you>` prompt. |
| `cargo run -- voice` | **Voice mode** - hold the push-to-talk key and speak. |
| `cargo run -- threats` | **Diagnostic** - records radar warning data and warning screens to `data/threats.txt`. |
| `cargo run -- watch` | **Diagnostic** - prints cockpit switch values as you move them in DCS. |

Start it before or after DCS; order doesn't matter.

### Voice mode

1. Run `cargo run -- voice`.
2. **Hold** the push-to-talk key (default **Right Ctrl**), speak, and **release**.
3. After a second or two you'll hear the answer. Pressing the key again cuts the co-pilot off mid-sentence.
4. If the answer takes a moment (usually an AI question), it first says something like "Hang on". The lines are
   in `acknowledgements.txt`: edit it freely, or remove them all to turn this off.
4. If the answer takes a moment (usually an AI question), it first says something like "Hang on". The lines are
   in `acknowledgements.txt`: edit it freely, or remove them all to turn this off.

Change the key with an environment variable before launching:

```powershell
$env:COPILOT_PTT_KEY = "f13"      # also: lctrl rshift lshift ralt lalt capslock scrolllock pause insert f1..f24
```

**Tip for HOTAS users:** bind a stick/throttle button to **F13-F24** in your HOTAS software (these keys
don't exist on normal keyboards, so they never clash with DCS commands), then set `COPILOT_PTT_KEY=f13`.
The key is read globally, so it works while DCS has focus.

**A more natural voice (optional).** [Piper](https://github.com/rhasspy/piper) is a free voice that runs on your
PC. It is used automatically when these files are present (about 85 MB in all):

```powershell
Invoke-WebRequest https://github.com/rhasspy/piper/releases/download/2023.11.14-2/piper_windows_amd64.zip -OutFile tools\piper.zip
Expand-Archive tools\piper.zip tools
$v = "https://huggingface.co/rhasspy/piper-voices/resolve/v1.0.0/en/en_US/ryan/medium/en_US-ryan-medium.onnx"
Invoke-WebRequest $v -OutFile tools\models\en_US-ryan-medium.onnx
Invoke-WebRequest "$v.json" -OutFile tools\models\en_US-ryan-medium.onnx.json
```

To use another voice, set `$env:COPILOT_PIPER_VOICE` to its `.onnx` file.

Without Piper, pick a different Windows voice (list yours with the command below):

```powershell
Add-Type -AssemblyName System.Speech; (New-Object System.Speech.Synthesis.SpeechSynthesizer).GetInstalledVoices() | % { $_.VoiceInfo.Name }
$env:COPILOT_VOICE = "Microsoft Zira Desktop"
```

---

### Personality

`personality.md` in the project folder describes how the co-pilot should sound, in plain English. Change it and
the next question uses it. Only AI answers are affected; checklist readouts, "Clicked ..." and callouts are fixed
wording. Delete the file for a neutral co-pilot.

---

### Fuel, debrief, mute and direct-to

| Say | What happens |
|---|---|
| `how's our fuel` | Total, balance, burn rate and endurance |
| `can we make the next waypoint` | Fuel left on arrival, against bingo if set |
| `set bingo fuel 6000` | Calls "Bingo fuel" when the total drops through it |
| `debrief` | Last landing (sink rate, speed, stability at 500 ft) and skipped checklist items |
| `mute` / `unmute` | Stops, or restores, everything said without being asked. Also `be quiet` |
| `go direct to W3` | Same as `CNI direct to W3`; you still confirm with `CNI execute` |

The burn rate comes from how the fuel gauge falls, so it needs a minute or so of flight.

**Extra callouts:** new leg as the waypoint sequences, bingo, tank imbalance, gear or flaps left out on climb-out,
speed with the gear down or below 10,000 ft, and a **loadmaster** countdown when the active CNI leg's name contains
CARP or DZ. The loadmaster uses a second Piper voice if you install one (`COPILOT_LOADMASTER_VOICE`), otherwise the
Windows voice. The countdown and leg announcements from the CNI depend on LEGS page 1 having been up. Thresholds are
in `callouts.toml`. None of these have been confirmed in the sim yet.

**Muting silences warnings too**, including bingo and gear. Answers to your own questions still come through.

### Autopilot

Say the whole command on its own:

- `autopilot on`, `autopilot off`. It then checks the engage switch and tells you if it sprang back.
- `altitude hold`, `altitude select`, `heading hold`, `nav mode`, `approach mode`, `vertical speed mode`,
  `speed hold`, `autothrottle`, `autothrottle off`.

The mode buttons toggle, so saying one twice turns it off again, and the co-pilot can't see the lights. Setting a
heading, altitude or speed value by voice is not built yet. Not confirmed in the sim: try it first at a safe height.

### Flaps, pressurization and air conditioning

- `flaps up`, `flaps 50`, `flaps full`. It reads the lever afterwards and tells you if it didn't move there.
- `pressurization auto` / `manual` / `constant altitude` / `off`, `aux vent`
- `flight deck warmer` / `cooler`, `cargo warmer` / `cooler`, `underfloor heat` / `fan` / `off`
- By control name with `click`: `outflow valve open`, `landing altitude selector up`, `pressurization rate down`,
  `flight deck power`, `cargo bay power` (the power buttons toggle).

The emergency depressurize switch is left out on purpose. None of this is confirmed in the sim.

### Who does what

**Engines, radios and defenses are the pilot's job.** Don't ask the co-pilot to work engine controls, radios, or
countermeasures and other defensive systems.

This is a crew rule, not a lock: a "click" or "turn on" command naming one of those switches is still carried out.
Engine checklists still read out and check the switches, and you make the moves.

## 3. What to say

**Systems questions** (answered from the manual, with page numbers when relevant)
- "How does automatic engine start work?"
- "What's the throttle range for an engine start?"
- "What does the divider valve switch do?"

**Live state**
- "What's my altitude and airspeed?"
- "Is the gear up or down?"

**Checklists**
- "What checklists do you have?"
- "Run the engine start checklist for engine 3."
- "Run the before landing checklist."
- Then answer each challenge: **"Check"**, **"Done"**, **"Gear down"** (echoing the item works too) or **"Skip"**.
  Say **"Say again"** to hear the item and expected answer, or **"Abort checklist"** any time.
- These commands are recognized by simple rules - **instant, and no AI used**. Longer sentences go to the AI.

### How a checklist plays out

> **You:** Run engine start checklist for engine 3.
> **Co-pilot:** Draft checklist from the manual, not official. Nacelle shutoff valve confirmed auto. Bleed air source?
> **You:** APU bleed on.
> **Co-pilot:** Engine 3 power lever?
> **You:** In the range, check.
> *...and so on. When you move the engine switch to RUN, it notices and finishes the checklist itself.*

Items the co-pilot can **see** in your cockpit are ticked off automatically. If a switch is **wrong**
(e.g. gear lever up when the checklist wants it down) it warns you instead. Items it can't see
(gauges, MGT rise, etc.) it simply asks you about.

---

## 4. Proactive callouts

With DCS running, the co-pilot speaks up on its own (voice mode) or prints `[CALLOUT]` lines (text mode):

| When | It says | Style |
|---|---|---|
| Descending through 1000 and 500 ft radar altitude | "One thousand feet" | normal |
| Descending through 1000 ft with the **gear lever up** | "One thousand feet. Gear is up" | **urgent** |
| Descending through 500 ft faster than 1000 ft/min | "Five hundred feet. Sink rate 1500, unstable" | **urgent** |
| Passing 10,000 ft (up or down) | "Passing ten thousand" | normal |
| Takeoff roll through 80 kt | "80 knots, airspeed alive" | normal |
| Takeoff roll through V1 / Vr *(only if you set them)* | "V one" / "Rotate" | urgent |
| Active waypoint or CNI leg changes | "Next waypoint 4, heading 090, 42 miles" | normal |
| Total fuel drops through bingo *(after you set it)* | "Bingo fuel" | **urgent** |
| A tank pair differs by 1500 lb | "Fuel imbalance, outboard mains, left heavy by 1600" | normal |
| Climbing through 1500 ft with gear or flaps out | "Check, gear's still down" | normal |
| Over 165 kt with the gear down | "Watch your speed, gear's down" | **urgent** |
| Over 260 kt below 10,000 ft | "Speed, we're below ten thousand" | normal |
| Countdown to a CNI leg named CARP or DZ | "Loadmaster: One minute to the drop" | urgent at 60 s and under |

**Urgent** calls interrupt whatever is being said; normal ones wait their turn. The co-pilot stays quiet
while you hold the push-to-talk key.

The aircraft already announces its own warnings (bank angle, sink rate, too-low gear/flaps, overspeed,
"1,000 to go"), so those are intentionally **not** repeated.

**Tune it:** edit [`callouts.toml`](../callouts.toml) - every threshold is there, and each is a preference, not
a figure from the manual. V1/Vr depend on weight and flaps, so set `v1_kt` / `vr_kt` per flight (they are off by
default). Turn all callouts off with `callouts.toml: enabled = false`, or for one run with
`$env:COPILOT_CALLOUTS = "off"`.

## 5. Available checklists

| Name | Notes |
|---|---|
| `Electrical Power-Up` | Battery, ground power, generators. Verbal. |
| `APU Start` | APU start sequence, power source and bleed. Verbal. |
| `Engine Start 1` ... `Engine Start 4` | Per-engine start. Auto-checks the nacelle valve and the RUN position. |
| `Climb`, `Cruise`, `Descent`, `After Landing` | General practice, **not from the manual**: edit to match how you fly. |
| `Before Takeoff` | Minimal. Auto-checks all four engine switches in RUN. |
| `Before Landing` | Gear lever and landing lights are auto-checked; flaps is verbal. |
| `Engine Shutdown` | Auto-checks each engine switch in STOP, then the APU. |
| `Engine Fire 1` ... `Engine Fire 4` | What each fire handle action does, per the manual. **Not** a verified emergency procedure. |
| `Airdrop Setup` | CARP data entry on the CNI-MU (INIT pages 1-5). Verbal. |
| `Airdrop Run` | Ramp and door, computer drop, CARP deviation limits, release and red light. Verbal. |

All are marked **DRAFT**. Each item cites the manual page it came from, but the manual itself contains no checklists,
so treat them as study aids, not official procedures. To add or change one, see *Checklists* in
[TECHNICAL.md](TECHNICAL.md): it's a short text file per checklist, no programming needed.

**Ideas not built yet** are collected in [WISHLIST.md](WISHLIST.md).

---

### Navigation and the CNI-MU

**Navigation questions** (instant, no AI; they use the active waypoint of the route from the mission editor)
- "How far to the next waypoint?", "What heading to the next waypoint?", "What's my ETA to the waypoint?"
- "What's my ground speed?", "Which waypoint is next?"
- You also get a callout at 10 miles and 1 mile to the active waypoint (`[navigation]` in `callouts.toml`).

**Working the CNI-MU** (every command starts with the word "CNI", so normal speech never presses keys)
- "CNI legs", "CNI direct", "CNI index", "CNI next page", "CNI previous", "CNI clear", "CNI delete"
- "CNI left 3", "CNI right 1" (the line-select keys beside the screen)
- "CNI type K S E A" (letters and digits)
- "CNI direct to K S E A": presses DIR, checks the screen and that the scratchpad is empty, types the
  identifier and presses the bottom left key.
- **It never presses EXEC on its own.** Check the screen, then say "CNI execute".
- The AI cannot press CNI keys; only these phrases do. If you ask it what is on the CNI, it reads the screen text.

**Switches.** Say "turn on ..." / "turn off ...", or start with "click" (or "flip") and the control's name: "click parking brake on", "click landing
lights off", "click generator 2 on". The names are the ones in DCS's own Controls list for the C-130J. If what you
say fits several different controls, it lists them and presses nothing. A clear name is sent at once, with no
confirmation, including gear and fuel dump. Not yet confirmed in the sim.

You can also just talk: "taxi lights on please", or, with the AI available, "turn them off again". The AI can
only operate switches by their exact names and is told to do so only when you ask for a change. The reply starts
or ends with "Clicked ..." naming what was sent; it does not confirm the switch moved.

**Gauges.** APU RPM/EGT, fuel, hydraulic pressure and the other overhead digital readouts are read from the
cockpit, so the APU Start checklist can verify RPM itself. Engine NG/NP/MGT are **not** readable yet (they come
back as zero), so engine items are confirmed by voice.

## 6. Known limits

- **Confirmed in DCS:** switch positions, aircraft position, overhead gauges, CNI screen reading, and distance to
  the active waypoint from the LEGS page.
- **Not yet confirmed in DCS:** CNI key presses, "CNI direct to", switch clicking, autopilot, flaps,
  pressurization and air conditioning, and callouts.
- **Not working:** engine NG / NP / MGT come back as zero.
- **Calibrate with `watch`.** The nacelle-valve values and the flap lever mapping are *inferred*. Flip those
  switches in the cockpit and compare the printed values with the ones in `checklists/*.toml`.
- **Seeing what DCS sends:** close the co-pilot and run `cargo run -- dump`.
- **Navigation follows the mission route** when the sim provides one. Without it (seen on a multiplayer server),
  distance, course and time come from LEGS page 1 on the pilot's CNI, as of the last time it was on screen.
- **Only some checklist items verify themselves** (engine start completion, APU RPM); the rest are spoken confirmations.
- **Callouts are only as good as the data.** They need radar altitude and the gear lever value from the export
  script; if DCS doesn't supply them the related callouts never fire.
- **One question at a time.** While the co-pilot is thinking (a few seconds), a new key press is ignored.
- **It can be wrong.** It's told never to invent numbers and to say so when the manual doesn't cover
  something, but always verify against the manual for anything important.
- **Plan usage.** Each free-form question is one Claude Code run against your plan (last 4 exchanges are replayed
  as context). Checklist commands and callouts are free.
## 7. Troubleshooting

| Symptom | Fix |
|---|---|
| "not logged in" / "could not run `claude`" | Do step 1.2: `claude auth login`, or set `COPILOT_CLAUDE_PATH`. |
| `set ANTHROPIC_API_KEY` error | Only with `COPILOT_BRAIN=api`: set the key in the same terminal. |
| Answers take ~5-10 s | Normal for the CLI backend (startup + model). Checklist commands are instant. |
| `No such file ... c130j_manual.txt` | Do step 1.3. |
| "No telemetry received from DCS yet." | Is DCS running with the Lua installed (step 1.4)? Check with `cargo run -- watch`. |
| `watch` prints nothing | You must be **in a cockpit** (not the map/briefing). Check `Saved Games\DCS\Logs\dcs.log` for Lua errors mentioning `copilot_export`. |
| `missing tools/whisper/...` | Do step 1.5. |
| "[heard nothing]" | Hold the key *before* speaking and for the whole phrase; check Windows' default microphone. |
| Words misheard | Speak the jargon clearly ("nacelle", "FADEC"). A larger model (`ggml-small.en.bin`) is more accurate but slower: change `WHISPER_MODEL` in `src/voice.rs`. |
| Nothing is spoken | Test Windows voices with the voice-list command in section 2. |
| Wrong default mic | Set it in Windows *Settings > System > Sound > Input*. |

## 8. Privacy

- The microphone stream is open while voice mode runs, but audio is **only kept while you hold the key**, saved to a temp file for recognition, and never uploaded.
- Sent to Anthropic (via the claude tool or API): what you said or typed, recent exchanges, your live flight and cockpit values, the
  running checklist, manual excerpts and the list of switch names.

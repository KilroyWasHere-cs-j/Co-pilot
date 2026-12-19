# Co-pilot

An AI right-seat co-pilot for the **DCS World C-130J**, written in Rust. Type to it, or hold a key and talk.

> Early and unofficial. Not affiliated with Eagle Dynamics or the module's developer. The checklists are
> drafts, not real-world or official procedures.

## Status

| Feature | State |
|---|---|
| Reading switches, position, overhead gauges and the CNI-MU screen | Works in the sim |
| Distance, course and time to the active waypoint | Works in the sim |
| Checklists that check your switches | Built, partly verifiable from the sim |
| Questions answered from your copy of the module manual | Works |
| Voice (push-to-talk and spoken replies) | Works |
| Callouts (altitude, fuel, waypoints, gear and speed, loadmaster) | Built, not confirmed in the sim |
| Fuel report, debrief, mute | Built, not confirmed in the sim |
| Autopilot, flaps, pressurization and air conditioning | Built, **not yet confirmed in the sim** |
| Threat recorder | Built, not yet run |
| Clicking cockpit switches, pressing CNI keys, "CNI direct to" | Built, **not yet confirmed in the sim** |
| Engine NG / NP / MGT | Not readable (DCS returns zero) |
| Moving waypoints, CARP setup, threat calls | Planned |

Engines, radios and defensive systems are the pilot's job.

## What you can say

| You want | Say or type |
|---|---|
| A checklist | `run the engine start checklist for engine 3`, then `check` or `skip` |
| Navigation | `how far to the next waypoint`, `what's my ETA to the waypoint` |
| A switch | `turn on the taxi lights`, `click parking brake on` |
| The CNI | `CNI legs`, `CNI next page`, `CNI type K S E A`, `CNI direct to K S E A` |
| Autopilot | `autopilot on`, `altitude hold`, `heading hold`, `nav mode` |
| Flaps and air | `flaps 50`, `pressurization auto`, `cargo warmer` |
| Fuel | `how's our fuel`, `set bingo fuel 6000`, `can we make the next waypoint` |
| Quiet | `mute`, `unmute` |
| After landing | `debrief` |
| Anything else | Ask it: `what does the nacelle shutoff valve switch do` |

A switch command that clearly names a control is sent immediately, with no confirmation. The co-pilot never
presses EXEC unless you say `CNI execute`.

## Personality

Edit [`personality.md`](personality.md) in plain English to change how the co-pilot talks to you. It applies from
the next question. It only affects answers from the AI: checklist, switch and callout lines are fixed.

## Setup

You need Windows, DCS World with the C-130J module, [Rust](https://rustup.rs) and
[Claude Code](https://code.claude.com/docs) (or an Anthropic API key).

1. **Get the code.**

   ```powershell
   git clone https://github.com/KilroyWasHere-cs-j/Co-pilot.git
   cd Co-pilot
   ```

2. **Make your manual searchable.** The manual is not included. Using your own copy (needs `pdftotext`):

   ```powershell
   New-Item -ItemType Directory -Force data | Out-Null
   pdftotext -enc UTF-8 -layout "path\to\DCS C-130J User Manual.pdf" data\c130j_manual.txt
   ```

3. **Connect DCS.** Copy `lua\copilot_export.lua` to `Saved Games\DCS\Scripts\`, then add this line at the end
   of `Export.lua` in the same folder:

   ```lua
   pcall(function() local l=require('lfs'); dofile(l.writedir()..[[Scripts\copilot_export.lua]]) end)
   ```

   DCS loads it when you start a mission or join a server, so rejoin after updating it.

4. **Connect the AI** (for free-form questions): run `claude auth login` once.

5. **Run it.**

   ```powershell
   cargo run
   ```

   `cargo run -- voice` for voice (hold Right Ctrl), `cargo run -- watch` and `cargo run -- dump` to see what
   DCS is sending. Voice needs extra downloads; see the user guide.

If DCS is not in `C:\Program Files\Eagle Dynamics\DCS World`, set `COPILOT_DCS_DIR`.

## Documentation

- [User guide](docs/USER_GUIDE.md): voice setup, settings, troubleshooting and privacy
- [Technical notes](docs/TECHNICAL.md): how it works
- [Wishlist](docs/WISHLIST.md): what is not built yet

//! DCS C-130J AI co-pilot - program entry point.
//!
//! Three ways to run it (see docs/USER_GUIDE.md):
//!
//! * `cargo run`         - text mode: type questions at a prompt.
//! * `cargo run -- voice` - voice mode: hold the push-to-talk key and speak.
//! * `cargo run -- watch` - diagnostic: print cockpit switch values as they change
//!                          (no API key needed; used to calibrate checklists).
//! * `cargo run -- dump`  - diagnostic: print the CNI-MU screen text, gauge and engine values the
//!                          Lua is sending (use it to verify the formats on a live sim).
//!
//! Module map (details in docs/TECHNICAL.md):
//!
//! * `telemetry`   - receives live flight/cockpit data from DCS over UDP.
//! * `knowledge`   - keyword search over the C-130J manual text.
//! * `checklist`   - loads checklists from `checklists/*.toml` and tracks progress.
//! * `assistant`   - front door: instant command path (`intents`), else the AI brain.
//! * `cli_brain`   - AI backend using the Claude Code CLI (your Claude plan). Default.
//! * `query_model` - AI backend using the Claude API with tool calling (separate billing).
//! * `intents`     - instant, free recognition of checklist commands.
//! * `callouts`    - proactive rule-based callouts (altitude, gear, approach, takeoff).
//! * `voice`       - push-to-talk, speech-to-text, text-to-speech.
//! * `module_map`  - reads the module's own Lua to find device/command/indicator ids.
//! * `cni`         - presses CNI-MU keys (via the Lua) and parses its screen text.
//! * `nav`         - distance/bearing/ETE to the active waypoint, and spoken answers.
//! * `derive`      - turns raw telemetry into `nav`, `gauge` and `cni` values.

mod assistant;
mod autopilot;
mod callouts;
mod checklist;
mod cli_brain;
mod cni;
mod controls;
mod debrief;
mod fuel;
mod derive;
mod intents;
mod knowledge;
mod module_map;
mod nav;
mod query_model;
mod telemetry;
mod voice;

use std::io::Write;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use tokio::io::{AsyncBufReadExt, BufReader};

#[tokio::main]
async fn main() -> Result<()> {
    // Which mode? First command-line argument, if any.
    let mode = std::env::args().nth(1);

    // Learn the module's device/command/indicator numbers from its own Lua files. If DCS isn't
    // installed where we expect (override with COPILOT_DCS_DIR) everything else still works;
    // only CNI control and the indicator-based gauges are unavailable.
    let map = match module_map::ModuleMap::load() {
        Ok(m) => Arc::new(m),
        Err(e) => {
            eprintln!("warning: {e:#}\n         CNI control and overhead gauge reading are disabled.");
            Arc::new(module_map::ModuleMap::default())
        }
    };

    // Start listening for DCS telemetry on the loopback interface. This returns
    // immediately; a background task keeps `state` updated (and derives nav/gauge/cni values).
    let state = telemetry::spawn_listener("127.0.0.1:7777", map.clone()).await?;

    // Key presses to the sim (CNI-MU). Only if the map has the CNI device.
    let cni_link = if map.device("P_CNI").is_some() {
        cni::CniLink::new(map.clone()).ok().map(Arc::new)
    } else {
        None
    };
    // Tell the Lua which indicators to read back (CNI screen + overhead gauges). UDP can be lost and DCS
    // may start after us, so repeat it every few seconds; it is cheap and idempotent.
    if let Some(link) = cni_link.clone() {
        // The threat recorder watches the warning displays instead of the CNI and gauges.
        let ids = if mode.as_deref() == Some("threats") { telemetry::threat_ids(&map) } else { derive::watch_ids(&map) };
        tokio::spawn(async move {
            loop {
                let _ = link.watch(&ids);
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            }
        });
    }

    // `watch` is a pure diagnostic: it needs neither the manual nor an API key.
    if mode.as_deref() == Some("watch") {
        return telemetry::watch(state).await;
    }
    if mode.as_deref() == Some("dump") {
        return telemetry::dump(state).await;
    }

    if mode.as_deref() == Some("threats") {
        return telemetry::threats(state).await;
    }

    // Load everything the assistant needs.
    // The manual text is produced from the PDF with `pdftotext` (see docs/USER_GUIDE.md).
    let manual = Arc::new(knowledge::Manual::load("data/c130j_manual.txt")?);
    // Checklist progress is shared: the instant command path and the AI backend both use it.
    let runner = Arc::new(Mutex::new(checklist::Runner::new(checklist::load_dir("checklists")?)));
    let convo_state = state.clone(); // second handle for the callout monitor

    // Pick the AI backend. Default `cli` uses your Claude plan via the `claude` command;
    // `COPILOT_BRAIN=api` uses the Claude API (needs ANTHROPIC_API_KEY, billed separately).
    let brain = match std::env::var("COPILOT_BRAIN").as_deref() {
        Ok("api") => assistant::Brain::Api(query_model::Conversation::new(
            query_model::Client::from_env()?,
            state.clone(),
            manual,
            runner.clone(),
        )),
        _ => assistant::Brain::Cli(cli_brain::CliBrain::new(state.clone(), manual, runner.clone())),
    };
    let mut convo = assistant::Assistant::new(brain, runner, state, cni_link);

    // Proactive callouts run in the background in both modes. The monitor sends them down a
    // channel; voice mode speaks them, text mode prints them. `COPILOT_CALLOUTS=off` disables.
    let mut cfg = callouts::Config::load("callouts.toml")?;
    if std::env::var("COPILOT_CALLOUTS").is_ok_and(|v| v == "off") {
        cfg.enabled = false;
    }
    let callout_rx = callouts::spawn(convo_state.clone(), cfg);

    if mode.as_deref() == Some("voice") {
        return voice::run(&mut convo, callout_rx).await;
    }

    // ---- Text mode: print callouts as they arrive, in a background task. -----
    tokio::spawn(async move {
        let mut rx = callout_rx;
        while let Some(c) = rx.recv().await {
            println!("\n[CALLOUT{}] {}", if c.urgent { "!" } else { "" }, c.text);
        }
    });

    // ---- Text mode: a simple read-ask-print loop. -------------------------
    println!("C-130J co-pilot ready. Type a question (Ctrl+C to quit).");
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    loop {
        print!("you> ");
        std::io::stdout().flush()?; // `print!` doesn't flush on its own without a newline
        // `None` means stdin was closed (e.g. Ctrl+Z / end of piped input): exit cleanly.
        let Some(line) = lines.next_line().await? else { break };
        if line.trim().is_empty() {
            continue;
        }
        // Errors (network down, API error) are printed, not fatal: you can just ask again.
        match convo.ask(&line).await {
            Ok(reply) => println!("copilot> {reply}\n"),
            Err(e) => eprintln!("error: {e:#}"),
        }
    }
    Ok(())
}

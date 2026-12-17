//! DCS C-130J AI co-pilot - program entry point.
//!
//! Three ways to run it (see docs/USER_GUIDE.md):
//!
//! * `cargo run`         - text mode: type questions at a prompt.
//! * `cargo run -- voice` - voice mode: hold the push-to-talk key and speak.
//! * `cargo run -- watch` - diagnostic: print cockpit switch values as they change
//!                          (no API key needed; used to calibrate checklists).
//!
//! Module map (details in docs/TECHNICAL.md):
//!
//! * `telemetry`   - receives live flight/cockpit data from DCS over UDP.
//! * `knowledge`   - keyword search over the C-130J manual text.
//! * `checklist`   - loads checklists from `checklists/*.toml` and tracks progress.
//! * `query_model` - talks to the Claude API and executes the tools Claude calls.
//! * `callouts`    - proactive rule-based callouts (altitude, gear, approach, takeoff).
//! * `voice`       - push-to-talk, speech-to-text, text-to-speech.

mod callouts;
mod checklist;
mod knowledge;
mod query_model;
mod telemetry;
mod voice;

use std::io::Write;
use std::sync::Arc;

use anyhow::Result;
use tokio::io::{AsyncBufReadExt, BufReader};

#[tokio::main]
async fn main() -> Result<()> {
    // Which mode? First command-line argument, if any.
    let mode = std::env::args().nth(1);

    // Start listening for DCS telemetry on the loopback interface. This returns
    // immediately; a background task keeps `state` updated with the newest packet.
    let state = telemetry::spawn_listener("127.0.0.1:7777").await?;

    // `watch` is a pure diagnostic: it needs neither the manual nor an API key.
    if mode.as_deref() == Some("watch") {
        return telemetry::watch(state).await;
    }

    // Load everything the assistant needs.
    // The manual text is produced from the PDF with `pdftotext` (see docs/USER_GUIDE.md).
    let manual = Arc::new(knowledge::Manual::load("data/c130j_manual.txt")?);
    let client = query_model::Client::from_env()?; // reads ANTHROPIC_API_KEY
    let runner = checklist::Runner::new(checklist::load_dir("checklists")?);
    let convo_state = state.clone(); // second handle for the callout monitor
    let mut convo = query_model::Conversation::new(client, state, manual, runner);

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

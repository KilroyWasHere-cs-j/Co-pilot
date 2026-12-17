//! Receives live data from DCS.
//!
//! DCS runs `lua/copilot_export.lua` (loaded from your `Export.lua`). Four times a
//! second that script sends one UDP packet to 127.0.0.1:7777 containing a JSON object:
//!
//! ```json
//! {"t":123.4, "alt_msl_m":1500.0, "ias_ms":95.2, ...,
//!  "cockpit": {"eng1":0.5, "gear_lever":0.0, "landing_left":1.0, ...}}
//! ```
//!
//! This module binds that UDP port and keeps the *latest* packet in shared memory.
//! Older packets are discarded - we only ever care about "what is true right now".

use std::sync::{Arc, RwLock};

use anyhow::Result;
use serde_json::Value;
use tokio::net::UdpSocket;

/// The newest telemetry packet, shared between the UDP task (writer) and everything
/// else (readers). It is kept as free-form JSON on purpose: adding a new value on the
/// Lua side needs no Rust change - a checklist rule or Claude can use it immediately.
///
/// `Arc` = shared ownership across tasks; `RwLock` = many readers OR one writer.
/// The value is `Value::Null` until the first packet arrives (e.g. DCS not running).
pub type SharedState = Arc<RwLock<Value>>;

/// Binds the UDP socket and starts a background task that updates the shared state.
pub async fn spawn_listener(addr: &str) -> Result<SharedState> {
    let sock = UdpSocket::bind(addr).await?;
    let state: SharedState = Arc::new(RwLock::new(Value::Null));
    let out = state.clone(); // the background task gets its own handle to the same data

    tokio::spawn(async move {
        // Packets are small (< 1 KB); 8 KB is generous headroom.
        let mut buf = vec![0u8; 8192];
        loop {
            // A receive error (rare) just skips that packet.
            let Ok(n) = sock.recv(&mut buf).await else { continue };
            // A malformed packet is ignored rather than wiping the good previous state.
            if let Ok(v) = serde_json::from_slice::<Value>(&buf[..n]) {
                *out.write().unwrap() = v;
            }
        }
    });
    Ok(state)
}

/// `cargo run -- watch`: prints each cockpit value whenever it changes.
///
/// Use it to calibrate checklists: flip a switch in the cockpit, see what number it
/// reports, and put that number in the checklist's `auto` rule.
pub async fn watch(state: SharedState) -> Result<()> {
    println!("Watching cockpit values from DCS on UDP 7777 (Ctrl+C to quit)...");
    let mut last = Value::Null;
    loop {
        // Poll the shared state 10x/second and diff against what we printed last.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let cur = state.read().unwrap().get("cockpit").cloned().unwrap_or(Value::Null);
        if cur == last {
            continue;
        }
        if let (Some(c), Some(l)) = (cur.as_object(), last.as_object()) {
            // Print only the entries that changed, as "name: old -> new".
            for (k, v) in c {
                if l.get(k) != Some(v) {
                    println!("{k}: {} -> {v}", l.get(k).map_or("-".into(), |x| x.to_string()));
                }
            }
        } else if cur.is_object() {
            // First packet ever: show everything once.
            println!("initial: {cur}");
        }
        last = cur;
    }
}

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
//! Older packets are discarded - we only ever care about "what is true right now". Packets are
//! MERGED key-by-key into the stored state (not replaced), then derived values (nav, gauges, CNI
//! screen) are recomputed - see derive.rs.

use std::io::Write;
use std::sync::{Arc, RwLock};

use crate::module_map::ModuleMap;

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
pub async fn spawn_listener(addr: &str, map: Arc<ModuleMap>) -> Result<SharedState> {
    let sock = UdpSocket::bind(addr).await?;
    let state: SharedState = Arc::new(RwLock::new(Value::Null));
    let out = state.clone(); // the background task gets its own handle to the same data

    tokio::spawn(async move {
        // Packets can carry the CNI screen text and route (a few KB); allow the UDP maximum.
        let mut buf = vec![0u8; 65535];
        loop {
            // A receive error (rare) just skips that packet.
            let Ok(n) = sock.recv(&mut buf).await else { continue };
            // A malformed packet is ignored rather than wiping the good previous state.
            if let Ok(Value::Object(new)) = serde_json::from_slice::<Value>(&buf[..n]) {
                let mut st = out.write().unwrap();
                // MERGE, don't replace: the Lua attaches slow-changing data (`ind`, `route`) to only
                // some packets, and we keep the last copy until a newer one arrives.
                if !st.is_object() {
                    *st = Value::Object(Default::default());
                }
                let obj = st.as_object_mut().unwrap();
                for (k, v) in new {
                    obj.insert(k, v);
                }
                crate::derive::apply(&mut st, &map);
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
    let _ = &state;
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

/// `cargo run -- dump`: once a second, records the CNI-MU screen, gauge values and engine values the
/// Lua is sending to `data/dump.txt` (overwritten each run), so it can be
/// read after the flight; the screen gets one short line per sample. Use it on a live sim to check that the parsing assumptions hold: is the
/// screen text split into the blocks we expect, do the gauges show plausible numbers, do the
/// engine parameters move when you start an engine?
pub async fn dump(state: SharedState) -> Result<()> {
    let mut file = std::fs::File::create("data/dump.txt")?;
    println!("Recording full detail to data/dump.txt once a second (Ctrl+C to quit)...");
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let report = dump_report(&state.read().unwrap().clone());
        println!("{}", dump_line(&state.read().unwrap()));
        // Written straight through (no buffering), so Ctrl+C loses nothing.
        writeln!(file, "{report}")?;
    }
}

/// Indicator ids of the displays that could show a threat warning: HUD, plus the head-down displays that carry the radar and RWR overlay.
pub fn threat_ids(map: &ModuleMap) -> Vec<usize> {
    map.indicators
        .iter()
        .enumerate()
        .filter(|(_, path)| {
            let p = path.to_lowercase();
            ["hud", "init_hdd_"].iter().any(|k| p.contains(k))
        })
        .map(|(i, _)| i + 1)
        .collect()
}

/// `cargo run -- threats`: writes everything threat-related to `data/threats.txt` whenever it changes,
/// so we can learn what a missile launch or radar lock looks like. The screen shows only changes to the
/// warning data and countermeasure counts.
pub async fn threats(state: SharedState) -> Result<()> {
    let mut file = std::fs::File::create("data/threats.txt")?;
    println!("Recording threat data to data/threats.txt (Ctrl+C to quit)...");
    let (mut last_full, mut last_short, mut warned) = (String::new(), String::new(), false);
    loop {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        let s = state.read().unwrap().clone();
        if s.is_null() {
            continue;
        }
        if !warned && s["exporter"].as_u64().unwrap_or(1) < 3 {
            println!("DCS is running an old export script. Leave the mission or server and join again.");
            warned = true;
        }
        let short = format!("tws={} snares={} sensor_export={}", s["tws"], s["snares"], s["sensor_export"]);
        let full = format!("{short}\nind={}", s["ind"]);
        if full == last_full {
            continue;
        }
        writeln!(file, "--- t={} ---\n{full}", s["t"])?;
        if short != last_short {
            println!("t={} {short}", s["t"]);
            last_short = short;
        }
        last_full = full;
    }
}

/// The one-line screen summary of a sample: enough to see that data is flowing.
fn dump_line(s: &Value) -> String {
    if s.is_null() {
        return "(no telemetry yet)".into();
    }
    let has = |k: &str| if s.get(k).is_some() { "yes" } else { "no" };
    let title: String = s["cni"]["text"].as_str().unwrap_or("-").chars().take(30).collect();
    format!("t={}  cockpit:{}  gauges:{}  engine:{}  route:{}  cni: {title}", s["t"], has("cockpit"), has("gauge"), has("engine"), has("route"))
}

/// The text of one `dump` sample.
fn dump_report(s: &Value) -> String {
    if s.is_null() {
        return "(no telemetry yet)".into();
    }
    let mut out = vec![format!("--- t={} ---", s.get("t").map_or("?".into(), |t| t.to_string()))];
    // Position and cockpit switches too: they show which parts of the exporter are working.
    for key in ["pos_x", "pos_z", "cockpit", "route", "route_debug", "cni", "gauge", "engine", "nav", "ind"] {
        match s.get(key) {
            Some(v) if key == "cni" => {
                out.push(format!("cni text : {}", v["text"]));
                out.push(format!("cni blocks ({}): {}", v["blocks"].as_array().map_or(0, |b| b.len()), v["blocks"]));
            }
            Some(v) => out.push(format!("{key:8} : {v}")),
            None => out.push(format!("{key:8} : (none)")),
        }
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn threat_screens_exist_in_the_real_module() {
        let Ok(map) = ModuleMap::load() else { return };
        let ids = threat_ids(&map);
        println!("threat ids: {ids:?}");
        assert_eq!(ids.len(), 6, "two HUDs and four head-down displays: {ids:?}");
    }
    use crate::cni::CniLink;
    use crate::module_map::ModuleMap;
    use serde_json::json;

    /// Everything between the (pretend) sim and the shared state, over real UDP sockets:
    /// a packet shaped like the Lua's output goes in; derived nav / gauge / cni values come out,
    /// and slow-changing data survives packets that don't repeat it (the merge behaviour).
    #[tokio::test]
    async fn udp_packets_are_merged_and_derived_values_appear() {
        let map = Arc::new(ModuleMap {
            indicators: vec!["CNI_MU/init_pilot.lua".into(), "Overhead/init_apu_ng.lua".into()],
            ..Default::default()
        });
        let state = spawn_listener("127.0.0.1:47777", map).await.unwrap();
        let tx = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let send = |v: Value| tx.send_to(v.to_string().as_bytes(), "127.0.0.1:47777").unwrap();

        // Packet 1: position + route + slow indicator text (as the Lua sends every 0.5-2 s).
        send(json!({
            "t": 1.0, "heading_rad": 0.0, "pos_x": 0.0, "pos_z": 0.0, "gs_ms": 150.0,
            "route": {"goto": 1, "pts": [[0.0, 18520.0]]},
            "ind": {"0": "-----\nGUID\nLEGS\n-----\nGUID\n1/4", "1": "-----\nGUID\n 100"},
        }));
        // Packet 2: a fast packet WITHOUT route/ind. They must not disappear.
        send(json!({"t": 1.25, "heading_rad": 0.0, "pos_x": 0.0, "pos_z": 9260.0, "gs_ms": 150.0}));

        let mut got = Value::Null;
        for _ in 0..40 {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            got = state.read().unwrap().clone();
            if got["t"] == 1.25 {
                break;
            }
        }
        assert_eq!(got["t"], 1.25, "second packet never arrived: {got}");
        // 10 nm route, we've flown 5 nm east: 5 nm left, bearing 090, dead ahead? heading north so 90 right.
        assert!((got["nav"]["dist_nm"].as_f64().unwrap() - 5.0).abs() < 0.01, "{got}");
        assert_eq!(got["gauge"]["apu_ng"], 100.0);
        assert_eq!(got["cni"]["text"], "LEGS | 1/4");
    }

    /// Key presses go out as the exact lines the Lua parses, with the real device/command ids.
    #[test]
    fn cni_presses_reach_a_listener_as_press_lines() {
        let Ok(map) = ModuleMap::load() else { return };
        let rx = std::net::UdpSocket::bind("127.0.0.1:47778").unwrap();
        rx.set_read_timeout(Some(std::time::Duration::from_secs(2))).unwrap();
        let link = CniLink::with_addr(Arc::new(map), "127.0.0.1:47778").unwrap();
        link.press(&["LEGS".into(), "L1".into()]).unwrap();
        let mut buf = [0u8; 256];
        let n = rx.recv(&mut buf).unwrap();
        let text = String::from_utf8_lossy(&buf[..n]).to_string();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        assert!(lines[0].starts_with("press 25 30") && lines[1] == "press 25 3001", "{text}");
    }
}

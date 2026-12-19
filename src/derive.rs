//! Turns raw telemetry into the friendlier values everything else uses.
//!
//! Called once for every packet received (see telemetry.rs). It adds three derived objects to the
//! shared state, so checklists (`auto` rules), callouts, voice answers and the AI prompt can all use
//! them without knowing how they were produced:
//!
//! * `nav`   - distance/bearing/ETE to the active route waypoint (see nav.rs)
//! * `gauge` - numbers read off the overhead digital gauges, e.g. `gauge.apu_ng`, `gauge.fuel_1`
//! * `cni`   - the CNI-MU screen text as `blocks` (list of strings) and joined `text`
//!
//! The raw material is `ind`: `{ "<indicator id>": "<raw list_indication text>" }`, sent by the Lua.

use serde_json::{Map, Value, json};

use crate::cni::blocks;
use crate::module_map::ModuleMap;
use crate::nav;

/// Indicator ids the Lua should read back: the pilot's CNI-MU screen plus every overhead
/// digital gauge. (Engine NG/MGT/torque are on the HDD displays, which are drawn graphically
/// and are not available this way.)
pub fn watch_ids(map: &ModuleMap) -> Vec<usize> {
    let mut ids: Vec<usize> = map
        .indicators
        .iter()
        .enumerate()
        .filter(|(_, p)| p.starts_with("Overhead/init_") || p.contains("CNI_MU/init_pilot.lua"))
        .map(|(i, _)| i)
        .collect();
    ids.sort_unstable();
    ids
}

/// First number found in some text: "  12.5 PSI" -> 12.5, "---" -> None.
pub fn first_number(text: &str) -> Option<f64> {
    text.split_whitespace().find_map(|tok| {
        let t = tok.trim_matches(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-'));
        t.parse::<f64>().ok()
    })
}

/// Gauge name from an indicator init-file path: "Overhead/init_apu_ng.lua" -> "apu_ng".
fn gauge_name(path: &str) -> Option<String> {
    let file = path.strip_prefix("Overhead/")?;
    Some(file.strip_prefix("init_")?.strip_suffix(".lua")?.to_string())
}

/// The CNI screen as readable text: the raw blocks also hold element GUIDs, the empty scratchpad's
/// element name and "children are {" nesting markers (all seen live).
fn readable(blocks: &[String]) -> String {
    blocks
        .iter()
        .filter(|b| !(b.starts_with('{') && b.ends_with('}')) && *b != "cni_scratchpad" && *b != "children are {")
        .map(|b| b.trim_end_matches('}').trim_end())
        .filter(|b| !b.is_empty())
        .collect::<Vec<_>>()
        .join(" | ")
}

/// The module's engine parameters read 0 for everything from the export environment (seen live,
/// taxiing). Oil quantity is never really zero on all four, so that means "no data": drop the block
/// rather than let checklists report a disagreement or the AI quote zeros.
fn drop_dead_engine_data(state: &mut Value) {
    let dead = (1..=4).all(|n| state["engine"][format!("oil_qty{n}")].as_f64() == Some(0.0));
    if dead {
        if let Some(o) = state.as_object_mut() {
            o.remove("engine");
        }
    }
}

/// Updates `state` in place. Safe to call on any packet; missing inputs just mean fewer outputs.
pub fn apply(state: &mut Value, map: &ModuleMap) {
    nav::derive(state);
    drop_dead_engine_data(state);

    crate::fuel::track(state);

    let Some(ind) = state.get("ind").and_then(Value::as_object).cloned() else { return };

    let mut gauges = Map::new();
    for (id, path) in map.indicators.iter().enumerate() {
        let Some(raw) = ind.get(&id.to_string()).and_then(Value::as_str) else { continue };
        if let Some(name) = gauge_name(path) {
            // For multi-line blocks the first line is the element name; numbers live after it.
            let text = blocks(raw).join(" ");
            if let Some(n) = first_number(&text) {
                gauges.insert(name, json!(n));
            }
        } else if path.contains("CNI_MU/init_pilot.lua") {
            let b = blocks(raw);
            nav::remember_active_leg(state, &b);
            if let Some(obj) = state.as_object_mut() {
                obj.insert("cni".into(), json!({"text": readable(&b), "blocks": b}));
            }
        }
    }
    if let Some(obj) = state.as_object_mut() {
        if !gauges.is_empty() {
            obj.insert("gauge".into(), Value::Object(gauges));
        }
    }
}

/// A copy of the state without the bulky raw material (`ind`, `route`), for putting in AI prompts.
pub fn brief(state: &Value) -> Value {
    let mut v = state.clone();
    if let Some(o) = v.as_object_mut() {
        o.remove("ind");
        o.remove("route");
        if let Some(c) = o.get_mut("cni").and_then(Value::as_object_mut) {
            c.remove("blocks");
        }
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map() -> ModuleMap {
        ModuleMap {
            indicators: vec!["HDD/init_hdd_1.lua".into(), "CNI_MU/init_pilot.lua".into(), "Overhead/init_apu_ng.lua".into(), "Overhead/init_fuel_1.lua".into()],
            ..Default::default()
        }
    }

    #[test]
    fn numbers_are_pulled_out_of_gauge_text() {
        assert_eq!(first_number("  12.5 PSI"), Some(12.5));
        assert_eq!(first_number("100"), Some(100.0));
        assert_eq!(first_number("---"), None);
        assert_eq!(first_number("-3"), Some(-3.0));
    }

    #[test]
    fn watch_list_has_cni_and_overhead_gauges_only() {
        assert_eq!(watch_ids(&map()), vec![1, 2, 3]);
    }

    #[test]
    fn cni_noise_and_dead_engine_data_are_removed() {
        let b: Vec<String> = ["{D4AE-1}", "IFF", "children are {", "OFF", "ON }", "cni_scratchpad"].map(String::from).to_vec();
        assert_eq!(readable(&b), "IFF | OFF | ON");

        let zero = json!({"oil_qty1": 0.0, "oil_qty2": 0.0, "oil_qty3": 0.0, "oil_qty4": 0.0, "ng1": 0.0});
        let mut s = json!({ "engine": zero });
        apply(&mut s, &map());
        assert!(s.get("engine").is_none());
        let mut live = json!({"engine": {"oil_qty1": 40.0, "ng1": 0.0}});
        apply(&mut live, &map());
        assert!(live.get("engine").is_some());
    }

    #[test]
    fn gauges_and_cni_are_derived_from_raw_indications() {
        let mut s = json!({"ind": {
            "1": "-----\nGUID\nLEGS\n-----\nGUID\n1/4",
            "2": "-----\nGUID\n 100",
            "3": "-----\nGUID\n 5400"
        }});
        apply(&mut s, &map());
        assert_eq!(s["gauge"]["apu_ng"], 100.0);
        assert_eq!(s["gauge"]["fuel_1"], 5400.0);
        assert_eq!(s["cni"]["text"], "LEGS | 1/4");
        assert!(brief(&s).get("ind").is_none() && brief(&s)["cni"].get("blocks").is_none());
    }
}

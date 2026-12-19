//! Proactive callouts: the co-pilot speaks up without being asked.
//!
//! # Design
//! * **Rule-based, not AI.** Every callout is a deterministic check on telemetry. That keeps
//!   them instant (no network round-trip), free (no API cost) and predictable. Claude is
//!   still used for conversation; it is not in this loop.
//! * **Complements the aircraft.** The C-130J module already speaks its own ACAWS/TAWS
//!   warnings (bank angle, sink rate, too-low gear...). We add the pilot-monitoring calls it
//!   doesn't make, so you never get two voices saying the same thing.
//! * **Edge-triggered.** A callout fires when a value *crosses* a threshold between two
//!   consecutive telemetry packets ("descending through 1000 ft"), not while it merely
//!   *is* beyond it, so nothing repeats every quarter-second.
//!
//! # Pieces
//! * [`Config`]   - thresholds, loaded from `callouts.toml` (all optional, sensible defaults).
//! * [`Monitor`]  - pure state machine: `update(packet) -> Vec<Callout>`. No I/O, so it is unit-tested.
//! * [`spawn`]    - background task that feeds telemetry packets to a `Monitor` and sends
//!                  the resulting [`Callout`]s down a channel for text/voice mode to deliver.

use std::collections::HashMap;
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

use crate::telemetry::SharedState;

// Unit conversions: telemetry arrives in SI (see lua/copilot_export.lua).
const M_TO_FT: f64 = 3.28084;
const MS_TO_KT: f64 = 1.943844;
const MS_TO_FPM: f64 = 196.8504;

/// Don't treat anything below this radar altitude as "airborne" (ground/runway noise).
const AIRBORNE_AGL_FT: f64 = 50.0;
/// Ignore the "descending" requirement unless sinking faster than this, so a level fly-by
/// through an altitude doesn't trigger approach calls.
const MIN_DESCENT_FPM: f64 = 200.0;
/// A telemetry gap bigger than this (sim time) means a pause/restart/slew; reset instead
/// of comparing across it (which could fake a threshold crossing).
const MAX_GAP_S: f64 = 5.0;
/// The same callout won't repeat within this many sim-seconds (guards against jitter
/// right at a threshold).
const COOLDOWN_S: f64 = 15.0;

// ===========================================================================
// Configuration
// ===========================================================================

#[derive(Debug, Clone, Deserialize)]
#[serde(default)] // any field/section missing from the file falls back to its default
pub struct Config {
    pub enabled: bool,
    pub altitude: AltitudeCfg,
    pub approach: ApproachCfg,
    pub takeoff: TakeoffCfg,
    pub navigation: NavCfg,
    pub fuel: FuelCfg,
    pub sanity: SanityCfg,
    pub loadmaster: LoadmasterCfg,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct FuelCfg {
    /// Call an imbalance when a tank pair differs by this many pounds.
    pub imbalance_lb: f64,
}
impl Default for FuelCfg {
    fn default() -> Self {
        Self { imbalance_lb: 1500.0 }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct SanityCfg {
    /// Climbing through this radar altitude: check gear and flaps are up.
    pub cleanup_agl_ft: f64,
    /// Faster than this with the gear down.
    pub gear_max_kt: f64,
    /// Faster than this below 10,000 ft.
    pub below_10k_kt: f64,
}
impl Default for SanityCfg {
    fn default() -> Self {
        Self { cleanup_agl_ft: 1500.0, gear_max_kt: 165.0, below_10k_kt: 260.0 }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct LoadmasterCfg {
    /// Seconds-to-go calls for a waypoint whose name contains CARP or DZ.
    pub drop_calls_s: Vec<f64>,
}
impl Default for LoadmasterCfg {
    fn default() -> Self {
        Self { drop_calls_s: vec![600.0, 360.0, 60.0, 30.0, 10.0] }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct NavCfg {
    /// Distances (nm) at which to announce the approach to the active waypoint.
    pub callouts_nm: Vec<f64>,
}
impl Default for NavCfg {
    fn default() -> Self {
        Self { callouts_nm: vec![10.0, 1.0] }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct AltitudeCfg {
    pub radar_callouts_ft: Vec<f64>,
    pub passing_ft: Vec<f64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ApproachCfg {
    pub gear_check_agl_ft: f64,
    pub stable_check_agl_ft: f64,
    pub max_sink_fpm: f64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct TakeoffCfg {
    pub alive_kt: Option<f64>,
    pub v1_kt: Option<f64>,
    pub vr_kt: Option<f64>,
}

impl Default for Config {
    fn default() -> Self {
        Self { enabled: true, altitude: Default::default(), approach: Default::default(), takeoff: Default::default(), navigation: Default::default(), fuel: Default::default(), sanity: Default::default(), loadmaster: Default::default() }
    }
}
impl Default for AltitudeCfg {
    fn default() -> Self {
        Self { radar_callouts_ft: vec![1000.0, 500.0], passing_ft: vec![10000.0] }
    }
}
impl Default for ApproachCfg {
    fn default() -> Self {
        Self { gear_check_agl_ft: 1000.0, stable_check_agl_ft: 500.0, max_sink_fpm: 1000.0 }
    }
}
impl Default for TakeoffCfg {
    fn default() -> Self {
        Self { alive_kt: Some(80.0), v1_kt: None, vr_kt: None }
    }
}

impl Config {
    /// Loads `path`; a missing file means "use defaults". A file that exists but is
    /// malformed is an error (silently ignoring a typo'd config would be confusing).
    pub fn load(path: &str) -> anyhow::Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(toml::from_str(&text)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }
}

// ===========================================================================
// Output type
// ===========================================================================

/// Callouts starting with this are spoken in the loadmaster's voice.
pub const LOADMASTER: &str = "Loadmaster: ";

/// One thing to say.
#[derive(Debug, Clone, PartialEq)]
pub struct Callout {
    pub text: String,
    /// Urgent callouts interrupt whatever is being spoken; normal ones wait their turn.
    pub urgent: bool,
}

// ===========================================================================
// Telemetry snapshot (converted to pilot units)
// ===========================================================================

/// The few values the rules need, converted from SI to feet/knots/fpm.
/// Each is `Option` because the Lua may omit anything it can't read.
#[derive(Debug, Clone)]
struct Snap {
    /// Simulation time in seconds (does not advance while paused).
    t: f64,
    /// Radar altitude above ground.
    agl_ft: Option<f64>,
    /// Altitude above sea level.
    msl_ft: Option<f64>,
    ias_kt: Option<f64>,
    /// Vertical speed; negative = descending.
    vs_fpm: Option<f64>,
    /// `Some(true)` = gear lever UP. From cockpit arg 126 (UP=1.0, DOWN=0.0).
    gear_up: Option<bool>,
    /// Active waypoint number and distance to it (from the derived `nav` object).
    wpt: Option<u32>,
    wpt_nm: Option<f64>,
    heading: Option<f64>,
    /// Flap lever 0..1; 0 is taken as up.
    flaps: Option<f64>,
    total_fuel: Option<f64>,
    bingo: Option<f64>,
    imbalance_state: Value,
    /// Active leg read off the CNI: name, course, distance, and seconds to go right now.
    leg: Option<(String, f64, f64, Option<f64>)>,
}


impl Snap {
    /// Builds a snapshot from a telemetry packet. Returns `None` without a sim time.
    fn from_json(v: &Value) -> Option<Self> {
        let num = |k: &str| v.get(k).and_then(Value::as_f64);
        Some(Self {
            t: num("t")?,
            agl_ft: num("alt_agl_m").map(|m| m * M_TO_FT),
            msl_ft: num("alt_msl_m").map(|m| m * M_TO_FT),
            ias_kt: num("ias_ms").map(|m| m * MS_TO_KT),
            vs_fpm: num("vs_ms").map(|m| m * MS_TO_FPM),
            gear_up: v.pointer("/cockpit/gear_lever").and_then(Value::as_f64).map(|g| g > 0.5),
            wpt: v.pointer("/nav/wpt").and_then(Value::as_u64).map(|w| w as u32),
            wpt_nm: v.pointer("/nav/dist_nm").and_then(Value::as_f64),
            heading: v.pointer("/nav/bearing_deg").and_then(Value::as_f64),
            flaps: v.pointer("/cockpit/flap_lever").and_then(Value::as_f64),
            total_fuel: v.pointer("/gauge/total_fuel").and_then(Value::as_f64),
            bingo: v.get("bingo_lb").and_then(Value::as_f64),
            imbalance_state: serde_json::json!({"gauge": v.get("gauge")}),
            leg: v.get("cni_leg").and_then(|l| {
                let age = num("t")? - l["t"].as_f64()?;
                let secs = l["secs"].as_f64().map(|s| s - age);
                Some((l["name"].as_str()?.to_string(), l["course_deg"].as_f64()?, l["dist_nm"].as_f64()?, secs))
            }),
        })
    }
}

/// Did `prev -> cur` cross `thr` going down? (prev strictly above, cur at/below.)
fn crossed_down(prev: Option<f64>, cur: Option<f64>, thr: f64) -> bool {
    matches!((prev, cur), (Some(p), Some(c)) if p > thr && c <= thr)
}
/// Did `prev -> cur` cross `thr` going up?
fn crossed_up(prev: Option<f64>, cur: Option<f64>, thr: f64) -> bool {
    matches!((prev, cur), (Some(p), Some(c)) if p < thr && c >= thr)
}

// ===========================================================================
// The monitor
// ===========================================================================

pub struct Monitor {
    cfg: Config,
    /// The previous packet, for edge detection.
    prev: Option<Snap>,
    /// When (sim time) each callout key last fired, for the cooldown.
    last_fired: HashMap<String, f64>,
}

impl Monitor {
    pub fn new(cfg: Config) -> Self {
        Self { cfg, prev: None, last_fired: HashMap::new() }
    }

    /// Feed one telemetry packet; get back any callouts it triggers (usually none).
    pub fn update(&mut self, packet: &Value) -> Vec<Callout> {
        let Some(cur) = Snap::from_json(packet) else { return vec![] };
        if !self.cfg.enabled {
            return vec![];
        }
        // Always remember this packet as "previous" for next time, and get the old one.
        let Some(prev) = self.prev.replace(cur.clone()) else { return vec![] };

        // Time went backwards (mission restart) or jumped (pause/slew): the comparison is meaningless.
        if cur.t < prev.t || cur.t - prev.t > MAX_GAP_S {
            return vec![];
        }

        let mut out = Vec::new();
        self.approach_calls(&prev, &cur, &mut out);
        self.passing_calls(&prev, &cur, &mut out);
        self.takeoff_calls(&prev, &cur, &mut out);
        self.nav_calls(&prev, &cur, &mut out);
        self.sequence_calls(&prev, &cur, &mut out);
        self.fuel_calls(&prev, &cur, &mut out);
        self.sanity_calls(&prev, &cur, &mut out);
        self.drop_calls(&prev, &cur, &mut out);
        out
    }

    /// Cooldown gate: true (and records the time) if `key` hasn't fired recently.
    fn allow(&mut self, key: String, t: f64) -> bool {
        match self.last_fired.get(&key) {
            Some(&last) if t - last < COOLDOWN_S => false,
            _ => {
                self.last_fired.insert(key, t);
                true
            }
        }
    }

    /// Radar-altitude callouts on descent, plus the gear and stable-approach checks that
    /// piggy-back on particular altitudes. All parts at one crossing are merged into a single
    /// utterance so an urgent warning never cuts off its own altitude call.
    fn approach_calls(&mut self, prev: &Snap, cur: &Snap, out: &mut Vec<Callout>) {
        // Must be airborne and clearly descending, else a flat pass or a go-around climb-out would trigger.
        let descending = cur.vs_fpm.is_some_and(|v| v < -MIN_DESCENT_FPM);
        let airborne = cur.agl_ft.is_some_and(|a| a > AIRBORNE_AGL_FT);
        if !(descending && airborne) {
            return;
        }

        // Every altitude we care about, de-duplicated, highest first.
        let a = self.cfg.approach.clone();
        let mut thresholds = self.cfg.altitude.radar_callouts_ft.clone();
        thresholds.extend([a.gear_check_agl_ft, a.stable_check_agl_ft]);
        thresholds.sort_by(|x, y| y.total_cmp(x));
        thresholds.dedup();

        for thr in thresholds {
            if !crossed_down(prev.agl_ft, cur.agl_ft, thr) {
                continue;
            }
            let mut parts = Vec::new();
            let mut urgent = false;

            if self.cfg.altitude.radar_callouts_ft.contains(&thr) {
                parts.push(format!("{} feet", number_words(thr as u32)));
            }
            if thr == a.gear_check_agl_ft && cur.gear_up == Some(true) {
                parts.push("Gear is up".into());
                urgent = true;
            }
            if thr == a.stable_check_agl_ft {
                // `vs_fpm` is negative when descending; compare its magnitude.
                let sink = -cur.vs_fpm.unwrap_or(0.0);
                if sink > a.max_sink_fpm {
                    parts.push(format!("Sink rate {}, unstable", round_to(sink, 100.0)));
                    urgent = true;
                }
            }
            if !parts.is_empty() && self.allow(format!("agl{thr}"), cur.t) {
                out.push(Callout { text: parts.join(". "), urgent });
            }
        }
    }

    /// "Waypoint 3, ten miles" as the active waypoint gets close. Edge-triggered, and only while the
    /// active waypoint is unchanged between the two packets (so sequencing to the next waypoint
    /// can't look like a sudden jump in distance).
    fn nav_calls(&mut self, prev: &Snap, cur: &Snap, out: &mut Vec<Callout>) {
        let (Some(w), true) = (cur.wpt, cur.wpt == prev.wpt) else { return };
        for thr in self.cfg.navigation.callouts_nm.clone() {
            if crossed_down(prev.wpt_nm, cur.wpt_nm, thr) && self.allow(format!("nav{w}_{thr}"), cur.t) {
                let dist = if thr <= 1.0 { "one mile".to_string() } else { format!("{} miles", number_words_any(thr)) };
                out.push(Callout { text: format!("Waypoint {w}, {dist}"), urgent: false });
            }
        }
    }

    /// Announces the new leg when the active waypoint changes (route), or the leg on the CNI does.
    fn sequence_calls(&mut self, prev: &Snap, cur: &Snap, out: &mut Vec<Callout>) {
        let text = match (prev.wpt, cur.wpt, &prev.leg, &cur.leg) {
            (Some(a), Some(b), ..) if a != b => match (cur.heading, cur.wpt_nm) {
                (Some(h), Some(d)) => Some(format!("Next waypoint {b}, heading {h:03.0}, {d:.0} miles")),
                _ => Some(format!("Next waypoint {b}")),
            },
            (None, None, Some(a), Some(b)) if a.0 != b.0 => Some(format!("Next leg {}, course {:03.0}, {:.0} miles", b.0, b.1, b.2)),
            _ => None,
        };
        if let Some(text) = text {
            if self.allow(format!("seq{text}"), cur.t) {
                out.push(Callout { text, urgent: false });
            }
        }
    }

    fn fuel_calls(&mut self, prev: &Snap, cur: &Snap, out: &mut Vec<Callout>) {
        if cur.bingo.is_some_and(|b| crossed_down(prev.total_fuel, cur.total_fuel, b)) && self.allow("bingo".into(), cur.t) {
            out.push(Callout { text: "Bingo fuel".into(), urgent: true });
        }
        let limit = self.cfg.fuel.imbalance_lb;
        if crate::fuel::imbalance(&prev.imbalance_state, limit).is_none() {
            if let Some(i) = crate::fuel::imbalance(&cur.imbalance_state, limit) {
                if self.allow("imbalance".into(), cur.t) {
                    out.push(Callout { text: format!("Fuel imbalance, {i}"), urgent: false });
                }
            }
        }
    }

    /// Things a second pair of eyes catches: left-out gear or flaps, and too fast for where we are.
    fn sanity_calls(&mut self, prev: &Snap, cur: &Snap, out: &mut Vec<Callout>) {
        let c = self.cfg.sanity.clone();
        let airborne = cur.agl_ft.is_some_and(|a| a > AIRBORNE_AGL_FT);
        let gear_down = cur.gear_up == Some(false);
        if crossed_up(prev.agl_ft, cur.agl_ft, c.cleanup_agl_ft) && cur.vs_fpm.is_some_and(|v| v > MIN_DESCENT_FPM) {
            let mut left_out = Vec::new();
            if gear_down {
                left_out.push("gear's still down");
            }
            if cur.flaps.is_some_and(|f| f > 0.05) {
                left_out.push("flaps are still out");
            }
            if !left_out.is_empty() && self.allow("cleanup".into(), cur.t) {
                out.push(Callout { text: format!("Check, {}", left_out.join(" and ")), urgent: false });
            }
        }
        if airborne && gear_down && crossed_up(prev.ias_kt, cur.ias_kt, c.gear_max_kt) && self.allow("gearspeed".into(), cur.t) {
            out.push(Callout { text: "Watch your speed, gear's down".into(), urgent: true });
        }
        if airborne && cur.msl_ft.is_some_and(|m| m < 10000.0) && crossed_up(prev.ias_kt, cur.ias_kt, c.below_10k_kt) && self.allow("10kspeed".into(), cur.t) {
            out.push(Callout { text: "Speed, we're below ten thousand".into(), urgent: false });
        }
    }

    /// Loadmaster's countdown to a drop waypoint. It comes from the CNI leg time, so it is only as
    /// fresh as the last look at LEGS page 1.
    fn drop_calls(&mut self, prev: &Snap, cur: &Snap, out: &mut Vec<Callout>) {
        let (Some((was, .., before)), Some((name, .., now))) = (&prev.leg, &cur.leg) else { return };
        if was != name || !(name.contains("CARP") || name.contains("DZ")) {
            return;
        }
        for thr in self.cfg.loadmaster.drop_calls_s.clone() {
            if crossed_down(*before, *now, thr) && self.allow(format!("drop{name}{thr}"), cur.t) {
                let left = if thr >= 120.0 { format!("{:.0} minutes", thr / 60.0) } else if thr == 60.0 { "One minute".into() } else { format!("{thr:.0} seconds") };
                out.push(Callout { text: format!("{LOADMASTER}{left} to the drop"), urgent: thr <= 60.0 });
            }
        }
    }

    /// "Passing ten thousand" when MSL altitude crosses a configured value in either direction.
    fn passing_calls(&mut self, prev: &Snap, cur: &Snap, out: &mut Vec<Callout>) {
        for thr in self.cfg.altitude.passing_ft.clone() {
            let crossed = crossed_up(prev.msl_ft, cur.msl_ft, thr) || crossed_down(prev.msl_ft, cur.msl_ft, thr);
            if crossed && self.allow(format!("msl{thr}"), cur.t) {
                out.push(Callout { text: format!("Passing {}", number_words(thr as u32)), urgent: false });
            }
        }
    }

    /// Airspeed calls on the takeoff roll. Only near the ground, so cruise-speed
    /// fluctuations through e.g. 80 kt can never trigger them.
    fn takeoff_calls(&mut self, prev: &Snap, cur: &Snap, out: &mut Vec<Callout>) {
        if !cur.agl_ft.is_some_and(|a| a < 100.0) {
            return;
        }
        let t = self.cfg.takeoff.clone();
        let mut check = |this: &mut Self, thr: Option<f64>, key: &str, text: String, urgent: bool| {
            if let Some(thr) = thr {
                if crossed_up(prev.ias_kt, cur.ias_kt, thr) && this.allow(key.into(), cur.t) {
                    out.push(Callout { text, urgent });
                }
            }
        };
        check(self, t.alive_kt, "alive", format!("{} knots, airspeed alive", t.alive_kt.unwrap_or(0.0) as u32), false);
        check(self, t.v1_kt, "v1", "V one".into(), true);
        check(self, t.vr_kt, "vr", "Rotate".into(), true);
    }
}

// ===========================================================================
// Helpers
// ===========================================================================

/// Whole number as plain words where clean (10 -> "ten"), digits otherwise.
fn number_words_any(x: f64) -> String {
    const W: [&str; 21] = [
        "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven", "twelve",
        "thirteen", "fourteen", "fifteen", "sixteen", "seventeen", "eighteen", "nineteen", "twenty",
    ];
    let n = x.round() as usize;
    W.get(n).map_or_else(|| n.to_string(), |w| w.to_string())
}

/// Rounds `x` to the nearest multiple of `step` (for speaking "1,200" not "1187").
fn round_to(x: f64, step: f64) -> u32 {
    ((x / step).round() * step) as u32
}

/// Speaks a number the way pilots do: 500 -> "five hundred", 10000 -> "ten thousand",
/// 1500 -> "one thousand five hundred". Only handles multiples of 100 cleanly (that is
/// all altitudes/sink rates are rounded to); other values fall back to digits.
fn number_words(n: u32) -> String {
    const ONES: [&str; 20] = [
        "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven", "twelve",
        "thirteen", "fourteen", "fifteen", "sixteen", "seventeen", "eighteen", "nineteen",
    ];
    const TENS: [&str; 10] = ["", "", "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety"];
    let below_100 = |x: u32| -> String {
        if x < 20 { ONES[x as usize].to_string() } else if x % 10 == 0 { TENS[(x / 10) as usize].to_string() } else { format!("{}-{}", TENS[(x / 10) as usize], ONES[(x % 10) as usize]) }
    };
    if n % 100 != 0 || n >= 100_000 || n == 0 {
        return n.to_string(); // not a clean hundreds value: speak digits
    }
    let (thousands, hundreds) = (n / 1000, (n % 1000) / 100);
    let mut parts = Vec::new();
    if thousands > 0 {
        parts.push(format!("{} thousand", below_100(thousands)));
    }
    if hundreds > 0 {
        parts.push(format!("{} hundred", ONES[hundreds as usize]));
    }
    parts.join(" ")
}

// ===========================================================================
// Background task
// ===========================================================================

/// Starts the monitor task and returns the channel its callouts arrive on.
/// The caller decides how to deliver them (print in text mode, speak in voice mode).
pub fn spawn(state: SharedState, cfg: Config) -> UnboundedReceiver<Callout> {
    let (tx, rx) = unbounded_channel();
    tokio::spawn(async move {
        let mut monitor = Monitor::new(cfg);
        let mut debrief = crate::debrief::Tracker::default();
        let mut last_t = f64::NAN; // sim time of the last packet we processed
        loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let packet = state.read().unwrap().clone();
            // Only act on NEW packets: DCS sends ~4/s but we poll 10/s, and a stale
            // packet processed twice would look like "no change" and wreck edge detection.
            let Some(t) = packet.get("t").and_then(Value::as_f64) else { continue };
            if t == last_t {
                continue;
            }
            last_t = t;
            if let Some(report) = debrief.update(&packet) {
                if let Some(o) = state.write().unwrap().as_object_mut() {
                    o.insert("debrief".into(), report);
                }
            }
            // The rules keep running while muted, so unmuting doesn't replay old crossings.
            let muted = packet["muted"] == true;
            for c in monitor.update(&packet).into_iter().filter(|_| !muted) {
                if tx.send(c).is_err() {
                    return; // receiver dropped: program is shutting down
                }
            }
        }
    });
    rx
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Builds a packet in the SI units the Lua sends, from pilot units.
    fn pkt(t: f64, agl_ft: f64, msl_ft: f64, ias_kt: f64, vs_fpm: f64, gear_lever: f64) -> Value {
        json!({
            "t": t,
            "alt_agl_m": agl_ft / M_TO_FT,
            "alt_msl_m": msl_ft / M_TO_FT,
            "ias_ms": ias_kt / MS_TO_KT,
            "vs_ms": vs_fpm / MS_TO_FPM,
            "cockpit": {"gear_lever": gear_lever},
        })
    }

    /// Feeds packets and collects every callout produced.
    fn run(packets: &[Value]) -> Vec<Callout> {
        let mut m = Monitor::new(Config::default());
        packets.iter().flat_map(|p| m.update(p)).collect()
    }

    #[test]
    fn gear_left_down_on_climb_out_is_called() {
        let out = run(&[pkt(0.0, 1400.0, 3000.0, 140.0, 1500.0, 0.0), pkt(0.25, 1510.0, 3110.0, 140.0, 1500.0, 0.0)]);
        assert_eq!(out, vec![Callout { text: "Check, gear's still down".into(), urgent: false }]);
    }

    #[test]
    fn sequencing_bingo_and_drop_countdown_are_called() {
        let leg = |name: &str, secs: u32, t: f64| json!({"name": name, "course_deg": 88.0, "dist_nm": 3.0, "secs": secs, "t": t});
        let p = |t: f64, fuel: f64, l: Value| json!({"t": t, "bingo_lb": 6000.0, "gauge": {"total_fuel": fuel}, "cni_leg": l});
        let out = run(&[p(0.0, 6010.0, leg("CARP1", 61, 0.0)), p(2.0, 5990.0, leg("CARP1", 61, 0.0)), p(3.0, 5990.0, leg("W3", 500, 3.0))]);
        let said: Vec<&str> = out.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(said, ["Bingo fuel", "Loadmaster: One minute to the drop", "Next leg W3, course 088, 3 miles"]);
    }

    #[test]
    fn number_words_sound_right() {
        assert_eq!(number_words(500), "five hundred");
        assert_eq!(number_words(1000), "one thousand");
        assert_eq!(number_words(10000), "ten thousand");
        assert_eq!(number_words(1500), "one thousand five hundred");
        assert_eq!(number_words(18000), "eighteen thousand");
        assert_eq!(number_words(123), "123"); // not a clean value -> digits
    }

    #[test]
    fn radar_callout_on_descent_through_1000() {
        let out = run(&[pkt(0.0, 1100.0, 3000.0, 150.0, -700.0, 0.0), pkt(0.25, 990.0, 2890.0, 150.0, -700.0, 0.0)]);
        assert_eq!(out, vec![Callout { text: "one thousand feet".into(), urgent: false }]);
    }

    #[test]
    fn gear_up_at_1000_is_urgent_and_merged_with_altitude() {
        let out = run(&[pkt(0.0, 1100.0, 3000.0, 150.0, -700.0, 1.0), pkt(0.25, 990.0, 2890.0, 150.0, -700.0, 1.0)]);
        assert_eq!(out.len(), 1);
        assert!(out[0].urgent && out[0].text == "one thousand feet. Gear is up", "{out:?}");
    }

    #[test]
    fn no_approach_calls_when_climbing_or_level() {
        // Climbing up through 1000 ft AGL: the crossing is upward, so nothing.
        assert!(run(&[pkt(0.0, 900.0, 3000.0, 150.0, 1500.0, 0.0), pkt(0.25, 1010.0, 3110.0, 150.0, 1500.0, 0.0)]).is_empty());
        // Level flight dipping through 1000 (vs ~ 0) is not an approach.
        assert!(run(&[pkt(0.0, 1010.0, 3000.0, 150.0, -50.0, 0.0), pkt(0.25, 990.0, 2980.0, 150.0, -50.0, 0.0)]).is_empty());
    }

    #[test]
    fn unstable_sink_at_500() {
        let out = run(&[pkt(0.0, 520.0, 2000.0, 140.0, -1500.0, 0.0), pkt(0.25, 490.0, 1970.0, 140.0, -1480.0, 0.0)]);
        assert_eq!(out.len(), 1);
        assert!(out[0].urgent && out[0].text.contains("five hundred feet") && out[0].text.contains("Sink rate 1500"), "{out:?}");
    }

    #[test]
    fn passing_ten_thousand_both_ways() {
        let up = run(&[pkt(0.0, 9000.0, 9990.0, 200.0, 1500.0, 1.0), pkt(0.25, 9010.0, 10005.0, 200.0, 1500.0, 1.0)]);
        assert_eq!(up[0].text, "Passing ten thousand");
        let down = run(&[pkt(0.0, 9000.0, 10010.0, 200.0, -1500.0, 1.0), pkt(0.25, 8990.0, 9995.0, 200.0, -1500.0, 1.0)]);
        assert_eq!(down[0].text, "Passing ten thousand");
    }

    #[test]
    fn takeoff_alive_only_on_the_ground() {
        let roll = run(&[pkt(0.0, 5.0, 100.0, 78.0, 0.0, 0.0), pkt(0.25, 5.0, 100.0, 82.0, 0.0, 0.0)]);
        assert_eq!(roll[0].text, "80 knots, airspeed alive");
        // Same speeds at altitude: no callout.
        assert!(run(&[pkt(0.0, 5000.0, 6000.0, 78.0, 0.0, 0.0), pkt(0.25, 5000.0, 6000.0, 82.0, 0.0, 0.0)]).is_empty());
    }

    #[test]
    fn v1_and_rotate_only_when_configured() {
        let mut cfg = Config::default();
        cfg.takeoff.vr_kt = Some(110.0);
        let mut m = Monitor::new(cfg);
        m.update(&pkt(0.0, 5.0, 100.0, 108.0, 0.0, 0.0));
        let out = m.update(&pkt(0.25, 5.0, 100.0, 112.0, 0.0, 0.0));
        assert_eq!(out, vec![Callout { text: "Rotate".into(), urgent: true }]);
    }

    #[test]
    fn time_jump_resets_instead_of_faking_a_crossing() {
        // 60 s gap (pause/slew) between packets that straddle 1000 ft: must be ignored.
        assert!(run(&[pkt(0.0, 1100.0, 3000.0, 150.0, -700.0, 0.0), pkt(60.0, 990.0, 2890.0, 150.0, -700.0, 0.0)]).is_empty());
    }

    #[test]
    fn cooldown_suppresses_jitter_at_threshold() {
        let out = run(&[
            pkt(0.0, 1010.0, 3000.0, 150.0, -700.0, 0.0),
            pkt(0.25, 995.0, 3000.0, 150.0, -700.0, 0.0), // fires
            pkt(0.5, 1005.0, 3000.0, 150.0, -700.0, 0.0), // bounce back up
            pkt(0.75, 995.0, 3000.0, 150.0, -700.0, 0.0), // crosses again within cooldown: suppressed
        ]);
        assert_eq!(out.len(), 1, "{out:?}");
    }

    #[test]
    fn waypoint_approach_calls_at_ten_and_one_mile() {
        let p = |t: f64, wpt: u64, nm: f64| json!({"t": t, "nav": {"wpt": wpt, "dist_nm": nm}});
        let out = run(&[p(0.0, 3, 10.4), p(0.25, 3, 9.9), p(0.5, 3, 5.0), p(0.75, 3, 1.02), p(1.0, 3, 0.98)]);
        let texts: Vec<_> = out.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(texts, ["Waypoint 3, ten miles", "Waypoint 3, one mile"]);
        // Sequencing to the next waypoint (a big jump in distance, new number) must not trigger anything.
        let changed = run(&[p(0.0, 3, 0.4), p(0.25, 4, 8.0), p(0.5, 4, 7.9)]);
        assert_eq!(changed.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(), ["Next waypoint 4"], "sequencing only, no distance call");
    }

    #[test]
    fn config_file_parses_and_defaults_fill_gaps() {
        let full: Config = toml::from_str(&std::fs::read_to_string("callouts.toml").unwrap()).unwrap();
        assert!(full.enabled && full.takeoff.alive_kt == Some(80.0) && full.takeoff.vr_kt.is_none());
        let partial: Config = toml::from_str("[approach]\nmax_sink_fpm = 800").unwrap();
        assert_eq!(partial.approach.max_sink_fpm, 800.0);
        assert_eq!(partial.approach.gear_check_agl_ft, 1000.0); // untouched field keeps default
    }
}

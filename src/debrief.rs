//! Post-flight debrief: watches for takeoff and touchdown and notes how the approach went.
//! The figures are kept in `state["debrief"]`, so the "debrief" command can read them.

use serde_json::{Value, json};

const M_TO_FT: f64 = 3.28084;
const MS_TO_KT: f64 = 1.943844;
const MS_TO_FPM: f64 = 196.8504;

/// Radar altitude that counts as flying, and as back on the ground (the gauge reads a few feet parked).
const FLYING_FT: f64 = 100.0;
const DOWN_FT: f64 = 25.0;

#[derive(Default)]
pub struct Tracker {
    flying: bool,
    /// (sim time, altitude ft, sink fpm, airspeed kt) of the previous packet.
    prev: Option<(f64, f64, f64, f64)>,
    report: Report,
}

#[derive(Default, Clone)]
struct Report {
    landings: u32,
    touchdown_fpm: f64,
    touchdown_kt: f64,
    /// Sink rate and gear passing 500 ft on the way down.
    at_500_fpm: Option<f64>,
    gear_up_at_500: bool,
}

impl Tracker {
    /// Feed each new packet. Returns the report to store after a touchdown.
    pub fn update(&mut self, packet: &Value) -> Option<Value> {
        let num = |p: &str| packet.pointer(p).and_then(Value::as_f64);
        let (t, agl) = (num("/t")?, num("/alt_agl_m")? * M_TO_FT);
        let cur = (t, agl, -num("/vs_ms").unwrap_or(0.0) * MS_TO_FPM, num("/ias_ms").unwrap_or(0.0) * MS_TO_KT);
        let prev = self.prev.replace(cur);
        // A restart or a slew: don't compare across it.
        let prev = prev.filter(|p| t >= p.0 && t - p.0 <= 5.0)?;
        if agl > FLYING_FT {
            self.flying = true;
        }
        if self.flying && prev.1 > 500.0 && agl <= 500.0 {
            self.report.at_500_fpm = Some(cur.2);
            self.report.gear_up_at_500 = num("/cockpit/gear_lever").is_some_and(|g| g > 0.5);
        }
        if !(self.flying && agl <= DOWN_FT) {
            return None;
        }
        self.flying = false;
        self.report.landings += 1;
        // The packet before contact: by this one the wheels have already stopped the descent.
        (self.report.touchdown_fpm, self.report.touchdown_kt) = (prev.2.max(0.0), prev.3);
        let r = self.report.clone();
        self.report.at_500_fpm = None;
        Some(json!({"landings": r.landings, "touchdown_fpm": r.touchdown_fpm.round(), "touchdown_kt": r.touchdown_kt.round(),
                    "at_500_fpm": r.at_500_fpm.map(f64::round), "gear_up_at_500": r.gear_up_at_500}))
    }
}

/// The spoken debrief. `skipped` are checklist items skipped this session.
pub fn report(state: &Value, skipped: &[String]) -> String {
    let mut out = match state.get("debrief") {
        None => "I haven't seen a landing yet.".to_string(),
        Some(d) => {
            let f = |k: &str| d[k].as_f64().unwrap_or(0.0);
            let grade = match f("touchdown_fpm") {
                x if x < 200.0 => "smooth",
                x if x < 500.0 => "firm",
                _ => "hard",
            };
            let mut s = format!("Last landing: {grade}, {:.0} feet per minute at {:.0} knots.", f("touchdown_fpm"), f("touchdown_kt"));
            match d["at_500_fpm"].as_f64() {
                Some(v) if v > 1000.0 => s.push_str(&format!(" Unstable at 500, sinking {v:.0}.")),
                Some(_) => s.push_str(" Stable at 500."),
                None => {}
            }
            if d["gear_up_at_500"] == true {
                s.push_str(" Gear was still up at 500.");
            }
            s
        }
    };
    if skipped.is_empty() {
        out.push_str(" No checklist items skipped.");
    } else {
        out.push_str(&format!(" Skipped: {}.", skipped.join(", ")));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkt(t: f64, agl_ft: f64, sink_fpm: f64) -> Value {
        json!({"t": t, "alt_agl_m": agl_ft / M_TO_FT, "vs_ms": -sink_fpm / MS_TO_FPM, "ias_ms": 120.0 / MS_TO_KT})
    }

    #[test]
    fn a_landing_is_recorded_and_described() {
        let mut t = Tracker::default();
        let mut last = None;
        for (i, (agl, sink)) in [(600.0, 700.0), (490.0, 700.0), (60.0, 500.0), (30.0, 300.0), (13.0, 0.0), (13.0, 0.0)].into_iter().enumerate() {
            last = t.update(&pkt(i as f64, agl, sink)).or(last);
        }
        let state = json!({"debrief": last.unwrap()});
        assert_eq!(report(&state, &[]), "Last landing: firm, 300 feet per minute at 120 knots. Stable at 500. No checklist items skipped.");
        assert_eq!(state["debrief"]["landings"], 1);
    }
}

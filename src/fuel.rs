//! Fuel: state and balance from the overhead gauges, a burn rate worked out from how the total
//! falls (engine fuel flow can't be read), and whether the next waypoint is reachable.
//! Quantities are pounds, as the gauges show them.

use serde_json::{Value, json};

/// Measure the burn over at least this long, so the gauge's 10 lb steps don't dominate.
const MIN_SAMPLE_S: f64 = 60.0;
/// Start a new measurement after this long, so the figure follows power changes.
const WINDOW_S: f64 = 180.0;

fn num(state: &Value, path: &str) -> Option<f64> {
    state.pointer(path)?.as_f64()
}

/// Updates `state["fuel_burn_pph"]` from the total-fuel gauge. `state["fuel_ref"]` is the sample
/// the current measurement started from.
pub fn track(state: &mut Value) {
    let (Some(t), Some(lb)) = (num(state, "/t"), num(state, "/gauge/total_fuel")) else { return };
    let start = num(state, "/fuel_ref/t").zip(num(state, "/fuel_ref/lb"));
    let Some(o) = state.as_object_mut() else { return };
    match start {
        // Time or fuel going the wrong way (restart, refuel): begin again and forget the old rate.
        Some((t0, lb0)) if t >= t0 && lb <= lb0 => {
            if t - t0 >= MIN_SAMPLE_S {
                let pph = (lb0 - lb) / (t - t0) * 3600.0;
                if pph > 0.0 {
                    o.insert("fuel_burn_pph".into(), json!(pph.round()));
                }
            }
            if t - t0 >= WINDOW_S {
                o.insert("fuel_ref".into(), json!({"t": t, "lb": lb}));
            }
        }
        _ => {
            o.remove("fuel_burn_pph");
            o.insert("fuel_ref".into(), json!({"t": t, "lb": lb}));
        }
    }
}

/// The tank pairs that should stay level: (name, left gauge, right gauge).
const PAIRS: [(&str, &str, &str); 3] = [("outboard mains", "fuel_1", "fuel_4"), ("inboard mains", "fuel_2", "fuel_3"), ("externals", "aux_1", "aux_2")];

/// The most lopsided pair over `limit_lb`, as "outboard mains, left heavy by 1500".
pub fn imbalance(state: &Value, limit_lb: f64) -> Option<String> {
    PAIRS
        .iter()
        .filter_map(|(name, l, r)| Some((*name, num(state, &format!("/gauge/{l}"))? - num(state, &format!("/gauge/{r}"))?)))
        .filter(|(_, d)| d.abs() >= limit_lb)
        .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
        .map(|(name, d)| format!("{name}, {} heavy by {:.0}", if d > 0.0 { "left" } else { "right" }, d.abs()))
}

fn pounds(lb: f64) -> String {
    format!("{:.0} pounds", (lb / 100.0).round() * 100.0)
}

/// "How's our fuel?"
pub fn report(state: &Value) -> String {
    let Some(total) = num(state, "/gauge/total_fuel") else { return "I can't read the fuel gauges.".into() };
    let mut out = format!("Total fuel {}.", pounds(total));
    match imbalance(state, 500.0) {
        Some(i) => out.push_str(&format!(" Uneven: {i}.")),
        None => out.push_str(" Balanced."),
    }
    if let Some(b) = num(state, "/fuel_burn_pph") {
        out.push_str(&format!(" Burning {} an hour, about {:.1} hours left.", pounds(b), total / b));
    }
    if let Some(bingo) = num(state, "/bingo_lb") {
        out.push_str(&format!(" Bingo is {}.", pounds(bingo)));
    }
    out
}

/// "Can we make the next waypoint?" Uses the route, else the leg last read off the CNI.
pub fn make_waypoint(state: &Value) -> String {
    let Some(total) = num(state, "/gauge/total_fuel") else { return "I can't read the fuel gauges.".into() };
    let Some(burn) = num(state, "/fuel_burn_pph") else { return "I need a minute or so of flight to measure the burn. Ask again shortly.".into() };
    let minutes = num(state, "/nav/ete_min").or_else(|| {
        let age = num(state, "/t")? - num(state, "/cni_leg/t")?;
        Some((num(state, "/cni_leg/secs")? - age).max(0.0) / 60.0)
    });
    let Some(minutes) = minutes else { return "I don't have a time to the next waypoint. Bring up LEGS page 1 and ask again.".into() };
    let left = total - burn * minutes / 60.0;
    let reserve = num(state, "/bingo_lb").unwrap_or(0.0);
    let verdict = if left <= 0.0 {
        return "No. We run out before the next waypoint.".into();
    } else if left < reserve {
        "Below bingo"
    } else {
        "Yes"
    };
    format!("{verdict}. About {} on arrival.", pounds(left))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn burn_rate_comes_from_the_falling_total() {
        let mut s = json!({"t": 0.0, "gauge": {"total_fuel": 40000.0}});
        track(&mut s);
        (s["t"], s["gauge"]["total_fuel"]) = (json!(90.0), json!(39875.0));
        track(&mut s);
        assert_eq!(s["fuel_burn_pph"], 5000.0);
        // Refuelling resets the measurement.
        (s["t"], s["gauge"]["total_fuel"]) = (json!(100.0), json!(45000.0));
        track(&mut s);
        assert!(s.get("fuel_burn_pph").is_none());
    }

    #[test]
    fn answers_cover_balance_and_the_next_waypoint() {
        let mut s = json!({"t": 10.0, "gauge": {"total_fuel": 10000.0, "fuel_1": 3000.0, "fuel_4": 1400.0}, "fuel_burn_pph": 5000.0, "nav": {"ete_min": 60.0}});
        assert!(report(&s).contains("outboard mains, left heavy by 1600"), "{}", report(&s));
        assert_eq!(make_waypoint(&s), "Yes. About 5000 pounds on arrival.");
        s["bingo_lb"] = json!(6000.0);
        assert!(make_waypoint(&s).starts_with("Below bingo"));
    }
}

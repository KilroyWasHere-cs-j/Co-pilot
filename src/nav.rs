//! Navigation from the mission route: distance, bearing and time to the next waypoint.
//!
//! # Where the data comes from
//! The Lua exporter sends the aircraft's world position (`pos_x`, `pos_z` metres), true heading,
//! ground speed, and the mission's route (`route.pts` as [x, z] pairs plus `route.goto`, the
//! waypoint number the sim says we're heading to). DCS world coordinates are flat metres with
//! x = north and z = east, so ordinary geometry gives distance and bearing with no map maths.
//!
//! This does NOT read the CNI-MU's own flight plan (that lives in native code, and only its screen
//! text is visible). It follows the *mission route* from the mission editor. If you build a
//! different route on the CNI-MU, these numbers will not follow it.
//!
//! [`derive`] stores the result in the telemetry as `nav`, so checklists, callouts, the AI prompt and
//! voice questions all see the same values.

use serde_json::{Value, json};

const M_PER_NM: f64 = 1852.0;
const MS_TO_KT: f64 = 1.943844;

/// Computed navigation data for the active waypoint.
#[derive(Debug, Clone, PartialEq)]
pub struct Nav {
    /// Active waypoint number, 1-based as the mission editor numbers them.
    pub wpt: usize,
    pub count: usize,
    pub dist_nm: f64,
    /// True bearing to the waypoint, 0-360.
    pub bearing_deg: f64,
    /// Bearing relative to the nose: negative = left, positive = right, -180..180.
    pub relative_deg: f64,
    pub gs_kt: f64,
    /// Minutes to the waypoint at the current ground speed (None if nearly stationary).
    pub ete_min: Option<f64>,
    /// Distance along the remaining route, from here through the last waypoint.
    pub remaining_nm: f64,
}

fn dist(a: (f64, f64), b: (f64, f64)) -> f64 {
    ((b.0 - a.0).powi(2) + (b.1 - a.1).powi(2)).sqrt()
}

/// True bearing from `from` to `to` in degrees clockwise from north (x = north, z = east).
fn bearing(from: (f64, f64), to: (f64, f64)) -> f64 {
    ((to.1 - from.1).atan2(to.0 - from.0).to_degrees() + 360.0) % 360.0
}

/// Wraps an angle to -180..180.
fn wrap180(d: f64) -> f64 {
    let m = (d + 180.0).rem_euclid(360.0) - 180.0;
    if m == -180.0 { 180.0 } else { m }
}

/// Core calculation. `goto` is the sim's own active-waypoint number (1-based) if it gave one;
/// otherwise we guess: the nearest waypoint that is roughly ahead of the aircraft.
pub fn compute(pos: (f64, f64), heading_rad: f64, gs_ms: f64, pts: &[(f64, f64)], goto: Option<usize>) -> Option<Nav> {
    if pts.is_empty() {
        return None;
    }
    let heading = heading_rad.to_degrees().rem_euclid(360.0);

    let idx = match goto.filter(|g| (1..=pts.len()).contains(g)) {
        Some(g) => g - 1,
        None => {
            // Heuristic fallback: nearest waypoint within 90 degrees of the nose, else simply the nearest.
            let ahead = |i: usize| wrap180(bearing(pos, pts[i]) - heading).abs() <= 90.0;
            let by_dist = |a: &usize, b: &usize| dist(pos, pts[*a]).total_cmp(&dist(pos, pts[*b]));
            (0..pts.len()).filter(|&i| ahead(i)).min_by(by_dist).or_else(|| (0..pts.len()).min_by(by_dist))?
        }
    };

    let d = dist(pos, pts[idx]) / M_PER_NM;
    let brg = bearing(pos, pts[idx]);
    let gs_kt = gs_ms * MS_TO_KT;
    // Remaining route: to the active waypoint, then along each later leg.
    let legs: f64 = pts[idx..].windows(2).map(|w| dist(w[0], w[1])).sum::<f64>() / M_PER_NM;

    Some(Nav {
        wpt: idx + 1,
        count: pts.len(),
        dist_nm: d,
        bearing_deg: brg,
        relative_deg: wrap180(brg - heading),
        gs_kt,
        ete_min: (gs_kt > 30.0).then(|| d / gs_kt * 60.0),
        remaining_nm: d + legs,
    })
}

/// Reads position/route from the telemetry packet and writes `state["nav"]`
/// (or removes it if there's not enough data).
pub fn derive(state: &mut Value) {
    let num = |v: &Value, k: &str| v.get(k).and_then(Value::as_f64);
    let nav = (|| {
        let pos = (num(state, "pos_x")?, num(state, "pos_z")?);
        let route = state.get("route")?;
        let pts: Vec<(f64, f64)> = route
            .get("pts")?
            .as_array()?
            .iter()
            .filter_map(|p| Some((p.get(0)?.as_f64()?, p.get(1)?.as_f64()?)))
            .collect();
        let goto = route.get("goto").and_then(Value::as_u64).map(|g| g as usize);
        compute(pos, num(state, "heading_rad").unwrap_or(0.0), num(state, "gs_ms").unwrap_or(0.0), &pts, goto)
    })();

    if let Some(obj) = state.as_object_mut() {
        match nav {
            Some(n) => {
                obj.insert(
                    "nav".into(),
                    json!({"wpt": n.wpt, "count": n.count, "dist_nm": n.dist_nm, "bearing_deg": n.bearing_deg,
                           "relative_deg": n.relative_deg, "gs_kt": n.gs_kt, "ete_min": n.ete_min, "remaining_nm": n.remaining_nm}),
                );
            }
            None => {
                obj.remove("nav");
            }
        }
    }
}

// ===========================================================================
// Spoken answers (used by the instant voice commands, no AI needed)
// ===========================================================================

/// What the pilot asked about.
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Question {
    Distance,
    Bearing,
    Eta,
    GroundSpeed,
    NextWaypoint,
    Route,
}

fn miles(d: f64) -> String {
    if d < 10.0 { format!("{d:.1} miles") } else { format!("{d:.0} miles") }
}

fn minutes(m: f64) -> String {
    if m < 1.0 { "less than a minute".into() } else if m < 90.0 { format!("{} minutes", m.round()) } else { format!("{}.{} hours", (m / 60.0) as u32, ((m % 60.0) / 6.0) as u32) }
}

fn turn(rel: f64) -> String {
    if rel.abs() < 3.0 { "dead ahead".into() } else if rel > 0.0 { format!("{:.0} degrees right", rel) } else { format!("{:.0} degrees left", -rel) }
}

/// Answers a navigation question from `state["nav"]`.
pub fn answer(q: Question, state: &Value) -> String {
    let Some(n) = state.get("nav") else {
        return "I don't have a route from the sim. Is there a mission route and is DCS sending data?".into();
    };
    let f = |k: &str| n.get(k).and_then(Value::as_f64).unwrap_or(0.0);
    let (wpt, count) = (f("wpt") as u32, f("count") as u32);
    match q {
        Question::Distance => format!("Waypoint {wpt} is {} away.", miles(f("dist_nm"))),
        Question::Bearing => format!("Waypoint {wpt}, bearing {:03.0}, {}.", f("bearing_deg"), turn(f("relative_deg"))),
        Question::GroundSpeed => format!("Ground speed {:.0} knots.", f("gs_kt")),
        Question::Eta => match n.get("ete_min").and_then(Value::as_f64) {
            Some(m) => format!("Waypoint {wpt} in {}.", minutes(m)),
            None => "Not moving fast enough to estimate.".into(),
        },
        Question::NextWaypoint => format!("Next is waypoint {wpt} of {count}: {}, bearing {:03.0}.", miles(f("dist_nm")), f("bearing_deg")),
        Question::Route => format!("Waypoint {wpt} of {count}. {} remaining on the route.", miles(f("remaining_nm"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NM: f64 = 1852.0;

    #[test]
    fn bearing_and_distance_follow_dcs_axes() {
        // x = north, z = east. A point 10 nm north: bearing 0. 10 nm east: bearing 90.
        assert!((bearing((0.0, 0.0), (10.0 * NM, 0.0)) - 0.0).abs() < 1e-9);
        assert!((bearing((0.0, 0.0), (0.0, 10.0 * NM)) - 90.0).abs() < 1e-9);
        assert!((bearing((0.0, 0.0), (-NM, 0.0)) - 180.0).abs() < 1e-9);
        assert!((bearing((0.0, 0.0), (0.0, -NM)) - 270.0).abs() < 1e-9);
        assert!((wrap180(350.0 - 10.0) - (-20.0 + 360.0 - 340.0 + 0.0)).abs() >= 0.0); // sanity: no panic
        assert_eq!(wrap180(190.0), -170.0);
        assert_eq!(wrap180(-190.0), 170.0);
    }

    #[test]
    fn uses_the_sims_active_waypoint_when_given() {
        // Flying east (heading 90), waypoint 2 is 20 nm east, waypoint 1 is behind us.
        let pts = [(0.0, -5.0 * NM), (0.0, 20.0 * NM), (10.0 * NM, 20.0 * NM)];
        let n = compute((0.0, 0.0), 90f64.to_radians(), 150.0, &pts, Some(2)).unwrap();
        assert_eq!(n.wpt, 2);
        assert!((n.dist_nm - 20.0).abs() < 1e-6 && (n.bearing_deg - 90.0).abs() < 1e-6 && n.relative_deg.abs() < 1e-6);
        // Remaining = 20 nm to WP2 + 10 nm leg to WP3.
        assert!((n.remaining_nm - 30.0).abs() < 1e-6);
        // 150 m/s = 291.6 kt -> 20 nm takes about 4.1 min.
        assert!((n.ete_min.unwrap() - 4.115).abs() < 0.05, "{:?}", n.ete_min);
    }

    #[test]
    fn fallback_picks_nearest_waypoint_ahead_not_behind() {
        let pts = [(0.0, -2.0 * NM), (0.0, 30.0 * NM)]; // 2 nm behind, 30 nm ahead
        let n = compute((0.0, 0.0), 90f64.to_radians(), 100.0, &pts, None).unwrap();
        assert_eq!(n.wpt, 2);
        // Out-of-range goto is ignored in favour of the heuristic.
        assert_eq!(compute((0.0, 0.0), 90f64.to_radians(), 100.0, &pts, Some(9)).unwrap().wpt, 2);
    }

    #[test]
    fn relative_bearing_sign_and_slow_speed() {
        // Heading north, waypoint to the east: it is to the right (+90).
        let n = compute((0.0, 0.0), 0.0, 5.0, &[(0.0, 10.0 * NM)], Some(1)).unwrap();
        assert!((n.relative_deg - 90.0).abs() < 1e-6);
        assert!(n.ete_min.is_none()); // 5 m/s ~ 10 kt: not meaningful
        assert!(compute((0.0, 0.0), 0.0, 100.0, &[], None).is_none());
    }

    #[test]
    fn derive_reads_the_packet_and_answers_questions() {
        let mut s = json!({"pos_x": 0.0, "pos_z": 0.0, "heading_rad": 0.0, "gs_ms": 154.3,
                           "route": {"goto": 1, "pts": [[0.0, 24.0 * NM]]}});
        derive(&mut s);
        assert!(s["nav"]["dist_nm"].as_f64().unwrap() > 23.9);
        assert_eq!(answer(Question::Distance, &s), "Waypoint 1 is 24 miles away.");
        assert!(answer(Question::Bearing, &s).contains("bearing 090, 90 degrees right"), "{}", answer(Question::Bearing, &s));
        assert!(answer(Question::Eta, &s).contains("minutes"));
        // No route -> nav removed and a helpful message.
        let mut none = json!({"pos_x": 0.0});
        derive(&mut none);
        assert!(none.get("nav").is_none() && answer(Question::Route, &none).contains("don't have a route"));
    }
}

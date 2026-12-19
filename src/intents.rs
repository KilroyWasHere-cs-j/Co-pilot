//! Instant, free command recognition - no AI involved.
//!
//! Short, predictable phrases ("check", "skip", "run the engine start checklist") are
//! matched with plain rules *before* anything is sent to a language model. Benefits:
//!
//! * **Instant** - no multi-second round trip in the middle of a checklist.
//! * **Free** - saves your Claude plan usage for real questions.
//! * **Reliable** - a checklist can't be derailed by the model rambling.
//!
//! Anything not recognized returns `None` and falls through to the AI brain.
//!
//! Matching is deliberately STRICT: "check" only counts as an acknowledgement when it is
//! (nearly) the whole utterance, so "check the gear status please" still reaches the AI.

use crate::autopilot;
use crate::checklist::Runner;
use crate::nav::Question;

/// What the pilot asked for.
#[derive(Debug, PartialEq)]
pub enum Intent {
    /// Start this exact checklist.
    Start(String),
    /// More than one checklist matched; ask the pilot which (carries the candidate names).
    Which(Vec<String>),
    /// Current item done.
    Complete,
    /// Skip current item.
    Skip,
    /// Repeat the current item (and its expected answer).
    Repeat,
    /// Cancel the checklist.
    Abort,
    /// List the available checklists.
    List,
    /// A navigation question, answered from the route and position.
    Nav(Question),
    /// Press these CNI-MU keys, in order (names as understood by `cni::command_name`).
    Cni(Vec<String>),
    /// "CNI direct to <ident>": DIR key, type the identifier, then select the DIRECT TO line.
    CniDirect(String),
    /// "click <control name>": operate a cockpit switch.
    Click(String),
    /// "How's our fuel?"
    Fuel,
    /// "Can we make the next waypoint?"
    FuelToWaypoint,
    /// "Set bingo fuel 6000", in pounds.
    SetBingo(u32),
    Debrief,
    /// Move the flap lever, in percent.
    Flaps(u32),
    /// Engage, disengage or press a mode button.
    Autopilot(autopilot::Command),
    /// Silence (true) or allow (false) everything said unprompted.
    Mute(bool),
}

/// Lowercase, strip punctuation, turn number words into digits ("three" -> "3").
/// Speech recognition writes "engine start three" or "engine start 3" depending on
/// mood, so we normalize both to digits.
fn normalize(text: &str) -> Vec<String> {
    const NUMS: [&str; 11] = ["zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten"];
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| match NUMS.iter().position(|n| *n == w) {
            Some(d) => d.to_string(),
            None => w.to_string(),
        })
        .collect()
}

/// Words that mean "that item is done" - only when they are the WHOLE utterance.
const ACK: &[&str] = &[
    "check", "checked", "done", "set", "roger", "okay", "ok", "next", "affirm", "affirmative", "complete",
    "completed", "good", "yes", "continue", "confirmed", "down", "up", "on", "off", "auto", "run", "start",
];

/// Tries to understand `text` as a command. `runner` is consulted for the checklist
/// names and for whether a checklist is currently running.
pub fn parse(text: &str, runner: &Runner) -> Option<Intent> {
    let w = normalize(text);
    if w.is_empty() {
        return None;
    }
    let has = |s: &str| w.iter().any(|x| x == s);
    let joined = w.join(" ");

    // ---- CNI-MU operation: only when the pilot says "CNI" ----------------------
    // Requiring the word keeps ordinary speech from ever pressing keys.
    if has("cni") || has("cnimu") {
        return parse_cni(&w);
    }

    // ---- Autopilot (before the general switch phrases, which would also match) --
    if let Some(c) = autopilot::parse(&w) {
        return Some(Intent::Autopilot(c));
    }

    // ---- Cockpit switches: only when the utterance STARTS with a click word ----
    if matches!(w[0].as_str(), "click" | "flip") {
        return Some(Intent::Click(w[1..].join(" ")));
    }

    // "turn on the taxi lights" / "turn the taxi lights off" (also "switch ..."): the same as a click.
    if matches!(w[0].as_str(), "turn" | "switch") {
        let state: Vec<&str> = w.iter().map(String::as_str).filter(|x| matches!(*x, "on" | "off")).collect();
        let what: Vec<&str> = w[1..].iter().map(String::as_str).filter(|x| !matches!(*x, "on" | "off")).collect();
        if let ([state], false) = (state.as_slice(), what.is_empty()) {
            return Some(Intent::Click(format!("{} {state}", what.join(" "))));
        }
    }

    // ---- Commands that only make sense while a checklist is running ----------
    if runner.is_active() {
        if joined.contains("abort") || joined.contains("cancel checklist") || joined.contains("stop checklist") || joined.contains("end checklist") {
            return Some(Intent::Abort);
        }
        if (has("skip") || has("bypass") || has("unable") || has("negative")) && w.len() <= 3 {
            return Some(Intent::Skip);
        }
        if joined.contains("say again")
            || joined.contains("what s next")
            || joined.contains("what is next")
            || joined.contains("where are we")
            || joined.contains("checklist status")
            || w == ["repeat"]
            || w == ["status"]
        {
            return Some(Intent::Repeat);
        }
        // A bare acknowledgement: at most 4 words, each either an ack word or a word of the
        // current item itself ("landing gear down" answers the challenge "Landing gear").
        let item_words = runner.current_words();
        if w.len() <= 4 && w.iter().all(|x| ACK.contains(&x.as_str()) || item_words.contains(x)) {
            return Some(Intent::Complete);
        }
    }

    // ---- Mute: the whole utterance must be the command ----------------------
    match joined.strip_prefix("copilot ").or_else(|| joined.strip_prefix("co pilot ")).unwrap_or(&joined) {
        "mute" | "quiet" | "be quiet" | "shut up" | "quiet please" | "stop talking" | "zip it" => return Some(Intent::Mute(true)),
        "unmute" | "un mute" | "you can talk" | "you can talk again" | "speak up" => return Some(Intent::Mute(false)),
        _ => {}
    }

    // ---- Flaps, pressurization and air conditioning -------------------------
    // (After the checklist block, so "flaps up" still answers a "Flaps" challenge.)
    if let Some(pct) = parse_flaps(&joined) {
        return Some(Intent::Flaps(pct));
    }
    if let Some(control) = air_control(&joined) {
        return Some(Intent::Click(control.into()));
    }

    // ---- Fuel and debrief ---------------------------------------------------
    if has("bingo") && has("set") {
        return parse_pounds(&w).map(Intent::SetBingo);
    }
    if joined.contains("make the next waypoint") || joined.contains("make it to the next waypoint") || (has("enough") && has("fuel")) {
        return Some(Intent::FuelToWaypoint);
    }
    if ["fuel state", "fuel status", "fuel report", "how s our fuel", "how s the fuel", "how much fuel", "what s our fuel"].iter().any(|p| joined.contains(p)) {
        return Some(Intent::Fuel);
    }
    if joined == "debrief" || joined == "debrief me" || joined.contains("give me a debrief") || joined.contains("how was that landing") {
        return Some(Intent::Debrief);
    }
    // "go direct to W3": same as "CNI direct to W3". EXEC is still a separate command.
    let direct = w.strip_prefix(&["go".to_string()][..]).unwrap_or(&w);
    if direct.len() > 2 && direct[0] == "direct" && direct[1] == "to" {
        return Some(Intent::CniDirect(direct[2..].concat().to_uppercase()));
    }

    // ---- Navigation questions (instant, from route + position) --------------
    if let Some(q) = parse_nav(&w) {
        return Some(Intent::Nav(q));
    }

    // ---- "What checklists do you have?" -------------------------------------
    if (has("checklists") || (has("checklist") && has("list"))) && (has("what") || has("list") || has("which") || has("available") || has("have")) {
        return Some(Intent::List);
    }

    // ---- "Run the engine start 3 checklist" -----------------------------------
    // Must say "checklist", or begin with run/begin, to avoid hijacking ordinary questions
    // like "how do I start engine 3".
    if has("checklist") || matches!(w[0].as_str(), "run" | "begin") {
        return match_checklist(&w, &runner.names());
    }
    None
}

/// The number in "6000", "6,000" (split into "6","000") or "6 thousand".
fn parse_pounds(w: &[String]) -> Option<u32> {
    let digits: String = w.iter().filter(|x| x.chars().all(|c| c.is_ascii_digit())).cloned().collect();
    let n: u32 = digits.parse().ok()?;
    Some(if w.iter().any(|x| x == "thousand") && n < 1000 { n * 1000 } else { n })
}

/// "flaps up", "set flaps 50", "flaps full": the whole utterance, so questions about flaps pass by.
fn parse_flaps(said: &str) -> Option<u32> {
    let rest = said.strip_prefix("set ").unwrap_or(said).strip_prefix("flaps ")?;
    match rest.strip_suffix(" percent").unwrap_or(rest) {
        "up" | "0" => Some(0),
        "fifty" | "half" => Some(50),
        "full" | "down" | "hundred" | "1 hundred" => Some(100),
        n => n.parse().ok().filter(|p| *p <= 100),
    }
}

/// Everyday phrases for the pressurization and air conditioning panel -> control names.
fn air_control(said: &str) -> Option<&'static str> {
    Some(match said {
        "pressurization auto" | "set pressurization auto" => "Pressurization Mode - AUTO",
        "pressurization manual" | "set pressurization manual" => "Pressurization Mode - MAN",
        "pressurization constant altitude" | "set pressurization constant altitude" => "Pressurization Mode - CONST ALT",
        "pressurization off" | "no pressurization" => "Pressurization Mode - NO PRESS",
        "aux vent" | "pressurization aux vent" => "Pressurization Mode - AUX VENT",
        "flight deck warmer" | "warmer up front" => "Flight Deck Temperature Up",
        "flight deck cooler" | "cooler up front" => "Flight Deck Temperature Down",
        "cargo warmer" | "warmer in the back" => "Cargo Temperature Up",
        "cargo cooler" | "cooler in the back" => "Cargo Temperature Down",
        "underfloor heat" => "Underfloor - Heat/Fan",
        "underfloor fan" => "Underfloor - Fan",
        "underfloor off" => "Underfloor - Off",
        _ => return None,
    })
}

/// Recognizes navigation questions: "how far to the next waypoint", "what's my ETA", "what heading to the
/// waypoint", "ground speed", "which waypoint is next", "how far is the route".
fn parse_nav(w: &[String]) -> Option<Question> {
    let has = |s: &str| w.iter().any(|x| x == s);
    let any = |l: &[&str]| l.iter().any(|s| has(s));
    let wpt = any(&["waypoint", "waypoints", "wpt", "destination", "next", "route"]);
    if any(&["groundspeed"]) || (has("ground") && has("speed")) {
        return Some(Question::GroundSpeed);
    }
    if (has("eta") || has("ete") || (has("time") && has("to")) || (has("how") && has("long"))) && wpt {
        return Some(Question::Eta);
    }
    if (has("heading") || has("bearing") || has("course")) && wpt {
        return Some(Question::Bearing);
    }
    if (has("how") && has("far") || has("distance")) && wpt {
        return Some(if has("route") && !has("waypoint") { Question::Route } else { Question::Distance });
    }
    if (has("which") || has("what")) && (has("waypoint") || has("wpt")) && (has("next") || has("active") || has("current")) {
        return Some(Question::NextWaypoint);
    }
    None
}

/// Parses "CNI ..." commands. Examples: "CNI legs", "CNI next page", "CNI left 3", "CNI type K S E A",
/// "CNI direct to K S E A".
fn parse_cni(w: &[String]) -> Option<Intent> {
    // Everything after the word "cni".
    let pos = w.iter().position(|x| x == "cni" || x == "cnimu")?;
    let rest: Vec<&str> = w[pos + 1..].iter().map(String::as_str).filter(|x| !matches!(*x, "the" | "key" | "button" | "page" | "please")).collect();
    let key = |k: &str| Some(Intent::Cni(vec![k.to_string()]));

    match rest.as_slice() {
        ["legs"] => key("LEGS"),
        ["direct"] | ["dir"] | ["direct", "intercept"] => key("DIR"),
        ["next"] => key("NEXT"),
        ["previous"] | ["prev"] | ["back"] => key("PREV"),
        ["clear"] | ["clr"] => key("CLR"),
        ["delete"] | ["del"] => key("DEL"),
        ["execute"] | ["exec"] => key("EXEC"),
        ["index"] => key("INDEX"),
        ["mission"] | ["msn"] => key("MSN"),
        ["left", n] | ["l", n] if matches!(*n, "1" | "2" | "3" | "4" | "5" | "6") => key(&format!("L{n}")),
        ["right", n] | ["r", n] if matches!(*n, "1" | "2" | "3" | "4" | "5" | "6") => key(&format!("R{n}")),
        [one] if one.len() == 2 && matches!(one.as_bytes()[0], b'l' | b'r') && matches!(one.as_bytes()[1], b'1'..=b'6') => key(&one.to_uppercase()),
        ["type", text @ ..] if !text.is_empty() => Some(Intent::Cni(crate::cni::text_to_keys(&text.concat()).ok()?)),
        ["direct", "to", ident @ ..] | ["dir", "to", ident @ ..] if !ident.is_empty() => Some(Intent::CniDirect(ident.concat().to_uppercase())),
        _ => None,
    }
}

/// Finds which checklist the utterance refers to.
fn match_checklist(words: &[String], names: &[String]) -> Option<Intent> {
    // Drop the command verb and filler so they can't be mistaken for part of a name:
    // in "run the airdrop setup checklist" the leading "run" must not match "Airdrop Run".
    let mut words: Vec<String> = words.to_vec();
    if matches!(words.first().map(String::as_str), Some("run" | "begin" | "start" | "do")) {
        words.remove(0);
    }
    words.retain(|w| !matches!(w.as_str(), "the" | "a" | "checklist" | "please"));
    let words = words.as_slice();
    let said_digits: Vec<&String> = words.iter().filter(|x| x.chars().all(|c| c.is_ascii_digit())).collect();

    // Candidates: every NON-digit word of the checklist name appears in the utterance.
    let mut cands: Vec<&String> = names
        .iter()
        .filter(|n| {
            normalize(n)
                .iter()
                .filter(|p| !p.chars().all(|c| c.is_ascii_digit()))
                .all(|p| words.iter().any(|x| x == p))
        })
        .collect();

    // If the pilot said a number, keep only candidates whose name contains it ("engine start 3").
    if !said_digits.is_empty() {
        let narrowed: Vec<&String> = cands
            .iter()
            .copied()
            .filter(|n| normalize(n).iter().any(|p| said_digits.iter().any(|d| d.as_str() == p)))
            .collect();
        if !narrowed.is_empty() {
            cands = narrowed;
        }
    }
    match cands.len() {
        0 => None,
        1 => Some(Intent::Start(cands[0].clone())),
        _ => Some(Intent::Which(cands.into_iter().cloned().collect())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checklist::load_dir;

    fn idle() -> Runner {
        Runner::new(load_dir("checklists").unwrap())
    }
    fn active() -> Runner {
        let mut r = idle();
        r.start("before landing", &serde_json::Value::Null).unwrap();
        r
    }

    #[test]
    fn starts_checklists_by_spoken_name() {
        assert_eq!(parse("Run the before landing checklist.", &idle()), Some(Intent::Start("Before Landing".into())));
        assert_eq!(parse("run engine start three checklist", &idle()), Some(Intent::Start("Engine Start 3".into())));
        assert_eq!(parse("Run the engine start 2 checklist", &idle()), Some(Intent::Start("Engine Start 2".into())));
    }

    #[test]
    fn new_checklists_are_reachable_by_voice() {
        let r = idle();
        assert_eq!(parse("run the electrical power up checklist", &r), Some(Intent::Start("Electrical Power-Up".into())));
        assert_eq!(parse("run the airdrop setup checklist", &r), Some(Intent::Start("Airdrop Setup".into())));
        assert_eq!(parse("run the airdrop run checklist", &r), Some(Intent::Start("Airdrop Run".into())));
        assert_eq!(parse("run the APU start checklist", &r), Some(Intent::Start("APU Start".into())));
        assert_eq!(parse("run the engine shutdown checklist", &r), Some(Intent::Start("Engine Shutdown".into())));
        assert_eq!(parse("engine fire two checklist", &r), Some(Intent::Start("Engine Fire 2".into())));
        assert_eq!(parse("run the before takeoff checklist", &r), Some(Intent::Start("Before Takeoff".into())));
    }

    #[test]
    fn ambiguous_variant_asks_which() {
        match parse("run the engine start checklist", &idle()) {
            Some(Intent::Which(c)) => assert_eq!(c.len(), 4),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn fuel_debrief_direct_mute_and_phase_checklists() {
        let r = idle();
        for said in ["set bingo fuel 6000", "set bingo to 6,000", "set bingo six thousand"] {
            assert_eq!(parse(said, &r), Some(Intent::SetBingo(6000)), "{said}");
        }
        assert_eq!(parse("how's our fuel?", &r), Some(Intent::Fuel));
        assert_eq!(parse("can we make the next waypoint", &r), Some(Intent::FuelToWaypoint));
        assert_eq!(parse("debrief", &r), Some(Intent::Debrief));
        assert_eq!(parse("go direct to W 3", &r), Some(Intent::CniDirect("W3".into())));
        for said in ["mute", "Be quiet.", "copilot, shut up"] {
            assert_eq!(parse(said, &r), Some(Intent::Mute(true)), "{said}");
        }
        assert_eq!(parse("unmute", &r), Some(Intent::Mute(false)));
        assert_eq!(parse("how do I mute the radio", &r), None);
        for name in ["Climb", "Cruise", "Descent", "After Landing", "Before Landing"] {
            assert_eq!(parse(&format!("run the {name} checklist"), &r), Some(Intent::Start(name.into())), "{name}");
        }
    }

    #[test]
    fn flaps_and_air_phrases() {
        let r = idle();
        assert_eq!(parse("Set flaps 50.", &r), Some(Intent::Flaps(50)));
        assert_eq!(parse("flaps fifty percent", &r), Some(Intent::Flaps(50)));
        assert_eq!(parse("flaps up", &r), Some(Intent::Flaps(0)));
        assert_eq!(parse("what are the flaps limits", &r), None);
        assert_eq!(parse("cargo warmer", &r), Some(Intent::Click("Cargo Temperature Up".into())));
    }

    #[test]
    fn ordinary_questions_are_not_hijacked() {
        assert_eq!(parse("how do I start engine 3", &idle()), None);
        assert_eq!(parse("what does the nacelle shutoff valve do", &idle()), None);
    }

    #[test]
    fn acknowledgements_only_while_a_checklist_runs() {
        assert_eq!(parse("check", &idle()), None);
        assert_eq!(parse("Check.", &active()), Some(Intent::Complete));
        assert_eq!(parse("okay next", &active()), Some(Intent::Complete));
        assert_eq!(parse("gear down", &active()), Some(Intent::Complete));
    }

    #[test]
    fn longer_sentences_fall_through_to_the_ai() {
        assert_eq!(parse("check the gear status please", &active()), None);
        assert_eq!(parse("what does that switch do", &active()), None);
    }

    #[test]
    fn nav_questions_are_recognized() {
        let r = idle();
        assert_eq!(parse("how far to the next waypoint", &r), Some(Intent::Nav(Question::Distance)));
        assert_eq!(parse("what is the distance to the waypoint", &r), Some(Intent::Nav(Question::Distance)));
        assert_eq!(parse("what's my ETA to the next waypoint", &r), Some(Intent::Nav(Question::Eta)));
        assert_eq!(parse("what heading to the next waypoint", &r), Some(Intent::Nav(Question::Bearing)));
        assert_eq!(parse("what is my ground speed", &r), Some(Intent::Nav(Question::GroundSpeed)));
        assert_eq!(parse("which waypoint is next", &r), Some(Intent::Nav(Question::NextWaypoint)));
        assert_eq!(parse("Click the parking brake on.", &r), Some(Intent::Click("the parking brake on".into())));
        assert_eq!(parse("how do I click the parking brake", &r), None);
        for said in ["turn on taxi lights", "turn taxi lights on", "switch on taxi lights"] {
            assert_eq!(parse(said, &r), Some(Intent::Click("taxi lights on".into())), "{said}");
        }
        assert_eq!(parse("turn left heading 090", &r), None);
        // Not navigation: ordinary questions pass through to the AI.
        assert_eq!(parse("how far can the aircraft fly on one tank", &r), None);
    }

    #[test]
    fn cni_commands_need_the_word_cni() {
        let r = idle();
        assert_eq!(parse("legs", &r), None);
        assert_eq!(parse("CNI legs page", &r), Some(Intent::Cni(vec!["LEGS".into()])));
        assert_eq!(parse("CNI left three", &r), Some(Intent::Cni(vec!["L3".into()])));
        assert_eq!(parse("cni right 1", &r), Some(Intent::Cni(vec!["R1".into()])));
        assert_eq!(parse("CNI next page", &r), Some(Intent::Cni(vec!["NEXT".into()])));
        assert_eq!(parse("CNI type K S E A", &r), Some(Intent::Cni(vec!["K".into(), "S".into(), "E".into(), "A".into()])));
        assert_eq!(parse("CNI direct to K S E A", &r), Some(Intent::CniDirect("KSEA".into())));
        assert_eq!(parse("CNI do a barrel roll", &r), None);
    }

    #[test]
    fn skip_repeat_abort_list() {
        assert_eq!(parse("skip", &active()), Some(Intent::Skip));
        assert_eq!(parse("say again", &active()), Some(Intent::Repeat));
        assert_eq!(parse("abort checklist", &active()), Some(Intent::Abort));
        assert_eq!(parse("what checklists do you have", &idle()), Some(Intent::List));
    }
}

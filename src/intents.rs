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

use crate::checklist::Runner;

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
    fn skip_repeat_abort_list() {
        assert_eq!(parse("skip", &active()), Some(Intent::Skip));
        assert_eq!(parse("say again", &active()), Some(Intent::Repeat));
        assert_eq!(parse("abort checklist", &active()), Some(Intent::Abort));
        assert_eq!(parse("what checklists do you have", &idle()), Some(Intent::List));
    }
}

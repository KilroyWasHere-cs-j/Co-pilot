//! Checklists: loading them from disk and walking through them.
//!
//! # Data
//! Each checklist is a TOML file in `checklists/` (format documented in
//! docs/TECHNICAL.md). A file can define several *variants* (e.g. engines 1-4) by
//! writing `{n}` in the text; we expand those at load time.
//!
//! # Behaviour
//! A [`Runner`] holds all loaded checklists and at most ONE active run. The model
//! drives it through tools (start / complete / status / abort). Two kinds of item:
//!
//! * **Verbal** - the assistant reads the challenge, the pilot answers, the model
//!   calls `complete_item`.
//! * **Auto** - has `auto` rules on telemetry. If the rules pass, the runner ticks the
//!   item off by itself without bothering the pilot. If they FAIL, the runner stops
//!   and tells the model "TELEMETRY DISAGREES" so it can warn the pilot. If the needed
//!   telemetry value is simply missing (DCS not sending it), the item silently falls
//!   back to verbal - missing data never blocks or falsely alarms.
//!
//! All the methods return human-readable text. That text is handed straight back to
//! Claude as the tool result, so its wording is effectively instructions to Claude.

use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::Value;

// ===========================================================================
// Data types (what the TOML files deserialize into)
// ===========================================================================

/// One telemetry rule, e.g. `{ key = "cockpit.gear_lever", op = "<=", value = 0.01 }`.
#[derive(Debug, Deserialize)]
pub struct Auto {
    /// Path into the telemetry JSON, with dots for nesting: `cockpit.eng1`.
    pub key: String,
    /// One of `>=  <=  >  <  ==`. Note `==` allows a small tolerance (see `eval_auto`).
    pub op: String,
    /// The number to compare against.
    pub value: f64,
}

/// One line of a checklist.
#[derive(Debug, Deserialize)]
pub struct Item {
    /// What is called out, e.g. "Landing gear".
    pub challenge: String,
    /// The expected answer, e.g. "DOWN".
    pub response: String,
    /// Optional extra info Claude may mention (why it matters, what to look for).
    #[serde(default)]
    pub note: Option<String>,
    /// Optional citation, e.g. "manual p.79".
    #[serde(default)]
    pub source: Option<String>,
    /// Telemetry rules; ALL must pass. Empty = verbal item.
    #[serde(default)]
    pub auto: Vec<Auto>,
}

/// A whole checklist.
#[derive(Debug, Deserialize)]
pub struct Checklist {
    pub name: String,
    /// If non-empty, the file is a template: one checklist per entry, with `{n}` replaced.
    #[serde(default)]
    pub variants: Vec<String>,
    #[serde(default)]
    pub description: String,
    /// True = not an official procedure. The assistant is told to say so once.
    #[serde(default)]
    pub draft: bool,
    pub items: Vec<Item>,
}

// ===========================================================================
// Loading
// ===========================================================================

/// Reads every `*.toml` file in `dir`. Variant templates are expanded, so a file with
/// `variants = ["1","2","3","4"]` yields "Engine Start 1" ... "Engine Start 4".
pub fn load_dir(dir: impl AsRef<Path>) -> Result<Vec<Checklist>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "toml") {
            let text = std::fs::read_to_string(&path)?;
            // Parse helper that names the offending file in any error message.
            let parse = |t: &str| toml::from_str::<Checklist>(t).with_context(|| format!("parsing {}", path.display()));

            let base = parse(&text)?;
            if base.variants.is_empty() {
                out.push(base);
            } else {
                for v in &base.variants {
                    // Textual substitution BEFORE parsing, so {n} works anywhere:
                    // in challenges, notes, and even inside auto keys ("cockpit.eng{n}").
                    let mut c = parse(&text.replace("{n}", v))?;
                    c.name = format!("{} {v}", base.name);
                    out.push(c);
                }
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name)); // stable, predictable listing order
    Ok(out)
}

// ===========================================================================
// Telemetry rule evaluation
// ===========================================================================

/// Walks a dotted path ("cockpit.eng1") through the telemetry JSON and returns the
/// number there, or `None` if any step is missing or the value isn't a number.
fn lookup(state: &Value, key: &str) -> Option<f64> {
    key.split('.').try_fold(state, |v, k| v.get(k))?.as_f64()
}

/// Checks a list of rules against the telemetry. The return value has three meanings:
///
/// * `None`                 - can't tell (no rules, unknown operator, or a value is
///                            missing). Caller treats the item as VERBAL.
/// * `Some((true, ""))`     - every rule passed.
/// * `Some((false, why))`   - telemetry disagrees; `why` names the first failing rule
///                            and its actual value, e.g. `cockpit.gear_lever = 1 (need <= 0.01)`.
fn eval_auto(rules: &[Auto], state: &Value) -> Option<(bool, String)> {
    if rules.is_empty() {
        return None;
    }
    for rule in rules {
        let v = lookup(state, &rule.key)?; // `?`: missing value => can't tell => None
        let ok = match rule.op.as_str() {
            ">=" => v >= rule.value,
            "<=" => v <= rule.value,
            ">" => v > rule.value,
            "<" => v < rule.value,
            // Equality on analog switch values needs slack: MOTOR is exactly -0.33 in
            // the module's input bindings, but the real position may be -0.3333.
            "==" => (v - rule.value).abs() < 0.02,
            _ => return None, // typo in the TOML: fall back to verbal rather than guess
        };
        if !ok {
            return Some((false, format!("{} = {v} (need {} {})", rule.key, rule.op, rule.value)));
        }
    }
    Some((true, String::new()))
}

// ===========================================================================
// The runner
// ===========================================================================

/// What a runner operation produces: the same event described twice.
///
/// * `llm`    - verbose, instruction-laden text for an AI to read as a tool result
///              ("TELEMETRY DISAGREES... Warn the pilot.").
/// * `spoken` - short, natural text to read aloud directly, with no AI involved.
///
/// Having both lets checklist commands ("check", "skip", "run the engine start
/// checklist") be answered instantly and for free, while still supporting the
/// tool-calling API backend.
#[derive(Debug, Clone, Default)]
pub struct Reply {
    pub llm: String,
    pub spoken: String,
}

/// Progress through the checklist that is currently running.
struct Active {
    /// Index into `Runner::lists`.
    list: usize,
    /// Index of the item we are waiting on. Items before it are finished.
    next: usize,
    /// Human-readable record ("done X", "SKIPPED Y", "auto-verified Z"), reported at the end.
    log: Vec<String>,
}

/// All loaded checklists plus the (optional) running one.
pub struct Runner {
    lists: Vec<Checklist>,
    active: Option<Active>,
    /// Items skipped since start-up, as "Climb: Flaps", for the debrief.
    pub skipped: Vec<String>,
}

impl Runner {
    pub fn new(lists: Vec<Checklist>) -> Self {
        Self { lists, active: None, skipped: Vec::new() }
    }

    /// Is a checklist currently running? (Used to decide whether "check"/"skip" mean anything.)
    pub fn is_active(&self) -> bool {
        self.active.is_some()
    }

    /// Lowercased words of the current item's challenge and expected response (empty if none
    /// running). Lets the instant-command path accept natural answers like "gear down".
    pub fn current_words(&self) -> Vec<String> {
        let Some(a) = &self.active else { return vec![] };
        let it = &self.lists[a.list].items[a.next];
        format!("{} {}", it.challenge, it.response)
            .to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_string)
            .collect()
    }

    /// Names of all loaded checklists, e.g. ["Before Landing", "Engine Start 1", ...].
    pub fn names(&self) -> Vec<String> {
        self.lists.iter().map(|c| c.name.clone()).collect()
    }

    /// One line per available checklist (for the "what checklists do you have?" question).
    pub fn list(&self) -> String {
        self.lists
            .iter()
            .map(|c| format!("{}{} ({} items): {}", c.name, if c.draft { " [DRAFT]" } else { "" }, c.items.len(), c.description))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Starts a checklist, replacing any run already in progress.
    /// `name` is matched case-insensitively: exact match first, then "contains".
    pub fn start(&mut self, name: &str, state: &Value) -> Result<Reply> {
        let want = name.to_lowercase();
        let idx = self
            .lists
            .iter()
            .position(|c| c.name.to_lowercase() == want)
            .or_else(|| self.lists.iter().position(|c| c.name.to_lowercase().contains(&want)))
            .with_context(|| format!("no checklist matching '{name}'"))?;

        self.active = Some(Active { list: idx, next: 0, log: vec![] });

        let c = &self.lists[idx];
        let mut llm = format!("Started {}.", c.name);
        let mut spoken = format!("{}.", c.name);
        if c.draft {
            llm.push_str(" Note: this checklist is a DRAFT derived from the manual, not an official procedure; mention that once.");
            spoken.push_str(" Draft checklist, not official.");
        }
        llm.push('\n');
        let step = self.advance(state); // skips leading auto-verified items, describes the first real stop
        llm.push_str(&step.llm);
        spoken.push(' ');
        spoken.push_str(&step.spoken);
        Ok(Reply { llm, spoken })
    }

    /// Marks the current item done (or skipped) and moves to the next one.
    pub fn complete(&mut self, skipped: bool, state: &Value) -> Result<Reply> {
        let a = self.active.as_mut().context("no active checklist")?;
        let item = &self.lists[a.list].items[a.next];
        a.log.push(format!("{} {}", if skipped { "SKIPPED" } else { "done" }, item.challenge));
        if skipped {
            self.skipped.push(format!("{}: {}", self.lists[a.list].name, item.challenge));
        }
        a.next += 1;
        Ok(self.advance(state))
    }

    /// Cancels the running checklist.
    pub fn abort(&mut self) -> Reply {
        match self.active.take() {
            Some(a) => {
                let name = &self.lists[a.list].name;
                Reply { llm: format!("Aborted {name} at item {}.", a.next + 1), spoken: format!("{name} aborted.") }
            }
            None => Reply { llm: "No active checklist.".into(), spoken: "No checklist is running.".into() },
        }
    }

    /// Progress report / "say again": how far along, what's been done, what's current.
    pub fn status(&mut self, state: &Value) -> Reply {
        match &self.active {
            None => Reply { llm: "No active checklist.".into(), spoken: "No checklist is running.".into() },
            Some(a) => {
                let c = &self.lists[a.list];
                let llm = format!(
                    "{}: {}/{} items. Log: [{}]\nCurrent: {}",
                    c.name,
                    a.next,
                    c.items.len(),
                    a.log.join("; "),
                    self.describe_current(state)
                );
                // When repeating, also say what the right answer is.
                let it = &c.items[a.next];
                let spoken = format!("{}. {}. Expected: {}.", c.name, it.challenge, it.response);
                Reply { llm, spoken }
            }
        }
    }

    /// Text describing the item we're waiting on, in AI-facing form. Appends a
    /// TELEMETRY DISAGREES warning when the item's auto rules currently fail. Requires an
    /// active checklist with `next` in range (callers guarantee this).
    fn describe_current(&self, state: &Value) -> String {
        let a = self.active.as_ref().unwrap();
        let c = &self.lists[a.list];
        let it = &c.items[a.next];

        let mut s = format!(
            "Item {}/{}: challenge \"{}\" — expected response \"{}\".",
            a.next + 1,
            c.items.len(),
            it.challenge,
            it.response
        );
        if let Some(n) = &it.note {
            s.push_str(&format!(" Note: {n}"));
        }
        if let Some(src) = &it.source {
            s.push_str(&format!(" (Source: {src})"));
        }
        // `Some((false, why))` = rules exist, data is present, and they fail.
        if let Some((false, why)) = eval_auto(&it.auto, state) {
            s.push_str(&format!(" TELEMETRY DISAGREES: {why}. Warn the pilot."));
        }
        s
    }

    /// The same item in natural spoken form: just the challenge, plus a plain-language
    /// warning if the cockpit contradicts it.
    fn spoken_current(&self, state: &Value) -> String {
        let a = self.active.as_ref().unwrap();
        let it = &self.lists[a.list].items[a.next];
        match eval_auto(&it.auto, state) {
            Some((false, _)) => format!("{}. Cockpit shows otherwise; expected {}.", it.challenge, it.response),
            _ => format!("{}.", it.challenge),
        }
    }

    /// Moves forward over every item telemetry already confirms, stopping at the first
    /// item that needs the pilot (verbal, or auto-but-failing). If it runs off the end,
    /// the checklist is complete and `active` is cleared. Returns both renderings.
    fn advance(&mut self, state: &Value) -> Reply {
        let mut verified = Vec::new(); // challenges ticked off automatically during this call

        loop {
            let a = self.active.as_mut().unwrap();
            let c = &self.lists[a.list];

            // Past the last item: finished.
            if a.next >= c.items.len() {
                let name = c.name.clone();
                let mut log = std::mem::take(&mut a.log);
                log.extend(verified.iter().map(|v: &String| format!("auto-verified {v}")));
                let skipped = log.iter().filter(|l| l.starts_with("SKIPPED")).count();
                self.active = None;
                let mut spoken = format!("{name} complete.");
                if skipped > 0 {
                    spoken.push_str(&format!(" {skipped} item{} skipped.", if skipped == 1 { "" } else { "s" }));
                }
                return Reply { llm: format!("{name} COMPLETE. Log: [{}]", log.join("; ")), spoken };
            }

            let it = &c.items[a.next];
            match eval_auto(&it.auto, state) {
                // Rules pass: tick it off and look at the next item.
                Some((true, _)) => {
                    verified.push(it.challenge.clone());
                    a.log.push(format!("auto-verified {}", it.challenge));
                    a.next += 1;
                }
                // Verbal item, missing data, or failing rules: stop here.
                _ => break,
            }
        }

        let (mut llm, mut spoken) = (String::new(), String::new());
        if !verified.is_empty() {
            llm.push_str(&format!("Telemetry auto-verified: {}.\n", verified.join(", ")));
            spoken.push_str(&format!("{} confirmed. ", verified.join(", ")));
        }
        llm.push_str(&self.describe_current(state));
        spoken.push_str(&self.spoken_current(state));
        Reply { llm, spoken }
    }
}

// ===========================================================================
// Tests (run with `cargo test`; they read the real files in checklists/)
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn runner() -> Runner {
        Runner::new(load_dir("checklists").unwrap())
    }

    #[test]
    fn loads_seed_lists() {
        assert!(runner().list().contains("Engine Start"));
    }

    /// Gear + both landing lights are confirmed by telemetry, so the run starts at "Flaps".
    #[test]
    fn auto_verifies_gear_and_runs_to_completion() {
        let mut r = runner();
        let s = r
            .start("before landing", &json!({"cockpit": {"gear_lever": 0.0, "landing_left": 1.0, "landing_right": 1.0}}))
            .unwrap();
        assert!(s.llm.contains("auto-verified: Landing gear"), "{s:?}");
        assert!(s.llm.contains("Flaps"));
        assert!(s.spoken.contains("Landing gear confirmed") && s.spoken.contains("Flaps."), "{s:?}");
        r.complete(false, &json!({})).unwrap(); // flaps (verbal)
        let end = r.complete(false, &json!({})).unwrap(); // landing lights (no telemetry now -> verbal)
        assert!(end.llm.contains("COMPLETE") && end.spoken.contains("complete"), "{end:?}");
    }

    /// Gear lever UP (1.0) when the checklist needs DOWN: must warn, not tick off.
    #[test]
    fn telemetry_disagreement_is_flagged() {
        let mut r = runner();
        let s = r.start("before landing", &json!({"cockpit": {"gear_lever": 1.0}})).unwrap();
        assert!(s.llm.contains("TELEMETRY DISAGREES"), "{s:?}");
        assert!(s.spoken.contains("Cockpit shows otherwise"), "{s:?}");
    }

    /// "Engine Start 3" must look at engine 3's switches, not engine 1's.
    #[test]
    fn engine_start_variant_checks_its_own_engine() {
        let mut r = runner();
        assert!(r.list().contains("Engine Start 3"));
        // nacelle3 = AUTO (0.0) => item 2 auto-verifies; nacelle1 = 1.0 must be ignored.
        r.start("engine start 3", &json!({"cockpit": {"nacelle3": 0.0, "nacelle1": 1.0}})).unwrap();
        for _ in 0..5 {
            r.complete(false, &json!({"cockpit": {"eng3": 0.5}})).unwrap();
        }
        // Last item (switch in RUN = 0.5) auto-verifies, finishing the checklist.
        let end = r.complete(false, &json!({"cockpit": {"eng3": 0.5}})).unwrap();
        assert!(end.llm.contains("COMPLETE") && end.llm.contains("auto-verified Engine 3 control switch"), "{end:?}");
    }

    /// No telemetry at all: auto items must degrade to verbal, with no false alarm.
    #[test]
    fn all_checklists_present_and_nonempty() {
        let r = runner();
        let names = r.names();
        for want in [
            "Airdrop Run", "Airdrop Setup", "APU Start", "Before Landing", "Before Takeoff", "Electrical Power-Up",
            "Engine Fire 1", "Engine Fire 4", "Engine Shutdown", "Engine Start 2",
        ] {
            assert!(names.iter().any(|n| n == want), "missing {want}: {names:?}");
        }
        for c in load_dir("checklists").unwrap() {
            assert!(!c.items.is_empty(), "{} has no items", c.name);
            assert!(c.items.iter().all(|i| i.source.is_some()), "{} has an item with no manual source", c.name);
        }
    }

    /// Every `cockpit.<name>` an auto rule reads must actually be exported by the Lua script,
    /// otherwise that item silently degrades to verbal forever.
    #[test]
    fn auto_keys_are_exported_by_the_lua() {
        let lua = std::fs::read_to_string("lua/copilot_export.lua").unwrap();
        for c in load_dir("checklists").unwrap() {
            for it in &c.items {
                for a in &it.auto {
                    if let Some(name) = a.key.strip_prefix("cockpit.") {
                        assert!(lua.contains(&format!("{name} =")), "{}: {} not exported by Lua", c.name, a.key);
                    }
                    // engine.<param><n>, e.g. engine.ng3 -> the Lua's ENGINE_PARAMS must define "ng = ...".
                    if let Some(name) = a.key.strip_prefix("engine.") {
                        let base = name.trim_end_matches(|ch: char| ch.is_ascii_digit());
                        assert!(lua.contains(&format!("{base} = \"eng_%d_")), "{}: {} not exported by Lua", c.name, a.key);
                    }
                }
            }
        }
    }

    #[test]
    fn missing_key_falls_back_to_verbal() {
        let mut r = runner();
        let s = r.start("before landing", &Value::Null).unwrap();
        assert!(s.llm.contains("Landing gear") && !s.llm.contains("DISAGREES"), "{s:?}");
        assert!(!s.spoken.contains("otherwise"));
    }

    #[test]
    fn skipped_items_are_reported_and_status_repeats_with_expected_answer() {
        let mut r = runner();
        r.start("before landing", &Value::Null).unwrap();
        assert!(r.is_active());
        assert!(r.status(&Value::Null).spoken.contains("Expected: DOWN"));
        r.complete(true, &Value::Null).unwrap(); // skip gear
        r.complete(false, &Value::Null).unwrap();
        let end = r.complete(false, &Value::Null).unwrap();
        assert!(end.spoken.contains("1 item skipped"), "{end:?}");
        assert!(!r.is_active());
    }
}

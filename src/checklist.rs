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
}

impl Runner {
    pub fn new(lists: Vec<Checklist>) -> Self {
        Self { lists, active: None }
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
    pub fn start(&mut self, name: &str, state: &Value) -> Result<String> {
        let want = name.to_lowercase();
        let idx = self
            .lists
            .iter()
            .position(|c| c.name.to_lowercase() == want)
            .or_else(|| self.lists.iter().position(|c| c.name.to_lowercase().contains(&want)))
            .with_context(|| format!("no checklist matching '{name}'"))?;

        self.active = Some(Active { list: idx, next: 0, log: vec![] });

        let mut s = format!("Started {}.", self.lists[idx].name);
        if self.lists[idx].draft {
            s.push_str(" Note: this checklist is a DRAFT derived from the manual, not an official procedure; mention that once.");
        }
        s.push('\n');
        s.push_str(&self.advance(state)); // skips leading auto-verified items, describes the first real stop
        Ok(s)
    }

    /// Marks the current item done (or skipped) and moves to the next one.
    pub fn complete(&mut self, skipped: bool, state: &Value) -> Result<String> {
        let a = self.active.as_mut().context("no active checklist")?;
        let item = &self.lists[a.list].items[a.next];
        a.log.push(format!("{} {}", if skipped { "SKIPPED" } else { "done" }, item.challenge));
        a.next += 1;
        Ok(self.advance(state))
    }

    /// Cancels the running checklist.
    pub fn abort(&mut self) -> String {
        match self.active.take() {
            Some(a) => format!("Aborted {} at item {}.", self.lists[a.list].name, a.next + 1),
            None => "No active checklist.".into(),
        }
    }

    /// Progress report: how far along, what's been done, what's current.
    pub fn status(&mut self, state: &Value) -> String {
        match &self.active {
            None => "No active checklist.".into(),
            Some(a) => {
                let c = &self.lists[a.list];
                format!(
                    "{}: {}/{} items. Log: [{}]\nCurrent: {}",
                    c.name,
                    a.next,
                    c.items.len(),
                    a.log.join("; "),
                    self.describe_current(state)
                )
            }
        }
    }

    /// Text describing the item we're waiting on. Appends a TELEMETRY DISAGREES
    /// warning when the item's auto rules currently fail. Requires an active checklist
    /// with `next` in range (callers guarantee this).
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

    /// Moves forward over every item telemetry already confirms, stopping at the first
    /// item that needs the pilot (verbal, or auto-but-failing). If it runs off the end,
    /// the checklist is complete and `active` is cleared. Returns the text for Claude.
    fn advance(&mut self, state: &Value) -> String {
        let mut verified = Vec::new(); // challenges ticked off automatically during this call

        loop {
            let a = self.active.as_mut().unwrap();
            let c = &self.lists[a.list];

            // Past the last item: finished.
            if a.next >= c.items.len() {
                let name = c.name.clone();
                let mut log = std::mem::take(&mut a.log);
                log.extend(verified.iter().map(|v: &String| format!("auto-verified {v}")));
                self.active = None;
                return format!("{name} COMPLETE. Log: [{}]", log.join("; "));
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

        let mut s = String::new();
        if !verified.is_empty() {
            s.push_str(&format!("Telemetry auto-verified: {}.\n", verified.join(", ")));
        }
        s.push_str(&self.describe_current(state));
        s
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
        assert!(s.contains("auto-verified: Landing gear"), "{s}");
        assert!(s.contains("Flaps"));
        r.complete(false, &json!({})).unwrap(); // flaps (verbal)
        let end = r.complete(false, &json!({})).unwrap(); // landing lights (no telemetry now -> verbal)
        assert!(end.contains("COMPLETE"), "{end}");
    }

    /// Gear lever UP (1.0) when the checklist needs DOWN: must warn, not tick off.
    #[test]
    fn telemetry_disagreement_is_flagged() {
        let mut r = runner();
        let s = r.start("landing", &json!({"cockpit": {"gear_lever": 1.0}})).unwrap();
        assert!(s.contains("TELEMETRY DISAGREES"), "{s}");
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
        assert!(end.contains("COMPLETE") && end.contains("auto-verified Engine 3 control switch"), "{end}");
    }

    /// No telemetry at all: auto items must degrade to verbal, with no false alarm.
    #[test]
    fn missing_key_falls_back_to_verbal() {
        let mut r = runner();
        let s = r.start("landing", &Value::Null).unwrap();
        assert!(s.contains("Landing gear") && !s.contains("DISAGREES"), "{s}");
    }
}

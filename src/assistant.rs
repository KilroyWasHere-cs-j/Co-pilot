//! The single front door for everything the pilot says or types.
//!
//! ```text
//!   pilot text ──► intents::parse ──hit──► checklist Runner / navigation answer /
//!                       │                  CNI key presses                        (instant, free)
//!                       │ no match
//!                       ▼
//!                  Brain (CLI or API) ──► spoken reply                          (a few seconds)
//! ```
//!
//! Voice mode and text mode both call [`Assistant::ask`] and don't care which path answered.
//!
//! Safety design: checklist steps and CNI keys are only triggered by rule-matched pilot commands. The CLI
//! brain may additionally ask for switches (`DO:` lines), limited to exact names from the module's bindings.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;

use crate::autopilot;
use crate::checklist::Runner;
use crate::cli_brain::CliBrain;
use crate::cni::{self, CniLink};
use crate::debrief;
use crate::fuel;
use crate::intents::{self, Intent};
use crate::nav;
use crate::query_model::Conversation;
use crate::telemetry::SharedState;

/// The language-model backends. An enum (rather than a trait object) keeps this simple:
/// `async fn` in traits needs extra machinery, and there are only two backends.
pub enum Brain {
    /// Claude Code CLI - uses your Claude plan. Default.
    Cli(CliBrain),
    /// Claude API with a tool-calling loop - separate API billing. Select with `COPILOT_BRAIN=api`.
    Api(Conversation),
}

impl Brain {
    async fn ask(&mut self, text: &str) -> Result<String> {
        match self {
            Brain::Cli(b) => b.ask(text).await,
            Brain::Api(b) => b.ask(text).await,
        }
    }
}

pub struct Assistant {
    brain: Brain,
    /// Shared with the brain (the API backend's tools and the CLI backend's prompt use it too).
    checklists: Arc<Mutex<Runner>>,
    state: SharedState,
    /// Sends key presses to the sim. `None` if the module files couldn't be read.
    cni: Option<Arc<CniLink>>,
}

impl Assistant {
    pub fn new(mut brain: Brain, checklists: Arc<Mutex<Runner>>, state: SharedState, cni: Option<Arc<CniLink>>) -> Self {
        if let (Brain::Cli(b), Some(link)) = (&mut brain, &cni) {
            b.controls = link.control_names().join("\n");
        }
        Self { brain, checklists, state, cni }
    }

    /// Returns the text to show and speak.
    pub async fn ask(&mut self, text: &str) -> Result<String> {
        // Fast path: recognized commands never touch the network. The checklist lock is held
        // only while parsing and is released before any `.await`.
        let intent = {
            let ck = self.checklists.lock().unwrap();
            intents::parse(text, &ck)
        };
        // A switch command in looser words: "taxi lights on please", "can you turn them off".
        let intent = intent.or_else(|| {
            let plain = strip_politeness(text);
            let ck = self.checklists.lock().unwrap();
            match intents::parse(&plain, &ck) {
                Some(i @ Intent::Click(_)) => Some(i),
                _ => (plain.contains(' ') && self.knows(&plain)).then(|| Intent::Click(plain)),
            }
        });
        match intent {
            // A switch phrase that matches nothing ("turn them off") needs the AI's sense of context.
            Some(Intent::Click(what)) if self.cni.is_some() && !self.knows(&what) && matches!(self.brain, Brain::Cli(_)) => self.ask_brain(text).await,
            Some(i) => {
                let switch = matches!(i, Intent::Click(_));
                let reply = self.run_intent(i).await;
                if let (true, Brain::Cli(b)) = (switch, &mut self.brain) {
                    b.note(text, &reply);
                }
                Ok(reply)
            }
            None => self.ask_brain(text).await,
        }
    }

    fn knows(&self, phrase: &str) -> bool {
        self.cni.as_ref().is_some_and(|l| l.knows(phrase))
    }

    /// Asks the AI, then carries out any `DO:` lines in its answer.
    async fn ask_brain(&mut self, text: &str) -> Result<String> {
        let answer = self.brain.ask(text).await?;
        let (mut said, actions) = split_actions(&answer);
        if !actions.is_empty() && old_exporter(&self.state.read().unwrap()) {
            return Ok(OLD_EXPORTER.into());
        }
        for name in actions {
            let done = match &self.cni {
                // Exact names only: the AI must not rely on the looser matching meant for speech.
                Some(link) if link.control_names().contains(&name.as_str()) => link.click(&name),
                _ => format!("I don't have a control called {name}."),
            };
            if !said.is_empty() {
                said.push(' ');
            }
            said.push_str(&done);
        }
        Ok(said)
    }

    async fn run_intent(&mut self, intent: Intent) -> String {
        let snap = self.state.read().unwrap().clone();
        if matches!(intent, Intent::Click(_) | Intent::Cni(_) | Intent::CniDirect(_) | Intent::Autopilot(_) | Intent::Flaps(_)) && old_exporter(&snap) {
            return OLD_EXPORTER.into();
        }
        match intent {
            Intent::Nav(q) => nav::answer(q, &snap),
            Intent::Fuel => fuel::report(&snap),
            Intent::FuelToWaypoint => fuel::make_waypoint(&snap),
            Intent::Autopilot(cmd) => self.autopilot(cmd).await,
            Intent::Flaps(pct) => self.flaps(pct).await,
            Intent::Debrief => debrief::report(&snap, &self.checklists.lock().unwrap().skipped),
            Intent::Mute(on) => {
                self.set_state("muted", serde_json::json!(on));
                if on { "Going quiet. Say unmute when you want me back.".into() } else { "Back with you.".into() }
            }
            Intent::SetBingo(lb) => {
                self.set_state("bingo_lb", serde_json::json!(lb));
                format!("Bingo set, {lb} pounds.")
            }
            Intent::Cni(keys) => self.press(&keys),
            Intent::CniDirect(ident) => self.cni_direct(&ident).await,
            Intent::Click(what) => match &self.cni {
                Some(link) => link.click(&what),
                None => "I can't work the switches: I couldn't read the module files.".into(),
            },
            checklist_intent => self.run_checklist_intent(checklist_intent, &snap),
        }
    }

    /// Works the autopilot, then checks the engage switch actually stayed where it was put (it
    /// springs back if an engagement condition isn't met).
    async fn autopilot(&mut self, cmd: autopilot::Command) -> String {
        let Some(link) = self.cni.clone() else { return "I can't work the autopilot: I couldn't read the module files.".into() };
        let sent = link.click(cmd.control);
        if !sent.starts_with("Clicked") {
            return sent;
        }
        let Some(want) = cmd.engage else { return format!("Pressed {}. Check the light.", cmd.label) };
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let now = self.state.read().unwrap()["cockpit"]["ap_engage"].as_f64();
        match (want, now.map(|v| v > 0.5)) {
            (true, Some(true)) => "Autopilot engaged.".into(),
            (true, Some(false)) => "Autopilot didn't stay engaged. Check the turn knob is centred, trim tab normal, and the pitch and lateral switches.".into(),
            (false, Some(false)) => "Autopilot off.".into(),
            (false, Some(true)) => "The autopilot switch is still engaged. Use your yoke disconnect.".into(),
            (_, None) => "Autopilot switch sent. I can't see whether it took.".into(),
        }
    }

    /// Moves the flap lever and reports where it actually ended up.
    async fn flaps(&mut self, pct: u32) -> String {
        let Some(link) = self.cni.clone() else { return "I can't move the flaps: I couldn't read the module files.".into() };
        if let Err(e) = link.flaps(f64::from(pct) / 100.0) {
            return format!("Couldn't move the flaps: {e}");
        }
        tokio::time::sleep(Duration::from_millis(2000)).await;
        match self.state.read().unwrap()["cockpit"]["flap_lever"].as_f64() {
            Some(v) if (v * 100.0 - f64::from(pct)).abs() <= 6.0 => format!("Flap lever {pct} percent."),
            Some(v) => format!("I asked for {pct} percent but the lever shows {:.0}. Set it yourself.", v * 100.0),
            None => format!("Sent flaps {pct}. I can't see the lever, so check it."),
        }
    }

    /// Puts a pilot setting in the shared state, where the callout monitor can see it.
    fn set_state(&self, key: &str, value: serde_json::Value) {
        let mut state = self.state.write().unwrap();
        if !state.is_object() {
            *state = serde_json::json!({});
        }
        state[key] = value;
    }

    /// The checklist-related intents. (Separate so the `Mutex` guard's scope is obvious.)
    fn run_checklist_intent(&self, intent: Intent, snap: &serde_json::Value) -> String {
        let mut ck = self.checklists.lock().unwrap();
        match intent {
            Intent::Start(name) => ck.start(&name, snap).map(|r| r.spoken).unwrap_or_else(|e| format!("{e}")),
            Intent::Which(names) => format!("Which one? {}.", names.join(", ")),
            Intent::Complete => ck.complete(false, snap).map(|r| r.spoken).unwrap_or_else(|e| format!("{e}")),
            Intent::Skip => ck.complete(true, snap).map(|r| r.spoken).unwrap_or_else(|e| format!("{e}")),
            Intent::Repeat => ck.status(snap).spoken,
            Intent::Abort => ck.abort().spoken,
            Intent::List => {
                let names = ck.names();
                format!("I have {} checklists: {}.", names.len(), names.join(", "))
            }
            // Nav / Cni / CniDirect are handled in `run_intent`.
            _ => String::new(),
        }
    }

    /// Sends keys to the CNI-MU and describes what was pressed.
    fn press(&self, keys: &[String]) -> String {
        let Some(link) = &self.cni else { return "CNI control isn't available: I couldn't read the module files.".into() };
        match link.press(keys) {
            Ok(()) => spoken_keys(keys),
            Err(e) => format!("Couldn't press that: {e}"),
        }
    }

    /// "CNI direct to <ident>": press DIR, type the identifier, press the DIRECT TO line key. It never
    /// presses EXEC: the pilot confirms that explicitly. The screen is checked first, so nothing is
    /// typed if DIR didn't take or the scratchpad already holds text.
    async fn cni_direct(&mut self, ident: &str) -> String {
        let Some(link) = self.cni.clone() else { return "CNI control isn't available: I couldn't read the module files.".into() };
        let keys = match cni::text_to_keys(ident) {
            Ok(k) => k,
            Err(e) => return format!("Can't type that: {e}"),
        };
        if let Err(e) = link.press(&["DIR".into()]) {
            return format!("Couldn't press DIR: {e}");
        }
        // Give the screen time to change and be read back (indicators arrive every 0.5 s).
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let blocks = self.cni_blocks();
        if !blocks.iter().any(|b| b.contains("DIRECT TO")) {
            return "I pressed DIR but don't see a DIRECT TO line, so I haven't typed anything.".into();
        }
        // An empty scratchpad is the last element and shows only its name.
        if blocks.last().is_some_and(|b| b != "cni_scratchpad") {
            return "The scratchpad isn't empty. Clear it, then say that again.".into();
        }
        let mut all = keys.clone();
        all.push(cni::DIRECT_TO_KEY.into());
        match link.press(&all) {
            Ok(()) => format!("Direct to {ident} entered. Check it, then say CNI execute."),
            Err(e) => format!("Couldn't type the identifier: {e}"),
        }
    }

    fn cni_blocks(&self) -> Vec<String> {
        let st = self.state.read().unwrap();
        st["cni"]["blocks"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default()
    }
}

const OLD_EXPORTER: &str = "I can't do that yet: DCS is still running the old export script, which ignores me. Leave the mission or server and join again.";

/// DCS only loads the export script when a mission starts, so an updated one may not be running.
fn old_exporter(state: &serde_json::Value) -> bool {
    state.get("t").is_some() && state["exporter"].as_u64().unwrap_or(1) < 2
}

/// Drops the polite wrapping around a command: "hey, can you ... for me please" -> "...".
fn strip_politeness(text: &str) -> String {
    let lower = text.to_lowercase();
    let mut w: Vec<&str> = lower.split(|c: char| !c.is_alphanumeric()).filter(|x| !x.is_empty()).collect();
    while w.first().is_some_and(|x| matches!(*x, "hey" | "ok" | "okay" | "copilot" | "can" | "could" | "would" | "will" | "you" | "please" | "go" | "ahead" | "and")) {
        w.remove(0);
    }
    while w.last().is_some_and(|x| matches!(*x, "please" | "now" | "me" | "for" | "thanks")) {
        w.pop();
    }
    w.join(" ")
}

/// Separates the AI's spoken words from its "DO: <control name>" lines (at most four are honoured).
fn split_actions(answer: &str) -> (String, Vec<String>) {
    let mut said = Vec::new();
    let mut actions = Vec::new();
    for line in answer.lines().map(str::trim).filter(|l| !l.is_empty()) {
        match line.strip_prefix("DO:") {
            Some(name) if actions.len() < 4 => actions.push(name.trim().to_string()),
            Some(_) => {}
            None => said.push(line),
        }
    }
    (said.join(" "), actions)
}

/// "LEGS." / "Left 3." / "Typed K S E A."
fn spoken_keys(keys: &[String]) -> String {
    if keys.len() == 1 {
        let k = &keys[0];
        if let (Some(side), Some(n)) = (k.get(..1), k.get(1..)) {
            if n.len() == 1 && n.chars().all(|c| c.is_ascii_digit()) && (side == "L" || side == "R") {
                return format!("{} {n}.", if side == "L" { "Left" } else { "Right" });
            }
        }
        return format!("{}.", k.to_lowercase());
    }
    format!("Typed {}.", keys.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checklist::load_dir;
    use crate::knowledge::Manual;
    use serde_json::json;
    use std::sync::RwLock;

    /// Builds an assistant whose brain would fail if reached - proving the fast path never calls it.
    fn assistant_with(state: serde_json::Value) -> Assistant {
        let state: SharedState = Arc::new(RwLock::new(state));
        let ck = Arc::new(Mutex::new(Runner::new(load_dir("checklists").unwrap())));
        let manual = Arc::new(Manual::load("data/c130j_manual.txt").unwrap());
        // Point the CLI backend at a nonexistent program: any attempt to use the brain errors out.
        // SAFETY: tests in this module only ever set this same value, so concurrent sets agree.
        unsafe { std::env::set_var("COPILOT_CLAUDE_PATH", "no-such-claude") };
        let brain = CliBrain::new(state.clone(), manual, ck.clone());
        Assistant::new(Brain::Cli(brain), ck, state, None)
    }

    fn assistant() -> Assistant {
        assistant_with(json!({"cockpit": {"gear_lever": 0.0}}))
    }

    #[tokio::test]
    async fn says_so_when_dcs_runs_an_old_export_script() {
        let mut a = assistant_with(json!({"t": 5.0}));
        assert_eq!(a.ask("click parking brake on").await.unwrap(), OLD_EXPORTER);
        assert!(!old_exporter(&json!({"t": 5.0, "exporter": 2})));
    }

    #[test]
    fn polite_wrapping_and_action_lines() {
        assert_eq!(strip_politeness("Hey, can you turn on the taxi lights for me, please?"), "turn on the taxi lights");
        assert_eq!(split_actions("Roger.\nDO: Wing Taxi Lights - On\n"), ("Roger.".into(), vec!["Wing Taxi Lights - On".to_string()]));
        assert_eq!(split_actions("Two tanks.").1.len(), 0);
    }

    /// Against the real module: loose phrasing clicks without the AI (which would error here).
    #[tokio::test]
    async fn loose_switch_phrases_click_without_any_ai() {
        let Ok(map) = crate::module_map::ModuleMap::load() else { return };
        let sim = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let link = CniLink::with_addr(Arc::new(map), &sim.local_addr().unwrap().to_string()).unwrap();
        let mut a = assistant();
        a.cni = Some(Arc::new(link));
        for said in ["taxi lights on please", "can you turn on the taxi lights?"] {
            assert_eq!(a.ask(said).await.unwrap(), "Clicked Wing Taxi Lights - On, Wheel Taxi Lights - On.", "{said}");
        }
        assert!(a.ask("is it dark out").await.is_err(), "ordinary talk goes to the AI");
    }

    #[tokio::test]
    async fn checklist_conversation_works_without_any_ai() {

        let mut a = assistant();
        let r = a.ask("run the before landing checklist").await.unwrap();
        assert!(r.contains("Before Landing") && r.contains("Landing gear confirmed") && r.contains("Flaps"), "{r}");
        assert!(a.ask("check").await.unwrap().contains("Landing lights"));
        assert!(a.ask("skip").await.unwrap().contains("complete"));
        assert!(a.ask("what checklists do you have").await.unwrap().contains("Engine Start 3"));
    }

    #[tokio::test]
    async fn unrecognized_text_reaches_the_brain() {
        let mut a = assistant();
        assert!(a.ask("how does the bleed air system work").await.is_err()); // brain unavailable => error, so it WAS called
    }

    #[tokio::test]
    async fn navigation_questions_are_answered_instantly_from_the_route() {
        const NM: f64 = 1852.0;
        let mut st = json!({"pos_x": 0.0, "pos_z": 0.0, "heading_rad": 0.0, "gs_ms": 154.3, "route": {"goto": 2, "pts": [[0.0, -NM], [0.0, 24.0 * NM]]}});
        nav::derive(&mut st);
        let mut a = assistant_with(st);
        assert_eq!(a.ask("how far to the next waypoint").await.unwrap(), "Waypoint 2 is 24 miles away.");
        assert!(a.ask("what heading to the next waypoint").await.unwrap().contains("bearing 090"));
    }

    #[tokio::test]
    async fn cni_commands_without_a_link_say_so_instead_of_failing() {
        let mut a = assistant();
        assert!(a.ask("CNI legs").await.unwrap().contains("isn't available"));
    }

    #[test]
    fn key_press_phrasing() {
        assert_eq!(spoken_keys(&["LEGS".into()]), "legs.");
        assert_eq!(spoken_keys(&["L3".into()]), "Left 3.");
        assert_eq!(spoken_keys(&["K".into(), "S".into()]), "Typed K S.");
    }
}

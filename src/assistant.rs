//! The single front door for everything the pilot says or types.
//!
//! ```text
//!   pilot text ──► intents::parse ──hit──► checklist Runner ──► spoken reply   (instant, free)
//!                       │ no match
//!                       ▼
//!                  Brain (CLI or API) ──► spoken reply                          (a few seconds)
//! ```
//!
//! Voice mode and text mode both call [`Assistant::ask`] and don't care which path answered.

use std::sync::{Arc, Mutex};

use anyhow::Result;

use crate::checklist::Runner;
use crate::cli_brain::CliBrain;
use crate::intents::{self, Intent};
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
}

impl Assistant {
    pub fn new(brain: Brain, checklists: Arc<Mutex<Runner>>, state: SharedState) -> Self {
        Self { brain, checklists, state }
    }

    /// Returns the text to show and speak.
    pub async fn ask(&mut self, text: &str) -> Result<String> {
        // Fast path: recognized commands never touch the network.
        if let Some(reply) = self.try_intent(text) {
            return Ok(reply);
        }
        self.brain.ask(text).await
    }

    /// Runs a recognized command against the checklist runner, or returns `None` if the
    /// text isn't a command. The std `Mutex` guard is dropped before any `.await`.
    fn try_intent(&self, text: &str) -> Option<String> {
        let snap = self.state.read().unwrap().clone();
        let mut ck = self.checklists.lock().unwrap();
        let intent = intents::parse(text, &ck)?;
        Some(match intent {
            Intent::Start(name) => ck.start(&name, &snap).map(|r| r.spoken).unwrap_or_else(|e| format!("{e}")),
            Intent::Which(names) => format!("Which one? {}.", names.join(", ")),
            Intent::Complete => ck.complete(false, &snap).map(|r| r.spoken).unwrap_or_else(|e| format!("{e}")),
            Intent::Skip => ck.complete(true, &snap).map(|r| r.spoken).unwrap_or_else(|e| format!("{e}")),
            Intent::Repeat => ck.status(&snap).spoken,
            Intent::Abort => ck.abort().spoken,
            Intent::List => {
                let names = ck.names();
                format!("I have {} checklists: {}.", names.len(), names.join(", "))
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checklist::load_dir;
    use crate::knowledge::Manual;
    use serde_json::json;
    use std::sync::RwLock;

    /// Builds an assistant whose brain would fail if reached - proving the fast path never calls it.
    fn assistant() -> Assistant {
        let state: SharedState = Arc::new(RwLock::new(json!({"cockpit": {"gear_lever": 0.0}})));
        let ck = Arc::new(Mutex::new(Runner::new(load_dir("checklists").unwrap())));
        let manual = Arc::new(Manual::load("data/c130j_manual.txt").unwrap());
        // Point the CLI backend at a nonexistent program: any attempt to use the brain errors out.
        // SAFETY: tests in this module only ever set this same value, so concurrent sets agree.
        unsafe { std::env::set_var("COPILOT_CLAUDE_PATH", "no-such-claude") };
        let brain = CliBrain::new(state.clone(), manual, ck.clone());
        Assistant::new(Brain::Cli(brain), ck, state)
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
}

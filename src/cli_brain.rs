//! Brain backend that uses the **Claude Code command-line tool** (`claude -p`).
//!
//! Why: the Claude API is billed separately from a Claude app subscription. The `claude`
//! command, once you've run `claude auth login`, answers using your subscription instead.
//!
//! How it differs from the API backend (`query_model.rs`):
//!
//! * **No tool-calling loop.** `claude -p` is one-shot text in, text out, so instead of
//!   letting the model ask for data, *we* gather everything relevant first and put it in the
//!   prompt: live telemetry, checklist state, the best-matching manual pages, and the last
//!   few exchanges. One question = one `claude` run (a few seconds, mostly startup).
//! * **Stateless between runs**, so we replay a short rolling history ourselves.
//! * **Locked down:** built-in tools disabled (`--tools ""`), no MCP servers, no slash
//!   commands, run from a temp directory so no project files/CLAUDE.md are picked up.
//!
//! Usage counts against your plan's limits. The default model is the cheap/fast `haiku`
//! alias; override with `COPILOT_CLI_MODEL` (e.g. `sonnet`).

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::checklist::Runner;
use crate::knowledge::Manual;
use crate::telemetry::SharedState;

/// Standing instructions. Everything the model needs to know arrives in the prompt, so
/// this stresses: use only the supplied context, be brief, speak numbers naturally.
const SYSTEM: &str = "You are the co-pilot (right seat) of a DCS World C-130J Super Hercules. \
Your replies are spoken aloud by a text-to-speech voice: be brief and radio-style, one to three \
short sentences, no markdown, no lists, no emoji. \
Each message contains context blocks: <live_state> (JSON from the sim, SI units: metres, \
metres/second, radians - convert to feet, knots and degrees when speaking; `nav` is already in nautical \
miles, knots and degrees, `gauge` holds overhead gauge readings in the cockpit's own units, `cni` is the \
CNI-MU screen text), <checklist> (the \
running checklist, if any) and <manual_excerpts> (pages from the C-130J manual, with page numbers). \
Answer ONLY from this context and general aviation knowledge. Never invent numbers, limits or \
checklist items: if the manual excerpts do not cover the question, say so plainly. \
You can operate the switches listed in <controls>. To do that, end your reply with one line per switch, \
exactly 'DO: <name copied from the list>'. Only do this when the pilot's latest message asks you to change \
something (work out what they mean from the conversation and live_state, e.g. 'turn them off again' or \
'it is getting dark out here'); never for a question, and never on your own initiative. If it is unclear \
which switch they mean, or it is an emergency, fuel dump, jettison or landing gear control they did not \
plainly name, ask instead. The program carries the DO lines out and reports them, so do not say it is \
done yourself. For the CNI the pilot says 'CNI direct to <waypoint>'; for checklists, 'run the engine \
start checklist', 'check' or 'skip'. Other phrases the program handles itself: 'mute', 'unmute', 'how is our fuel', \
'set bingo fuel <pounds>', 'can we make the next waypoint', 'debrief', 'go direct to <waypoint>', 'flaps 50', 'autopilot on', 'altitude hold'.";

/// The file the pilot edits to set the co-pilot's character.
const PERSONALITY_FILE: &str = "personality.md";
const PERSONALITY_CHARS: usize = 2000;

/// The personality block for a prompt, or empty if there is no file. Read on every question, so
/// edits apply without a restart. It shapes tone only; the rules in the system prompt still apply.
pub fn personality() -> String {
    let text = std::fs::read_to_string(PERSONALITY_FILE).unwrap_or_default();
    let text: String = text.trim().chars().take(PERSONALITY_CHARS).collect();
    if text.is_empty() {
        return String::new();
    }
    format!("<personality>\nHow to sound. This changes tone and wording only, never the rules about facts or operating anything.\n{text}\n</personality>\n")
}

/// How many past question/answer pairs to replay in each prompt.
const HISTORY_PAIRS: usize = 4;
/// Pages of manual text to include, and the cap on each page's length (keeps prompts, and
/// therefore latency and plan usage, small).
const MANUAL_PAGES: usize = 4;
const PAGE_CHARS: usize = 3500;
/// Give up on a single `claude` run after this long.
const TIMEOUT: Duration = Duration::from_secs(60);

pub struct CliBrain {
    exe: PathBuf,
    model: String,
    state: SharedState,
    manual: Arc<Manual>,
    checklists: Arc<Mutex<Runner>>,
    /// Names of the switches the AI may ask to have operated, one per line.
    pub controls: String,
    /// Recent (question, answer) pairs, oldest first.
    history: Vec<(String, String)>,
}

impl CliBrain {
    /// `COPILOT_CLAUDE_PATH` overrides where to find the executable (default: `claude` on PATH).
    pub fn new(state: SharedState, manual: Arc<Manual>, checklists: Arc<Mutex<Runner>>) -> Self {
        let exe = std::env::var_os("COPILOT_CLAUDE_PATH").map(PathBuf::from).unwrap_or_else(|| "claude".into());
        let model = std::env::var("COPILOT_CLI_MODEL").unwrap_or_else(|_| "haiku".into());
        Self { exe, model, state, manual, checklists, controls: String::new(), history: Vec::new() }
    }

    /// Answers one question.
    pub async fn ask(&mut self, text: &str) -> Result<String> {
        let prompt = self.build_prompt(text);
        let answer = self.run(&prompt).await?;
        self.note(text, &answer);
        Ok(answer)
    }

    /// Remembers an exchange, including ones handled without the AI, so follow-ups make sense.
    pub fn note(&mut self, said: &str, reply: &str) {
        self.history.push((said.to_string(), reply.to_string()));
        if self.history.len() > HISTORY_PAIRS {
            self.history.remove(0);
        }
    }

    /// Assembles the context blocks + recent history + the new question.
    fn build_prompt(&self, question: &str) -> String {
        let snap = self.state.read().unwrap().clone();
        // `brief` drops the bulky raw screen text and route list; the derived nav/gauge/cni values stay.
        let state = if snap.is_null() { "No telemetry received from DCS yet.".to_string() } else { crate::derive::brief(&snap).to_string() };
        let checklist = self.checklists.lock().unwrap().status(&snap).llm;

        // Search with the question plus the previous one, so a follow-up like "and the next one?"
        // still finds relevant pages.
        let query = match self.history.last() {
            Some((prev, _)) => format!("{prev} {question}"),
            None => question.to_string(),
        };
        let pages: Vec<String> = self
            .manual
            .search(&query, MANUAL_PAGES)
            .into_iter()
            .map(|p| p.chars().take(PAGE_CHARS).collect())
            .collect();
        let manual = if pages.is_empty() { "No matching manual pages.".to_string() } else { pages.join("\n---\n") };

        let mut p = personality();
        p.push_str(&format!(
            "<live_state>\n{state}\n</live_state>\n<checklist>\n{checklist}\n</checklist>\n<manual_excerpts>\n{manual}\n</manual_excerpts>\n"
        ));
        if !self.controls.is_empty() {
            p.push_str(&format!("<controls>\n{}\n</controls>\n", self.controls));
        }
        for (q, a) in &self.history {
            p.push_str(&format!("Pilot: {q}\nCo-pilot: {a}\n"));
        }
        p.push_str(&format!("Pilot: {question}\nCo-pilot:"));
        p
    }

    /// Runs `claude -p` with the prompt on stdin (stdin, not argv, because the prompt can be
    /// many KB and Windows limits command-line length) and returns its stdout.
    async fn run(&self, prompt: &str) -> Result<String> {
        let mut cmd = Command::new(&self.exe);
        cmd.args(["-p", "--model", &self.model])
            .args(["--tools", ""]) // no built-in tools: it can only talk
            .args(["--strict-mcp-config", "--disable-slash-commands", "--no-session-persistence"])
            .args(["--setting-sources", "user"]) // don't load project settings
            .args(["--system-prompt", SYSTEM])
            .current_dir(std::env::temp_dir()) // so no CLAUDE.md / project files are discovered
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd.spawn().with_context(|| {
            format!("could not run `{}`. Install Claude Code and run `claude auth login` (see docs/USER_GUIDE.md)", self.exe.display())
        })?;
        let mut stdin = child.stdin.take().context("no stdin")?;
        stdin.write_all(prompt.as_bytes()).await?;
        drop(stdin); // closing stdin tells `claude -p` the prompt is complete

        let out = tokio::time::timeout(TIMEOUT, child.wait_with_output())
            .await
            .context("claude timed out")??;
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();

        // The CLI prints "Not logged in" on stdout and exits non-zero when you haven't logged in.
        if stdout.contains("Not logged in") || stderr.contains("Not logged in") {
            bail!("the claude command is not logged in - run `claude auth login` once in a terminal");
        }
        if !out.status.success() {
            bail!("claude exited with {}: {} {}", out.status, stdout, stderr);
        }
        if stdout.is_empty() {
            bail!("claude returned no text");
        }
        Ok(stdout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checklist::load_dir;
    use serde_json::json;
    use std::sync::RwLock;

    fn brain(exe: Option<PathBuf>) -> CliBrain {
        let state: SharedState = Arc::new(RwLock::new(json!({"t": 1.0, "ias_ms": 75.0})));
        let manual = Arc::new(Manual::load("data/c130j_manual.txt").unwrap());
        let runner = Arc::new(Mutex::new(Runner::new(load_dir("checklists").unwrap())));
        let mut b = CliBrain::new(state, manual, runner);
        if let Some(e) = exe {
            b.exe = e;
        }
        b
    }

    #[test]
    fn prompt_contains_state_manual_history_and_question() {
        let mut b = brain(None);
        b.history.push(("hello".into(), "roger".into()));
        let p = b.build_prompt("what does the nacelle shutoff valve switch do");
        assert!(p.contains("<live_state>") && p.contains("\"ias_ms\""), "{p}");
        assert!(p.starts_with("<personality>"), "personality.md not included");
        assert!(p.contains("[page"), "manual excerpt missing");
        assert!(p.contains("Pilot: hello\nCo-pilot: roger"));
        assert!(p.ends_with("Pilot: what does the nacelle shutoff valve switch do\nCo-pilot:"));
    }

    /// Plumbing test against a stub that stands in for `claude`: reads stdin, prints a fixed reply.
    #[tokio::test]
    async fn runs_subprocess_and_keeps_history() {
        let stub = std::env::temp_dir().join("copilot_stub_claude.cmd");
        std::fs::write(&stub, "@echo off\r\nmore >nul\r\necho Stub reply, roger.\r\n").unwrap();
        let mut b = brain(Some(stub));
        let a = b.ask("anything").await.unwrap();
        assert_eq!(a, "Stub reply, roger.");
        assert_eq!(b.history.len(), 1);
    }

    #[tokio::test]
    async fn missing_executable_gives_a_helpful_error() {
        let mut b = brain(Some("definitely-not-a-real-claude".into()));
        let e = b.ask("hi").await.unwrap_err().to_string();
        assert!(e.contains("claude auth login"), "{e}");
    }
}

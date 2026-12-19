//! The "brain": a thin client for the Claude Messages API plus the tools Claude can call.
//!
//! How one question works (the "tool-use loop"):
//!
//! 1. We send Claude the conversation so far plus a list of tools it may call.
//! 2. Claude replies with either plain text (done) or one or more `tool_use` blocks
//!    ("please run get_flight_state").
//! 3. We run those tools locally (`run_tool`), append the results to the conversation
//!    as `tool_result` blocks, and call Claude again.
//! 4. Repeat until Claude answers with text. Capped at 6 rounds to avoid runaway loops.
//!
//! The conversation history (`messages`) is kept for the whole session, so Claude
//! remembers earlier questions ("what about the next one?").

use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::{checklist::Runner, knowledge::Manual, telemetry::SharedState};

/// Which Claude model answers. Change this one line to switch models.
const MODEL: &str = "claude-sonnet-5-5";

/// Standing instructions sent with every request. This is where the co-pilot's
/// personality and its rules (brevity, no invented numbers, checklist protocol) live.
const SYSTEM: &str = "You are the co-pilot (right seat) of a DCS World C-130J Super Hercules. \
Be brief and radio-style: replies are spoken aloud, so no markdown, lists, or long preambles. \
Use get_flight_state for anything about the aircraft's current state and search_manual for \
procedures, limits, and systems. Never invent numbers or checklist items; if the manual does \
not cover it, say so.\n\
You cannot operate switches yourself; the pilot can say 'turn on <control>' or 'click <control name>' and \
the co-pilot program does it.\n\
Checklists: when asked to run one, call start_checklist, then read the challenge aloud \
and wait for the pilot's response. When the pilot responds (or says check/skip), call \
complete_item (skipped=true for skips) and read the next challenge. Stop and warn if \
telemetry disagrees. Items marked auto-verified need no callout beyond a brief mention.";

/// How many tool-call rounds we allow for a single question before giving up.
const MAX_TOOL_ROUNDS: usize = 6;

/// HTTP connection + API key.
pub struct Client {
    http: reqwest::Client,
    key: String,
}

impl Client {
    /// Reads the API key from the `ANTHROPIC_API_KEY` environment variable.
    /// (Never hard-code keys in source files that get committed.)
    pub fn from_env() -> Result<Self> {
        let key = std::env::var("ANTHROPIC_API_KEY").context("set ANTHROPIC_API_KEY")?;
        Ok(Self { http: reqwest::Client::new(), key })
    }
}

/// One ongoing chat with Claude, plus everything its tools need to reach.
pub struct Conversation {
    client: Client,
    /// Latest DCS telemetry (read by `get_flight_state` and by checklist auto-checks).
    state: SharedState,
    /// The manual (read by `search_manual`).
    manual: Arc<Manual>,
    /// Checklist progress (read/changed by the checklist tools). Shared with the instant
    /// command path in `assistant.rs`, hence `Arc<Mutex<..>>`.
    checklists: Arc<Mutex<Runner>>,
    /// Full message history in the API's JSON format: alternating user/assistant turns.
    messages: Vec<Value>,
}

impl Conversation {
    pub fn new(client: Client, state: SharedState, manual: Arc<Manual>, checklists: Arc<Mutex<Runner>>) -> Self {
        Self { client, state, manual, checklists, messages: Vec::new() }
    }

    /// Sends the pilot's words to Claude and returns its final spoken-style answer,
    /// running any tools Claude asks for along the way.
    pub async fn ask(&mut self, text: &str) -> Result<String> {
        self.messages.push(json!({"role": "user", "content": text}));

        for _ in 0..MAX_TOOL_ROUNDS {
            let resp = self.call().await?;

            // Save Claude's reply in the history exactly as received. The API requires
            // tool_use blocks to appear in history before their tool_result blocks.
            let content = resp["content"].clone();
            self.messages.push(json!({"role": "assistant", "content": content}));

            // `content` is a list of blocks: text blocks and/or tool_use blocks.
            let blocks = content.as_array().cloned().unwrap_or_default();
            let tool_uses: Vec<&Value> = blocks.iter().filter(|b| b["type"] == "tool_use").collect();

            if tool_uses.is_empty() {
                // No tools requested: this is the final answer. Join its text blocks.
                return Ok(blocks.iter().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join(" "));
            }

            // Run every requested tool and reply with all results in ONE user message.
            let mut results = Vec::new();
            for t in &tool_uses {
                let out = self.run_tool(t["name"].as_str().unwrap_or(""), &t["input"]);
                results.push(json!({
                    "type": "tool_result",
                    "tool_use_id": t["id"], // ties the result to the request that caused it
                    "content": out,
                }));
            }
            self.messages.push(json!({"role": "user", "content": results}));
        }
        bail!("tool loop did not converge after {MAX_TOOL_ROUNDS} rounds")
    }

    /// Executes one tool call and returns its result as text for Claude to read.
    /// Errors are returned as text ("Error: ...") rather than failing the whole
    /// question, so Claude can see what went wrong and react (e.g. ask which checklist).
    fn run_tool(&self, name: &str, input: &Value) -> String {
        // Take a private copy of the telemetry so we don't hold the lock while working.
        let snap = self.state.read().unwrap().clone();

        // Helper: turn a checklist `Result<String>` into plain text.
        let or_err = |r: Result<crate::checklist::Reply>| r.map(|x| x.llm).unwrap_or_else(|e| format!("Error: {e:#}"));
        let mut ck = self.checklists.lock().unwrap();

        match name {
            // ---- live data ----
            "get_flight_state" => {
                if snap.is_null() { "No telemetry received from DCS yet.".into() } else { crate::derive::brief(&snap).to_string() }
            }
            // ---- manual ----
            "search_manual" => {
                let query = input["query"].as_str().unwrap_or("");
                let hits = self.manual.search(query, 3);
                if hits.is_empty() { "No matches.".into() } else { hits.join("\n\n---\n\n") }
            }
            // ---- checklists (state machine lives in checklist.rs) ----
            "list_checklists" => ck.list(),
            "start_checklist" => or_err(ck.start(input["name"].as_str().unwrap_or(""), &snap)),
            "complete_item" => or_err(ck.complete(input["skipped"].as_bool().unwrap_or(false), &snap)),
            "checklist_status" => ck.status(&snap).llm,
            "abort_checklist" => ck.abort().llm,
            other => format!("Unknown tool: {other}"),
        }
    }

    /// Makes one HTTP request to the Messages API with the current history.
    async fn call(&self) -> Result<Value> {
        // Shorthand for tools that take no arguments.
        let no_args = json!({"type": "object", "properties": {}});

        let body = json!({
            "model": MODEL,
            "max_tokens": 1024, // replies are short spoken sentences; this is plenty
            "system": format!("{SYSTEM}\n{}", crate::cli_brain::personality()),
            "messages": self.messages,
            // The tool menu. Claude only sees these descriptions and schemas, so the
            // wording here is what teaches it when to use each tool.
            "tools": [
                {"name": "get_flight_state",
                 "description": "Latest live telemetry from DCS: altitude, airspeed, heading, vertical speed, and a 'cockpit' object of switch positions.",
                 "input_schema": no_args},
                {"name": "search_manual",
                 "description": "Keyword search of the DCS C-130J user manual; returns the most relevant pages.",
                 "input_schema": {"type": "object", "properties": {"query": {"type": "string"}}, "required": ["query"]}},
                {"name": "list_checklists",
                 "description": "List available checklists.",
                 "input_schema": no_args},
                {"name": "start_checklist",
                 "description": "Start a checklist by name; returns the first item that needs a pilot response.",
                 "input_schema": {"type": "object", "properties": {"name": {"type": "string"}}, "required": ["name"]}},
                {"name": "complete_item",
                 "description": "Mark the current checklist item done (or skipped) and get the next one.",
                 "input_schema": {"type": "object", "properties": {"skipped": {"type": "boolean"}}}},
                {"name": "checklist_status",
                 "description": "Progress and current item of the active checklist.",
                 "input_schema": no_args},
                {"name": "abort_checklist",
                 "description": "Cancel the active checklist.",
                 "input_schema": no_args}
            ]
        });

        let resp = self
            .client
            .http
            .post("https://api.anthropic.com/v1/messages")
            .header("x-api-key", &self.client.key)
            .header("anthropic-version", "2023-06-01") // required API version header
            .json(&body)
            .send()
            .await?;

        let status = resp.status();
        let json: Value = resp.json().await?;
        if !status.is_success() {
            // Include the body: API errors explain themselves ("invalid x-api-key", etc.).
            bail!("API {status}: {json}");
        }
        Ok(json)
    }
}

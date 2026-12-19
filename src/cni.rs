//! Operating the CNI-MU (the pilot's keypad-and-screen navigation computer) by "pressing" its keys.
//!
//! # How a key press reaches the sim
//! ```text
//!  Rust (this file)  --UDP "press <device> <command>"-->  copilot_export.lua  (in DCS)
//!                                                          GetDevice(..):performClickableAction(cmd, 1)
//!                                                          ...next frames...  (cmd, 0)   <- release
//! ```
//! Each CNI key is a momentary button: the module's own definition (`cni_key_no_stop` in
//! clickable_defs.lua) sends value 1 on press and 0 on release, so Lua does both, a few frames apart.
//!
//! # Reading the screen
//! The screen text comes back inside the normal telemetry as raw `list_indication` output. Parsing
//! it is best-effort and UNVERIFIED against a live sim: see [`blocks`] and [`DIRECT_TO_KEY`].

use std::net::UdpSocket;
use std::sync::Arc;

use anyhow::{Context, Result, bail};

use crate::controls::{self, Control, Match};
use crate::module_map::ModuleMap;

/// Where the Lua listens for commands. Must match `lua/copilot_export.lua`.
pub const LUA_ADDR: &str = "127.0.0.1:7778";

/// Maps a friendly key name ("LEGS", "L1", "R3", "K", "7", "SPACE") to the module's command name
/// in the `P_CNI` table (`SELECT_1`, `LEGS`, `KBD_K`, ...). `None` for unknown keys.
pub fn command_name(key: &str) -> Option<String> {
    let k = key.trim().to_uppercase();
    // Line select keys: L1-L6 are SELECT_1-6, R1-R6 are SELECT_7-12 (from clickabledata.lua).
    if let (Some(side), Some(num)) = (k.get(..1), k.get(1..)) {
        if let Ok(n) = num.parse::<u32>() {
            if (1..=6).contains(&n) {
                match side {
                    "L" => return Some(format!("SELECT_{n}")),
                    "R" => return Some(format!("SELECT_{}", n + 6)),
                    _ => {}
                }
            }
        }
    }
    let named = match k.as_str() {
        "LEGS" | "DIR" | "EXEC" | "NEXT" | "PREV" | "DEL" | "CLR" | "MARK" | "IFF" | "TOLD" | "CAPS" | "MSN" => k.clone(),
        "INDEX" | "INDX" => "INDEX".into(),
        "MC INDEX" | "MC INDX" => "MC_INDX".into(),
        "NAV CTRL" => "NAV_CTRL".into(),
        "NAV TUNE" => "NAV_TUNE".into(),
        "COMM TUNE" => "COMM_TUNE".into(),
        "SPACE" => "KBD_SPACE".into(),
        "." | "DOT" => "KBD_DOT".into(),
        "/" | "SLASH" => "KBD_SLASH".into(),
        "+/-" | "PLUSMINUS" => "KBD_PLUSMINUS".into(),
        _ => String::new(),
    };
    if !named.is_empty() {
        return Some(named);
    }
    // Single letter or digit on the keypad.
    let mut chars = k.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if c.is_ascii_alphanumeric() => Some(format!("KBD_{c}")),
        _ => None,
    }
}

/// Splits text into key names for typing into the scratchpad: "KSEA 12" -> K S E A SPACE 1 2.
/// Characters the keypad doesn't have are rejected so nothing is silently dropped.
pub fn text_to_keys(text: &str) -> Result<Vec<String>> {
    text.to_uppercase()
        .chars()
        .map(|c| match c {
            ' ' => Ok("SPACE".to_string()),
            '.' => Ok("DOT".to_string()),
            '/' => Ok("SLASH".to_string()),
            c if c.is_ascii_alphanumeric() => Ok(c.to_string()),
            other => bail!("the CNI keypad has no '{other}' key"),
        })
        .collect()
}

/// A way to send key presses to the sim.
pub struct CniLink {
    map: Arc<ModuleMap>,
    sock: UdpSocket,
    /// Everything "click ..." can operate (empty if the bindings file can't be read).
    controls: Vec<Control>,
}

impl CniLink {
    pub fn new(map: Arc<ModuleMap>) -> Result<Self> {
        Self::with_addr(map, LUA_ADDR)
    }

    /// Same, but sending to a different address (used by tests to stand in for DCS).
    pub fn with_addr(map: Arc<ModuleMap>, addr: &str) -> Result<Self> {
        let sock = UdpSocket::bind("127.0.0.1:0").context("binding command socket")?;
        sock.connect(addr)?;
        let controls = controls::load(&map);
        Ok(Self { map, sock, controls })
    }

    /// (device id, command id) for a key, or an error naming what's missing.
    fn resolve(&self, key: &str) -> Result<(u32, u32)> {
        let name = command_name(key).with_context(|| format!("unknown CNI key '{key}'"))?;
        let dev = self.map.device("P_CNI").context("module map has no P_CNI device")?;
        let cmd = self.map.command("P_CNI", &name).with_context(|| format!("module has no P_CNI.{name} command"))?;
        Ok((dev, cmd))
    }

    /// Builds the wire text for a sequence of keys: one "press <dev> <cmd>" line per key.
    pub fn wire(&self, keys: &[String]) -> Result<String> {
        let mut out = String::new();
        for k in keys {
            let (d, c) = self.resolve(k)?;
            out.push_str(&format!("press {d} {c}\n"));
        }
        Ok(out)
    }

    /// Sends the keys; Lua queues and paces them. Returns immediately.
    pub fn press(&self, keys: &[String]) -> Result<()> {
        let w = self.wire(keys)?;
        self.sock.send(w.as_bytes()).context("sending to DCS")?;
        Ok(())
    }

    /// "click parking brake on": operates the matching control(s) and says what was sent.
    pub fn click(&self, phrase: &str) -> String {
        match controls::find(&self.controls, phrase) {
            Match::Press(found) => {
                let wire: String = found.iter().map(|c| act_line(c)).collect();
                if let Err(e) = self.sock.send(wire.as_bytes()) {
                    return format!("Couldn't send that: {e}");
                }
                format!("Clicked {}.", found.iter().map(|c| c.name.as_str()).collect::<Vec<_>>().join(", "))
            }
            Match::Ambiguous(names) => format!("Which one? {}.", names.join(", ")),
            Match::Unknown => format!("I don't know a control called {phrase}."),
        }
    }

    /// Puts the flap lever at `position` (0 = up, 1 = full).
    pub fn flaps(&self, position: f64) -> Result<()> {
        let dev = self.map.device("MECH_INTERFACE").context("module map has no MECH_INTERFACE device")?;
        let cmd = self.map.command("MECH_INTERFACE", "flap_axis").context("module has no flap command")?;
        self.sock.send(format!("act {dev} {cmd} {position}\n").as_bytes())?;
        Ok(())
    }

    /// Does this phrase clearly name something `click` would operate?
    pub fn knows(&self, phrase: &str) -> bool {
        matches!(controls::find(&self.controls, phrase), Match::Press(_))
    }

    /// Every operable control's name, for the AI to choose from.
    pub fn control_names(&self) -> Vec<&str> {
        self.controls.iter().map(|c| c.name.as_str()).collect()
    }

    /// Tells the Lua which indicator ids to read back (CNI screen + gauges).
    pub fn watch(&self, ids: &[usize]) -> Result<()> {
        let list: Vec<String> = ids.iter().map(|i| i.to_string()).collect();
        self.sock.send(format!("ind {}\n", list.join(",")).as_bytes())?;
        Ok(())
    }
}

/// Wire line for one control: "act <dev> <cmd> <value> [<release cmd> <release value>]".
fn act_line(c: &Control) -> String {
    let release = c.release.map_or(String::new(), |(cmd, v)| format!(" {cmd} {v}"));
    format!("act {} {} {}{release}\n", c.device, c.command, c.value)
}

/// Splits raw `list_indication` output into one entry per on-screen element.
///
/// DCS prints blocks separated by lines of dashes: an element name line followed by its text.
/// We keep each block's text lines (dropping the name line when there are several lines).
/// UNVERIFIED format: confirm with `cargo run -- dump`.
pub fn blocks(raw: &str) -> Vec<String> {
    raw.split("-----")
        .map(|chunk| {
            let lines: Vec<&str> = chunk.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('-')).collect();
            match lines.len() {
                0 => String::new(),
                1 => lines[0].to_string(),
                _ => lines[1..].join(" "),
            }
        })
        .filter(|b| !b.is_empty())
        .collect()
}

/// Line key beside "DIRECT TO": the page file (CNI_MU/pages/dir_intc.lua) prints the label on line 11
/// and its entry boxes on line 12, which is the bottom left key.
pub const DIRECT_TO_KEY: &str = "L6";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_names_map_to_module_commands() {
        assert_eq!(command_name("L1").as_deref(), Some("SELECT_1"));
        assert_eq!(command_name("l6").as_deref(), Some("SELECT_6"));
        assert_eq!(command_name("R1").as_deref(), Some("SELECT_7"));
        assert_eq!(command_name("R6").as_deref(), Some("SELECT_12"));
        assert_eq!(command_name("legs").as_deref(), Some("LEGS"));
        assert_eq!(command_name("K").as_deref(), Some("KBD_K"));
        assert_eq!(command_name("7").as_deref(), Some("KBD_7"));
        assert_eq!(command_name("space").as_deref(), Some("KBD_SPACE"));
        assert_eq!(command_name("L7"), None);
        assert_eq!(command_name("banana"), None);
    }

    #[test]
    fn clicks_become_act_lines() {
        let mut c = Control { name: "X".into(), device: 7, command: 3002, value: -1.0, release: None };
        assert_eq!(act_line(&c), "act 7 3002 -1\n");
        c.release = Some((3002, 0.0));
        assert_eq!(act_line(&c), "act 7 3002 -1 3002 0\n");
    }

    #[test]
    fn typing_text_becomes_key_names() {
        assert_eq!(text_to_keys("ksea 1").unwrap(), ["K", "S", "E", "A", "SPACE", "1"]);
        assert!(text_to_keys("a-b").is_err());
    }

    /// Against the real module: every key we can name must exist in P_CNI and press lines must be well formed.
    #[test]
    fn every_known_key_exists_in_the_real_module() {
        let Ok(map) = ModuleMap::load() else { return };
        let link = CniLink::new(Arc::new(map)).unwrap();
        for k in ["L1", "L6", "R1", "R6", "LEGS", "DIR", "EXEC", "NEXT", "PREV", "CLR", "DEL", "INDEX", "MSN", "A", "Z", "0", "9", "SPACE", "DOT", "SLASH"] {
            let w = link.wire(&[k.to_string()]).unwrap_or_else(|e| panic!("{k}: {e}"));
            assert!(w.starts_with("press 25 30"), "{k}: {w}");
        }
    }

    #[test]
    fn indication_blocks_split() {
        let raw = "-----------------------------------------\nGUID1\nNAV\n-----------------------------------------\nGUID2\n1/3\n";
        assert_eq!(blocks(raw), ["NAV", "1/3"]);
    }
}

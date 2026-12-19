//! "Click ..." commands: operating cockpit switches by name.
//!
//! The list of controls is not hand-written. It is read from the module's own key bindings
//! (`Input/C-130J/keyboard/default.lua`), where each line has a readable name ("Parking Brake On"),
//! the device, the command and the exact value to send. So anything you could bind to a key, the
//! co-pilot can operate, with the same values the module expects.
//!
//! Matching is deliberately strict: a wrong switch is worse than no switch. The words said must be
//! the whole name, or leave out only a left/right, wing/wheel or number that then applies to all of
//! them ("landing light on" does both). Anything else lists the choices and presses nothing.

use crate::module_map::ModuleMap;

/// One bindable action.
#[derive(Debug, Clone, PartialEq)]
pub struct Control {
    pub name: String,
    pub device: u32,
    pub command: u32,
    pub value: f64,
    /// Command and value sent on release, for momentary buttons.
    pub release: Option<(u32, f64)>,
}

/// What [`find`] decided.
#[derive(Debug, PartialEq)]
pub enum Match<'a> {
    Press(Vec<&'a Control>),
    /// Several different things fit; nothing should be pressed.
    Ambiguous(Vec<&'a str>),
    Unknown,
}

/// Comparable words of a name or phrase: lowercase, number words as digits, plurals and filler removed.
fn words(text: &str) -> Vec<String> {
    const NUMS: [&str; 9] = ["one", "two", "three", "four", "five", "six", "seven", "eight", "nine"];
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty() && !matches!(*w, "the" | "a" | "switch" | "please"))
        .map(|w| match NUMS.iter().position(|n| *n == w) {
            Some(i) => (i + 1).to_string(),
            None if w == "lights" => "light".into(),
            None if w == "generators" => "generator".into(),
            None => w.to_string(),
        })
        .collect()
}

/// The text after `key =` up to the next comma or closing brace.
fn field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let mut from = 0;
    while let Some(i) = line[from..].find(key).map(|i| i + from) {
        from = i + key.len();
        // Whole key only: "up" must not match inside another identifier.
        let before_ok = line[..i].chars().next_back().is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
        if let Some(rest) = line[from..].trim_start().strip_prefix('=') {
            if before_ok {
                return Some(rest.split([',', '}']).next().unwrap_or("").trim());
            }
        }
    }
    None
}

/// Reads the bindings. Entries that aren't cockpit clicks (or use something we can't resolve) are skipped.
pub fn parse(text: &str, map: &ModuleMap) -> Vec<Control> {
    let command = |s: &str| s.split_once('.').and_then(|(t, n)| map.command(t, n));
    let mut out: Vec<Control> = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.starts_with("--")) {
        let control = (|| {
            let name = field(line, "name")?.split('\'').nth(1)?.to_string();
            Some(Control {
                device: map.device(field(line, "cockpit_device_id")?.strip_prefix("devices.")?)?,
                command: command(field(line, "down")?)?,
                value: field(line, "value_down")?.parse().ok()?,
                release: field(line, "up").and_then(command).zip(field(line, "value_up").and_then(|v| v.parse().ok())),
                name,
            })
        })();
        if let Some(c) = control {
            if !out.iter().any(|o| o.name == c.name) {
                out.push(c);
            }
        }
    }
    out
}

/// Cockpit controls with no key binding, taken from clickabledata.lua:
/// (name, device, command table, command, value, value sent on release).
/// The emergency depressurize switch is deliberately not here.
const EXTRA: &[(&str, &str, &str, &str, f64, Option<f64>)] = &[
    ("Flight Deck Temperature Up", "PLANE_ATM", "AIRCOND", "flt_temp", 1.0, Some(0.0)),
    ("Flight Deck Temperature Down", "PLANE_ATM", "AIRCOND", "flt_temp", -1.0, Some(0.0)),
    ("Cargo Temperature Up", "PLANE_ATM", "AIRCOND", "cargo_temp", 1.0, Some(0.0)),
    ("Cargo Temperature Down", "PLANE_ATM", "AIRCOND", "cargo_temp", -1.0, Some(0.0)),
    ("Outflow Valve Open", "PLANE_ATM", "AIRCOND", "press_valve_man_open", 1.0, Some(0.0)),
    ("Outflow Valve Close", "PLANE_ATM", "AIRCOND", "press_valve_man_open", -1.0, Some(0.0)),
    ("Landing Altitude Selector Up", "PLANE_ATM", "AIRCOND", "landing_press", 0.1, None),
    ("Landing Altitude Selector Down", "PLANE_ATM", "AIRCOND", "landing_press", -0.1, None),
    ("Pressurization Rate Up", "PLANE_ATM", "AIRCOND", "auto_rate", 0.15, None),
    ("Pressurization Rate Down", "PLANE_ATM", "AIRCOND", "auto_rate", -0.15, None),
];

fn extras(map: &ModuleMap) -> impl Iterator<Item = Control> + '_ {
    EXTRA.iter().filter_map(|&(name, device, table, command, value, up)| {
        let command = map.command(table, command)?;
        Some(Control { name: name.into(), device: map.device(device)?, command, value, release: up.map(|v| (command, v)) })
    })
}

/// Loads the bindings from the installed module.
pub fn load(map: &ModuleMap) -> Vec<Control> {
    let path = ModuleMap::scripts_dir().join(r"..\..\Input\C-130J\keyboard\default.lua");
    let mut out = std::fs::read(path).map(|b| parse(&String::from_utf8_lossy(&b), map)).unwrap_or_default();
    out.extend(extras(map));
    out
}

/// Picks the control(s) a phrase means.
pub fn find<'a>(controls: &'a [Control], phrase: &str) -> Match<'a> {
    let said = words(phrase);
    if said.is_empty() {
        return Match::Unknown;
    }
    // Candidates: names containing every word said, with whatever words were left out.
    let found: Vec<(&Control, Vec<String>)> = controls
        .iter()
        .filter_map(|c| {
            let mut left = words(&c.name);
            for w in &said {
                left.remove(left.iter().position(|x| x == w)?);
            }
            Some((c, left))
        })
        .collect();
    if let Some((c, _)) = found.iter().find(|(_, left)| left.is_empty()) {
        return Match::Press(vec![c]);
    }
    if found.is_empty() {
        return Match::Unknown;
    }
    // The module has its own "Both ..." bindings for some pairs; they are what no side means.
    if let Some((c, _)) = found.iter().find(|(_, left)| left.len() == 1 && left[0] == "both") {
        return Match::Press(vec![c]);
    }
    let group = |w: &String| matches!(w.as_str(), "left" | "right" | "wing" | "wheel" | "1" | "2" | "3" | "4");
    if found.len() <= 4 && found.iter().all(|(_, left)| left.iter().all(group)) {
        return Match::Press(found.iter().map(|(c, _)| *c).collect());
    }
    Match::Ambiguous(found.iter().take(4).map(|(c, _)| c.name.as_str()).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn control(name: &str) -> Control {
        Control { name: name.into(), device: 1, command: 3001, value: 1.0, release: None }
    }

    fn pressed(c: &[Control], phrase: &str) -> Vec<String> {
        match find(c, phrase) {
            Match::Press(v) => v.iter().map(|c| c.name.clone()).collect(),
            _ => Vec::new(),
        }
    }

    #[test]
    fn only_clear_matches_press_anything() {
        let c: Vec<Control> = ["Parking Brake On", "Parking Brake Off", "Left Landing Light - On", "Right Landing Light - On", "Generator 1: Off"]
            .map(control)
            .to_vec();
        assert_eq!(pressed(&c, "parking brake on"), ["Parking Brake On"]);
        assert_eq!(pressed(&c, "the landing lights on"), ["Left Landing Light - On", "Right Landing Light - On"]);
        assert_eq!(pressed(&c, "generator one off"), ["Generator 1: Off"]);
        assert!(matches!(find(&c, "parking brake"), Match::Ambiguous(n) if n.len() == 2));
        assert_eq!(find(&c, "ejection seat"), Match::Unknown);
        assert_eq!(find(&c, ""), Match::Unknown);
    }

    /// Against the real module: the bindings parse, resolve, and common phrases find them.
    #[test]
    fn real_module_bindings_are_found() {
        let Ok(map) = ModuleMap::load() else { return };
        let c = load(&map);
        assert!(c.len() > 200, "only {} controls parsed", c.len());
        for p in ["cargo temperature up", "outflow valve close", "parking brake on", "battery off", "landing lights on", "taxi lights off", "generator 2 on"] {
            assert!(!pressed(&c, p).is_empty(), "{p}: {:?}", find(&c, p));
        }
    }
}

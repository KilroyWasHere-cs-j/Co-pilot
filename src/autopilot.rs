//! Autopilot by voice: engage, disengage and the flight director mode buttons.
//!
//! Each phrase maps to one of the module's own key bindings (by name), so it is sent the same way as
//! a "click" command. Only whole utterances match, so talking *about* the autopilot presses nothing.

/// What an autopilot phrase does.
#[derive(Debug, PartialEq, Clone, Copy)]
pub struct Command {
    /// Binding name in the module's keyboard file.
    pub control: &'static str,
    /// How the co-pilot names it.
    pub label: &'static str,
    /// `Some(true)` engage, `Some(false)` disengage, `None` a button that toggles.
    pub engage: Option<bool>,
}

const ON: Command = Command { control: "AFCS - On Pilot - Hold", label: "autopilot", engage: Some(true) };
const OFF: Command = Command { control: "AFCS - Off Pilot - Hold", label: "autopilot", engage: Some(false) };

const fn mode(control: &'static str, label: &'static str) -> Command {
    Command { control, label, engage: None }
}

/// (phrases, command). Matched against the normalized utterance.
const PHRASES: &[(&[&str], Command)] = &[
    (&["autopilot on", "engage autopilot", "autopilot engage", "turn on autopilot", "turn autopilot on"], ON),
    (&["autopilot off", "disengage autopilot", "disconnect autopilot", "autopilot disconnect", "turn off autopilot", "turn autopilot off"], OFF),
    (&["altitude hold", "hold altitude", "alt hold"], mode("Pilot AP Altitude Hold", "altitude hold")),
    (&["altitude select", "alt select"], mode("Pilot AP Altitude select", "altitude select")),
    (&["heading hold", "heading mode", "heading select"], mode("Pilot AP Heading", "heading")),
    (&["nav mode", "navigation mode", "follow route"], mode("Pilot AP Navigation", "nav")),
    (&["approach mode"], mode("Pilot AP Approach", "approach")),
    (&["vertical speed mode", "vertical speed hold", "hold vertical speed"], mode("Pilot AP Vertical Speed Hold", "vertical speed")),
    (&["speed hold", "airspeed hold", "hold airspeed", "ias mode"], mode("Pilot AP IAS", "airspeed")),
    (&["autothrottle", "auto throttle"], mode("Pilot AP Autothrottle", "autothrottle")),
    (&["autothrottle off", "auto throttle off", "disconnect autothrottle"], mode("Autothrottle Disconnect", "autothrottle disconnect")),
];

/// The command a whole utterance means, allowing "co pilot ... please" around it and "the".
pub fn parse(words: &[String]) -> Option<Command> {
    // Speech recognition writes "auto pilot" as often as "autopilot"; join it before dropping "pilot".
    let joined = words.join(" ").replace("auto pilot", "autopilot");
    let said: Vec<&str> = joined
        .split(' ')
        .filter(|w| !matches!(*w, "the" | "please" | "copilot" | "pilot" | "co"))
        .collect();
    let said = said.join(" ");
    PHRASES.iter().find(|(p, _)| p.contains(&said.as_str())).map(|(_, c)| *c)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controls::{self, Match};

    fn said(s: &str) -> Option<Command> {
        parse(&s.split(' ').map(String::from).collect::<Vec<_>>())
    }

    #[test]
    fn only_whole_commands_match() {
        assert_eq!(said("turn on the auto pilot please"), Some(ON));
        assert_eq!(said("autopilot off"), Some(OFF));
        assert_eq!(said("altitude hold").map(|c| c.label), Some("altitude hold"));
        for s in ["how do i engage the autopilot", "what is altitude hold", "autopilot"] {
            assert_eq!(said(s), None, "{s}");
        }
    }

    /// Against the real module: every command names a binding that exists.
    #[test]
    fn every_command_exists_in_the_real_module() {
        let Ok(map) = crate::module_map::ModuleMap::load() else { return };
        let all = controls::load(&map);
        for (_, cmd) in PHRASES {
            match controls::find(&all, cmd.control) {
                Match::Press(v) => assert_eq!(v[0].name, cmd.control),
                other => panic!("{}: {other:?}", cmd.control),
            }
        }
    }
}

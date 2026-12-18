//! Reads the C-130J module's own Lua files to learn the numbers we need.
//!
//! DCS identifies things by number: a cockpit *device* (e.g. the pilot's CNI-MU) has an id, each
//! *command* (e.g. "LEGS key") has an id, and each on-screen *indicator* (CNI screen, overhead
//! digital gauges) has an index. The module defines these in its Lua files with a `counter()`
//! helper rather than literal numbers, so they can change between module versions.
//!
//! Instead of hard-coding them (and silently breaking after an update), we re-run the same
//! counting logic over the module's own source files:
//!
//! * `devices.lua`      -> device id = position in the list (1, 2, 3, ...)
//! * `command_defs.lua` -> command id = running counter, restarted at 3000 for each section
//! * `device_init.lua`  -> indicator index = order of the `indicators[#indicators + 1] = ...` entries
//!
//! The parsers are small text scanners, not a Lua interpreter, so they only understand the
//! patterns this module uses. They are tested against the real installed files.

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Context, Result};

/// Everything we extracted, ready to look things up.
#[derive(Debug, Clone, Default)]
pub struct ModuleMap {
    /// device name -> id, e.g. "P_CNI" -> 25.
    pub devices: HashMap<String, u32>,
    /// "TABLE.NAME" -> command id, e.g. "P_CNI.LEGS" -> 3023.
    pub commands: HashMap<String, u32>,
    /// Indicator init-file paths in creation order (index = indicator id), e.g.
    /// `CNI_MU/init_pilot.lua`, `Overhead/init_apu_ng.lua`.
    pub indicators: Vec<String>,
}

impl ModuleMap {
    /// Finds the module's Scripts folder: `COPILOT_DCS_DIR` (the DCS install folder) if set,
    /// else the default Steam-less install location.
    pub fn scripts_dir() -> PathBuf {
        let root = std::env::var("COPILOT_DCS_DIR").unwrap_or_else(|_| r"C:\Program Files\Eagle Dynamics\DCS World".into());
        PathBuf::from(root).join(r"Mods\aircraft\C130J\Cockpit\Scripts")
    }

    pub fn load() -> Result<Self> {
        Self::load_from(&Self::scripts_dir())
    }

    pub fn load_from(dir: &std::path::Path) -> Result<Self> {
        let read = |f: &str| {
            std::fs::read(dir.join(f))
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .with_context(|| format!("reading {} (is DCS installed? set COPILOT_DCS_DIR)", dir.join(f).display()))
        };
        Ok(Self {
            devices: parse_devices(&read("devices.lua")?),
            commands: parse_commands(&read("command_defs.lua")?),
            indicators: parse_indicators(&read("device_init.lua")?),
        })
    }

    pub fn device(&self, name: &str) -> Option<u32> {
        self.devices.get(name).copied()
    }

    pub fn command(&self, table: &str, name: &str) -> Option<u32> {
        self.commands.get(&format!("{table}.{name}")).copied()
    }

    /// Indicator id of the first indicator whose init file path contains `needle` (used by tests and diagnostics).
    #[allow(dead_code)]
    pub fn indicator_id(&self, needle: &str) -> Option<usize> {
        self.indicators.iter().position(|p| p.contains(needle))
    }
}

/// Strips a trailing `-- comment` and whitespace. (Good enough: this module's files never
/// put `--` inside a string on these lines.)
fn code(line: &str) -> &str {
    line.split("--").next().unwrap_or("").trim()
}

/// `devices["NAME"] = counter()` lines, numbered from 1 in file order.
fn parse_devices(text: &str) -> HashMap<String, u32> {
    let mut out = HashMap::new();
    let mut n = 0;
    for line in text.lines() {
        let l = code(line);
        if let Some(rest) = l.strip_prefix("devices[\"") {
            if let Some((name, tail)) = rest.split_once('"') {
                if tail.contains("counter()") {
                    n += 1;
                    out.insert(name.to_string(), n);
                }
            }
        }
    }
    out
}

/// Simulates command_defs.lua's counter. Its rules, which we mirror:
///   * `Offset` starts at 0; `counter()` increments then returns it
///   * `reset_to_init()`     -> Offset = 3000
///   * `increment_section()` -> Offset = (previous base) + 1000
///   * `set_section(n)`      -> Offset = 3000 + n*1000
///   * inside `TABLE = { ... }`, each `name = counter();` records TABLE.name
fn parse_commands(text: &str) -> HashMap<String, u32> {
    let (origin, mut base, mut offset) = (3000u32, 3000u32, 0u32);
    let mut table: Option<String> = None;
    let mut out = HashMap::new();

    for line in text.lines() {
        let l = code(line);
        if l == "reset_to_init()" {
            base = origin;
            offset = base;
        } else if l == "increment_section()" {
            base += 1000;
            offset = base;
        } else if let Some(arg) = l.strip_prefix("set_section(").and_then(|r| r.strip_suffix(')')) {
            if let Ok(v) = arg.trim().parse::<u32>() {
                base = origin + v * 1000;
                offset = base;
            }
        } else if let Some(name) = l.strip_suffix('{').map(str::trim_end).unwrap_or(l).strip_suffix('=').map(str::trim) {
            // "NAME =" or "NAME = {" starts a table; the module writes both.
            if !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_') {
                table = Some(name.to_string());
            }
        } else if l.starts_with('}') {
            table = None;
        } else if l.contains("counter()") && table.is_some() {
            offset += 1;
            if let Some((name, _)) = l.split_once('=') {
                out.insert(format!("{}.{}", table.as_ref().unwrap(), name.trim()), offset);
            }
        }
    }
    out
}

/// Init-file path of each `indicators[#indicators + 1] = {...}` entry, in order.
/// The path is the first `script_path .. "..."` string after the opening of the entry.
fn parse_indicators(text: &str) -> Vec<String> {
    // Drop `--` comment lines first: the module keeps a commented-out entry in the middle of the
    // list, and counting it shifts every later id by one (seen live: total fuel read as DC volts).
    let code: Vec<&str> = text.lines().filter(|l| !l.trim_start().starts_with("--")).collect();
    code.join("\n")
        .split("indicators[#indicators + 1]")
        .skip(1)
        // An entry without a script path still occupies an id, so it becomes "" rather than vanishing.
        .map(|chunk| chunk.find("script_path ..").and_then(|i| chunk[i..].split('"').nth(1)).unwrap_or("").to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commented_and_pathless_entries_keep_ids_aligned() {
        let text = "indicators[#indicators + 1] = {\"a\", script_path .. \"one.lua\"}\n\
                    -- indicators[#indicators + 1] = {\"b\",\n--   script_path .. \"dead.lua\"}\n\
                    indicators[#indicators + 1] = {\"c\"}\n\
                    indicators[#indicators + 1] = {\"d\", script_path .. \"two.lua\"}";
        assert_eq!(parse_indicators(text), vec!["one.lua", "", "two.lua"]);
    }

    #[test]
    fn counts_devices_commands_and_indicators_in_synthetic_text() {
        let d = parse_devices("devices = {}\ndevices[\"A\"] = counter()\n-- devices[\"X\"] = counter()\ndevices[\"B\"]\t= counter()\n");
        assert_eq!((d["A"], d["B"]), (1, 2));
        assert!(!d.contains_key("X"));

        let c = parse_commands("reset_to_init()\nT1 =\n{\n  A = counter();\n  B = counter();\n}\nincrement_section()\nT2 =\n{\n  C = counter();\n}\n");
        assert_eq!((c["T1.A"], c["T1.B"], c["T2.C"]), (3001, 3002, 4001));

        let i = parse_indicators("indicators[#indicators + 1] = {\"x::Y\",\n LockOn_Options.script_path .. \"HDD/init_1.lua\", 1}\nindicators[#indicators + 1] = {\"a\", LockOn_Options.script_path .. \"CNI_MU/init_pilot.lua\"}");
        assert_eq!(i, vec!["HDD/init_1.lua", "CNI_MU/init_pilot.lua"]);
    }

    /// Against the real installed module. Skipped (passes) where DCS isn't installed.
    #[test]
    fn real_module_files_resolve_the_cni_ids() {
        let Ok(m) = ModuleMap::load() else { return };
        // The pilot CNI-MU is the 25th device (verified by counting devices.lua by hand).
        assert_eq!(m.device("P_CNI"), Some(25));
        // First pilot CNI line-select key: base 3000 + 1.
        assert_eq!(m.command("P_CNI", "SELECT_1"), Some(3001));
        assert!(m.command("P_CNI", "LEGS").is_some() && m.command("P_CNI", "KBD_Z").is_some());
        // Keys are consecutive in the table, so DIR..LEGS ordering must be increasing.
        assert!(m.command("P_CNI", "KBD_1").unwrap() == m.command("P_CNI", "KBD_0").unwrap() + 1);
        assert!(m.indicator_id("CNI_MU/init_pilot.lua").is_some());
        assert!(m.indicator_id("Overhead/init_apu_ng.lua").is_some());
    }
}

/// Syntax check of the DCS-side Lua. There's no Lua interpreter here and the exporter can't be run
/// without the sim, so at least make sure it parses (a typo would otherwise silently disable
/// ALL telemetry, because DCS just logs the error and skips the file).
#[cfg(test)]
mod lua_syntax {
    /// Guard against a vacuous test: the parser must actually reject broken Lua.
    #[test]
    fn parser_rejects_broken_lua() {
        assert!(full_moon::parse("local = = 1 end end").is_err());
    }

    #[test]
    fn exporter_is_valid_lua() {
        let src = std::fs::read_to_string("lua/copilot_export.lua").unwrap();
        if let Err(e) = full_moon::parse(&src) {
            panic!("lua/copilot_export.lua does not parse: {e:?}");
        }
    }
}

/// Invariant: the indicator list must have exactly one entry per `indicators[#indicators + 1] = ...`
/// in the module file. If the parser skipped or merged an entry, every later id would be off by
/// one and we'd read (or print) the wrong screen, so check the count against the file itself.
#[cfg(test)]
mod indicator_alignment {
    use super::*;

    #[test]
    fn parsed_indicator_count_matches_the_file() {
        let Ok(m) = ModuleMap::load() else { return };
        let text = String::from_utf8_lossy(&std::fs::read(ModuleMap::scripts_dir().join("device_init.lua")).unwrap()).into_owned();
        let entries = text.lines().filter(|l| !l.trim_start().starts_with("--") && l.contains("indicators[#indicators + 1]")).count();
        assert_eq!(m.indicators.len(), entries, "parser and file disagree; ids would be misaligned: {:?}", m.indicators);
    }
}

//! Asks Neovim for its resolved highlight groups and turns them into Helterm
//! colors (`[colors] use_editor_theme` with Neovim as the editor). Parsing a
//! colorscheme file can't work: the colors are usually Lua code loaded from a
//! plugin, so Neovim itself is the only reliable source.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;

use crate::editor_theme::{Color, Theme};

/// Groups to ask for. Enough to fill every Helix-style slot, with fallbacks.
const GROUPS: &[&str] = &[
    "Normal", "Comment", "Cursor", "Visual", "CursorLine", "StatusLine", "Pmenu", "NormalFloat",
    "WinSeparator", "FloatBorder", "LineNr", "Function", "Identifier", "Error", "DiagnosticError",
    "DiagnosticWarn", "WarningMsg", "DiagnosticOk", "String", "Keyword", "Type", "Constant",
];

/// `$XDG_CONFIG_HOME/nvim`, else `~/.config/nvim`, like Neovim itself.
fn config_dir() -> Option<PathBuf> {
    crate::config::xdg_base(std::env::var_os("XDG_CONFIG_HOME"), std::env::home_dir(), ".config")
        .map(|base| base.join("nvim"))
}

/// Lua that prints `HL|group|fg|bg` per group. `nvim_get_hl` follows links to
/// the final attributes, so what prints is what the editor actually shows.
/// One line: Neovim runs a multi-line `-c` argument as separate Ex commands.
fn dump_lua() -> String {
    format!(
        "lua local gs={{{}}};for _,g in ipairs(gs) do \
           local h=vim.api.nvim_get_hl(0,{{name=g}}); \
           local x=function(v) return type(v)==\"number\" and string.format(\"%06x\",v) or \"\" end; \
           print(\"HL|\"..g..\"|\"..x(h.fg)..\"|\"..x(h.bg)) end",
        GROUPS.iter().map(|g| format!("\"{g}\"")).collect::<Vec<_>>().join(",")
    )
}

/// Load Neovim's theme in `dark` (or light) mode. No init file means no colors:
/// Helterm keeps its own.
pub fn load(dark: bool) -> Theme {
    let Some(dir) = config_dir() else {
        return Theme::default();
    };
    let Some(init) = ["init.lua", "init.vim"].iter().map(|f| dir.join(f)).find(|p| p.is_file()) else {
        return Theme::default();
    };
    let mut theme = Theme { files: vec![init], ..Default::default() };

    // shortcut: no timeout on the editor, so a hanging init.lua leaves a thread
    // blocked; add a kill-after if that ever bites.
    let mut command = Command::new("nvim");
    command
        .args(["--headless", "--cmd"])
        .arg(format!("set background={}", if dark { "dark" } else { "light" }))
        .args(["-c", &dump_lua(), "-c", "qa!"]);
    // Run from home so a project's own .nvim.lua can't change the theme.
    if let Some(home) = std::env::home_dir() {
        command.current_dir(home);
    }
    let output = match command.output() {
        Ok(output) => output,
        Err(err) => {
            theme.warnings.push(format!("nvim theme: could not run nvim: {err}"));
            return theme;
        }
    };

    let groups = parse(&String::from_utf8_lossy(&output.stdout));
    if groups.is_empty() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.lines().next().unwrap_or("").trim();
        theme.warnings.push(if stderr.is_empty() {
            "nvim returned no colors; set [colors] by hand".into()
        } else {
            format!("nvim returned no colors ({stderr}); set [colors] by hand")
        });
        return theme;
    }
    theme.colors = colors(&groups);
    theme
}

type Attrs = (Option<u32>, Option<u32>);

fn parse(stdout: &str) -> HashMap<String, Attrs> {
    stdout
        .lines()
        .filter_map(|line| {
            let mut parts = line.strip_prefix("HL|")?.split('|');
            let group = parts.next()?.to_owned();
            let hex = |value: &str| (value.len() == 6).then(|| u32::from_str_radix(value, 16).ok()).flatten();
            // Both fields must be present; a truncated line is not ours.
            let fg = hex(parts.next()?);
            let bg = hex(parts.next()?);
            Some((group, (fg, bg)))
        })
        .collect()
}

struct Lookup<'a>(&'a HashMap<String, Attrs>);

impl Lookup<'_> {
    fn fg(&self, names: &[&str]) -> Option<u32> {
        names.iter().find_map(|name| self.0.get(*name).and_then(|attrs| attrs.0))
    }
    fn bg(&self, names: &[&str]) -> Option<u32> {
        names.iter().find_map(|name| self.0.get(*name).and_then(|attrs| attrs.1))
    }
}

/// Neovim highlight groups -> Helterm slots, borrowing syntax colors of the
/// same hue for the 16 terminal colors (Neovim has no terminal palette either).
fn colors(groups: &HashMap<String, Attrs>) -> Vec<Color> {
    let t = Lookup(groups);
    let text = t.fg(&["Normal"]);
    let background = t.bg(&["Normal"]);
    let red = t.fg(&["Error", "DiagnosticError"]);
    let green = t.fg(&["DiagnosticOk", "String"]);
    let yellow = t.fg(&["DiagnosticWarn", "WarningMsg"]);
    let blue = t.fg(&["Function", "Identifier"]);
    let magenta = t.fg(&["Keyword"]);
    let cyan = t.fg(&["Type", "Constant"]);
    let black = t.bg(&["StatusLine", "Pmenu", "CursorLine"]);
    let comment = t.fg(&["Comment", "LineNr"]);
    let slots: [(&'static str, &'static str, Option<u32>); 31] = [
        ("ui", "background", background),
        ("ui", "panel", t.bg(&["StatusLine", "Pmenu"])),
        ("ui", "sidebar", t.bg(&["Pmenu", "NormalFloat"])),
        ("ui", "element", t.bg(&["Visual", "CursorLine"])),
        ("ui", "border", t.fg(&["FloatBorder", "WinSeparator"])),
        ("ui", "text", text),
        ("ui", "muted", comment),
        ("ui", "accent", blue),
        ("ui", "error", red),
        ("ui", "warning", yellow),
        ("ui", "success", green),
        ("terminal", "foreground", text),
        ("terminal", "background", background),
        ("terminal", "cursor", t.bg(&["Cursor"])),
        ("terminal", "selection", t.bg(&["Visual"])),
        ("terminal", "black", black),
        ("terminal", "red", red),
        ("terminal", "green", green),
        ("terminal", "yellow", yellow),
        ("terminal", "blue", blue),
        ("terminal", "magenta", magenta),
        ("terminal", "cyan", cyan),
        ("terminal", "white", text),
        ("terminal", "bright_black", comment),
        ("terminal", "bright_red", red),
        ("terminal", "bright_green", green),
        ("terminal", "bright_yellow", yellow),
        ("terminal", "bright_blue", blue),
        ("terminal", "bright_magenta", magenta),
        ("terminal", "bright_cyan", cyan),
        ("terminal", "bright_white", text),
    ];
    slots.into_iter().filter_map(|(section, slot, color)| Some((section, slot, color?))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DUMP: &str = "\
HL|Normal|c0caf5|1a1b26
HL|Comment|565f89|
HL|Cursor|1a1b26|c0caf5
HL|Visual||283457
HL|StatusLine|a9b1d6|16161e
HL|Pmenu|c0caf5|16161e
HL|FloatBorder|27a1b9|
HL|Function|7aa2f7|
HL|Error|db4b4b|
HL|DiagnosticWarn|e0af68|
HL|DiagnosticOk|b3f6c0|
HL|Keyword|7dcfff|
HL|Type|2ac3de|
not a color line
";

    #[test]
    fn highlight_dump_maps_onto_helterm_slots() {
        let colors = colors(&parse(DUMP));
        let get = |section, slot| colors.iter().find(|c| c.0 == section && c.1 == slot).map(|c| c.2);
        assert_eq!(get("ui", "background"), Some(0x1a1b26));
        assert_eq!(get("ui", "text"), Some(0xc0caf5));
        assert_eq!(get("ui", "muted"), Some(0x565f89));
        assert_eq!(get("ui", "accent"), Some(0x7aa2f7)); // Function
        assert_eq!(get("ui", "error"), Some(0xdb4b4b)); // Error
        assert_eq!(get("ui", "warning"), Some(0xe0af68)); // DiagnosticWarn
        assert_eq!(get("ui", "success"), Some(0xb3f6c0)); // DiagnosticOk
        assert_eq!(get("ui", "element"), Some(0x283457)); // Visual bg
        assert_eq!(get("ui", "panel"), Some(0x16161e)); // StatusLine bg
        assert_eq!(get("ui", "border"), Some(0x27a1b9)); // FloatBorder fg
        assert_eq!(get("terminal", "cursor"), Some(0xc0caf5)); // Cursor bg
        assert_eq!(get("terminal", "selection"), Some(0x283457));
        assert_eq!(get("terminal", "cyan"), Some(0x2ac3de)); // Type
        assert_eq!(get("terminal", "bright_black"), Some(0x565f89));
        // Slots the theme doesn't fill keep Helterm's defaults.
        assert_eq!(get("ui", "sidebar"), Some(0x16161e)); // Pmenu bg
        assert_eq!(get("terminal", "white"), Some(0xc0caf5));
    }

    #[test]
    fn missing_groups_and_garbage_lines_are_skipped() {
        let groups = parse("HL|Normal|||\nHL|Error|zzzzzz|\nHL|String|9ece6a\n");
        assert_eq!(groups.get("Normal").copied(), Some((None, None)));
        assert_eq!(groups.get("Error").copied(), Some((None, None)));
        assert_eq!(groups.get("String"), None); // no bg field: not a full line
        assert!(colors(&groups).is_empty());
    }

    #[test]
    fn lua_lists_every_group_it_maps() {
        let lua = dump_lua();
        for group in GROUPS {
            assert!(lua.contains(&format!("\"{group}\"")), "{group}");
        }
        assert!(lua.contains("nvim_get_hl"));
    }
}

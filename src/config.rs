//! User configuration: `~/.config/helterm/config.toml` (or `$XDG_CONFIG_HOME`).
//! Every setting is optional; bad entries are skipped with a warning instead of
//! failing the whole file.

use std::collections::HashMap;
use std::path::PathBuf;

use gpui::{Action, App, DummyKeyboardMapper, Global, KeyBinding, Keystroke, SharedString};
use serde::Deserialize;

use crate::workspace::*;

/// Colors of the app chrome (sidebar, tabs, explorer, dialogs).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UiColors {
    pub background: u32,
    pub panel: u32,
    pub sidebar: u32,
    pub element: u32,
    pub border: u32,
    pub text: u32,
    pub muted: u32,
    pub accent: u32,
    pub error: u32,
    pub warning: u32,
    pub success: u32,
}

impl Default for UiColors {
    fn default() -> Self {
        Self {
            background: 0x1e1e2e,
            panel: 0x181825,
            sidebar: 0x11111b,
            element: 0x313244,
            border: 0x45475a,
            text: 0xcdd6f4,
            muted: 0x7f849c,
            accent: 0x89b4fa,
            error: 0xf38ba8,
            warning: 0xf9e2af,
            success: 0xa6e3a1,
        }
    }
}

impl UiColors {
    fn slot(&mut self, name: &str) -> Option<&mut u32> {
        Some(match name {
            "background" => &mut self.background,
            "panel" => &mut self.panel,
            "sidebar" => &mut self.sidebar,
            "element" => &mut self.element,
            "border" => &mut self.border,
            "text" => &mut self.text,
            "muted" => &mut self.muted,
            "accent" => &mut self.accent,
            "error" => &mut self.error,
            "warning" => &mut self.warning,
            "success" => &mut self.success,
            _ => return None,
        })
    }
}

/// Colors programs in the terminal see. Helix uses its own theme (truecolor).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TermColors {
    pub foreground: u32,
    pub background: u32,
    pub cursor: u32,
    /// Background of selected text.
    pub selection: u32,
    /// black, red, green, yellow, blue, magenta, cyan, white, then the bright ones.
    pub ansi: [u32; 16],
}

const ANSI_NAMES: [&str; 16] = [
    "black", "red", "green", "yellow", "blue", "magenta", "cyan", "white",
    "bright_black", "bright_red", "bright_green", "bright_yellow", "bright_blue",
    "bright_magenta", "bright_cyan", "bright_white",
];

impl Default for TermColors {
    fn default() -> Self {
        Self {
            foreground: 0xcdd6f4,
            background: 0x1e1e2e,
            cursor: 0x89b4fa,
            selection: 0x45475a,
            ansi: [
                0x45475a, 0xf38ba8, 0xa6e3a1, 0xf9e2af, 0x89b4fa, 0xf5c2e7, 0x94e2d5, 0xbac2de,
                0x585b70, 0xf38ba8, 0xa6e3a1, 0xf9e2af, 0x89b4fa, 0xf5c2e7, 0x94e2d5, 0xa6adc8,
            ],
        }
    }
}

impl TermColors {
    fn slot(&mut self, name: &str) -> Option<&mut u32> {
        match name {
            "foreground" => Some(&mut self.foreground),
            "background" => Some(&mut self.background),
            "cursor" => Some(&mut self.cursor),
            "selection" => Some(&mut self.selection),
            _ => {
                let ix = ANSI_NAMES.iter().position(|n| *n == name)?;
                Some(&mut self.ansi[ix])
            }
        }
    }
}

/// Every rebindable action: config name, default key, constructor.
const ACTIONS: &[(&str, &str, fn() -> Box<dyn Action>)] = &[
    ("new_terminal", "alt-enter", || Box::new(NewTerminal)),
    ("split_side", "alt-shift-enter", || Box::new(SplitSide)),
    ("new_editor", "alt-o", || Box::new(NewEditor)),
    ("new_agent", "alt-a", || Box::new(NewAgent)),
    ("close_container", "alt-q", || Box::new(CloseContainer)),
    ("close_workspace", "alt-shift-q", || Box::new(CloseWorkspace)),
    ("new_workspace", "alt-shift-n", || Box::new(NewWorkspace)),
    ("temp_workspace", "alt-shift-t", || Box::new(TempWorkspace)),
    ("next_workspace", "alt-tab", || Box::new(NextWorkspace)),
    ("prev_workspace", "alt-shift-tab", || Box::new(PrevWorkspace)),
    ("toggle_workspaces", "alt-w", || Box::new(ToggleWorkspaces)),
    ("focus_left", "alt-h", || Box::new(FocusLeft)),
    ("focus_down", "alt-j", || Box::new(FocusDown)),
    ("focus_up", "alt-k", || Box::new(FocusUp)),
    ("focus_right", "alt-l", || Box::new(FocusRight)),
    ("toggle_explorer", "alt-e", || Box::new(ToggleExplorer)),
    ("new_tab", "alt-t", || Box::new(NewTab)),
    ("next_tab", "alt-]", || Box::new(NextTab)),
    ("prev_tab", "alt-[", || Box::new(PrevTab)),
    ("toggle_maximize", "alt-z", || Box::new(ToggleMaximize)),
    ("manage_mode", "alt-m", || Box::new(ToggleManage)),
    ("toggle_floating", "alt-f", || Box::new(ToggleFloating)),
    ("float_focused", "alt-shift-f", || Box::new(FloatFocused)),
    ("copy", "ctrl-shift-c", || Box::new(crate::terminal::Copy)),
    ("paste", "ctrl-shift-v", || Box::new(crate::terminal::Paste)),
    ("copy_mode", "alt-v", || Box::new(crate::terminal::CopyMode)),
    ("zoom_in", "alt-+", || Box::new(crate::terminal::ZoomIn)),
    ("zoom_out", "alt--", || Box::new(crate::terminal::ZoomOut)),
    ("zoom_reset", "alt-0", || Box::new(crate::terminal::ZoomReset)),
];

pub struct Config {
    pub ui: UiColors,
    pub terminal: TermColors,
    pub font_family: SharedString,
    pub font_size: f32,
    /// Space inside each container, between its border and its contents.
    pub padding: f32,
    /// File explorer on the left of its editor instead of the right.
    pub explorer_left: bool,
    /// Action name -> key strings (validated). Empty means unbound.
    keys: HashMap<&'static str, Vec<String>>,
    /// Floating terminals that run a command, each on its own key.
    pub floating_commands: Vec<FloatingCommand>,
    /// What agent containers run (`[agent] command`).
    pub agent_command: Option<String>,
    /// What editor containers run (`[editor] command`), default "hx".
    pub editor_command: String,
    /// Problems found while loading, shown to the user.
    pub warnings: Vec<String>,
    /// Take colors from the configured editor's theme (`[colors] use_editor_theme`).
    pub use_editor_theme: bool,
    /// The desktop is in dark mode: picks the editor's dark or light theme, and
    /// is what Helterm tells programs asking (mode 2031).
    pub dark: bool,
    /// Your `[colors]` entries, applied over the editor theme.
    user_colors: Vec<(&'static str, String, u32)>,
    /// Problems loading the editor theme; replaced on every reload.
    pub theme_warnings: Vec<String>,
    /// Files the editor theme came from, watched for edits.
    pub theme_files: Vec<PathBuf>,
}

impl Global for Config {}

impl Default for Config {
    fn default() -> Self {
        Self {
            ui: UiColors::default(),
            terminal: TermColors::default(),
            font_family: "JetBrainsMono Nerd Font".into(),
            font_size: 15.,
            padding: 6.,
            explorer_left: false,
            keys: ACTIONS
                .iter()
                .map(|(name, key, _)| (*name, vec![key.to_string()]))
                .collect(),
            floating_commands: vec![],
            agent_command: None,
            editor_command: "hx".into(),
            warnings: vec![],
            use_editor_theme: false,
            dark: true,
            user_colors: vec![],
            theme_warnings: vec![],
            theme_files: vec![],
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct FloatingCommand {
    pub command: String,
    /// Validated keys; empty if they all clashed with other bindings.
    keys: Vec<String>,
}

// The file format. Everything optional.
#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct File {
    font: FontFile,
    container: ContainerFile,
    explorer: ExplorerFile,
    colors: ColorsFile,
    keybindings: HashMap<String, Keys>,
    floating_commands: Vec<FloatingCommandFile>,
    agent: AgentFile,
    editor: EditorFile,
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct AgentFile {
    command: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct EditorFile {
    command: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FloatingCommandFile {
    key: Option<Keys>,
    command: Option<String>,
}

/// Validate a key / list of keys; bad ones become warnings. "" unbinds.
fn checked_keys(keys: Keys, what: &str, warnings: &mut Vec<String>) -> Vec<String> {
    let keys = match keys {
        Keys::One(key) => vec![key],
        Keys::Many(keys) => keys,
    };
    keys.into_iter()
        .filter(|key| !key.trim().is_empty())
        .filter(|key| {
            let ok = valid_key(key);
            if !ok {
                warnings.push(format!("{what}: invalid key \"{key}\""));
            }
            ok
        })
        .collect()
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct FontFile {
    family: Option<String>,
    size: Option<f32>,
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct ContainerFile {
    padding: Option<f32>,
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct ExplorerFile {
    side: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct ColorsFile {
    use_editor_theme: bool,
    /// Old name for `use_editor_theme`, still accepted.
    use_helix_theme: bool,
    ui: HashMap<String, String>,
    terminal: HashMap<String, String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Keys {
    One(String),
    Many(Vec<String>),
}

fn parse_hex(value: &str) -> Option<u32> {
    let hex = value.trim().trim_start_matches('#');
    (hex.len() == 6).then(|| u32::from_str_radix(hex, 16).ok()).flatten()
}

const NAMED_KEYS: &[&str] = &[
    "enter", "tab", "space", "escape", "backspace", "delete", "insert", "up", "down", "left",
    "right", "home", "end", "pageup", "pagedown",
];

/// A key string like "alt-shift-f" or a chord like "ctrl-k ctrl-t".
/// gpui accepts any word as a key name, so typos like "alt-entr" are caught here.
fn valid_key(key: &str) -> bool {
    let known = |name: &str| {
        name.chars().count() == 1
            || NAMED_KEYS.contains(&name)
            || name.strip_prefix('f').and_then(|n| n.parse::<u8>().ok()).is_some_and(|n| (1..=24).contains(&n))
    };
    !key.trim().is_empty()
        && key
            .split_whitespace()
            .all(|part| Keystroke::parse(part).is_ok_and(|ks| known(&ks.key)))
}

/// Canonical spelling, so "shift-alt-f" and "alt-shift-f" compare equal.
fn normalize(key: &str) -> String {
    key.split_whitespace()
        .map(|part| Keystroke::parse(part).map_or(part.to_owned(), |ks| ks.unparse()))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Written on first start: every setting with its default value.
const DEFAULT_CONFIG: &str = include_str!("../config.example.toml");

/// The config file: `$XDG_CONFIG_HOME/helterm/config.toml`, else `~/.config/...`.
pub fn path() -> Option<PathBuf> {
    xdg_file(std::env::var_os("XDG_CONFIG_HOME"), std::env::home_dir(), ".config", "config.toml")
}

/// Saved workspaces: `$XDG_STATE_HOME/helterm/workspaces.toml`, else `~/.local/state/...`.
pub fn state_path() -> Option<PathBuf> {
    xdg_file(std::env::var_os("XDG_STATE_HOME"), std::env::home_dir(), ".local/state", "workspaces.toml")
}

/// `$XDG_*/helterm/<file>`, else `~/<fallback>/helterm/<file>`. Per the XDG
/// spec an empty or relative variable is ignored, so files never land relative
/// to wherever the app was launched from.
fn xdg_file(xdg: Option<std::ffi::OsString>, home: Option<PathBuf>, fallback: &str, file: &str) -> Option<PathBuf> {
    Some(xdg_base(xdg, home, fallback)?.join("helterm").join(file))
}

/// `$XDG_*`, else `~/<fallback>`.
pub fn xdg_base(xdg: Option<std::ffi::OsString>, home: Option<PathBuf>, fallback: &str) -> Option<PathBuf> {
    xdg.map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| home.map(|home| home.join(fallback)))
}

/// Create the config file with defaults; never overwrites an existing one.
fn write_default(path: &std::path::Path) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::File::create_new(path)?.write_all(DEFAULT_CONFIG.as_bytes())
}

impl Config {
    /// Load the user's config; a missing file just means defaults.
    pub fn load() -> Self {
        let Some(path) = path() else {
            return Self::default();
        };
        match std::fs::read_to_string(&path) {
            Ok(text) => Self::parse(&text),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                // First start: leave a config with every default to edit.
                let mut config = Self::default();
                if let Err(err) = write_default(&path) {
                    config.warnings.push(format!("could not create {}: {err}", path.display()));
                }
                config
            }
            Err(err) => Self {
                warnings: vec![format!("{}: {err}", path.display())],
                ..Self::default()
            },
        }
    }

    pub fn parse(text: &str) -> Self {
        let mut config = Self::default();
        let file: File = match toml::from_str(text) {
            Ok(file) => file,
            Err(err) => {
                let line = err.span().map(|span| format!("line {}: ", text[..span.start].matches('\n').count() + 1));
                config.warnings.push(format!(
                    "config not loaded, using defaults: {}{}",
                    line.unwrap_or_default(),
                    err.message()
                ));
                return config;
            }
        };

        if let Some(family) = file.font.family.filter(|f| !f.trim().is_empty()) {
            config.font_family = family.into();
        }
        match file.font.size {
            Some(size) if (6.0..=72.0).contains(&size) => config.font_size = size,
            Some(size) => config.warnings.push(format!("font.size {size} ignored (allowed: 6 to 72)")),
            None => {}
        }
        match file.container.padding {
            Some(padding) if (0.0..=64.0).contains(&padding) => config.padding = padding,
            Some(padding) => config.warnings.push(format!("container.padding {padding} ignored (allowed: 0 to 64)")),
            None => {}
        }

        match file.explorer.side.as_deref() {
            Some("left") => config.explorer_left = true,
            Some("right") | None => {}
            Some(side) => config.warnings.push(format!("explorer.side \"{side}\" ignored (allowed: left, right)")),
        }

        config.agent_command = file.agent.command.filter(|c| !c.trim().is_empty());
        config.editor_command = file
            .editor
            .command
            .filter(|c| !c.trim().is_empty())
            .unwrap_or_else(|| "hx".to_string());

        config.use_editor_theme = file.colors.use_editor_theme || file.colors.use_helix_theme;
        for (section, colors) in [("ui", &file.colors.ui), ("terminal", &file.colors.terminal)] {
            for (name, value) in colors {
                let slot = match section {
                    "ui" => config.ui.slot(name),
                    _ => config.terminal.slot(name),
                };
                match (slot, parse_hex(value)) {
                    (None, _) => config.warnings.push(format!("unknown color colors.{section}.{name}")),
                    (Some(_), None) => config
                        .warnings
                        .push(format!("colors.{section}.{name} = \"{value}\" is not a #rrggbb color")),
                    (Some(slot), Some(color)) => {
                        *slot = color;
                        config.user_colors.push((section, name.clone(), color));
                    }
                }
            }
        }

        let mut explicit = std::collections::HashSet::new();
        for (name, keys) in file.keybindings {
            // Names from before the main-stack layout, still in generated configs.
            let name = match name.as_str() {
                "split_right" => "new_terminal".to_owned(),
                "split_down" => "split_side".to_owned(),
                _ => name,
            };
            let Some((action, _, _)) = ACTIONS.iter().find(|(n, _, _)| *n == name) else {
                config.warnings.push(format!("unknown action keybindings.{name}"));
                continue;
            };
            let valid = checked_keys(keys, &format!("keybindings.{name}"), &mut config.warnings);
            config.keys.insert(action, valid);
            explicit.insert(*action);
        }
        for (ix, float) in file.floating_commands.into_iter().enumerate() {
            let what = format!("floating_commands[{}]", ix + 1);
            let Some(command) = float.command.filter(|c| !c.trim().is_empty()) else {
                config.warnings.push(format!("{what}: needs a command, e.g. command = \"lazygit\""));
                continue;
            };
            let keys = match float.key {
                Some(keys) => checked_keys(keys, &what, &mut config.warnings),
                None => {
                    config.warnings.push(format!("{what} (\"{command}\"): needs a key, e.g. key = \"alt-g\""));
                    continue;
                }
            };
            config.floating_commands.push(FloatingCommand { command, keys });
        }
        config.drop_duplicate_keys(&explicit);
        config
    }

    /// One key, one action. Keys you set beat defaults; between two of yours,
    /// the action listed first (see config.example.toml) keeps the key.
    /// One key, one action. Keys you set beat defaults; between two of yours,
    /// the one listed first wins: [keybindings] (in the order of
    /// config.example.toml), then [[floating_commands]] (in file order).
    fn drop_duplicate_keys(&mut self, explicit: &std::collections::HashSet<&'static str>) {
        let mut owner: HashMap<String, String> = HashMap::new();
        let mut claim = |name: String, keys: Vec<String>, warnings: &mut Vec<String>| {
            let mut kept = vec![];
            for key in keys {
                match owner.get(&normalize(&key)) {
                    Some(winner) if *winner == name => {} // listed twice for the same thing
                    Some(winner) => warnings.push(format!(
                        "\"{key}\" is bound to both {winner} and {name}; {winner} keeps it"
                    )),
                    None => {
                        owner.insert(normalize(&key), name.clone());
                        kept.push(key);
                    }
                }
            }
            kept
        };
        let names = ACTIONS.iter().map(|(name, _, _)| *name);
        for name in names.clone().filter(|n| explicit.contains(n)) {
            let keys = std::mem::take(self.keys.get_mut(name).unwrap());
            let kept = claim(name.to_owned(), keys, &mut self.warnings);
            self.keys.insert(name, kept);
        }
        for float in &mut self.floating_commands {
            let name = format!("floating command \"{}\"", float.command);
            float.keys = claim(name, std::mem::take(&mut float.keys), &mut self.warnings);
        }
        for name in names.filter(|n| !explicit.contains(n)) {
            let keys = std::mem::take(self.keys.get_mut(name).unwrap());
            let kept = claim(name.to_owned(), keys, &mut self.warnings);
            self.keys.insert(name, kept);
        }
    }

    /// Colors from scratch: defaults, then the editor theme, then your `[colors]`.
    pub fn themed(&self, theme: &crate::editor_theme::Theme) -> (UiColors, TermColors) {
        let (mut ui, mut terminal) = (UiColors::default(), TermColors::default());
        let user = self.user_colors.iter().map(|(section, name, color)| (*section, name.as_str(), *color));
        for (section, name, color) in theme.colors.iter().copied().chain(user) {
            let slot = match section {
                "ui" => ui.slot(name),
                _ => terminal.slot(name),
            };
            if let Some(slot) = slot {
                *slot = color;
            }
        }
        (ui, terminal)
    }

    pub fn apply_editor_theme(&mut self, theme: crate::editor_theme::Theme) {
        (self.ui, self.terminal) = self.themed(&theme);
        self.theme_warnings = theme.warnings;
        self.theme_files = theme.files;
    }

    /// Ex command that opens a file in the configured editor: Helix takes
    /// `:open`, vim-family (`vim`/`vi`/`nvim`/`neovim`) takes `:edit`.
    pub fn editor_open_command(&self) -> &'static str {
        let program = self.editor_command.split_whitespace().next().unwrap_or("");
        let name = std::path::Path::new(program)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(program);
        if matches!(name, "vim" | "vi" | "nvim" | "neovim" | "gvim") {
            ":edit"
        } else {
            ":open"
        }
    }

    pub fn bindings(&self) -> Vec<KeyBinding> {
        // Keys were validated while parsing, so `ok()` only skips the impossible.
        let bind = |key: &str, action: Box<dyn Action>| {
            KeyBinding::load(key, action, None, false, None, &DummyKeyboardMapper).ok()
        };
        let actions = ACTIONS
            .iter()
            .flat_map(|(name, _, action)| self.keys[name].iter().filter_map(move |key| bind(key, action())));
        let floats = self.floating_commands.iter().enumerate().flat_map(|(index, float)| {
            float
                .keys
                .iter()
                .filter_map(move |key| bind(key, Box::new(RunFloatingCommand { index })))
        });
        actions.chain(floats).collect()
    }

    /// Human-readable first key for an action, e.g. "Alt+Shift+F".
    pub fn key_label(&self, action: &str) -> Option<String> {
        let key = self.keys.get(action)?.first()?;
        let label = key
            .split_whitespace()
            .map(|chord| {
                chord
                    .split('-')
                    .map(|part| {
                        let mut chars = part.chars();
                        chars.next().map_or(String::new(), |c| c.to_uppercase().chain(chars).collect())
                    })
                    .collect::<Vec<_>>()
                    .join("+")
            })
            .collect::<Vec<_>>()
            .join(" ");
        Some(label)
    }
}

/// App chrome colors, for render code.
pub fn ui(cx: &App) -> UiColors {
    cx.global::<Config>().ui
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_file_is_all_defaults() {
        let config = Config::parse("");
        assert!(config.warnings.is_empty());
        assert_eq!(config.ui, UiColors::default());
        assert_eq!(config.keys["new_tab"], vec!["alt-t"]);
    }

    #[test]
    fn overrides_merge_with_defaults() {
        let config = Config::parse(
            r##"
            [font]
            size = 17

            [container]
            padding = 10

            [explorer]
            side = "left"

            [agent]
            command = "opencode --continue"

            [editor]
            command = "nvim"

            [colors.ui]
            accent = "#7aa2f7"

            [colors.terminal]
            bright_red = "ff0000"

            [keybindings]
            new_tab = ["alt-t", "ctrl-shift-t"]
            toggle_floating = ""
            new_terminal = "ctrl-k ctrl-l"
            "##,
        );
        assert!(config.warnings.is_empty(), "{:?}", config.warnings);
        assert_eq!(config.font_size, 17.);
        assert_eq!(config.padding, 10.);
        assert!(config.explorer_left);
        assert_eq!(config.agent_command.as_deref(), Some("opencode --continue"));
        assert_eq!(config.editor_command, "nvim");
        assert_eq!(Config::parse("[agent]\ncommand = \" \"").agent_command, None);
        assert_eq!(Config::parse("[editor]\ncommand = \" \"").editor_command, "hx");
        assert_eq!(Config::default().editor_command, "hx");
        assert_eq!(config.ui.accent, 0x7aa2f7);
        assert_eq!(config.ui.text, UiColors::default().text);
        assert_eq!(config.terminal.ansi[9], 0xff0000);
        assert_eq!(config.keys["new_tab"], vec!["alt-t", "ctrl-shift-t"]);
        assert!(config.keys["toggle_floating"].is_empty());
        assert_eq!(config.keys["close_container"], vec!["alt-q"]);
        assert_eq!(config.key_label("new_terminal").as_deref(), Some("Ctrl+K Ctrl+L"));
        assert_eq!(config.key_label("toggle_floating"), None);
    }

    #[test]
    fn editor_open_command_matches_editor() {
        let open = |command: &str| Config::parse(&format!("[editor]\ncommand = \"{command}\"")).editor_open_command();
        assert_eq!(open("hx"), ":open");
        assert_eq!(open("helix"), ":open");
        assert_eq!(open("nvim"), ":edit");
        assert_eq!(open("neovim"), ":edit");
        assert_eq!(open("vim"), ":edit");
        assert_eq!(open("/usr/bin/nvim --clean"), ":edit");
    }

    #[test]
    fn bad_entries_warn_and_keep_defaults() {
        let config = Config::parse(
            r##"
            [font]
            size = 500

            [container]
            padding = -5

            [explorer]
            side = "top"

            [colors.ui]
            accent = "blue"
            sparkle = "#ffffff"

            [keybindings]
            teleport = "alt-x"
            new_tab = ["alt-t", "alt-notakey"]
            "##,
        );
        assert_eq!(config.warnings.len(), 7, "{:?}", config.warnings);
        assert_eq!(config.font_size, 15.);
        assert_eq!(config.padding, 6.);
        assert_eq!(config.ui.accent, UiColors::default().accent);
        assert_eq!(config.keys["new_tab"], vec!["alt-t"]);
    }

    #[test]
    fn broken_toml_falls_back_to_defaults() {
        let config = Config::parse("[colors.ui\naccent = ");
        assert_eq!(config.warnings.len(), 1);
        assert_eq!(config.ui, UiColors::default());
    }

    #[test]
    fn misspelled_names_fall_back_to_defaults_and_point_at_the_line() {
        for text in ["[font]\nsize = 17\n\n[explorr]\nside = \"left\"", "[font]\nsize = 17\nfamly = \"x\""] {
            let config = Config::parse(text);
            assert_eq!(config.font_size, 15., "{text}");
            assert_eq!(config.warnings.len(), 1, "{text}");
            assert!(config.warnings[0].contains("line "), "{:?}", config.warnings);
        }
    }

    #[test]
    fn config_path_follows_xdg_and_ignores_bad_values() {
        let home = Some(PathBuf::from("/home/u"));
        let at = |xdg: Option<&str>| xdg_file(xdg.map(Into::into), home.clone(), ".config", "config.toml").unwrap();
        assert_eq!(at(None), PathBuf::from("/home/u/.config/helterm/config.toml"));
        assert_eq!(at(Some("/xdg")), PathBuf::from("/xdg/helterm/config.toml"));
        assert_eq!(at(Some("")), PathBuf::from("/home/u/.config/helterm/config.toml"));
        assert_eq!(at(Some("rel/dir")), PathBuf::from("/home/u/.config/helterm/config.toml"));
        assert_eq!(xdg_file(None, None, ".config", "config.toml"), None);
        assert_eq!(
            xdg_file(None, home.clone(), ".local/state", "workspaces.toml").unwrap(),
            PathBuf::from("/home/u/.local/state/helterm/workspaces.toml")
        );
    }

    #[test]
    fn first_start_writes_defaults_but_never_overwrites() {
        let dir = std::env::temp_dir().join(format!("helterm_cfg_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("helterm").join("config.toml");

        write_default(&path).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert_eq!(written, DEFAULT_CONFIG);
        assert!(Config::parse(&written).warnings.is_empty());

        std::fs::write(&path, "# mine").unwrap();
        assert!(write_default(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "# mine");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn example_config_matches_defaults() {
        // Keeps config.example.toml honest: every name valid, every value the default.
        let example = Config::parse(include_str!("../config.example.toml"));
        let defaults = Config::default();
        assert!(example.warnings.is_empty(), "{:?}", example.warnings);
        assert_eq!(example.ui, defaults.ui);
        assert_eq!(example.terminal, defaults.terminal);
        assert_eq!(example.font_family, defaults.font_family);
        assert_eq!(example.font_size, defaults.font_size);
        assert_eq!(example.padding, defaults.padding);
        assert_eq!(example.explorer_left, defaults.explorer_left);
        assert_eq!(example.keys, defaults.keys);
        assert_eq!(example.floating_commands, defaults.floating_commands);
    }

    #[test]
    fn duplicate_keys_are_flagged() {
        // Yours beats a default: new_tab loses its default alt-t.
        let config = Config::parse("[keybindings]\nnew_terminal = \"alt-t\"");
        assert_eq!(config.warnings.len(), 1, "{:?}", config.warnings);
        assert!(config.warnings[0].contains("new_terminal keeps it"));
        assert_eq!(config.keys["new_terminal"], vec!["alt-t"]);
        assert!(config.keys["new_tab"].is_empty());

        // Two of yours: the earlier action in the list wins, whatever the file order.
        // Different spellings of the same key still count as duplicates.
        let config = Config::parse(
            "[keybindings]\nnew_tab = \"shift-alt-x\"\nsplit_side = \"alt-shift-x\"",
        );
        assert_eq!(config.warnings.len(), 1, "{:?}", config.warnings);
        assert_eq!(config.keys["split_side"], vec!["alt-shift-x"]);
        assert!(config.keys["new_tab"].is_empty());

        // Repeating a key for the same action is harmless, not a conflict.
        let config = Config::parse("[keybindings]\nnew_tab = [\"alt-t\", \"alt-t\"]");
        assert!(config.warnings.is_empty(), "{:?}", config.warnings);
        assert_eq!(config.keys["new_tab"], vec!["alt-t"]);
        assert_eq!(config.bindings().len(), ACTIONS.len());
    }

    #[test]
    fn old_split_key_names_still_work() {
        let config = Config::parse("[keybindings]\nsplit_right = \"alt-enter\"\nsplit_down = \"alt-x\"");
        assert!(config.warnings.is_empty(), "{:?}", config.warnings);
        assert_eq!(config.keys["new_terminal"], vec!["alt-enter"]);
        assert_eq!(config.keys["split_side"], vec!["alt-x"]);
    }

    #[test]
    fn floating_commands_parse_validate_and_take_keys() {
        let config = Config::parse(
            r##"
            [keybindings]
            new_terminal = "alt-s"

            [[floating_commands]]
            key = "alt-g"
            command = "lazygit"

            [[floating_commands]]
            key = ["alt-y", "alt-s"] # alt-s is already new_terminal's
            command = "htop -d 10"

            [[floating_commands]]
            key = "alt-entr"
            command = "btop"

            [[floating_commands]]
            key = "alt-z"

            [[floating_commands]]
            command = "nokey"
            "##,
        );
        // alt-s clash, bad key name, missing command, missing key.
        assert_eq!(config.warnings.len(), 4, "{:?}", config.warnings);
        assert!(config.warnings.iter().any(|w| w.contains("new_terminal keeps it")));
        let commands: Vec<_> = config.floating_commands.iter().map(|f| (f.command.as_str(), f.keys.clone())).collect();
        assert_eq!(
            commands,
            vec![
                ("lazygit", vec!["alt-g".to_owned()]),
                ("htop -d 10", vec!["alt-y".to_owned()]),
                ("btop", vec![]),
            ]
        );
        // A floating command (yours) beats a default binding on the same key.
        let config = Config::parse("[[floating_commands]]\nkey = \"alt-t\"\ncommand = \"lazygit\"");
        assert_eq!(config.floating_commands[0].keys, vec!["alt-t"]);
        assert!(config.keys["new_tab"].is_empty());
        assert_eq!(config.bindings().len(), ACTIONS.len()); // new_tab's lost, lazygit's added
    }

    #[test]
    fn your_colors_beat_the_editor_theme() {
        let mut config = Config::parse("[colors]\nuse_editor_theme = true\n[colors.ui]\naccent = \"#000001\"");
        assert!(config.warnings.is_empty(), "{:?}", config.warnings);
        assert!(config.use_editor_theme);
        config.apply_editor_theme(crate::editor_theme::Theme {
            colors: vec![("ui", "accent", 0x000002), ("ui", "text", 0x000003), ("terminal", "red", 0x000004)],
            ..Default::default()
        });
        assert_eq!(config.ui.accent, 0x000001);
        assert_eq!(config.ui.text, 0x000003);
        assert_eq!(config.terminal.ansi[1], 0x000004);
        // Switching to a theme without those colors goes back to the defaults.
        config.apply_editor_theme(Default::default());
        assert_eq!(config.ui.text, UiColors::default().text);
        assert_eq!(config.ui.accent, 0x000001);
    }

    #[test]
    fn old_use_helix_theme_name_still_works() {
        assert!(Config::parse("[colors]\nuse_helix_theme = true").use_editor_theme);
        assert!(!Config::parse("").use_editor_theme);
    }

    #[test]
    fn key_names_are_checked() {
        for good in ["alt-enter", "ctrl-shift-t", "super-1", "alt-[", "f5", "ctrl-k ctrl-t"] {
            assert!(valid_key(good), "{good}");
        }
        for bad in ["", "alt-entr", "ctrl-", "alt-f99", "ctrl-k ctrl-nope"] {
            assert!(!valid_key(bad), "{bad}");
        }
    }

    #[test]
    fn every_default_key_is_valid() {
        let config = Config::default();
        for (name, key, _) in ACTIONS {
            assert!(valid_key(key), "{name}: {key}");
        }
        assert_eq!(config.bindings().len(), ACTIONS.len());
    }
}

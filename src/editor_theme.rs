//! Turns the theme of the configured editor into Helterm colors
//! (`[colors] use_editor_theme`). Helix and Neovim are understood; any other
//! editor keeps Helterm's own colors.

use std::path::PathBuf;

/// A color for a Helterm slot: ("ui" | "terminal", slot name, 0xrrggbb).
pub type Color = (&'static str, &'static str, u32);

/// The colors of an editor theme, plus what was read to notice edits.
#[derive(Default)]
pub struct Theme {
    pub colors: Vec<Color>,
    /// The editor's config plus every theme file read, to notice edits.
    pub files: Vec<PathBuf>,
    pub warnings: Vec<String>,
}

/// Load the theme of the editor `[editor] command` runs. The program name
/// picks the reader: Helix's theme files, or Neovim asked headlessly.
pub fn load(dark: bool, editor_command: &str) -> Theme {
    let program = editor_command.split_whitespace().next().unwrap_or("");
    let name = std::path::Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(program);
    match name {
        "hx" | "helix" => crate::helix_theme::load(dark),
        "nvim" | "neovim" => crate::nvim_theme::load(dark),
        other => Theme {
            warnings: vec![format!(
                "no theme reader for editor \"{other}\"; use_editor_theme knows Helix and Neovim, set [colors] by hand"
            )],
            ..Default::default()
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_editors_warn_instead_of_guessing() {
        let theme = load(true, "code");
        assert!(theme.colors.is_empty());
        assert!(theme.warnings[0].contains("code"));
    }

    #[test]
    fn program_is_matched_by_file_name() {
        // A path and arguments don't change which reader is picked.
        let theme = load(true, "/usr/bin/nonexistent-editor --flag");
        assert!(theme.warnings[0].contains("nonexistent-editor"));
    }
}

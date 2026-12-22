use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use gpui::{
    AnyElement, AnyView, App, Context, Decorations, Div, Entity, EntityId, FocusHandle, Hsla, Focusable, KeyDownEvent, ModifiersChangedEvent,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PathPromptOptions, Render, SharedString, Stateful, StyleRefinement, WeakEntity, Window, actions, div, hsla,
    WindowAppearance, prelude::*, px, relative, rgb,
};

use crate::config::{Config, UiColors, ui};
use crate::container::{FocusDir, Layout, Placement};
use crate::explorer::FileExplorer;
use crate::terminal::{Attention, AttentionChanged, Exited, TerminalKind, TerminalView};

actions!(
    workspace,
    [
        NewTerminal,
        SplitSide,
        NewEditor,
        NewAgent,
        CloseContainer,
        FocusLeft,
        FocusRight,
        FocusUp,
        FocusDown,
        ToggleExplorer,
        NewTab,
        NextTab,
        PrevTab,
        ToggleWorkspaces,
        ToggleMaximize,
        ToggleManage,
        ToggleFloating,
        FloatFocused,
        CloseWorkspace,
        NewWorkspace,
        TempWorkspace,
        NextWorkspace,
        PrevWorkspace,
    ]
);

/// Open, show or hide the floating terminal of `[[floating_commands]]` entry `index`.
#[derive(Clone, Debug, PartialEq, gpui::Action)]
#[action(namespace = workspace, no_json)]
pub struct RunFloatingCommand {
    pub index: usize,
}

struct Tab {
    /// Stable label; positions change when tabs are moved.
    number: usize,
    /// Main-stack layout of containers; `None` for an empty tab waiting for the
    /// user to pick a terminal or an editor.
    root: Option<Layout<Entity<TerminalView>>>,
    /// File explorers are attached to editor containers only.
    explorers: HashMap<EntityId, Entity<FileExplorer>>,
    /// Container to refocus when this tab becomes active again.
    last_focus: Option<EntityId>,
    /// Container filling the whole tab; the layout underneath is untouched,
    /// so un-maximizing restores the original layout.
    maximized: Option<EntityId>,
    /// Terminals floating over the tab, outside the layout: at most one per
    /// slot, and at most one visible.
    floats: Vec<Floating>,
}

impl Tab {
    fn visible_float(&self) -> Option<&Floating> {
        self.floats.iter().find(|f| f.visible)
    }

    fn float_index(&self, id: EntityId) -> Option<usize> {
        self.floats.iter().position(|f| f.terminal.entity_id() == id)
    }

    /// Show the float at `ix` (hiding the others), or hide all with `None`.
    fn show_only(&mut self, ix: Option<usize>) {
        for (i, float) in self.floats.iter_mut().enumerate() {
            float.visible = Some(i) == ix;
        }
    }
}

/// Every container of a tab, tiled and floating.
fn tab_terminals(tab: &Tab) -> impl Iterator<Item = &Entity<TerminalView>> {
    tab.root.iter().flat_map(|root| root.leaves()).chain(tab.floats.iter().map(|f| &f.terminal))
}

/// What the tabs' containers want, needing input first: the dot's color.
fn tabs_attention<'a>(tabs: impl IntoIterator<Item = &'a Tab>, cx: &App) -> Option<Attention> {
    let all = tabs.into_iter().flat_map(tab_terminals).filter_map(|t| t.read(cx).attention);
    all.reduce(|a, b| if b == Attention::Input { b } else { a })
}

/// What a floating terminal belongs to, i.e. which key toggles it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FloatSlot {
    /// Alt+F's shell (and containers floated with Alt+Shift+F).
    Shell,
    /// Entry of `[[floating_commands]]` in the config.
    Command(usize),
}

struct Floating {
    terminal: Entity<TerminalView>,
    slot: FloatSlot,
    visible: bool,
    /// Its spot in the layout, if it was floated out of it.
    home: Option<Placement>,
}

/// One entry in the workspace list: a folder with its own tabs.
struct Project {
    /// Folder name.
    base: String,
    /// Tells apart workspaces with the same folder name: "home", "home 2", ...
    dup: usize,
    root: PathBuf,
    tabs: Vec<Tab>,
    active: usize,
    next_tab_number: usize,
    /// Saved layout not started yet: panes only spawn once the workspace is
    /// first opened. Until then `tabs` is empty.
    pending: Option<SavedWorkspace>,
    /// The temporary workspace (Alt+Shift+T): killed on the next switch to
    /// another workspace, never saved, and always the last in the list.
    temporary: bool,
    /// Group in the switcher; `None` lists it with the uncategorized ones.
    category: Option<String>,
    /// Holds several projects in subfolders: terminals, editors and agents ask which one to start in.
    monorepo: bool,
}

impl Project {
    fn name(&self) -> String {
        let mut name = if self.dup > 1 {
            format!("{} {}", self.base, self.dup)
        } else {
            self.base.clone()
        };
        if self.temporary {
            name.push_str(" (temporary)");
        }
        name
    }
}

/// Management mode (Alt+M): pick a container, then resize or move it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ManageMode {
    Select,
    Resize,
    Move,
}

struct Manage {
    mode: ManageMode,
    /// The container being managed; h/j/k/l moves this in Select mode.
    selected: EntityId,
    /// Holds keyboard focus so keys drive the mode instead of the terminals.
    focus_handle: FocusHandle,
}

/// State of the "Close workspace?" confirmation.
struct ConfirmClose {
    project: usize,
    /// Asked from the Alt+W switcher, which comes back once answered.
    from_switcher: bool,
    focus_handle: FocusHandle,
}

/// The workspace switcher: opened with Alt+W, or shown while holding the
/// next/prev workspace key.
struct Switcher {
    selected: usize,
    /// Shown by next/prev workspace: nothing loads while it's open; the
    /// selected workspace activates once the held modifiers are released.
    /// Keeps focus on the terminal.
    peek: bool,
    /// Choosing a category for the selected workspace (`c`).
    edit: Option<CategoryEdit>,
    focus_handle: FocusHandle,
}

enum CategoryEdit {
    /// Row of the picker: the existing categories, then "New category…", then "None".
    Pick(usize),
    /// Typing the name of a new category.
    Type(String),
}

/// State of the "New workspace" modal.
struct NewWorkspaceModal {
    folder: Option<PathBuf>,
    monorepo: bool,
    error: Option<String>,
    focus_handle: FocusHandle,
}

/// Which project of a monorepo workspace a terminal, editor or agent starts in.
struct ProjectPicker {
    kind: TerminalKind,
    /// The projects found in subfolders, then the monorepo's own folder.
    folders: Vec<PathBuf>,
    selected: usize,
    focus_handle: FocusHandle,
}

/// A subfolder holding one of these is a project of a monorepo.
const PROJECT_MARKERS: &[&str] = &[
    ".git", "package.json", "Cargo.toml", "go.mod", "gleam.toml", "pyproject.toml", "mix.exs",
    "composer.json", "deno.json", "Gemfile", "pom.xml", "build.gradle", "CMakeLists.txt",
];

/// The projects directly inside `root` (one level deep only), sorted by path.
fn sub_projects(root: &std::path::Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return vec![];
    };
    let mut found: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir() && PROJECT_MARKERS.iter().any(|m| p.join(m).exists()))
        .collect();
    found.sort();
    found
}

pub struct Workspace {
    projects: Vec<Project>,
    active: usize,
    /// The workspace the temporary one returns to: whatever was open when it
    /// was spawned. `None` while no temporary workspace exists.
    temp_return: Option<usize>,
    switcher: Option<Switcher>,
    new_workspace: Option<NewWorkspaceModal>,
    confirm_close: Option<ConfirmClose>,
    project_picker: Option<ProjectPicker>,
    manage: Option<Manage>,
    /// The user closed the problems banner.
    config_warnings_dismissed: bool,
    /// Problems loading/saving the workspace list, shown in the same banner.
    state_warnings: Vec<String>,
    /// Title last sent to the window manager, to only send changes.
    window_title: String,
    /// A press on the title bar is waiting for movement to move the window.
    titlebar_drag: bool,
    /// Focus target of the empty-tab screen, so keybindings work with no containers.
    empty_focus: FocusHandle,
    /// Last state handed to the writer, so it's only written when it changed.
    last_saved: Option<Saved>,
    /// Hands states to the background writer; `None` without a state path.
    save_tx: Option<async_channel::Sender<Saved>>,
}

/// How much one resize key press moves an edge (share of the width / height).
const RESIZE_STEP: f32 = 0.05;

/// Space around and between panes (outer padding).
const PANE_GAP: f32 = 6.;

/// Index of the active item once item `closed` is removed and `len` remain.
/// Closing the active item selects its right neighbour, or the new last item.
fn active_after_close(active: usize, closed: usize, len: usize) -> usize {
    if closed < active {
        active - 1
    } else {
        active.min(len - 1)
    }
}

/// The temporary workspace's return index, kept valid over closing workspace
/// `closed`: shifted like the active index, and `None` once it names the
/// temporary workspace, i.e. no permanent one is left to return to.
/// `projects` is the list without the closed workspace.
fn return_after_close(ret: Option<usize>, closed: usize, projects: &[Project]) -> Option<usize> {
    ret.map(|r| active_after_close(r, closed, projects.len()))
        .filter(|&r| projects.get(r).is_some_and(|p| !p.temporary))
}

/// Smallest duplicate number (1 = no suffix) not used by a same-named workspace.
fn next_dup(taken: &[usize]) -> usize {
    (1..).find(|n| !taken.contains(n)).unwrap()
}

/// Project indices in switcher order: uncategorized first, then each category
/// in order of first appearance; the temporary workspace stays last.
fn display_order(projects: &[Project]) -> Vec<usize> {
    let groups = std::iter::once(None).chain(categories(projects).into_iter().map(Some));
    let mut order: Vec<usize> = groups
        .flat_map(|c| (0..projects.len()).filter(move |&i| !projects[i].temporary && projects[i].category.as_deref() == c))
        .collect();
    order.extend((0..projects.len()).filter(|&i| projects[i].temporary));
    order
}

/// The categories in use, each once, in order of first appearance.
fn categories(projects: &[Project]) -> Vec<&str> {
    let mut found: Vec<&str> = vec![];
    for category in projects.iter().filter_map(|p| p.category.as_deref()) {
        if !found.contains(&category) {
            found.push(category);
        }
    }
    found
}

/// Everything remembered between runs. Older files (only `path`s) still load.
#[derive(serde::Serialize, serde::Deserialize, Default, Clone, Debug, PartialEq)]
struct Saved {
    /// The workspace that was open.
    #[serde(default)]
    active: usize,
    #[serde(default)]
    workspace: Vec<SavedWorkspace>,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
struct SavedWorkspace {
    path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    category: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    monorepo: bool,
    #[serde(default)]
    active_tab: usize,
    #[serde(default)]
    tab: Vec<SavedTab>,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
struct SavedTab {
    /// Position (in `leaves()` order) of the pane that had focus.
    #[serde(default)]
    focus: usize,
    /// `None`: an empty tab.
    layout: Option<Layout<SavedPane>>,
}

/// Only the layout: anything that isn't an editor or an agent comes back as a
/// plain shell.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
struct SavedPane {
    #[serde(default)]
    editor: bool,
    #[serde(default)]
    explorer: bool,
    /// Restarted with the `[agent] command` configured at the time.
    #[serde(default)]
    agent: bool,
    /// Started in a monorepo's project instead of the workspace's folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cwd: Option<PathBuf>,
}

/// The saved state; a missing file means a first start.
fn load_saved(path: &std::path::Path) -> Result<Saved, String> {
    match std::fs::read_to_string(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Saved::default()),
        Err(err) => Err(err.to_string()),
        Ok(text) => toml::from_str::<Saved>(&text).map_err(|err| err.message().to_owned()),
    }
}

/// Write via a temp file + rename so a crash never leaves a half-written list.
fn write_saved(path: &std::path::Path, saved: &Saved) -> std::io::Result<()> {
    let text = toml::to_string(saved).map_err(std::io::Error::other)?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(tmp, path)
}

fn home_dir() -> PathBuf {
    std::env::home_dir().unwrap_or_else(|| PathBuf::from("/"))
}

impl Workspace {
    /// Opens the saved workspaces (each with an empty tab), or none at all.
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            projects: vec![],
            active: 0,
            temp_return: None,
            switcher: None,
            new_workspace: None,
            confirm_close: None,
            project_picker: None,
            manage: None,
            config_warnings_dismissed: false,
            state_warnings: vec![],
            window_title: String::new(),
            titlebar_drag: false,
            empty_focus: cx.focus_handle(),
            last_saved: None,
            save_tx: None,
        };
        if let Some(path) = crate::config::state_path() {
            this.save_tx = Some(Self::spawn_writer(path.clone(), cx));
            match load_saved(&path) {
                Ok(saved) => {
                    for workspace in &saved.workspace {
                        this.push_project(workspace.path.clone(), Some(workspace.clone()), false);
                    }
                    this.active = saved.active.min(this.projects.len().saturating_sub(1));
                    this.load_active(window, cx);
                    this.last_saved = Some(saved);
                }
                Err(err) => {
                    // Keep the unreadable file instead of overwriting it on the next save.
                    let backup = path.with_extension("toml.broken");
                    let moved = std::fs::rename(&path, &backup).is_ok();
                    this.state_warnings.push(match moved {
                        true => format!("{}: {err} (moved to {})", path.display(), backup.display()),
                        false => format!("{}: {err}", path.display()),
                    });
                }
            }
        }
        this.focus_active_tab(window, cx);
        // Leaving the window while holding the switch key: the release never arrives.
        cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() && this.switcher.as_ref().is_some_and(|s| s.peek) {
                this.switcher = None;
                cx.notify();
            }
        })
        .detach();
        cx.observe_window_appearance(window, |this, window, cx| {
            let dark = matches!(window.appearance(), WindowAppearance::Dark | WindowAppearance::VibrantDark);
            if dark != cx.global::<Config>().dark {
                cx.update_global::<Config, _>(|config, _| config.dark = dark);
                this.reload_theme(cx);
            }
        })
        .detach();
        if cx.global::<Config>().use_editor_theme {
            Self::watch_theme_files(cx);
        }
        this
    }

    /// Reload the Helix theme when Helix's config or a theme file is saved.
    /// shortcut: polls mtimes every 2s (a few stat calls, off the UI thread),
    /// switch to inotify (the notify crate) if instant updates matter.
    fn watch_theme_files(cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let mut last: Option<(Vec<PathBuf>, Vec<Option<std::time::SystemTime>>)> = None;
            loop {
                let Ok(files) = cx.read_global(|config: &Config, _| config.theme_files.clone()) else {
                    return;
                };
                let stamps = cx
                    .background_executor()
                    .spawn({
                        let files = files.clone();
                        async move {
                            files.iter().map(|f| std::fs::metadata(f).and_then(|m| m.modified()).ok()).collect::<Vec<_>>()
                        }
                    })
                    .await;
                // A different file list means a reload just happened: new baseline.
                let edited = last.as_ref().is_some_and(|(f, s)| *f == files && *s != stamps);
                if edited && this.update(cx, |this, cx| this.reload_theme(cx)).is_err() {
                    return;
                }
                last = Some((files, stamps));
                cx.background_executor().timer(std::time::Duration::from_secs(2)).await;
            }
        })
        .detach();
    }

    /// Read the configured editor's theme off the UI thread, then apply it if
    /// anything changed.
    fn reload_theme(&mut self, cx: &mut Context<Self>) {
        let config = cx.global::<Config>();
        if !config.use_editor_theme {
            return;
        }
        let dark = config.dark;
        let editor = config.editor_command.clone();
        let load = cx.background_executor().spawn(async move { crate::editor_theme::load(dark, &editor) });
        cx.spawn(async move |this, cx| {
            let theme = load.await;
            this.update(cx, |this, cx| {
                let config = cx.global::<Config>();
                let new_warnings = theme.warnings != config.theme_warnings;
                let unchanged = !new_warnings
                    && theme.files == config.theme_files
                    && config.themed(&theme) == (config.ui, config.terminal);
                if unchanged {
                    return;
                }
                if new_warnings && !theme.warnings.is_empty() {
                    this.config_warnings_dismissed = false;
                }
                cx.update_global::<Config, _>(|config, _| config.apply_editor_theme(theme));
                cx.refresh_windows();
            })
            .ok();
        })
        .detach();
    }

    /// Workspaces, tabs and layouts as they are now. Workspaces not opened yet
    /// keep their saved layout untouched.
    fn snapshot(&self, cx: &App) -> Saved {
        // The temporary workspace is never saved, so the state reads as it did
        // before it was spawned: the next start opens where it was left.
        let workspace = self.projects.iter().filter(|project| !project.temporary).map(|project| {
            if let Some(pending) = &project.pending {
                return pending.clone();
            }
            let tab = project.tabs.iter().map(|tab| {
                let layout = tab.root.as_ref().map(|root| {
                    root.map(&mut |pane| SavedPane {
                        editor: pane.read(cx).kind == TerminalKind::Editor,
                        explorer: tab.explorers.contains_key(&pane.entity_id()),
                        agent: matches!(pane.read(cx).kind, TerminalKind::Agent(_)),
                        cwd: Some(pane.read(cx).cwd.clone()).filter(|cwd| *cwd != project.root),
                    })
                });
                let focus = tab.root.as_ref().and_then(|root| {
                    root.leaves().iter().position(|pane| Some(pane.entity_id()) == tab.last_focus)
                });
                SavedTab { focus: focus.unwrap_or(0), layout }
            });
            SavedWorkspace {
                path: project.root.clone(),
                category: project.category.clone(),
                monorepo: project.monorepo,
                active_tab: project.active,
                tab: tab.collect(),
            }
        });
        let active = match self.projects.get(self.active) {
            Some(project) if project.temporary => self.temp_return.unwrap_or(0),
            _ => self.active,
        };
        Saved { active, workspace: workspace.collect() }
    }

    /// Remember everything for the next start, if anything changed since last time.
    fn save(&mut self, window: &Window, cx: &App) {
        // The focused pane is otherwise only recorded when leaving its tab.
        self.remember_focus(window, cx);
        let saved = self.snapshot(cx);
        if self.last_saved.as_ref() == Some(&saved) {
            return;
        }
        if let Some(tx) = &self.save_tx {
            let _ = tx.try_send(saved.clone());
        }
        self.last_saved = Some(saved);
    }

    /// Writes states off the UI thread, one at a time and in order, so an older
    /// state never lands after a newer one. States queued meanwhile are skipped
    /// for the newest.
    fn spawn_writer(path: PathBuf, cx: &mut Context<Self>) -> async_channel::Sender<Saved> {
        let (tx, rx) = async_channel::unbounded::<Saved>();
        cx.spawn(async move |this, cx| {
            while let Ok(mut saved) = rx.recv().await {
                while let Ok(newer) = rx.try_recv() {
                    saved = newer;
                }
                let path = path.clone();
                let write = cx.background_executor().spawn(async move { write_saved(&path, &saved).map_err(|e| (path, e)) });
                if let Err((path, err)) = write.await {
                    let shown = this.update(cx, |this, cx| {
                        let warning = format!("could not save workspaces to {}: {err}", path.display());
                        if !this.state_warnings.contains(&warning) {
                            this.state_warnings.push(warning);
                            this.config_warnings_dismissed = false;
                            cx.notify();
                        }
                    });
                    if shown.is_err() {
                        return;
                    }
                }
            }
        })
        .detach();
        tx
    }

    /// Start the saved panes of the active workspace, the first time it's opened.
    fn load_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(saved) = self.projects.get_mut(self.active).and_then(|p| p.pending.take()) else {
            return;
        };
        // A shell can't start in a missing folder.
        if !saved.path.is_dir() {
            self.state_warnings.push(format!("{}: folder not found, its layout was not restored", saved.path.display()));
            self.config_warnings_dismissed = false;
            self.open_tab(window, cx);
            return;
        }
        // The active tab's panes start first.
        let mut to_start = vec![];
        for (ix, saved_tab) in saved.tab.iter().enumerate() {
            let mut with_explorer = vec![];
            let root = saved_tab.layout.as_ref().map(|layout| {
                layout.map(&mut |pane| {
                    let agent = cx.global::<Config>().agent_command.clone().filter(|_| pane.agent);
                    let kind = match agent {
                        _ if pane.editor => TerminalKind::Editor,
                        Some(command) => TerminalKind::Agent(command),
                        None => TerminalKind::Terminal,
                    };
                    let cwd = pane.cwd.clone().unwrap_or_else(|| saved.path.clone());
                    let terminal = self.new_terminal(kind, cwd, false, window, cx);
                    if pane.editor && pane.explorer {
                        with_explorer.push(terminal.clone());
                    }
                    to_start.push((ix != saved.active_tab, terminal.downgrade()));
                    terminal
                })
            });
            let mut explorers = HashMap::new();
            for editor in with_explorer {
                editor.update(cx, |editor, cx| {
                    editor.explorer_open = true;
                    cx.notify();
                });
                explorers.insert(editor.entity_id(), self.new_explorer(editor, cx));
            }
            let last_focus = root.as_ref().and_then(|root| root.leaves().get(saved_tab.focus).map(|t| t.entity_id()));
            let project = self.project_mut();
            project.tabs.push(Tab {
                number: project.next_tab_number,
                root,
                explorers,
                last_focus,
                maximized: None,
                floats: vec![],
            });
            project.next_tab_number += 1;
        }
        to_start.sort_by_key(|(later, _)| *later);
        Self::start_one_by_one(to_start.into_iter().map(|(_, pane)| pane).collect(), cx);
        let project = self.project_mut();
        if project.tabs.is_empty() {
            self.open_tab(window, cx);
        } else {
            project.active = saved.active_tab.min(project.tabs.len() - 1);
        }
    }

    /// Start restored panes slightly apart: the next once the previous has
    /// printed something or after WAIT. Started together, shells race over
    /// locks in their startup scripts (Oh My Bash's update check prints "Failed
    /// to get a lock"); those locks are held for milliseconds, so a small offset
    /// is enough. Panes closed meanwhile are skipped.
    /// shortcut: a fixed offset, not a guarantee; raise WAIT if the error returns.
    fn start_one_by_one(panes: Vec<WeakEntity<TerminalView>>, cx: &mut Context<Self>) {
        const WAIT: std::time::Duration = std::time::Duration::from_millis(150);
        cx.spawn(async move |_, cx| {
            for pane in panes {
                let Ok(first_output) = pane.update(cx, |pane, cx| pane.start(cx)) else {
                    continue;
                };
                let started = std::time::Instant::now();
                while !first_output.is_closed() && started.elapsed() < WAIT {
                    cx.background_executor().timer(std::time::Duration::from_millis(20)).await;
                }
            }
        })
        .detach();
    }

    fn project(&self) -> &Project {
        &self.projects[self.active]
    }

    /// A dialog holds focus: other dialogs and the switcher stay closed.
    fn modal_open(&self) -> bool {
        self.new_workspace.is_some() || self.confirm_close.is_some() || self.project_picker.is_some()
    }

    /// "{workspace} - Helterm", or "Helterm" with no workspace open.
    fn title_text(&self) -> String {
        match self.projects.get(self.active) {
            Some(project) => format!("{} - Helterm", project.name()),
            None => "Helterm".to_owned(),
        }
    }

    fn project_mut(&mut self) -> &mut Project {
        &mut self.projects[self.active]
    }

    fn tab(&self) -> &Tab {
        let project = self.project();
        &project.tabs[project.active]
    }

    fn tab_mut(&mut self) -> &mut Tab {
        let project = self.project_mut();
        &mut project.tabs[project.active]
    }

    /// The container owning keyboard focus in the active tab. A focused explorer
    /// counts as its editor.
    fn focused_id(&self, window: &Window, cx: &App) -> Option<EntityId> {
        let focused = window.focused(cx)?;
        let project = self.projects.get(self.active)?;
        let tab = project.tabs.get(project.active)?;
        if let Some((id, _)) = tab
            .explorers
            .iter()
            .find(|(_, explorer)| explorer.read(cx).focus_handle(cx) == focused)
        {
            return Some(*id);
        }
        tab.root
            .iter()
            .flat_map(|root| root.leaves())
            .chain(tab.floats.iter().map(|f| &f.terminal))
            .find(|leaf| leaf.read(cx).focus_handle(cx) == focused)
            .map(|leaf| leaf.entity_id())
    }

    /// A container of the active tab, tiled or floating.
    fn find_container(&self, id: EntityId) -> Option<Entity<TerminalView>> {
        let tab = self.tab();
        let tiled = tab.root.as_ref().and_then(|root| root.find_leaf(id.as_u64()));
        tiled
            .or_else(|| tab.floats.iter().map(|f| &f.terminal).find(|t| t.entity_id() == id))
            .cloned()
    }

    /// Whether `id` is tiled in the active tab (splitting/maximizing only apply there).
    fn is_tiled(&self, id: EntityId) -> bool {
        self.tab().root.as_ref().is_some_and(|root| root.contains(id.as_u64()))
    }

    /// A terminal in `cwd`, or the active workspace's folder if `cwd` is gone.
    /// Its program runs right away unless `start` is false (see `start_one_by_one`).
    fn new_terminal(
        &self,
        kind: TerminalKind,
        cwd: PathBuf,
        start: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<TerminalView> {
        // A program can't start in a missing folder (e.g. a deleted monorepo project).
        let cwd = if cwd.is_dir() { cwd } else { self.project().root.clone() };
        let terminal = cx.new(|cx| {
            let mut view = TerminalView::new(kind, cwd, cx);
            if start {
                view.start(cx);
            }
            view
        });
        cx.subscribe_in(&terminal, window, |this, terminal, _: &Exited, window, cx| {
            this.remove_container(terminal.entity_id(), window, cx);
        })
        .detach();
        cx.subscribe_in(&terminal, window, |this, terminal, _: &AttentionChanged, window, cx| {
            this.attention_changed(terminal, window, cx);
        })
        .detach();
        terminal
    }

    /// A container signalled (or was seen): update the dots, and tell the
    /// desktop unless the container is in plain sight.
    fn attention_changed(&mut self, terminal: &Entity<TerminalView>, window: &mut Window, cx: &mut Context<Self>) {
        cx.notify();
        // TODO remove once the float flicker is diagnosed: proves whether
        // attention events drive the redraws.
        eprintln!("helterm-log: attention_changed");
        let Some(attention) = terminal.read(cx).attention else {
            return;
        };
        let id = terminal.entity_id();
        let Some((p, t)) = self.projects.iter().enumerate().find_map(|(p, project)| {
            project.tabs.iter().position(|tab| tab_terminals(tab).any(|term| term.entity_id() == id)).map(|t| (p, t))
        }) else {
            return;
        };
        let project = &self.projects[p];
        let tab = &project.tabs[t];
        let on_screen = p == self.active
            && t == project.active
            && match tab.float_index(id) {
                Some(ix) => tab.floats[ix].visible,
                None => tab.maximized.is_none_or(|max| max == id),
            };
        if window.is_window_active() && on_screen {
            if terminal.read(cx).focus_handle(cx).is_focused(window) {
                // Already looking at it: nothing to point out.
                terminal.update(cx, |terminal, cx| {
                    terminal.attention = None;
                    cx.notify();
                });
            }
            return; // its border shows it
        }
        let (urgency, body) = match attention {
            Attention::Done => ("normal", "Finished"),
            Attention::Input => ("critical", "Needs your attention"),
        };
        let summary = format!("{} · Tab {}", project.name(), tab.number);
        // Reaped on its own thread; no notification daemon just means no popup.
        std::thread::spawn(move || {
            let _ = std::process::Command::new("notify-send")
                .args(["--app-name=Helterm", "--urgency", urgency, &summary, body])
                .status();
        });
    }

    fn new_explorer(&self, editor: Entity<TerminalView>, cx: &mut Context<Self>) -> Entity<FileExplorer> {
        // The editor's folder: a monorepo's project shows only that project.
        let root = editor.read(cx).cwd.clone();
        cx.new(|cx| FileExplorer::new(root, editor, cx))
    }

    /// Store the focused container on its tab so switching back restores it.
    fn remember_focus(&mut self, window: &Window, cx: &App) {
        if let Some(current) = self.focused_id(window, cx).filter(|id| self.is_tiled(*id)) {
            self.tab_mut().last_focus = Some(current);
        }
    }

    /// Focus the visible floating terminal, else the last focused tiled container.
    fn focus_active_tab(&self, window: &mut Window, cx: &mut Context<Self>) {
        if self.projects.is_empty() {
            self.empty_focus.focus(window);
            return;
        }
        match self.tab().visible_float() {
            Some(f) => f.terminal.read(cx).focus_handle(cx).focus(window),
            None => self.focus_tiled(window, cx),
        }
    }

    fn focus_tiled(&self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(root) = self.tab().root.as_ref() else {
            self.empty_focus.focus(window);
            return;
        };
        let leaf = self
            .tab()
            .last_focus
            .and_then(|id| root.find_leaf(id.as_u64()))
            .or_else(|| root.first_leaf());
        if let Some(leaf) = leaf {
            leaf.read(cx).focus_handle(cx).focus(window);
        }
    }

    // Workspaces ---------------------------------------------------------------

    /// Add a workspace for `root` at the end of the list and switch to it.
    fn open_project(&mut self, root: PathBuf, monorepo: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.drop_temp(); // creating a workspace switches away from the temporary one
        self.remember_focus(window, cx);
        self.push_project(root, None, false);
        self.active = self.projects.len() - 1;
        self.project_mut().monorepo = monorepo;
        self.open_tab(window, cx);
    }

    /// Remove the open temporary workspace: it dies whenever the user switches
    /// to another one. It is always the last in the list, so nothing shifts.
    fn drop_temp(&mut self) {
        if self.projects.last().is_some_and(|p| p.temporary) {
            self.projects.pop();
            self.temp_return = None;
        }
    }

    /// Add a workspace at the end of the list, with no tabs yet.
    fn push_project(&mut self, root: PathBuf, pending: Option<SavedWorkspace>, temporary: bool) {
        let base = root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| root.display().to_string());
        let taken: Vec<usize> = self
            .projects
            .iter()
            .filter(|p| p.base == base)
            .map(|p| p.dup)
            .collect();
        self.projects.push(Project {
            dup: next_dup(&taken),
            base,
            root,
            tabs: vec![],
            active: 0,
            next_tab_number: 1,
            category: pending.as_ref().and_then(|p| p.category.clone()),
            monorepo: pending.as_ref().is_some_and(|p| p.monorepo),
            pending,
            temporary,
        });
    }

    fn activate_project(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        // Switching away kills the temporary workspace; picking it keeps it.
        if self.projects.get(self.active).is_some_and(|p| p.temporary)
            && self.projects.get(ix).is_some_and(|p| !p.temporary)
        {
            self.projects.pop(); // the last workspace: `ix` still points right
            self.temp_return = None;
        }
        self.remember_focus(window, cx);
        self.active = ix;
        self.load_active(window, cx);
        self.focus_active_tab(window, cx);
        cx.notify();
    }

    /// Close a workspace, killing its processes. Closing the last one quits.
    fn close_project(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let closing_temp = self.projects.get(ix).is_some_and(|p| p.temporary);
        let was_active = ix == self.active;
        // Dropping the workspace drops its terminals, which kills their processes.
        self.projects.remove(ix);
        let len = self.projects.len();
        if closing_temp {
            // Back to the workspace that was open before the temporary one.
            let fallback = len.saturating_sub(1);
            self.active = self.temp_return.take().unwrap_or(fallback).min(fallback);
        } else {
            self.active = match len {
                0 => 0,
                _ => active_after_close(self.active, ix, len),
            };
            self.temp_return = return_after_close(self.temp_return, ix, &self.projects);
        }
        if was_active {
            self.load_active(window, cx);
            self.focus_active_tab(window, cx);
        }
        cx.notify();
    }

    fn new_workspace(&mut self, _: &NewWorkspace, window: &mut Window, cx: &mut Context<Self>) {
        if !self.modal_open() {
            self.open_new_workspace_modal(window, cx);
        }
    }

    /// The temporary workspace (Alt+Shift+T): the home folder as a scratch
    /// space, killed on the next switch to another workspace and never saved.
    fn temp_workspace(&mut self, _: &TempWorkspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.modal_open() {
            return;
        }
        if self.projects.get(self.active).is_some_and(|p| p.temporary) {
            return; // already in it; at most one exists at a time
        }
        self.switcher = None;
        self.remember_focus(window, cx);
        self.temp_return = (!self.projects.is_empty()).then_some(self.active);
        self.push_project(home_dir(), None, true);
        self.active = self.projects.len() - 1;
        self.open_tab(window, cx);
    }

    fn next_workspace(&mut self, _: &NextWorkspace, window: &mut Window, cx: &mut Context<Self>) {
        self.step_workspace(1, window, cx);
    }

    fn prev_workspace(&mut self, _: &PrevWorkspace, window: &mut Window, cx: &mut Context<Self>) {
        self.step_workspace(self.projects.len().saturating_sub(1), window, cx);
    }

    /// Next/prev workspace: moves the selection of an open switcher, else opens
    /// one that defers the switch until the held modifiers are released. A key
    /// bound without modifiers gets no release event, so it switches right away.
    fn step_workspace(&mut self, step: usize, window: &mut Window, cx: &mut Context<Self>) {
        let len = self.projects.len();
        if len == 0 || self.modal_open() {
            return;
        }
        if let Some(selected) = self.switcher.as_ref().map(|s| s.selected) {
            let next = self.stepped(selected, step);
            if let Some(switcher) = self.switcher.as_mut() {
                switcher.selected = next;
            }
            cx.notify();
            return;
        }
        if !window.modifiers().modified() {
            self.activate_project(self.stepped(self.active, step), window, cx);
            return;
        }
        self.switcher = Some(Switcher {
            selected: self.stepped(self.active, step),
            peek: true,
            edit: None,
            focus_handle: cx.focus_handle(),
        });
        cx.notify();
    }

    /// The workspace `step` rows after `from` in switcher order, wrapping around.
    fn stepped(&self, from: usize, step: usize) -> usize {
        let order = display_order(&self.projects);
        let pos = order.iter().position(|&ix| ix == from).unwrap_or(0);
        order[(pos + step) % order.len()]
    }

    /// Move a workspace into a category; a blank name makes it uncategorized.
    fn set_category(&mut self, ix: usize, name: &str) {
        let category = Some(name.trim().to_owned()).filter(|c| !c.is_empty());
        let project = &mut self.projects[ix];
        // Not opened yet: its saved copy is what gets written.
        if let Some(pending) = project.pending.as_mut() {
            pending.category = category.clone();
        }
        project.category = category;
    }

    fn toggle_workspaces(&mut self, _: &ToggleWorkspaces, window: &mut Window, cx: &mut Context<Self>) {
        if self.switcher.is_some() {
            self.close_switcher(window, cx);
            return;
        }
        if self.projects.is_empty() || self.modal_open() {
            return;
        }
        self.open_switcher(self.active, window, cx);
    }

    fn open_switcher(&mut self, selected: usize, window: &mut Window, cx: &mut Context<Self>) {
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window);
        self.switcher = Some(Switcher {
            selected,
            peek: false,
            edit: None,
            focus_handle,
        });
        cx.notify();
    }

    fn close_switcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.switcher.take().is_some_and(|s| !s.peek) {
            self.focus_active_tab(window, cx);
        }
        cx.notify();
    }

    fn pick_workspace(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.switcher = None;
        // The current workspace needs no reload: just close the switcher.
        if ix < self.projects.len() && ix != self.active {
            self.activate_project(ix, window, cx);
        } else {
            self.focus_active_tab(window, cx);
            cx.notify();
        }
    }

    fn switcher_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let cats: Vec<String> = categories(&self.projects).into_iter().map(Into::into).collect();
        let Some(switcher) = self.switcher.as_mut().filter(|s| !s.peek) else {
            return;
        };
        let selected = switcher.selected;
        let ks = &event.keystroke;
        if let Some(edit) = switcher.edit.as_mut() {
            match edit {
                CategoryEdit::Pick(pick) => {
                    let options = cats.len() + 2; // + "New category…" and "None"
                    match (ks.modifiers.control, ks.key.as_str()) {
                        (false, "up" | "k") | (true, "p") => *pick = (*pick + options - 1) % options,
                        (false, "down" | "j") | (true, "n") => *pick = (*pick + 1) % options,
                        (_, "enter") if *pick == cats.len() => switcher.edit = Some(CategoryEdit::Type(String::new())),
                        (_, "enter") => {
                            // Past the categories ("None"), the blank name uncategorizes.
                            let name = cats.get(*pick).cloned().unwrap_or_default();
                            switcher.edit = None;
                            self.set_category(selected, &name);
                        }
                        (_, "escape") => switcher.edit = None,
                        _ => return,
                    }
                }
                CategoryEdit::Type(input) => match ks.key.as_str() {
                    "enter" => {
                        let name = std::mem::take(input);
                        switcher.edit = None;
                        self.set_category(selected, &name);
                    }
                    // Back to the picker, on "New category…".
                    "escape" => switcher.edit = (!cats.is_empty()).then_some(CategoryEdit::Pick(cats.len())),
                    "backspace" => {
                        input.pop();
                    }
                    "space" => input.push(' '),
                    _ if !(ks.modifiers.control || ks.modifiers.alt || ks.modifiers.platform) => {
                        if let Some(text) = ks.key_char.as_deref() {
                            input.push_str(text);
                        }
                    }
                    _ => return,
                },
            }
            cx.stop_propagation();
            cx.notify();
            return;
        }
        let up = self.stepped(selected, self.projects.len().max(1) - 1);
        let down = self.stepped(selected, 1);
        let current = self.projects[selected].category.as_ref();
        // Preselect the workspace's category, else "None"; nothing to pick from yet: type one.
        let edit = match cats.is_empty() {
            true => CategoryEdit::Type(String::new()),
            false => CategoryEdit::Pick(current.and_then(|c| cats.iter().position(|x| x == c)).unwrap_or(cats.len() + 1)),
        };
        // The temporary workspace is never saved, so it can't keep a category.
        let can_categorize = !self.projects[selected].temporary;
        let Some(switcher) = self.switcher.as_mut() else {
            return;
        };
        match (ks.modifiers.control, ks.key.as_str()) {
            (false, "up" | "k") | (true, "p") => switcher.selected = up,
            (false, "down" | "j") | (true, "n") => switcher.selected = down,
            (false, "c") if can_categorize => switcher.edit = Some(edit),
            (false, "m") if can_categorize => {
                let project = &mut self.projects[selected];
                project.monorepo = !project.monorepo;
                // Not opened yet: its saved copy is what gets written.
                if let Some(pending) = project.pending.as_mut() {
                    pending.monorepo = project.monorepo;
                }
            }
            (_, "enter") => self.pick_workspace(selected, window, cx),
            (_, "escape") => self.close_switcher(window, cx),
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn switcher_modifiers(&mut self, event: &ModifiersChangedEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !event.modifiers.modified() {
            // Releasing the held keys commits the selection of a peeking
            // switcher; other switchers are closed by the keyboard/mouse.
            let selected = self.switcher.as_ref().filter(|s| s.peek).map(|s| s.selected);
            if let Some(ix) = selected {
                self.pick_workspace(ix, window, cx);
            }
        }
    }

    fn close_workspace(&mut self, _: &CloseWorkspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.projects.is_empty() || self.modal_open() {
            return;
        }
        // From the Alt+W switcher it closes the selected workspace, not the current one.
        let selected = self.switcher.take().filter(|s| !s.peek).map(|s| s.selected);
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window);
        self.confirm_close = Some(ConfirmClose {
            project: selected.unwrap_or(self.active),
            from_switcher: selected.is_some(),
            focus_handle,
        });
        cx.notify();
    }

    fn confirm_close_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(modal) = self.confirm_close.take() {
            self.close_project(modal.project, window, cx);
            if modal.from_switcher && !self.projects.is_empty() {
                self.open_switcher(modal.project.min(self.projects.len() - 1), window, cx);
            }
        }
    }

    fn cancel_close_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.confirm_close.take() {
            Some(modal) if modal.from_switcher => self.open_switcher(modal.project, window, cx),
            _ => self.focus_active_tab(window, cx),
        }
        cx.notify();
    }

    fn open_new_workspace_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.switcher = None;
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window);
        self.new_workspace = Some(NewWorkspaceModal {
            folder: None,
            monorepo: false,
            error: None,
            focus_handle,
        });
        cx.notify();
    }

    /// Ask the desktop's native folder picker (xdg-desktop-portal on Linux).
    fn browse_for_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Open workspace".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = picked.await;
            this.update_in(cx, |this, window, cx| {
                let Some(modal) = this.new_workspace.as_mut() else {
                    return;
                };
                match result {
                    Ok(Ok(Some(paths))) => modal.folder = paths.into_iter().next(),
                    Ok(Err(err)) => modal.error = Some(format!("Folder picker unavailable: {err}")),
                    _ => {} // cancelled: keep whatever was chosen before
                }
                modal.focus_handle.focus(window);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn confirm_new_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(modal) = self.new_workspace.take() else {
            return;
        };
        self.open_project(modal.folder.unwrap_or_else(home_dir), modal.monorepo, window, cx);
    }

    fn toggle_new_monorepo(&mut self, cx: &mut Context<Self>) {
        if let Some(modal) = self.new_workspace.as_mut() {
            modal.monorepo = !modal.monorepo;
            cx.notify();
        }
    }

    fn cancel_new_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.new_workspace = None;
        self.focus_active_tab(window, cx);
        cx.notify();
    }

    // Tabs ---------------------------------------------------------------------

    /// Open an empty tab at the end of the active workspace's tabs.
    fn open_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let project = self.project_mut();
        project.tabs.push(Tab {
            number: project.next_tab_number,
            root: None,
            explorers: HashMap::new(),
            last_focus: None,
            maximized: None,
            floats: vec![],
        });
        project.next_tab_number += 1;
        let last = project.tabs.len() - 1;
        self.activate_tab(last, window, cx);
    }

    fn activate_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.project().active < self.project().tabs.len() {
            self.remember_focus(window, cx);
        }
        self.project_mut().active = ix;
        self.focus_active_tab(window, cx);
        cx.notify();
    }

    /// Close a tab, killing its processes. A workspace's only tab is emptied
    /// instead, back to the "terminal or editor?" screen.
    fn close_tab(&mut self, project_ix: usize, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let project = &mut self.projects[project_ix];
        let was_active = project_ix == self.active && ix == project.active;
        // Dropping containers drops their terminals, which kills their processes.
        if project.tabs.len() == 1 {
            let tab = &mut project.tabs[0];
            tab.root = None;
            tab.explorers.clear();
            tab.floats.clear();
            tab.maximized = None;
            tab.last_focus = None;
        } else {
            project.tabs.remove(ix);
            project.active = active_after_close(project.active, ix, project.tabs.len());
        }
        if was_active {
            self.focus_active_tab(window, cx);
        }
        cx.notify();
    }

    fn new_tab(&mut self, _: &NewTab, window: &mut Window, cx: &mut Context<Self>) {
        self.open_tab(window, cx);
    }

    fn next_tab(&mut self, _: &NextTab, window: &mut Window, cx: &mut Context<Self>) {
        let project = self.project();
        self.activate_tab((project.active + 1) % project.tabs.len(), window, cx);
    }

    fn prev_tab(&mut self, _: &PrevTab, window: &mut Window, cx: &mut Context<Self>) {
        let project = self.project();
        let len = project.tabs.len();
        self.activate_tab((project.active + len - 1) % len, window, cx);
    }

    // Containers ---------------------------------------------------------------

    /// Remove a container from whichever workspace/tab holds it. Removing a
    /// tab's last container closes the tab.
    fn remove_container(&mut self, id: EntityId, window: &mut Window, cx: &mut Context<Self>) {
        let found = self.projects.iter().enumerate().find_map(|(p, project)| {
            let t = project.tabs.iter().position(|t| {
                t.root.as_ref().is_some_and(|r| r.contains(id.as_u64())) || t.float_index(id).is_some()
            })?;
            Some((p, t))
        });
        let Some((p, t)) = found else {
            return;
        };
        let was_focused = self.focused_id(window, cx) == Some(id);
        let tab = &mut self.projects[p].tabs[t];
        if let Some(ix) = tab.float_index(id) {
            // e.g. lazygit quit: its floating terminal goes away.
            tab.floats.remove(ix);
            tab.explorers.remove(&id);
            if was_focused {
                self.focus_tiled(window, cx);
            }
            cx.notify();
            return;
        }
        if tab.root.as_ref().is_some_and(|root| root.leaves().len() == 1) {
            if tab.floats.is_empty() {
                self.close_tab(p, t, window, cx);
                return;
            }
            // Floating terminals keep the tab alive, over the empty-tab screen.
            tab.root = None;
            tab.explorers.remove(&id);
            tab.maximized = None;
            if was_focused {
                self.focus_active_tab(window, cx);
            }
            cx.notify();
            return;
        }
        tab.explorers.remove(&id);
        if tab.maximized == Some(id) {
            tab.maximized = None;
        }
        if let Some(root) = tab.root.as_mut() {
            root.remove(id.as_u64());
            if was_focused {
                if let Some(leaf) = root.first_leaf() {
                    leaf.read(cx).focus_handle(cx).focus(window);
                }
            }
        }
        cx.notify();
    }

    /// Add a container at the bottom of the stack (`side`: right of the focused
    /// tiled one instead, in its folder), or as the first one of an empty tab.
    fn add_container(&mut self, kind: TerminalKind, side: bool, window: &mut Window, cx: &mut Context<Self>) {
        let anchor = self.focused_id(window, cx).filter(|id| self.is_tiled(*id));
        if self.tab().root.is_some() && anchor.is_none() {
            return; // e.g. the floating terminal is focused
        }
        let beside = anchor.filter(|_| side);
        // A split opens where its neighbour runs, e.g. in a monorepo's project.
        let cwd = match beside.and_then(|id| self.find_container(id)) {
            Some(neighbour) => neighbour.read(cx).cwd.clone(),
            None => self.project().root.clone(),
        };
        self.place_container(kind, cwd, beside, window, cx);
    }

    /// Start a container in `cwd`: right of `beside`, else at the bottom of the
    /// stack, or as the first one of an empty tab.
    fn place_container(&mut self, kind: TerminalKind, cwd: PathBuf, beside: Option<EntityId>, window: &mut Window, cx: &mut Context<Self>) {
        let container = self.new_terminal(kind, cwd, true, window, cx);
        let tab = self.tab_mut();
        // The new container would be hidden behind a maximized one.
        tab.maximized = None;
        match (tab.root.as_mut(), beside) {
            (Some(root), Some(id)) => root.split_side(id.as_u64(), container.clone()),
            (Some(root), None) => root.push(container.clone()),
            (None, _) => tab.root = Some(Layout::new(container.clone())),
        }
        container.read(cx).focus_handle(cx).focus(window);
        cx.notify();
    }

    /// A terminal, editor or agent: in a monorepo workspace, first ask which project it starts in.
    fn start_in_project(&mut self, kind: TerminalKind, window: &mut Window, cx: &mut Context<Self>) {
        if !self.project().monorepo {
            self.add_container(kind, false, window, cx);
            return;
        }
        if self.modal_open() {
            return;
        }
        if self.tab().root.is_some() && self.focused_id(window, cx).filter(|id| self.is_tiled(*id)).is_none() {
            return; // same rule as add_container: e.g. the floating terminal is focused
        }
        self.switcher = None;
        self.remember_focus(window, cx);
        let root = self.project().root.clone();
        let mut folders = sub_projects(&root);
        folders.push(root);
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window);
        self.project_picker = Some(ProjectPicker { kind, folders, selected: 0, focus_handle });
        cx.notify();
    }

    fn pick_project(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(picker) = self.project_picker.take() else {
            return;
        };
        match picker.folders.into_iter().nth(ix) {
            Some(cwd) => self.place_container(picker.kind, cwd, None, window, cx),
            None => self.focus_active_tab(window, cx),
        }
        cx.notify();
    }

    fn project_picker_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(picker) = self.project_picker.as_mut() else {
            return;
        };
        let len = picker.folders.len();
        let ks = &event.keystroke;
        match (ks.modifiers.control, ks.key.as_str()) {
            (false, "up" | "k") | (true, "p") => picker.selected = (picker.selected + len - 1) % len,
            (false, "down" | "j") | (true, "n") => picker.selected = (picker.selected + 1) % len,
            (_, "enter") => {
                let selected = picker.selected;
                self.pick_project(selected, window, cx);
            }
            (_, "escape") => {
                self.project_picker = None;
                self.focus_active_tab(window, cx);
            }
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn new_terminal_action(&mut self, _: &NewTerminal, window: &mut Window, cx: &mut Context<Self>) {
        self.start_in_project(TerminalKind::Terminal, window, cx);
    }

    fn split_side(&mut self, _: &SplitSide, window: &mut Window, cx: &mut Context<Self>) {
        self.add_container(TerminalKind::Terminal, true, window, cx);
    }

    fn new_editor(&mut self, _: &NewEditor, window: &mut Window, cx: &mut Context<Self>) {
        self.start_in_project(TerminalKind::Editor, window, cx);
    }

    fn new_agent(&mut self, _: &NewAgent, window: &mut Window, cx: &mut Context<Self>) {
        self.start_agent(window, cx);
    }

    /// A container running `[agent] command`, or a warning if there is none.
    fn start_agent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match cx.global::<Config>().agent_command.clone() {
            Some(command) => self.start_in_project(TerminalKind::Agent(command), window, cx),
            None => {
                let warning = "no coding agent set: add [agent] command = \"opencode\" (or claude, codex, ...) to the config".to_owned();
                if !self.state_warnings.contains(&warning) {
                    self.state_warnings.push(warning);
                }
                self.config_warnings_dismissed = false;
                cx.notify();
            }
        }
    }

    fn close_focused(&mut self, _: &CloseContainer, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.focused_id(window, cx) {
            self.remove_container(id, window, cx);
        }
    }

    fn focus_in(&mut self, dir: FocusDir, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.focused_id(window, cx) {
            let target = self.tab().root.as_ref().and_then(|root| root.focus_dir(id.as_u64(), dir));
            if let Some(leaf) = target.cloned() {
                // Moving to a hidden container leaves maximized mode (like tmux zoom).
                self.tab_mut().maximized = None;
                leaf.read(cx).focus_handle(cx).focus(window);
                cx.notify();
            }
        }
    }

    // Management mode ------------------------------------------------------------

    fn toggle_manage(&mut self, _: &ToggleManage, window: &mut Window, cx: &mut Context<Self>) {
        if self.manage.is_some() {
            self.exit_manage(window, cx);
            return;
        }
        if self.projects.is_empty() || self.modal_open() {
            return;
        }
        self.switcher = None;
        let Some(root) = self.tab().root.as_ref() else {
            return; // nothing tiled to manage
        };
        let first = root.first_leaf().map(|leaf| leaf.entity_id());
        let Some(selected) = self.focused_id(window, cx).filter(|id| self.is_tiled(*id)).or(first) else {
            return;
        };
        // Everything should be visible while rearranging.
        let tab = self.tab_mut();
        tab.maximized = None;
        tab.show_only(None);
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window);
        self.manage = Some(Manage {
            mode: ManageMode::Select,
            selected,
            focus_handle,
        });
        cx.notify();
    }

    /// Leave management mode, focusing the container that was selected.
    fn exit_manage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(manage) = self.manage.take() else {
            return;
        };
        match self.find_container(manage.selected) {
            Some(container) => container.read(cx).focus_handle(cx).focus(window),
            None => self.focus_active_tab(window, cx),
        }
        cx.notify();
    }

    fn manage_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(manage) = self.manage.as_ref() else {
            return;
        };
        let (mode, selected) = (manage.mode, manage.selected);
        let ks = &event.keystroke;
        if ks.modifiers.control || ks.modifiers.alt || ks.modifiers.platform {
            return;
        }
        let dir = match ks.key.as_str() {
            "h" | "left" => Some(FocusDir::Left),
            "j" | "down" => Some(FocusDir::Down),
            "k" | "up" => Some(FocusDir::Up),
            "l" | "right" => Some(FocusDir::Right),
            _ => None,
        };
        match (mode, ks.key.as_str(), dir) {
            (_, "enter", _) | (ManageMode::Select, "escape", _) => self.exit_manage(window, cx),
            (_, "escape", _) => self.set_manage_mode(ManageMode::Select),
            (ManageMode::Select, "r", _) => self.set_manage_mode(ManageMode::Resize),
            (ManageMode::Select, "m", _) => self.set_manage_mode(ManageMode::Move),
            (ManageMode::Select, "z", _) => {
                self.tab_mut().maximized = Some(selected);
                self.exit_manage(window, cx);
            }
            (ManageMode::Select, "p", _) => {
                if let Some(root) = self.tab_mut().root.as_mut() {
                    root.promote(selected.as_u64());
                }
            }
            (ManageMode::Move, _, Some(dir)) => {
                // Swap with the neighbour on that side; the selection follows the
                // pane (it's tracked by id), so it can keep moving.
                if let Some(root) = self.tab_mut().root.as_mut() {
                    let neighbour = root.focus_dir(selected.as_u64(), dir).map(|leaf| leaf.entity_id());
                    if let Some(neighbour) = neighbour {
                        root.swap(selected.as_u64(), neighbour.as_u64());
                    }
                }
            }
            (ManageMode::Resize, _, Some(dir)) => {
                if let Some(root) = self.tab_mut().root.as_mut() {
                    root.resize(selected.as_u64(), dir, RESIZE_STEP);
                }
            }
            (ManageMode::Select, _, Some(dir)) => {
                let next = self.tab().root.as_ref().and_then(|root| root.focus_dir(selected.as_u64(), dir));
                if let (Some(next), Some(manage)) = (next.map(|leaf| leaf.entity_id()), self.manage.as_mut()) {
                    manage.selected = next;
                }
            }
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn set_manage_mode(&mut self, mode: ManageMode) {
        if let Some(manage) = self.manage.as_mut() {
            manage.mode = mode;
        }
    }

    fn toggle_maximize(&mut self, _: &ToggleMaximize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.focused_id(window, cx).filter(|id| self.is_tiled(*id)) {
            let tab = self.tab_mut();
            tab.maximized = (tab.maximized != Some(id)).then_some(id);
            cx.notify();
        }
    }

    // Floating -------------------------------------------------------------------

    /// Alt+F: the tab's floating shell.
    fn toggle_floating(&mut self, _: &ToggleFloating, window: &mut Window, cx: &mut Context<Self>) {
        self.toggle_float(FloatSlot::Shell, window, cx);
    }

    /// A `[[floating_commands]]` key, e.g. Alt+G for lazygit.
    fn run_floating_command(&mut self, action: &RunFloatingCommand, window: &mut Window, cx: &mut Context<Self>) {
        self.toggle_float(FloatSlot::Command(action.index), window, cx);
    }

    /// Show the slot's floating terminal (starting it if needed), or hide it if
    /// it is the one showing. Only one is visible at a time.
    fn toggle_float(&mut self, slot: FloatSlot, window: &mut Window, cx: &mut Context<Self>) {
        self.remember_focus(window, cx);
        match self.tab().floats.iter().position(|f| f.slot == slot) {
            Some(ix) => {
                let tab = self.tab_mut();
                let show = !tab.floats[ix].visible;
                tab.show_only(show.then_some(ix));
            }
            None => {
                let kind = match slot {
                    FloatSlot::Shell => TerminalKind::Terminal,
                    FloatSlot::Command(index) => {
                        let commands = &cx.global::<Config>().floating_commands;
                        let Some(command) = commands.get(index) else {
                            return;
                        };
                        TerminalKind::Command(command.command.clone())
                    }
                };
                let cwd = self.project().root.clone();
                let terminal = self.new_terminal(kind, cwd, true, window, cx);
                let tab = self.tab_mut();
                tab.floats.push(Floating {
                    terminal,
                    slot,
                    visible: false,
                    home: None,
                });
                tab.show_only(Some(tab.floats.len() - 1));
            }
        }
        self.focus_active_tab(window, cx);
        cx.notify();
    }

    /// Float the focused tiled container, or put a floating one back.
    fn float_focused(&mut self, _: &FloatFocused, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.focused_id(window, cx) else {
            return;
        };
        if let Some(ix) = self.tab().float_index(id) {
            self.dock_float(ix, window, cx);
            return;
        }
        // It takes the Alt+F slot: whatever floats there goes back first.
        if let Some(ix) = self.tab().floats.iter().position(|f| f.slot == FloatSlot::Shell) {
            self.dock_float(ix, window, cx);
        }
        let tab = self.tab_mut();
        let Some(root) = tab.root.as_mut() else {
            return;
        };
        let Some(terminal) = root.find_leaf(id.as_u64()).cloned() else {
            return;
        };
        let home = root.placement(id.as_u64());
        if !root.remove(id.as_u64()) {
            tab.root = None; // it was the only tiled container
        }
        if tab.maximized == Some(id) {
            tab.maximized = None;
        }
        tab.floats.push(Floating {
            terminal,
            slot: FloatSlot::Shell,
            visible: false,
            home,
        });
        tab.show_only(Some(tab.floats.len() - 1));
        self.focus_active_tab(window, cx);
        cx.notify();
    }

    /// Put a floating terminal back into the layout: where it came from if
    /// that slot still exists, else at the bottom of the stack.
    fn dock_float(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let tab = self.tab_mut();
        let floating = tab.floats.remove(ix);
        let terminal = floating.terminal.clone();
        match (tab.root.as_mut(), floating.home.as_ref()) {
            (Some(root), Some(home)) => root.restore(home, terminal),
            (Some(root), None) => root.push(terminal),
            (None, _) => tab.root = Some(Layout::new(terminal)),
        }
        // A maximized container would hide the one just docked.
        tab.maximized = None;
        floating.terminal.read(cx).focus_handle(cx).focus(window);
        cx.notify();
    }

    fn focus_left(&mut self, _: &FocusLeft, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_in(FocusDir::Left, window, cx);
    }

    fn focus_right(&mut self, _: &FocusRight, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_in(FocusDir::Right, window, cx);
    }

    fn focus_up(&mut self, _: &FocusUp, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_in(FocusDir::Up, window, cx);
    }

    fn focus_down(&mut self, _: &FocusDown, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_in(FocusDir::Down, window, cx);
    }

    /// Editor focused: open (or jump to) its explorer. Explorer focused: close it.
    fn toggle_explorer(&mut self, _: &ToggleExplorer, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.focused_id(window, cx) else {
            return;
        };
        let Some(editor) = self.find_container(id) else {
            return;
        };
        if editor.read(cx).kind != TerminalKind::Editor {
            return;
        }
        match self.tab().explorers.get(&id).cloned() {
            Some(explorer) if explorer.read(cx).focus_handle(cx).is_focused(window) => {
                self.tab_mut().explorers.remove(&id);
                editor.update(cx, |editor, cx| {
                    editor.explorer_open = false;
                    cx.notify();
                });
                editor.read(cx).focus_handle(cx).focus(window);
            }
            Some(explorer) => explorer.read(cx).focus_handle(cx).focus(window),
            None => {
                editor.update(cx, |editor, cx| {
                    editor.explorer_open = true;
                    cx.notify();
                });
                let explorer = self.new_explorer(editor, cx);
                explorer.read(cx).focus_handle(cx).focus(window);
                self.tab_mut().explorers.insert(id, explorer);
            }
        }
        cx.notify();
    }

    // Rendering ----------------------------------------------------------------

    fn render_switcher(&self, switcher: &Switcher, cx: &mut Context<Self>) -> Stateful<Div> {
        let t = ui(cx);
        let order = display_order(&self.projects);
        let mut rows: Vec<AnyElement> = vec![];
        for (n, &ix) in order.iter().enumerate() {
            let project = &self.projects[ix];
            let prev_category = n.checked_sub(1).and_then(|p| self.projects[order[p]].category.as_deref());
            if project.category.as_deref() != prev_category {
                // Only the temporary workspace is uncategorized after a category.
                let label = project.category.clone().unwrap_or_else(|| "Temporary".to_owned());
                rows.push(
                    div()
                        .px_2()
                        .pt_2()
                        .pb_1()
                        .text_size(px(13.))
                        .text_color(rgb(t.accent))
                        .child(label)
                        .into_any_element(),
                );
            }
            let selected = ix == switcher.selected;
            let row = div()
                .id(("workspace", ix))
                .flex()
                .items_center()
                .gap_3()
                .px_2()
                .py_1()
                .rounded_sm()
                .when(selected, |el| el.bg(rgb(t.element)))
                .hover(|el| el.bg(rgb(t.element)))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, window, cx| this.pick_workspace(ix, window, cx)),
                )
                .children(attention_dot(tabs_attention(&project.tabs, cx), t))
                .child(
                    div()
                        .flex_none()
                        .text_color(rgb(if selected { t.text } else { t.muted }))
                        .child(project.name()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_size(px(13.))
                        .text_color(rgb(t.muted))
                        .child(project.root.display().to_string()),
                )
                .when(project.monorepo, |el| {
                    el.child(div().flex_none().text_size(px(13.)).text_color(rgb(t.muted)).child("monorepo"))
                })
                .when(ix == self.active && !switcher.peek, |el| {
                    el.child(div().flex_none().text_size(px(13.)).text_color(rgb(t.accent)).child("current"))
                })
                .when(!switcher.peek, |el| {
                    el.child(
                        div()
                            .id(("close-workspace", ix))
                            .flex_none()
                            .px_1()
                            .rounded_sm()
                            .text_color(rgb(t.muted))
                            .hover(|el| el.bg(rgb(t.border)).text_color(rgb(t.error)))
                            .child("×")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                                    // Don't let the row underneath switch to it as well.
                                    cx.stop_propagation();
                                    if let Some(switcher) = this.switcher.as_mut() {
                                        switcher.selected = ix;
                                    }
                                    this.close_workspace(&CloseWorkspace, window, cx);
                                }),
                            ),
                    )
                });
            rows.push(row.into_any_element());
        }
        let close_key = cx.global::<Config>().key_label("close_workspace");
        let keys = [("↑↓".to_owned(), "select"), ("Enter".to_owned(), "open"), ("C".to_owned(), "category"), ("M".to_owned(), "monorepo")]
            .into_iter()
            .chain(close_key.map(|key| (key, "close")))
            .chain([("Esc".to_owned(), "back")]);
        // Each key stays whole on one line; only whole hints wrap.
        let hints = keys.map(|(key, action)| {
            div()
                .flex()
                .gap_1()
                .whitespace_nowrap()
                .child(div().text_color(rgb(t.text)).child(key))
                .child(action)
        });
        let new_label = match cx.global::<Config>().key_label("new_workspace") {
            Some(key) => format!("+ New workspace  {key}"),
            None => "+ New workspace".to_owned(),
        };
        if !switcher.peek {
            // Last in the list, so it stays under the newest workspace.
            let button = modal_button("switcher-new", new_label, false, t)
                .mt_2()
                .w_full()
                .flex()
                .justify_center()
                .whitespace_nowrap()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseDownEvent, window, cx| this.open_new_workspace_modal(window, cx)),
                );
            rows.push(button.into_any_element());
        }
        modal_overlay("workspace-switcher", &switcher.focus_handle)
            .items_start()
            .pt(px(80.))
            .on_key_down(cx.listener(Self::switcher_key))
            .child(
                modal_panel("Workspaces", 17., t)
                    .w(px(506.))
                    .text_size(px(15.))
                    .gap_2()
                    .child(
                        div()
                            .id("workspace-list")
                            .flex()
                            .flex_col()
                            .max_h(px(400.))
                            .overflow_y_scroll()
                            .pb_2()
                            .children(rows),
                    )
                    .when_some(switcher.edit.as_ref(), |el, edit| {
                        el.child(self.render_category_edit(switcher.selected, edit, t))
                    })
                    .when(!switcher.peek && switcher.edit.is_none(), |el| {
                        el.child(
                            div()
                                .flex()
                                .flex_wrap()
                                .gap_x_3()
                                .gap_y_1()
                                .pt_3()
                                .border_t_1()
                                .border_color(rgb(t.element))
                                .text_size(px(13.))
                                .text_color(rgb(t.muted))
                                .children(hints),
                        )
                    }),
            )
    }

    /// The switcher's footer while choosing a category for workspace `ix`.
    fn render_category_edit(&self, ix: usize, edit: &CategoryEdit, t: UiColors) -> Div {
        let name = self.projects[ix].name();
        let (title, body, hint) = match edit {
            CategoryEdit::Pick(pick) => {
                let labels = categories(&self.projects).into_iter().map(str::to_owned);
                let labels = labels.chain(["New category…".to_owned(), "None".to_owned()]);
                let list = div().flex().flex_col().children(labels.enumerate().map(|(i, label)| {
                    let picked = i == *pick;
                    div()
                        .px_2()
                        .py_1()
                        .rounded_sm()
                        .when(picked, |el| el.bg(rgb(t.element)))
                        .text_color(rgb(if picked { t.text } else { t.muted }))
                        .child(label)
                }));
                (format!("Move {name} to"), list, "↑↓ select  ·  enter move  ·  esc cancel")
            }
            CategoryEdit::Type(input) => {
                let field = div().px_2().py_1().rounded_sm().bg(rgb(t.sidebar)).child(format!("{input}▏"));
                (format!("New category for {name}"), field, "enter save  ·  esc back")
            }
        };
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(div().text_color(rgb(t.accent)).child(title))
            .child(body)
            .child(div().text_size(px(13.)).text_color(rgb(t.muted)).child(hint))
    }

    fn render_new_workspace_modal(&self, modal: &NewWorkspaceModal, cx: &mut Context<Self>) -> Stateful<Div> {
        let t = ui(cx);
        let folder = match &modal.folder {
            Some(folder) => folder.display().to_string(),
            None => format!("No folder chosen: opens your home folder ({})", home_dir().display()),
        };
        modal_overlay("new-workspace-modal", &modal.focus_handle)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                match event.keystroke.key.as_str() {
                    "enter" => this.confirm_new_workspace(window, cx),
                    "escape" => this.cancel_new_workspace(window, cx),
                    "m" => this.toggle_new_monorepo(cx),
                    _ => return,
                }
                cx.stop_propagation();
            }))
            .child(
                modal_panel("New workspace", 15., t)
                    .child(
                        div()
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .bg(rgb(t.sidebar))
                            .text_color(rgb(if modal.folder.is_some() { t.text } else { t.muted }))
                            .child(folder),
                    )
                    .child(
                        div()
                            .id("modal-monorepo")
                            .flex()
                            .items_center()
                            .gap_2()
                            .cursor_pointer()
                            .text_color(rgb(if modal.monorepo { t.text } else { t.muted }))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .size(px(14.))
                                    .rounded_sm()
                                    .border_1()
                                    .border_color(rgb(if modal.monorepo { t.accent } else { t.border }))
                                    .when(modal.monorepo, |el| el.bg(rgb(t.accent)).text_color(rgb(t.sidebar)).child("✓")),
                            )
                            .child("Monorepo: projects live in subfolders")
                            .child(div().text_color(rgb(t.muted)).child("M"))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseDownEvent, _, cx| this.toggle_new_monorepo(cx)),
                            ),
                    )
                    .when_some(modal.error.clone(), |el, error| {
                        el.child(div().text_color(rgb(t.error)).child(error))
                    })
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(modal_button("modal-browse", "Choose folder…", false, t).on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseDownEvent, window, cx| {
                                    this.browse_for_folder(window, cx)
                                }),
                            ))
                            .child(div().flex_1())
                            .child(modal_button("modal-cancel", "Cancel", false, t).on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseDownEvent, window, cx| {
                                    this.cancel_new_workspace(window, cx)
                                }),
                            ))
                            .child(modal_button("modal-create", "Create", true, t).on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseDownEvent, window, cx| {
                                    this.confirm_new_workspace(window, cx)
                                }),
                            )),
                    ),
            )
    }

    fn render_project_picker(&self, picker: &ProjectPicker, cx: &mut Context<Self>) -> Stateful<Div> {
        let t = ui(cx);
        let what = match picker.kind {
            TerminalKind::Editor => "editor",
            TerminalKind::Terminal => "terminal",
            _ => "agent",
        };
        let last = picker.folders.len() - 1;
        let rows = picker.folders.iter().enumerate().map(|(ix, folder)| {
            let selected = ix == picker.selected;
            let name = folder.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let label = if ix == last { format!("{name} (whole monorepo)") } else { name };
            div()
                .id(("project", ix))
                .px_2()
                .py_1()
                .rounded_sm()
                .when(selected, |el| el.bg(rgb(t.element)))
                .hover(|el| el.bg(rgb(t.element)))
                .text_color(rgb(if selected { t.text } else { t.muted }))
                .child(label)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, window, cx| this.pick_project(ix, window, cx)),
                )
        });
        modal_overlay("project-picker", &picker.focus_handle)
            .on_key_down(cx.listener(Self::project_picker_key))
            .child(
                modal_panel(format!("Open {what} in"), 15., t)
                    .child(div().id("project-list").flex().flex_col().max_h(px(400.)).overflow_y_scroll().children(rows))
                    .child(div().text_color(rgb(t.muted)).child("↑↓ select  ·  enter open  ·  esc cancel")),
            )
    }

    fn render_confirm_close(&self, modal: &ConfirmClose, cx: &mut Context<Self>) -> Stateful<Div> {
        let t = ui(cx);
        let project = &self.projects[modal.project];
        let containers: usize = project
            .tabs
            .iter()
            .map(|tab| tab.root.as_ref().map_or(0, |root| root.leaves().len()) + tab.floats.len())
            .sum();
        let detail = match containers {
            0 => "Nothing is running in it.".to_owned(),
            1 => "1 running terminal or editor will be ended.".to_owned(),
            n => format!("{n} running terminals or editors will be ended."),
        };
        modal_overlay("close-workspace-modal", &modal.focus_handle)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                match event.keystroke.key.as_str() {
                    "enter" => this.confirm_close_workspace(window, cx),
                    "escape" => this.cancel_close_workspace(window, cx),
                    _ => return,
                }
                cx.stop_propagation();
            }))
            .child(
                modal_panel(format!("Close workspace \"{}\"?", project.name()), 15., t)
                    .child(div().text_color(rgb(t.text)).child(detail))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(div().flex_1())
                            .child(modal_button("close-cancel", "Cancel", false, t).on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseDownEvent, window, cx| {
                                    this.cancel_close_workspace(window, cx)
                                }),
                            ))
                            .child(modal_button("close-confirm", "Close workspace", true, t).on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseDownEvent, window, cx| {
                                    this.confirm_close_workspace(window, cx)
                                }),
                            )),
                    ),
            )
    }

    /// The top strip, always present: the workspace named in its middle, the
    /// tabs (when there are several), a drag area for moving the window, and —
    /// when the desktop draws no title bar of its own, as on GNOME Wayland —
    /// the window buttons.
    fn render_titlebar(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let t = ui(cx);
        let csd = matches!(window.window_decorations(), Decorations::Client { .. });
        let controls = window.window_controls();
        let fullscreen = window.is_fullscreen();
        let several_tabs = self.projects.get(self.active).is_some_and(|p| p.tabs.len() > 1);
        div()
            .flex_none()
            .relative()
            .h(px(32.))
            .flex()
            .items_center()
            .px_2()
            .gap_1()
            .bg(rgb(t.panel))
            .border_b_1()
            .border_color(rgb(t.element))
            // Centered over the whole strip; no handlers, so clicks fall
            // through to the drag area and the tabs underneath.
            .child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left_0()
                    .right_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(13.))
                    .text_color(rgb(t.text))
                    .child(self.title_text()),
            )
            .when(several_tabs, |el| el.child(self.render_tabbar(cx)))
            .child(
                div()
                    .id("titlebar-drag")
                    .flex_1()
                    .h_full()
                    // The window only moves once the mouse does, so a plain
                    // click stays a click and a double-click can maximize.
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, e: &MouseDownEvent, window, _| {
                            if e.click_count >= 2 {
                                window.zoom_window();
                            } else {
                                this.titlebar_drag = true;
                            }
                        }),
                    )
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseUpEvent, _, _| this.titlebar_drag = false),
                    )
                    .on_mouse_move(cx.listener(|this, e: &MouseMoveEvent, window, _| {
                        if this.titlebar_drag && e.pressed_button.is_some() {
                            this.titlebar_drag = false;
                            window.start_window_move();
                        }
                    }))
                    .when(controls.window_menu, |el| {
                        el.on_mouse_down(
                            MouseButton::Right,
                            cx.listener(|_, e: &MouseDownEvent, window, _| {
                                window.show_window_menu(e.position)
                            }),
                        )
                    }),
            )
            .when(csd && !fullscreen, |el| el
                .children(controls.minimize.then(|| {
                    window_control_button("window-min", "–", t, false).on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|_, _: &MouseDownEvent, window, _| window.minimize_window()),
                    )
                }))
                .children(controls.maximize.then(|| {
                    window_control_button("window-max", "□", t, false).on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|_, _: &MouseDownEvent, window, _| window.zoom_window()),
                    )
                }))
                .child(
                    window_control_button("window-close", "×", t, true).on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|_, _: &MouseDownEvent, window, _| window.remove_window()),
                    ),
                ),
            )
    }

    /// The tabs and the + button; the title bar places them.
    fn render_tabbar(&self, cx: &mut Context<Self>) -> Div {
        let t = ui(cx);
        let project = self.project();
        let tabs = project.tabs.iter().enumerate().map(|(ix, tab)| {
            let active = ix == project.active;
            div()
                .id(("tab", tab.number))
                .flex()
                .items_center()
                .gap_2()
                .pl_3()
                .pr_1()
                .py_1()
                .rounded_sm()
                .text_size(px(13.))
                .bg(rgb(if active { t.element } else { t.panel }))
                .text_color(rgb(if active { t.text } else { t.muted }))
                .hover(|el| el.bg(rgb(t.element)))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                        this.activate_tab(ix, window, cx)
                    }),
                )
                .children(attention_dot(tabs_attention([tab], cx), t))
                .child(format!("Tab {}", tab.number))
                .child(
                    div()
                        .id(("close-tab", tab.number))
                        .px_1()
                        .rounded_sm()
                        .hover(|el| el.bg(rgb(t.border)).text_color(rgb(t.error)))
                        .child("×")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                                // Don't let the tab underneath activate itself as well.
                                cx.stop_propagation();
                                this.close_tab(this.active, ix, window, cx);
                            }),
                        ),
                )
        });

        div()
            .flex_none()
            .flex()
            .items_center()
            .gap_1()
            .children(tabs)
            .child(
                div()
                    .id("new-tab")
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .text_size(px(13.))
                    .text_color(rgb(t.muted))
                    .hover(|el| el.bg(rgb(t.element)).text_color(rgb(t.text)))
                    .child("+")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseDownEvent, window, cx| {
                            this.open_tab(window, cx)
                        }),
                    ),
            )
    }

    /// Banner listing config problems; nothing when the config loaded cleanly.
    fn render_config_warnings(&self, cx: &mut Context<Self>) -> Option<Div> {
        let t = ui(cx);
        let config = cx.global::<Config>();
        if config.warnings.is_empty() && config.theme_warnings.is_empty() && self.state_warnings.is_empty() {
            return None;
        }
        let path = crate::config::path().map(|p| p.display().to_string()).unwrap_or_default();
        let config_lines = config.warnings.iter().map(|w| format!("{path}: {w}"));
        let lines: Vec<String> = config_lines
            .chain(config.theme_warnings.iter().cloned())
            .chain(self.state_warnings.iter().cloned())
            .collect();
        Some(
            div()
                .flex_none()
                .flex()
                .gap_2()
                .px_3()
                .py_2()
                .bg(rgb(t.panel))
                .border_b_1()
                .border_color(rgb(t.warning))
                .text_size(px(12.))
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .child(div().text_color(rgb(t.warning)).child("Helterm found problems:"))
                        .children(lines.into_iter().map(|w| div().text_color(rgb(t.text)).child(format!("• {w}")))),
                )
                .child(
                    div()
                        .id("dismiss-config-warnings")
                        .flex_none()
                        .px_1()
                        .rounded_sm()
                        .text_color(rgb(t.muted))
                        .hover(|el| el.bg(rgb(t.element)).text_color(rgb(t.text)))
                        .child("×")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _: &MouseDownEvent, _, cx| {
                                this.config_warnings_dismissed = true;
                                cx.notify();
                            }),
                        ),
                ),
        )
    }

    /// The active workspace: its tab bar (once there are 2+ tabs), containers
    /// and floating terminal.
    fn render_active_tab(&self, cx: &mut Context<Self>) -> Div {
        let t = ui(cx);
        let explorer_left = cx.global::<Config>().explorer_left;
        let tab = self.tab();
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    // Outer padding: panes sit like cards on a slightly darker backdrop.
                    .p(px(PANE_GAP))
                    .bg(rgb(t.panel))
                    .when_some(self.manage.as_ref(), |el, manage| {
                        el.track_focus(&manage.focus_handle)
                            .key_context("ManageMode")
                            .on_key_down(cx.listener(Self::manage_key))
                    })
                    .child(match (&tab.root, tab.maximized) {
                        (None, _) => self.render_empty_tab(cx),
                        (Some(root), maximized) => {
                            match maximized.and_then(|id| root.find_leaf(id.as_u64())) {
                                Some(leaf) => self.render_pane(tab, leaf, t, explorer_left, true),
                                None => self.render_layout(tab, root, t, explorer_left),
                            }
                        }
                    })
                    .when_some(tab.visible_float(), |el, floating| {
                        el.child(
                            div()
                                .id("floating")
                                .absolute()
                                .top(relative(0.1))
                                .left(relative(0.1))
                                .w(relative(0.8))
                                .h(relative(0.8))
                                .flex()
                                .rounded_md()
                                .border_2()
                                .border_color(rgb(t.accent))
                                .shadow_lg()
                                // Clicks must not fall through to the tiles underneath.
                                .occlude()
                                .child(self.render_pane(tab, &floating.terminal, t, explorer_left, false)),
                        )
                    })
                    .when_some(self.manage.as_ref(), |el, manage| el.child(manage_pill(manage.mode, t))),
            )
    }

    /// No workspace open (first start, or all closed).
    fn render_no_workspaces(&self, cx: &mut Context<Self>) -> Div {
        let t = ui(cx);
        let label = match cx.global::<Config>().key_label("new_workspace") {
            Some(key) => format!("+ New workspace  {key}"),
            None => "+ New workspace".to_owned(),
        };
        div()
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_3()
            .track_focus(&self.empty_focus)
            .child(div().text_size(px(15.)).text_color(rgb(t.muted)).child("No workspaces open"))
            .child(
                div().text_size(px(13.)).child(modal_button("start-workspace", label, true, t).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseDownEvent, window, cx| this.open_new_workspace_modal(window, cx)),
                )),
            )
    }

    /// Empty tab: let the user pick what to start with.
    fn render_empty_tab(&self, cx: &mut Context<Self>) -> Div {
        let t = ui(cx);
        let config = cx.global::<Config>();
        let with_key = |label: &str, action: &str| match config.key_label(action) {
            Some(key) => format!("{label}  {key}"),
            None => label.to_owned(),
        };
        div()
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_3()
            .track_focus(&self.empty_focus)
            .child(
                div()
                    .text_size(px(15.))
                    .text_color(rgb(t.muted))
                    .child(format!("{}: start with", self.project().name())),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .text_size(px(13.))
                    .child(modal_button("start-terminal", with_key("Terminal", "new_terminal"), false, t).on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseDownEvent, window, cx| {
                            this.start_in_project(TerminalKind::Terminal, window, cx)
                        }),
                    ))
                    .child(modal_button("start-editor", with_key("Editor", "new_editor"), false, t).on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseDownEvent, window, cx| {
                            this.start_in_project(TerminalKind::Editor, window, cx)
                        }),
                    ))
                    .child(modal_button("start-agent", with_key("Agent", "new_agent"), false, t).on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseDownEvent, window, cx| this.start_agent(window, cx)),
                    )),
            )
    }

    fn render_pane(
        &self,
        tab: &Tab,
        terminal: &Entity<TerminalView>,
        t: UiColors,
        explorer_left: bool,
        cached: bool,
    ) -> Div {
        // Cached: a pane only redraws when it notifies (or on focus / theme
        // changes, which refresh the whole window), not when a neighbour does.
        // The float passes false: replaying recorded paint inside the absolute
        // overlay is implicated in its flicker, and one pane is cheap to draw.
        let mut pane = AnyView::from(terminal.clone());
        if cached {
            pane = pane.cached(StyleRefinement::default().flex_1().min_w_0().min_h_0());
        }
        // No gap: the explorer is joined to its editor's edge.
        let mut el = div().relative().flex().flex_1().min_w_0().min_h_0().child(pane);
        if explorer_left {
            el = el.flex_row_reverse();
        }
        if let Some(explorer) = tab.explorers.get(&terminal.entity_id()) {
            el = el.child(
                AnyView::from(explorer.clone())
                    .cached(StyleRefinement::default().flex_none().w(px(crate::explorer::WIDTH))),
            );
        }
        let selected = self.manage.as_ref().is_some_and(|m| m.selected == terminal.entity_id());
        if selected {
            // Light tint so the terminal underneath stays readable.
            let accent: Hsla = rgb(t.accent).into();
            el = el.child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .rounded_md()
                    .bg(Hsla { a: 0.15, ..accent })
                    .border_2()
                    .border_color(accent),
            );
        }
        el
    }

    /// Main on the left, the stack on the right; each slot a row of panes.
    fn render_layout(&self, tab: &Tab, layout: &Layout<Entity<TerminalView>>, t: UiColors, explorer_left: bool) -> Div {
        let box_ = || div().flex_1().min_w_0().min_h_0().flex().gap(px(PANE_GAP));
        let row = |panes: &[Entity<TerminalView>]| {
            box_().flex_row().children(panes.iter().map(|p| self.render_pane(tab, p, t, explorer_left, true)))
        };
        let (main, stack) = layout.slots.split_first().expect("layout is never empty");
        if stack.is_empty() {
            return row(&main.panes);
        }
        // Flex basis 0, grow by share: the children split the space by ratio / weight.
        let stack = box_().flex_col().children(stack.iter().map(|slot| grow(row(&slot.panes), slot.weight)));
        box_()
            .flex_row()
            .child(grow(row(&main.panes), layout.main_ratio))
            .child(grow(stack, 1. - layout.main_ratio))
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let stale = self.manage.as_ref().is_some_and(|m| self.projects.is_empty() || !self.is_tiled(m.selected));
        if stale {
            self.manage = None;
            self.focus_active_tab(window, cx);
        }
        // Focus and window activation changes redraw the window, so this sees them all.
        let active = window.is_window_active();
        for terminal in self.projects.iter().flat_map(|p| &p.tabs).flat_map(tab_terminals) {
            let focused = active && terminal.read(cx).focus_handle(cx).is_focused(window);
            terminal.update(cx, |terminal, _| terminal.report_focus(focused));
        }
        let title = self.title_text();
        if title != self.window_title {
            window.set_window_title(&title);
            self.window_title = title;
        }
        // Every layout, tab or focus change ends in a redraw: save then, if changed.
        self.save(window, cx);
        // TODO remove once the float flicker is diagnosed: if these stream
        // while nothing else logs, frames come from gpui refreshes (mouse /
        // focus), not from app notifications.
        {
            static LAST_LOG: AtomicU64 = AtomicU64::new(0);
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64);
            let float_showing = self
                .projects
                .get(self.active)
                .and_then(|p| p.tabs.get(p.active))
                .is_some_and(|t| t.visible_float().is_some());
            if float_showing && now.saturating_sub(LAST_LOG.swap(now, Ordering::Relaxed)) >= 500 {
                eprintln!("helterm-log: frame while float visible");
            }
        }
        let t = ui(cx);
        div()
            .relative()
            .size_full()
            .flex()
            .flex_row()
            .bg(rgb(t.background))
            .text_color(rgb(t.text))
            .font_family(cx.global::<Config>().font_family.clone())
            // Workspace-level actions work even with no workspace open.
            .on_action(cx.listener(Self::toggle_workspaces))
            .on_modifiers_changed(cx.listener(Self::switcher_modifiers))
            .on_action(cx.listener(Self::toggle_manage))
            .on_action(cx.listener(Self::close_workspace))
            .on_action(cx.listener(Self::new_workspace))
            .on_action(cx.listener(Self::temp_workspace))
            .on_action(cx.listener(Self::next_workspace))
            .on_action(cx.listener(Self::prev_workspace))
            .when(!self.projects.is_empty(), |el| {
                el.on_action(cx.listener(Self::new_terminal_action))
                    .on_action(cx.listener(Self::split_side))
                    .on_action(cx.listener(Self::new_editor))
                    .on_action(cx.listener(Self::new_agent))
                    .on_action(cx.listener(Self::close_focused))
                    .on_action(cx.listener(Self::focus_left))
                    .on_action(cx.listener(Self::focus_right))
                    .on_action(cx.listener(Self::focus_up))
                    .on_action(cx.listener(Self::focus_down))
                    .on_action(cx.listener(Self::toggle_explorer))
                    .on_action(cx.listener(Self::new_tab))
                    .on_action(cx.listener(Self::next_tab))
                    .on_action(cx.listener(Self::prev_tab))
                    .on_action(cx.listener(Self::toggle_maximize))
                    .on_action(cx.listener(Self::toggle_floating))
                    .on_action(cx.listener(Self::run_floating_command))
                    .on_action(cx.listener(Self::float_focused))
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(self.render_titlebar(window, cx))
                    .when(!self.config_warnings_dismissed, |el| el.children(self.render_config_warnings(cx)))
                    .child(match self.projects.is_empty() {
                        true => self.render_no_workspaces(cx),
                        false => self.render_active_tab(cx),
                    }),
            )
            .when_some(self.switcher.as_ref(), |el, switcher| el.child(self.render_switcher(switcher, cx)))
            .when_some(self.new_workspace.as_ref(), |el, modal| {
                el.child(self.render_new_workspace_modal(modal, cx))
            })
            .when_some(self.confirm_close.as_ref(), |el, modal| {
                el.child(self.render_confirm_close(modal, cx))
            })
            .when_some(self.project_picker.as_ref(), |el, picker| {
                el.child(self.render_project_picker(picker, cx))
            })
    }
}

/// Give a flex child `share` of its parent's free space.
fn grow(mut el: Div, share: f32) -> Div {
    el.style().flex_grow = Some(share);
    el
}

/// A window button of the client-side title bar; the caller attaches the action.
/// `danger` paints the hover red, for the close button.
fn window_control_button(id: &'static str, glyph: &'static str, t: UiColors, danger: bool) -> Stateful<Div> {
    div()
        .id(id)
        .px_2()
        .py_1()
        .rounded_sm()
        .text_size(px(13.))
        .text_color(rgb(t.text))
        .hover(move |el| {
            if danger {
                el.bg(rgb(t.border)).text_color(rgb(t.error))
            } else {
                el.bg(rgb(t.element)).text_color(rgb(t.text))
            }
        })
        .child(glyph)
}

/// The pill showing which management mode is active and its keys.
fn manage_pill(mode: ManageMode, t: UiColors) -> Div {
    let text = match mode {
        ManageMode::Select => "MANAGE  ·  hjkl select  ·  p to main  ·  r resize  ·  m move  ·  z zoom  ·  esc exit",
        ManageMode::Resize => "RESIZE  ·  h/l main width  ·  j/k stack height  ·  esc back",
        ManageMode::Move => "MOVE  ·  hjkl swap  ·  esc back",
    };
    div()
        .absolute()
        .top(px(PANE_GAP + 6.))
        .left_0()
        .right_0()
        .flex()
        .justify_center()
        .child(
            div()
                .px_3()
                .py_1()
                .rounded_full()
                .bg(rgb(t.accent))
                .text_color(rgb(t.background))
                .text_size(px(12.))
                .shadow_lg()
                .child(text),
        )
}

/// Dimmed full-window backdrop that owns focus while a dialog is open.
fn modal_overlay(id: &'static str, focus_handle: &FocusHandle) -> Stateful<Div> {
    div()
        .id(id)
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .bg(hsla(0., 0., 0., 0.5))
        // Keep clicks and keys away from the terminals underneath.
        .occlude()
        .track_focus(focus_handle)
        // A click on a button that closes the dialog moves focus elsewhere; without
        // this, gpui's focus-on-click would then hand it back to the closed dialog.
        .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
}

fn modal_panel(title: impl Into<SharedString>, title_size: f32, t: UiColors) -> Div {
    div()
        .w(px(460.))
        .flex()
        .flex_col()
        .gap_3()
        .p_4()
        .rounded_lg()
        .bg(rgb(t.background))
        .border_1()
        .border_color(rgb(t.border))
        .text_size(px(13.))
        .child(div().text_size(px(title_size)).text_color(rgb(t.accent)).child(title.into()))
}

/// Dot on a tab or workspace with a container waiting to be looked at.
fn attention_dot(attention: Option<Attention>, t: UiColors) -> Option<Div> {
    let color = match attention? {
        Attention::Done => t.success,
        Attention::Input => t.warning,
    };
    Some(div().flex_none().size(px(7.)).rounded_full().bg(rgb(color)))
}

fn modal_button(id: &'static str, label: impl Into<SharedString>, primary: bool, t: UiColors) -> Stateful<Div> {
    div()
        .id(id)
        .px_3()
        .py_1()
        .rounded_sm()
        .bg(rgb(if primary { t.accent } else { t.element }))
        .text_color(rgb(if primary { t.sidebar } else { t.text }))
        .hover(|el| el.opacity(0.85))
        .child(label.into())
}

#[cfg(test)]
mod tests {
    use super::{Project, Saved, SavedPane, SavedTab, SavedWorkspace, active_after_close, categories, display_order, load_saved, next_dup, return_after_close, sub_projects, write_saved};
    use crate::container::{Layout, Slot};
    use std::path::PathBuf;

    fn pane(editor: bool, explorer: bool) -> SavedPane {
        SavedPane { editor, explorer, agent: false, cwd: None }
    }

    #[test]
    fn saved_state_round_trips_with_layouts() {
        let dir = std::env::temp_dir().join(format!("helterm_state_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("helterm").join("workspaces.toml");

        assert_eq!(load_saved(&path).unwrap(), Saved::default()); // first start
        let layout = Layout {
            main_ratio: 0.65,
            slots: vec![
                Slot { panes: vec![pane(true, true), pane(false, false)], weight: 1. },
                Slot { panes: vec![SavedPane { editor: false, explorer: false, agent: true, cwd: Some("/home/u/a/api".into()) }], weight: 0.3 },
                Slot { panes: vec![pane(true, false)], weight: 1. },
            ],
        };
        let saved = Saved {
            active: 1,
            workspace: vec![
                SavedWorkspace { path: "/home/u/b".into(), category: None, monorepo: false, active_tab: 0, tab: vec![] },
                SavedWorkspace {
                    path: "/home/u/a".into(),
                    category: Some("work".into()),
                    monorepo: true,
                    active_tab: 1,
                    tab: vec![
                        SavedTab { focus: 2, layout: Some(layout) },
                        SavedTab { focus: 0, layout: None }, // empty tab
                    ],
                },
            ],
        };
        write_saved(&path, &saved).unwrap();
        assert_eq!(load_saved(&path).unwrap(), saved);
        write_saved(&path, &Saved::default()).unwrap(); // all closed
        assert_eq!(load_saved(&path).unwrap(), Saved::default());

        std::fs::write(&path, "[[workspace]\npath = ").unwrap();
        assert!(load_saved(&path).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn old_state_files_with_only_paths_still_load() {
        let saved: Saved = toml::from_str("[[workspace]]\npath = \"/home/u/b\"\n\n[[workspace]]\npath = \"/home/u\"").unwrap();
        assert_eq!(saved.active, 0);
        let paths: Vec<PathBuf> = saved.workspace.iter().map(|w| w.path.clone()).collect();
        assert_eq!(paths, vec![PathBuf::from("/home/u/b"), PathBuf::from("/home/u")]);
        assert!(saved.workspace.iter().all(|w| w.tab.is_empty() && w.active_tab == 0 && !w.monorepo));
        let pane: SavedPane = toml::from_str("editor = true").unwrap();
        assert_eq!(pane.cwd, None);
    }

    #[test]
    fn monorepo_projects_are_marked_subfolders_one_level_deep() {
        let root = std::env::temp_dir().join(format!("helterm_mono_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (dir, marker) in [("web", "package.json"), ("api", "gleam.toml"), ("docs", "README.md"), ("libs/deep", "Cargo.toml")] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
            std::fs::write(root.join(dir).join(marker), "").unwrap();
        }
        std::fs::create_dir_all(root.join("cli/.git")).unwrap();
        // docs has no marker; libs/deep is two levels down.
        assert_eq!(sub_projects(&root), vec![root.join("api"), root.join("cli"), root.join("web")]);
        assert!(sub_projects(&root.join("missing")).is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn duplicate_workspace_names_get_numbers() {
        assert_eq!(next_dup(&[]), 1); // "home"
        assert_eq!(next_dup(&[1]), 2); // "home 2"
        assert_eq!(next_dup(&[1, 2]), 3); // "home 3"
        // A closed workspace frees its number for reuse.
        assert_eq!(next_dup(&[1, 3]), 2);
        assert_eq!(next_dup(&[2]), 1);
    }

    #[test]
    fn closing_tabs_keeps_a_sensible_active_tab() {
        // Closing a tab left of the active one shifts the active index left.
        assert_eq!(active_after_close(2, 0, 3), 1);
        // Closing the active tab selects its right neighbour...
        assert_eq!(active_after_close(1, 1, 3), 1);
        // ...or the new last tab when it was the last one.
        assert_eq!(active_after_close(3, 3, 3), 2);
        // Closing a tab right of the active one leaves it alone.
        assert_eq!(active_after_close(0, 2, 3), 0);
    }

    fn project_in(category: Option<&str>, temporary: bool) -> Project {
        Project {
            base: String::new(),
            dup: 1,
            root: PathBuf::new(),
            tabs: vec![],
            active: 0,
            next_tab_number: 1,
            pending: None,
            temporary,
            category: category.map(Into::into),
            monorepo: false,
        }
    }

    #[test]
    fn switcher_groups_by_category() {
        let projects = [
            project_in(Some("work"), false),
            project_in(None, false),
            project_in(Some("personal"), false),
            project_in(Some("work"), false),
            project_in(None, false),
            project_in(None, true),
        ];
        // Uncategorized first, categories in order of first appearance, temporary last.
        assert_eq!(display_order(&projects), vec![1, 4, 0, 3, 2, 5]);
        // No categories at all: the plain list order, as before.
        let plain = [project_in(None, false), project_in(None, false), project_in(None, true)];
        assert_eq!(display_order(&plain), vec![0, 1, 2]);
        assert_eq!(display_order(&[]), Vec::<usize>::new());
        // The picker offers each category once, in the order of the headers.
        assert_eq!(categories(&projects), vec!["work", "personal"]);
        assert!(categories(&plain).is_empty());
    }

    #[test]
    fn closing_another_workspace_keeps_the_temporary_return_valid() {
        let project = |temporary| project_in(None, temporary);
        let perm = || project(false);
        let temp = || project(true);
        // The list passed in is the one without the closed workspace.
        // A workspace closed before the return target shifts it left.
        assert_eq!(return_after_close(Some(1), 0, &[perm(), temp()]), Some(0));
        // One closed after it leaves it alone.
        assert_eq!(return_after_close(Some(0), 1, &[perm(), temp()]), Some(0));
        // Closing the target itself, or the last permanent workspace, leaves
        // the index naming the temporary one: nowhere to return to.
        assert_eq!(return_after_close(Some(1), 1, &[perm(), temp()]), None);
        assert_eq!(return_after_close(Some(0), 0, &[temp()]), None);
        // Without a target there is nothing to keep valid.
        assert_eq!(return_after_close(None, 0, &[temp()]), None);
    }
}

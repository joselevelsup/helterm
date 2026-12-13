use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use alacritty_terminal::event::{Event as TermEvent, EventListener};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::index::{Column, Line, Point as GridPoint, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::{Config as TermConfig, RenderableContent, Term, TermMode};
use alacritty_terminal::vi_mode::ViMotion;
use alacritty_terminal::vte::ansi::{Color as VteColor, CursorShape, Processor, Rgb};
use gpui::{
    actions, relative, rgb, App, Bounds, ClipboardItem, Context, Element, ElementId, Entity,
    EventEmitter, FocusHandle, Focusable, Font, FontStyle, FontWeight, GlobalElementId, Hsla,
    IntoElement, KeyDownEvent, Keystroke, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Render, ScrollDelta, ScrollWheelEvent, ShapedLine, SharedString, Size,
    StrikethroughStyle, Style,
    TextRun, UnderlineStyle, Window, div, point, prelude::*, px, size,
};

actions!(terminal, [Copy, Paste, CopyMode, ZoomIn, ZoomOut, ZoomReset]);
use crate::config::{Config, TermColors};
use portable_pty::{native_pty_system, ChildKiller, CommandBuilder, MasterPty, PtySize, SlavePty};

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum TerminalKind {
    /// A plain shell.
    Terminal,
    /// The configured editor (`[editor]`) running in the PTY.
    Editor,
    /// A command like "lazygit", run through the user's shell.
    Command(String),
    /// The coding agent from `[agent] command`, run through the user's shell.
    Agent(String),
}

/// Bytes per PTY read. Large reads mean few wake-ups of the UI thread during a
/// flood of output, which is what limits throughput (Alacritty reads big too).
const PTY_READ_SIZE: usize = 64 * 1024;

/// PTY reads that may wait to be parsed: at most ~1 MiB, then the program waits.
const PTY_QUEUE_CHUNKS: usize = 16;

/// How often the screen redraws while a flood of output is being parsed.
const FLOOD_REDRAW: std::time::Duration = std::time::Duration::from_millis(50);

/// How long a flood of output may be parsed before the window gets a turn.
const FLOOD_BUDGET: std::time::Duration = std::time::Duration::from_millis(10);

/// Resolves on its second poll: the task goes to the back of the main thread's
/// queue once, so pending input and drawing run before it continues. Much
/// cheaper than a timer, which waits for the next event-loop wake-up.
struct YieldNow(bool);

impl std::future::Future for YieldNow {
    type Output = ();

    fn poll(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<()> {
        if self.0 {
            return std::task::Poll::Ready(());
        }
        self.0 = true;
        cx.waker().wake_by_ref();
        std::task::Poll::Pending
    }
}

/// Emitted once the process in the PTY has exited.
pub struct Exited;

struct Dims {
    cols: usize,
    rows: usize,
}

impl Dimensions for Dims {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

/// RGB for an xterm color index, including alacritty's named slots (256+).
fn index_rgb(i: usize, colors: &TermColors) -> u32 {
    match i {
        0..=15 => colors.ansi[i],
        16..=231 => {
            let c = i - 16;
            let step = [0u32, 95, 135, 175, 215, 255];
            step[c / 36] << 16 | step[(c / 6) % 6] << 8 | step[c % 6]
        }
        232..=255 => {
            let gray = (8 + 10 * (i - 232)) as u32;
            gray << 16 | gray << 8 | gray
        }
        257 => colors.background,
        258 => colors.cursor,
        // shortcut: dim colors reuse the normal palette, add a dim palette if it matters
        259..=266 => colors.ansi[i - 259],
        _ => colors.foreground,
    }
}

fn color_of(color: VteColor, colors: &TermColors) -> Hsla {
    match color {
        VteColor::Named(named) => rgb(index_rgb(named as usize, colors)).into(),
        VteColor::Indexed(i) => rgb(index_rgb(i as usize, colors)).into(),
        VteColor::Spec(spec) => {
            rgb((spec.r as u32) << 16 | (spec.g as u32) << 8 | spec.b as u32).into()
        }
    }
}

type PtyWriter = Arc<Mutex<Box<dyn Write + Send>>>;

/// Answers terminal queries (cursor position, device attributes, colors).
/// Programs like Helix block on these replies at startup.
#[derive(Clone)]
struct PtyListener {
    writer: PtyWriter,
    /// Shared with the view, which keeps it current when the theme changes.
    colors: Arc<Mutex<TermColors>>,
    /// The program rang the bell; the view takes it after parsing.
    bell: Arc<AtomicBool>,
}

/// Why a container wants the user to look at it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Attention {
    /// Its agent finished (Helterm's own `done` signal, or OSC 7501 going idle).
    Done,
    /// It needs input: a bell, any other notification, or Helterm's `input` signal.
    Input,
}

/// Desktop notifications, which alacritty ignores: OSC 9 (iTerm2's, sent by
/// Codex and Claude Code) and OSC 777 (urxvt's). Helterm's own signal is
/// `OSC 777 ; notify ; helterm ; done|input`; OpenCode's is OSC 7501 agent
/// status. Fed byte by byte, so sequences
/// split across reads are seen.
#[derive(Default)]
struct NotifyWatch {
    /// Inside `ESC ]`: the text so far.
    osc: Option<Vec<u8>>,
    /// The last byte was ESC.
    esc: bool,
    /// The program's window title (OSC 0 / 2).
    window_title: String,
    /// OSC 7501 sessions seen working or blocked, by id: their latest title.
    agent_titles: std::collections::HashMap<String, String>,
}

impl NotifyWatch {
    /// OSC 7501 agent status (OpenCode). Every OpenCode window in a folder
    /// reports every session there (its tabs are shared per folder), so only
    /// the session this window shows counts: the one in its title.
    /// shortcut: a session finishing in a background OpenCode tab is missed,
    /// tell sessions apart some other way if OpenCode ever says which window owns one.
    fn agent_status(&mut self, fields: &str) -> Option<Attention> {
        use base64::Engine;
        let field = |key: &str| fields.split(':').find_map(|f| f.strip_prefix(key)?.strip_prefix('='));
        // No id: the overall state of all sessions, other windows' included.
        let id = field("id")?;
        if let Some(title) = field("title").and_then(|t| base64::engine::general_purpose::STANDARD.decode(t).ok()) {
            self.agent_titles.insert(id.to_owned(), String::from_utf8_lossy(&title).into_owned());
        }
        let state = field("state")?;
        let title = match state {
            // Stopped working and not waiting on anything: done.
            "clear" => self.agent_titles.remove(id)?,
            _ => self.agent_titles.get(id)?.clone(),
        };
        if !title_shows(&self.window_title, &title) {
            return None;
        }
        match state {
            "blocked" | "error" => Some(Attention::Input),
            "clear" | "done" => Some(Attention::Done),
            _ => None,
        }
    }

    fn push(&mut self, b: u8) -> Option<Attention> {
        let after_esc = std::mem::replace(&mut self.esc, b == 0x1b);
        let Some(text) = self.osc.as_mut() else {
            if after_esc && b == b']' {
                self.osc = Some(vec![]);
            }
            return None;
        };
        // Ends with BEL or ESC \ (any ESC ends it, like in alacritty).
        if b == 0x07 || b == 0x1b {
            let text = self.osc.take().unwrap();
            let text = String::from_utf8_lossy(&text);
            if let Some(title) = text.strip_prefix("0;").or_else(|| text.strip_prefix("2;")) {
                self.window_title = title.to_owned();
                return None;
            }
            if let Some(fields) = text.strip_prefix("7501;") {
                return self.agent_status(fields);
            }
            return notify_attention(&text);
        }
        if text.len() >= 1024 {
            self.osc = None; // too long for a notification: some other OSC
        } else {
            text.push(b);
        }
        None
    }
}

/// OpenCode's window title shows this session: `OC | <title>`, past 40
/// characters cut to 37 and `…`.
fn title_shows(window: &str, session: &str) -> bool {
    let Some(shown) = window.strip_prefix("OC | ") else {
        return false;
    };
    match shown.strip_suffix('…') {
        Some(cut) => session.starts_with(cut),
        None => shown == session,
    }
}

/// What an OSC's text (without `ESC ]`) asks for, if it is a notification.
fn notify_attention(text: &str) -> Option<Attention> {
    if let Some(rest) = text.strip_prefix("777;notify;") {
        return Some(match rest {
            "helterm;done" => Attention::Done,
            _ => Attention::Input,
        });
    }
    let body = text.strip_prefix("9;")?;
    // ConEmu's OSC 9;<number>;... (progress bars, cwd) are not notifications.
    let first = body.split(';').next().unwrap_or_default();
    if !first.is_empty() && first.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(Attention::Input)
}

/// Mode 2031 sequences (light / dark mode), which alacritty ignores: Helix asks
/// with `CSI ? 996 n` and turns on change reports with `CSI ? 2031 h`.
#[derive(Debug, PartialEq)]
enum ThemeSeq {
    Query,
    Subscribe,
    Unsubscribe,
}

/// The last 8 bytes from the program, so sequences split across reads are seen.
#[derive(Default)]
struct ThemeSeqWatch(u64);

impl ThemeSeqWatch {
    fn push(&mut self, b: u8) -> Option<ThemeSeq> {
        self.0 = self.0 << 8 | b as u64;
        let ends_with = |seq: &[u8]| {
            let value = seq.iter().fold(0u64, |v, b| v << 8 | *b as u64);
            self.0 & (u64::MAX >> (64 - 8 * seq.len())) == value
        };
        match b {
            b'n' if ends_with(b"\x1b[?996n") => Some(ThemeSeq::Query),
            b'h' if ends_with(b"\x1b[?2031h") => Some(ThemeSeq::Subscribe),
            b'l' if ends_with(b"\x1b[?2031l") => Some(ThemeSeq::Unsubscribe),
            _ => None,
        }
    }
}

fn theme_report(dark: bool) -> &'static [u8] {
    if dark { b"\x1b[?997;1n" } else { b"\x1b[?997;2n" }
}

impl EventListener for PtyListener {
    fn send_event(&self, event: TermEvent) {
        let reply = match event {
            TermEvent::PtyWrite(text) => text,
            TermEvent::ColorRequest(index, format) => {
                let c = index_rgb(index, &self.colors.lock().unwrap());
                format(Rgb {
                    r: (c >> 16) as u8,
                    g: (c >> 8) as u8,
                    b: c as u8,
                })
            }
            TermEvent::Bell => {
                self.bell.store(true, Ordering::Relaxed);
                return;
            }
            _ => return,
        };
        let _ = self.writer.lock().unwrap().write_all(reply.as_bytes());
    }
}

pub struct TerminalView {
    pub kind: TerminalKind,
    /// A file explorer is attached: square off that side to join it.
    pub explorer_open: bool,
    focus_handle: FocusHandle,
    term: Term<PtyListener>,
    writer: PtyWriter,
    master: Box<dyn MasterPty + Send>,
    /// The program, until `start` runs it.
    unstarted: Option<(Box<dyn SlavePty + Send>, CommandBuilder)>,
    /// `None` until started.
    killer: Option<Box<dyn ChildKiller + Send + Sync>>,
    exited: Arc<AtomicBool>,
    parser: Processor,
    cols: usize,
    rows: usize,
    /// Where the grid was last painted, to map mouse positions to cells.
    grid_origin: gpui::Point<Pixels>,
    cell_size: Size<Pixels>,
    /// A mouse-drag selection is in progress.
    selecting: bool,
    /// Button whose press went to the program, until its release does too.
    mouse_button: Option<u32>,
    /// Cell of the last mouse report, so motion is only reported per cell.
    mouse_cell: Option<(usize, usize)>,
    /// Fraction of a line left over from smooth (touchpad) scrolling.
    scroll_remainder: f32,
    copy_mode: CopyModeState,
    /// Points added to the configured font size (Alt++ / Alt+-), per pane.
    zoom: f32,
    colors: Arc<Mutex<TermColors>>,
    theme_seqs: ThemeSeqWatch,
    notify_seqs: NotifyWatch,
    bell: Arc<AtomicBool>,
    /// The program signalled; cleared once the user looks (focus, window active).
    pub attention: Option<Attention>,
    /// The program asked to hear about light / dark changes (mode 2031).
    theme_reports: bool,
    dark: bool,
    /// Focus as last reported to the program (mode 1004); programs assume focused.
    reported_focus: bool,
}

impl EventEmitter<Exited> for TerminalView {}

/// Emitted when `attention` changes: set by the program, or cleared once seen.
pub struct AttentionChanged;

impl EventEmitter<AttentionChanged> for TerminalView {}

/// The focus in/out report to send, if the program wants one and focus changed.
fn focus_report(mode: TermMode, reported: bool, focused: bool) -> Option<&'static [u8]> {
    if !mode.contains(TermMode::FOCUS_IN_OUT) || reported == focused {
        return None;
    }
    Some(if focused { b"\x1b[I" } else { b"\x1b[O" })
}

/// Cell under a position measured from the grid's top-left corner, plus which
/// half of the cell it is on. Positions outside the grid clamp to its edges.
fn cell_at(x: f32, y: f32, cell: (f32, f32), grid: (usize, usize)) -> (usize, usize, Side) {
    let (col, row) = (x.max(0.) / cell.0, y.max(0.) / cell.1);
    let (cols, rows) = grid;
    let column = (col as usize).min(cols.saturating_sub(1));
    let side = if col as usize >= cols || col.fract() >= 0.5 { Side::Right } else { Side::Left };
    (column, (row as usize).min(rows.saturating_sub(1)), side)
}

/// What a key did in copy mode.
#[derive(Debug, PartialEq)]
enum CopyModeKey {
    Handled,
    /// Copy this text and leave copy mode.
    Yank(String),
    Exit,
    Ignored,
}

/// Copy mode's own state on top of alacritty's vi mode.
#[derive(Default)]
struct CopyModeState {
    /// Helix select mode (`v`): movement extends the selection.
    extend: bool,
    /// `g` was pressed; the next key picks the goto target.
    pending_goto: bool,
}

enum Move {
    Motion(ViMotion),
    Top,
    Bottom,
}

/// Move the copy-mode cursor the Helix way: in normal mode a move drops the
/// selection, in select mode it extends it (anchored where the cursor was).
fn apply_move<T: EventListener>(term: &mut Term<T>, state: &CopyModeState, mv: Move) {
    if !state.extend {
        term.selection = None;
    } else if term.selection.is_none() {
        let mut selection = Selection::new(SelectionType::Simple, term.vi_mode_cursor.point, Side::Left);
        // An empty selection would not grow as the cursor moves.
        selection.include_all();
        term.selection = Some(selection);
    }
    match mv {
        Move::Motion(motion) => {
            term.vi_motion(motion);
            let point = term.vi_mode_cursor.point;
            // The view follows the cursor into the scrollback.
            term.scroll_to_point(point);
        }
        Move::Top => term.vi_goto_point(GridPoint::new(term.topmost_line(), Column(0))),
        Move::Bottom => term.vi_goto_point(GridPoint::new(term.bottommost_line(), Column(0))),
    }
}

/// Helix-style copy mode: keys move a cursor through the scrollback, `x`/`v`
/// select, `y` copies.
fn copy_mode_key<T: EventListener>(term: &mut Term<T>, state: &mut CopyModeState, ks: &Keystroke) -> CopyModeKey {
    let ctrl = ks.modifiers.control;
    // Prefer the typed character ("W", "%"); fall back to the key name.
    let key = match ks.key_char.as_deref() {
        Some(typed) if !ctrl => typed.to_owned(),
        _ if ks.modifiers.shift && ks.key.chars().count() == 1 => ks.key.to_uppercase(),
        _ => ks.key.clone(),
    };
    let key = key.as_str();

    if std::mem::take(&mut state.pending_goto) {
        let mv = match key {
            "g" => Move::Top,
            "e" => Move::Bottom,
            "h" => Move::Motion(ViMotion::First),
            "l" => Move::Motion(ViMotion::Last),
            "s" => Move::Motion(ViMotion::FirstOccupied),
            "t" => Move::Motion(ViMotion::High),
            "c" => Move::Motion(ViMotion::Middle),
            "b" => Move::Motion(ViMotion::Low),
            _ => return CopyModeKey::Handled, // unknown goto: cancel, like Helix
        };
        apply_move(term, state, mv);
        return CopyModeKey::Handled;
    }

    let motion = match (ctrl, key) {
        (false, "j" | "down") => Some(ViMotion::Down),
        (false, "k" | "up") => Some(ViMotion::Up),
        (false, "h" | "left") => Some(ViMotion::Left),
        (false, "l" | "right") => Some(ViMotion::Right),
        (false, "w") => Some(ViMotion::SemanticRight),
        (false, "b") => Some(ViMotion::SemanticLeft),
        (false, "e") => Some(ViMotion::SemanticRightEnd),
        (false, "W") => Some(ViMotion::WordRight),
        (false, "B") => Some(ViMotion::WordLeft),
        (false, "E") => Some(ViMotion::WordRightEnd),
        (false, "home") => Some(ViMotion::First),
        (false, "end") => Some(ViMotion::Last),
        _ => None,
    };
    if let Some(motion) = motion {
        apply_move(term, state, Move::Motion(motion));
        return CopyModeKey::Handled;
    }

    let half_page = (term.screen_lines() / 2).max(1) as i32;
    let scroll = match (ctrl, key) {
        (true, "u") => Some(Scroll::Delta(half_page)),
        (true, "d") => Some(Scroll::Delta(-half_page)),
        (true, "b") | (false, "pageup") => Some(Scroll::PageUp),
        (true, "f") | (false, "pagedown") => Some(Scroll::PageDown),
        (true, "y") => Some(Scroll::Delta(1)),
        (true, "e") => Some(Scroll::Delta(-1)),
        _ => None,
    };
    if let Some(scroll) = scroll {
        // Keeps the cursor inside the view.
        term.scroll_display(scroll);
        return CopyModeKey::Handled;
    }

    match (ctrl, key) {
        (false, "g") => state.pending_goto = true,
        (false, "x") => {
            if term.selection.as_ref().is_some_and(|s| s.ty == SelectionType::Lines) {
                // Already on whole lines: grow by one more, like Helix.
                term.vi_motion(ViMotion::Down);
                let point = term.vi_mode_cursor.point;
                term.scroll_to_point(point);
            } else {
                let mut selection = Selection::new(SelectionType::Lines, term.vi_mode_cursor.point, Side::Left);
                selection.include_all();
                term.selection = Some(selection);
            }
        }
        (false, "v") => state.extend = !state.extend,
        (false, "%") => {
            let mut all = Selection::new(SelectionType::Lines, GridPoint::new(term.topmost_line(), Column(0)), Side::Left);
            all.update(GridPoint::new(term.bottommost_line(), term.last_column()), Side::Right);
            term.selection = Some(all);
        }
        (false, ";") => term.selection = None,
        (false, "y") => match term.selection_to_string().filter(|text| !text.is_empty()) {
            Some(text) => return CopyModeKey::Yank(text),
            None => {} // nothing selected: stay, so a stray y doesn't drop you out
        },
        (false, "escape") | (true, "c") => {
            // Like Helix: first Esc leaves select mode / drops the selection.
            if state.extend || term.selection.is_some() {
                state.extend = false;
                term.selection = None;
            } else {
                return CopyModeKey::Exit;
            }
        }
        _ => return CopyModeKey::Ignored,
    }
    CopyModeKey::Handled
}

/// What a mouse-wheel step does.
#[derive(Debug, PartialEq)]
enum Wheel {
    /// Move our own view through the scrollback.
    ScrollHistory,
    /// Send these bytes to the program (may be empty: nothing to do).
    Send(Vec<u8>),
}

/// Mouse report for a program that turned on mouse reporting: `button` is 0-2
/// (left / middle / right), 3 (none), +32 for motion, 64/65 for the wheel, at
/// viewport cell (`column`, `row`). Empty if the cell is too far for the encoding.
fn mouse_report(mode: TermMode, button: u32, pressed: bool, column: usize, row: usize, mods: &gpui::Modifiers) -> Vec<u8> {
    let button = button + 4 * mods.shift as u32 + 8 * mods.alt as u32 + 16 * mods.control as u32;
    if mode.contains(TermMode::SGR_MOUSE) {
        let end = if pressed { 'M' } else { 'm' };
        return format!("\x1b[<{button};{};{}{end}", column + 1, row + 1).into_bytes();
    }
    // Legacy encoding can't say which button was released: releases are button 3.
    let button = if pressed { button } else { 3 | (button & !3) };
    // Each value offset by 32; UTF-8 mode widens the range.
    let encode = |value: usize| -> Option<Vec<u8>> {
        let value = 32 + 1 + value;
        if mode.contains(TermMode::UTF8_MOUSE) {
            char::from_u32(value as u32).map(|c| c.to_string().into_bytes())
        } else {
            u8::try_from(value).ok().map(|b| vec![b])
        }
    };
    match (encode(column), encode(row)) {
        (Some(col), Some(row)) => [b"\x1b[M".to_vec(), vec![32 + button as u8], col, row].concat(),
        _ => vec![], // too far right/down for this encoding
    }
}

/// Mouse button number in reports.
fn button_code(button: MouseButton) -> Option<u32> {
    match button {
        MouseButton::Left => Some(0),
        MouseButton::Middle => Some(1),
        MouseButton::Right => Some(2),
        _ => None,
    }
}

/// Decide what `lines` wheel steps (positive = up) at viewport cell
/// (`column`, `row`) mean for the program, like Alacritty does.
fn wheel_input(mode: TermMode, lines: i32, column: usize, row: usize, mods: &gpui::Modifiers) -> Wheel {
    let steps = lines.unsigned_abs() as usize;
    if mode.contains(TermMode::VI) {
        return Wheel::ScrollHistory; // copy mode scrolls our own view
    }
    if mode.intersects(TermMode::MOUSE_MODE) {
        // The program handles the mouse itself (Pi, Helix, htop...): report
        // wheel buttons 64 (up) / 65 (down).
        let button = if lines > 0 { 64 } else { 65 };
        return Wheel::Send(mouse_report(mode, button, true, column, row, mods).repeat(steps));
    }
    if mode.contains(TermMode::ALT_SCREEN) {
        // Full screen without mouse support (less, man): arrow keys, if allowed.
        if !mode.contains(TermMode::ALTERNATE_SCROLL) {
            return Wheel::Send(vec![]);
        }
        let arrow: &[u8] = if lines > 0 { b"\x1b[A" } else { b"\x1b[B" };
        return Wheel::Send(arrow.repeat(steps));
    }
    Wheel::ScrollHistory
}

/// Bytes a paste sends to the program.
fn paste_bytes(text: &str, bracketed: bool) -> Vec<u8> {
    if bracketed {
        // Drop ESC so pasted text can't end the paste early and run as commands.
        format!("\x1b[200~{}\x1b[201~", text.replace('\x1b', "")).into_bytes()
    } else {
        // Without bracketed paste, newlines are typed as Enter, like other terminals.
        text.replace("\r\n", "\r").replace('\n', "\r").into_bytes()
    }
}

impl TerminalView {
    pub fn new(kind: TerminalKind, cwd: PathBuf, cx: &mut Context<Self>) -> Self {
        let pty = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("failed to open pty");

        // A login + interactive shell loads the user's PATH (Homebrew,
        // ~/.local/bin, ...), version managers (mise, asdf: Helix needs them to
        // find LSPs like `gleam lsp`) and aliases, and handles pipes and arguments.
        let through_shell = |command: &str| {
            let mut cmd = CommandBuilder::new(CommandBuilder::new_default_prog().get_shell());
            cmd.args(["-l", "-i", "-c", command]);
            cmd
        };
        let mut cmd = match &kind {
            TerminalKind::Editor => through_shell("hx"),
            TerminalKind::Terminal => CommandBuilder::new_default_prog(),
            TerminalKind::Command(command) | TerminalKind::Agent(command) => through_shell(command),
        };
        cmd.env("TERM", "xterm-256color");
        // Lets agent hooks and scripts know they can signal Helterm.
        cmd.env("HELTERM", "1");
        cmd.env("COLORTERM", "truecolor");
        cmd.cwd(&cwd);

        let writer: PtyWriter = Arc::new(Mutex::new(pty.master.take_writer().expect("pty writer")));
        let colors = Arc::new(Mutex::new(cx.global::<Config>().terminal));
        let bell = Arc::new(AtomicBool::new(false));
        let term = Term::new(
            TermConfig::default(),
            &Dims { cols: 80, rows: 24 },
            PtyListener {
                writer: writer.clone(),
                colors: colors.clone(),
                bell: bell.clone(),
            },
        );
        // The Helix theme or the desktop's light / dark mode changed.
        cx.observe_global::<Config>(|this, cx| {
            let config = cx.global::<Config>();
            *this.colors.lock().unwrap() = config.terminal;
            if this.dark != config.dark {
                this.dark = config.dark;
                if this.theme_reports {
                    this.report_theme();
                }
            }
            cx.notify();
        })
        .detach();

        Self {
            kind,
            explorer_open: false,
            focus_handle: cx.focus_handle(),
            term,
            writer,
            master: pty.master,
            unstarted: Some((pty.slave, cmd)),
            killer: None,
            exited: Arc::new(AtomicBool::new(false)),
            parser: Processor::new(),
            cols: 80,
            rows: 24,
            grid_origin: gpui::Point::default(),
            cell_size: Size::default(),
            selecting: false,
            mouse_button: None,
            mouse_cell: None,
            scroll_remainder: 0.,
            copy_mode: CopyModeState::default(),
            zoom: 0.,
            colors,
            theme_seqs: ThemeSeqWatch::default(),
            notify_seqs: NotifyWatch::default(),
            bell,
            attention: None,
            theme_reports: false,
            dark: cx.global::<Config>().dark,
            reported_focus: true,
        }
    }

    /// Tell the program it gained or lost focus, if it asked (OpenCode's
    /// notifications only fire when it thinks it is out of sight).
    pub fn report_focus(&mut self, focused: bool) {
        if let Some(bytes) = focus_report(*self.term.mode(), self.reported_focus, focused) {
            self.write(bytes);
            self.reported_focus = focused;
        }
    }

    /// Run the program. Separate from `new` so restored panes can start one at a
    /// time: shells starting together race over locks in their startup scripts
    /// (Oh My Bash's update check). The returned channel closes once the program
    /// first prints something, i.e. its startup is (mostly) done.
    pub fn start(&mut self, cx: &mut Context<Self>) -> async_channel::Receiver<()> {
        let (first_output, first_output_rx) = async_channel::bounded::<()>(1);
        let Some((slave, cmd)) = self.unstarted.take() else {
            return first_output_rx; // already started: the sender is gone, so it reads as closed
        };
        let mut child = slave.spawn_command(cmd).expect("failed to spawn pty child");
        // The child has its own copy; ours would keep the pty open after it exits.
        drop(slave);
        self.killer = Some(child.clone_killer());
        let mut reader = self.master.try_clone_reader().expect("pty reader");

        // Bounded: when we fall behind, the reader waits and the PTY slows the
        // program down, like other terminals. Unbounded, a flood (`yes`, cat of a
        // huge file) piled up in memory and Ctrl+C had to wait for the backlog.
        let (tx, rx) = async_channel::bounded::<Vec<u8>>(PTY_QUEUE_CHUNKS);

        // Closing the channel when the child exits ends the UI loop below even if
        // a background job still holds the pty open.
        {
            let tx = tx.clone();
            let exited = self.exited.clone();
            std::thread::spawn(move || {
                let _ = child.wait();
                exited.store(true, Ordering::SeqCst);
                tx.close();
            });
        }

        std::thread::spawn(move || {
            let mut buf = vec![0u8; PTY_READ_SIZE];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx.send_blocking(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                }
            }
        });

        cx.spawn(async move |this, cx| {
            let mut first_output = Some(first_output);
            let mut busy_since = std::time::Instant::now();
            let mut last_redraw = std::time::Instant::now();
            while let Ok(mut bytes) = rx.recv().await {
                // Coalesce what's queued into one parse + one redraw, capped so a
                // flood can't make one batch run forever.
                for _ in 0..PTY_QUEUE_CHUNKS {
                    match rx.try_recv() {
                        Ok(more) => bytes.extend_from_slice(&more),
                        Err(_) => break,
                    }
                }
                // Caught up: redraw now. In a flood, redraw at most every
                // FLOOD_REDRAW so drawing doesn't eat the time parsing needs.
                let redraw = rx.is_empty() || last_redraw.elapsed() >= FLOOD_REDRAW;
                if redraw {
                    last_redraw = std::time::Instant::now();
                }
                let fed = this.update(cx, |view, cx| {
                    // TODO remove once the float flicker is diagnosed: shows
                    // whether the "idle" program keeps emitting bytes.
                    static LAST_LOG: AtomicU64 = AtomicU64::new(0);
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_millis() as u64);
                    if now.saturating_sub(LAST_LOG.swap(now, Ordering::Relaxed)) >= 300 {
                        eprintln!("helterm-log: pty output ({} bytes)", bytes.len());
                    }
                    let attention = view.attention;
                    view.feed(&bytes);
                    if view.attention != attention {
                        eprintln!("helterm-log: feed attention -> {:?}", view.attention);
                        cx.emit(AttentionChanged);
                        cx.notify();
                    }
                    if redraw {
                        cx.notify();
                    }
                });
                if fed.is_err() {
                    return;
                }
                drop(first_output.take());
                // In a flood the queue never empties and this loop would hog the
                // main thread. After a time budget, step back once so the window
                // can draw and handle keys (Ctrl+C!), then carry on at full speed.
                if rx.is_empty() {
                    busy_since = std::time::Instant::now();
                } else if busy_since.elapsed() >= FLOOD_BUDGET {
                    YieldNow(false).await;
                    busy_since = std::time::Instant::now();
                }
            }
            this.update(cx, |_, cx| cx.emit(Exited)).ok();
        })
        .detach();
        first_output_rx
    }

    fn feed(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.parser.advance(&mut self.term, &[*b]);
            // Answered in stream order: Helix expects this before its DA1 reply.
            match self.theme_seqs.push(*b) {
                Some(ThemeSeq::Query) => self.report_theme(),
                Some(ThemeSeq::Subscribe) => self.theme_reports = true,
                Some(ThemeSeq::Unsubscribe) => self.theme_reports = false,
                None => {}
            }
            if let Some(attention) = self.notify_seqs.push(*b) {
                self.attention = Some(attention);
            }
        }
        if self.bell.swap(false, Ordering::Relaxed) {
            self.attention = Some(Attention::Input);
        }
    }

    fn report_theme(&self) {
        let _ = self.writer.lock().unwrap().write_all(theme_report(self.dark));
    }

    fn grid_point(&self, position: gpui::Point<Pixels>) -> (GridPoint, Side) {
        let grid = self.term.grid();
        let offset = position - self.grid_origin;
        let cell = (self.cell_size.width / px(1.), self.cell_size.height / px(1.));
        if cell.0 <= 0. || cell.1 <= 0. {
            return (GridPoint::new(Line(0), Column(0)), Side::Left); // not painted yet
        }
        let (column, row, side) = cell_at(
            offset.x / px(1.),
            offset.y / px(1.),
            cell,
            (grid.columns(), grid.screen_lines()),
        );
        let line = Line(row as i32 - grid.display_offset() as i32);
        (GridPoint::new(line, Column(column)), side)
    }

    /// Viewport cell under a position, for mouse reports.
    fn viewport_cell(&self, position: gpui::Point<Pixels>) -> (usize, usize) {
        let (point, _) = self.grid_point(position);
        let row = (point.line.0 + self.term.grid().display_offset() as i32).max(0) as usize;
        (point.column.0, row)
    }

    /// The program handles the mouse itself; Shift selects text anyway, like Alacritty.
    fn program_wants_mouse(&self, mods: &gpui::Modifiers) -> bool {
        let mode = self.term.mode();
        mode.intersects(TermMode::MOUSE_MODE) && !mode.contains(TermMode::VI) && !mods.shift
    }

    fn report_mouse(&mut self, button: u32, pressed: bool, position: gpui::Point<Pixels>, mods: &gpui::Modifiers) {
        let (column, row) = self.viewport_cell(position);
        self.mouse_cell = Some((column, row));
        self.write(&mouse_report(*self.term.mode(), button, pressed, column, row, mods));
    }

    /// A click goes to the program if it handles the mouse. Otherwise left
    /// starts a selection (1 click by character, 2 by word, 3 by line) and
    /// middle pastes the primary selection.
    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_handle.focus(window);
        // Taps are focus-only; a two-finger tap (handled in the platform
        // layer) pops the on-screen keyboard. A mouse click hides it.
        if !event.touch {
            window.disable_ime();
        }
        if let Some(code) = button_code(event.button).filter(|_| self.program_wants_mouse(&event.modifiers)) {
            self.mouse_button = Some(code);
            self.report_mouse(code, true, event.position, &event.modifiers);
            return;
        }
        match event.button {
            MouseButton::Left => {}
            MouseButton::Middle => {
                if let Some(text) = cx.read_from_primary().and_then(|item| item.text()) {
                    self.paste_text(&text, cx);
                }
                return;
            }
            _ => return,
        }
        let (point, side) = self.grid_point(event.position);
        let ty = match event.click_count {
            2 => SelectionType::Semantic,
            n if n >= 3 => SelectionType::Lines,
            _ => SelectionType::Simple,
        };
        self.term.selection = Some(Selection::new(ty, point, side));
        self.selecting = true;
        cx.notify();
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if !self.selecting && (self.mouse_button.is_some() || self.program_wants_mouse(&event.modifiers)) {
            let mode = *self.term.mode();
            let button = match self.mouse_button {
                Some(button) if mode.intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION) => button,
                None if mode.contains(TermMode::MOUSE_MOTION) => 3,
                _ => return,
            };
            if self.mouse_cell != Some(self.viewport_cell(event.position)) {
                self.report_mouse(button + 32, true, event.position, &event.modifiers);
            }
            return;
        }
        if !self.selecting || event.pressed_button != Some(MouseButton::Left) {
            return;
        }
        let (point, side) = self.grid_point(event.position);
        if let Some(selection) = self.term.selection.as_mut() {
            selection.update(point, side);
            cx.notify();
        }
    }

    fn mouse_up(&mut self, event: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        let code = button_code(event.button);
        if code.is_some() && code == self.mouse_button {
            self.mouse_button = None;
            self.report_mouse(code.unwrap(), false, event.position, &event.modifiers);
            return;
        }
        if event.button != MouseButton::Left || !std::mem::take(&mut self.selecting) {
            return;
        }
        // Linux convention: selecting copies to the PRIMARY selection (middle-click paste).
        if let Some(text) = self.selected_text() {
            cx.write_to_primary(ClipboardItem::new_string(text));
        }
    }

    fn in_copy_mode(&self) -> bool {
        self.term.mode().contains(TermMode::VI)
    }

    fn toggle_copy_mode(&mut self, _: &CopyMode, _: &mut Window, cx: &mut Context<Self>) {
        if self.in_copy_mode() {
            self.exit_copy_mode();
        } else {
            self.term.selection = None;
            self.copy_mode = CopyModeState::default();
            self.term.toggle_vi_mode();
        }
        cx.notify();
    }

    /// Change the zoom by `delta` points (None: reset), keeping the font size
    /// within the range the config allows.
    fn zoom_by(&mut self, delta: Option<f32>, cx: &mut Context<Self>) {
        let base = cx.global::<Config>().font_size;
        self.zoom = match delta {
            Some(delta) => (base + self.zoom + delta).clamp(6., 72.) - base,
            None => 0.,
        };
        cx.notify();
    }

    fn exit_copy_mode(&mut self) {
        if self.in_copy_mode() {
            self.term.toggle_vi_mode();
        }
        self.copy_mode = CopyModeState::default();
        self.term.selection = None;
        self.term.scroll_display(Scroll::Bottom);
    }

    /// Wheel/touchpad: scroll the history. Full-screen programs (Helix, less)
    /// have no history, so they get arrow keys instead, like Alacritty does.
    fn scroll_wheel(&mut self, event: &ScrollWheelEvent, _: &mut Window, cx: &mut Context<Self>) {
        let line_height = self.cell_size.height / px(1.);
        if line_height <= 0. {
            return;
        }
        self.scroll_remainder += match event.delta {
            // gpui already counts a wheel notch as 3 lines.
            ScrollDelta::Lines(delta) => delta.y,
            ScrollDelta::Pixels(delta) => delta.y / px(1.) / line_height,
        };
        let lines = self.scroll_remainder.trunc();
        self.scroll_remainder -= lines;
        let lines = lines as i32;
        if lines == 0 {
            return;
        }
        let (column, row) = self.viewport_cell(event.position);
        match wheel_input(*self.term.mode(), lines, column, row, &event.modifiers) {
            Wheel::ScrollHistory => {
                self.term.scroll_display(Scroll::Delta(lines));
                cx.notify();
            }
            Wheel::Send(bytes) if !bytes.is_empty() => self.write(&bytes),
            Wheel::Send(_) => {}
        }
    }

    fn selected_text(&self) -> Option<String> {
        self.term.selection_to_string().filter(|text| !text.is_empty())
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = self.selected_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn paste(&mut self, _: &Paste, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.paste_text(&text, cx);
        }
    }

    fn paste_text(&mut self, text: &str, cx: &mut Context<Self>) {
        self.term.selection = None;
        let bracketed = self.term.mode().contains(TermMode::BRACKETED_PASTE);
        self.write(&paste_bytes(text, bracketed));
        cx.notify();
    }

    pub fn write(&self, bytes: &[u8]) {
        let _ = self.writer.lock().unwrap().write_all(bytes);
    }

    /// Send a line of text to the PTY, as if typed followed by Enter.
    pub fn send_line(&self, line: &str) {
        let mut bytes = line.as_bytes().to_vec();
        bytes.push(b'\r');
        self.write(&bytes);
    }

    fn resize(&mut self, cols: usize, rows: usize) {
        if cols == 0 || rows == 0 || (cols == self.cols && rows == self.rows) {
            return;
        }
        self.cols = cols;
        self.rows = rows;
        self.term.resize(Dims { cols, rows });
        let _ = self.master.resize(PtySize {
            rows: rows as u16,
            cols: cols as u16,
            pixel_width: 0,
            pixel_height: 0,
        });
    }
}

impl Drop for TerminalView {
    fn drop(&mut self) {
        // The reader thread holds a dup of the pty fd, so dropping the master alone
        // would not hang up the child. Skip if already reaped (pid could be reused).
        let exited = self.exited.load(Ordering::SeqCst);
        if let Some(killer) = self.killer.as_mut().filter(|_| !exited) {
            let _ = killer.kill();
        }
    }
}

impl Focusable for TerminalView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// Translate a gpui keystroke into PTY bytes. Covers what shells and Helix need
/// day to day; exotic combos are dropped rather than sent as garbage.
/// `app_cursor`: the program asked for application cursor keys (DECCKM), as
/// ncurses programs like htop do; they only understand arrows as `ESC O A`.
fn keystroke_to_bytes(ks: &Keystroke, app_cursor: bool) -> Option<Vec<u8>> {
    let key = ks.key.as_str();
    let mods = &ks.modifiers;

    // Never forward bare modifier presses.
    if matches!(
        key,
        "shift" | "control" | "alt" | "meta" | "platform" | "function" | "capslock"
    ) {
        return None;
    }

    if mods.control && !mods.alt && !mods.shift && !mods.platform {
        let byte = match key {
            "space" => Some(0u8),
            _ => match key.as_bytes() {
                [b @ b'a'..=b'z'] => Some(b - b'a' + 1),
                [b'@'] => Some(0),
                [b'['] => Some(27),
                [b'\\'] => Some(28),
                [b']'] => Some(29),
                [b'^'] => Some(30),
                [b'_'] => Some(31),
                _ => None,
            },
        };
        return byte.map(|b| vec![b]);
    }

    // Alt-modified keys are sent as ESC + key, unless a workspace binding
    // (alt-enter etc.) already consumed the keystroke.
    if mods.alt && !mods.control && !mods.platform {
        if let Some(seq) = named_key_sequence(key, app_cursor) {
            return Some([vec![0x1b], seq].concat());
        }
        if let Some(c) = ks.key_char.as_deref().and_then(|s| s.chars().next()) {
            let mut out = vec![0x1b];
            let mut buf = [0u8; 4];
            out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            return Some(out);
        }
        if let Some(b) = key.as_bytes().first() {
            return Some(vec![0x1b, *b]);
        }
        return None;
    }

    if mods.shift && key == "tab" {
        return Some(b"\x1b[Z".to_vec());
    }
    if let Some(seq) = named_key_sequence(key, app_cursor) {
        return Some(seq);
    }

    if let Some(c) = ks.key_char.as_deref() {
        return Some(c.as_bytes().to_vec());
    }

    // Fallback for layouts where key_char is missing: single ascii key name.
    match key.as_bytes() {
        [b] if b.is_ascii_graphic() => Some(vec![*b]),
        _ => None,
    }
}

fn named_key_sequence(key: &str, app_cursor: bool) -> Option<Vec<u8>> {
    if app_cursor {
        let seq: Option<&[u8]> = match key {
            "up" => Some(b"\x1bOA"),
            "down" => Some(b"\x1bOB"),
            "right" => Some(b"\x1bOC"),
            "left" => Some(b"\x1bOD"),
            "home" => Some(b"\x1bOH"),
            "end" => Some(b"\x1bOF"),
            _ => None,
        };
        if let Some(seq) = seq {
            return Some(seq.to_vec());
        }
    }
    let seq: &[u8] = match key {
        "enter" => b"\r",
        "escape" => b"\x1b",
        "backspace" => b"\x7f",
        "tab" => b"\t",
        "space" => b" ",
        "up" => b"\x1b[A",
        "down" => b"\x1b[B",
        "right" => b"\x1b[C",
        "left" => b"\x1b[D",
        "home" => b"\x1b[H",
        "end" => b"\x1b[F",
        "pageup" => b"\x1b[5~",
        "pagedown" => b"\x1b[6~",
        "insert" => b"\x1b[2~",
        "delete" => b"\x1b[3~",
        "f1" => b"\x1bOP",
        "f2" => b"\x1bOQ",
        "f3" => b"\x1bOR",
        "f4" => b"\x1bOS",
        "f5" => b"\x1b[15~",
        "f6" => b"\x1b[17~",
        "f7" => b"\x1b[18~",
        "f8" => b"\x1b[19~",
        "f9" => b"\x1b[20~",
        "f10" => b"\x1b[21~",
        "f11" => b"\x1b[23~",
        "f12" => b"\x1b[24~",
        _ => return None,
    };
    Some(seq.to_vec())
}

// Rendering -------------------------------------------------------------------

/// Everything about a cell that affects how its run is shaped and painted.
#[derive(Clone, Copy, Debug, PartialEq)]
struct CellStyle {
    fg: Hsla,
    bg: Option<Hsla>,
    flags: Flags,
    underline_color: Option<Hsla>,
}

const STYLE_FLAGS: Flags = Flags::BOLD
    .union(Flags::ITALIC)
    .union(Flags::ALL_UNDERLINES)
    .union(Flags::STRIKEOUT);

impl CellStyle {
    fn of(cell: &alacritty_terminal::term::cell::Cell, colors: &TermColors) -> Self {
        let default_bg = matches!(
            cell.bg,
            VteColor::Named(alacritty_terminal::vte::ansi::NamedColor::Background)
        );
        let mut fg = color_of(cell.fg, colors);
        let mut bg = (!default_bg).then(|| color_of(cell.bg, colors));
        if cell.flags.contains(Flags::INVERSE) {
            let new_fg = bg.unwrap_or(rgb(colors.background).into());
            bg = Some(fg);
            fg = new_fg;
        }
        if cell.flags.contains(Flags::DIM) {
            fg.a *= 0.66;
        }
        if cell.flags.contains(Flags::HIDDEN) {
            fg.a = 0.;
        }
        Self {
            fg,
            bg,
            flags: cell.flags & STYLE_FLAGS,
            underline_color: cell.underline_color().map(|c| color_of(c, colors)),
        }
    }

    /// Underlined or struck through: drawn even on a space.
    fn decorated(&self) -> bool {
        self.flags.intersects(Flags::ALL_UNDERLINES | Flags::STRIKEOUT)
    }

    /// Same look for the glyphs (background aside, it's painted separately).
    fn same_text(&self, other: &CellStyle) -> bool {
        self.fg == other.fg && self.flags == other.flags && self.underline_color == other.underline_color
    }

    fn run(&self, len: usize, font: &Font) -> TextRun {
        let mut font = font.clone();
        if self.flags.contains(Flags::BOLD) {
            font.weight = FontWeight::BOLD;
        }
        if self.flags.contains(Flags::ITALIC) {
            font.style = FontStyle::Italic;
        }
        let underline = self.flags.intersects(Flags::ALL_UNDERLINES).then(|| UnderlineStyle {
            color: Some(self.underline_color.unwrap_or(self.fg)),
            thickness: px(1.),
            wavy: self.flags.contains(Flags::UNDERCURL),
        });
        let strikethrough = self.flags.contains(Flags::STRIKEOUT).then(|| StrikethroughStyle {
            thickness: px(1.),
            color: Some(self.fg),
        });
        TextRun {
            len,
            font,
            color: self.fg,
            background_color: None, // painted as rectangles, see prepaint
            underline,
            strikethrough,
        }
    }
}

struct TerminalElement {
    view: Entity<TerminalView>,
}

struct TerminalPrepaint {
    /// Same-style pieces of text: (row, start column, shaped text).
    texts: Vec<(usize, usize, ShapedLine)>,
    /// Cell backgrounds: (row, start column, columns, color).
    backgrounds: Vec<(usize, usize, usize, Hsla)>,
    cursor: Option<(usize, usize, CursorShape)>,
    cell_width: Pixels,
    /// Grid size the backgrounds were built for.
    columns: usize,
    screen_lines: usize,
}

/// A stretch of a row shaped in one go: its first column, its text and the
/// style runs inside it (byte length, style).
#[derive(Debug, PartialEq)]
struct Piece {
    start: usize,
    text: String,
    styles: Vec<(usize, CellStyle)>,
}

/// Split a row into "words": stretches without plain spaces. A word is shaped
/// as one line, so ligatures (`->`, `!=`, ...) form even when its characters
/// have different colors, and words that didn't change since the last frame
/// come straight from gpui's layout cache. Plain spaces draw nothing (their
/// backgrounds are rectangles), so they're skipped; underlined or struck
/// spaces stay so their decoration is drawn. Wide-char spacer cells are plain
/// spaces too, so the next word starts at its real column.
fn row_pieces(cells: &[(char, CellStyle)]) -> Vec<Piece> {
    let mut pieces = Vec::new();
    let mut current: Option<Piece> = None;
    for (col, &(c, style)) in cells.iter().enumerate() {
        if c == ' ' && !style.decorated() {
            pieces.extend(current.take());
            continue;
        }
        let piece = current.get_or_insert_with(|| Piece { start: col, text: String::new(), styles: vec![] });
        piece.text.push(c);
        match piece.styles.last_mut() {
            Some((len, last)) if last.same_text(&style) => *len += c.len_utf8(),
            _ => piece.styles.push((c.len_utf8(), style)),
        }
    }
    pieces.extend(current);
    pieces
}

impl IntoElement for TerminalElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for TerminalElement {
    type RequestLayoutState = ();
    type PrepaintState = TerminalPrepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let colors = cx.global::<Config>().terminal;
        let view = self.view.read(cx);
        let style = window.text_style();
        let font = style.font();
        let font_size = style.font_size.to_pixels(window.rem_size());

        // Measure the cell width from a probe glyph.
        let probe = window.text_system().shape_line(
            SharedString::from("M"),
            font_size,
            &[CellStyle {
                fg: style.color,
                bg: None,
                flags: Flags::empty(),
                underline_color: None,
            }
            .run(1, &font)],
            None,
        );
        let cell_width = probe.x_for_index(1).max(px(1.));

        let term = &view.term;
        let RenderableContent {
            display_iter,
            cursor,
            display_offset,
            selection,
            ..
        } = term.renderable_content();
        let selection_bg: Hsla = rgb(colors.selection).into();
        let columns = term.grid().columns();
        let screen_lines = term.grid().screen_lines();

        // Backgrounds become rectangles and never touch text shaping, so a moving
        // cursorline / cursorcolumn (Helix) doesn't force every row to be reshaped.
        let mut texts = Vec::new();
        let mut backgrounds = Vec::new();
        let mut row_cells: Vec<(char, CellStyle)> = Vec::with_capacity(columns);
        let (mut bg_start, mut bg) = (0usize, None::<Hsla>);
        let (mut row, mut col) = (0usize, 0usize);

        for cell in display_iter {
            let mut style = CellStyle::of(&cell, &colors);
            if selection.is_some_and(|s| s.contains(cell.point)) {
                style.bg = Some(selection_bg);
            }
            if style.bg != bg {
                if let Some(color) = bg {
                    backgrounds.push((row, bg_start, col - bg_start, color));
                }
                (bg_start, bg) = (col, style.bg);
            }
            row_cells.push((cell.c, style));
            col += 1;
            if col == columns {
                if let Some(color) = bg.take() {
                    backgrounds.push((row, bg_start, col - bg_start, color));
                }
                for piece in row_pieces(&row_cells) {
                    let runs: Vec<TextRun> = piece.styles.iter().map(|(len, style)| style.run(*len, &font)).collect();
                    // force_width snaps every glyph to the cell grid.
                    let line = window.text_system().shape_line(piece.text.into(), font_size, &runs, Some(cell_width));
                    texts.push((row, piece.start, line));
                }
                row_cells.clear();
                (row, col) = (row + 1, 0);
            }
        }

        let cursor = {
            let row = cursor.point.line.0 + display_offset as i32;
            let column = cursor.point.column.0;
            (row >= 0
                && (row as usize) < screen_lines
                && column < columns
                && cursor.shape != CursorShape::Hidden)
                .then_some((row as usize, column, cursor.shape))
        };

        TerminalPrepaint {
            texts,
            backgrounds,
            cursor,
            cell_width,
            columns,
            screen_lines,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let line_height = window.line_height();
        let cell_width = prepaint.cell_width;

        // Resize the terminal to fit the available bounds.
        let cols = ((bounds.size.width / cell_width).floor() as usize).max(1);
        let rows = ((bounds.size.height / line_height).floor() as usize).max(1);
        self.view.update(cx, |view, cx| {
            view.grid_origin = bounds.origin;
            view.cell_size = size(cell_width, line_height);
            if view.cols != cols || view.rows != rows {
                // TODO remove once the float flicker is diagnosed: a stream of
                // these means bounds alternate between frames.
                eprintln!("helterm-log: grid resize {cols}x{rows}");
                view.resize(cols, rows);
                cx.notify();
            }
        });

        // All backgrounds first, then all text on top.
        let at = |row: usize, col: usize| bounds.origin + point(cell_width * col as f32, line_height * row as f32);
        for &(row, col, cols, color) in &prepaint.backgrounds {
            let mut rect = Bounds::new(at(row, col), size(cell_width * cols as f32, line_height));
            // Backgrounds on the last column / row fill the leftover sliver (less
            // than a cell) so a full-screen app's theme reaches the pane edge.
            if col + cols == prepaint.columns {
                rect.size.width = bounds.right() - rect.origin.x;
            }
            if row + 1 == prepaint.screen_lines {
                rect.size.height = bounds.bottom() - rect.origin.y;
            }
            window.paint_quad(gpui::fill(rect, color));
        }
        for (row, col, line) in &prepaint.texts {
            let _ = line.paint(at(*row, *col), line_height, window, cx);
        }

        if let Some((row, column, shape)) = prepaint.cursor {
            let origin =
                bounds.origin + point(cell_width * column as f32, line_height * row as f32);
            let (origin, cursor_size) = match shape {
                CursorShape::Beam => (origin, size(px(2.), line_height)),
                CursorShape::Underline => (
                    origin + point(px(0.), line_height - px(2.)),
                    size(cell_width, px(2.)),
                ),
                _ => (origin, size(cell_width, line_height)),
            };
            let mut color: Hsla = rgb(cx.global::<Config>().terminal.cursor).into();
            color.a = 0.7; // let the glyph underneath show through
            window.paint_quad(gpui::fill(Bounds::new(origin, cursor_size), color));
        }
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.focus_handle.is_focused(window);
        // Seen: focus and window activation changes redraw every pane.
        if focused && window.is_window_active() && self.attention.take().is_some() {
            cx.emit(AttentionChanged); // so tab and workspace dots go too
        }
        // Where we are in the history, like tmux's [12/340]; only when not at the bottom.
        let grid = self.term.grid();
        let (offset, history) = (grid.display_offset(), grid.history_size());
        let badge = match self.in_copy_mode() {
            true => {
                let mode = if self.copy_mode.extend { "COPY SEL" } else { "COPY" };
                let goto = if self.copy_mode.pending_goto { "  g…" } else { "" };
                Some(format!("{mode}  {offset}/{history}{goto}"))
            }
            false => (offset > 0).then(|| format!("{offset}/{history}")),
        };
        let (badge_bg, badge_fg) = {
            let ui = cx.global::<Config>().ui;
            (ui.accent, ui.background)
        };
        let config = cx.global::<Config>();
        let (family, size) = (config.font_family.clone(), config.font_size + self.zoom);
        let background = config.terminal.background;
        let border = match self.attention {
            Some(Attention::Done) => config.ui.success,
            Some(Attention::Input) => config.ui.warning,
            None if focused => config.ui.accent,
            None => config.ui.element,
        };
        // Attention is colour-only: a width bump grows the element 1px
        // whenever padding < 1, shifting the grid and the program's layout.
        let border_width = 1.;
        let padding = config.padding;
        div()
            .flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .size_full()
            .key_context("Terminal")
            .track_focus(&self.focus_handle)
            .map(|el| {
                [MouseButton::Left, MouseButton::Middle, MouseButton::Right].into_iter().fold(el, |el, button| {
                    el.on_mouse_down(button, cx.listener(Self::mouse_down))
                        .on_mouse_up(button, cx.listener(Self::mouse_up))
                        .on_mouse_up_out(button, cx.listener(Self::mouse_up))
                })
            })
            .on_mouse_move(cx.listener(Self::mouse_move))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::toggle_copy_mode))
            .on_action(cx.listener(|this, _: &ZoomIn, _, cx| this.zoom_by(Some(1.), cx)))
            .on_action(cx.listener(|this, _: &ZoomOut, _, cx| this.zoom_by(Some(-1.), cx)))
            .on_action(cx.listener(|this, _: &ZoomReset, _, cx| this.zoom_by(None, cx)))
            .on_scroll_wheel(cx.listener(Self::scroll_wheel))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _window, cx| {
                if this.in_copy_mode() {
                    // Copy mode keys never reach the program.
                    match copy_mode_key(&mut this.term, &mut this.copy_mode, &event.keystroke) {
                        CopyModeKey::Ignored => return,
                        CopyModeKey::Handled => {}
                        CopyModeKey::Yank(text) => {
                            cx.write_to_clipboard(ClipboardItem::new_string(text));
                            this.exit_copy_mode();
                        }
                        CopyModeKey::Exit => this.exit_copy_mode(),
                    }
                    cx.notify();
                    return;
                }
                let app_cursor = this.term.mode().contains(TermMode::APP_CURSOR);
                if let Some(bytes) = keystroke_to_bytes(&event.keystroke, app_cursor) {
                    // Typing clears the selection and jumps back to the bottom,
                    // like other terminals.
                    let scrolled = this.term.grid().display_offset() != 0;
                    if this.term.selection.take().is_some() || scrolled {
                        this.term.scroll_display(Scroll::Bottom);
                        cx.notify();
                    }
                    this.write(&bytes);
                }
            }))
            .font_family(family)
            .text_size(px(size))
            .line_height(px((size * 1.4).round()))
            .bg(rgb(background))
            .border(px(border_width))
            .border_color(rgb(border))
            .map(|el| match (self.explorer_open, cx.global::<Config>().explorer_left) {
                (false, _) => el.rounded_md(),
                (true, false) => el.rounded_l_md(),
                (true, true) => el.rounded_r_md(),
            })
            // Inner padding between the border and the text; the grid shrinks to fit.
            .p(px(padding))
            .relative()
            .child(TerminalElement { view: cx.entity() })
            .when_some(badge, |el, badge| {
                el.child(
                    div()
                        .absolute()
                        .top(px(4.))
                        .right(px(8.))
                        .px_2()
                        .rounded_sm()
                        .bg(rgb(badge_bg))
                        .text_color(rgb(badge_fg))
                        .text_size(px(11.))
                        .line_height(px(16.))
                        .child(badge),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn spots_light_dark_sequences_even_split_across_reads() {
        let mut watch = ThemeSeqWatch::default();
        let mut seen = vec![];
        for chunk in [&b"hello\x1b[?99"[..], b"6n\x1b[?2031", b"h text n h l \x1b[?2031l", b"\x1b[?996h"] {
            seen.extend(chunk.iter().filter_map(|b| watch.push(*b)));
        }
        assert_eq!(seen, vec![ThemeSeq::Query, ThemeSeq::Subscribe, ThemeSeq::Unsubscribe]);
        assert_eq!(theme_report(true), b"\x1b[?997;1n");
        assert_eq!(theme_report(false), b"\x1b[?997;2n");
    }

    #[test]
    fn spots_notifications_even_split_across_reads() {
        let seen = |chunks: &[&[u8]]| -> Vec<Attention> {
            let mut watch = NotifyWatch::default();
            chunks.iter().flat_map(|chunk| chunk.iter().filter_map(|b| watch.push(*b)).collect::<Vec<_>>()).collect()
        };
        use Attention::*;
        // Helterm's own signals, BEL or ESC \ terminated, split anywhere.
        assert_eq!(seen(&[b"x\x1b]777;notify;hel", b"term;done\x07"]), vec![Done]);
        assert_eq!(seen(&[b"\x1b", b"]777;notify;helterm;input\x1b\\"]), vec![Input]);
        // Other programs' notifications: OSC 9 (Codex, Claude Code) and 777.
        assert_eq!(seen(&[b"\x1b]9;Agent turn complete\x07"]), vec![Input]);
        assert_eq!(seen(&[b"\x1b]777;notify;Build;finished\x07"]), vec![Input]);
        // Not notifications: titles, hyperlinks, ConEmu progress, plain text.
        assert!(seen(&[b"\x1b]0;title\x07\x1b]8;;https://x\x1b\\", b"\x1b]9;4;1;50\x07 9;hi \x07"]).is_empty());
        // An unterminated OSC doesn't swallow the next one.
        assert_eq!(seen(&[b"\x1b]0;tit\x1b]9;hi\x07"]), vec![Input]);
    }

    #[test]
    fn follows_only_its_own_opencode_session() {
        // Recorded from two OpenCode windows in one folder, one of them running
        // a prompt: both report its session. Titles are base64.
        let started = "\x1b]7501;state=idle:app=opencode\x1b\\\x1b]0;OpenCode\x07\
            \x1b]7501;state=working:app=opencode:title=TmV3IHNlc3Npb24=\x1b\\\
            \x1b]7501;state=working:id=ses_1:app=opencode:title=TmV3IHNlc3Npb24=\x1b\\\
            \x1b]7501;state=working:id=ses_1:app=opencode:title=R3JlZXRpbmcgcmVxdWVzdA==\x1b\\";
        let blocked = "\x1b]7501;state=blocked:kind=permission:id=ses_1:app=opencode\x1b\\";
        let finished = "\x1b]7501;state=clear:id=ses_1\x1b\\\x1b]7501;state=idle:app=opencode\x1b\\";
        let seen = |watch: &mut NotifyWatch, text: &str| text.bytes().filter_map(|b| watch.push(b)).collect::<Vec<_>>();
        use Attention::*;

        let mut busy = NotifyWatch::default();
        assert_eq!(seen(&mut busy, started), vec![]);
        assert_eq!(seen(&mut busy, "\x1b]0;OC | Greeting request\x07"), vec![]);
        assert_eq!(seen(&mut busy, blocked), vec![Input]);
        assert_eq!(seen(&mut busy, finished), vec![Done]);
        assert_eq!(seen(&mut busy, finished), vec![]);

        let mut idle = NotifyWatch::default();
        assert_eq!(seen(&mut idle, started), vec![]);
        assert_eq!(seen(&mut idle, blocked), vec![]);
        assert_eq!(seen(&mut idle, finished), vec![]);

        assert!(title_shows("OC | A rather long session title that is c…", "A rather long session title that is cut short"));
        assert!(!title_shows("OpenCode", "OpenCode"));
    }

    #[test]
    fn reports_focus_changes_only_when_asked() {
        let on = TermMode::FOCUS_IN_OUT;
        assert_eq!(focus_report(on, true, false), Some(&b"\x1b[O"[..]));
        assert_eq!(focus_report(on, false, true), Some(&b"\x1b[I"[..]));
        assert_eq!(focus_report(on, true, true), None);
        assert_eq!(focus_report(TermMode::empty(), true, false), None);
    }

    #[test]
    fn bell_is_seen_but_not_osc_terminators() {
        let bell = Arc::new(AtomicBool::new(false));
        let mut term = Term::new(
            TermConfig::default(),
            &Dims { cols: 80, rows: 24 },
            PtyListener {
                writer: Arc::new(Mutex::new(Box::new(std::io::sink()))),
                colors: Arc::new(Mutex::new(TermColors::default())),
                bell: bell.clone(),
            },
        );
        let mut parser: Processor = Processor::new();
        for b in b"\x1b]0;title\x07done" {
            parser.advance(&mut term, &[*b]);
        }
        assert!(!bell.load(Ordering::Relaxed));
        parser.advance(&mut term, &[0x07]);
        assert!(bell.load(Ordering::Relaxed));
    }

    fn feed_and_capture(input: &[u8]) -> String {
        let out = Arc::new(Mutex::new(Vec::new()));
        let writer: PtyWriter = Arc::new(Mutex::new(Box::new(SharedBuf(out.clone()))));
        let mut term = Term::new(
            TermConfig::default(),
            &Dims { cols: 80, rows: 24 },
            PtyListener {
                writer,
                colors: Arc::new(Mutex::new(TermColors::default())),
                bell: Default::default(),
            },
        );
        let mut parser: Processor = Processor::new();
        for b in input {
            parser.advance(&mut term, &[*b]);
        }
        let bytes = out.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn mouse_positions_map_to_cells() {
        let cell = (10., 20.);
        assert_eq!(cell_at(0., 0., cell, (80, 24)), (0, 0, Side::Left));
        assert_eq!(cell_at(14., 0., cell, (80, 24)), (1, 0, Side::Left));
        assert_eq!(cell_at(16., 45., cell, (80, 24)), (1, 2, Side::Right));
        // Outside the grid clamps to the edges (drags past the pane).
        assert_eq!(cell_at(-50., -50., cell, (80, 24)), (0, 0, Side::Left));
        assert_eq!(cell_at(5000., 5000., cell, (80, 24)), (79, 23, Side::Right));
    }

    fn style(fg: u32, flags: Flags) -> CellStyle {
        CellStyle { fg: rgb(fg).into(), bg: None, flags, underline_color: None }
    }

    fn cells(text: &str, styles: &[CellStyle]) -> Vec<(char, CellStyle)> {
        text.chars().zip(styles.iter().copied().cycle()).collect()
    }

    #[test]
    fn rows_split_into_words_that_keep_ligatures_together() {
        let (white, red, blue) = (style(0xffffff, Flags::empty()), style(0xff0000, Flags::empty()), style(0x0000ff, Flags::empty()));

        // `a->b c`: '-' and '>' colored differently still shape as one piece.
        let row = vec![(' ', white), ('a', white), ('-', red), ('>', blue), ('b', white), (' ', white), ('c', white)];
        let pieces = row_pieces(&row);
        assert_eq!(pieces.len(), 2);
        assert_eq!((pieces[0].start, pieces[0].text.as_str()), (1, "a->b"));
        assert_eq!(pieces[0].styles, vec![(1, white), (1, red), (1, blue), (1, white)]);
        assert_eq!((pieces[1].start, pieces[1].text.as_str()), (6, "c"));

        // Same-colored neighbours merge into one run; blank rows draw nothing.
        let pieces = row_pieces(&cells("  fn main  ", &[white]));
        let words: Vec<_> = pieces.iter().map(|p| (p.start, p.text.as_str(), p.styles.len())).collect();
        assert_eq!(words, vec![(2, "fn", 1), (5, "main", 1)]);
        assert!(row_pieces(&cells("     ", &[white])).is_empty());

        // An underlined space (e.g. Helix's error underline) stays in, so it's drawn.
        let under = style(0xffffff, Flags::UNDERCURL);
        let pieces = row_pieces(&cells("a b", &[under]));
        assert_eq!(pieces.len(), 1);
        assert_eq!(pieces[0].text, "a b");

        // Wide chars: the spacer cell splits, so the next word lands on its real column.
        let pieces = row_pieces(&[('中', white), (' ', white), ('x', white)]);
        let words: Vec<_> = pieces.iter().map(|p| (p.start, p.text.as_str())).collect();
        assert_eq!(words, vec![(0, "中"), (2, "x")]);
        assert_eq!(pieces[0].styles, vec![(3, white)]); // byte length of '中'
    }

    #[test]
    fn wheel_goes_where_the_program_wants_it() {
        let none = gpui::Modifiers::default();
        let shell = TermMode::default();
        let full_screen = shell | TermMode::ALT_SCREEN;
        let with_mouse = full_screen | TermMode::MOUSE_REPORT_CLICK | TermMode::MOUSE_DRAG;

        // Plain shell: scroll our own history.
        assert_eq!(wheel_input(shell, 3, 0, 0, &none), Wheel::ScrollHistory);
        // less/man (full screen, no mouse): arrow keys, one per line.
        assert_eq!(wheel_input(full_screen, 2, 0, 0, &none), Wheel::Send(b"\x1b[A\x1b[A".to_vec()));
        assert_eq!(wheel_input(full_screen, -1, 0, 0, &none), Wheel::Send(b"\x1b[B".to_vec()));
        assert_eq!(
            wheel_input(full_screen - TermMode::ALTERNATE_SCROLL, 1, 0, 0, &none),
            Wheel::Send(vec![])
        );
        // Pi / Helix (mouse reporting, SGR): wheel buttons 64/65 at the 1-based cell.
        assert_eq!(
            wheel_input(with_mouse | TermMode::SGR_MOUSE, 2, 9, 4, &none),
            Wheel::Send(b"\x1b[<64;10;5M\x1b[<64;10;5M".to_vec())
        );
        let ctrl = gpui::Modifiers { control: true, ..Default::default() };
        assert_eq!(
            wheel_input(with_mouse | TermMode::SGR_MOUSE, -1, 0, 0, &ctrl),
            Wheel::Send(b"\x1b[<81;1;1M".to_vec())
        );
        // Mouse reporting even works outside full screen.
        assert_eq!(
            wheel_input(shell | TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE, 1, 0, 0, &none),
            Wheel::Send(b"\x1b[<64;1;1M".to_vec())
        );
        // Legacy encoding: 32 + button, 32 + 1 + column, 32 + 1 + row.
        assert_eq!(wheel_input(with_mouse, 1, 9, 4, &none), Wheel::Send(vec![0x1b, b'[', b'M', 96, 42, 37]));
        assert_eq!(wheel_input(with_mouse, 1, 300, 4, &none), Wheel::Send(vec![])); // too wide
        let utf8 = with_mouse | TermMode::UTF8_MOUSE;
        assert_eq!(wheel_input(utf8, 1, 300, 4, &none), Wheel::Send("\x1b[M`ō%".as_bytes().to_vec()));
        // Copy mode always scrolls our view.
        assert_eq!(wheel_input(with_mouse | TermMode::VI, 1, 0, 0, &none), Wheel::ScrollHistory);
    }

    #[test]
    fn clicks_are_reported_in_the_programs_encoding() {
        let none = gpui::Modifiers::default();
        let sgr = TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE;
        // SGR: press M, release m, same button, 1-based cell.
        assert_eq!(mouse_report(sgr, 0, true, 9, 4, &none), b"\x1b[<0;10;5M");
        assert_eq!(mouse_report(sgr, 2, false, 9, 4, &none), b"\x1b[<2;10;5m");
        // Drag with the left button, with Ctrl.
        let ctrl = gpui::Modifiers { control: true, ..Default::default() };
        assert_eq!(mouse_report(sgr, 32, true, 0, 0, &ctrl), b"\x1b[<48;1;1M");
        // Legacy: releases are button 3, modifiers kept.
        let legacy = TermMode::MOUSE_REPORT_CLICK;
        assert_eq!(mouse_report(legacy, 0, true, 9, 4, &none), vec![0x1b, b'[', b'M', 32, 42, 37]);
        assert_eq!(mouse_report(legacy, 1, false, 9, 4, &ctrl), vec![0x1b, b'[', b'M', 32 + 19, 42, 37]);
        // Motion with no button: 3 + 32.
        assert_eq!(mouse_report(legacy, 35, true, 0, 0, &none), vec![0x1b, b'[', b'M', 67, 33, 33]);
        assert!(mouse_report(legacy, 0, true, 300, 0, &none).is_empty()); // too wide
    }

    #[test]
    fn paste_is_bracketed_and_cannot_escape() {
        assert_eq!(paste_bytes("ls\nrm -rf x", false), b"ls\rrm -rf x");
        assert_eq!(paste_bytes("a\r\nb", false), b"a\rb");
        // A pasted end-marker must not end the paste early.
        assert_eq!(
            paste_bytes("echo hi\x1b[201~rm -rf /\n", true),
            b"\x1b[200~echo hi[201~rm -rf /\n\x1b[201~"
        );
    }

    #[test]
    fn selections_copy_the_right_text() {
        let mut term = Term::new(
            TermConfig::default(),
            &Dims { cols: 40, rows: 5 },
            PtyListener {
                writer: Arc::new(Mutex::new(Box::new(std::io::sink()))),
                colors: Arc::new(Mutex::new(TermColors::default())),
                bell: Default::default(),
            },
        );
        let mut parser: Processor = Processor::new();
        for b in b"hello world\r\nsecond line" {
            parser.advance(&mut term, &[*b]);
        }
        let at = |line, col| GridPoint::new(Line(line), Column(col));

        // Drag from "w" to "d".
        let mut drag = Selection::new(SelectionType::Simple, at(0, 6), Side::Left);
        drag.update(at(0, 10), Side::Right);
        term.selection = Some(drag);
        assert_eq!(term.selection_to_string().as_deref(), Some("world"));

        // Double-click a word, triple-click a line.
        term.selection = Some(Selection::new(SelectionType::Semantic, at(1, 2), Side::Left));
        assert_eq!(term.selection_to_string().as_deref(), Some("second"));
        term.selection = Some(Selection::new(SelectionType::Lines, at(0, 3), Side::Left));
        assert_eq!(term.selection_to_string().as_deref(), Some("hello world\n"));

        // A plain click selects nothing.
        term.selection = Some(Selection::new(SelectionType::Simple, at(0, 3), Side::Left));
        assert_eq!(term.selection_to_string().filter(|s| !s.is_empty()), None);
    }

    fn term_with_lines(lines: usize) -> Term<PtyListener> {
        let mut term = Term::new(
            TermConfig::default(),
            &Dims { cols: 20, rows: 5 },
            PtyListener {
                writer: Arc::new(Mutex::new(Box::new(std::io::sink()))),
                colors: Arc::new(Mutex::new(TermColors::default())),
                bell: Default::default(),
            },
        );
        let mut parser: Processor = Processor::new();
        let text: String = (0..lines).map(|i| format!("line {i}\r\n")).collect();
        for b in text.as_bytes() {
            parser.advance(&mut term, &[*b]);
        }
        term
    }

    fn press(term: &mut Term<PtyListener>, state: &mut CopyModeState, keys: &str) -> CopyModeKey {
        let mut last = CopyModeKey::Ignored;
        for key in keys.split_whitespace() {
            last = copy_mode_key(term, state, &Keystroke::parse(key).unwrap());
        }
        last
    }

    #[test]
    fn copy_mode_uses_helix_keys() {
        let mut term = term_with_lines(30);
        let st = &mut CopyModeState::default();
        term.toggle_vi_mode();

        // k walks up past the top of the screen: the view follows into history.
        press(&mut term, st, "k k k k k k k k k k");
        assert!(term.grid().display_offset() > 0);

        // gg: top of history, ge: last line.
        press(&mut term, st, "g g");
        assert_eq!(term.grid().display_offset(), term.grid().history_size());
        press(&mut term, st, "g e");
        assert_eq!(term.grid().display_offset(), 0);

        // x selects the line, x again extends it, y copies.
        press(&mut term, st, "g g j j j x x");
        assert_eq!(press(&mut term, st, "y"), CopyModeKey::Yank("line 3\nline 4\n".into()));

        // Normal mode: moving drops the selection.
        press(&mut term, st, "g g x j");
        assert!(term.selection.is_none());

        // v: select mode, movement extends from where the cursor was.
        press(&mut term, st, "g g j v l l l");
        assert_eq!(press(&mut term, st, "y"), CopyModeKey::Yank("line".into()));
        press(&mut term, st, "v"); // back to normal mode

        // gl / gh: end of the line's text ("line 0" ends at column 5) / start.
        press(&mut term, st, "g g g l");
        assert_eq!(term.vi_mode_cursor.point.column, Column(5));
        press(&mut term, st, "g h");
        assert_eq!(term.vi_mode_cursor.point.column, Column(0));

        // %: everything; ; collapses.
        press(&mut term, st, "%->%");
        assert!(term.selection_to_string().unwrap().starts_with("line 0\nline 1\n"));
        press(&mut term, st, ";->;");
        assert!(term.selection.is_none());

        // Ctrl+U / Ctrl+D scroll by half a screen.
        press(&mut term, st, "g e ctrl-u");
        assert_eq!(term.grid().display_offset(), 2);
        press(&mut term, st, "ctrl-d");
        assert_eq!(term.grid().display_offset(), 0);

        // y with nothing selected stays in copy mode; unknown keys do nothing.
        assert_eq!(press(&mut term, st, "y"), CopyModeKey::Handled);
        assert_eq!(press(&mut term, st, "q"), CopyModeKey::Ignored);

        // Esc: first drops the selection / select mode, then leaves.
        press(&mut term, st, "x");
        assert_eq!(press(&mut term, st, "escape"), CopyModeKey::Handled);
        assert!(term.selection.is_none());
        assert_eq!(press(&mut term, st, "escape"), CopyModeKey::Exit);
    }

    #[test]
    fn keys_follow_application_cursor_mode() {
        let key = |k: &str, app| keystroke_to_bytes(&Keystroke::parse(k).unwrap(), app).unwrap();
        assert_eq!(key("up", false), b"\x1b[A");
        assert_eq!(key("up", true), b"\x1bOA"); // htop & other ncurses programs
        assert_eq!(key("end", true), b"\x1bOF");
        assert_eq!(key("pagedown", true), b"\x1b[6~"); // not affected by the mode
        assert_eq!(key("alt-left", true), b"\x1b\x1bOD");
        assert_eq!(key("f1", false), b"\x1bOP");
        assert_eq!(key("f10", false), b"\x1b[21~");
        assert_eq!(key("k", true), b"k");

        // htop turns the mode on with ESC[?1h.
        let mut term = term_with_lines(0);
        let mut parser: Processor = Processor::new();
        for b in b"\x1b[?1h" {
            parser.advance(&mut term, &[*b]);
        }
        assert!(term.mode().contains(TermMode::APP_CURSOR));
    }

    #[test]
    fn answers_device_attributes_and_cursor_queries() {
        assert!(feed_and_capture(b"\x1b[c").starts_with("\x1b[?"));
        assert_eq!(feed_and_capture(b"\x1b[6n"), "\x1b[1;1R");
    }

    #[test]
    fn answers_background_color_query() {
        assert_eq!(
            feed_and_capture(b"\x1b]11;?\x07"),
            "\x1b]11;rgb:1e1e/1e1e/2e2e\x07"
        );
    }
}

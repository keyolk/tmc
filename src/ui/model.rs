//! What the TUI shows, independent of how it is drawn.
//!
//! Keeping the tree, cursor and marks here — with no ratatui types — is what
//! lets the interesting behaviour be tested: which row `n` jumps to, what a
//! mark selects, whether a refresh actually changed anything.

use std::collections::HashSet;

use crate::collect::{notify, proc, tmux};
use crate::layout::diff::{Change, Diff};
use crate::layout::{Session, point};

/// One line in the tree.
#[derive(Clone, Debug, PartialEq)]
pub enum Row {
    /// A session header. Selectable: it is what the session commands act
    /// on, and marking it selects the whole session for `r`.
    Session {
        name: String,
        windows: usize,
    },
    Window(WindowRow),
    /// A pane inside an expanded window. Only these carry a `pane_id`, which
    /// is what `break-pane` and `join-pane` actually take — addressing them by
    /// window let tmux pick its active pane instead of the one on screen.
    Pane(PaneRow),
    /// Another machine's tmux server, and below it its sessions and windows.
    /// Separate variants on purpose; see `ui::remote`.
    Host(super::remote::HostRow),
    RemoteSession {
        host: String,
        name: String,
        windows: usize,
    },
    Remote(super::remote::RemoteWindow),
}

#[derive(Clone, Debug, PartialEq)]
pub struct PaneRow {
    pub session: String,
    pub window_index: u32,
    pub index: u32,
    /// `%N`, the unambiguous target for pane commands.
    pub pane_id: String,
    /// What the pane is running, from the process tree — not
    /// `pane_current_command`, which names the shell.
    pub command: String,
    pub path: String,
    pub active: bool,
}

impl PaneRow {
    /// `%N`. Preferred over `session:window.index` because it survives the
    /// renumbering that closing a neighbouring pane causes.
    pub fn target(&self) -> &str {
        &self.pane_id
    }

    pub fn window_target(&self) -> String {
        format!("{}:{}", self.session, self.window_index)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct WindowRow {
    pub session: String,
    pub index: u32,
    pub name: String,
    pub panes: usize,
    /// `working` / `waiting` / `done`, from the Claude hooks.
    pub state: String,
    /// Claude session id, when the window has one.
    pub cc_session: String,
    /// Whether a human is blocked on this window right now.
    pub waiting: bool,
    /// A claude is running in one of this window's panes.
    ///
    /// Read from the process tree, not from `@cc_state`: the two disagree in
    /// both directions. A window can run claude with no state published, and
    /// a window can carry state from a session that has since exited.
    pub running_claude: bool,
    pub change: Change,
    pub reasons: Vec<String>,
    /// True when the window exists only in the restore point.
    pub gone: bool,
}

impl WindowRow {
    pub fn target(&self) -> String {
        format!("{}:{}", self.session, self.index)
    }

    /// The state glyph. Letters and punctuation rather than colour alone, so
    /// the tree reads under `NO_COLOR` and in monochrome — twm's rule, kept.
    ///
    /// `.` is a claude the hooks never reached: the window is running one, but
    /// no `@cc_state` was ever published on it — a session resumed outside
    /// tmux and re-attached, or one that has yet to take its first turn. Blank
    /// would file it with the shell windows and hide a session that is very
    /// much alive; a real state would claim to know something we do not. Not
    /// `~`, which the change column already uses on the same row.
    pub fn state_glyph(&self) -> char {
        match self.state.as_str() {
            "waiting" => '?',
            "working" => '*',
            "done" => '+',
            _ if self.running_claude => '.',
            _ => ' ',
        }
    }
}

/// Why panes are being moved. Once a destination is chosen the two are the
/// same operation; this is what the prompt and the report say about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoveKind {
    /// Panes picked with the cursor, or marked one by one across windows.
    Panes,
    /// Every pane of the marked windows. tmux has no merge command — a window
    /// whose last pane leaves closes itself, and that is what makes one.
    Merge,
}

/// Panes waiting for the user to choose their destination window.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingMove {
    /// `(%N, session:index)` per pane. The id is stable even if a neighbour
    /// disappears while choosing; the window is what the report names and
    /// what `sole_source` drops from the choices.
    pub panes: Vec<(String, String)>,
    pub kind: MoveKind,
    /// The exact live window chosen, kept separately from the row number so a
    /// polling refresh cannot silently turn the same cursor position into a
    /// different destination.
    pub destination: Option<String>,
}

impl PendingMove {
    /// The one window every pane already sits in, when there is one.
    ///
    /// Offering it as a destination would be a no-op, so it drops out. With
    /// panes from several windows there is no such window, and excluding all
    /// the sources would be wrong: merging `A` and `B` into `B` is the
    /// ordinary case, and that would put the useful answer out of reach.
    pub fn sole_source(&self) -> Option<&str> {
        let first = self.panes.first()?.1.as_str();
        self.panes
            .iter()
            .all(|(_, window)| window == first)
            .then_some(first)
    }

    /// The source windows, once each, in the order the panes are listed.
    pub fn sources(&self) -> Vec<&str> {
        let mut out: Vec<&str> = Vec::new();
        for (_, window) in &self.panes {
            if !out.contains(&window.as_str()) {
                out.push(window);
            }
        }
        out
    }
}

/// Windows waiting for the user to choose the session they go to.
///
/// Only opened with three or more sessions running: with two the other one is
/// the only answer, and `x s` stays a single keystroke.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingSend {
    /// `session:index` of each window, resolved when `x s` was pressed.
    pub windows: Vec<String>,
    /// The sessions on offer, in tree order.
    pub sessions: Vec<String>,
    pub selected: usize,
}

impl PendingSend {
    pub fn destination(&self) -> Option<&str> {
        self.sessions.get(self.selected).map(String::as_str)
    }

    /// Move the choice, wrapping at both ends.
    pub fn step(&mut self, delta: isize) {
        let n = self.sessions.len() as isize;
        if n > 0 {
            self.selected = (self.selected as isize + delta).rem_euclid(n) as usize;
        }
    }
}

/// A window- or pane-level tmux command, reached through the `x` menu.
///
/// The variants are what `app` matches on, so the menu and the dispatch come
/// from one list: adding a command here fails to compile until it is handled.
/// They used to be five separate top-level letters, which is how `x` came to
/// mean "kill" and `m` and `M` came to mean two unrelated moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionKind {
    Break,
    Join,
    Merge,
    Send,
    Kill,
    NewSession,
    KillSession,
}

/// The mark key for a whole session: tmux's exact-match target syntax, so it
/// cannot collide with a window (`name:index`) or a pane (`%N`) and is the
/// target `kill-session` takes as it is.
pub fn session_mark(name: &str) -> String {
    format!("={name}")
}

/// One row of the `x` menu.
pub struct Action {
    pub kind: ActionKind,
    pub key: char,
    pub label: &'static str,
    /// What it would act on right now, or why it cannot — the menu shows this
    /// either way, so a greyed row says what is missing rather than just
    /// refusing.
    pub detail: String,
    pub enabled: bool,
}

/// The `x` menu, in a fixed order, with each row's availability resolved
/// against the current selection.
///
/// Every command is listed whether or not it applies. Hiding the ones that do
/// not would make the menu change shape under the cursor and would never
/// teach what the missing ingredient was — "merge" greyed out with "mark two
/// or more windows" is the whole answer, and it is on screen at the moment
/// the question arises.
pub fn actions(model: &Model) -> Vec<Action> {
    let panes = model.selected_pane_count();
    let windows = model.selected_window_count();
    let live_windows = model
        .rows
        .iter()
        .filter(|r| matches!(r, Row::Window(w) if !w.gone))
        .count();
    let merging = model.marked_live_windows().len();
    let sessions = model.selected_sessions().len();
    let live_sessions = model.live_sessions();

    // The details are right-aligned against the menu's border, so they keep
    // to ASCII punctuation: `—` is East Asian Ambiguous and on a CJK terminal
    // would push the border out by a cell.
    let panes_detail = match panes {
        0 => "needs a pane; l expands".to_string(),
        1 => "1 pane".to_string(),
        n => format!("{n} panes"),
    };
    let windows_detail = match windows {
        0 => "needs a window".to_string(),
        1 => "1 window".to_string(),
        n => format!("{n} windows"),
    };

    let resolve = |kind: ActionKind| -> (String, bool) {
        match kind {
            ActionKind::Break => (panes_detail.clone(), panes > 0),
            ActionKind::Join => (
                if panes > 0 && live_windows < 2 {
                    "no other window".to_string()
                } else {
                    panes_detail.clone()
                },
                panes > 0 && live_windows >= 2,
            ),
            ActionKind::Merge => (
                if merging >= 2 {
                    format!("{merging} windows")
                } else {
                    "needs two or more marked".to_string()
                },
                merging >= 2,
            ),
            ActionKind::Send => (
                match live_sessions {
                    _ if windows == 0 => windows_detail.clone(),
                    0 | 1 => "no other session".to_string(),
                    2 => windows_detail.clone(),
                    // More than one possible destination: the next step asks
                    // which, and the detail says so before the key is pressed.
                    _ => format!("{windows_detail}, pick session"),
                },
                windows > 0 && live_sessions >= 2,
            ),
            ActionKind::Kill => (windows_detail.clone(), windows > 0),
            ActionKind::NewSession => ("type a name".to_string(), true),
            // tmux exits with its last session, taking this popup with it;
            // that is quitting tmux, not closing a session.
            ActionKind::KillSession => match sessions {
                0 => ("needs a running session".to_string(), false),
                n if n >= live_sessions => ("would close every session".to_string(), false),
                1 => ("1 session".to_string(), true),
                n => (format!("{n} sessions"), true),
            },
        }
    };

    // Keys, labels and order come from the binding table, so the menu cannot
    // offer a letter that dispatch does not answer to.
    super::keys::menu_rows()
        .into_iter()
        .map(|(kind, key, label)| {
            let (detail, enabled) = resolve(kind);
            Action {
                kind,
                key,
                label,
                detail,
                enabled,
            }
        })
        .collect()
}

/// The TUI's whole state.
pub struct Model {
    pub rows: Vec<Row>,
    pub cursor: usize,
    /// The selection, as window targets (`session:index`) and pane ids
    /// (`%N`). One set rather than two: a mark says "this one", and which
    /// command you press next says what to do with it — restore, merge,
    /// move, break or kill.
    pub marks: HashSet<String>,
    /// The restore point being compared against, and its position in the list.
    pub points: Vec<point::Point>,
    pub point_index: usize,
    pub counts: (usize, usize, usize),
    pub waiting: usize,
    /// Set when the user picks a window to switch to; the caller performs the
    /// switch after the terminal is restored.
    pub switch_to: Option<String>,
    /// The same, for a window on another machine.
    pub switch_remote: Option<super::remote::Jump>,
    /// The configured remote hosts and their last readings. Kept apart from
    /// `live`, which every local command resolves its targets against.
    pub remotes: Vec<super::remote::Host>,
    pub quit: bool,
    pub status: super::status::Status,
    /// Set after `J` or `M`, until a destination window is confirmed.
    pub pending_move: Option<PendingMove>,
    /// True while the `x` menu is open and waiting for the second key.
    pub menu: bool,
    /// The name being typed for a new session, while `x n` waits for Enter.
    pub naming: Option<String>,
    /// Set after `x s` with three or more sessions, until one is chosen.
    pub pending_send: Option<PendingSend>,
    /// True while the `?` overlay is up, and how far it is scrolled.
    pub help: bool,
    pub help_scroll: usize,
    /// What a background command is doing, while one runs. Navigation stays
    /// live meanwhile; commands that change tmux wait their turn.
    pub busy: Option<&'static str>,
    /// The panes as of the last reload. Commands resolve marks against this
    /// rather than asking tmux again on the input thread; it is also what
    /// was on screen when the command was chosen.
    pub live: Vec<tmux::Pane>,
    /// Typed search. Empty means the whole tree is shown.
    pub search: String,
    /// True while the search line is accepting keys.
    pub searching: bool,
    /// The query was restored from the last session and not yet touched.
    /// Shown selected: the first letter typed replaces it rather than being
    /// appended to it, Backspace clears it, and Enter or a move accepts it.
    pub search_selected: bool,
    /// Set when the running binary predates the checked-out source.
    pub stale_build: Option<String>,
    /// Windows whose panes are listed, by target.
    pub expanded: std::collections::HashSet<String>,
    /// What the selected window is showing, and which window that was.
    ///
    /// Cached by target so moving the cursor back and forth over the same rows
    /// does not re-shell for a capture that has not changed.
    pub preview: Option<(String, String)>,
    /// Lines above the newest preview frame. Mouse wheel over the detail pane
    /// changes this; selecting another row returns to live output.
    pub preview_scroll: usize,
    /// Colours and glyphs. `Model::new` takes the fixed default so tests do
    /// not depend on the developer's `NO_COLOR` or locale; the entry points
    /// replace it with `Theme::detect()`.
    pub theme: super::theme::Theme,
    /// The mouse drag selection, drawn over the frame until the next press
    /// or key.
    pub selection: super::selection::Selection,
    /// The size of the last frame, so a key can act on what was on screen
    /// (`o` opens a link the preview showed, not one scrolled out of it).
    pub screen: ratatui::layout::Rect,
    /// Opens a URL in the browser; tests put a recorder here.
    pub launcher: super::link::Launcher,
    /// The tree | detail boundary, which `<` `>` `=` and a divider drag move.
    pub split: super::split::Split,
}

impl Model {
    pub fn new(points: Vec<point::Point>) -> Self {
        Self {
            rows: Vec::new(),
            cursor: 0,
            marks: HashSet::new(),
            points,
            point_index: 0,
            counts: (0, 0, 0),
            waiting: 0,
            switch_to: None,
            switch_remote: None,
            remotes: Vec::new(),
            quit: false,
            status: super::status::Status::default(),
            pending_move: None,
            menu: false,
            naming: None,
            pending_send: None,
            help: false,
            help_scroll: 0,
            busy: None,
            live: Vec::new(),
            search: String::new(),
            searching: false,
            search_selected: false,
            stale_build: None,
            expanded: std::collections::HashSet::new(),
            preview: None,
            preview_scroll: 0,
            selection: Default::default(),
            theme: super::theme::Theme::default(),
            screen: ratatui::layout::Rect::default(),
            launcher: super::link::DEFAULT,
            split: super::render::tree_split(),
        }
    }

    /// The capture for the selected window, if it is the one we hold.
    pub fn preview_for(&self, target: &str) -> Option<&str> {
        self.preview
            .as_ref()
            .filter(|(t, _)| t == target)
            .map(|(_, body)| body.as_str())
            .or_else(|| super::remote::captured(&self.remotes, target))
    }

    /// Row indices to display, in display order.
    ///
    /// With no search this is every row. With one, the matching windows ranked
    /// best-first — session headers drop out, since a header for a session
    /// whose windows all filtered away is noise, and the ranking is across the
    /// whole server anyway.
    pub fn visible(&self) -> Vec<usize> {
        if self.search.is_empty() {
            return (0..self.rows.len()).collect();
        }
        // Windows match on their name, panes on what they are running — the
        // pane is often the more precise thing to search for, since window
        // names repeat but `ccproxy claude --resume …` does not.
        let targets: Vec<(usize, String)> = self
            .rows
            .iter()
            .enumerate()
            .filter_map(|(i, r)| match r {
                Row::Window(w) => Some((i, w.name.clone())),
                Row::Pane(p) => Some((i, p.command.clone())),
                // With the host, so typing its name lists everything there.
                Row::Remote(w) => Some((i, format!("{} {}", w.name, w.host))),
                Row::Session { .. } | Row::Host(_) | Row::RemoteSession { .. } => None,
            })
            .collect();
        crate::fuzzy::rank(&self.search, &targets, |(_, text)| text.as_str())
            .into_iter()
            .map(|pos| targets[pos].0)
            .collect()
    }

    /// The row the cursor points at, accounting for the search.
    fn cursor_row(&self) -> Option<usize> {
        self.visible().get(self.cursor).copied()
    }

    pub fn current_point(&self) -> Option<&point::Point> {
        self.points.get(self.point_index)
    }

    /// Rebuild the tree from a fresh reading of the world.
    pub fn refresh(
        &mut self,
        panes: &[tmux::Pane],
        saved: &[Session],
        tree: &proc::Tree,
        pending: &std::collections::HashMap<String, notify::Entry>,
    ) {
        let diff = crate::layout::diff::compare(panes, saved, tree);
        self.counts = diff.counts();
        self.live = panes.to_vec();
        self.rows = build_rows(panes, &diff, pending, tree, &self.expanded);
        self.rows.extend(super::remote::rows(&self.remotes));
        self.waiting = self
            .rows
            .iter()
            .filter(|r| matches!(r, Row::Window(w) if w.waiting))
            .count();

        self.prune_marks(panes);

        // A polling refresh may insert, remove or reorder rows while a pane
        // destination is being chosen. Follow the remembered target rather
        // than leaving the same numeric cursor on a different window.
        if let Some(target) = self
            .pending_move
            .as_ref()
            .and_then(|moving| moving.destination.clone())
        {
            let visible = self.visible();
            let shown = visible.iter().position(
                |&i| matches!(&self.rows[i], Row::Window(w) if !w.gone && w.target() == target),
            );
            if let Some(pos) = shown {
                self.cursor = pos;
            } else if self
                .rows
                .iter()
                .any(|r| matches!(r, Row::Window(w) if !w.gone && w.target() == target))
            {
                // Still there, only filtered out of view by the query typed
                // while choosing. The move is still valid, so leave it be.
                self.clamp_cursor();
            } else {
                // Never substitute another window after the user picked one.
                // A refresh can remove or renumber it; silently keeping the row
                // number would move the pane somewhere they did not choose.
                self.pending_move = None;
                self.status.warn(format!(
                    "pane move cancelled — {target} is no longer available"
                ));
                self.clamp_cursor();
            }
        } else {
            self.clamp_cursor();
        }
    }

    /// Drop marks whose window or pane no longer exists.
    ///
    /// A mark outlives a refresh, but must not outlive the thing it points
    /// at: panes swallowed by a merge and windows closed elsewhere would
    /// otherwise keep counting towards `x`, `M` and the header. Window marks
    /// are checked against the tree, which still lists the ones that exist
    /// only in the restore point — those are exactly what `r` brings back.
    ///
    /// Skipped on an empty tree, so one failed tmux read cannot clear a
    /// selection the user spent a minute building.
    fn prune_marks(&mut self, panes: &[tmux::Pane]) {
        // Remote rows say nothing about this server; only local ones count.
        if self.rows.iter().all(super::remote::is_remote) {
            return;
        }
        let live: HashSet<&str> = panes.iter().map(|p| p.pane_id.as_str()).collect();
        let known: HashSet<String> = self
            .rows
            .iter()
            .filter_map(|r| match r {
                Row::Window(w) => Some(w.target()),
                Row::Session { name, .. } => Some(session_mark(name)),
                Row::Pane(_) | Row::Host(_) | Row::RemoteSession { .. } | Row::Remote(_) => None,
            })
            .collect();
        self.marks.retain(|mark| {
            if mark.starts_with('%') {
                live.contains(mark.as_str())
            } else {
                known.contains(mark)
            }
        });
    }

    /// A cheap value that changes exactly when the display would.
    ///
    /// The tree is polled — tmux exposes no event stream a foreign process can
    /// subscribe to — so a redraw every tick would burn CPU on an idle
    /// workspace. Comparing this instead keeps the app at 0 fps when nothing
    /// moves. Taken from twm, where it is what makes a 2s poll acceptable.
    pub fn fingerprint(&self) -> String {
        let mut out = String::new();
        for row in &self.rows {
            match row {
                Row::Session { name, windows } => {
                    out.push_str(&format!("S:{name}:{windows}\n"));
                }
                Row::Pane(p) => {
                    out.push_str(&format!("P:{}:{}:{}\n", p.target(), p.command, p.active,))
                }
                Row::Window(w) => out.push_str(&format!(
                    "W:{}:{}:{}:{}:{}:{}\n",
                    w.target(),
                    w.name,
                    w.state,
                    w.panes,
                    w.change.marker(),
                    w.waiting,
                )),
                Row::Host(_) | Row::RemoteSession { .. } | Row::Remote(_) => {
                    out.push_str(&format!("{row:?}\n"))
                }
            }
        }
        out
    }

    /// Take a remote host's reading and rebuild only the remote rows.
    ///
    /// The local rows stay as they are: a remote reply lands on its own
    /// schedule and must not re-run the local diff. The cursor stays on the
    /// same remote row when that row still exists, since the rows above it
    /// can grow or shrink with the reading.
    pub fn set_remote(
        &mut self,
        host: &str,
        reading: anyhow::Result<crate::collect::remote::Reading>,
    ) {
        let Some(h) = self.remotes.iter_mut().find(|h| h.name == host) else {
            return;
        };
        h.update(reading);
        let held = self
            .cursor_row()
            .and_then(|i| self.rows.get(i))
            .and_then(super::remote::identity);
        self.rows.retain(|r| !super::remote::is_remote(r));
        self.rows.extend(super::remote::rows(&self.remotes));
        if let Some(id) = held {
            let visible = self.visible();
            if let Some(pos) = visible
                .iter()
                .position(|&i| super::remote::identity(&self.rows[i]).as_deref() == Some(&id))
            {
                self.cursor = pos;
                return;
            }
        }
        self.clamp_cursor();
    }

    /// The remote row under the cursor, if the cursor is on one.
    pub fn current_remote(&self) -> Option<&Row> {
        self.cursor_row()
            .and_then(|i| self.rows.get(i))
            .filter(|r| super::remote::is_remote(r))
    }

    pub fn move_cursor(&mut self, delta: isize) {
        let visible = self.visible();
        if visible.is_empty() {
            return;
        }
        let next = self.cursor as isize + delta;
        self.cursor = next.clamp(0, visible.len() as isize - 1) as usize;
        self.preview_scroll = 0;
    }

    /// Select one visible row by its on-screen position.
    pub fn select_visible(&mut self, position: usize) -> bool {
        if position >= self.visible().len() {
            return false;
        }
        self.cursor = position;
        self.preview_scroll = 0;
        true
    }

    /// Select a valid move destination without letting a click on a pane,
    /// source, or gone window substitute some other candidate.
    pub fn select_destination_visible(&mut self, position: usize) -> bool {
        let old = self.cursor;
        let old_scroll = self.preview_scroll;
        if !self.select_visible(position) {
            return false;
        }
        let excluded = self
            .pending_move
            .as_ref()
            .and_then(PendingMove::sole_source)
            .map(str::to_string);
        let valid = self
            .cursor_row()
            .and_then(|i| self.rows.get(i))
            .is_some_and(
                |row| matches!(row, Row::Window(w) if !w.gone && Some(w.target()) != excluded),
            );
        if !valid {
            self.cursor = old;
            self.preview_scroll = old_scroll;
            return false;
        }
        self.move_destination(0)
    }

    /// Type into the search, keeping the cursor on something real.
    pub fn search_push(&mut self, c: char) {
        self.search.push(c);
        self.cursor = 0;
        self.preview_scroll = 0;
    }

    pub fn search_pop(&mut self) {
        self.search.pop();
        self.cursor = 0;
        self.preview_scroll = 0;
    }

    /// Drop the whole query — the way out of a long one, and of a query
    /// restored from the last session that is not what this one is for.
    pub fn search_clear(&mut self) {
        self.search.clear();
        self.cursor = 0;
        self.preview_scroll = 0;
    }

    fn clamp_cursor(&mut self) {
        let visible = self.visible().len();
        if visible == 0 {
            self.cursor = 0;
            return;
        }
        if self.cursor >= visible {
            self.cursor = visible - 1;
        }
    }

    /// Put the cursor on `target`, e.g. `projects:1`. Returns whether it was
    /// found.
    ///
    /// The TUI opens on the window it was summoned from, so the first thing on
    /// screen — the preview, the diff reasons — describes where the user
    /// already is. Landing on row 0 instead showed some unrelated session's
    /// first window and made the panel say nothing about the current context.
    pub fn focus(&mut self, target: &str) -> bool {
        let visible = self.visible();
        let Some(pos) = visible.iter().position(
            |&i| matches!(&self.rows[i], Row::Window(w) if !w.gone && w.target() == target),
        ) else {
            return false;
        };
        self.cursor = pos;
        self.preview_scroll = 0;
        true
    }

    /// Jump to the next window blocked on a human.
    ///
    /// twm's `w`, and the whole point of showing state here: with 27 windows
    /// open, "which one is waiting on me" is the question that costs the most
    /// time.
    pub fn jump_waiting(&mut self) {
        let visible = self.visible();
        let n = visible.len();
        if n == 0 {
            return;
        }
        for step in 1..=n {
            let pos = (self.cursor + step) % n;
            if matches!(&self.rows[visible[pos]], Row::Window(w) if w.waiting) {
                self.cursor = pos;
                self.preview_scroll = 0;
                return;
            }
        }
        self.status.info("no window is waiting");
    }

    /// Show or hide the selected window's panes.
    ///
    /// `want` of `None` toggles. With the cursor on a pane, collapsing acts on
    /// its parent window — otherwise `h` on a pane row would do nothing, which
    /// reads as a broken key.
    pub fn set_expanded(&mut self, want: Option<bool>) -> bool {
        let target = match self.cursor_row().and_then(|i| self.rows.get(i)) {
            Some(Row::Window(w)) if !w.gone => w.target(),
            Some(Row::Pane(p)) => p.window_target(),
            _ => return false,
        };
        let is_open = self.expanded.contains(&target);
        let open = want.unwrap_or(!is_open);
        if open == is_open {
            return false;
        }
        if open {
            self.expanded.insert(target);
        } else {
            self.expanded.remove(&target);
        }
        self.preview_scroll = 0;
        true
    }

    /// The pane under the cursor, when one is selected.
    pub fn current_pane(&self) -> Option<&PaneRow> {
        match self.cursor_row().and_then(|i| self.rows.get(i)) {
            Some(Row::Pane(p)) => Some(p),
            _ => None,
        }
    }

    /// The session header under the cursor, by name.
    pub fn current_header(&self) -> Option<&str> {
        match self.cursor_row().and_then(|i| self.rows.get(i)) {
            Some(Row::Session { name, .. }) => Some(name),
            _ => None,
        }
    }

    /// The session the cursor is in: its header, or the session of the
    /// window or pane under it.
    pub fn current_session(&self) -> Option<&str> {
        match self.cursor_row().and_then(|i| self.rows.get(i))? {
            Row::Session { name, .. } => Some(name),
            Row::Window(w) => Some(&w.session),
            Row::Pane(p) => Some(&p.session),
            // A remote session's name means nothing to local tmux; the
            // session commands must not find one here.
            Row::Host(_) | Row::RemoteSession { .. } | Row::Remote(_) => None,
        }
    }

    /// Whether a session has a window running, rather than only in the point.
    pub fn session_is_live(&self, name: &str) -> bool {
        self.rows
            .iter()
            .any(|r| matches!(r, Row::Window(w) if !w.gone && w.session == name))
    }

    /// Marked sessions, by name, in tree order.
    pub fn marked_sessions(&self) -> Vec<String> {
        self.rows
            .iter()
            .filter_map(|r| match r {
                Row::Session { name, .. } if self.marks.contains(&session_mark(name)) => {
                    Some(name.clone())
                }
                _ => None,
            })
            .collect()
    }

    /// The running sessions a session command acts on: the marked ones, or
    /// the one the cursor is in.
    ///
    /// The cursor fallback reaches from a window or pane too, not only from
    /// the header: "close the session I am looking at" should not first
    /// require walking up to its label.
    pub fn selected_sessions(&self) -> Vec<String> {
        let marked = self.marked_sessions();
        let chosen = if marked.is_empty() {
            self.current_session()
                .map(|s| vec![s.to_string()])
                .unwrap_or_default()
        } else {
            marked
        };
        chosen
            .into_iter()
            .filter(|s| self.session_is_live(s))
            .collect()
    }

    pub fn current_window(&self) -> Option<&WindowRow> {
        match self.cursor_row().and_then(|i| self.rows.get(i)) {
            Some(Row::Window(w)) => Some(w),
            // A pane belongs to a window; commands that act on windows should
            // still work with the cursor on one of its panes.
            Some(Row::Pane(p)) => self.rows.iter().find_map(|r| match r {
                Row::Window(w) if w.target() == p.window_target() => Some(w),
                _ => None,
            }),
            _ => None,
        }
    }

    /// The exact window row under the cursor, excluding a pane's parent.
    ///
    /// A pane move needs an explicit destination. Treating a pane row as its
    /// parent here would let `J` confirm a window that is not visibly selected.
    pub fn destination_window(&self) -> Option<&WindowRow> {
        match self.cursor_row().and_then(|i| self.rows.get(i)) {
            Some(Row::Window(w)) if !w.gone => Some(w),
            _ => None,
        }
    }

    /// Remember the panes and put the cursor on a usable destination.
    ///
    /// The tree filter is dropped, because a query typed to find the *source*
    /// has no business narrowing the destinations. The cursor stays where it
    /// is when that is already a candidate: you are often standing on the
    /// window you mean, and snapping to the top of the tree would make you
    /// walk all the way back.
    pub fn begin_move(&mut self, panes: Vec<(String, String)>, kind: MoveKind) -> bool {
        if panes.is_empty() {
            return false;
        }
        self.search.clear();
        self.searching = false;
        self.pending_move = Some(PendingMove {
            panes,
            kind,
            destination: None,
        });
        if self.move_destination(0) {
            true
        } else {
            self.pending_move = None;
            false
        }
    }

    /// Move among live window rows while choosing a destination.
    ///
    /// A `delta` of 0 snaps to a valid candidate without moving off one, which
    /// is what entering the mode and typing a filter both need.
    pub fn move_destination(&mut self, delta: isize) -> bool {
        let Some(pending) = self.pending_move.as_ref() else {
            return false;
        };
        let excluded = pending.sole_source().map(str::to_string);

        // Positions in `visible`, not row indices: a filter can be typed while
        // choosing, and the cursor counts visible rows. Conflating the two put
        // the cursor on one window and the pane in another.
        let visible = self.visible();
        let candidates: Vec<(usize, String)> = visible
            .iter()
            .enumerate()
            .filter_map(|(pos, &i)| match &self.rows[i] {
                Row::Window(w) if !w.gone && Some(w.target()) != excluded => {
                    Some((pos, w.target()))
                }
                _ => None,
            })
            .collect();
        if candidates.is_empty() {
            // Nothing to point at — forget the old choice rather than let a
            // refresh chase a destination that is no longer on offer.
            if let Some(moving) = &mut self.pending_move {
                moving.destination = None;
            }
            return false;
        }

        // From a non-candidate row, choose the first one; thereafter j/k wrap
        // only across candidate windows.
        let next = match candidates.iter().position(|(pos, _)| *pos == self.cursor) {
            Some(at) => (at as isize + delta).rem_euclid(candidates.len() as isize) as usize,
            None => 0,
        };
        self.cursor = candidates[next].0;
        self.preview_scroll = 0;
        if let Some(moving) = &mut self.pending_move {
            moving.destination = Some(candidates[next].1.clone());
        }
        true
    }

    /// Mark or unmark whatever is under the cursor.
    ///
    /// On a pane row that is the pane, not its window. `b` and `J` take pane
    /// ids, so marking the parent instead left expanding a window good for
    /// nothing but reading — you could see the three claudes and still only
    /// act on all of them at once.
    pub fn toggle_mark(&mut self) {
        let key = match self.cursor_row().and_then(|i| self.rows.get(i)) {
            Some(Row::Session { name, .. }) => session_mark(name),
            Some(Row::Pane(p)) => p.target().to_string(),
            _ => match self.current_window() {
                Some(w) => w.target(),
                None => return,
            },
        };
        if !self.marks.remove(&key) {
            self.marks.insert(key);
        }
    }

    /// Marked windows that are actually running, in tree order.
    ///
    /// Restore reads `marks` directly, because a window that exists only in
    /// the point is precisely what it brings back. Merge, move and kill need
    /// a live one.
    pub fn marked_live_windows(&self) -> Vec<String> {
        self.rows
            .iter()
            .filter_map(|r| match r {
                Row::Window(w) if !w.gone && self.marks.contains(&w.target()) => Some(w.target()),
                _ => None,
            })
            .collect()
    }

    /// Marked pane ids. Sorted so two runs report the same order.
    ///
    /// Not taken from the rows: a mark survives collapsing its window, and by
    /// then the row it came from is gone. The caller pairs these with their
    /// current window from the live pane list.
    pub fn marked_panes(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .marks
            .iter()
            .filter(|m| m.starts_with('%'))
            .cloned()
            .collect();
        out.sort();
        out
    }

    /// How many panes a pane command would act on: the marked ones, or the
    /// one under the cursor.
    pub fn selected_pane_count(&self) -> usize {
        match self.marked_panes().len() {
            0 => usize::from(self.current_pane().is_some()),
            n => n,
        }
    }

    /// How many live windows a window command would act on.
    pub fn selected_window_count(&self) -> usize {
        match self.marked_live_windows().len() {
            0 => usize::from(self.current_window().is_some_and(|w| !w.gone)),
            n => n,
        }
    }

    /// Whether a floating box is up that owns the keys and the mouse, and
    /// names what it acts on. Polling waits while one is: a reload landing
    /// between the prompt and the key would change what the key acts on.
    pub fn overlay(&self) -> bool {
        self.menu || self.pending_send.is_some()
    }

    /// Running sessions, once each, in tree order.
    pub fn live_session_names(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for row in &self.rows {
            if let Row::Window(w) = row
                && !w.gone
                && !out.contains(&w.session)
            {
                out.push(w.session.clone());
            }
        }
        out
    }

    /// Sessions with at least one window still running.
    ///
    /// Counted from the tree rather than asked of tmux: the menu is redrawn
    /// on every keystroke, and a session header can exist for a session that
    /// only the restore point has.
    pub fn live_sessions(&self) -> usize {
        let mut seen: Vec<&str> = Vec::new();
        for row in &self.rows {
            if let Row::Window(w) = row
                && !w.gone
                && !seen.contains(&w.session.as_str())
            {
                seen.push(&w.session);
            }
        }
        seen.len()
    }

    /// How many windows, panes and sessions are marked, for the header.
    pub fn mark_counts(&self) -> (usize, usize, usize) {
        let panes = self.marks.iter().filter(|m| m.starts_with('%')).count();
        let sessions = self.marks.iter().filter(|m| m.starts_with('=')).count();
        (self.marks.len() - panes - sessions, panes, sessions)
    }

    /// Mark every window that differs from the point — the usual intent when
    /// restoring, and tedious to do row by row.
    pub fn mark_all_changed(&mut self) {
        for row in &self.rows {
            if let Row::Window(w) = row
                && w.change != Change::Same
            {
                self.marks.insert(w.target());
            }
        }
    }

    pub fn clear_marks(&mut self) {
        self.marks.clear();
    }

    /// Drop just the marks a command has consumed.
    ///
    /// Not `clear_marks`: a selection can hold windows staged for `r` and
    /// panes staged for `J` at once, and a pane move that wiped the restore
    /// selection would undo work the user had no reason to expect to lose.
    pub fn unmark(&mut self, keys: &[String]) {
        for key in keys {
            self.marks.remove(key);
        }
    }

    /// Move to the next or previous restore point.
    pub fn cycle_point(&mut self, delta: isize) -> bool {
        if self.points.is_empty() {
            return false;
        }
        let next =
            (self.point_index as isize + delta).clamp(0, self.points.len() as isize - 1) as usize;
        if next == self.point_index {
            return false;
        }
        self.point_index = next;
        true
    }
}

/// Build the tree: a session header followed by its windows, plus any windows
/// that exist only in the restore point.
fn build_rows(
    panes: &[tmux::Pane],
    diff: &Diff,
    pending: &std::collections::HashMap<String, notify::Entry>,
    tree: &proc::Tree,
    expanded: &std::collections::HashSet<String>,
) -> Vec<Row> {
    let mut rows = Vec::new();
    let mut sessions: Vec<&str> = Vec::new();
    for w in &diff.windows {
        if !sessions.contains(&w.session.as_str()) {
            sessions.push(&w.session);
        }
    }

    for session in sessions {
        let windows: Vec<&crate::layout::diff::WindowDiff> = diff
            .windows
            .iter()
            .filter(|w| w.session == session)
            .collect();
        rows.push(Row::Session {
            name: session.to_string(),
            windows: windows.len(),
        });

        for w in windows {
            // A removed window has no live panes to read state from.
            let live: Vec<&tmux::Pane> = panes
                .iter()
                .filter(|p| p.session == w.session && p.window_index == w.index)
                .collect();
            // State and session id must come from the same pane. The window
            // options are last-writer values, so pairing one with the first
            // pane's id can hide a waiting fork.
            let running: Vec<&tmux::Pane> = live
                .iter()
                .copied()
                .filter(|p| tree.find_descendant(p.pid, |c| c == "claude").is_some())
                .collect();
            let running_claude = !running.is_empty();
            let blocked = running.iter().copied().find(|p| {
                p.claude_state() == "waiting"
                    && pending
                        .get(p.claude_session())
                        .is_some_and(|e| e.kind.blocking())
            });
            let representative = blocked
                .or_else(|| running.iter().copied().find(|p| p.active))
                .or_else(|| running.first().copied());
            let cc_session = representative
                .map(|p| p.claude_session().to_string())
                .unwrap_or_default();
            let state = representative
                .map(|p| p.claude_state().to_string())
                .unwrap_or_default();
            let waiting = blocked.is_some();

            let target = format!("{}:{}", w.session, w.index);
            rows.push(Row::Window(WindowRow {
                session: w.session.clone(),
                index: w.index,
                name: w.name.clone(),
                panes: live.len(),
                state,
                cc_session,
                waiting,
                running_claude,
                change: w.change,
                reasons: w.reasons.clone(),
                gone: w.change == Change::Removed,
            }));

            if expanded.contains(&target) {
                for p in &live {
                    rows.push(Row::Pane(PaneRow {
                        session: p.session.clone(),
                        window_index: p.window_index,
                        index: p.pane_index,
                        pane_id: p.pane_id.clone(),
                        // Through the process tree, like `save` — the shell
                        // name a pane reports says nothing about what is
                        // running in it.
                        command: crate::collect::command::for_pane(p.pid, tree, |pid| {
                            tree.args(pid)
                        })
                        .unwrap_or_default(),
                        path: p.path.clone(),
                        active: p.active,
                    }));
                }
            }
        }
    }
    rows
}

/// Whether this binary is older than the source it was built from.
///
/// Only meaningful when run from a checkout — a released binary has no
/// repository to compare against and reports nothing. One `git` call, 40–60 ms
/// on the reference machine: the TUI runs it beside the first frame rather
/// than before it, and `Model::new` leaves the field empty.
pub(super) fn check_build() -> Option<String> {
    let built = env!("TMC_COMMIT");
    if built == "unknown" {
        return None;
    }
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    if !manifest.join(".git").exists() {
        return None;
    }
    let head = crate::collect::cmd::run(
        "git",
        &["-C", manifest.to_str()?, "describe", "--always", "--dirty"],
        crate::collect::cmd::FAST,
    )
    .ok()?;
    staleness(built, head.trim())
}

/// Describe the gap between the binary's commit and the source's, if any.
///
/// Compares commits, not strings: `-dirty` means uncommitted edits, which is
/// the normal state while working and says nothing about whether the binary is
/// current. Only a different commit is real staleness.
fn staleness(built: &str, source: &str) -> Option<String> {
    fn commit_of(s: &str) -> &str {
        s.trim_end_matches("-dirty")
    }
    let (built_at, source_at) = (commit_of(built), commit_of(source));
    (built_at != source_at).then(|| format!("{built_at}, source is {source_at}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::diff::WindowDiff;
    use std::collections::HashMap;

    fn window_diff(session: &str, index: u32, name: &str, change: Change) -> WindowDiff {
        WindowDiff {
            session: session.into(),
            index,
            name: name.into(),
            change,
            reasons: Vec::new(),
        }
    }

    fn live_pane(session: &str, win: u32, name: &str, state: &str, cc: &str) -> tmux::Pane {
        tmux::Pane {
            session: session.into(),
            session_attached: true,
            window_index: win,
            window_id: format!("@{win}"),
            window_name: name.into(),
            window_layout: "abcd,80x24,0,0".into(),
            window_active: false,
            pane_index: 1,
            pane_id: format!("%{win}"),
            pid: 100,
            path: "/tmp".into(),
            current_command: "fish".into(),
            active: false,
            pane_cc_session: cc.into(),
            cc_session: cc.into(),
            cc_state: state.into(),
            pane_cc_state: state.into(),
            dead: false,
        }
    }

    fn pending_with(session: &str, kind: notify::Kind) -> HashMap<String, notify::Entry> {
        let mut map = HashMap::new();
        map.insert(
            session.to_string(),
            notify::Entry {
                at: "2026-08-30T00:00:00".into(),
                session_id: session.into(),
                cwd: "/tmp".into(),
                kind,
                message: String::new(),
            },
        );
        map
    }

    fn empty_tree() -> proc::Tree {
        proc::Tree::parse_for_test("1 0 launchd\n")
    }

    /// A tree where `live_pane`'s pid (100) has a claude under it.
    ///
    /// Most state assertions need this now: a window with no claude in its
    /// process tree reports no state at all, since `@cc_state` outlives the
    /// session that published it.
    fn claude_tree() -> proc::Tree {
        proc::Tree::parse_for_test("1 0 launchd\n100 1 fish\n200 100 claude\n")
    }

    fn model_with(rows: Vec<Row>) -> Model {
        let mut m = Model::new(Vec::new());
        m.rows = rows;
        m
    }

    #[test]
    fn a_session_header_precedes_its_windows() {
        let panes = vec![live_pane("projects", 1, "alpha", "", "")];
        let diff = Diff {
            windows: vec![window_diff("projects", 1, "alpha", Change::Same)],
        };
        let rows = build_rows(
            &panes,
            &diff,
            &HashMap::new(),
            &empty_tree(),
            &Default::default(),
        );

        assert!(matches!(&rows[0], Row::Session { name, windows: 1 } if name == "projects"));
        assert!(matches!(&rows[1], Row::Window(w) if w.name == "alpha"));
    }

    #[test]
    fn waiting_needs_both_the_state_and_a_queue_entry() {
        // A stale @cc_state alone must not show a window as blocked; the queue
        // is what records that a human is actually holding it up.
        let panes = vec![live_pane("projects", 1, "alpha", "waiting", "sess-a")];
        let diff = Diff {
            windows: vec![window_diff("projects", 1, "alpha", Change::Same)],
        };

        let without = build_rows(
            &panes,
            &diff,
            &HashMap::new(),
            &claude_tree(),
            &Default::default(),
        );
        assert!(matches!(&without[1], Row::Window(w) if !w.waiting));

        let with = build_rows(
            &panes,
            &diff,
            &pending_with("sess-a", notify::Kind::Idle),
            &claude_tree(),
            &Default::default(),
        );
        assert!(matches!(&with[1], Row::Window(w) if w.waiting));
    }

    #[test]
    fn a_waiting_fork_is_visible_when_it_is_not_the_first_pane() {
        let mut parent = live_pane("projects", 1, "alpha", "working", "parent");
        parent.pid = 100;
        parent.pane_index = 1;
        parent.pane_id = "%1".into();
        let mut fork = live_pane("projects", 1, "alpha", "waiting", "fork");
        fork.pid = 300;
        fork.pane_index = 2;
        fork.pane_id = "%2".into();
        let panes = vec![parent, fork];
        let diff = Diff {
            windows: vec![window_diff("projects", 1, "alpha", Change::Same)],
        };
        let tree = proc::Tree::parse_for_test(
            "1 0 launchd\n100 1 fish\n200 100 claude\n300 1 fish\n400 300 claude\n",
        );

        let rows = build_rows(
            &panes,
            &diff,
            &pending_with("fork", notify::Kind::Idle),
            &tree,
            &Default::default(),
        );
        let Row::Window(w) = &rows[1] else {
            panic!("expected a window row")
        };
        assert!(w.waiting);
        assert_eq!(w.state, "waiting");
        assert_eq!(w.cc_session, "fork");
    }

    #[test]
    fn a_state_with_no_claude_behind_it_is_dropped() {
        // @cc_state is published by a hook and nothing retires it when the
        // session dies without a SessionEnd — killed, crashed, lost to a
        // reboot. Measured on a live server: windows advertising `waiting`
        // for 35 hours. The process table is the tiebreaker.
        let panes = vec![live_pane("projects", 1, "alpha", "waiting", "sess-a")];
        let diff = Diff {
            windows: vec![window_diff("projects", 1, "alpha", Change::Same)],
        };

        let rows = build_rows(
            &panes,
            &diff,
            &pending_with("sess-a", notify::Kind::Idle),
            &empty_tree(), // no claude under the pane
            &Default::default(),
        );
        let Row::Window(w) = &rows[1] else {
            panic!("expected a window row")
        };
        assert!(!w.running_claude);
        assert_eq!(w.state, "", "a leftover state is not a status");
        assert!(!w.waiting, "and it must not count toward the waiting total");
    }

    #[test]
    fn a_claude_the_hooks_never_reached_is_still_marked() {
        // The other direction: a window running claude with no state ever
        // published — a session resumed outside tmux, or one yet to take its
        // first turn. Blank would file it with the shell windows.
        let panes = vec![live_pane("projects", 1, "alpha", "", "")];
        let diff = Diff {
            windows: vec![window_diff("projects", 1, "alpha", Change::Same)],
        };

        let rows = build_rows(
            &panes,
            &diff,
            &HashMap::new(),
            &claude_tree(),
            &Default::default(),
        );
        let Row::Window(w) = &rows[1] else {
            panic!("expected a window row")
        };
        assert!(w.running_claude);
        assert_eq!(w.state_glyph(), '.');
    }

    #[test]
    fn a_finished_agent_does_not_count_as_waiting() {
        let panes = vec![live_pane("projects", 1, "alpha", "waiting", "sess-a")];
        let diff = Diff {
            windows: vec![window_diff("projects", 1, "alpha", Change::Same)],
        };
        let rows = build_rows(
            &panes,
            &diff,
            &pending_with("sess-a", notify::Kind::AgentDone),
            &empty_tree(),
            &Default::default(),
        );
        assert!(matches!(&rows[1], Row::Window(w) if !w.waiting));
    }

    #[test]
    fn a_session_header_is_selectable_and_marks_the_session() {
        let mut m = model_with(vec![
            Row::Session {
                name: "projects".into(),
                windows: 1,
            },
            Row::Window(WindowRow {
                session: "projects".into(),
                index: 1,
                name: "alpha".into(),
                panes: 1,
                state: String::new(),
                cc_session: String::new(),
                waiting: false,
                running_claude: false,
                change: Change::Same,
                reasons: Vec::new(),
                gone: false,
            }),
        ]);
        m.cursor = 0;
        m.move_cursor(0);
        assert_eq!(m.cursor, 0, "the header is what session commands act on");
        assert_eq!(m.current_header(), Some("projects"));
        assert_eq!(m.current_session(), Some("projects"));

        m.toggle_mark();
        assert!(m.marks.contains("=projects"), "marks: {:?}", m.marks);
        assert_eq!(m.mark_counts(), (0, 0, 1));
        assert_eq!(m.marked_sessions(), vec!["projects".to_string()]);
    }

    fn session_rows() -> Vec<Row> {
        let win = |session: &str, index: u32, gone: bool| {
            Row::Window(WindowRow {
                session: session.into(),
                index,
                name: format!("w{index}"),
                panes: 1,
                state: String::new(),
                cc_session: String::new(),
                waiting: false,
                running_claude: false,
                change: if gone { Change::Removed } else { Change::Same },
                reasons: Vec::new(),
                gone,
            })
        };
        vec![
            Row::Session {
                name: "alpha".into(),
                windows: 2,
            },
            win("alpha", 1, false),
            win("alpha", 2, true),
            Row::Session {
                name: "beta".into(),
                windows: 1,
            },
            win("beta", 1, false),
            // Only in the point: the whole session is gone.
            Row::Session {
                name: "gamma".into(),
                windows: 2,
            },
            win("gamma", 1, true),
            win("gamma", 2, true),
        ]
    }

    #[test]
    fn session_commands_fall_back_to_the_cursors_session() {
        let mut m = model_with(session_rows());
        m.cursor = 4; // beta:1
        assert_eq!(m.selected_sessions(), vec!["beta".to_string()]);

        // Marks win over the cursor, and a session that is not running is
        // nothing to close.
        m.marks.insert(session_mark("alpha"));
        m.marks.insert(session_mark("gamma"));
        assert_eq!(m.selected_sessions(), vec!["alpha".to_string()]);
        assert_eq!(m.live_sessions(), 2);
    }

    #[test]
    fn a_session_mark_survives_a_refresh_while_its_header_is_listed() {
        let mut m = model_with(session_rows());
        m.marks.insert(session_mark("gamma"));
        m.marks.insert(session_mark("vanished"));
        m.prune_marks(&[]);
        assert!(m.marks.contains("=gamma"));
        assert!(!m.marks.contains("=vanished"));
    }

    #[test]
    fn focus_lands_on_the_window_it_names() {
        let win = |session: &str, index: u32, name: &str, gone: bool| {
            Row::Window(WindowRow {
                session: session.into(),
                index,
                name: name.into(),
                panes: 1,
                state: String::new(),
                cc_session: String::new(),
                waiting: false,
                running_claude: false,
                change: Change::Same,
                reasons: Vec::new(),
                gone,
            })
        };
        let mut m = model_with(vec![
            Row::Session {
                name: "projects".into(),
                windows: 2,
            },
            win("projects", 1, "alpha", false),
            win("projects", 2, "beta", false),
        ]);

        assert!(m.focus("projects:2"));
        assert_eq!(m.cursor, 2);
    }

    #[test]
    fn focus_reports_a_miss_and_leaves_the_cursor_alone() {
        // The summoning window can be absent from the tree — the popup was
        // opened from a session the search has filtered away. Moving the
        // cursor somewhere arbitrary would be worse than not moving it.
        let mut m = model_with(vec![Row::Window(WindowRow {
            session: "projects".into(),
            index: 1,
            name: "alpha".into(),
            panes: 1,
            state: String::new(),
            cc_session: String::new(),
            waiting: false,
            running_claude: false,
            change: Change::Same,
            reasons: Vec::new(),
            gone: false,
        })]);
        m.cursor = 0;

        assert!(!m.focus("other:9"));
        assert_eq!(m.cursor, 0);
    }

    #[test]
    fn focus_ignores_a_window_that_only_exists_in_the_point() {
        // A `gone` row cannot be switched to, so focusing it would put the
        // panel on a window the user cannot reach.
        let mut m = model_with(vec![
            Row::Window(WindowRow {
                session: "projects".into(),
                index: 1,
                name: "alpha".into(),
                panes: 1,
                state: String::new(),
                cc_session: String::new(),
                waiting: false,
                running_claude: false,
                change: Change::Same,
                reasons: Vec::new(),
                gone: false,
            }),
            Row::Window(WindowRow {
                session: "projects".into(),
                index: 2,
                name: "beta".into(),
                panes: 1,
                state: String::new(),
                cc_session: String::new(),
                waiting: false,
                running_claude: false,
                change: Change::Removed,
                reasons: Vec::new(),
                gone: true,
            }),
        ]);
        m.cursor = 0;

        assert!(!m.focus("projects:2"));
        assert_eq!(m.cursor, 0);
    }

    #[test]
    fn jump_waiting_wraps_around_the_list() {
        let mk = |name: &str, waiting: bool| {
            Row::Window(WindowRow {
                session: "projects".into(),
                index: 1,
                name: name.into(),
                panes: 1,
                state: if waiting {
                    "waiting".into()
                } else {
                    String::new()
                },
                cc_session: String::new(),
                waiting,
                running_claude: waiting,
                change: Change::Same,
                reasons: Vec::new(),
                gone: false,
            })
        };
        let mut m = model_with(vec![mk("a", true), mk("b", false), mk("c", false)]);
        m.cursor = 1;
        m.jump_waiting();
        assert_eq!(
            m.cursor, 0,
            "should wrap past the end to find the waiting one"
        );
    }

    #[test]
    fn jump_waiting_says_so_when_nothing_is_blocked() {
        let mut m = model_with(vec![Row::Window(WindowRow {
            session: "projects".into(),
            index: 1,
            name: "alpha".into(),
            panes: 1,
            state: String::new(),
            cc_session: String::new(),
            waiting: false,
            running_claude: false,
            change: Change::Same,
            reasons: Vec::new(),
            gone: false,
        })]);
        m.jump_waiting();
        assert_eq!(m.cursor, 0);
        assert!(m.status.contains("no window is waiting"));
    }

    #[test]
    fn marking_toggles_and_mark_all_takes_only_the_changed() {
        let mk = |index: u32, change: Change| {
            Row::Window(WindowRow {
                session: "projects".into(),
                index,
                name: format!("w{index}"),
                panes: 1,
                state: String::new(),
                cc_session: String::new(),
                waiting: false,
                running_claude: false,
                change,
                reasons: Vec::new(),
                gone: false,
            })
        };
        let mut m = model_with(vec![
            mk(1, Change::Same),
            mk(2, Change::Modified),
            mk(3, Change::Added),
        ]);

        m.cursor = 0;
        m.toggle_mark();
        assert!(m.marks.contains("projects:1"));
        m.toggle_mark();
        assert!(m.marks.is_empty(), "toggling twice clears it");

        m.mark_all_changed();
        assert_eq!(m.marks.len(), 2, "the unchanged window is left alone");
        assert!(m.marks.contains("projects:2") && m.marks.contains("projects:3"));
    }

    #[test]
    fn the_fingerprint_changes_only_when_the_display_would() {
        let row = |state: &str| {
            Row::Window(WindowRow {
                session: "projects".into(),
                index: 1,
                name: "alpha".into(),
                panes: 1,
                state: state.into(),
                cc_session: String::new(),
                waiting: false,
                running_claude: false,
                change: Change::Same,
                reasons: Vec::new(),
                gone: false,
            })
        };
        let a = model_with(vec![row("working")]);
        let same = model_with(vec![row("working")]);
        let changed = model_with(vec![row("waiting")]);

        assert_eq!(a.fingerprint(), same.fingerprint());
        assert_ne!(a.fingerprint(), changed.fingerprint());
    }

    #[test]
    fn expanding_a_window_lists_its_panes_with_their_ids() {
        // `break-pane` and `join-pane` take a pane, not a window. Addressing
        // them by window made tmux use its active pane, so the thing that
        // moved was not the thing on screen.
        let panes = vec![
            live_pane("projects", 1, "alpha", "", ""),
            live_pane("projects", 1, "alpha", "", ""),
        ];
        let diff = Diff {
            windows: vec![window_diff("projects", 1, "alpha", Change::Same)],
        };
        let mut expanded = std::collections::HashSet::new();
        expanded.insert("projects:1".to_string());

        let rows = build_rows(&panes, &diff, &HashMap::new(), &empty_tree(), &expanded);
        let pane_rows: Vec<&PaneRow> = rows
            .iter()
            .filter_map(|r| match r {
                Row::Pane(p) => Some(p),
                _ => None,
            })
            .collect();

        assert_eq!(pane_rows.len(), 2);
        assert!(
            pane_rows[0].target().starts_with('%'),
            "addressed by pane id"
        );
        assert_eq!(pane_rows[0].window_target(), "projects:1");
    }

    #[test]
    fn a_collapsed_window_lists_no_panes() {
        let panes = vec![live_pane("projects", 1, "alpha", "", "")];
        let diff = Diff {
            windows: vec![window_diff("projects", 1, "alpha", Change::Same)],
        };
        let rows = build_rows(
            &panes,
            &diff,
            &HashMap::new(),
            &empty_tree(),
            &Default::default(),
        );
        assert!(!rows.iter().any(|r| matches!(r, Row::Pane(_))));
    }

    #[test]
    fn collapsing_from_a_pane_row_acts_on_its_window() {
        // Otherwise `h` with the cursor on a pane does nothing, which reads as
        // a broken key.
        let mut m = model_with(vec![
            Row::Window(WindowRow {
                session: "projects".into(),
                index: 1,
                name: "alpha".into(),
                panes: 2,
                state: String::new(),
                cc_session: String::new(),
                waiting: false,
                running_claude: false,
                change: Change::Same,
                reasons: Vec::new(),
                gone: false,
            }),
            Row::Pane(PaneRow {
                session: "projects".into(),
                window_index: 1,
                index: 1,
                pane_id: "%1".into(),
                command: "ghx".into(),
                path: "/tmp".into(),
                active: true,
            }),
        ]);
        m.expanded.insert("projects:1".into());
        m.cursor = 1; // on the pane

        assert!(m.set_expanded(Some(false)));
        assert!(!m.expanded.contains("projects:1"));
    }

    #[test]
    fn a_window_command_still_works_with_the_cursor_on_a_pane() {
        // Marking, restoring and killing act on windows; the cursor sitting on
        // one of its panes should not disable them.
        let mut m = model_with(vec![
            Row::Window(WindowRow {
                session: "projects".into(),
                index: 1,
                name: "alpha".into(),
                panes: 1,
                state: String::new(),
                cc_session: String::new(),
                waiting: false,
                running_claude: false,
                change: Change::Same,
                reasons: Vec::new(),
                gone: false,
            }),
            Row::Pane(PaneRow {
                session: "projects".into(),
                window_index: 1,
                index: 1,
                pane_id: "%1".into(),
                command: "ghx".into(),
                path: "/tmp".into(),
                active: true,
            }),
        ]);
        m.cursor = 1;
        assert_eq!(
            m.current_window().map(|w| w.name.clone()),
            Some("alpha".into()),
        );
        assert_eq!(
            m.current_pane().map(|p| p.pane_id.clone()),
            Some("%1".into())
        );
    }

    #[test]
    fn searching_matches_a_pane_on_what_it_is_running() {
        // Window names repeat; `ccproxy claude --resume …` does not.
        let mut m = model_with(vec![
            Row::Pane(PaneRow {
                session: "projects".into(),
                window_index: 1,
                index: 1,
                pane_id: "%1".into(),
                command: "ccproxy claude".into(),
                path: "/tmp".into(),
                active: true,
            }),
            Row::Pane(PaneRow {
                session: "projects".into(),
                window_index: 1,
                index: 2,
                pane_id: "%2".into(),
                command: "ghx".into(),
                path: "/tmp".into(),
                active: false,
            }),
        ]);
        for c in "ccp".chars() {
            m.search_push(c);
        }
        assert_eq!(
            m.current_pane().map(|p| p.pane_id.clone()),
            Some("%1".into())
        );
    }

    #[test]
    fn searching_ranks_windows_and_drops_the_headers() {
        let mk = |name: &str| {
            Row::Window(WindowRow {
                session: "projects".into(),
                index: 1,
                name: name.into(),
                panes: 1,
                state: String::new(),
                cc_session: String::new(),
                waiting: false,
                running_claude: false,
                change: Change::Same,
                reasons: Vec::new(),
                gone: false,
            })
        };
        let mut m = model_with(vec![
            Row::Session {
                name: "projects".into(),
                windows: 3,
            },
            mk("cohome"),
            mk("right-sizing"),
            mk("binpack"),
        ]);

        // Initials, which is how a 27-window list is actually navigated.
        for c in "bnp".chars() {
            m.search_push(c);
        }
        let visible = m.visible();
        assert_eq!(visible.len(), 1, "only binpack matches bnp");
        assert!(matches!(&m.rows[visible[0]], Row::Window(w) if w.name == "binpack"));
        assert_eq!(
            m.current_window().map(|w| w.name.clone()),
            Some("binpack".into())
        );
    }

    #[test]
    fn the_cursor_follows_the_filtered_list_not_the_full_one() {
        // The cursor indexes visible rows; treating it as an index into `rows`
        // would select whatever happens to sit at that position instead.
        let mk = |name: &str| {
            Row::Window(WindowRow {
                session: "projects".into(),
                index: 1,
                name: name.into(),
                panes: 1,
                state: String::new(),
                cc_session: String::new(),
                waiting: false,
                running_claude: false,
                change: Change::Same,
                reasons: Vec::new(),
                gone: false,
            })
        };
        let mut m = model_with(vec![mk("alpha"), mk("beta"), mk("gamma")]);
        m.cursor = 2;

        for c in "be".chars() {
            m.search_push(c);
        }
        assert_eq!(
            m.current_window().map(|w| w.name.clone()),
            Some("beta".into()),
            "the cursor reset onto the one match",
        );
    }

    #[test]
    fn a_binary_from_an_older_commit_is_reported() {
        // The failure this exists to catch: fuzzy search was written, tested
        // and committed, but ~/.local/bin held the previous build, so pressing
        // `/` did nothing and the code looked wrong.
        assert_eq!(
            staleness("211e537", "d029676"),
            Some("211e537, source is d029676".into()),
        );
    }

    #[test]
    fn uncommitted_edits_alone_are_not_staleness() {
        // The normal state while working; warning here would train the eye to
        // ignore the line.
        assert_eq!(staleness("211e537", "211e537-dirty"), None);
        assert_eq!(staleness("211e537-dirty", "211e537"), None);
        assert_eq!(staleness("211e537", "211e537"), None);
    }

    #[test]
    fn pane_move_visits_only_other_live_windows() {
        let window = |session: &str, index: u32, name: &str, gone: bool| {
            Row::Window(WindowRow {
                session: session.into(),
                index,
                name: name.into(),
                panes: 1,
                state: String::new(),
                cc_session: String::new(),
                waiting: false,
                running_claude: false,
                change: Change::Same,
                reasons: Vec::new(),
                gone,
            })
        };
        let mut m = model_with(vec![
            Row::Session {
                name: "projects".into(),
                windows: 3,
            },
            window("projects", 1, "source", false),
            Row::Pane(PaneRow {
                session: "projects".into(),
                window_index: 1,
                index: 1,
                pane_id: "%11".into(),
                command: "claude".into(),
                path: "/src".into(),
                active: true,
            }),
            window("projects", 2, "first", false),
            window("projects", 3, "gone", true),
            Row::Session {
                name: "tooling".into(),
                windows: 1,
            },
            window("tooling", 1, "second", false),
        ]);

        assert!(m.begin_move(vec![("%11".into(), "projects:1".into())], MoveKind::Panes));
        assert_eq!(
            m.destination_window().map(WindowRow::target),
            Some("projects:2".into()),
            "the source, its pane row and the gone window are skipped",
        );
        assert_eq!(
            m.pending_move
                .as_ref()
                .and_then(|moving| moving.destination.as_deref()),
            Some("projects:2"),
            "the target is remembered independently of the cursor row",
        );

        m.move_destination(1);
        assert_eq!(
            m.destination_window().map(WindowRow::target),
            Some("tooling:1".into()),
            "a window in another session is a valid destination",
        );
        assert_eq!(
            m.pending_move
                .as_ref()
                .and_then(|moving| moving.destination.as_deref()),
            Some("tooling:1"),
        );
        m.move_destination(1);
        assert_eq!(
            m.destination_window().map(WindowRow::target),
            Some("projects:2".into()),
            "destination selection wraps",
        );
    }

    /// A session, two of its windows and a pane in each — enough to mark
    /// across windows and merge them.
    fn two_windows_with_panes() -> Model {
        let window = |index: u32, name: &str| {
            Row::Window(WindowRow {
                session: "projects".into(),
                index,
                name: name.into(),
                panes: 1,
                state: String::new(),
                cc_session: String::new(),
                waiting: false,
                running_claude: false,
                change: Change::Same,
                reasons: Vec::new(),
                gone: false,
            })
        };
        let pane = |window_index: u32, id: &str| {
            Row::Pane(PaneRow {
                session: "projects".into(),
                window_index,
                index: 1,
                pane_id: id.into(),
                command: "claude".into(),
                path: "/src".into(),
                active: true,
            })
        };
        model_with(vec![
            Row::Session {
                name: "projects".into(),
                windows: 2,
            },
            window(1, "alpha"),
            pane(1, "%11"),
            window(2, "beta"),
            pane(2, "%22"),
        ])
    }

    #[test]
    fn a_mark_on_a_pane_row_selects_the_pane_not_its_window() {
        // `b` and `J` take pane ids. Marking the parent window instead made
        // expanding good for nothing but reading.
        let mut m = two_windows_with_panes();
        m.cursor = 2; // the pane under projects:1
        m.toggle_mark();

        assert_eq!(m.marked_panes(), vec!["%11".to_string()]);
        assert!(
            m.marked_live_windows().is_empty(),
            "the window it lives in was not marked"
        );
        assert_eq!(m.mark_counts(), (0, 1, 0));

        m.toggle_mark();
        assert!(m.marks.is_empty(), "the same key unmarks it");
    }

    #[test]
    fn a_mark_on_a_window_row_still_selects_the_window() {
        let mut m = two_windows_with_panes();
        m.cursor = 1;
        m.toggle_mark();

        assert_eq!(m.marked_live_windows(), vec!["projects:1".to_string()]);
        assert!(m.marked_panes().is_empty());
    }

    #[test]
    fn a_gone_window_is_marked_for_restore_but_never_for_surgery() {
        // `r` exists to bring back a window the server does not have; merge,
        // move and kill have nothing to act on.
        let mut m = two_windows_with_panes();
        if let Row::Window(w) = &mut m.rows[1] {
            w.gone = true;
        }
        m.cursor = 1;
        m.toggle_mark();

        assert!(m.marks.contains("projects:1"), "restore still sees it");
        assert!(m.marked_live_windows().is_empty());
    }

    #[test]
    fn a_move_starts_on_the_window_the_cursor_is_already_on() {
        // You mark the panes, walk to the window they should go to, then
        // press x j. Snapping back to the top of the tree would undo that walk.
        let mut m = two_windows_with_panes();
        m.cursor = 3; // projects:2

        assert!(m.begin_move(
            vec![
                ("%11".into(), "projects:1".into()),
                ("%22".into(), "projects:2".into()),
            ],
            MoveKind::Panes
        ));
        assert_eq!(
            m.destination_window().map(WindowRow::target),
            Some("projects:2".into()),
        );
    }

    #[test]
    fn destinations_can_be_narrowed_by_typing() {
        // With 28 windows open, walking to the destination with j/k is the
        // slow half of the move. The cursor counts *visible* rows, so a
        // filter that shifts them must not leave the choice pointing at a
        // different window than the one under the cursor.
        let mut m = two_windows_with_panes();
        assert!(m.begin_move(vec![("%11".into(), "projects:1".into())], MoveKind::Panes));

        for c in "beta".chars() {
            m.search_push(c);
        }
        m.move_destination(0);

        assert_eq!(
            m.destination_window().map(WindowRow::target),
            Some("projects:2".into()),
            "the cursor is on the window the filter left",
        );
        assert_eq!(
            m.pending_move
                .as_ref()
                .and_then(|moving| moving.destination.as_deref()),
            Some("projects:2"),
            "and the remembered target agrees with it",
        );
    }

    #[test]
    fn a_refresh_forgets_marks_whose_pane_or_window_is_gone() {
        // Merging a window away, or killing one elsewhere, must not leave a
        // mark behind counting towards the next `x`.
        let mut m = Model::new(Vec::new());
        m.marks.insert("projects:1".into());
        m.marks.insert("projects:9".into());
        m.marks.insert("%11".into());
        m.marks.insert("%99".into());

        let panes = vec![live_pane("projects", 1, "alpha", "", "")];
        let saved = Vec::new();
        let tree = empty_tree();
        m.refresh(&panes, &saved, &tree, &HashMap::new());

        // `live_pane` numbers its pane `%<window>`, so `%1` is the live one.
        assert!(m.marks.contains("projects:1"), "the window is still there");
        assert!(!m.marks.contains("projects:9"), "that window is not");
        assert!(!m.marks.contains("%11"), "nor is that pane");
        assert!(!m.marks.contains("%99"));
    }

    #[test]
    fn an_empty_tree_never_clears_the_selection() {
        // One failed tmux read must not discard a selection that took a
        // minute to build.
        let mut m = Model::new(Vec::new());
        m.marks.insert("projects:1".into());
        m.marks.insert("%11".into());

        m.refresh(&[], &[], &empty_tree(), &HashMap::new());

        assert_eq!(m.marks.len(), 2);
    }

    #[test]
    fn pane_move_is_not_started_without_another_live_window() {
        let mut m = model_with(vec![Row::Window(WindowRow {
            session: "projects".into(),
            index: 1,
            name: "only".into(),
            panes: 1,
            state: String::new(),
            cc_session: String::new(),
            waiting: false,
            running_claude: false,
            change: Change::Same,
            reasons: Vec::new(),
            gone: false,
        })]);

        assert!(!m.begin_move(vec![("%11".into(), "projects:1".into())], MoveKind::Panes));
        assert!(
            m.pending_move.is_none(),
            "no half-entered selection mode remains"
        );
    }

    #[test]
    fn state_glyphs_are_readable_without_colour() {
        let mk = |state: &str| WindowRow {
            session: "s".into(),
            index: 1,
            name: "w".into(),
            panes: 1,
            state: state.into(),
            cc_session: String::new(),
            waiting: false,
            running_claude: false,
            change: Change::Same,
            reasons: Vec::new(),
            gone: false,
        };
        assert_eq!(mk("waiting").state_glyph(), '?');
        assert_eq!(mk("working").state_glyph(), '*');
        assert_eq!(mk("done").state_glyph(), '+');
        assert_eq!(mk("").state_glyph(), ' ');

        // A running claude with no published state gets its own mark rather
        // than passing for a plain shell window.
        let unreached = WindowRow {
            running_claude: true,
            ..mk("")
        };
        assert_eq!(unreached.state_glyph(), '.');
    }
}

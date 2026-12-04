//! Other machines' tmux servers in the tree.
//!
//! View and switch only. A remote window is its own row type rather than a
//! `WindowRow` with a host on it: every window, pane and session command
//! (kill, merge, move, restore) matches `Row::Window`/`Row::Pane`/
//! `Row::Session` and runs *local* tmux on the target it finds there, and a
//! remote `work:2` handed to them would close or move the local `work:2`.
//! With separate variants they cannot see remote rows at all.
//!
//! Remote rows are not diffed against a restore point either — restore
//! points describe this machine.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::model::{Model, Row};
use super::render::{pad, short_id, truncate};
use crate::collect::remote::Reading;

/// One configured host and what was last read from it.
#[derive(Clone, Debug, PartialEq)]
pub struct Host {
    pub name: String,
    pub windows: Vec<RemoteWindow>,
    pub status: Status,
    /// What each window shows, by `session:index`, from the same reading.
    pub captures: std::collections::HashMap<String, String>,
}

impl Host {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            windows: Vec::new(),
            status: Status::Connecting,
            captures: Default::default(),
        }
    }

    /// Show the reading kept on disk until a live one lands, so the popup
    /// lists the host the moment it opens.
    pub fn load_cached(&mut self, reading: Reading, age_secs: u64) {
        self.update(Ok(reading));
        if self.status == Status::Ok {
            self.status = Status::Cached(age_secs);
        }
    }

    /// Take a reading, or the error that came instead of one.
    ///
    /// A failed read keeps the windows from the last good one, marked stale:
    /// one dropped packet through a proxy should not empty the list and then
    /// refill it five seconds later.
    pub fn update(&mut self, reading: anyhow::Result<Reading>) {
        match reading {
            Ok(r) => {
                self.windows = windows(&self.name, &r);
                self.captures = r.captures;
                self.status = if r.no_server {
                    Status::NoServer
                } else {
                    Status::Ok
                };
            }
            Err(e) => self.status = Status::Error(format!("{e:#}")),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    /// Configured, nothing heard yet.
    Connecting,
    Ok,
    /// Listed from the reading kept on disk, this many seconds old; a live
    /// read is on its way.
    Cached(u64),
    /// The host answered and runs no tmux server.
    NoServer,
    /// The last read failed. Windows from an earlier read may still be listed.
    Error(String),
}

/// The header row for a host.
#[derive(Clone, Debug, PartialEq)]
pub struct HostRow {
    pub host: String,
    pub windows: usize,
    pub status: Status,
}

/// A window on another machine.
#[derive(Clone, Debug, PartialEq)]
pub struct RemoteWindow {
    pub host: String,
    pub session: String,
    pub index: u32,
    pub name: String,
    pub panes: usize,
    /// `@cc_state` as published over there. Never "waiting" in the local
    /// sense: that also needs an entry in this machine's notify queue, which
    /// a remote claude does not write to.
    pub state: String,
    pub cc_session: String,
    pub running_claude: bool,
}

impl RemoteWindow {
    /// `session:index` on the remote server.
    pub fn target(&self) -> String {
        format!("{}:{}", self.session, self.index)
    }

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

/// Where a switch to a remote row should land.
#[derive(Clone, Debug, PartialEq)]
pub struct Jump {
    pub host: String,
    pub session: String,
    /// `None` for the session's current window.
    pub window: Option<u32>,
    /// The host's last read failed: the jump skips asking it for its
    /// clients and opens a window that can reconnect.
    pub offline: bool,
}

impl Jump {
    pub fn target(&self) -> String {
        match self.window {
            Some(i) => format!("{}:{i}", self.session),
            None => format!("{}:", self.session),
        }
    }
}

/// The key a remote capture is cached under.
///
/// Distinct from every local key: those are `%N` or `session:index`, and a
/// NUL can be in neither a host name nor a tmux target.
pub fn preview_key(host: &str, target: &str) -> String {
    format!("{host}\0{target}")
}

/// Group a reading's panes into windows, in the server's order.
fn windows(host: &str, reading: &Reading) -> Vec<RemoteWindow> {
    let mut out: Vec<RemoteWindow> = Vec::new();
    for p in &reading.panes {
        let claude = reading
            .tree
            .find_descendant(p.pid, |c| c == "claude")
            .is_some();
        let existing = out
            .iter_mut()
            .find(|w| w.session == p.session && w.index == p.window_index);
        let w = match existing {
            Some(w) => w,
            None => {
                out.push(RemoteWindow {
                    host: host.to_string(),
                    session: p.session.clone(),
                    index: p.window_index,
                    name: p.window_name.clone(),
                    panes: 0,
                    state: String::new(),
                    cc_session: String::new(),
                    running_claude: false,
                });
                out.last_mut().expect("just pushed")
            }
        };
        w.panes += 1;
        // The claude pane speaks for the window, the active one among
        // several — the same pairing of state and id the local rows use.
        if claude && (!w.running_claude || p.active) {
            w.state = p.claude_state().to_string();
            w.cc_session = p.claude_session().to_string();
        }
        w.running_claude |= claude;
    }
    out
}

/// The rows for every host: a header, then each session and its windows.
pub fn rows(hosts: &[Host]) -> Vec<Row> {
    let mut rows = Vec::new();
    for h in hosts {
        rows.push(Row::Host(HostRow {
            host: h.name.clone(),
            windows: h.windows.len(),
            status: h.status.clone(),
        }));
        let mut sessions: Vec<&str> = Vec::new();
        for w in &h.windows {
            if !sessions.contains(&w.session.as_str()) {
                sessions.push(&w.session);
            }
        }
        for session in sessions {
            let windows: Vec<&RemoteWindow> =
                h.windows.iter().filter(|w| w.session == session).collect();
            rows.push(Row::RemoteSession {
                host: h.name.clone(),
                name: session.to_string(),
                windows: windows.len(),
            });
            rows.extend(windows.into_iter().cloned().map(Row::Remote));
        }
    }
    rows
}

pub fn is_remote(row: &Row) -> bool {
    matches!(
        row,
        Row::Host(_) | Row::RemoteSession { .. } | Row::Remote(_)
    )
}

/// What a remote row is called in the fingerprint and when the cursor has to
/// find it again after the rows are rebuilt.
pub fn identity(row: &Row) -> Option<String> {
    match row {
        Row::Host(h) => Some(format!("H:{}", h.host)),
        Row::RemoteSession { host, name, .. } => Some(format!("RS:{host}:{name}")),
        Row::Remote(w) => Some(format!("R:{}:{}", w.host, w.target())),
        _ => None,
    }
}

/// Where Enter on a remote row goes.
pub fn jump_for(row: &Row) -> Option<Jump> {
    match row {
        Row::Remote(w) => Some(Jump {
            host: w.host.clone(),
            session: w.session.clone(),
            window: Some(w.index),
            offline: false,
        }),
        Row::RemoteSession { host, name, .. } => Some(Jump {
            host: host.clone(),
            session: name.clone(),
            window: None,
            offline: false,
        }),
        _ => None,
    }
}

pub fn render_row<'a>(row: &'a Row, selected: bool, model: &Model, width: usize) -> Line<'a> {
    let t = &model.theme;
    let ell = t.glyphs.ellipsis;
    let cursor = if selected { '>' } else { ' ' };
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let pick = |base: Style| {
        if selected {
            t.selected().patch(base)
        } else {
            base
        }
    };
    match row {
        Row::Host(h) => {
            let mut spans = vec![
                Span::raw(format!("{cursor}  ")),
                Span::styled(format!("@ {}", h.host), pick(bold)),
            ];
            match &h.status {
                Status::Connecting => spans.push(Span::styled("  connecting", t.subtle())),
                Status::Ok => spans.push(Span::styled(format!("  {}w", h.windows), t.subtle())),
                Status::Cached(age) => spans.push(Span::styled(
                    format!("  {}w  {} old", h.windows, age_label(*age)),
                    t.subtle(),
                )),
                Status::NoServer => spans.push(Span::styled("  no tmux server", t.subtle())),
                Status::Error(e) => {
                    let room = width.saturating_sub(h.host.len() + 8);
                    // An expired sign-in says what fixes it; that is the part
                    // worth the row's room.
                    let text = match crate::collect::remote::named_fix(e) {
                        Some(fix) => format!("needs `{}`", fix.join(" ")),
                        None => first_line(e).to_string(),
                    };
                    spans.push(Span::styled(
                        format!("  {}", truncate(&text, room, ell)),
                        t.error(),
                    ));
                }
            }
            Line::from(spans)
        }
        Row::RemoteSession { name, windows, .. } => Line::from(vec![
            Span::raw(format!("{cursor}  ")),
            Span::styled(format!("{} {name}", t.glyphs.session), pick(bold)),
            Span::styled(format!("  {windows}w"), t.subtle()),
        ]),
        Row::Remote(w) => {
            let mut spans = vec![
                Span::raw(format!("{cursor}  ")),
                Span::styled(w.state_glyph().to_string(), t.subtle()),
                Span::raw(format!(" {:>3} ", w.index)),
                Span::styled(pad(&truncate(&w.name, 14, ell), 14), pick(t.text())),
                Span::styled(format!("{:>2}p ", w.panes), t.subtle()),
                // The change column says "remote" here: there is no point to
                // differ from, and a blank reads as "unchanged".
                Span::styled("@", t.subtle()),
            ];
            if !w.cc_session.is_empty() {
                spans.push(Span::styled(
                    format!(" {}", short_id(&w.cc_session)),
                    t.subtle(),
                ));
            }
            Line::from(spans)
        }
        _ => Line::raw(""),
    }
}

fn age_label(secs: u64) -> String {
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86_400),
    }
}

/// The capture a reading carried for this preview key, if any.
pub fn captured<'a>(hosts: &'a [Host], key: &str) -> Option<&'a str> {
    let (host, target) = key.split_once('\0')?;
    hosts
        .iter()
        .find(|h| h.name == host)?
        .captures
        .get(target)
        .map(String::as_str)
}

fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or("")
}

/// The panel for a remote row: where it is, then what it shows.
pub fn render_detail(frame: &mut Frame, area: Rect, model: &Model, row: &Row) {
    let t = &model.theme;
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let mut head: Vec<Line> = Vec::new();
    let mut hints: Vec<&str> = Vec::new();
    let mut capture: Option<String> = None;
    match row {
        Row::Host(h) => {
            head.push(Line::from(vec![
                Span::styled(h.host.clone(), bold),
                Span::styled("  remote tmux, over ssh", t.subtle()),
            ]));
            match &h.status {
                Status::Connecting => head.push(Line::styled("  connecting…", t.subtle())),
                Status::Ok => head.push(Line::raw(format!("  {} window(s)", h.windows))),
                Status::Cached(age) => head.push(Line::raw(format!(
                    "  {} window(s), as read {} ago; refreshing",
                    h.windows,
                    age_label(*age)
                ))),
                Status::NoServer => head.push(Line::raw("  reachable; no tmux server running")),
                Status::Error(e) => {
                    for line in e.lines().take(6) {
                        head.push(Line::styled(format!("  {line}"), t.error()));
                    }
                    let way_back = match crate::collect::remote::named_fix(e) {
                        Some(fix) => format!(
                            "  enter on a window opens one that offers `{}`, then reconnects",
                            fix.join(" ")
                        ),
                        None => "  enter on a window opens one that keeps reconnecting".into(),
                    };
                    head.push(Line::styled(way_back, t.subtle()));
                    if h.windows > 0 {
                        head.push(Line::styled(
                            "  the windows listed are from the last good read",
                            t.subtle(),
                        ));
                    }
                }
            }
        }
        Row::RemoteSession {
            host,
            name,
            windows,
        } => {
            head.push(Line::from(vec![
                Span::styled(name.clone(), bold),
                Span::styled(format!("  session on {host}"), t.subtle()),
            ]));
            head.push(Line::raw(format!("  {windows} window(s)")));
            hints.push("enter  attach to it");
        }
        Row::Remote(w) => {
            head.push(Line::from(vec![
                Span::styled(w.target(), bold),
                Span::raw("  "),
                Span::styled(w.name.clone(), t.subtle()),
                Span::raw("  "),
                Span::styled(format!("{}p", w.panes), t.subtle()),
            ]));
            head.push(Line::from(vec![
                Span::styled("  on ", t.subtle()),
                Span::raw(w.host.clone()),
            ]));
            if !w.state.is_empty() {
                head.push(Line::from(vec![
                    Span::styled("  claude ", t.subtle()),
                    Span::raw(w.state.clone()),
                    Span::styled(format!("  {}", short_id(&w.cc_session)), t.subtle()),
                ]));
            }
            capture = Some(preview_key(&w.host, &w.target()));
        }
        _ => {}
    }
    for hint in hints {
        head.push(Line::styled(format!("  {hint}"), t.subtle()));
    }

    let head_height = (head.len() as u16 + 1).min(area.height);
    frame.render_widget(
        Paragraph::new(head),
        Rect {
            height: head_height,
            ..area
        },
    );
    let Some(key) = capture else {
        return;
    };
    let body_area = Rect {
        y: area.y + head_height,
        height: area.height.saturating_sub(head_height),
        ..area
    };
    if body_area.height == 0 {
        return;
    }
    let rule = format!(
        "{r} output {}",
        t.glyphs
            .rule
            .repeat(body_area.width.saturating_sub(9) as usize),
        r = t.glyphs.rule
    );
    let mut lines = vec![Line::styled(rule, t.subtle())];
    if let Some(body) = model.preview_for(&key) {
        let (all, start, end) =
            super::render::preview_window(body, model.preview_scroll, body_area);
        if start == end {
            lines.push(Line::styled("  (nothing on screen)", t.subtle()));
        }
        for line in &all[start..end] {
            lines.push(Line::styled(
                truncate(line, body_area.width as usize, t.glyphs.ellipsis),
                t.muted(),
            ));
        }
    }
    frame.render_widget(Paragraph::new(lines), body_area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collect::{proc, tmux};

    fn pane(session: &str, window: u32, name: &str, pid: u32, active: bool) -> String {
        [
            session,
            "1",
            &window.to_string(),
            "@1",
            name,
            "layout",
            "1",
            "0",
            "%1",
            &pid.to_string(),
            "/home/warren",
            "bash",
            if active { "1" } else { "0" },
            if pid == 20 { "cc-20" } else { "" },
            "",
            "",
            if pid == 20 { "working" } else { "" },
            "0",
        ]
        .join("\t")
    }

    fn reading() -> Reading {
        let listing = [
            pane("main", 1, "editor", 10, true),
            pane("main", 2, "agent", 20, false),
            pane("main", 2, "agent", 30, true),
            pane("ops", 1, "logs", 40, true),
        ]
        .join("\n");
        Reading {
            panes: tmux::parse_panes(&listing),
            tree: proc::Tree::from_listing("21 20 claude\n31 30 bash\n", ""),
            no_server: false,
            captures: [("main:2".to_string(), "from the reading\n".to_string())].into(),
        }
    }

    #[test]
    fn panes_group_into_windows_under_their_sessions() {
        let mut h = Host::new("warren.default");
        h.update(Ok(reading()));
        let rows = rows(&[h]);
        let ids: Vec<String> = rows.iter().filter_map(identity).collect();
        assert_eq!(
            ids,
            vec![
                "H:warren.default",
                "RS:warren.default:main",
                "R:warren.default:main:1",
                "R:warren.default:main:2",
                "RS:warren.default:ops",
                "R:warren.default:ops:1",
            ]
        );
        let Row::Remote(agent) = &rows[3] else {
            panic!("expected a remote window")
        };
        assert_eq!(agent.panes, 2);
        // The claude pane speaks for the window even though it is not the
        // active one.
        assert_eq!(agent.state, "working");
        assert_eq!(agent.cc_session, "cc-20");
        assert_eq!(agent.state_glyph(), '*');
    }

    #[test]
    fn a_failed_read_keeps_the_last_windows_and_says_why() {
        let mut h = Host::new("warren.default");
        h.update(Ok(reading()));
        h.update(Err(anyhow::anyhow!("ssh: connect timed out")));
        assert_eq!(h.windows.len(), 3);
        assert!(matches!(&h.status, Status::Error(e) if e.contains("timed out")));
    }

    #[test]
    fn a_host_without_a_server_lists_just_its_header() {
        let mut h = Host::new("warren.default");
        h.update(Ok(Reading {
            panes: Vec::new(),
            tree: proc::Tree::default(),
            no_server: true,
            captures: Default::default(),
        }));
        let rows = rows(&[h]);
        assert_eq!(rows.len(), 1);
        assert!(matches!(&rows[0], Row::Host(r) if r.status == Status::NoServer));
    }

    #[test]
    fn enter_on_a_session_goes_to_its_current_window() {
        let row = Row::RemoteSession {
            host: "h".into(),
            name: "main".into(),
            windows: 2,
        };
        let jump = jump_for(&row).unwrap();
        assert_eq!(jump.target(), "main:");
        assert!(
            jump_for(&Row::Host(HostRow {
                host: "h".into(),
                windows: 0,
                status: Status::Ok
            }))
            .is_none()
        );
    }

    /// A local `main:1` beside a remote host whose first window is also
    /// `main:1` — the collision every guard below exists for.
    fn model_with_remote() -> Model {
        use crate::layout::diff::Change;
        use crate::ui::model::WindowRow;
        let mut m = Model::new(Vec::new());
        m.rows = vec![Row::Window(WindowRow {
            session: "main".into(),
            index: 1,
            name: "local".into(),
            panes: 1,
            state: String::new(),
            cc_session: String::new(),
            waiting: false,
            running_claude: false,
            change: Change::Same,
            reasons: Vec::new(),
            gone: false,
        })];
        m.remotes = vec![Host::new("warren.default")];
        m.set_remote("warren.default", Ok(reading()));
        m
    }

    fn press(m: &mut Model, code: crossterm::event::KeyCode) {
        let _ = crate::ui::app::handle_key(m, code, crossterm::event::KeyModifiers::NONE);
    }

    fn cursor_on(m: &mut Model, id: &str) {
        let pos = m
            .visible()
            .iter()
            .position(|&i| identity(&m.rows[i]).as_deref() == Some(id))
            .expect("row is listed");
        m.cursor = pos;
    }

    #[test]
    fn a_jump_to_a_host_whose_read_failed_is_marked_offline() {
        let mut m = model_with_remote();
        m.remotes[0].update(Err(anyhow::anyhow!("ssh timed out after 10s")));
        cursor_on(&mut m, "R:warren.default:main:2");
        press(&mut m, crossterm::event::KeyCode::Enter);
        assert!(m.switch_remote.as_ref().is_some_and(|j| j.offline));
    }

    #[test]
    fn enter_on_a_remote_window_asks_for_a_remote_switch_only() {
        let mut m = model_with_remote();
        cursor_on(&mut m, "R:warren.default:main:2");
        press(&mut m, crossterm::event::KeyCode::Enter);
        assert_eq!(m.switch_to, None, "local main:2 must not be selected");
        assert_eq!(
            m.switch_remote,
            Some(Jump {
                host: "warren.default".into(),
                session: "main".into(),
                window: Some(2),
                offline: false,
            })
        );
    }

    #[test]
    fn local_commands_find_nothing_under_a_remote_row() {
        // The remote `main:1` shares its target with the local window. Had it
        // been a WindowRow, `x d` would have closed the local one.
        let mut m = model_with_remote();
        cursor_on(&mut m, "R:warren.default:main:1");
        assert!(m.current_window().is_none());
        assert!(m.current_session().is_none());
        assert_eq!(m.selected_window_count(), 0);
        press(&mut m, crossterm::event::KeyCode::Char(' '));
        assert!(m.marks.is_empty(), "a remote row cannot be marked");
        let kill = crate::ui::model::actions(&m)
            .into_iter()
            .find(|a| a.kind == crate::ui::model::ActionKind::Kill)
            .unwrap();
        assert!(!kill.enabled);
    }

    #[test]
    fn a_new_reading_keeps_the_cursor_on_the_same_remote_window() {
        let mut m = model_with_remote();
        cursor_on(&mut m, "R:warren.default:ops:1");
        // A window opens above it over there.
        let mut r = reading();
        r.panes.insert(
            0,
            tmux::parse_panes(&pane("aaa", 1, "new", 50, true)).remove(0),
        );
        m.set_remote("warren.default", Ok(r));
        let at = m.visible()[m.cursor];
        assert_eq!(
            identity(&m.rows[at]).as_deref(),
            Some("R:warren.default:ops:1")
        );
    }

    #[test]
    fn typing_the_host_name_finds_its_windows() {
        let mut m = model_with_remote();
        m.search = "warren".into();
        let found: Vec<String> = m
            .visible()
            .into_iter()
            .filter_map(|i| identity(&m.rows[i]))
            .collect();
        assert_eq!(found.len(), 3, "{found:?}");
        assert!(found.iter().all(|id| id.starts_with("R:")));
    }

    #[test]
    fn the_panel_for_a_remote_window_names_its_host_and_shows_its_output() {
        let mut m = model_with_remote();
        cursor_on(&mut m, "R:warren.default:main:2");
        m.preview = Some((
            preview_key("warren.default", "main:2"),
            "cargo test\ntest result: ok\n".into(),
        ));
        let frame = crate::ui::snapshot::render(&m, 110, 20, 0);
        assert!(frame.contains("@ warren.default"), "{frame}");
        assert!(frame.contains("on warren.default"), "{frame}");
        assert!(frame.contains("test result: ok"), "{frame}");
    }

    #[test]
    fn a_remote_window_previews_from_its_reading_without_a_capture() {
        // Moving the cursor over remote windows must not wait on ssh.
        let mut m = model_with_remote();
        cursor_on(&mut m, "R:warren.default:main:2");
        assert_eq!(
            m.preview_for(&preview_key("warren.default", "main:2")),
            Some("from the reading\n")
        );
    }

    #[test]
    fn a_cached_reading_lists_the_host_until_a_live_one_lands() {
        let mut h = Host::new("warren.default");
        h.load_cached(reading(), 120);
        assert_eq!(h.status, Status::Cached(120));
        assert_eq!(h.windows.len(), 3);
        h.update(Ok(reading()));
        assert_eq!(h.status, Status::Ok);
    }

    #[test]
    fn remote_preview_keys_never_equal_a_local_target() {
        assert_ne!(preview_key("h", "main:1"), "main:1");
        assert!(preview_key("h", "main:1").contains('\0'));
    }
}

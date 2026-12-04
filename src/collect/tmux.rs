//! tmux topology: every pane on the server, with the window and session
//! context a layout snapshot needs.
//!
//! One `list-panes -a` fetches every field. The format language is the stable
//! contract, and a single exec beats a query per window — `tmux.sh` spawned a
//! subshell per window and a handful of processes per pane, which is most of
//! why saving took 10s on this machine.

use anyhow::Result;

use super::{cmd, proc};

/// Field separator for `tmux -F`. Tab is safe: pane paths and window names can
/// contain spaces, but not tabs.
const SEP: char = '\t';

pub(crate) const FORMAT: &str = concat!(
    "#{session_name}\t",
    "#{session_attached}\t",
    "#{window_index}\t",
    "#{window_id}\t",
    "#{window_name}\t",
    "#{window_layout}\t",
    "#{?window_active,1,0}\t",
    "#{pane_index}\t",
    "#{pane_id}\t",
    "#{pane_pid}\t",
    "#{pane_current_path}\t",
    "#{pane_current_command}\t",
    "#{?pane_active,1,0}\t",
    // Prefer the pane-scoped session id published by cc_state.py. The window
    // value remains as a fallback for sessions started before that hook began
    // publishing pane state.
    "#{@cc_pane_session}\t",
    "#{@cc_session}\t",
    "#{@cc_state}\t",
    "#{@cc_pane_state}\t",
    "#{pane_dead}",
);

/// One pane as tmux reports it, before any process-tree work.
#[derive(Clone, Debug, PartialEq)]
pub struct Pane {
    pub session: String,
    pub session_attached: bool,
    pub window_index: u32,
    pub window_id: String,
    pub window_name: String,
    pub window_layout: String,
    pub window_active: bool,
    pub pane_index: u32,
    /// `%N` — stable for the life of the tmux server, so it is the join key
    /// for diffing a snapshot against the live server. It does *not* survive a
    /// server restart; see `layout::diff` for the fallback.
    pub pane_id: String,
    pub pid: u32,
    pub path: String,
    pub current_command: String,
    pub active: bool,
    /// Claude Code session id published for this pane. Unlike `cc_session`,
    /// this remains distinct when a window contains an original and a fork.
    pub pane_cc_session: String,
    /// Legacy Claude Code session id published on the window. Shared by every
    /// pane in the window and used only when `pane_cc_session` is unavailable.
    pub cc_session: String,
    /// Legacy state published on the window. Shared by every pane.
    pub cc_state: String,
    /// State published for this pane. Empty when the hook has not reached it.
    pub pane_cc_state: String,
    /// A pane retained by remain-on-exit after its process exited.
    pub dead: bool,
}

impl Pane {
    /// Best session id available for this pane. New hook data is pane-scoped;
    /// the window value keeps older running sessions restorable.
    pub fn claude_session(&self) -> &str {
        if self.pane_cc_session.is_empty() {
            &self.cc_session
        } else {
            &self.pane_cc_session
        }
    }

    /// State paired with `claude_session`. A pane-scoped state must not be
    /// mixed with a window-scoped last-writer session id.
    pub fn claude_state(&self) -> &str {
        if self.pane_cc_session.is_empty() {
            &self.cc_state
        } else {
            &self.pane_cc_state
        }
    }
}

/// How much to trust the session id available for a pane.
///
/// `tmux.sh` collapsed this distinction: it guessed a per-pane id from file
/// birthtimes and wrote the guess into the snapshot as if it were fact, so a
/// wrong guess resumed the wrong conversation with nothing to signal it. The
/// ambiguity is real and unresolvable here, so it is carried in the type and
/// surfaced in the UI instead of being averaged away.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionConfidence {
    /// No claude in this window.
    None,
    /// This pane has its own id, or it is the only Claude pane using the
    /// window-scoped fallback.
    Exact,
    /// Several Claude panes share only one window-scoped fallback id. It names
    /// a session in this window, but not necessarily this pane's.
    Ambiguous,
}

/// Classify each pane's session id. A pane-scoped id is always exact; only the
/// legacy window-scoped fallback needs process-tree disambiguation.
///
/// The pane's own foreground command is not enough to decide this: claude is
/// usually a *descendant* of the pane's shell, not the shell itself. On the
/// reference machine all three claude panes of `projects:1` report `fish`.
/// Classifying on the command alone called them unambiguous — the precise
/// mistake this type exists to prevent — so the process tree is consulted.
pub fn session_confidence(panes: &[Pane], tree: &proc::Tree) -> Vec<SessionConfidence> {
    let claude_panes: Vec<bool> = panes.iter().map(|p| runs_claude(p, tree)).collect();
    panes
        .iter()
        .map(|p| {
            if !p.pane_cc_session.is_empty() {
                return SessionConfidence::Exact;
            }
            if p.cc_session.is_empty() {
                return SessionConfidence::None;
            }
            let n = panes
                .iter()
                .zip(&claude_panes)
                .filter(|(o, is_claude)| o.window_id == p.window_id && **is_claude)
                .count();
            if n <= 1 {
                SessionConfidence::Exact
            } else {
                SessionConfidence::Ambiguous
            }
        })
        .collect()
}

/// Whether a claude session runs in this pane, directly or under its shell.
///
/// `cc_state` cannot stand in for this. It is a *window* option inherited by
/// every pane in the window — on the reference machine 41 of the panes
/// carrying a `cc_state` run nothing but `fish`.
fn runs_claude(p: &Pane, tree: &proc::Tree) -> bool {
    tree.comm(p.pid).is_some_and(is_claude) || tree.find_descendant(p.pid, is_claude).is_some()
}

/// Claude runs bare or behind a wrapper (`ccproxy claude …`, `happy`). The
/// wrapper spawns the real binary as a child, so matching `claude` alone would
/// still find it — the wrappers are listed so a pane counts as claude even
/// while the child is still starting up.
fn is_claude(comm: &str) -> bool {
    matches!(comm, "claude" | "ccproxy" | "happy")
}

/// The last `lines` rows a pane is showing.
///
/// What the window is actually doing, which is what you are choosing between —
/// the name only says what it was called. `tmux.sh` put this behind every one
/// of its fzf switchers; leaving it out made the detail panel a list of things
/// already visible in the tree.
///
/// Costs ~8ms, so it is fine to refetch as the cursor moves rather than
/// caching and going stale.
pub fn capture_pane(target: &str, lines: u16) -> Result<String> {
    // `-J` joins wrapped lines so a long command reads as one. `-p` prints to
    // stdout; escape sequences are deliberately not requested — the preview is
    // rendered with this app's own styling, and raw SGR would fight it.
    let start = format!("-{lines}");
    cmd::run(
        "tmux",
        &[
            "capture-pane",
            "-p",
            "-J",
            "-t",
            target,
            "-S",
            &start,
            "-E",
            "-",
        ],
        cmd::FAST,
    )
}

/// Trim a capture to its last non-empty `lines`, dropping trailing blanks.
///
/// A pane sitting at a prompt has mostly empty rows below it; showing those
/// wastes the panel and pushes the interesting output off the top.
pub fn tail_lines(capture: &str, lines: usize) -> Vec<&str> {
    let all: Vec<&str> = capture.lines().collect();
    let end = all
        .iter()
        .rposition(|l| !l.trim().is_empty())
        .map(|i| i + 1)
        .unwrap_or(0);
    let start = end.saturating_sub(lines);
    all[start..end].to_vec()
}

/// Every pane across every session on the tmux server.
pub fn panes() -> Result<Vec<Pane>> {
    let raw = cmd::run("tmux", &["list-panes", "-a", "-F", FORMAT], cmd::FAST)?;
    Ok(parse_panes(&raw))
}

/// Let tmux resolve the target so linked windows keep the target's session.
pub fn panes_in_window(target: &str) -> Result<Vec<Pane>> {
    let raw = cmd::run(
        "tmux",
        &["list-panes", "-t", target, "-F", FORMAT],
        cmd::FAST,
    )?;
    Ok(parse_panes(&raw))
}

pub fn pane(target: &str) -> Result<Pane> {
    let raw = cmd::run(
        "tmux",
        &["display-message", "-p", "-t", target, FORMAT],
        cmd::FAST,
    )?;
    raw.lines()
        .find_map(parse_pane)
        .ok_or_else(|| anyhow::anyhow!("{target}: no such pane"))
}

pub(crate) fn parse_panes(raw: &str) -> Vec<Pane> {
    raw.lines().filter_map(parse_pane).collect()
}

fn parse_pane(line: &str) -> Option<Pane> {
    // The pane path is user data and the only field that could plausibly hold
    // a tab, so bounding the split keeps a pathological path from shifting
    // every later column.
    let f: Vec<&str> = line.splitn(18, SEP).collect();
    if f.len() < 18 {
        return None; // a malformed row must not kill the whole listing
    }
    Some(Pane {
        session: f[0].to_string(),
        session_attached: f[1] == "1",
        window_index: f[2].parse().ok()?,
        window_id: f[3].to_string(),
        window_name: f[4].to_string(),
        window_layout: f[5].to_string(),
        window_active: f[6] == "1",
        pane_index: f[7].parse().ok()?,
        pane_id: f[8].to_string(),
        pid: f[9].parse().ok()?,
        path: f[10].to_string(),
        current_command: f[11].to_string(),
        active: f[12] == "1",
        pane_cc_session: f[13].to_string(),
        cc_session: f[14].to_string(),
        cc_state: f[15].to_string(),
        pane_cc_state: f[16].to_string(),
        dead: f[17] == "1",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(fields: &[&str]) -> String {
        fields.join("\t")
    }

    const OK: &[&str] = &[
        "projects",
        "1",
        "1",
        "@12",
        "cohome",
        "b89a,365x97,0,0",
        "1",
        "2",
        "%251",
        "4242",
        "/home/u/exp/cohome",
        "ccproxy",
        "1",
        "12f17a65-a326-4f2f-88a9-47a53e61de7f",
        "legacy-window-session",
        "working",
        "waiting",
        "0",
    ];

    #[test]
    fn a_capture_shows_its_last_meaningful_lines() {
        let capture = "first\nsecond\nthird\n\n\n";
        assert_eq!(tail_lines(capture, 2), vec!["second", "third"]);
    }

    #[test]
    fn a_short_capture_is_returned_whole() {
        assert_eq!(tail_lines("only\n", 10), vec!["only"]);
    }

    #[test]
    fn a_blank_pane_yields_nothing_rather_than_blank_lines() {
        // A freshly split pane. Rendering its empty rows would push whatever
        // else the panel holds off the screen for no information.
        assert!(tail_lines("\n\n\n", 5).is_empty());
        assert!(tail_lines("", 5).is_empty());
    }

    #[test]
    fn blank_lines_between_output_are_kept() {
        // Only the trailing run is dropped — a gap inside the output is part
        // of what the pane looks like.
        let capture = "one\n\ntwo\n\n\n";
        assert_eq!(tail_lines(capture, 5), vec!["one", "", "two"]);
    }

    #[test]
    fn parses_a_full_row() {
        let p = parse_pane(&row(OK)).expect("row should parse");
        assert_eq!(p.session, "projects");
        assert_eq!(p.window_index, 1);
        assert_eq!(p.pane_id, "%251");
        assert_eq!(p.pane_cc_session, "12f17a65-a326-4f2f-88a9-47a53e61de7f");
        assert_eq!(p.cc_session, "legacy-window-session");
        assert_eq!(p.cc_state, "working");
        assert_eq!(p.pane_cc_state, "waiting");
    }

    #[test]
    fn pane_session_and_state_stay_paired() {
        let mut f = OK.to_vec();
        f[13] = "fork";
        f[15] = "working";
        f[16] = "waiting";
        let p = parse_pane(&row(&f)).expect("row should parse");

        assert_eq!(p.claude_session(), "fork");
        assert_eq!(p.claude_state(), "waiting");
    }

    #[test]
    fn empty_cc_fields_mean_no_claude() {
        // A pane running only a shell: the hook never stamped it. This is the
        // common case (41 of 58 panes on the reference machine) and must not
        // be confused with a parse failure.
        let mut f = OK.to_vec();
        f[13] = "";
        f[14] = "";
        f[15] = "";
        f[16] = "";
        let p = parse_pane(&row(&f)).expect("row should parse");
        assert!(p.pane_cc_session.is_empty());
        assert!(p.cc_session.is_empty());
        assert!(p.cc_state.is_empty());
        assert!(p.pane_cc_state.is_empty());
    }

    #[test]
    fn a_path_with_spaces_keeps_later_columns_aligned() {
        let mut f = OK.to_vec();
        f[10] = "/home/u/my project/sub dir";
        let p = parse_pane(&row(&f)).expect("row should parse");
        assert_eq!(p.path, "/home/u/my project/sub dir");
        assert_eq!(
            p.cc_state, "working",
            "columns after the path must not shift"
        );
    }

    #[test]
    fn short_and_unparseable_rows_are_dropped_not_fatal() {
        assert!(parse_pane("projects\t1\t1").is_none());
        let mut f = OK.to_vec();
        f[2] = "not-a-number";
        assert!(parse_pane(&row(&f)).is_none());
    }

    #[test]
    fn one_bad_row_does_not_kill_the_listing() {
        let raw = format!("{}\nbroken\n{}", row(OK), row(OK));
        assert_eq!(parse_panes(&raw).len(), 2);
    }

    /// A process tree where each pane pid runs claude under a shell — the
    /// shape `pane_current_command` hides (see `proc`).
    fn tree_with_claude_under(pids: &[u32]) -> proc::Tree {
        let mut ps = String::from("1 0 launchd\n");
        for (i, pid) in pids.iter().enumerate() {
            let child = 9000 + i as u32;
            ps.push_str(&format!("{pid} 1 fish\n{child} {pid} claude\n"));
        }
        proc::Tree::parse_for_test(&ps)
    }

    /// A tree where no pid runs claude at all.
    fn tree_without_claude(pids: &[u32]) -> proc::Tree {
        let mut ps = String::from("1 0 launchd\n");
        for pid in pids {
            ps.push_str(&format!("{pid} 1 fish\n"));
        }
        proc::Tree::parse_for_test(&ps)
    }

    /// Build a pane in window `win` running `cmd`, stamped with `sess`.
    fn pane(win: &str, idx: u32, cmd: &str, sess: &str) -> Pane {
        let mut f = OK.to_vec();
        f[3] = win;
        f[7] = "1";
        f[11] = cmd;
        f[13] = "";
        f[14] = sess;
        let mut p = parse_pane(&row(&f)).expect("fixture should parse");
        p.pane_index = idx;
        p
    }

    const SESS: &str = "12f17a65-a326-4f2f-88a9-47a53e61de7f";

    #[test]
    fn a_lone_claude_in_a_window_is_exact() {
        // dashboard:12 on the reference machine: one claude, some shells.
        let mut panes = vec![pane("@1", 1, "fish", SESS), pane("@1", 2, "fish", SESS)];
        panes[0].pid = 100;
        panes[1].pid = 200;
        // Only pane 1 has a claude beneath it; pane 2 is a bare shell.
        let tree =
            proc::Tree::parse_for_test("1 0 launchd\n100 1 fish\n9001 100 claude\n200 1 fish\n");
        assert_eq!(
            session_confidence(&panes, &tree),
            vec![SessionConfidence::Exact, SessionConfidence::Exact],
        );
    }

    #[test]
    fn several_claudes_sharing_a_window_are_ambiguous() {
        // projects:1 on the reference machine: panes 1 and 2 are different
        // claude processes, but the window option publishes a single id, so
        // neither pane can claim it.
        // Every pane reports `fish`; the claudes are grandchildren. This is
        // the exact shape that a command-only check got wrong.
        let mut panes = vec![
            pane("@2", 1, "fish", SESS),
            pane("@2", 2, "fish", SESS),
            pane("@2", 3, "fish", SESS),
        ];
        panes[0].pid = 100;
        panes[1].pid = 200;
        panes[2].pid = 300;
        let tree = tree_with_claude_under(&[100, 200]);
        assert_eq!(
            session_confidence(&panes, &tree),
            vec![SessionConfidence::Ambiguous; 3],
        );
    }

    #[test]
    fn pane_scoped_ids_keep_forks_exact() {
        let mut panes = vec![
            pane("@2", 1, "fish", "legacy"),
            pane("@2", 2, "fish", "legacy"),
        ];
        panes[0].pid = 100;
        panes[1].pid = 200;
        panes[0].pane_cc_session = "original".into();
        panes[1].pane_cc_session = "fork".into();
        let tree = tree_with_claude_under(&[100, 200]);

        assert_eq!(
            session_confidence(&panes, &tree),
            vec![SessionConfidence::Exact, SessionConfidence::Exact],
        );
        assert_eq!(panes[0].claude_session(), "original");
        assert_eq!(panes[1].claude_session(), "fork");
    }

    #[test]
    fn an_unstamped_pane_has_no_session() {
        let panes = vec![pane("@3", 1, "fish", "")];
        let tree = tree_without_claude(&[panes[0].pid]);
        assert_eq!(
            session_confidence(&panes, &tree),
            vec![SessionConfidence::None],
        );
    }

    #[test]
    fn confidence_does_not_leak_across_windows() {
        // Two windows each holding one claude must both stay Exact; counting
        // claude panes server-wide instead of per-window would call both
        // ambiguous.
        let mut panes = vec![pane("@4", 1, "fish", SESS), pane("@5", 1, "fish", SESS)];
        panes[0].pid = 100;
        panes[1].pid = 200;
        let tree = tree_with_claude_under(&[100, 200]);
        assert_eq!(
            session_confidence(&panes, &tree),
            vec![SessionConfidence::Exact, SessionConfidence::Exact],
        );
    }
}

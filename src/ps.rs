//! Scope and tree walking shared by the interactive and text process views.

use std::collections::HashSet;
use std::io::{self, IsTerminal, Write};

use anyhow::{Context, Result, ensure};

use crate::collect::{proc::Tree, tmux};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    Pane(String),
    Window(String),
    Server,
}

impl Scope {
    pub fn panes(&self) -> Result<Vec<tmux::Pane>> {
        let mut panes = match self {
            Self::Pane(target) => {
                vec![tmux::pane(target).with_context(|| format!("resolve tmux pane {target:?}"))?]
            }
            Self::Window(target) => tmux::panes_in_window(target)
                .with_context(|| format!("list panes in {target:?}"))?,
            Self::Server => tmux::panes().context("list tmux panes")?,
        };
        ensure!(!panes.is_empty(), "no tmux panes found");
        sort_panes(&mut panes);
        Ok(panes)
    }

    fn resolve(
        server: bool,
        window: Option<String>,
        pane: Option<String>,
        current: String,
    ) -> Self {
        if server {
            Self::Server
        } else if let Some(target) = pane {
            Self::Pane(target)
        } else if let Some(target) = window {
            Self::Window(target)
        } else if !current.is_empty() {
            // tmux resolves a pane id given as a window target to the
            // window that holds the pane, so the invoking pane names its
            // window without another tmux round trip.
            Self::Window(current)
        } else {
            Self::Server
        }
    }
}

pub fn run(
    server: bool,
    window: Option<String>,
    pane: Option<String>,
    plain: bool,
    args: bool,
) -> Result<()> {
    let scope = Scope::resolve(server, window, pane, crate::current_pane());
    if !plain && !args && io::stdin().is_terminal() && io::stdout().is_terminal() {
        return crate::ui::ps::run(scope);
    }
    let mut panes = scope.panes()?;

    let tree = if args {
        Tree::capture_with_args()
    } else {
        Tree::capture()
    }
    .context("read process table")?;

    match write_tree(&mut io::stdout().lock(), &mut panes, &tree) {
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => Ok(result?),
    }
}

fn write_tree(out: &mut impl Write, panes: &mut [tmux::Pane], tree: &Tree) -> io::Result<()> {
    sort_panes(panes);
    for session in panes.chunk_by(|a, b| a.session == b.session) {
        writeln!(out, "session {}", session[0].session)?;
        for window in session.chunk_by(|a, b| a.window_index == b.window_index) {
            let first = &window[0];
            writeln!(
                out,
                "  window {}:{} ({})",
                first.window_index, first.window_name, first.window_id,
            )?;
            for pane in window {
                writeln!(out, "    pane {} ({})", pane.pane_index, pane.pane_id)?;
                if pane.dead {
                    writeln!(out, "      [exited]")?;
                } else {
                    write_processes(out, tree, pane.pid)?;
                }
            }
        }
    }
    Ok(())
}

fn write_processes(out: &mut impl Write, tree: &Tree, root: u32) -> io::Result<()> {
    if tree.comm(root).is_none() {
        return writeln!(out, "      pid={root} [missing from process snapshot]");
    }

    for (pid, depth) in descendants(tree, root) {
        if let Some(command) = tree.listed_args(pid).or_else(|| tree.comm(pid)) {
            let indent = 6 + depth * 2;
            writeln!(out, "{:indent$}pid={pid} {command}", "")?;
        }
    }
    Ok(())
}

fn sort_panes(panes: &mut [tmux::Pane]) {
    panes.sort_unstable_by(|a, b| {
        (&a.session, a.window_index, a.pane_index).cmp(&(&b.session, b.window_index, b.pane_index))
    });
}

/// Depth-first, with a stable sibling order across snapshots.
pub fn descendants(tree: &Tree, root: u32) -> Vec<(u32, usize)> {
    // ps can race PID reuse. A visited PID cannot introduce a cycle, and
    // each linked view of a pane gets its own walk.
    let mut seen = HashSet::new();
    let mut pending = vec![(root, 0)];
    let mut nodes = Vec::new();
    while let Some((pid, depth)) = pending.pop() {
        if tree.comm(pid).is_none() || !seen.insert(pid) {
            continue;
        }
        nodes.push((pid, depth));
        let mut children = tree.children(pid).to_vec();
        children.sort_unstable();
        pending.extend(children.into_iter().rev().map(|kid| (kid, depth + 1)));
    }
    nodes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_to_the_invoking_window_and_takes_explicit_scopes() {
        let current = || "%42".into();
        assert_eq!(
            Scope::resolve(false, None, None, current()),
            Scope::Window(current())
        );
        assert_eq!(
            Scope::resolve(false, None, Some("%7".into()), current()),
            Scope::Pane("%7".into()),
        );
        assert_eq!(Scope::resolve(true, None, None, current()), Scope::Server);
        assert_eq!(
            Scope::resolve(false, Some("@7".into()), None, current()),
            Scope::Window("@7".into()),
        );
        assert_eq!(
            Scope::resolve(false, None, None, String::new()),
            Scope::Server
        );
    }

    fn pane(session: &str, window_index: u32, pane_index: u32, pid: u32) -> tmux::Pane {
        tmux::Pane {
            session: session.into(),
            session_attached: false,
            window_index,
            window_id: "@4".into(),
            window_name: "work".into(),
            window_layout: String::new(),
            window_active: false,
            pane_index,
            pane_id: format!("%{pid}"),
            pid,
            path: String::new(),
            current_command: "fish".into(),
            active: false,
            pane_cc_session: String::new(),
            cc_session: String::new(),
            cc_state: String::new(),
            pane_cc_state: String::new(),
            dead: false,
        }
    }

    #[test]
    fn groups_descendants_under_their_own_panes_in_index_order() {
        let tree = Tree::parse_for_test_with_args(
            "1 0 launchd\n10 1 fish\n11 10 wrapper\n12 11 app\n13 10 sleep\n20 1 fish\n21 20 worker\n",
            &[(12, "app --watch")],
        );
        let mut panes = [
            pane("work", 10, 2, 20),
            pane("linked", 1, 0, 10),
            pane("work", 10, 0, 10),
        ];
        let mut out = Vec::new();
        write_tree(&mut out, &mut panes, &tree).unwrap();

        assert_eq!(
            String::from_utf8(out).unwrap(),
            concat!(
                "session linked\n",
                "  window 1:work (@4)\n",
                "    pane 0 (%10)\n",
                "      pid=10 fish\n",
                "        pid=11 wrapper\n",
                "          pid=12 app --watch\n",
                "        pid=13 sleep\n",
                "session work\n",
                "  window 10:work (@4)\n",
                "    pane 0 (%10)\n",
                "      pid=10 fish\n",
                "        pid=11 wrapper\n",
                "          pid=12 app --watch\n",
                "        pid=13 sleep\n",
                "    pane 2 (%20)\n",
                "      pid=20 fish\n",
                "        pid=21 worker\n",
            ),
        );
    }

    #[test]
    fn shows_exited_and_missing_panes_without_reusing_a_dead_pid() {
        let tree = Tree::parse_for_test("10 1 unrelated\n");
        let mut panes = [pane("work", 1, 0, 10), pane("work", 1, 1, 20)];
        panes[0].dead = true;
        let mut out = Vec::new();
        write_tree(&mut out, &mut panes, &tree).unwrap();

        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("pane 0 (%10)\n      [exited]"));
        assert!(out.contains("pane 1 (%20)\n      pid=20 [missing from process snapshot]"));
        assert!(!out.contains("unrelated"));
    }

    #[test]
    fn a_pid_cycle_is_only_printed_once() {
        let tree = Tree::parse_for_test("10 11 parent\n11 10 child\n");
        let mut out = Vec::new();
        write_processes(&mut out, &tree, 10).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "      pid=10 parent\n        pid=11 child\n",
        );
    }
}

//! The local tmux's own keys, handed to a remote tmux and back.
//!
//! A remote tmux shown inside a local window wants the same prefix as the
//! local one. The tmux.conf this was written for already has the answer, by
//! hand: F12 turns the local keys off (`prefix None`, `key-table off`, a
//! dimmed status bar) and F12 again turns them back on. A remote jump does
//! the same thing for you.
//!
//! The key is pressed through the client (`send-keys -K`) rather than its
//! commands being copied here: the binding owns the styling, written with the
//! conf's own colour variables, and pressing it keeps tmc out of the way when
//! that styling changes. Without such a binding, only the part that matters
//! is set: no prefix, the `off` table. Then, if nothing is bound to F12 in
//! `off`, a bare F12 that turns the keys back on is bound there too: with
//! the keys off, a missing way back leaves the person no key at all for
//! this tmux (seen when a server started with half its conf sourced).
//!
//! The key table is a session option, so turning it off silences every
//! window of that session, just as F12 does.

use anyhow::Result;

use super::cmd;

/// The key a tmux.conf binds, in both `root` and `off`, to toggle its keys.
pub const TOGGLE_KEY: &str = "F12";

/// What it takes to make the local keys of a session on or off.
#[derive(Debug, PartialEq)]
enum Plan {
    Nothing,
    /// Press the conf's own toggle on this client.
    Press(String),
    /// No binding, or no client to press it on: set the options directly.
    Set(Vec<Vec<String>>),
}

/// The command a bare F12 in `off` runs: what the conf's own binding does,
/// without its styling.
const WAY_BACK: &str = "set -u prefix ; set -u key-table ; refresh-client -S";

/// `bound`: the toggle is bound in the table it is pressed from. `way_back`:
/// something is bound to it in `off`, so a person can turn the keys on.
fn plan(
    session: &str,
    off_now: bool,
    want_off: bool,
    client: Option<&str>,
    bound: bool,
    way_back: bool,
) -> Plan {
    if off_now == want_off {
        return Plan::Nothing;
    }
    if let (Some(client), true) = (client, bound) {
        return Plan::Press(client.to_string());
    }
    // `=name:`, not `=name`: set-option resolves its target as a pane, and
    // only the trailing colon makes the exact-match prefix name a session.
    let target = format!("={session}:");
    let set = |args: &[&str]| -> Vec<String> {
        let mut v = vec!["set-option".to_string(), "-t".into(), target.clone()];
        v.extend(args.iter().map(|a| a.to_string()));
        v
    };
    Plan::Set(if want_off {
        let mut v = vec![set(&["prefix", "None"]), set(&["key-table", "off"])];
        if !way_back {
            v.push(
                ["bind-key", "-T", "off", TOGGLE_KEY, WAY_BACK]
                    .iter()
                    .map(|a| a.to_string())
                    .collect(),
            );
        }
        v
    } else {
        vec![set(&["-u", "prefix"]), set(&["-u", "key-table"])]
    })
}

/// Whether `session`'s local keys are off.
pub fn is_off(session: &str) -> Result<bool> {
    let out = cmd::run(
        "tmux",
        &[
            "display-message",
            "-p",
            "-t",
            &format!("={session}:"),
            "#{key-table}",
        ],
        cmd::FAST,
    )?;
    Ok(out.trim() == "off")
}

/// Turn `session`'s local keys off (`true`) or back on.
///
/// Idempotent: a session already in that state is left alone, so a press
/// never undoes one the user made by hand.
///
/// Not from inside a popup: a key pressed on a client goes to its popup
/// while one is open, so the binding would never see it. `defer` is for that.
pub fn set_off(session: &str, off: bool) -> Result<()> {
    let off_now = is_off(session)?;
    if off_now == off {
        return Ok(());
    }
    let bound_in = |table: &str| {
        cmd::run("tmux", &["list-keys", "-T", table, TOGGLE_KEY], cmd::FAST)
            .is_ok_and(|out| !out.trim().is_empty())
    };
    let bound = bound_in(if off { "root" } else { "off" });
    let way_back = !off || bound_in("off");
    let client = client_of(session)?;
    match plan(session, off_now, off, client.as_deref(), bound, way_back) {
        Plan::Nothing => {}
        Plan::Press(client) => {
            cmd::run(
                "tmux",
                &["send-keys", "-K", "-c", &client, TOGGLE_KEY],
                cmd::FAST,
            )?;
        }
        Plan::Set(commands) => {
            for args in &commands {
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                cmd::run("tmux", &args, cmd::FAST)?;
            }
            if let Some(client) = &client {
                // ok: only the status bar's redraw; the options are set.
                let _ = cmd::run("tmux", &["refresh-client", "-S", "-t", client], cmd::FAST);
            }
        }
    }
    Ok(())
}

/// Run `set_off` once the popup this runs in has closed.
///
/// tmux runs it in the background after a short delay; by then tmc has
/// exited and the popup with it, and the key reaches the binding.
pub fn defer(session: &str, off: bool) -> Result<()> {
    let exe = std::env::current_exe()?;
    let line = format!(
        "{} outer {} {}",
        super::argv::quote(&exe.to_string_lossy()),
        if off { "off" } else { "on" },
        super::argv::quote(session),
    );
    cmd::run("tmux", &["run-shell", "-b", "-d", "0.2", &line], cmd::FAST)?;
    Ok(())
}

/// The client showing `session`, the most recently active of several.
fn client_of(session: &str) -> Result<Option<String>> {
    let out = cmd::run(
        "tmux",
        &[
            "list-clients",
            "-F",
            "#{client_activity}\t#{client_session}\t#{client_name}",
        ],
        cmd::FAST,
    )?;
    Ok(pick_client(&out, session))
}

fn pick_client(listing: &str, session: &str) -> Option<String> {
    listing
        .lines()
        .filter_map(|line| {
            let mut f = line.splitn(3, '\t');
            let activity: u64 = f.next()?.parse().ok()?;
            let s = f.next()?;
            let name = f.next()?;
            (s == session).then(|| (activity, name.to_string()))
        })
        .max_by_key(|(activity, _)| *activity)
        .map(|(_, name)| name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_already_in_the_state_is_left_alone() {
        assert_eq!(
            plan("main", true, true, Some("/dev/ttys1"), true, true),
            Plan::Nothing
        );
        assert_eq!(plan("main", false, false, None, false, true), Plan::Nothing);
    }

    #[test]
    fn the_confs_own_toggle_is_pressed_when_it_is_bound() {
        assert_eq!(
            plan("main", false, true, Some("/dev/ttys1"), true, true),
            Plan::Press("/dev/ttys1".into())
        );
        assert_eq!(
            plan("main", true, false, Some("/dev/ttys1"), true, true),
            Plan::Press("/dev/ttys1".into())
        );
    }

    #[test]
    fn without_a_binding_or_a_client_the_options_are_set_on_that_session() {
        let Plan::Set(off) = plan("main", false, true, Some("/dev/ttys1"), false, true) else {
            panic!("expected Set");
        };
        assert_eq!(off[0], ["set-option", "-t", "=main:", "prefix", "None"]);
        assert_eq!(off[1], ["set-option", "-t", "=main:", "key-table", "off"]);
        let Plan::Set(on) = plan("main", true, false, None, true, true) else {
            panic!("expected Set");
        };
        assert_eq!(on[0], ["set-option", "-t", "=main:", "-u", "prefix"]);
        assert_eq!(on[1], ["set-option", "-t", "=main:", "-u", "key-table"]);
        assert_eq!(off.len(), 2, "the conf's way back is kept");
    }

    #[test]
    fn keys_turned_off_with_no_way_back_get_a_bare_f12() {
        let Plan::Set(off) = plan("main", false, true, Some("/dev/ttys1"), false, false) else {
            panic!("expected Set");
        };
        assert_eq!(off.len(), 3);
        assert_eq!(off[2], ["bind-key", "-T", "off", "F12", WAY_BACK]);
    }

    #[test]
    fn the_client_is_the_latest_one_on_that_session() {
        let listing = "100\tmain\t/dev/ttys1\n300\twork\t/dev/ttys2\n200\tmain\t/dev/ttys3\n";
        assert_eq!(pick_client(listing, "main").as_deref(), Some("/dev/ttys3"));
        assert_eq!(pick_client(listing, "other"), None);
    }
}

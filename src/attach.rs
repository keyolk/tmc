//! `tmc attach`: what a local window runs to sit on a remote tmux.
//!
//! A remote jump with no local window already connected opens one running
//! this, and it owns the connection for as long as the window lives:
//!
//! - While ssh is up, the local keys are off (`collect::outer`), so the
//!   prefix reaches the remote tmux. When ssh ends — a detach, a dropped
//!   link, the far server gone — they come back on.
//! - A link that drops after it had been up reconnects by itself, a few
//!   times, with a growing pause.
//! - A connection that cannot be made stops on a menu: what ssh said, the
//!   fix its error names (`warren login` when the sign-in has expired),
//!   reconnect, or close the window.

use std::io::{Read, Write};
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};

use crate::collect::{cmd, outer, remote};

/// How long ssh must have kept running before the local keys go off: the
/// popup that asked for this window has closed by then (a key pressed while
/// it is open goes to it), and a connection refused outright never takes
/// the keys at all.
const KEYS_OFF_AFTER: Duration = Duration::from_millis(400);

/// A connection up at least this long that ends in ssh's own failure (255)
/// was dropped, not refused, and is worth reconnecting without asking.
const DROPPED_AFTER: Duration = Duration::from_secs(10);

/// Reconnects in a row before asking.
const AUTO_RETRIES: u32 = 3;

/// The pane option naming the host a `tmc attach` pane sits on, so a later
/// jump finds this window instead of opening another.
pub const MARK: &str = "@tmc_attach";

pub fn run(host: &str, session: &str, target: &str) -> Result<()> {
    let args = remote::attach_args(host, session, target)?;
    let pane = std::env::var("TMUX_PANE").ok();
    let local = pane.as_deref().and_then(session_of);
    if let Some(pane) = &pane {
        // ok: only lets a later jump find this window; without it a jump
        // opens another one.
        let _ = cmd::run(
            "tmux",
            &["set-option", "-p", "-t", pane, MARK, host],
            cmd::FAST,
        );
    }

    let mut drops = 0;
    loop {
        let started = Instant::now();
        let attempt = connect(&args, pane.as_deref(), local.as_deref())?;
        let up = started.elapsed();
        if let Some(local) = &local
            && let Err(e) = outer::set_off(local, false)
        {
            eprintln!("\r\ntmc: could not give the local keys back: {e:#}");
        }
        if attempt.status.success() {
            return Ok(());
        }
        remote::forget(host);

        let fix = remote::named_fix(&attempt.stderr);
        if up >= DROPPED_AFTER {
            drops = 0; // it was connected: this is a new drop, not the last one
        }
        if next_step(attempt.status.code(), up, fix.is_some(), drops) == Step::Reconnect {
            drops += 1;
            let pause = Duration::from_secs(1 << (drops - 1));
            eprint!(
                "\r\ntmc: lost {host}; reconnecting in {}s ({drops}/{AUTO_RETRIES})\r\n",
                pause.as_secs()
            );
            thread::sleep(pause);
            continue;
        }
        drops = 0;

        match menu(host, &attempt, fix.as_deref())? {
            Choice::Fix => {
                let fix = fix.expect("Fix is offered only with a fix");
                println!("\r\n$ {}", fix.join(" "));
                match Command::new(&fix[0]).args(&fix[1..]).status() {
                    Ok(s) if s.success() => {}
                    Ok(s) => println!("tmc: `{}` failed ({s})", fix.join(" ")),
                    Err(e) => println!("tmc: could not run `{}`: {e}", fix.join(" ")),
                }
            }
            Choice::Reconnect => {}
            Choice::Close => return Ok(()),
        }
    }
}

struct Attempt {
    status: ExitStatus,
    /// The tail of what ssh wrote to stderr: its own errors and its
    /// `ProxyCommand`'s, the far side's output having gone to the terminal.
    stderr: String,
}

/// One ssh, on this terminal, until it ends.
///
/// stderr is passed through as it arrives and its tail kept for the menu.
fn connect(args: &[String], pane: Option<&str>, local: Option<&str>) -> Result<Attempt> {
    let mut child = Command::new("ssh")
        .args(args)
        .stderr(Stdio::piped())
        .spawn()
        .context("spawn ssh")?;
    let mut pipe = child.stderr.take().context("ssh stderr")?;
    let tee = thread::spawn(move || {
        const KEEP: usize = 4096;
        let mut tail: Vec<u8> = Vec::new();
        let mut buf = [0u8; 1024];
        let mut out = std::io::stderr();
        while let Ok(n) = pipe.read(&mut buf) {
            if n == 0 {
                break;
            }
            // ok: a terminal that will not take the copy loses only the copy.
            let _ = out.write_all(&buf[..n]);
            let _ = out.flush();
            tail.extend_from_slice(&buf[..n]);
            if tail.len() > KEEP {
                tail.drain(..tail.len() - KEEP);
            }
        }
        String::from_utf8_lossy(&tail).into_owned()
    });

    // Wait out the first moments: a connection refused outright ends here
    // and never takes the keys.
    let started = Instant::now();
    let mut ended = None;
    while started.elapsed() < KEYS_OFF_AFTER {
        if let Some(status) = child.try_wait()? {
            ended = Some(status);
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let status = match ended {
        Some(status) => status,
        None => {
            if let (Some(pane), Some(local)) = (pane, local)
                && on_screen(pane)
            {
                // ok: the remote tmux still works, only with the local
                // prefix in front of it until F12.
                let _ = outer::set_off(local, true);
            }
            child.wait()?
        }
    };
    let stderr = tee.join().unwrap_or_default();
    Ok(Attempt { status, stderr })
}

#[derive(Debug, PartialEq)]
enum Step {
    Reconnect,
    Ask,
}

/// Reconnect without asking only after a drop: ssh's own failure (255) on a
/// connection that had been up, or right after such a drop while the link
/// comes back. An error that names its fix always asks — retrying cannot
/// help an expired sign-in.
fn next_step(code: Option<i32>, up: Duration, has_fix: bool, drops: u32) -> Step {
    let dropped = code == Some(255) && (up >= DROPPED_AFTER || drops > 0);
    if dropped && !has_fix && drops < AUTO_RETRIES {
        Step::Reconnect
    } else {
        Step::Ask
    }
}

#[derive(Debug, PartialEq)]
enum Choice {
    Fix,
    Reconnect,
    Close,
}

fn menu(host: &str, attempt: &Attempt, fix: Option<&[String]>) -> Result<Choice> {
    let mut out = std::io::stdout();
    write!(out, "\r\n{}\r\n", headline(host, attempt.status))?;
    for line in last_lines(&attempt.stderr, 3) {
        write!(out, "  {line}\r\n")?;
    }
    write!(out, "\r\n")?;
    if let Some(fix) = fix {
        write!(out, "  enter  run `{}`, then reconnect\r\n", fix.join(" "))?;
        write!(out, "  r      reconnect\r\n")?;
    } else {
        write!(out, "  enter  reconnect\r\n")?;
    }
    write!(out, "  q      close this window\r\n")?;
    out.flush()?;

    enable_raw_mode()?;
    let choice = loop {
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        if let Some(choice) = choose(key.code, key.modifiers, fix.is_some()) {
            break choice;
        }
    };
    disable_raw_mode()?;
    Ok(choice)
}

fn choose(code: KeyCode, mods: KeyModifiers, has_fix: bool) -> Option<Choice> {
    match code {
        KeyCode::Enter if has_fix => Some(Choice::Fix),
        KeyCode::Enter | KeyCode::Char('r') => Some(Choice::Reconnect),
        KeyCode::Char('c') if mods.contains(KeyModifiers::CONTROL) => Some(Choice::Close),
        KeyCode::Char('q') | KeyCode::Esc => Some(Choice::Close),
        _ => None,
    }
}

fn headline(host: &str, status: ExitStatus) -> String {
    match status.code() {
        // ssh's own failure: it never got a session going.
        Some(255) => format!("tmc: could not reach {host}"),
        Some(code) => format!("tmc: the session on {host} ended (exit {code})"),
        None => format!("tmc: ssh to {host} was killed"),
    }
}

fn last_lines(text: &str, n: usize) -> Vec<&str> {
    let lines: Vec<&str> = text
        .split(['\n', '\r'])
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    lines[lines.len().saturating_sub(n)..].to_vec()
}

/// The local session `pane` is in.
fn session_of(pane: &str) -> Option<String> {
    cmd::run(
        "tmux",
        &["display-message", "-p", "-t", pane, "#{session_name}"],
        cmd::FAST,
    )
    .ok()
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty())
}

/// Whether `pane`'s window is the one its session shows, on some client.
/// The keys are only taken from a window being looked at.
fn on_screen(pane: &str) -> bool {
    cmd::run(
        "tmux",
        &[
            "display-message",
            "-p",
            "-t",
            pane,
            "#{window_active}:#{session_attached}",
        ],
        cmd::FAST,
    )
    .is_ok_and(|s| {
        let (active, attached) = s.trim().split_once(':').unwrap_or(("0", "0"));
        active == "1" && attached != "0"
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);

    #[test]
    fn a_drop_reconnects_by_itself_a_few_times_then_asks() {
        assert_eq!(next_step(Some(255), 60 * S, false, 0), Step::Reconnect);
        // The link is still down: the quick failures right after the drop
        // keep reconnecting until the budget is spent.
        assert_eq!(next_step(Some(255), S / 2, false, 1), Step::Reconnect);
        assert_eq!(next_step(Some(255), S / 2, false, AUTO_RETRIES), Step::Ask);
    }

    #[test]
    fn a_refused_connection_asks_at_once() {
        // Never connected: a wrong host, a stopped workspace.
        assert_eq!(next_step(Some(255), S, false, 0), Step::Ask);
        // An expired sign-in: retrying cannot help, the fix it names can.
        assert_eq!(next_step(Some(255), 60 * S, true, 0), Step::Ask);
        // The far side's own failure is not a dropped link.
        assert_eq!(next_step(Some(1), 60 * S, false, 0), Step::Ask);
        assert_eq!(next_step(None, 60 * S, false, 0), Step::Ask);
    }

    #[test]
    fn enter_runs_the_fix_when_there_is_one_and_reconnects_otherwise() {
        let none = KeyModifiers::NONE;
        assert_eq!(choose(KeyCode::Enter, none, true), Some(Choice::Fix));
        assert_eq!(choose(KeyCode::Enter, none, false), Some(Choice::Reconnect));
        assert_eq!(
            choose(KeyCode::Char('r'), none, true),
            Some(Choice::Reconnect)
        );
        assert_eq!(choose(KeyCode::Char('q'), none, true), Some(Choice::Close));
        assert_eq!(choose(KeyCode::Esc, none, false), Some(Choice::Close));
        assert_eq!(
            choose(KeyCode::Char('c'), KeyModifiers::CONTROL, false),
            Some(Choice::Close)
        );
        // Anything else is ignored rather than taken as a choice.
        assert_eq!(choose(KeyCode::Char('x'), none, true), None);
    }

    #[test]
    fn the_menu_shows_the_last_lines_ssh_wrote() {
        let err = "warren: dial: retrying in 1s\r\n\r\nwarren: the token was refused; run `warren login`\r\nConnection closed\n";
        assert_eq!(
            last_lines(err, 2),
            [
                "warren: the token was refused; run `warren login`",
                "Connection closed"
            ]
        );
        assert!(last_lines("", 3).is_empty());
    }
}

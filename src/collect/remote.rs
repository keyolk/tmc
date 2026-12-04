//! Another machine's tmux server, read over ssh.
//!
//! Agentless: the far side needs `tmux`, `ps` and `sh`, not a copy of tmc.
//! Every call is one `ssh <host> sh -c '<script>'`, so the reading costs one
//! round trip however many commands the script runs. Measured to a warren
//! workspace through its `ProxyCommand`: ~350 ms for a fresh connection,
//! ~230 ms over a multiplexed one — hence `ControlMaster`, and hence one
//! script rather than one ssh per command.
//!
//! Nothing here may hang the TUI: every call goes through `cmd::run` with
//! `REMOTE` as its timeout, and `BatchMode` makes ssh fail rather than wait
//! at a password prompt nobody can see.
//!
//! Even multiplexed, a round trip to warren measured anywhere from 0.2 s to
//! 1.2 s. So a reading also carries what every window is showing — moving the
//! cursor over remote windows then costs no ssh at all — and the last good
//! reading is kept on disk (`cached`), so the popup draws the remote rows the
//! moment it opens and the network only decides how fresh they are.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Result, bail};

use super::argv::quote;
use super::{cmd, proc, tmux};

/// Long enough for a cold connection through a proxy, short enough that a
/// dead link reads as an error within one remote tick or two.
pub const REMOTE: Duration = Duration::from_secs(10);

/// Rows of each window's screen a reading carries: about what the popup's
/// preview panel shows. Scrolling further back captures live.
const CAPTURE_LINES: u16 = 50;

/// Separates the script's three outputs. Not a valid `list-panes` row (no
/// tabs) nor a `ps` row (no leading pid), so it cannot be mistaken for data.
const MARK: &str = "@@tmc";

/// What one host's server looks like, with the process table its pane
/// commands are read from.
pub struct Reading {
    pub panes: Vec<tmux::Pane>,
    pub tree: proc::Tree,
    /// Set when the host answered but has no tmux server running. Not an
    /// error: a workspace between sessions is a normal state, and showing it
    /// as a failure would teach the user to ignore the error colour.
    pub no_server: bool,
    /// What each window's active pane shows, by `session:index`.
    pub captures: HashMap<String, String>,
}

/// Read every pane on `host`, the host's process table and every window's
/// screen, and keep the result for `cached`.
///
/// Only `comm` is read from `ps`: the remote rows need to know where claude
/// runs, not the command lines, which were nine tenths of the bytes.
pub fn read(host: &str) -> Result<Reading> {
    let script = format!(
        "tmux list-panes -a -F {format} 2>&1; echo {MARK}:$?; \
         ps -axo pid=,ppid=,comm=; echo {MARK}; \
         tmux list-windows -a -F {windows} 2>/dev/null | while IFS= read -r t; do \
         echo \"{MARK}-win $t\"; tmux capture-pane -p -J -t \"=$t\" -S -{CAPTURE_LINES} -E - 2>/dev/null \
         | awk {trim} | tail -n {CAPTURE_LINES}; done",
        format = quote(tmux::FORMAT),
        windows = quote("#{session_name}:#{window_index}"),
        // `-S -N` is N rows of history *plus the whole screen*, and a pane at
        // a prompt is mostly blank rows below it. Drop trailing spaces (which
        // `-J` keeps) and trailing blank rows, then keep the last N: what the
        // preview would show, at a fraction of the bytes.
        trim = quote("{sub(/[ \t]+$/, \"\")} NF{for(;n>0;n--)print \"\"; print; next} {n++}"),
    );
    let raw = ssh(host, &script)?;
    let reading = parse_reading(&raw)?;
    // ok: the cache only makes the next popup faster; this reading stands.
    let _ = store(&cache_file(host), &raw);
    Ok(reading)
}

/// The last good reading of `host` and its age in seconds, from disk.
pub fn cached(host: &str) -> Option<(Reading, u64)> {
    let path = cache_file(host);
    let raw = std::fs::read_to_string(&path).ok()?;
    let age = std::fs::metadata(&path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .map_or(0, |d| d.as_secs());
    Some((parse_reading(&raw).ok()?, age))
}

/// `~/.cache/tmc/remote/<host>`.
fn cache_file(host: &str) -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let name: String = host
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    // `.` and `..` survive the filter and would name the directory itself.
    let name = if name.chars().all(|c| c == '.') {
        "_".to_string()
    } else {
        name
    };
    home.join(".cache/tmc/remote").join(name)
}

/// Write `raw` to `path` whole or not at all, readable by this user only:
/// it holds what the remote screens were showing.
fn store(path: &Path, raw: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let dir = path.parent().expect("cache file has a directory");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(raw.as_bytes())?;
    drop(f);
    std::fs::rename(&tmp, path)
}

fn parse_reading(raw: &str) -> Result<Reading> {
    let (listing, rest) = raw
        .split_once(&format!("{MARK}:"))
        .ok_or_else(|| anyhow::anyhow!("the remote script did not run: {}", first_line(raw)))?;
    let (status, rest) = rest.split_once('\n').unwrap_or((rest, ""));
    let (table, screens) = rest.split_once(&format!("{MARK}\n")).unwrap_or((rest, ""));

    let mut no_server = false;
    if status.trim() != "0" {
        // tmux prints this for both "never started" and "socket gone";
        // either way there is nothing to list, and nothing is wrong.
        if listing.contains("no server running") || listing.contains("error connecting to") {
            no_server = true;
        } else {
            bail!("tmux: {}", first_line(listing));
        }
    }
    Ok(Reading {
        panes: tmux::parse_panes(listing),
        tree: proc::Tree::from_listing(table, ""),
        no_server,
        captures: parse_captures(screens),
    })
}

/// Split the screens section at each `@@tmc-win <target>` line.
fn parse_captures(raw: &str) -> HashMap<String, String> {
    let header = format!("{MARK}-win ");
    let mut out = HashMap::new();
    let mut current: Option<(String, String)> = None;
    for line in raw.lines() {
        if let Some(target) = line.strip_prefix(&header) {
            out.extend(current.take());
            current = Some((target.to_string(), String::new()));
        } else if let Some((_, body)) = current.as_mut() {
            body.push_str(line);
            body.push('\n');
        }
    }
    out.extend(current);
    out
}

fn first_line(s: &str) -> &str {
    s.lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
}

/// The last `lines` rows of a pane on `host`, as `tmux::capture_pane` reads
/// a local one.
pub fn capture_pane(host: &str, target: &str, lines: u16) -> Result<String> {
    let script = format!(
        "tmux capture-pane -p -J -t {} -S -{lines} -E -",
        quote(target)
    );
    ssh(host, &script)
}

/// One tmux client attached on `host`.
#[derive(Clone, Debug, PartialEq)]
pub struct Client {
    /// `client_name`, the tty — what `switch-client -c` takes.
    pub name: String,
    pub session: String,
    /// Seconds since the epoch of the client's last key or resize.
    pub activity: u64,
}

pub fn clients(host: &str) -> Result<Vec<Client>> {
    let format = "#{client_name}\t#{client_session}\t#{client_activity}";
    let raw = ssh(
        host,
        &format!("tmux list-clients -F {} 2>/dev/null; true", quote(format)),
    )?;
    Ok(parse_clients(&raw))
}

fn parse_clients(raw: &str) -> Vec<Client> {
    raw.lines()
        .filter_map(|line| {
            let mut f = line.splitn(3, '\t');
            Some(Client {
                name: f.next()?.to_string(),
                session: f.next()?.to_string(),
                activity: f.next()?.trim().parse().unwrap_or(0),
            })
        })
        .collect()
}

/// The client a switch should move: the one used last.
///
/// Over ssh there is no "current client" — tmux picks one by its own rules
/// when `-c` is left out, and those rules know nothing of which local window
/// the user is about to look at. Last activity is the best available
/// stand-in: it is the screen most recently in front of someone.
pub fn latest_client(clients: &[Client]) -> Option<&Client> {
    clients.iter().max_by_key(|c| c.activity)
}

/// Make `target` (`session:index`, or `session:` for the session's current
/// window) the window `client` shows.
///
/// `select-window` picks the window inside its session; `switch-client` then
/// only has to name the session, which is the target it is documented to
/// take.
pub fn show(host: &str, client: &str, session: &str, target: &str) -> Result<()> {
    let script = format!(
        "tmux select-window -t {t} 2>/dev/null; tmux switch-client -c {c} -t {s}",
        t = quote(target),
        c = quote(client),
        s = quote(&format!("={session}")),
    );
    ssh(host, &script).map(|_| ())
}

/// The command a new local window runs to sit on `session` on `host`:
/// `tmc attach`, which connects, reconnects and offers the fix when the
/// connection cannot be made (see `crate::attach`).
///
/// A login shell's command line, so every word is quoted for it.
pub fn attach_command(exe: &str, host: &str, session: &str, target: &str) -> String {
    [exe, "attach", host, session, target]
        .iter()
        .map(|w| quote(w))
        .collect::<Vec<_>>()
        .join(" ")
}

/// ssh's arguments for an interactive attach to `session` on `host`, first
/// making `target` its current window.
///
/// `new-session -A` attaches when the session is there and makes it when it
/// is not, so a reconnect after the far server restarted still lands
/// somewhere. Its `-s` is a name, matched exactly, unlike a target.
///
/// Not multiplexed: this connection lives as long as the window, and a dead
/// master must not take it down, nor it a master the popup's reads share.
/// Keep-alives notice a dead link in ~45 s instead of at the next keystroke.
pub fn attach_args(host: &str, session: &str, target: &str) -> Result<Vec<String>> {
    if host.starts_with('-') {
        bail!("{host}: not a host name");
    }
    let script = format!(
        "tmux select-window -t {t} 2>/dev/null; exec tmux new-session -A -s {s}",
        t = quote(target),
        s = quote(session),
    );
    Ok([
        "-t",
        "-o",
        "ServerAliveInterval=15",
        "-o",
        "ServerAliveCountMax=3",
        host,
        &format!("sh -c {}", quote(&script)),
    ]
    .iter()
    .map(|s| s.to_string())
    .collect())
}

/// Close the multiplexing master to `host`, if one is up.
///
/// After a link dies the master can linger, half-open, and every read the
/// popup makes through it fails until `ControlPersist` runs out. Closing it
/// makes the next read connect afresh.
pub fn forget(host: &str) {
    if host.starts_with('-') {
        return;
    }
    if let Some(path) = control_path() {
        let control = format!("ControlPath={path}");
        // ok: no master is the usual case, and there is nothing to undo.
        let _ = cmd::run("ssh", &["-o", &control, "-O", "exit", host], cmd::FAST);
    }
}

/// The command a failed connection's own error names as its fix:
/// "run `warren login`" gives `["warren", "login"]`.
///
/// Read from ssh's stderr, which carries only what ssh and its
/// `ProxyCommand` print on this machine: with `-t` the far side's output
/// goes to the terminal instead. Only a plain command is taken, never
/// anything a shell would have to interpret, and it is offered, not run.
pub fn named_fix(stderr: &str) -> Option<Vec<String>> {
    stderr.lines().rev().find_map(|line| {
        line.split('`').skip(1).step_by(2).find_map(|span| {
            let words: Vec<String> = span.split_whitespace().map(str::to_string).collect();
            let plain = span
                .chars()
                .all(|c| c.is_alphanumeric() || " ._-/=@:".contains(c));
            (plain && (2..=6).contains(&words.len())).then_some(words)
        })
    })
}

/// Run `script` on `host` under `sh`, whatever the login shell there is.
///
/// The script is one quoted word, spelled by `argv::quote` so that fish,
/// bash and zsh on the far side all hand `sh` the same text.
pub(crate) fn ssh(host: &str, script: &str) -> Result<String> {
    if host.starts_with('-') {
        bail!("{host}: not a host name");
    }
    let remote = format!("sh -c {}", quote(script));
    // Compression: a reading is mostly claude's box-drawing screens, ~150
    // bytes a line, and shrinks several times over. It takes effect on the
    // connection that becomes the master.
    let mut args = vec![
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=8",
        "-o",
        "Compression=yes",
    ];
    let control = control_path().map(|p| format!("ControlPath={p}"));
    if let Some(control) = &control {
        // Hours, not minutes: the popup is opened, used and closed many times
        // a day, and every open after the master has gone pays a full
        // handshake through the proxy.
        args.extend([
            "-o",
            "ControlMaster=auto",
            "-o",
            control,
            "-o",
            "ControlPersist=4h",
        ]);
    }
    args.extend(["-T", host, &remote]);
    cmd::run("ssh", &args, REMOTE)
}

/// Where the multiplexing sockets live.
///
/// Under `/tmp`, not `$TMPDIR`: a unix socket path is capped at 104 bytes on
/// macOS, `%C` alone is 40, and `$TMPDIR` there is already ~50. Per user and
/// 0700, because a control socket is a logged-in session anyone who can open
/// it may use.
///
/// `/tmp` is shared, so the directory may already be there and not be ours —
/// planted to collect sockets, or left by a reused uid. Anything but a real
/// directory owned by this user and closed to everyone else means `None`, and
/// ssh then connects without multiplexing: slower, never exposed.
fn control_path() -> Option<String> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    let dir = PathBuf::from(format!("/tmp/tmc-{uid}"));
    // ok: it usually exists already; the checks below decide either way.
    let _ = std::fs::DirBuilder::new().mode(0o700).create(&dir);
    let meta = std::fs::symlink_metadata(&dir).ok()?;
    let private = meta.is_dir() && meta.uid() == uid && meta.mode() & 0o077 == 0;
    private.then(|| format!("{}/%C", dir.display()))
}

/// The local pane already connected to `host`, if one is.
///
/// Found in the process tree: a pane whose descendants include a process
/// with `host` as one of its words — `ssh warren.default`, or the `ssh …
/// warren.default` that `warren ssh default` starts. Of several, the one in
/// an attached session, then the active one, wins: that is the window the
/// user last had it in.
pub fn local_attachment<'a>(
    panes: &'a [tmux::Pane],
    tree: &proc::Tree,
    host: &str,
) -> Option<&'a tmux::Pane> {
    let connected: Vec<&tmux::Pane> = panes
        .iter()
        .filter(|p| connects_to(tree, p.pid, host))
        .collect();
    connected
        .iter()
        .copied()
        .max_by_key(|p| (p.session_attached, p.window_active && p.active))
}

/// Whether a process under `root` names `host` as a whole word of its
/// command line.
fn connects_to(tree: &proc::Tree, root: u32, host: &str) -> bool {
    const MAX_DEPTH: usize = 8;
    let mut frontier = vec![root];
    for _ in 0..MAX_DEPTH {
        let mut next = Vec::new();
        for pid in frontier {
            for &kid in tree.children(pid) {
                let names_host = tree
                    .listed_args(kid)
                    .is_some_and(|args| args.split_whitespace().any(|w| w == host));
                if names_host {
                    return true;
                }
                next.push(kid);
            }
        }
        if next.is_empty() {
            return false;
        }
        frontier = next;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pane_row(session: &str, window: u32, pane: &str, pid: u32) -> String {
        [
            session,
            "1",
            &window.to_string(),
            "@1",
            "work",
            "layout",
            "1",
            "0",
            pane,
            &pid.to_string(),
            "/home/warren",
            "bash",
            "1",
            "",
            "",
            "",
            "",
            "0",
        ]
        .join("\t")
    }

    #[test]
    fn a_reading_splits_into_panes_and_a_process_table() {
        let raw = format!(
            "{}\n{MARK}:0\n10 1 bash\n11 10 claude\n{MARK}\n\
             {MARK}-win main:1\n$ cargo test\nok\n{MARK}-win my work:2\n{MARK}-win ops:3\nlogs\n",
            pane_row("main", 1, "%3", 10)
        );
        let r = parse_reading(&raw).unwrap();
        assert_eq!(r.panes.len(), 1);
        assert_eq!(r.panes[0].pane_id, "%3");
        assert!(!r.no_server);
        assert_eq!(r.tree.find_descendant(10, |c| c == "claude"), Some(11));
        assert_eq!(r.captures["main:1"], "$ cargo test\nok\n");
        assert_eq!(
            r.captures["my work:2"], "",
            "an empty screen is still listed"
        );
        assert_eq!(r.captures["ops:3"], "logs\n");
    }

    #[test]
    fn no_server_is_an_empty_reading_not_an_error() {
        let raw = format!(
            "no server running on /tmp/tmux-1000/default\n{MARK}:1\n1 0 init\n{MARK}\n1 init\n"
        );
        let r = parse_reading(&raw).unwrap();
        assert!(r.no_server);
        assert!(r.panes.is_empty());
    }

    #[test]
    fn a_missing_tmux_is_reported_with_what_the_shell_said() {
        let raw = format!("sh: 1: tmux: not found\n{MARK}:127\n{MARK}\n");
        let e = parse_reading(&raw).err().unwrap().to_string();
        assert!(e.contains("tmux: not found"), "{e}");
    }

    #[test]
    fn output_without_the_marker_is_an_error_not_an_empty_server() {
        // A login banner or a shell that refused the command: reading it as
        // "no panes" would quietly show an empty host.
        assert!(parse_reading("Permission denied\n").is_err());
    }

    #[test]
    fn a_stored_reading_comes_back_and_only_this_user_can_read_it() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("tmc-cache-test-{}", std::process::id()));
        let path = dir.join("remote/warren.default");
        store(&path, "x").unwrap();
        store(&path, "y").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "y");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "{mode:o}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_host_name_cannot_leave_the_cache_directory() {
        let f = cache_file("../../etc/passwd");
        assert_eq!(f.file_name().unwrap(), ".._.._etc_passwd");
        assert!(f.parent().unwrap().ends_with(".cache/tmc/remote"));
    }

    #[test]
    fn the_latest_client_is_the_one_used_last() {
        let c =
            parse_clients("/dev/pts/1\tmain\t100\n/dev/pts/4\twork\t300\n/dev/pts/2\tmain\t200\n");
        assert_eq!(latest_client(&c).unwrap().name, "/dev/pts/4");
        assert!(latest_client(&[]).is_none());
    }

    #[test]
    fn the_attach_command_survives_two_shells() {
        // The local shell unquotes `tmc attach`'s words; ssh hands the last
        // argument to the remote shell, which unquotes the script for `sh`.
        let cmd = attach_command("/x/tmc", "warren.default", "my work", "my work:3");
        let words: Vec<String> = crate::collect::argv::split_words(&cmd)
            .into_iter()
            .map(unquote)
            .collect();
        assert_eq!(
            words,
            ["/x/tmc", "attach", "warren.default", "my work", "my work:3"]
        );

        let args = attach_args("warren.default", "my work", "my work:3").unwrap();
        assert_eq!(args[0], "-t");
        assert_eq!(args[5], "warren.default");
        let remote: Vec<String> = crate::collect::argv::split_words(&args[6])
            .into_iter()
            .map(unquote)
            .collect();
        assert_eq!(remote[..2], ["sh", "-c"]);
        assert_eq!(
            remote[2],
            "tmux select-window -t 'my work:3' 2>/dev/null; exec tmux new-session -A -s 'my work'"
        );
        assert!(attach_args("-oProxyCommand=x", "s", "s:").is_err());
    }

    #[test]
    fn the_fix_an_error_names_is_offered_only_when_it_is_a_plain_command() {
        let expired = "warren: the token was refused or has expired; run `warren login` again\r\n\
                       kex_exchange_identification: Connection closed by remote host\n";
        assert_eq!(named_fix(expired).unwrap(), ["warren", "login"]);
        assert_eq!(
            named_fix("run `warren start default` first").unwrap(),
            ["warren", "start", "default"]
        );
        // A shell would have to read these; and one word is not a command
        // line anyone wrote as a fix.
        assert!(named_fix("run `rm -rf ~; echo`").is_none());
        assert!(named_fix("see `$(curl x)`").is_none());
        assert!(named_fix("the `ProxyCommand` failed").is_none());
        assert!(named_fix("Connection timed out").is_none());
    }

    /// What a POSIX shell makes of one word `quote` wrote.
    fn unquote(word: &str) -> String {
        let mut out = String::new();
        let mut in_quote = false;
        let mut chars = word.chars();
        while let Some(c) = chars.next() {
            match c {
                '\'' => in_quote = !in_quote,
                '\\' if !in_quote => out.extend(chars.next()),
                c => out.push(c),
            }
        }
        out
    }

    fn pane(session: &str, window: u32, pid: u32, attached: bool) -> tmux::Pane {
        tmux::parse_panes(&pane_row(session, window, "%1", pid))
            .pop()
            .map(|mut p| {
                p.session_attached = attached;
                p
            })
            .unwrap()
    }

    #[test]
    fn the_local_window_holding_an_ssh_to_the_host_is_found() {
        // `warren ssh default` starts the ssh that names the host; the pane's
        // own command names neither.
        let tree = proc::Tree::from_listing(
            "100 1 fish\n101 100 warren\n102 101 ssh\n200 1 fish\n201 200 ssh\n",
            "100 -fish\n101 warren ssh default\n\
             102 ssh -o User=warren warren.default\n\
             200 -fish\n201 ssh warren.regular\n",
        );
        let panes = vec![pane("a", 1, 200, true), pane("b", 2, 100, false)];
        let found = local_attachment(&panes, &tree, "warren.default").unwrap();
        assert_eq!(found.session, "b");
        assert!(local_attachment(&panes, &tree, "warren.other").is_none());
    }

    /// Against a real host: `TMC_TEST_HOST=warren.default cargo test --
    /// --ignored remote::tests::a_live_host`. Reads only — lists panes and
    /// clients and captures the first window; switches nothing.
    #[test]
    #[ignore]
    fn a_live_host_lists_captures_and_names_its_clients() {
        let host = std::env::var("TMC_TEST_HOST").expect("set TMC_TEST_HOST");
        let r = read(&host).expect("read");
        let first = r.panes.first().expect("the host runs at least one pane");
        let target = format!("{}:{}", first.session, first.window_index);
        let body = capture_pane(&host, &target, 20).expect("capture");
        let clients = clients(&host).expect("clients");
        eprintln!(
            "{} panes; {target} shows {} lines; clients: {clients:?}",
            r.panes.len(),
            body.lines().count()
        );
        assert!(!body.trim().is_empty(), "{target} captured nothing");
        // Which local window a switch would reuse, if this runs inside tmux.
        if let (Ok(panes), Ok(tree)) = (tmux::panes(), proc::Tree::capture_with_args()) {
            let found = local_attachment(&panes, &tree, &host)
                .map(|p| format!("{}:{} {}", p.session, p.window_index, p.pane_id));
            eprintln!("local window connected to {host}: {found:?}");
        }
    }

    /// How long the popup spends listing a host before its first frame:
    /// `TMC_TEST_HOST=warren.default cargo test --release -- --ignored
    /// remote::tests::the_cache`.
    #[test]
    #[ignore]
    fn the_cache_lists_a_host_in_milliseconds() {
        let host = std::env::var("TMC_TEST_HOST").expect("set TMC_TEST_HOST");
        let t = std::time::Instant::now();
        let (r, age) = cached(&host).expect("a cached reading; run the TUI once");
        let took = t.elapsed();
        eprintln!("{} panes, {age}s old, read in {took:?}", r.panes.len());
        assert!(took < std::time::Duration::from_millis(20), "{took:?}");
    }

    #[test]
    fn a_host_inside_a_longer_word_is_not_a_connection() {
        let tree =
            proc::Tree::from_listing("100 1 fish\n101 100 ssh\n", "101 ssh warren.default2\n");
        let panes = vec![pane("a", 1, 100, true)];
        assert!(local_attachment(&panes, &tree, "warren.default").is_none());
    }
}

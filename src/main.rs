mod arrange;
mod attach;
mod clock;
mod collect;
mod config;
mod fuzzy;
mod keymap;
mod layout;
mod ps;
mod rearrange;
mod ui;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use layout::point;

#[derive(Parser)]
#[command(
    name = "tmc",
    about = "tmux workspace control: snapshot, diff, restore",
    // The commit this binary came from. Installing is a separate step from
    // building, and a stale ~/.local/bin/tmc is otherwise invisible — you
    // notice it by wondering why a feature you just wrote does nothing.
    version = env!("TMC_COMMIT"),
)]
struct Cli {
    /// No subcommand opens the TUI — the common case, and what the `w` key
    /// binding runs.
    #[command(subcommand)]
    command: Option<Command>,

    /// Start on the tree instead of the search line.
    ///
    /// The TUI opens searching, since it is summoned to get somewhere. Pass
    /// this when the intent is to look at what changed rather than to jump.
    #[arg(long, global = true)]
    browse: bool,

    /// Start on the search line: what no flag does already.
    ///
    /// For tmux bindings. `display-popup … tmc` is one word, which tmux hands
    /// to `default-shell -c`; fish takes 150–440 ms to start, longer than
    /// all of tmc's own startup. `display-popup … tmc --search` is two words,
    /// which tmux runs directly.
    #[arg(long, global = true, conflicts_with = "browse")]
    search: bool,
}

#[derive(Subcommand)]
enum WindowCmd {
    /// Move WINDOWS to session TO, renumbering the sessions they left.
    Send {
        /// Windows to move: `@id` or `session:index`.
        #[arg(required = true)]
        windows: Vec<String>,
        /// The session to move them into.
        #[arg(long)]
        to: String,
    },
    /// Merge WINDOWS into INTO: every pane of them joins INTO, which may be
    /// one of them; the windows left empty close. Several panes are tiled.
    Merge {
        /// Windows whose panes move: `@id` or `session:index`.
        #[arg(required = true)]
        windows: Vec<String>,
        /// The window that keeps them all.
        #[arg(long)]
        into: String,
    },
}

#[derive(Subcommand)]
enum Command {
    /// Explore the tmux process tree, scoped to the current window by default.
    Ps {
        /// Show every session on the tmux server.
        #[arg(long, conflicts_with_all = ["window", "pane"])]
        server: bool,
        /// Show this window (`@id` or `session:index`).
        #[arg(long)]
        window: Option<String>,
        /// Show this pane (`%id` or `session:window.pane`).
        #[arg(long, conflicts_with = "window")]
        pane: Option<String>,
        /// Print a one-shot text tree (also used when stdout is redirected).
        #[arg(long)]
        plain: bool,
        /// Show full command lines in the text tree.
        #[arg(long)]
        args: bool,
    },
    /// Write a restore point for every session on the server.
    Save {
        /// Name for the restore point. Defaults to a UTC timestamp.
        name: Option<String>,
        /// Print what would be written without touching the filesystem.
        #[arg(long)]
        dry_run: bool,
    },
    /// The hourly snapshot: write one per session, then prune.
    Autosave {
        /// Skip the write when nothing has changed since the last snapshot.
        /// Lets tmux hooks fire this on every window change without filling
        /// the disk with identical points.
        #[arg(long)]
        if_drifted: bool,
    },
    /// Check a restore point for problems before you need it.
    Doctor {
        /// Restore point to check. Defaults to checking every one.
        name: Option<String>,
    },
    /// Lay a window out by what its panes are: pick a preset with a preview,
    /// or name one to apply it.
    Layout {
        /// Preset to apply without the picker (`--list` names them).
        preset: Option<String>,
        /// Window to arrange (`@id`, `session:index`, or a pane in it).
        /// Defaults to the window of $TMUX_PANE.
        #[arg(long)]
        window: Option<String>,
        /// Print the presets and what each does.
        #[arg(long)]
        list: bool,
        /// Print the layout tmux would get instead of applying it.
        #[arg(long)]
        dry_run: bool,
    },
    /// Pick a tmux paste buffer and paste it.
    Clipboard {
        /// Pane to paste into. Defaults to $TMUX_PANE, the pane that ran this.
        #[arg(long)]
        target: Option<String>,
    },
    /// Pick links in sight from a tmux window — its panes' scrollback, OSC 8
    /// hyperlinks, the visible Chrome tabs and tweb pages, and a tmux nested
    /// over ssh — and hand the chosen URLs to a command.
    ///
    /// `tmc grab --each tmux-chrome add` adds them to the window's Chrome tab
    /// group. Without a command the URLs are printed, one per line.
    Grab {
        /// A pane of the window to read. Defaults to $TMUX_PANE.
        #[arg(long, short = 't')]
        target: Option<String>,
        /// What Enter does, shown at the bottom.
        #[arg(long)]
        title: Option<String>,
        /// Run the command once per URL, for one that takes a single URL
        /// (`tmux-chrome add`).
        #[arg(long)]
        each: bool,
        /// The command the chosen URLs are appended to as arguments.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        then: Vec<String>,
    },
    /// Send a copy-mode command to a pane.
    CopyMode {
        /// Pane to act on. Defaults to $TMUX_PANE.
        #[arg(long)]
        target: Option<String>,
    },
    /// Render one TUI frame as text, for reviewing the layout.
    Snapshot {
        #[arg(long, default_value = "100")]
        width: u16,
        #[arg(long, default_value = "24")]
        height: u16,
        /// Render the tree instead of the search line the TUI opens on.
        #[arg(long)]
        tree: bool,
        /// Expand this window's panes, e.g. `projects:1`.
        #[arg(long)]
        expand: Option<String>,
        /// Render the `x` menu over the frame.
        #[arg(long)]
        menu: bool,
    },
    /// Show what has changed since a restore point.
    Diff {
        /// Restore point to compare against. Defaults to the newest.
        name: Option<String>,
        /// List unchanged windows too.
        #[arg(long)]
        all: bool,
    },
    /// Show the restore points on disk, newest first.
    List,
    /// Sit on a tmux session on another machine, reconnecting when the link
    /// drops: what the window a remote jump opens runs.
    #[command(hide = true)]
    Attach {
        host: String,
        session: String,
        /// The window to show first: `session:index`, or `session:`.
        target: String,
    },
    /// Turn a session's local keys on or off, as its F12 binding does.
    #[command(hide = true)]
    Outer {
        #[arg(value_parser = ["on", "off"])]
        state: String,
        session: String,
    },
    /// Move windows to another session, or merge windows into one.
    ///
    /// The same moves as the TUI's `x s` and `x m`, for scripts and other
    /// front ends (the cc-mods office drags windows with these).
    Window {
        #[command(subcommand)]
        action: WindowCmd,
    },
    /// Bring a restore point back.
    Load {
        /// Restore point name, e.g. `auto:20260829T204041Z` or `saved:mypoint`.
        /// Defaults to the newest.
        name: Option<String>,
        /// Restore only this session; repeatable.
        #[arg(long = "session", short)]
        sessions: Vec<String>,
        /// Print what would be created without touching tmux.
        #[arg(long)]
        dry_run: bool,
        /// Replace a session that is already running with the point's.
        ///
        /// Irreversible: every window and pane in the live session goes. What
        /// would be lost is printed first, and the run stops for confirmation
        /// unless --yes is also given. Safe to run inside the session being
        /// replaced: the old one is closed last, and its clients move to the
        /// rebuilt one.
        #[arg(long)]
        force: bool,
        /// Skip the confirmation prompt that --force asks for.
        #[arg(long)]
        yes: bool,
        /// Run commands matching this pattern instead of leaving them at the
        /// prompt; repeatable. Replaces `restore.autorun` from the config file
        /// rather than adding to it, so one run can be decided entirely here.
        #[arg(long = "autorun")]
        autorun: Vec<String>,
        /// Leave every command at the prompt, whatever the config says.
        #[arg(long, conflicts_with = "autorun")]
        no_autorun: bool,
    },
    /// Print the effective configuration and where it came from.
    Config,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let Some(command) = cli.command else {
        return tui(!cli.browse);
    };
    match command {
        Command::Ps {
            server,
            window,
            pane,
            plain,
            args,
        } => ps::run(server, window, pane, plain, args),
        Command::Save { name, dry_run } => save(name, dry_run),
        Command::Autosave { if_drifted } => autosave(if_drifted),
        Command::List => list(),
        Command::Attach {
            host,
            session,
            target,
        } => attach::run(&host, &session, &target),
        Command::Outer { state, session } => collect::outer::set_off(&session, state == "off"),
        Command::Diff { name, all } => diff(name, all),
        Command::Snapshot {
            width,
            height,
            tree,
            expand,
            menu,
        } => snapshot(width, height, !tree, expand, menu),
        Command::Doctor { name } => doctor(name),
        Command::Layout {
            preset,
            window,
            list,
            dry_run,
        } => layout(preset, window, list, dry_run),
        Command::Clipboard { target } => ui::clipboard::run(&target.unwrap_or_else(current_pane)),
        Command::Grab {
            target,
            title,
            each,
            then,
        } => ui::grab::run(&target.unwrap_or_else(current_pane), title, each, &then),
        Command::CopyMode { target } => copy_mode(&target.unwrap_or_else(current_pane)),
        Command::Load {
            name,
            sessions,
            dry_run,
            force,
            yes,
            autorun,
            no_autorun,
        } => {
            let over = if no_autorun {
                Some(Vec::new())
            } else if autorun.is_empty() {
                None
            } else {
                Some(autorun)
            };
            load(name, &sessions, dry_run, force, yes, over)
        }
        Command::Config => show_config(),
        Command::Window { action } => window(action),
    }
}

/// `tmc window send|merge`: one line for what moved, one per failure on
/// stderr, and a failing exit status if anything did not move.
fn window(action: WindowCmd) -> Result<()> {
    let out = match action {
        WindowCmd::Send { windows, to } => {
            let out = rearrange::send_windows(&windows, &to);
            println!("moved {} window(s) to {to}", out.moved);
            out
        }
        WindowCmd::Merge { windows, into } => {
            let into = rearrange::window_id(&into)?;
            let panes = rearrange::panes_of(&windows)?;
            let out = rearrange::join_panes(&panes, &into);
            println!(
                "merged {} window(s) — {} pane(s) into {into}",
                windows.len(),
                out.moved
            );
            out
        }
    };
    for f in &out.failed {
        eprintln!("failed: {f}");
    }
    if !out.failed.is_empty() {
        anyhow::bail!("{} move(s) failed", out.failed.len());
    }
    Ok(())
}

/// Print the effective config, so `autorun` can be checked without restoring.
///
/// Whether a pattern list is in force is otherwise only observable by running
/// a restore and watching what starts, which is the wrong place to find out.
fn show_config() -> Result<()> {
    let path = config::path();
    let cfg = config::load()?;
    println!(
        "config: {} ({})",
        path.display(),
        if path.exists() {
            "read"
        } else {
            "absent; using defaults"
        }
    );
    println!("\n[restore]");
    if cfg.restore.autorun.is_empty() {
        println!("  autorun = []   # every command is typed, none submitted");
    } else {
        println!("  autorun = {:?}", cfg.restore.autorun);
    }
    println!("\n[remote]");
    if cfg.remote.hosts.is_empty() {
        println!("  hosts = []   # only this machine's tmux is listed");
    } else {
        println!("  hosts = {:?}", cfg.remote.hosts);
    }
    Ok(())
}

fn save(name: Option<String>, dry_run: bool) -> Result<()> {
    let Some(sessions) = snapshot_now()? else {
        println!("no tmux panes; nothing to save");
        return Ok(());
    };

    // A restore point is the whole workspace, not one session: saving them
    // separately made it impossible to bring a dashboard+projects pair back as
    // it was at one moment.
    let name = name.unwrap_or_else(|| clock::now().compact);
    if name == "autosave" {
        anyhow::bail!("'autosave' is reserved for the hourly snapshots");
    }
    let point = layout::save::layout_dir().join(name.replace('/', "_"));

    for session in &sessions {
        println!("  {}", describe(session));
        if !dry_run {
            let path = point.join(format!("{}.json", session.session.replace('/', "_")));
            layout::save::write(session, &path)?;
        }
    }

    let verb = if dry_run { "would write" } else { "saved" };
    println!(
        "\n{verb} {} session(s) -> {}",
        sessions.len(),
        point.display()
    );
    Ok(())
}

fn autosave(if_drifted: bool) -> Result<()> {
    let now = clock::now();
    let root = layout::save::layout_dir().join("autosave");

    let panes = collect::tmux::panes().context("list tmux panes")?;
    if panes.is_empty() {
        // No server — e.g. after a reboot, before tmux runs. Not an error: the
        // job fires on a timer regardless.
        println!("{} autosave: no tmux server", now.timestamp);
        return Ok(());
    }
    let tree = collect::proc::Tree::capture_with_args().context("read process table")?;
    let sessions = layout::save::snapshot(&panes, &tree, &now.timestamp);

    if if_drifted && !drifted_since_last(&root, &panes, &tree)? {
        println!("{} autosave: no drift; skipped", now.timestamp);
        return Ok(());
    }

    let written = layout::autosave::write(&root, &sessions, &now.compact)?;
    let pruned_snapshots = layout::autosave::prune_old(&root, layout::autosave::KEEP);
    let pruned_sessions = layout::autosave::prune_dead(
        &root,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        layout::autosave::MAX_AGE_DAYS,
        layout::autosave::session_is_live,
    );

    // One line, because this goes to a log file that is read by tailing it.
    let mut line = format!(
        "{} autosave: {written} session(s) -> {}/<session>/{}.json",
        now.timestamp,
        root.display(),
        now.compact,
    );
    if pruned_snapshots > 0 {
        line.push_str(&format!(" (pruned {pruned_snapshots} snapshot(s)"));
        if pruned_sessions > 0 {
            line.push_str(&format!(", {pruned_sessions} dead session(s)"));
        }
        line.push(')');
    } else if pruned_sessions > 0 {
        line.push_str(&format!(" (pruned {pruned_sessions} dead session(s))"));
    }
    println!("{line}");
    Ok(())
}

fn list() -> Result<()> {
    let points = point::list(&layout::save::layout_dir());
    if points.is_empty() {
        println!("no restore points");
        return Ok(());
    }

    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    for p in &points {
        // The label answers "what was I working on", which the timestamp alone
        // never did — every hourly point otherwise looks identical. Files
        // written by tmux.sh have no label, so one is derived from the window
        // names on read rather than showing a blank column.
        let label = point::read(&p.reference)
            .ok()
            .map(|sessions| label_for(&sessions))
            .unwrap_or_default();
        println!(
            "{:<26} {:>9}  {} session(s)  {label}",
            p.name,
            clock::age_of(&p.sort_key, now_secs),
            p.sessions,
        );
    }
    Ok(())
}

/// A point's label: the stored one when present, else derived from the window
/// names across every session it holds.
fn label_for(sessions: &[layout::Session]) -> String {
    if let Some(stored) = sessions.iter().find_map(|s| s.label.as_deref()) {
        return stored.to_string();
    }
    const SHOWN: usize = 3;
    let names: Vec<&str> = sessions
        .iter()
        .flat_map(|s| &s.windows)
        .map(|w| w.name.as_str())
        .collect();
    let head = names
        .iter()
        .take(SHOWN)
        .copied()
        .collect::<Vec<_>>()
        .join(", ");
    match names.len().saturating_sub(SHOWN) {
        0 => head,
        rest => format!("{head} +{rest}"),
    }
}

fn load(
    name: Option<String>,
    only: &[String],
    dry_run: bool,
    force: bool,
    yes: bool,
    // `--autorun`/`--no-autorun`, replacing the config's list for this run.
    autorun_override: Option<Vec<String>>,
) -> Result<()> {
    let points = point::list(&layout::save::layout_dir());
    let chosen = match &name {
        Some(wanted) => points
            .iter()
            .find(|p| &p.name == wanted || p.name.ends_with(wanted.as_str()))
            .with_context(|| format!("no restore point matching '{wanted}'"))?,
        None => points.first().context("no restore points on disk")?,
    };

    let sessions = point::read(&chosen.reference)?;
    let wanted: Vec<&layout::Session> = sessions
        .iter()
        .filter(|s| only.is_empty() || only.contains(&s.session))
        .collect();
    if wanted.is_empty() {
        anyhow::bail!(
            "restore point '{}' holds none of the requested sessions",
            chosen.name
        );
    }

    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    println!(
        "restore point: {}  ({})",
        chosen.name,
        clock::age_of(&chosen.sort_key, now_secs)
    );
    for s in &wanted {
        println!("  {}", describe(s));
    }
    println!();
    // Without a name the newest point is restored. Say so when that point is
    // stale or partial: on 2026-11-01 autosave had been silent for 10 days and
    // `tmc load` quietly brought back two of four sessions. The silence left
    // no trace in the autosave log — launchd refused to spawn a rebuilt tmc
    // (OS_REASON_CODESIGNING) — so the age of the point is the only signal.
    if name.is_none() {
        warn_if_stale(chosen, now_secs);
    }
    if only.is_empty() {
        name_left_out(&sessions, now_secs);
    }

    // With --force the live sessions are about to be destroyed. Show what that
    // costs first — the same comparison `tmc diff` prints — because "restore
    // the 08:58 point" and "throw away everything since 08:58" are one action
    // described from two ends.
    if force && !dry_run {
        let live = collect::tmux::panes().unwrap_or_default();
        let clashing: Vec<&&layout::Session> = wanted
            .iter()
            .filter(|s| live.iter().any(|p| p.session == s.session))
            .collect();

        if !clashing.is_empty() {
            let tree = collect::proc::Tree::capture_with_args()?;
            let owned: Vec<layout::Session> = clashing.iter().map(|s| (**s).clone()).collect();
            // Only the sessions being replaced: every other live window would
            // otherwise show up as "created since the point, would be lost".
            let replaced: Vec<_> = live
                .iter()
                .filter(|p| owned.iter().any(|s| s.session == p.session))
                .cloned()
                .collect();
            let d = layout::diff::compare(&replaced, &owned, &tree);
            let (modified, added, removed) = d.counts();

            println!(
                "--force replaces the running session(s) with the point.\n\
                 {added} window(s) created since the point would be lost, \
                 {modified} changed, {removed} brought back.\n"
            );
            for w in &d.windows {
                if w.change == layout::diff::Change::Same {
                    continue;
                }
                println!("  {} {:<22} {}", w.change.marker(), w.target(), w.name);
                for reason in &w.reasons {
                    println!("        {reason}");
                }
            }
            println!();

            if !yes && !confirm("close them and restore?")? {
                println!("cancelled; nothing changed");
                return Ok(());
            }
        }
    }

    let autorun = match autorun_override {
        Some(autorun) => config::Restore { autorun },
        None => config::load()?.restore,
    };
    let mut total = layout::restore::Report::default();
    let mut server = layout::restore::Server;
    // Sessions a forced restore replaced. Closed only at the very end: one of
    // them may hold the pane this process runs in.
    let mut retired: Vec<String> = Vec::new();
    for s in &wanted {
        let report = match layout::restore::session(
            &mut server,
            s,
            layout::restore::Selection::all(),
            &autorun,
            dry_run,
            force,
        ) {
            Ok(report) => report,
            Err(e) => {
                // Said before closing anything, since closing tmc's own
                // session ends this process before the error would print.
                eprintln!("{}: {e:#}", s.session);
                layout::restore::retire(&mut server, &retired)?;
                return Err(e);
            }
        };
        retired.extend(report.retired.clone());
        for note in &report.notes {
            println!("  {}: {note}", s.session);
        }
        total.windows += report.windows;
        total.panes += report.panes;
        total.missing_panes += report.missing_panes;
        total.commands_prefilled += report.commands_prefilled;
        total.commands_run += report.commands_run;
    }

    let verb = if dry_run { "would restore" } else { "restored" };
    println!(
        "\n{verb} {} window(s), {} pane(s), {} command(s) prefilled",
        total.windows, total.panes, total.commands_prefilled,
    );
    // Named separately, and always when non-zero: prefilling is reversible by
    // pressing ctrl-c at a prompt, and running is not.
    if total.commands_run > 0 {
        let verb = if dry_run { "would run" } else { "ran" };
        println!("{verb} {} command(s) matching autorun", total.commands_run);
    }
    if total.missing_panes > 0 {
        println!("{} pane(s) did not fit the display", total.missing_panes);
    }
    if !retired.is_empty() {
        // Flushed now: closing the session this runs in ends the process.
        use std::io::Write as _;
        std::io::stdout().flush()?;
        layout::restore::retire(&mut server, &retired)?;
    }
    Ok(())
}

/// Autosave runs hourly; a newest autosave older than this means it stopped.
const AUTOSAVE_STALE_SECS: u64 = 3 * 3600;

fn warn_if_stale(chosen: &point::Point, now_secs: u64) {
    if !chosen.is_auto {
        return;
    }
    let Some(age) = clock::secs_since(&chosen.sort_key, now_secs) else {
        return;
    };
    if age > AUTOSAVE_STALE_SECS {
        println!(
            "warning: the newest autosave is from {} — autosave has not written since,\n\
             \x20        so sessions started after it were never saved. Check its log;\n\
             \x20        if the log is silent too, launchd may be refusing to start tmc\n\
             \x20        (`launchctl print gui/$UID/<label>` shows the last exit reason).\n",
            clock::age_of(&chosen.sort_key, now_secs),
        );
    }
}

/// Name autosaved sessions the point does not hold and how to restore each.
fn name_left_out(restoring: &[layout::Session], now_secs: u64) {
    let root = layout::save::layout_dir().join("autosave");
    let left_out: Vec<(String, String)> = point::newest_per_session(&root)
        .into_iter()
        // Autosave directories are session names with `/` made safe.
        .filter(|(dir, _)| {
            !restoring
                .iter()
                .any(|s| s.session.replace('/', "_") == *dir)
        })
        .filter(|(dir, _)| !layout::autosave::session_is_live(dir))
        .collect();
    if left_out.is_empty() {
        return;
    }
    println!("not in this point (restore one with the command shown):");
    for (session, stamp) in &left_out {
        println!(
            "  {session:<12} last saved {:>9}   tmc load auto:{stamp} -s {session}",
            clock::age_of(stamp, now_secs),
        );
    }
    println!();
}

/// Snapshot every live session, or `None` when there is no tmux server.
fn snapshot_now() -> Result<Option<Vec<layout::Session>>> {
    let panes = collect::tmux::panes().context("list tmux panes")?;
    if panes.is_empty() {
        return Ok(None);
    }
    let tree = collect::proc::Tree::capture_with_args().context("read process table")?;
    Ok(Some(layout::save::snapshot(
        &panes,
        &tree,
        &clock::now().timestamp,
    )))
}

fn describe(s: &layout::Session) -> String {
    let panes: usize = s.windows.iter().map(|w| w.panes.len()).sum();
    format!(
        "{}: {} windows, {} panes  [{}]",
        s.session,
        s.windows.len(),
        panes,
        label_for(std::slice::from_ref(s)),
    )
}

/// Open the TUI, then act on what it chose.
///
/// The switch happens here rather than inside the loop: tmux's `select-window`
/// while the alternate screen is still up leaves the terminal in a state the
/// restored screen then paints over.
fn tui(search: bool) -> Result<()> {
    match ui::app::run(search)? {
        ui::app::Outcome::Quit => Ok(()),
        ui::app::Outcome::Switch(target) => {
            let (session, _) = target.split_once(':').unwrap_or((&target, ""));
            collect::cmd::run(
                "tmux",
                &["select-window", "-t", &target],
                collect::cmd::FAST,
            )?;
            // Only needed when the target lives in another session; harmless
            // otherwise, and cheaper than asking which session is attached.
            let _ = collect::cmd::run(
                "tmux",
                &["switch-client", "-t", session],
                collect::cmd::FAST,
            );
            Ok(())
        }
        ui::app::Outcome::SwitchRemote(jump) => switch_remote(&jump),
    }
}

/// Bring up a window on another machine.
///
/// Reuses the local window already connected to that host when there is one
/// with a tmux client behind it: that window is selected here and its client
/// over there is moved to the target. Otherwise a new local window attaches.
/// A connected pane whose host shows no client is a plain shell over ssh,
/// not tmux, and gets a new window too rather than keys typed into it.
fn switch_remote(jump: &ui::remote::Jump) -> Result<()> {
    let target = jump.target();
    let panes = collect::tmux::panes()?;
    let tree = collect::proc::Tree::capture_with_args()?;
    let local = collect::remote::local_attachment(&panes, &tree, &jump.host);
    // A host whose last read failed is not asked again: that would hold the
    // popup open for the whole ssh timeout before the same failure.
    let client = match jump.offline {
        true => None,
        false => collect::remote::clients(&jump.host)
            .ok()
            .and_then(|c| collect::remote::latest_client(&c).cloned()),
    };
    match (local, client) {
        (Some(pane), Some(client)) => {
            collect::remote::show(&jump.host, &client.name, &jump.session, &target)?;
            focus(pane)?;
            // After tmc exits: the popup takes keys pressed while it is open.
            collect::outer::defer(&pane.session, true)
        }
        // The window is a `tmc attach` that lost its link: it is showing the
        // way back (reconnect, or the fix the error named) already.
        (Some(pane), None) if attach_pane(&pane.pane_id).as_deref() == Some(&jump.host) => {
            focus(pane)
        }
        // No window, or one whose connection is gone (a `warren ssh` whose
        // sign-in expired cannot get it back): a window that can recover.
        _ => {
            let exe = std::env::current_exe().context("find the tmc binary")?;
            let command = collect::remote::attach_command(
                &exe.to_string_lossy(),
                &jump.host,
                &jump.session,
                &target,
            );
            collect::cmd::run(
                "tmux",
                &["new-window", "-n", &jump.host, &command],
                collect::cmd::FAST,
            )?;
            Ok(())
        }
    }
}

/// Show `pane`'s window, in its session, on this client.
fn focus(pane: &collect::tmux::Pane) -> Result<()> {
    let window = format!("{}:{}", pane.session, pane.window_index);
    collect::cmd::run(
        "tmux",
        &["select-window", "-t", &window],
        collect::cmd::FAST,
    )?;
    // ok: a window with one pane has nothing to select.
    let _ = collect::cmd::run(
        "tmux",
        &["select-pane", "-t", &pane.pane_id],
        collect::cmd::FAST,
    );
    // ok: already in that session when the window is in the current one.
    let _ = collect::cmd::run(
        "tmux",
        &["switch-client", "-t", &pane.session],
        collect::cmd::FAST,
    );
    Ok(())
}

/// The host a `tmc attach` pane sits on; `None` for any other pane.
fn attach_pane(pane: &str) -> Option<String> {
    collect::cmd::run(
        "tmux",
        &["show-options", "-pqv", "-t", pane, attach::MARK],
        collect::cmd::FAST,
    )
    .ok()
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty())
}

/// Whether the live workspace differs from the newest autosave.
///
/// Uses the same comparison the `diff` command shows, deliberately. An earlier
/// version compared the serialized windows and treated any difference as
/// drift, which fired on every run: snapshots written by tmux.sh carry none of
/// tmc's fields (`pane_id`, `shell_only`, `session_confidence`), so a workspace
/// nobody had touched still looked changed. Drift has to mean what the user
/// would recognize as a change, not what the file format happens to record.
fn drifted_since_last(
    root: &std::path::Path,
    live: &[collect::tmux::Pane],
    tree: &collect::proc::Tree,
) -> Result<bool> {
    let points = point::list(root.parent().unwrap_or(root));
    let Some(previous) = points.iter().find(|p| p.is_auto) else {
        return Ok(true); // nothing to compare against yet
    };
    let saved = point::read(&previous.reference)?;
    Ok(layout::diff::compare(live, &saved, tree).has_drift())
}

fn diff(name: Option<String>, all: bool) -> Result<()> {
    let points = point::list(&layout::save::layout_dir());
    let chosen = match &name {
        Some(wanted) => points
            .iter()
            .find(|p| &p.name == wanted || p.name.ends_with(wanted.as_str()))
            .with_context(|| format!("no restore point matching '{wanted}'"))?,
        None => points.first().context("no restore points on disk")?,
    };
    let saved = point::read(&chosen.reference)?;

    let panes = collect::tmux::panes().context("list tmux panes")?;
    let tree = collect::proc::Tree::capture_with_args().context("read process table")?;
    let diff = layout::diff::compare(&panes, &saved, &tree);

    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (modified, added, removed) = diff.counts();
    println!(
        "{}  ({})\n{modified} changed, {added} added, {removed} removed\n",
        chosen.name,
        clock::age_of(&chosen.sort_key, now_secs),
    );

    for w in &diff.windows {
        if w.change == layout::diff::Change::Same && !all {
            continue;
        }
        println!("{} {:<24} {}", w.change.marker(), w.target(), w.name);
        for reason in &w.reasons {
            println!("      {reason}");
        }
    }

    if !diff.has_drift() {
        println!("no changes");
    }
    Ok(())
}

/// Render one frame at a fixed size. How the layout is reviewed without an
/// interactive terminal.
fn snapshot(
    width: u16,
    height: u16,
    searching: bool,
    expand: Option<String>,
    menu: bool,
) -> Result<()> {
    let points = point::list(&layout::save::layout_dir());
    let mut model = ui::model::Model::new(points);
    model.theme = ui::theme::Theme::detect();
    model.searching = searching;
    model.menu = menu;
    if let Some(target) = expand {
        model.expanded.insert(target);
    }

    let panes = collect::tmux::panes().unwrap_or_default();
    let tree = collect::proc::Tree::capture_with_args()?;
    let pending = collect::notify::load();
    let saved = match model.current_point() {
        Some(p) => point::read(&p.reference).unwrap_or_default(),
        None => Vec::new(),
    };
    // As the TUI does: a config that does not parse costs the remote rows
    // and is said, rather than failing the whole frame.
    match config::load() {
        Ok(cfg) => model.remotes = cfg.remote.hosts.iter().map(ui::remote::Host::new).collect(),
        Err(e) => model.status.error(format!("{e:#}")),
    }
    model.refresh(&panes, &saved, &tree, &pending);
    let hosts: Vec<String> = model.remotes.iter().map(|h| h.name.clone()).collect();
    for host in hosts {
        let reading = collect::remote::read(&host);
        model.set_remote(&host, reading);
    }
    // The TUI opens on the window it was summoned from; a snapshot that
    // started at row 0 would show a frame the user never gets.
    if let Some(target) = ui::app::summoning_window() {
        model.focus(&target);
    }
    // The TUI fetches this at draw time; do the same here so the rendered
    // frame is what the user would actually see.
    if let Some(w) = model.current_window()
        && !w.gone
    {
        let target = w.target();
        let body = collect::tmux::capture_pane(&target, 40).unwrap_or_default();
        model.preview = Some((target, body));
    }

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    println!("{}", ui::snapshot::render(&model, width, height, now));
    Ok(())
}

/// The pane this process was launched from.
///
/// `$TMUX_PANE` rather than asking tmux for the active pane: a popup runs in
/// its own pane, so `display-message -p` would name the popup, not the pane
/// the user was looking at.
fn layout(preset: Option<String>, window: Option<String>, list: bool, dry_run: bool) -> Result<()> {
    if list {
        for p in arrange::PRESETS {
            println!("{:<14}{}", p.name, p.about);
        }
        return Ok(());
    }
    let target = window.unwrap_or_else(current_pane);
    let Some(name) = preset else {
        return ui::arrange::run(&target);
    };
    let Some(preset) = arrange::preset(&name) else {
        let names: Vec<&str> = arrange::PRESETS.iter().map(|p| p.name).collect();
        anyhow::bail!("no preset {name:?}; one of: {}", names.join(", "));
    };
    let win = arrange::window(&target)?;
    if dry_run {
        // The kinds first, on stderr: they decide the layout, and a pane
        // read as the wrong kind is the usual reason it lands oddly.
        for c in &win.cells {
            eprintln!("{:<5}{:<6}{:<8}{}", c.id, c.index, c.kind, c.label);
        }
        println!("{}", arrange::to_json(&preset.tree(&win.cells), &win)?);
    } else {
        arrange::apply(&win, preset)?;
    }
    Ok(())
}

fn current_pane() -> String {
    std::env::var("TMUX_PANE").unwrap_or_default()
}

/// List the copy-mode commands and send the chosen one.
///
/// Plain output rather than a TUI: the list is short and fixed, and this is
/// invoked from a popup that a picker would nest inside.
fn copy_mode(target: &str) -> Result<()> {
    use collect::clipboard::COPY_COMMANDS;

    let width = COPY_COMMANDS
        .iter()
        .map(|c| c.name.len())
        .max()
        .unwrap_or(0);
    for c in COPY_COMMANDS {
        println!("{:<width$}  {}", c.name, c.about);
    }
    eprintln!();
    eprint!("command: ");

    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    let name = line.trim();
    if name.is_empty() {
        return Ok(());
    }
    if !COPY_COMMANDS.iter().any(|c| c.name == name) {
        anyhow::bail!("unknown copy-mode command: {name}");
    }
    collect::clipboard::send_copy_command(name, target)
}

fn doctor(name: Option<String>) -> Result<()> {
    let points = point::list(&layout::save::layout_dir());
    if points.is_empty() {
        println!("no restore points");
        return Ok(());
    }

    let chosen: Vec<&point::Point> = match &name {
        Some(wanted) => points
            .iter()
            .filter(|p| &p.name == wanted || p.name.ends_with(wanted.as_str()))
            .collect(),
        None => points.iter().collect(),
    };
    if chosen.is_empty() {
        anyhow::bail!("no restore point matching '{}'", name.unwrap_or_default());
    }

    let detailed = chosen.len() == 1;
    let mut unhealthy = 0;

    for p in chosen {
        let sessions = match point::read(&p.reference) {
            Ok(s) => s,
            Err(e) => {
                println!("{:<26} unreadable: {e}", p.name);
                unhealthy += 1;
                continue;
            }
        };
        let findings = layout::doctor::check(&sessions);
        let verdict = layout::doctor::summarize(&findings);
        if !findings.is_empty() {
            unhealthy += 1;
        }
        println!("{:<26} {verdict}", p.name);

        // One point: show every finding. All of them: a line each, or the
        // output buries the answer under 28 points' worth of detail.
        if detailed {
            for f in &findings {
                let tag = match f.severity {
                    layout::doctor::Severity::Warn => "warn",
                    layout::doctor::Severity::Note => "note",
                };
                println!("  {tag}  {:<20} {}", f.where_, f.what);
            }
        }
    }

    if !detailed {
        println!("\n{unhealthy} point(s) with findings; name one to see them");
    }
    Ok(())
}

/// Ask on the terminal. Returns false on anything but an explicit yes, and on
/// a non-interactive stdin — a script piping into this must pass --yes rather
/// than have the answer guessed.
fn confirm(question: &str) -> Result<bool> {
    use std::io::Write;
    print!("{question} [y/N] ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line)? == 0 {
        return Ok(false);
    }
    Ok(matches!(line.trim(), "y" | "Y" | "yes"))
}

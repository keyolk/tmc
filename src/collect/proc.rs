//! Process tree: one `ps` for the whole machine, indexed by parent.
//!
//! Needed because a pane's foreground command does not reveal what is actually
//! running in it. On the reference machine three panes of `projects:1` each run
//! a different claude, yet all three report `fish` as `pane_current_command` —
//! claude sits two levels down, under the shell. Classifying on the pane
//! command alone marked those panes as unambiguous when they are the exact
//! case that is ambiguous.
//!
//! One bulk `ps` costs ~0.05s for ~1100 processes. A `pgrep` per pane costs
//! that much *each*, which is most of why `tmux.sh save` took 10s. On macOS
//! the table is read from the kernel instead (`native`), in a tenth of that.

use std::collections::HashMap;

use anyhow::Result;

use super::cmd;

pub mod introspect;
#[cfg(target_os = "macos")]
mod native;
pub mod net;
pub mod packets;
mod profile;
pub mod streams;
pub(crate) use profile::verify_start;
pub use profile::{Descriptor, Profile, descriptors};

/// Parent-indexed process table for one machine.
#[derive(Default)]
pub struct Tree {
    /// pid -> command name (`comm`, so no arguments).
    comm: HashMap<u32, String>,
    /// ppid -> children.
    children: HashMap<u32, Vec<u32>>,
    /// pid -> full command line, populated only by `capture_with_args`.
    args: HashMap<u32, String>,
    profiles: HashMap<u32, Profile>,
    /// Whether the pids name processes on this machine right now, so their
    /// real argv can be asked of the kernel. False for test trees, whose pids
    /// are made up and may collide with real processes.
    live: bool,
}

impl Tree {
    /// Snapshot every process on the machine.
    ///
    /// From the kernel on macOS (see `native`), from `ps` elsewhere or when
    /// the kernel refuses.
    pub fn capture() -> Result<Self> {
        #[cfg(target_os = "macos")]
        if let Some(tree) = native::capture(false) {
            return Ok(tree);
        }
        Self::capture_ps()
    }

    fn capture_ps() -> Result<Self> {
        let raw = cmd::run("ps", &["-axo", "pid=,ppid=,comm="], cmd::FAST)?;
        Ok(Self::parse(&raw))
    }

    /// Snapshot every process *with its full command line*.
    ///
    /// Saving needs the arguments, not just the program name. One bulk `ps`
    /// costs the same as the plain one; asking per pid — which is what
    /// `tmux.sh` does — costs ~0.05s each and is most of why its save takes
    /// 10s. `-ww` disables the terminal-width truncation that would otherwise
    /// silently cut long command lines.
    ///
    /// The two listings run concurrently. They cannot be merged into one `ps`
    /// — `comm` may itself contain spaces (`Google Chrome Helper (Renderer)`),
    /// so a `comm=,args=` row has no parseable boundary between the columns.
    /// Run in sequence they cost ~0.05s each and together were a quarter of
    /// the startup the TUI spends before its first frame; overlapped they cost
    /// one of them.
    pub fn capture_with_args() -> Result<Self> {
        #[cfg(target_os = "macos")]
        if let Some(mut tree) = native::capture(true) {
            tree.live = true;
            return Ok(tree);
        }
        Self::with_args(Self::capture_ps)
    }

    fn with_args(table: impl FnOnce() -> Result<Self>) -> Result<Self> {
        let args_job =
            std::thread::spawn(|| cmd::run("ps", &["-axww", "-o", "pid=,args="], cmd::FAST));
        let mut tree = table()?;
        let raw = args_job
            .join()
            .map_err(|_| anyhow::anyhow!("ps args listing panicked"))??;
        for line in raw.lines() {
            let Some((pid, rest)) = split_field(line.trim_start()) else {
                continue;
            };
            let Ok(pid) = pid.parse::<u32>() else {
                continue;
            };
            tree.args.insert(pid, rest.trim().to_string());
        }
        tree.live = true;
        Ok(tree)
    }

    /// A tree read from another machine's `ps -axo pid=,ppid=,comm=` and
    /// `ps -axww -o pid=,args=` output.
    ///
    /// Never `live`: those pids name processes over there, and asking this
    /// kernel for their argv would describe whatever local process happens to
    /// hold the same number.
    pub fn from_listing(table: &str, args: &str) -> Self {
        let mut tree = Self::parse(table);
        for line in args.lines() {
            let Some((pid, rest)) = split_field(line.trim_start()) else {
                continue;
            };
            let Ok(pid) = pid.parse::<u32>() else {
                continue;
            };
            tree.args.insert(pid, rest.trim().to_string());
        }
        tree
    }

    /// Full command line for a pid, when this tree was captured with args,
    /// spelled so a shell types it back into the same argv.
    ///
    /// The `ps` text is only the fallback: it joins argv with spaces, so an
    /// argument holding a space, a brace or a quote comes back as something
    /// else (see `collect::argv`). The pid is looked up only when `ps` listed
    /// it, so a process that started after the snapshot is not picked up.
    pub fn args(&self, pid: u32) -> Option<String> {
        let listed = self.args.get(&pid)?;
        if self.live
            && let Some(argv) = super::argv::read(pid)
        {
            return Some(super::argv::join(&argv));
        }
        Some(listed.clone())
    }

    /// Build a tree from raw `ps` text. Exposed for tests in sibling modules
    /// that need a tree shaped like a specific machine state.
    #[cfg(test)]
    pub fn parse_for_test(raw: &str) -> Self {
        Self::parse(raw)
    }

    /// As `parse_for_test`, with command lines attached for the pids that need
    /// them.
    #[cfg(test)]
    pub fn parse_for_test_with_args(raw: &str, args: &[(u32, &str)]) -> Self {
        let mut tree = Self::parse(raw);
        for (pid, line) in args {
            tree.args.insert(*pid, (*line).to_string());
        }
        tree
    }

    fn parse(raw: &str) -> Self {
        let mut tree = Self::default();
        for line in raw.lines() {
            // `comm` can contain spaces (a full path with one), so the two
            // numeric fields are taken by position and the remainder is kept
            // whole. Splitting on the ppid's text instead would misfire when
            // the same digits appear inside the command.
            let line = line.trim_start();
            let Some((pid, rest)) = split_field(line) else {
                continue;
            };
            let Some((ppid, comm_str)) = split_field(rest) else {
                continue;
            };
            let (Ok(pid), Ok(ppid)) = (pid.parse::<u32>(), ppid.parse::<u32>()) else {
                continue;
            };
            tree.insert(pid, ppid, comm_str);
        }
        tree
    }

    fn insert(&mut self, pid: u32, ppid: u32, command: &str) {
        self.comm.insert(pid, basename(command.trim()).to_string());
        self.children.entry(ppid).or_default().push(pid);
    }

    /// Find the first descendant of `root` whose command matches `pred`,
    /// breadth-first so the shallowest match wins.
    ///
    /// Depth is bounded: a pid table read from a live machine can contain a
    /// cycle if a pid was recycled between rows, and an unbounded walk would
    /// hang the collector rather than return a wrong answer.
    pub fn find_descendant(&self, root: u32, pred: impl Fn(&str) -> bool) -> Option<u32> {
        const MAX_DEPTH: usize = 16;
        let mut frontier = vec![root];
        let mut seen = vec![root];
        for _ in 0..MAX_DEPTH {
            let mut next = Vec::new();
            for pid in frontier {
                for &kid in self.children.get(&pid).into_iter().flatten() {
                    if seen.contains(&kid) {
                        continue;
                    }
                    if self.comm.get(&kid).is_some_and(|c| pred(c)) {
                        return Some(kid);
                    }
                    seen.push(kid);
                    next.push(kid);
                }
            }
            if next.is_empty() {
                return None;
            }
            frontier = next;
        }
        None
    }

    /// Command name for a pid, if it was in the snapshot.
    pub fn comm(&self, pid: u32) -> Option<&str> {
        self.comm.get(&pid).map(String::as_str)
    }

    pub fn children(&self, pid: u32) -> &[u32] {
        self.children.get(&pid).map_or(&[], Vec::as_slice)
    }

    /// Display-only command line from the snapshot, without another lookup.
    pub fn listed_args(&self, pid: u32) -> Option<&str> {
        self.args
            .get(&pid)
            .map(String::as_str)
            .filter(|s| !s.is_empty())
    }
}

/// Strip a leading path so `/usr/bin/claude` and `claude` compare equal.
fn basename(s: &str) -> &str {
    s.rsplit('/').next().unwrap_or(s)
}

/// Split one whitespace-delimited field off the front, returning it and the
/// untouched remainder.
fn split_field(s: &str) -> Option<(&str, &str)> {
    let s = s.trim_start();
    let end = s.find(char::is_whitespace)?;
    Some((&s[..end], &s[end..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    // pid ppid comm — shaped like the panes of projects:1: a shell whose
    // grandchild is the claude that `pane_current_command` never shows.
    const PS: &str = "\
  1     0 /sbin/launchd
100     1 fish
200   100 ccproxy
300   200 claude
400     1 fish
500   400 ghx
";

    #[test]
    fn finds_a_grandchild_the_pane_command_hides() {
        let t = Tree::parse(PS);
        assert_eq!(t.find_descendant(100, |c| c == "claude"), Some(300));
    }

    #[test]
    fn reports_none_when_the_tree_holds_no_match() {
        let t = Tree::parse(PS);
        assert_eq!(t.find_descendant(400, |c| c == "claude"), None);
    }

    #[test]
    fn strips_the_path_from_a_command() {
        let t = Tree::parse(PS);
        assert_eq!(t.comm(1), Some("launchd"));
    }

    #[test]
    fn a_cycle_terminates_instead_of_hanging() {
        // pid 10 and 11 claim each other as parent, which a recycled pid can
        // produce between `ps` rows.
        let t = Tree::parse("10 11 a\n11 10 b\n");
        assert_eq!(t.find_descendant(10, |c| c == "nothing"), None);
    }

    #[test]
    fn a_listing_from_elsewhere_keeps_its_ps_text_and_is_never_live() {
        // pid 1 exists on every machine; a live tree would ask this kernel
        // for its argv and report launchd for a Linux init.
        let t = Tree::from_listing("1 0 systemd\n", "1 /sbin/init splash\n");
        assert_eq!(t.comm(1), Some("systemd"));
        assert_eq!(t.args(1).as_deref(), Some("/sbin/init splash"));
    }

    #[test]
    fn malformed_rows_are_skipped() {
        let t = Tree::parse("garbage\n\n100 1 fish\n");
        assert_eq!(t.comm(100), Some("fish"));
    }
}

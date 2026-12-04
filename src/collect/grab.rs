//! Every link the person can see from one tmux window, for `tmc grab`.
//!
//! Not only URLs printed as text. A link whose text is not its URL is found
//! too: an anchor on a web page, an OSC 8 terminal hyperlink (Claude Code
//! prints those), and anything inside a tmux nested in a pane over ssh,
//! where the outer pane holds only the inner tmux's visible screen.
//!
//! Four sources, best first:
//!
//! 1. chrome — anchors on the active tab of each Chrome window, read by
//!    tmux-chrome's extension over its bridge socket.
//! 2. tweb — anchors on the tweb panes in the window, through `tweb eval`.
//! 3. nested — for a pane running `warren ssh <ws>` or `ssh <host>`, the
//!    window each tmux client there shows: its panes' scrollback and that
//!    host's tweb panes, over one ssh through the multiplexed connection the
//!    remote rows already use.
//! 4. pane — the window's own panes, 2000 lines back: OSC 8 hyperlinks and
//!    bare http(s) URLs, newest first.
//!
//! Each source runs on its own thread and reports when it is done, so the
//! picker opens at once and fills in; one that fails is reported and the
//! rest stand. Ported from tmux-chrome's `tmux-chrome-links`.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use super::argv::quote;
use super::{argv, cmd, proc, remote, tmux};
use crate::ui::link;

/// Lines of scrollback read from each pane, here and on a nested host.
pub const SCROLLBACK: u32 = 2000;

/// Where tmux-chrome's native host listens for its clients.
const BRIDGE_SOCKET: &str = "/tmp/tmux-chrome-bridge.sock";

/// A local source, the Chrome bridge and `tweb eval` included.
const LOCAL: Duration = Duration::from_secs(4);

/// The longest label kept: a page's anchor text can be a paragraph.
const LABEL_MAX: usize = 120;

/// Separates the nested script's sections. Not something a pane prints.
const SEP: &str = "\x1eTMC-GRAB";

/// `(url, label)` pairs, as a source finds them.
type Links = Vec<(String, String)>;

/// One link, where it was seen first.
#[derive(Clone, Debug, PartialEq)]
pub struct Link {
    pub url: String,
    /// The text the link was shown as; empty for a bare URL.
    pub label: String,
    pub source: String,
}

/// The links one source found, ranked against the other sources' groups.
#[derive(Clone, Debug, PartialEq)]
pub struct Group {
    /// Lower is better: (source kind, position within that kind, part).
    pub rank: (u8, usize, usize),
    pub source: String,
    pub links: Vec<(String, String)>,
}

/// What the collector reports, as it happens.
pub enum Event {
    /// A source started reading.
    Reading(String),
    /// A source finished, with the groups it found (maybe none).
    Read { source: String, groups: Vec<Group> },
    /// A source failed; the others go on.
    Failed { source: String, error: String },
}

/// Start reading every source for the window of `target`. The receiver
/// closes when the last source is done.
pub fn start(target: &str) -> Result<Receiver<Event>> {
    let panes = tmux::panes_in_window(target).context("list the window's panes")?;
    let (tx, rx) = channel();
    let page_js = page_links_js();

    spawn(&tx, "chrome".into(), || {
        Ok(chrome_pages()?
            .into_iter()
            .enumerate()
            .map(|(i, (source, links))| Group {
                rank: (0, i, 0),
                source,
                links,
            })
            .collect())
    });

    if let Some(js) = page_js.clone() {
        let ids: Vec<(usize, String)> = panes
            .iter()
            .enumerate()
            .map(|(i, p)| (i, p.pane_id.clone()))
            .collect();
        spawn(&tx, "tweb".into(), move || local_tweb(&ids, &js));
    }

    for (i, pane) in panes.iter().enumerate() {
        let id = pane.pane_id.clone();
        spawn(&tx, format!("pane {id}"), move || {
            let text = capture(&id)?;
            Ok(vec![Group {
                rank: (4, i, 0),
                source: format!("pane {id}"),
                links: parse_terminal(&text),
            }])
        });
    }

    // Which panes are logged in elsewhere needs the process table: found
    // on a thread of its own, which then starts one reader per host.
    let roots: Vec<u32> = panes.iter().map(|p| p.pid).collect();
    let nested_tx = tx.clone();
    spawn(&tx, "nested".into(), move || {
        let tree = proc::Tree::capture_with_args()?;
        for (h, host) in nested_hosts(&tree, &roots).into_iter().enumerate() {
            let js = page_js.clone();
            let name = format!("ssh {host}");
            spawn(&nested_tx, name, move || nested(&host, h, js.as_deref()));
        }
        Ok(Vec::new())
    });
    Ok(rx)
}

fn spawn(
    tx: &Sender<Event>,
    source: String,
    read: impl FnOnce() -> Result<Vec<Group>> + Send + 'static,
) {
    // ok: the picker left; nobody is listening for the rest.
    let _ = tx.send(Event::Reading(source.clone()));
    let tx = tx.clone();
    thread::spawn(move || {
        let event = match read() {
            Ok(groups) => Event::Read { source, groups },
            Err(e) => Event::Failed {
                source,
                error: format!("{e:#}"),
            },
        };
        // ok: as above.
        let _ = tx.send(event);
    });
}

/// The links of every group, best group first; a URL seen twice keeps its
/// first place and the first label it had.
pub fn merge(groups: &[Group]) -> Vec<Link> {
    let mut sorted: Vec<&Group> = groups.iter().collect();
    sorted.sort_by_key(|g| g.rank);
    let mut out: Vec<Link> = Vec::new();
    let mut at: HashMap<&str, usize> = HashMap::new();
    for g in sorted {
        for (url, label) in &g.links {
            match at.get(url.as_str()) {
                Some(&i) => {
                    if out[i].label.is_empty() && !label.is_empty() {
                        out[i].label = label.clone();
                    }
                }
                None => {
                    at.insert(url, out.len());
                    out.push(Link {
                        url: url.clone(),
                        label: label.clone(),
                        source: g.source.clone(),
                    });
                }
            }
        }
    }
    out
}

// --- terminal text ----------------------------------------------------------

/// The links in a `capture-pane -p -e -J` dump, newest (lowest) line first:
/// `(url, label)`, the label being an OSC 8 link's text, else empty.
pub fn parse_terminal(text: &str) -> Vec<(String, String)> {
    let mut found = Vec::new();
    for line in text.lines().rev() {
        for (url, label) in osc8(line) {
            if link::valid(&url) {
                found.push((url, clean_label(&label)));
            }
        }
        let plain = link::strip_escapes(line);
        for (_, url) in link::spans(&plain) {
            found.push((url.to_string(), String::new()));
        }
    }
    found
}

/// The OSC 8 hyperlinks in one line: `ESC ] 8 ; params ; URI ST text ESC ]
/// 8 ; ; ST`, ST being BEL or `ESC \`.
fn osc8(line: &str) -> Vec<(String, String)> {
    const OPEN: &str = "\x1b]8;";
    let mut out = Vec::new();
    let mut rest = line;
    while let Some(at) = rest.find(OPEN) {
        let after = &rest[at + OPEN.len()..];
        let Some((uri_part, text_start)) = until_st(after) else {
            break;
        };
        // `params;URI`: the params end at the first `;`.
        let uri = uri_part.split_once(';').map_or("", |(_, u)| u).trim();
        let body = &after[text_start..];
        let (text, next) = match body.find(OPEN) {
            Some(end) => {
                let close = &body[end + OPEN.len()..];
                let skip = until_st(close).map_or(close.len(), |(_, n)| n);
                (&body[..end], &close[skip..])
            }
            None => (body, ""),
        };
        if !uri.is_empty() {
            out.push((uri.to_string(), text.to_string()));
        }
        rest = next;
    }
    out
}

/// The text before the first string terminator, and the offset just past
/// it.
fn until_st(s: &str) -> Option<(&str, usize)> {
    let bel = s.find('\x07').map(|i| (i, 1));
    let esc = s.find("\x1b\\").map(|i| (i, 2));
    let (i, len) = match (bel, esc) {
        (Some(a), Some(b)) => a.min(b),
        (a, b) => a.or(b)?,
    };
    Some((&s[..i], i + len))
}

/// Text from another program, made safe and short for one row: no escapes
/// or control characters, whitespace collapsed.
pub fn clean_label(text: &str) -> String {
    let plain = link::strip_escapes(text);
    let words: Vec<&str> = plain
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|w| !w.is_empty())
        .collect();
    words.join(" ").chars().take(LABEL_MAX).collect()
}

fn capture(pane: &str) -> Result<String> {
    // `-e` for the OSC 8 links, unlike the preview's capture.
    let start = format!("-{SCROLLBACK}");
    cmd::run(
        "tmux",
        &["capture-pane", "-p", "-e", "-J", "-S", &start, "-t", pane],
        cmd::FAST,
    )
}

// --- page links: Chrome and tweb -------------------------------------------

#[derive(Deserialize)]
struct PageLink {
    #[serde(default)]
    url: String,
    #[serde(default)]
    text: String,
}

#[derive(Deserialize, Default)]
struct Page {
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    links: Vec<PageLink>,
}

fn page_links(page: &Page) -> Vec<(String, String)> {
    page.links
        .iter()
        .filter(|l| link::valid(&l.url))
        .map(|l| (l.url.clone(), clean_label(&l.text)))
        .collect()
}

/// `(source, links)` for the visible tab of each Chrome window, asked of
/// tmux-chrome's bridge. No bridge (not installed, Chrome closed) is no
/// pages, not an error.
fn chrome_pages() -> Result<Vec<(String, Links)>> {
    #[derive(Deserialize)]
    struct Reply {
        #[serde(default)]
        success: bool,
        #[serde(default)]
        error: Option<String>,
        #[serde(default)]
        data: Vec<Page>,
    }
    if !std::path::Path::new(BRIDGE_SOCKET).exists() {
        return Ok(Vec::new());
    }
    let mut stream = UnixStream::connect(BRIDGE_SOCKET).context("connect to tmux-chrome")?;
    stream.set_read_timeout(Some(LOCAL))?;
    stream.set_write_timeout(Some(LOCAL))?;
    let request = format!(
        "{{\"type\":\"page_links\",\"id\":\"tmc-grab-{}\"}}\n",
        std::process::id()
    );
    stream.write_all(request.as_bytes())?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    let reply: Reply = serde_json::from_str(&line).context("read tmux-chrome's reply")?;
    if !reply.success {
        bail!(reply.error.unwrap_or_else(|| "page_links failed".into()));
    }
    Ok(reply
        .data
        .iter()
        .map(|page| {
            let title = if page.title.is_empty() {
                &page.url
            } else {
                &page.title
            };
            let source: String = format!("chrome: {}", clean_label(title))
                .chars()
                .take(60)
                .collect();
            (source, page_links(page))
        })
        .collect())
}

/// tmux-chrome's `extension/page_links.js`, the one copy of what a person
/// can click on a page, found beside the `tmux-chrome` on PATH. Without it
/// the tweb sources are skipped.
fn page_links_js() -> Option<String> {
    let bin = std::env::var_os("PATH")?;
    let script = std::env::split_paths(&bin)
        .map(|dir| dir.join("tmux-chrome"))
        .find(|p| p.is_file())?;
    let repo: PathBuf = std::fs::canonicalize(script)
        .ok()?
        .parent()?
        .parent()?
        .to_path_buf();
    let src = std::fs::read_to_string(repo.join("extension/page_links.js")).ok()?;
    // An IIFE, so `tweb eval` returns the function's value and the file's
    // trailing `module.exports` branch is only a statement inside it.
    Some(format!(
        "(function(){{\n{src}\nreturn collectPageLinks();\n}})()"
    ))
}

/// The tweb panes among this window's, and their links.
fn local_tweb(panes: &[(usize, String)], js: &str) -> Result<Vec<Group>> {
    if which("tweb").is_none() {
        return Ok(Vec::new());
    }
    let listing = cmd::run("tweb", &["panes", "--json"], LOCAL)?;
    let tweb = tweb_panes(&listing);
    let mut groups = Vec::new();
    for (i, id) in panes {
        if !tweb.contains(id) {
            continue;
        }
        let out = cmd::run("tweb", &["eval", "--pane", id, "--json", js], LOCAL)?;
        let page: Page = serde_json::from_str(out.trim()).unwrap_or_default();
        groups.push(Group {
            rank: (1, *i, 0),
            source: format!("tweb {id}"),
            links: page_links(&page),
        });
    }
    Ok(groups)
}

fn tweb_panes(listing: &str) -> Vec<String> {
    #[derive(Deserialize)]
    struct Entry {
        #[serde(default)]
        pane: String,
    }
    serde_json::from_str::<Vec<Entry>>(listing.trim())
        .unwrap_or_default()
        .into_iter()
        .map(|e| e.pane)
        .filter(|p| !p.is_empty())
        .collect()
}

fn which(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|p| p.is_file())
}

// --- nested tmux over ssh ---------------------------------------------------

/// The hosts the panes rooted at `roots` are logged in to, in pane order.
fn nested_hosts(tree: &proc::Tree, roots: &[u32]) -> Vec<String> {
    const MAX_DEPTH: usize = 8;
    let mut hosts: Vec<String> = Vec::new();
    for &root in roots {
        let mut frontier = vec![root];
        'walk: for _ in 0..MAX_DEPTH {
            let mut next = Vec::new();
            for pid in frontier {
                let words = argv::read(pid).unwrap_or_else(|| {
                    tree.listed_args(pid)
                        .map(|a| a.split_whitespace().map(str::to_string).collect())
                        .unwrap_or_default()
                });
                if let Some(host) = ssh_host(&words) {
                    if !hosts.contains(&host) {
                        hosts.push(host);
                    }
                    break 'walk;
                }
                next.extend_from_slice(tree.children(pid));
            }
            if next.is_empty() {
                break;
            }
            frontier = next;
        }
    }
    hosts
}

/// ssh options that take a value; the host is the first argument that is
/// neither an option nor such a value.
const SSH_VALUE_OPTS: &str = "BbcDEeFIiJLlmOoPpQRSWw";

/// The host a command line opens a remote login shell on, or `None`.
///
/// `warren ssh <ws>` is `warren.<ws>`, the alias `warren config-ssh` writes;
/// `ssh [opts] host` is `host`. ssh given a command is not a login shell,
/// and warren's `--stdio` is the proxy under another ssh, not a session.
pub fn ssh_host(argv: &[String]) -> Option<String> {
    let (prog, args) = argv.split_first()?;
    let prog = prog.rsplit('/').next().unwrap_or(prog);
    match prog {
        "warren" => {
            if args.first().map(String::as_str) != Some("ssh")
                || args.iter().any(|a| a == "--stdio")
            {
                return None;
            }
            let ws = args[1..].iter().find(|a| !a.starts_with('-'))?;
            Some(format!("warren.{ws}"))
        }
        "ssh" => {
            let mut i = 0;
            while i < args.len() {
                let a = &args[i];
                if a == "--" {
                    i += 1;
                    break;
                }
                if a.len() > 1 && a.starts_with('-') {
                    let takes_value = a.len() == 2 && SSH_VALUE_OPTS.contains(&a[1..]);
                    i += if takes_value { 2 } else { 1 };
                    continue;
                }
                break;
            }
            let host = args.get(i)?;
            (args.len() == i + 1 && !host.starts_with('-')).then(|| host.clone())
        }
        _ => None,
    }
}

/// The script a nested host runs under `sh`: for every tmux client there,
/// the window it shows — each pane's capture, and each tweb pane's links.
/// Which client is the one in our outer pane cannot be told from there, so
/// all of them: an extra link costs a row in the picker, a missing one the
/// feature.
fn nested_script(js: Option<&str>) -> String {
    format!(
        r#"SEP=$(printf '\036TMC-GRAB'); JS={js}
command -v tmux >/dev/null 2>&1 || exit 0
WINDOWS=$(tmux list-clients -F '#{{session_name}}:#{{window_index}}' 2>/dev/null | sort -u)
TWEB=""
if [ -n "$JS" ] && command -v tweb >/dev/null 2>&1; then
  TWEB=$(timeout 3 tweb panes --json 2>/dev/null | tr -d ' \n' | grep -o '"pane":"%[0-9]*"' | cut -d'"' -f4)
fi
for w in $WINDOWS; do
  for p in $(tmux list-panes -t "$w" -F '#{{pane_id}}' 2>/dev/null); do
    printf '%s PANE %s\n' "$SEP" "$p"
    tmux capture-pane -p -e -J -S -{SCROLLBACK} -t "$p" 2>/dev/null
    for t in $TWEB; do
      if [ "$t" = "$p" ]; then
        printf '%s TWEB %s\n' "$SEP" "$p"
        timeout 3 tweb eval --pane "$p" --json "$JS" 2>/dev/null
        printf '\n'
      fi
    done
  done
done
"#,
        js = quote(js.unwrap_or("")),
    )
}

fn nested(host: &str, h: usize, js: Option<&str>) -> Result<Vec<Group>> {
    let out = remote::ssh(host, &nested_script(js))?;
    Ok(parse_nested(host, h, &out))
}

/// The nested script's output as groups: its tweb pages rank with the local
/// tweb panes' kind, its panes ahead of the outer panes — an outer pane
/// running ssh holds only the inner tmux's current screen, a subset of what
/// the remote capture has.
fn parse_nested(host: &str, h: usize, out: &str) -> Vec<Group> {
    let mut groups = Vec::new();
    let sep = format!("{SEP} ");
    for (n, chunk) in out.split(sep.as_str()).skip(1).enumerate() {
        let (header, body) = chunk.split_once('\n').unwrap_or((chunk, ""));
        let (kind, pane) = header.split_once(' ').unwrap_or((header, ""));
        match kind {
            "TWEB" => {
                let page: Page = serde_json::from_str(body.trim()).unwrap_or_default();
                groups.push(Group {
                    rank: (2, h, n),
                    source: format!("{host} tweb {pane}"),
                    links: page_links(&page),
                });
            }
            "PANE" => groups.push(Group {
                rank: (3, h, n),
                source: format!("{host} pane {pane}"),
                links: parse_terminal(body),
            }),
            _ => {}
        }
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn osc8_links_keep_their_text_and_bare_urls_are_found_newest_first() {
        let text = "old https://a.example/one.\n\
                    \x1b]8;id=1;https://github.com/x/y/pull/7\x1b\\#7 fix it\x1b]8;;\x1b\\ and (https://b.example/two)\n";
        assert_eq!(
            parse_terminal(text),
            [
                (
                    "https://github.com/x/y/pull/7".to_string(),
                    "#7 fix it".to_string()
                ),
                ("https://b.example/two".to_string(), String::new()),
                ("https://a.example/one".to_string(), String::new()),
            ]
        );
    }

    #[test]
    fn a_bel_terminated_link_and_a_non_http_one() {
        let line = "\x1b]8;;https://x.example/a\x07label\x1b]8;;\x07 \x1b]8;;file:///etc/passwd\x07f\x1b]8;;\x07";
        assert_eq!(
            parse_terminal(line),
            [("https://x.example/a".to_string(), "label".to_string())]
        );
    }

    #[test]
    fn a_label_from_elsewhere_loses_escapes_and_control_characters() {
        assert_eq!(
            clean_label("\x1b[1mbold\x1b[0m\tand\r\n  more\x07"),
            "bold and more"
        );
        assert_eq!(clean_label(&"x".repeat(500)).len(), LABEL_MAX);
    }

    #[test]
    fn merge_keeps_the_best_place_and_the_first_label() {
        let g = |rank, source: &str, links: &[(&str, &str)]| Group {
            rank,
            source: source.into(),
            links: links
                .iter()
                .map(|(u, l)| (u.to_string(), l.to_string()))
                .collect(),
        };
        let merged = merge(&[
            g(
                (4, 0, 0),
                "pane %1",
                &[("https://a", ""), ("https://c", "")],
            ),
            g(
                (0, 0, 0),
                "chrome: t",
                &[("https://b", "B"), ("https://a", "")],
            ),
            g((3, 0, 0), "h pane %2", &[("https://a", "the A")]),
        ]);
        let urls: Vec<&str> = merged.iter().map(|l| l.url.as_str()).collect();
        assert_eq!(urls, ["https://b", "https://a", "https://c"]);
        assert_eq!(merged[1].source, "chrome: t");
        assert_eq!(merged[1].label, "the A", "a later label fills an empty one");
    }

    #[test]
    fn a_login_shell_names_its_host_and_a_command_does_not() {
        assert_eq!(
            ssh_host(&words("warren ssh default")).as_deref(),
            Some("warren.default")
        );
        assert_eq!(
            ssh_host(&words("/Users/me/.local/bin/warren ssh -A dev")).as_deref(),
            Some("warren.dev")
        );
        assert_eq!(ssh_host(&words("warren ssh --stdio warren.default")), None);
        assert_eq!(ssh_host(&words("warren ls")), None);
        assert_eq!(ssh_host(&words("ssh -p 22 -A box")).as_deref(), Some("box"));
        assert_eq!(
            ssh_host(&words("ssh -oBatchMode=yes box")).as_deref(),
            Some("box")
        );
        assert_eq!(ssh_host(&words("ssh box uptime")), None);
        assert_eq!(ssh_host(&words("ssh -l")), None);
        assert_eq!(ssh_host(&words("fish")), None);
    }

    #[test]
    fn the_pane_logged_in_elsewhere_is_found_below_its_shell() {
        let tree = proc::Tree::from_listing(
            "100 1 fish\n101 100 warren\n102 101 ssh\n200 1 fish\n201 200 vim\n",
            "100 -fish\n101 warren ssh default\n102 ssh -o ProxyCommand=x warren.default\n\
             200 -fish\n201 vim notes.md\n",
        );
        assert_eq!(nested_hosts(&tree, &[100, 200]), ["warren.default"]);
    }

    #[test]
    fn a_nested_reading_splits_into_pane_and_tweb_groups() {
        let out = format!(
            "{SEP} PANE %1\nsee https://x.example/1\n{SEP} TWEB %1\n\
             {{\"links\":[{{\"url\":\"https://x.example/2\",\"text\":\"Two\"}}]}}\n\n"
        );
        let groups = parse_nested("warren.default", 0, &out);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].source, "warren.default pane %1");
        assert_eq!(groups[0].links[0].0, "https://x.example/1");
        assert_eq!(groups[1].rank.0, 2);
        assert_eq!(
            groups[1].links,
            [("https://x.example/2".to_string(), "Two".to_string())]
        );
    }

    #[test]
    fn the_nested_script_hands_the_page_script_over_quoted() {
        let script = nested_script(Some("return 'it';"));
        assert!(script.contains(r#"JS='return '\''it'\'';'"#), "{script}");
        assert!(script.contains("capture-pane -p -e -J -S -2000"));
        assert!(nested_script(None).contains("JS=''"));
    }

    #[test]
    fn the_tweb_listing_names_its_panes() {
        assert_eq!(
            tweb_panes(r#"[{"pane":"%3","url":"x"},{"pane":""},{}]"#),
            ["%3"]
        );
        assert!(tweb_panes("not json").is_empty());
    }
}

#[cfg(test)]
mod live {
    /// `TMC_GRAB_TARGET=%5 cargo test live_grab -- --ignored --nocapture`:
    /// every source against a real window, timed.
    #[test]
    #[ignore]
    fn live_grab_reads_every_source() {
        let target = std::env::var("TMC_GRAB_TARGET").expect("TMC_GRAB_TARGET");
        let started = std::time::Instant::now();
        let mut groups = Vec::new();
        for event in super::start(&target).unwrap() {
            let at = started.elapsed().as_millis();
            match event {
                super::Event::Reading(s) => println!("{at:>5}ms reading {s}"),
                super::Event::Read { source, groups: g } => {
                    let n: usize = g.iter().map(|g| g.links.len()).sum();
                    println!("{at:>5}ms read {source}: {} groups, {n} links", g.len());
                    groups.extend(g);
                }
                super::Event::Failed { source, error } => {
                    println!("{at:>5}ms FAILED {source}: {error}")
                }
            }
        }
        let merged = super::merge(&groups);
        println!("{} links after merge; first 8:", merged.len());
        for l in merged.iter().take(8) {
            println!("  {} | {} | {}", l.label, l.url, l.source);
        }
    }

    /// `TMC_GRAB_HOST=warren.default cargo test live_nested -- --ignored
    /// --nocapture`: the nested reader alone, against a real host.
    #[test]
    #[ignore]
    fn live_nested_reads_a_host() {
        let host = std::env::var("TMC_GRAB_HOST").expect("TMC_GRAB_HOST");
        let started = std::time::Instant::now();
        let groups = super::nested(&host, 0, super::page_links_js().as_deref()).unwrap();
        println!(
            "{} ms, {} groups",
            started.elapsed().as_millis(),
            groups.len()
        );
        for g in &groups {
            println!("  {:?} {}: {} links", g.rank, g.source, g.links.len());
        }
        for (url, label) in groups.iter().flat_map(|g| &g.links).take(5) {
            println!("    {label} | {url}");
        }
    }
}

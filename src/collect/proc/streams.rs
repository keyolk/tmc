use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::OpenOptionsExt;

use anyhow::{Result, ensure};

use super::{Descriptor, cmd, descriptors, profile};
use crate::collect::tmux;

pub fn read(pid: u32, started: &str, pane: &str) -> Result<Vec<String>> {
    let descriptors = descriptors(pid, started)?;
    let outputs = ["1", "2"].map(|fd| descriptors.iter().find(|entry| entry.fd == fd));
    let ttys = if outputs.iter().flatten().any(|entry| is_tty(entry)) {
        tmux_ttys().unwrap_or_default()
    } else {
        HashMap::new()
    };
    let peers = if outputs.iter().flatten().any(|entry| is_pipe(entry)) {
        cmd::run("lsof", &["-nP", "-F0pcftdn"], cmd::FAST)
            .map(|raw| profile::parse_descriptors(&raw))
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let mut captures = HashMap::new();
    let mut lines = Vec::new();
    for (label, descriptor) in ["stdout", "stderr"].into_iter().zip(outputs) {
        let Some(fd) = descriptor else {
            lines.push(format!("{label}  closed or unavailable"));
            continue;
        };
        if fd.name == "/dev/null" {
            lines.push(format!("{label}  discarded (/dev/null)"));
        } else if is_tty(fd) {
            let direct = ttys.get(&fd.name);
            let target = direct.map_or(pane, String::as_str);
            let relation = if direct.is_some() {
                "tmux pane"
            } else {
                "relayed into tmux pane"
            };
            lines.push(format!("{label}  {}  ({relation} {target})", fd.name));
            let output = captures
                .entry(target)
                .or_insert_with(|| tmux::capture_pane(target, 40));
            append_tail(&mut lines, output.as_ref());
        } else if fd.kind == "REG" {
            lines.push(format!("{label}  file {}", fd.name));
            let file = if cfg!(target_os = "linux") {
                format!("/proc/{pid}/fd/{}", fd.fd)
            } else {
                fd.name.clone()
            };
            append_tail(&mut lines, tail_regular(&file).as_ref());
        } else if is_pipe(fd) {
            let peer = peer_name(fd, &peers);
            lines.push(format!(
                "{label}  {}{peer}",
                if fd.kind == "unix" {
                    "unix socket"
                } else {
                    "pipe"
                }
            ));
            lines.push("  Stream contents are unavailable".into());
        } else {
            lines.push(format!("{label}  {} {}", fd.kind, fd.name));
            lines.push("  Stream contents are unavailable".into());
        }
        lines.push(String::new());
    }
    profile::verify_start(pid, started)?;
    Ok(lines)
}

fn is_tty(fd: &Descriptor) -> bool {
    fd.kind == "CHR"
        && ["/dev/tty", "/dev/pty", "/dev/pts/"]
            .iter()
            .any(|prefix| fd.name.starts_with(prefix))
}

fn is_pipe(fd: &Descriptor) -> bool {
    matches!(fd.kind.as_str(), "PIPE" | "FIFO" | "unix")
}

fn peer_name(fd: &Descriptor, peers: &[Descriptor]) -> String {
    if fd.device.is_empty() && !fd.name.starts_with("->") && !fd.name.starts_with("pipe:[") {
        return String::new();
    }
    let other = peers.iter().find(|other| {
        other.owner != fd.owner
            && other.owner != 0
            && is_pipe(other)
            && ((!fd.device.is_empty() && fd.device == other.device)
                || fd
                    .name
                    .strip_prefix("->")
                    .is_some_and(|peer| peer == other.device)
                || (fd.name.starts_with("pipe:[") && fd.name == other.name))
    });
    other.map_or_else(String::new, |peer| {
        format!(" to {} (pid {})", peer.command, peer.owner)
    })
}

fn tmux_ttys() -> Result<HashMap<String, String>> {
    let raw = cmd::run(
        "tmux",
        &["list-panes", "-a", "-F", "#{pane_tty}\t#{pane_id}"],
        cmd::FAST,
    )?;
    Ok(raw
        .lines()
        .filter_map(|line| {
            let (tty, pane) = line.split_once('\t')?;
            Some((tty.into(), pane.into()))
        })
        .collect())
}

fn tail_regular(path: &str) -> Result<String> {
    // A redirected file can be replaced by a FIFO before open. Never block
    // or consume data from a live descriptor that is not a regular file.
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "output is no longer a regular file");
    let start = metadata.len().saturating_sub(32 * 1024);
    file.seek(SeekFrom::Start(start))?;
    let mut raw = Vec::new();
    file.take(32 * 1024).read_to_end(&mut raw)?;
    let raw = if start > 0 {
        raw.iter()
            .position(|&b| b == b'\n')
            .map_or(&raw[..], |end| &raw[end + 1..])
    } else {
        &raw
    };
    Ok(String::from_utf8_lossy(raw).into_owned())
}

fn append_tail(lines: &mut Vec<String>, output: Result<&String, &anyhow::Error>) {
    match output {
        Ok(text) if text.trim().is_empty() => lines.push("  (empty)".into()),
        Ok(text) => lines.extend(
            tmux::tail_lines(text, 40)
                .into_iter()
                .map(|line| format!("  {line}")),
        ),
        Err(error) => lines.push(format!("  Unavailable: {error:#}")),
    }
}

//! On-demand inspection of a process with the caller's host permissions.

use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};

use super::{cmd, profile::verify_start};
use crate::collect::argv;

pub fn environment(pid: u32, started: &str) -> Result<Vec<String>> {
    let raw = argv::environment(pid).context("read process environment")?;
    verify_start(pid, started)?;
    Ok(environment_lines(&raw))
}

fn environment_lines(raw: &[u8]) -> Vec<String> {
    const GROUPS: [&str; 3] = ["config", "paths", "secrets (masked)"];
    const MASK: [&str; 8] = [
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "KEY",
        "CREDENTIAL",
        "AUTH",
        "SESSION",
    ];
    let mut groups: [Vec<(String, String)>; 3] = Default::default();
    for entry in raw.split(|&byte| byte == 0).take_while(|s| !s.is_empty()) {
        let text = String::from_utf8_lossy(entry);
        let Some((key, value)) = text.split_once('=') else {
            continue;
        };
        let upper = key.to_ascii_uppercase();
        let sensitive = MASK.iter().any(|marker| upper.contains(marker));
        let path = upper == "PATH" || upper.ends_with("_PATH") || upper.ends_with("_HOME");
        let group = if sensitive { 2 } else { usize::from(path) };
        let value = if sensitive && !value.is_empty() {
            format!("<hidden, {} chars>", value.chars().count())
        } else {
            value.into()
        };
        groups[group].push((key.into(), value));
    }
    let count = groups.iter().map(Vec::len).sum::<usize>();
    let mut lines = vec![format!("{count} variables")];
    for (name, mut rows) in GROUPS.into_iter().zip(groups) {
        if rows.is_empty() {
            continue;
        }
        rows.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        lines.push(String::new());
        lines.push(format!("{name} ({})", rows.len()));
        lines.extend(
            rows.into_iter()
                .map(|(key, value)| format!("  {key}={value}")),
        );
    }
    lines
}

pub fn threads(pid: u32) -> Result<usize> {
    let pid = pid.to_string();
    if cfg!(target_os = "macos") {
        let output = cmd::run("ps", &["-M", "-p", &pid], cmd::FAST)?;
        Ok(output
            .lines()
            .skip(1)
            .filter(|line| !line.trim().is_empty())
            .count())
    } else if cfg!(target_os = "linux") {
        let raw = cmd::run("ps", &["-p", &pid, "-o", "nlwp="], cmd::FAST)?;
        Ok(raw.trim().parse()?)
    } else {
        bail!("thread count is unavailable on this platform");
    }
}

pub fn stack(pid: u32, started: &str) -> Result<Vec<String>> {
    ensure!(
        cfg!(target_os = "macos"),
        "user-space stack sampling requires macOS sample"
    );
    verify_start(pid, started)?;
    let raw = cmd::run(
        "/usr/bin/sample",
        &[&pid.to_string(), "1", "10", "-file", "/dev/stdout"],
        Duration::from_secs(15),
    )?;
    verify_start(pid, started)?;
    let graph = raw
        .split_once("Call graph:")
        .context("sample returned no call graph")?
        .1;
    Ok(stack_lines(graph))
}

fn stack_lines(graph: &str) -> Vec<String> {
    let graph: Vec<_> = graph
        .lines()
        .skip_while(|line| line.trim().is_empty())
        .take_while(|line| !line.trim().is_empty())
        .collect();
    let frames: Vec<_> = graph
        .iter()
        .filter_map(|line| {
            let frame = line.trim_start_matches([' ', '\t', '+', '!', '|', ':']);
            let (samples, symbol) = frame.split_once(' ')?;
            Some((
                line.len() - frame.len(),
                samples.parse::<u32>().ok()?,
                symbol.trim_start(),
            ))
        })
        .collect();
    let mut summaries = Vec::new();
    let mut sections = frames.split_inclusive(|(_, _, name)| name.starts_with("Thread_"));
    // Each section ends at the next thread header; the first section holds
    // only the first header and anything the sampler wrote before it.
    let mut thread = sections.next().and_then(|section| section.last());
    for section in sections {
        let next = section
            .last()
            .filter(|(_, _, name)| name.starts_with("Thread_"));
        let body = &section[..section.len() - usize::from(next.is_some())];
        if let Some((_, _, name)) = thread {
            summaries.push(thread_summary(name, body));
        }
        thread = next;
    }
    let busy = summaries.iter().filter(|(_, waiting)| !waiting).count();
    let mut display = vec!["1 second sample  |  S to re-sample".into()];
    if !summaries.is_empty() {
        display.push(format!("{} threads  |  {busy} running", summaries.len()));
        display.extend(summaries.into_iter().map(|(line, _)| line));
    }
    display.push(String::new());
    display.extend(
        graph
            .iter()
            .map(|line| line.strip_prefix("    ").unwrap_or(line).into()),
    );
    display
}

fn thread_summary(label: &str, mut frames: &[(usize, u32, &str)]) -> (String, bool) {
    let mut symbol = "unsampled";
    while let Some(&(depth, _, _)) = frames.first() {
        let best = frames
            .iter()
            .enumerate()
            .take_while(|(_, frame)| frame.0 >= depth)
            .filter(|(_, frame)| frame.0 == depth)
            .max_by_key(|(_, frame)| frame.1);
        let Some((chosen, &(_, _, name))) = best else {
            break;
        };
        symbol = name.split("  (in ").next().unwrap_or(name);
        let children = &frames[chosen + 1..];
        let end = children
            .iter()
            .position(|frame| frame.0 <= depth)
            .unwrap_or(children.len());
        frames = &children[..end];
    }
    let wait = [
        "kevent",
        "__psynch",
        "__ulock_wait",
        "mach_msg",
        "semaphore_wait",
        "poll",
        "select",
        "nanosleep",
        "__sigsuspend",
    ]
    .iter()
    .any(|prefix| symbol.starts_with(prefix));
    let thread = label.split_whitespace().next().unwrap_or(label);
    (
        format!(
            "{thread}  {}  {symbol}",
            if wait { "waiting" } else { "active" }
        ),
        wait,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitive_entries_are_masked_before_the_data_reaches_the_view() {
        let raw = b"MODE=work with spaces\0PATH=/bin\0api_token=unsafe fake_assignment=not-an-entry\0AUTH=\0";
        let lines = environment_lines(raw).join("\n");
        assert!(lines.contains("MODE=work with spaces"));
        assert!(lines.contains("paths (1)\n  PATH=/bin"));
        assert!(lines.contains("secrets (masked) (2)"));
        assert!(lines.contains("api_token=<hidden, 35 chars>"));
        assert!(lines.contains("AUTH="));
        assert!(!lines.contains("unsafe") && !lines.contains("fake_assignment"));
    }

    #[test]
    fn stack_keeps_the_call_graph_and_omits_the_binary_image_list() {
        let graph = "\n    10 Thread_1\n    + 10 worker\n    +   9 kevent\n    +   1 rare_frame\n\nBinary Images:\n  libSystem";
        let lines = stack_lines(graph).join("\n");
        assert!(lines.contains("Thread_1\n+ 10 worker"));
        assert!(lines.contains("Thread_1  waiting  kevent"));
        assert!(!lines.contains("Binary Images"));
    }
}

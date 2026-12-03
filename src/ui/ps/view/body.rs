use super::{Model, rss};
use crate::ui::ps::detail::{Detail, Facet};

pub(super) fn detail_lines(model: &Model) -> Vec<String> {
    let Some(row) = model.selected_row() else {
        return vec!["No row selected".into()];
    };
    let pane = model.pane(row);
    if model.facet == Facet::Overview {
        let Some(p) = &row.process else {
            let state = if pane.dead {
                "Exited"
            } else if !model.has_child(model.visible[model.cursor().unwrap_or(0)]) {
                "PID missing from snapshot"
            } else {
                "Running"
            };
            return vec![
                format!("Pane {}  ({})", pane.target(), pane.id),
                format!("Root PID {}   {state}", pane.root),
                format!("Window  {}", pane.window_name),
                format!("Pane cwd  {}", pane.path),
            ];
        };
        let m = &p.profile;
        let counts = model
            .detail_key()
            .and_then(|key| model.detail.as_ref().filter(|d| d.0 == key));
        let (threads, fds) = match counts.and_then(|(_, value, _)| value.as_ref()) {
            Some(Detail::Overview { threads, fds }) => (*threads, *fds),
            _ => (None, None),
        };
        let count = |value: Option<usize>| value.map_or("n/a".into(), |n| n.to_string());
        return vec![
            format!("PID {}   PPID {}   UID {}", p.pid, m.ppid, m.uid),
            format!("State {}   TTY {}", m.state, m.tty),
            format!(
                "CPU {}    RSS {}",
                p.cpu
                    .map_or_else(|| "n/a".into(), |value| format!("{value:.1}%")),
                rss(m.rss_kib)
            ),
            format!("Elapsed  {}", m.elapsed),
            format!("Started  {}", m.started),
            format!("Threads {}   FDs {}", count(threads), count(fds)),
            "Command".into(),
            p.command.clone(),
        ];
    }
    if model.facet == Facet::Packets {
        return if !model.packet_lines.is_empty() {
            model.packet_lines.clone()
        } else if row.process.is_none() {
            vec!["Select a process".into()]
        } else {
            vec!["d to prepare capture".into()]
        };
    }
    if model.facet == Facet::Stack {
        let Some(key) = model.process_key() else {
            return vec!["Select a process".into()];
        };
        if model.stack_pending.as_ref() == Some(&key) {
            return vec!["Sampling for 1 second...".into()];
        }
        return match model
            .stack
            .as_ref()
            .filter(|(old, _)| *old == key)
            .map(|(_, result)| result)
        {
            Some(Ok(lines)) => lines.clone(),
            Some(Err(error)) => vec![format!("Unavailable: {error}"), "S to re-sample".into()],
            None => vec!["S to sample this process for 1 second".into()],
        };
    }

    let Some(key) = model.detail_key() else {
        return vec![
            if model.switching {
                "Loading scope..."
            } else {
                "Select a process"
            }
            .into(),
        ];
    };
    let Some((_, data, error)) = model.detail.as_ref().filter(|(old, _, _)| *old == key) else {
        return vec!["Loading...".into()];
    };
    let mut lines = Vec::new();
    if let Some(error) = error {
        let status = if data.is_some() {
            "Stale"
        } else {
            "Unavailable"
        };
        lines.push(format!("{status}  |  {error}"));
    }
    match data {
        Some(Detail::Output(output)) => {
            lines.push(format!("Pane {}  ({})", pane.target(), pane.id));
            if output.trim().is_empty() {
                lines.push("No pane output".into());
            } else {
                lines.extend(output.trim_end().lines().map(str::to_owned));
            }
        }
        Some(Detail::Files(descriptors)) => {
            let start = lines.len();
            for d in descriptors
                .iter()
                .filter(|d| !d.is_network() && !d.name.is_empty())
            {
                lines.push(format!("{:<5} {:<5} {}", d.fd, d.kind, d.name));
            }
            if lines.len() == start {
                lines.push("No visible open files".into());
            }
        }
        Some(Detail::Lines(body)) => lines.extend_from_slice(body),
        Some(Detail::Overview { .. }) | None => {}
    }
    lines
}

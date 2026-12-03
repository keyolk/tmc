use std::net::IpAddr;
use std::time::Duration;

use anyhow::Result;

use super::{Descriptor, cmd, profile};

pub fn read(pid: u32, started: &str) -> Result<Vec<String>> {
    let counters = std::thread::spawn(move || bytes(pid));
    let sockets = super::descriptors(pid, started)?;
    let all = cmd::run("lsof", &["-nP", "-iTCP", "-iUDP", "-F0pcftnPT"], cmd::FAST)
        .map(|raw| profile::parse_descriptors(&raw));
    let mut lines = Vec::new();
    match counters.join().ok().flatten() {
        Some((received, sent)) => lines.push(format!("Net total  {received} B in / {sent} B out")),
        None => lines.push("Net totals unavailable".into()),
    }
    let all = all.as_deref().unwrap_or_default();
    if all.is_empty() {
        lines.push("System-wide peers and conflicts unavailable".into());
    }
    let mut socket_lines = socket_lines(&sockets, all);
    if socket_lines.is_empty() {
        socket_lines.push("No TCP/UDP sockets".into());
    }
    lines.push(String::new());
    lines.extend(socket_lines);
    profile::verify_start(pid, started)?;
    Ok(lines)
}

fn bytes(pid: u32) -> Option<(u64, u64)> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let pid = pid.to_string();
    let raw = cmd::run(
        "/usr/bin/nettop",
        &[
            "-P",
            "-x",
            "-L",
            "1",
            "-p",
            &pid,
            "-J",
            "time,bytes_in,bytes_out",
        ],
        Duration::from_secs(4),
    )
    .ok()?;
    raw.lines().find_map(|line| {
        let mut fields = line.split(',');
        fields.next()?;
        let (_, process) = fields.next()?.rsplit_once('.')?;
        if process != pid {
            return None;
        }
        Some((
            fields.next()?.trim().parse().ok()?,
            fields.next()?.trim().parse().ok()?,
        ))
    })
}

pub(super) fn endpoint(text: &str) -> Option<(Option<IpAddr>, u16)> {
    let (address, port) = text.rsplit_once(':')?;
    let port = port.parse().ok()?;
    let address = address.trim_start_matches('[').trim_end_matches(']');
    if address == "*" {
        return Some((None, port));
    }
    let address = address.split('%').next()?.parse::<IpAddr>().ok()?;
    let address = match address {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(address, IpAddr::V4),
        _ => address,
    };
    Some(((!address.is_unspecified()).then_some(address), port))
}

fn socket_lines(sockets: &[Descriptor], all: &[Descriptor]) -> Vec<String> {
    let mut lines = Vec::new();
    for socket in sockets
        .iter()
        .filter(|s| s.is_network() && !s.name.is_empty())
    {
        lines.push(format!(
            "{} {} {}",
            socket.protocol, socket.state, socket.name
        ));
        if let Some((local, remote)) = socket.name.split_once("->") {
            let (local, remote) = (endpoint(local), endpoint(remote));
            if remote
                .and_then(|(ip, _)| ip)
                .is_some_and(|ip| ip.is_loopback())
                && let Some(peer) = all.iter().find(|peer| {
                    peer.owner != socket.owner
                        && peer.protocol == socket.protocol
                        && peer.name.split_once("->").is_some_and(|(from, to)| {
                            endpoint(from) == remote && endpoint(to) == local
                        })
                })
            {
                lines.push(format!("  Peer: {} (pid {})", peer.command, peer.owner));
            }
        } else if socket.state == "LISTEN" || socket.protocol == "UDP" {
            let Some((addr, port)) = endpoint(&socket.name) else {
                continue;
            };
            let mut owners = all
                .iter()
                .filter(|other| {
                    other.owner != socket.owner
                        && other.protocol == socket.protocol
                        && (other.state == "LISTEN"
                            || (other.protocol == "UDP" && !other.name.contains("->")))
                        && other.kind == socket.kind
                        && endpoint(&other.name).is_some_and(|(other_addr, other_port)| {
                            other_port == port
                                && (addr == other_addr || addr.is_none() || other_addr.is_none())
                        })
                })
                .map(|p| (p.owner, p.command.as_str()))
                .collect::<Vec<_>>();
            owners.sort_unstable();
            owners.dedup();
            for (owner, command) in owners {
                lines.push(format!("  Port also bound by {command} (pid {owner})"));
            }
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn displays_reversed_loopback_connections_and_overlapping_listener_ports() {
        let socket = |owner, command: &str, name: &str, state: &str| Descriptor {
            owner,
            command: command.into(),
            protocol: "TCP".into(),
            kind: "IPv4".into(),
            name: name.into(),
            state: state.into(),
            ..Descriptor::default()
        };
        let own = [
            socket(1, "own", "127.0.0.1:1000->127.0.0.1:2000", "ESTABLISHED"),
            socket(1, "own", "*:3333", "LISTEN"),
        ];
        let peers = [
            socket(
                2,
                "reverse",
                "127.0.0.1:2000->127.0.0.1:1000",
                "ESTABLISHED",
            ),
            socket(3, "listener", "127.0.0.1:3333", "LISTEN"),
        ];
        let lines = socket_lines(&own, &peers).join("\n");
        assert!(lines.contains("Peer: reverse (pid 2)"));
        assert!(lines.contains("Port also bound by listener (pid 3)"));
    }
}

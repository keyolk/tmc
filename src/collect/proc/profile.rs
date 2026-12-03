//! Process counters and on-demand file/socket details for the inspector.

use std::time::Duration;

use anyhow::{Result, ensure};

use super::{Tree, cmd, split_field};

#[derive(Clone, Debug, PartialEq)]
pub struct Profile {
    pub ppid: u32,
    pub uid: u32,
    pub state: String,
    pub elapsed: String,
    pub cpu_seconds: Option<f64>,
    pub rss_kib: u64,
    pub tty: String,
    pub started: String,
}

impl Profile {
    pub fn cpu_percent(&self, previous: &Self, interval: Duration) -> Option<f64> {
        let delta = self.cpu_seconds? - previous.cpu_seconds?;
        (self.started == previous.started && delta >= 0.0 && !interval.is_zero())
            .then(|| 100.0 * delta / interval.as_secs_f64())
    }
}

impl Tree {
    pub fn capture_profile() -> Result<Self> {
        Self::with_args(|| {
            let raw = cmd::run(
                "ps",
                &[
                    "-axww",
                    "-o",
                    "pid=,ppid=,uid=,stat=,etime=,time=,rss=,tty=,lstart=,comm=",
                ],
                cmd::FAST,
            )?;
            let tree = Self::parse_profile(&raw);
            ensure!(!tree.profiles.is_empty(), "ps returned no process profiles");
            Ok(tree)
        })
    }

    pub fn profile(&self, pid: u32) -> Option<&Profile> {
        self.profiles.get(&pid)
    }

    pub(crate) fn parse_profile(raw: &str) -> Self {
        let mut tree = Self::default();
        for line in raw.lines() {
            if let Some((pid, profile, command)) = parse_line(line) {
                tree.insert(pid, profile.ppid, command);
                tree.profiles.insert(pid, profile);
            }
        }
        tree
    }
}

fn parse_line(mut line: &str) -> Option<(u32, Profile, &str)> {
    let mut fields = [""; 13];
    for field in &mut fields {
        (*field, line) = split_field(line)?;
    }
    // lstart occupies five words on BSD and procps. Keep comm as the
    // remainder because executables can have spaces in the path.
    Some((
        fields[0].parse().ok()?,
        Profile {
            ppid: fields[1].parse().ok()?,
            uid: fields[2].parse().ok()?,
            state: fields[3].into(),
            elapsed: fields[4].into(),
            cpu_seconds: cpu_seconds(fields[5]),
            rss_kib: fields[6].parse().ok()?,
            tty: fields[7].into(),
            started: fields[8..13].join(" "),
        },
        line,
    ))
}

/// BSD includes hundredths of a second. procps may also include a day count.
fn cpu_seconds(raw: &str) -> Option<f64> {
    let (days, time) = raw.split_once('-').unwrap_or(("0", raw));
    let secs = time.split(':').try_fold(0.0, |acc, part| {
        Some(acc * 60.0 + part.parse::<f64>().ok()?)
    })?;
    Some(days.parse::<f64>().ok()? * 86_400.0 + secs)
}

#[derive(Default, PartialEq, Eq)]
pub struct Descriptor {
    pub fd: String,
    pub kind: String,
    pub name: String,
    pub protocol: String,
    pub state: String,
    pub device: String,
    pub owner: u32,
    pub command: String,
}

impl Descriptor {
    pub fn is_network(&self) -> bool {
        !self.protocol.is_empty() || matches!(self.kind.as_str(), "IPv4" | "IPv6")
    }
}

pub fn descriptors(pid: u32, started: &str) -> Result<Vec<Descriptor>> {
    let listing = cmd::run(
        "lsof",
        &["-nP", "-p", &pid.to_string(), "-F0pcftdnPT"],
        cmd::FAST,
    )?;
    // A delayed lsof can race an exit and PID reuse; validate the identity
    // before attaching any file paths to the selected process.
    verify_start(pid, started)?;
    Ok(parse_descriptors(&listing))
}

pub(crate) fn verify_start(pid: u32, started: &str) -> Result<()> {
    let actual = cmd::run("ps", &["-p", &pid.to_string(), "-o", "lstart="], cmd::FAST)?;
    let actual = actual.split_whitespace().collect::<Vec<_>>().join(" ");
    ensure!(actual == started, "process changed while reading details");
    Ok(())
}

pub(super) fn parse_descriptors(raw: &str) -> Vec<Descriptor> {
    let mut descriptors = Vec::new();
    let mut owner = 0;
    let mut command = "";
    for field in raw.split('\0') {
        let field = field.trim_start_matches('\n');
        let Some((tag, value)) = field.split_at_checked(1) else {
            continue;
        };
        if tag == "p" {
            owner = value.parse().unwrap_or_default();
            command = "";
        } else if tag == "c" {
            command = value;
        } else if tag == "f" {
            descriptors.push(Descriptor {
                fd: value.into(),
                owner,
                command: command.into(),
                ..Descriptor::default()
            });
        } else if let Some(current) = descriptors.last_mut() {
            match tag {
                "t" => current.kind = value.into(),
                "n" => current.name = value.into(),
                "d" => current.device = value.into(),
                "P" => current.protocol = value.into(),
                "T" => {
                    if let Some(state) = value.strip_prefix("ST=") {
                        current.state = state.into();
                    }
                }
                _ => {}
            }
        }
    }
    descriptors
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_a_spaced_executable_name_and_handles_bsd_and_procps_cpu_times() {
        let raw =
            " 38  1  501 S+ 04:00 0:01.25  4320 ttys001 Tue Dec  1 12:33:00 2026 /path/My App";
        let tree = Tree::parse_profile(raw);
        assert_eq!(tree.comm(38), Some("My App"));
        let profile = tree.profile(38).unwrap();
        assert_eq!(profile.ppid, 1);
        assert_eq!(profile.rss_kib, 4320);
        assert_eq!(profile.state, "S+");
        assert_eq!(profile.cpu_seconds, Some(1.25));
        assert_eq!(cpu_seconds("1-01:02:03"), Some(90123.0));
    }

    #[test]
    fn cpu_rate_uses_the_interval_and_never_crosses_process_lifetimes() {
        let raw = "38 1 501 S 04:00 0:01.25 4320 ?? Tue Dec 1 12:33:00 2026 app";
        let (_, old, _) = parse_line(raw).unwrap();
        let (_, current, _) = parse_line(&raw.replace("0:01.25", "0:02.25")).unwrap();
        let (_, reused, _) = parse_line(&raw.replace("12:33:00", "12:37:00")).unwrap();
        assert_eq!(
            current.cpu_percent(&old, Duration::from_secs(2)),
            Some(50.0)
        );
        assert_eq!(reused.cpu_percent(&old, Duration::from_secs(2)), None);
    }

    #[test]
    fn descriptor_fields_keep_filenames_and_socket_state_separate() {
        let raw =
            "p38\0\nf1\0tREG\0n/a path/with\nnewlines\0\nf9\0tIPv4\0PTCP\0n*:8080\0TST=LISTEN\0\n";
        let rows = parse_descriptors(raw);
        assert_eq!(rows[0].name, "/a path/with\nnewlines");
        assert!(!rows[0].is_network());
        assert!(rows[1].is_network());
        assert_eq!(rows[1].state, "LISTEN");
    }
}

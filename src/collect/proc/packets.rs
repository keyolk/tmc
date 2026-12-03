//! A short, explicitly confirmed host capture scoped to a process's sockets.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read};
use std::net::IpAddr;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};

use super::{Descriptor, cmd, descriptors, net::endpoint};

const LIMIT: &str = "500";
const MAX_TIME: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pid: u32,
    started: String,
    interface: String,
    filter: String,
}

impl Plan {
    pub fn read(pid: u32, started: &str) -> Result<Self> {
        let sockets = descriptors(pid, started)?;
        let (filter, loopback) =
            filter(&sockets).context("process has no usable TCP/UDP endpoints")?;
        Ok(Self {
            pid,
            started: started.into(),
            interface: interface(loopback)?,
            filter,
        })
    }

    pub fn describe(&self) -> String {
        format!(
            "tcpdump -i {} -p -n -l -q -c {LIMIT} '{}'",
            self.interface, self.filter
        )
    }

    pub fn start(self) -> Capture {
        let (stop, cancellation) = mpsc::channel();
        let (lines, output) = mpsc::sync_channel(300);
        let (done, result) = mpsc::channel();
        let worker = thread::spawn(move || {
            let outcome = self.capture(&cancellation, &lines);
            let _ = done.send(outcome); // The TUI may have left this facet.
        });
        Capture {
            stop,
            worker,
            output,
            result,
        }
    }

    fn capture(&self, stop: &Receiver<()>, line: &SyncSender<String>) -> Result<()> {
        let fresh = Self::read(self.pid, &self.started)?;
        ensure!(
            *self == fresh,
            "process sockets changed; press d to prepare a new capture"
        );
        if matches!(stop.try_recv(), Err(mpsc::TryRecvError::Disconnected)) {
            return Ok(());
        }
        let mut child = Command::new("tcpdump")
            .args([
                "-i",
                &self.interface,
                "-p",
                "-n",
                "-l",
                "-q",
                "-c",
                LIMIT,
                "--",
                &self.filter,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("start tcpdump")?;
        let stdout = child.stdout.take().map(|pipe| drain(pipe, line.clone()));
        let stderr = child.stderr.take().map(|pipe| drain(pipe, line.clone()));
        let end = Instant::now() + MAX_TIME;
        let result = loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    break if status.success() {
                        Ok(())
                    } else {
                        Err(anyhow::anyhow!("tcpdump exited with {status}"))
                    };
                }
                Ok(None) => {}
                Err(error) => break Err(error.into()),
            }
            if !matches!(
                stop.recv_timeout(Duration::from_millis(50)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) || Instant::now() >= end
            {
                break Ok(());
            }
        };
        // The worker owns the child for its entire lifetime, including when
        // the tab closes while the process or command is still starting.
        if !matches!(child.try_wait(), Ok(Some(_))) {
            match child.kill() {
                Ok(()) => {
                    child.wait().context("reap tcpdump")?;
                }
                Err(error) if child.try_wait()?.is_none() => {
                    return Err(error).context("stop tcpdump");
                }
                Err(_) => {}
            }
        }
        for reader in [stdout, stderr].into_iter().flatten() {
            reader
                .join()
                .map_err(|_| anyhow::anyhow!("tcpdump output reader stopped"))?;
        }
        result
    }
}

pub struct Capture {
    stop: mpsc::Sender<()>,
    worker: thread::JoinHandle<()>,
    pub output: Receiver<String>,
    pub result: Receiver<Result<()>>,
}

impl Capture {
    pub fn stop(self) -> thread::JoinHandle<()> {
        drop(self.stop);
        self.worker
    }
}

fn drain(pipe: impl Read + Send + 'static, send: SyncSender<String>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        for line in BufReader::new(pipe).lines() {
            let Ok(line) = line else { break };
            if let Err(mpsc::TrySendError::Disconnected(_)) = send.try_send(line) {
                break;
            }
        }
    })
}

fn interface(loopback: bool) -> Result<String> {
    if cfg!(target_os = "linux") {
        return Ok("any".into());
    }
    if loopback {
        return Ok("lo0".into());
    }
    let raw = cmd::run("route", &["-n", "get", "default"], cmd::FAST)?;
    raw.lines()
        .find_map(|line| line.trim().strip_prefix("interface:").map(str::trim))
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .context("could not determine the default network interface")
}

fn filter(sockets: &[Descriptor]) -> Option<(String, bool)> {
    let mut expressions = BTreeSet::new();
    let mut loopback = true;
    for socket in sockets {
        let protocol = match socket.protocol.as_str() {
            "TCP" => "tcp",
            "UDP" => "udp",
            _ => continue,
        };
        if let Some((local, remote)) = socket.name.split_once("->") {
            let (Some((Some(local_ip), local_port)), Some((Some(remote_ip), remote_port))) =
                (endpoint(local), endpoint(remote))
            else {
                continue;
            };
            loopback &= local_ip.is_loopback() && remote_ip.is_loopback();
            expressions.insert(format!(
                "({protocol} and ((src host {local_ip} and src port {local_port} and dst host {remote_ip} and dst port {remote_port}) or (src host {remote_ip} and src port {remote_port} and dst host {local_ip} and dst port {local_port})))"
            ));
        } else if socket.state == "LISTEN" || protocol == "udp" {
            let Some((address, port)) = endpoint(&socket.name) else {
                continue;
            };
            let local = address.map_or_else(String::new, |ip| format!("host {ip} and "));
            loopback &= address.as_ref().is_some_and(IpAddr::is_loopback);
            expressions.insert(format!("({protocol} and {local}port {port})"));
        }
    }
    if expressions.is_empty() {
        return None;
    }
    let filter = expressions
        .into_iter()
        .take(24)
        .collect::<Vec<_>>()
        .join(" or ");
    Some((filter, loopback))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_requires_a_process_endpoint_and_matches_both_flow_directions() {
        assert!(filter(&[Descriptor::default()]).is_none());
        let tcp = Descriptor {
            protocol: "TCP".into(),
            name: "127.0.0.1:3050->127.0.0.1:4010".into(),
            ..Descriptor::default()
        };
        let (value, loopback) = filter(&[tcp]).unwrap();
        assert!(loopback);
        assert!(value.contains("src port 3050 and dst host 127.0.0.1 and dst port 4010"));
        assert!(value.contains("src port 4010 and dst host 127.0.0.1 and dst port 3050"));
    }
}

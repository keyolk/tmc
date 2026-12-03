use anyhow::Result;

use crate::collect::{proc, tmux};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Facet {
    #[default]
    Overview,
    Network,
    Files,
    Output,
    Streams,
    Stack,
    Env,
    Packets,
}

impl Facet {
    pub const ALL: [Self; 8] = [
        Self::Overview,
        Self::Network,
        Self::Files,
        Self::Output,
        Self::Streams,
        Self::Stack,
        Self::Env,
        Self::Packets,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Network => "Net",
            Self::Files => "Files",
            Self::Output => "Output",
            Self::Streams => "Streams",
            Self::Stack => "Stack",
            Self::Env => "Env",
            Self::Packets => "Packets",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ProcessKey {
    pub pid: u32,
    pub started: String,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) enum DetailKey {
    Overview(ProcessKey),
    Files(ProcessKey),
    Network(ProcessKey),
    Output(String),
    Env(ProcessKey),
    Streams(ProcessKey, String),
}

#[derive(PartialEq, Eq)]
pub(super) enum Detail {
    Overview {
        threads: Option<usize>,
        fds: Option<usize>,
    },
    Files(Vec<proc::Descriptor>),
    Output(String),
    Lines(Vec<String>),
}

pub(super) type DetailEntry = (DetailKey, Option<Detail>, Option<String>);
pub(super) type StackSample = (ProcessKey, Result<Vec<String>, String>);

impl DetailKey {
    pub fn refreshes(&self) -> bool {
        !matches!(self, Self::Env(_))
    }

    pub fn read(&self) -> Result<Detail> {
        match self {
            Self::Overview(p) => {
                let pid = p.pid;
                let descriptors = proc::descriptors(p.pid, &p.started).ok();
                let threads = proc::introspect::threads(pid).ok();
                proc::verify_start(p.pid, &p.started)?;
                let fds = descriptors.map(|items| {
                    items
                        .iter()
                        .filter(|fd| fd.fd.parse::<u32>().is_ok())
                        .count()
                });
                Ok(Detail::Overview { threads, fds })
            }
            Self::Files(p) => Ok(Detail::Files(proc::descriptors(p.pid, &p.started)?)),
            Self::Network(p) => Ok(Detail::Lines(proc::net::read(p.pid, &p.started)?)),
            Self::Output(pane) => Ok(Detail::Output(tmux::capture_pane(pane, 80)?)),
            Self::Env(p) => Ok(Detail::Lines(proc::introspect::environment(
                p.pid, &p.started,
            )?)),
            Self::Streams(p, pane) => {
                Ok(Detail::Lines(proc::streams::read(p.pid, &p.started, pane)?))
            }
        }
    }
}

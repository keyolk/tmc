use std::collections::VecDeque;
use std::sync::mpsc::TryRecvError;
use std::thread::JoinHandle;

use crate::collect::proc::packets::{Capture, Plan};

use super::detail::{Facet, ProcessKey};
use super::jobs::{Job, receive, spawn};
use super::model::Model;

const VISIBLE: usize = 300;

#[derive(Default)]
pub(super) struct Packets {
    target: Option<ProcessKey>,
    pending: Option<Job<ProcessKey, Plan>>,
    plan: Option<Plan>,
    active: Option<Capture>,
    retired: Vec<JoinHandle<()>>,
    lines: VecDeque<String>,
}

impl Packets {
    fn target(&mut self, model: &mut Model) -> bool {
        let next = (model.facet == Facet::Packets)
            .then(|| model.process_key())
            .flatten();
        if next == self.target {
            return false;
        }
        self.cancel();
        self.target = next;
        self.lines.clear();
        model.packet_lines.clear();
        true
    }

    pub fn request(&mut self, model: &mut Model) {
        model.set_facet(Facet::Packets);
        self.target(model);
        if self.abort(model) {
            return;
        }
        let Some(target) = self.target.clone() else {
            return;
        };
        let key = target.clone();
        self.lines.clear();
        self.pending = Some((
            target,
            spawn("ps packet filter", move || {
                Plan::read(key.pid, &key.started)
            }),
        ));
        model.packet_lines = vec!["Reading sockets...".into()];
    }

    pub fn confirm(&mut self, model: &mut Model) {
        self.target(model);
        if let Some(plan) = self.plan.take() {
            self.active = Some(plan.start());
            self.present(model, "Capturing...  |  d stop");
        }
    }

    pub fn abort(&mut self, model: &mut Model) -> bool {
        if self.pending.is_none() && self.plan.is_none() && self.active.is_none() {
            return false;
        }
        self.cancel();
        self.present(model, "Capture stopped  |  d prepare");
        true
    }

    fn cancel(&mut self) {
        self.pending = None;
        self.plan = None;
        if let Some(active) = self.active.take() {
            self.retired.push(active.stop());
        }
    }

    pub fn busy(&self) -> bool {
        self.pending.is_some() || self.active.is_some()
    }

    pub fn update(&mut self, model: &mut Model) -> bool {
        self.retired.retain(|handle| !handle.is_finished());
        let mut changed = self.target(model);
        if let Some((target, result)) = receive(&mut self.pending)
            && Some(&target) == self.target.as_ref()
        {
            model.packet_lines = match result {
                Ok(plan) => {
                    let lines = vec![
                        format!("Capture for PID {}  |  y start  |  Esc cancel", target.pid),
                        "Up to 500 packets or 30 seconds".into(),
                        plan.describe(),
                    ];
                    self.plan = Some(plan);
                    lines
                }
                Err(error) => vec![
                    format!("Unavailable: {error:#}"),
                    "d to prepare again".into(),
                ],
            };
            changed = true;
        }
        if let Some(active) = &self.active {
            let mut received = false;
            for line in active.output.try_iter() {
                if self.lines.len() == VISIBLE {
                    self.lines.pop_front();
                }
                self.lines.push_back(line);
                received = true;
            }
            let done = match active.result.try_recv() {
                Ok(Ok(())) => Some("Capture finished  |  d prepare".into()),
                Ok(Err(error)) => Some(format!("Capture stopped: {error:#}")),
                Err(TryRecvError::Disconnected) => Some("Capture worker stopped".into()),
                Err(TryRecvError::Empty) => None,
            };
            if let Some(message) = done {
                self.cancel();
                self.present(model, &message);
                changed = true;
            } else if received {
                self.present(model, "Capturing...  |  d stop");
                changed = true;
            }
        }
        changed
    }

    fn present(&self, model: &mut Model, header: &str) {
        model.packet_lines.clear();
        model.packet_lines.push(header.into());
        model.packet_lines.extend(self.lines.iter().rev().cloned());
    }
}

impl Drop for Packets {
    fn drop(&mut self) {
        self.cancel();
        for worker in self.retired.drain(..) {
            let _ = worker.join(); // Terminal is restored before shutdown.
        }
    }
}

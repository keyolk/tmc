//! Background process, facet and capture jobs for the inspector.

use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};

use super::detail::{Detail, DetailKey, Facet, ProcessKey};
use super::model::{Model, Snapshot};
use super::packets::Packets;
use crate::ui::guard::{log_once, log_path};
use crate::ui::status::Status;

const REFRESH: Duration = Duration::from_secs(2);
const REPLY_POLL: Duration = Duration::from_millis(20);

pub(super) type Job<K, V> = (K, Receiver<Result<V>>);

#[derive(Default)]
pub(super) struct Jobs {
    snapshot: Option<Job<u64, Snapshot>>,
    detail: Option<Job<DetailKey, Detail>>,
    stack: Option<Job<ProcessKey, Vec<String>>>,
    pub(super) packets: Packets,
    next: Option<Instant>,
    next_detail: Option<Instant>,
    pub(super) status: Status,
}

impl Jobs {
    pub fn update(&mut self, model: &mut Model, now: Instant) -> bool {
        let mut changed = self.status.expire(now);
        if let Some((generation, result)) = receive(&mut self.snapshot)
            && generation == model.generation
        {
            match result {
                Ok(snapshot) => changed |= model.apply(snapshot),
                Err(error) => {
                    let message = format!("{error:#}");
                    changed |= model.error.as_ref() != Some(&message);
                    model.error = Some(message);
                }
            }
        }
        if self.snapshot.is_none() && self.next.is_none_or(|next| now >= next) {
            let scope = model.scope.clone();
            self.snapshot = Some((
                model.generation,
                spawn("ps snapshot", move || Snapshot::read(&scope)),
            ));
            self.next = Some(now + REFRESH);
        }

        if let Some((target, result)) = receive(&mut self.stack) {
            model.stack_pending = None;
            model.stack = Some((target, result.map_err(|error| format!("{error:#}"))));
            changed |= model.facet == Facet::Stack;
        }
        changed |= self.packets.update(model);
        let wanted = model.detail_key();
        if let Some((key, result)) = receive(&mut self.detail)
            && wanted.as_ref() == Some(&key)
        {
            changed |= model.apply_detail(key, result);
        }
        if self.detail.is_none()
            && let Some(key) = wanted
            && (model.detail.as_ref().is_none_or(|(old, _, _)| *old != key)
                || self.next_detail.is_none()
                || key.refreshes() && self.next_detail.is_some_and(|next| now >= next))
        {
            let request = key.clone();
            self.detail = Some((key, spawn("ps detail", move || request.read())));
            self.next_detail = Some(now + REFRESH);
        }
        changed
    }

    pub fn reload(&mut self) {
        self.next = None;
        self.next_detail = None;
    }

    pub fn sample(&mut self, model: &mut Model) {
        model.set_facet(Facet::Stack);
        let Some(target) = model.process_key() else {
            return;
        };
        if self.stack.is_some() {
            self.status.info("A stack sample is already running");
            return;
        }
        let key = target.clone();
        model.stack_pending = Some(target.clone());
        self.stack = Some((
            target,
            spawn("ps stack", move || {
                crate::collect::proc::introspect::stack(key.pid, &key.started)
            }),
        ));
    }

    pub fn wait(&self, resize: Option<Instant>) -> Duration {
        let now = Instant::now();
        let mut wait = self
            .next
            .map_or(Duration::ZERO, |at| at.saturating_duration_since(now));
        if self.snapshot.is_some()
            || self.detail.is_some()
            || self.stack.is_some()
            || self.packets.busy()
        {
            // An expired refresh deadline must not busy-loop while a worker runs.
            wait = if self.snapshot.is_some() {
                REPLY_POLL
            } else {
                wait.min(REPLY_POLL)
            };
        }
        for at in [resize, self.status.deadline()].into_iter().flatten() {
            wait = wait.min(at.saturating_duration_since(now));
        }
        wait
    }
}

pub(super) fn spawn<T: Send + 'static>(
    label: &'static str,
    read: impl FnOnce() -> Result<T> + Send + 'static,
) -> Receiver<Result<T>> {
    let (send, recv) = mpsc::channel();
    thread::spawn(move || {
        let result = read();
        if let Err(error) = &result {
            log_once(label, &format!("{label}: {error:#}"), &log_path());
        }
        let _ = send.send(result); // The explorer may have already closed.
    });
    recv
}

pub(super) fn receive<K, V>(slot: &mut Option<Job<K, V>>) -> Option<(K, Result<V>)> {
    let result = match slot.as_ref()?.1.try_recv() {
        Ok(result) => result,
        Err(TryRecvError::Empty) => return None,
        Err(TryRecvError::Disconnected) => Err(anyhow!("collector stopped unexpectedly")),
    };
    slot.take().map(|(key, _)| (key, result))
}

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use anyhow::Result;
use crossterm::event::KeyCode;

use crate::collect::{proc, tmux};
use crate::ps::{Scope, descendants};

use super::detail::{Detail, DetailEntry, DetailKey, Facet, ProcessKey, StackSample};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct RowId {
    session: String,
    pane: String,
    process: Option<(u32, String)>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Pane {
    pub id: String,
    pub session: String,
    pub window: u32,
    pub window_name: String,
    pub index: u32,
    pub path: String,
    pub dead: bool,
    pub root: u32,
}

impl Pane {
    pub fn target(&self) -> String {
        format!("{}:{}.{}", self.session, self.window, self.index)
    }
}

#[derive(Debug, PartialEq)]
pub(super) struct Process {
    pub pid: u32,
    pub name: String,
    pub command: String,
    pub profile: proc::Profile,
    pub cpu: Option<f64>,
}

#[derive(Debug, PartialEq)]
pub(super) struct Row {
    pub id: RowId,
    pub pane: usize,
    pub depth: usize,
    pub process: Option<Process>,
}

pub(super) struct Snapshot {
    pub panes: Vec<Pane>,
    pub rows: Vec<Row>,
    pub at: Instant,
}

impl Snapshot {
    pub fn read(scope: &Scope) -> Result<Self> {
        let panes = scope.panes()?;
        let at = Instant::now();
        let tree = proc::Tree::capture_profile()?;
        Ok(Self::build(panes, &tree, at))
    }

    fn build(panes: Vec<tmux::Pane>, tree: &proc::Tree, at: Instant) -> Self {
        let panes: Vec<_> = panes
            .into_iter()
            .map(|pane| Pane {
                id: pane.pane_id,
                session: pane.session,
                window: pane.window_index,
                window_name: pane.window_name,
                index: pane.pane_index,
                path: pane.path,
                dead: pane.dead,
                root: pane.pid,
            })
            .collect();
        let mut rows = Vec::new();
        for (index, pane) in panes.iter().enumerate() {
            let id = RowId {
                session: pane.session.clone(),
                pane: pane.id.clone(),
                process: None,
            };
            rows.push(Row {
                id: id.clone(),
                pane: index,
                depth: 0,
                process: None,
            });
            if pane.dead {
                continue;
            }
            for (pid, depth) in descendants(tree, pane.root) {
                let (Some(profile), Some(name)) = (tree.profile(pid), tree.comm(pid)) else {
                    continue;
                };
                rows.push(Row {
                    id: RowId {
                        process: Some((pid, profile.started.clone())),
                        ..id.clone()
                    },
                    pane: index,
                    depth: depth + 1,
                    process: Some(Process {
                        pid,
                        name: name.into(),
                        command: tree.listed_args(pid).unwrap_or(name).into(),
                        profile: profile.clone(),
                        cpu: None,
                    }),
                });
            }
        }
        Self { panes, rows, at }
    }
}

pub(super) struct Model {
    pub scope: Scope,
    pub generation: u64,
    pub snapshot: Option<Snapshot>,
    pub error: Option<String>,
    pub switching: bool,
    pub selected: Option<RowId>,
    pub visible: Vec<usize>,
    pub searching: bool,
    pub query: String,
    previous_query: String,
    folded: HashSet<RowId>,
    pub help: bool,
    pub help_scroll: usize,
    pub facet: Facet,
    pub detail_scroll: usize,
    pub detail: Option<DetailEntry>,
    pub stack_pending: Option<ProcessKey>,
    pub stack: Option<StackSample>,
    pub packet_lines: Vec<String>,
}

impl Model {
    pub fn new(scope: Scope) -> Self {
        Self {
            scope,
            generation: 0,
            snapshot: None,
            error: None,
            switching: false,
            selected: None,
            visible: Vec::new(),
            searching: false,
            query: String::new(),
            previous_query: String::new(),
            folded: HashSet::new(),
            help: false,
            help_scroll: 0,
            facet: Facet::default(),
            detail_scroll: 0,
            detail: None,
            stack_pending: None,
            stack: None,
            packet_lines: Vec::new(),
        }
    }

    pub fn apply(&mut self, mut snapshot: Snapshot) -> bool {
        let mut changed = self.error.take().is_some() || self.switching;
        self.switching = false;
        if let Some(old) = &self.snapshot {
            let previous: HashMap<_, _> = old
                .rows
                .iter()
                .filter_map(|row| row.process.as_ref())
                .map(|process| ((process.pid, process.profile.started.as_str()), process))
                .collect();
            let interval = snapshot.at.saturating_duration_since(old.at);
            for p in snapshot.rows.iter_mut().filter_map(|r| r.process.as_mut()) {
                if let Some(before) = previous.get(&(p.pid, p.profile.started.as_str())) {
                    p.cpu = p
                        .profile
                        .cpu_percent(&before.profile, interval)
                        .map(|percent| (percent * 10.0).round() / 10.0);
                }
            }
            changed |= old.panes != snapshot.panes || old.rows != snapshot.rows;
        } else {
            changed = true;
        }
        self.snapshot = Some(snapshot);
        if changed {
            // Drop fold state for exited IDs once, so a new PID can start open.
            let live: HashSet<_> = self.rows().iter().map(|r| r.id.clone()).collect();
            self.folded.retain(|id| live.contains(id));
            self.rebuild();
        }
        changed
    }

    pub fn rows(&self) -> &[Row] {
        self.snapshot.as_ref().map_or(&[], |s| s.rows.as_slice())
    }

    pub fn pane(&self, row: &Row) -> &Pane {
        &self
            .snapshot
            .as_ref()
            .expect("a row belongs to a snapshot")
            .panes[row.pane]
    }

    pub fn selected_row(&self) -> Option<&Row> {
        let index = *self.visible.get(self.cursor()?)?;
        self.rows().get(index)
    }

    pub fn cursor(&self) -> Option<usize> {
        let selected = self.selected.as_ref()?;
        self.visible
            .iter()
            .position(|&i| &self.rows()[i].id == selected)
    }

    pub fn has_child(&self, index: usize) -> bool {
        self.rows()
            .get(index + 1)
            .is_some_and(|next| next.depth > self.rows()[index].depth)
    }

    pub fn is_folded(&self, row: &Row) -> bool {
        self.query.trim().is_empty() && self.folded.contains(&row.id)
    }

    fn select(&mut self, cursor: usize) {
        let selected = self.visible.get(cursor).map(|&i| self.rows()[i].id.clone());
        if self.selected != selected {
            self.selected = selected;
            self.detail_scroll = 0;
        }
    }

    pub fn step(&mut self, delta: isize) {
        let cursor = self.cursor().unwrap_or(0).saturating_add_signed(delta);
        self.select(cursor.min(self.visible.len().saturating_sub(1)));
    }

    pub fn edge(&mut self, end: bool) {
        self.select(if end {
            self.visible.len().saturating_sub(1)
        } else {
            0
        });
    }

    pub fn fold(&mut self, close: bool) {
        let Some(cursor) = self.cursor() else { return };
        let index = self.visible[cursor];
        let row = &self.rows()[index];
        let id = row.id.clone();
        let depth = row.depth;
        if close
            && self.query.trim().is_empty()
            && self.has_child(index)
            && self.folded.insert(id.clone())
        {
            self.rebuild();
        } else if close {
            if let Some(parent) = self.visible[..cursor]
                .iter()
                .rposition(|&i| self.rows()[i].depth < depth)
            {
                self.select(parent);
            }
        } else if self.folded.remove(&id) {
            self.rebuild();
        } else if self
            .visible
            .get(cursor + 1)
            .is_some_and(|&i| self.rows()[i].depth > depth)
        {
            self.select(cursor + 1);
        }
    }

    pub fn start_search(&mut self) {
        self.previous_query.clone_from(&self.query);
        self.searching = true;
    }

    pub fn search_key(&mut self, key: KeyCode) {
        match key {
            KeyCode::Enter => self.searching = false,
            KeyCode::Esc => {
                self.searching = false;
                self.query.clone_from(&self.previous_query);
            }
            KeyCode::Backspace => {
                self.query.pop();
            }
            KeyCode::Up => {
                self.step(-1);
                return;
            }
            KeyCode::Down => {
                self.step(1);
                return;
            }
            KeyCode::Char(ch) => self.query.push(ch),
            _ => return,
        }
        self.rebuild();
    }

    pub fn clear_search(&mut self) {
        if !self.query.is_empty() {
            self.query.clear();
            self.rebuild();
        }
    }

    fn rebuild(&mut self) {
        let query = self.query.trim().to_lowercase();
        let rows = self.rows();
        self.visible = if query.is_empty() {
            let mut hidden = usize::MAX;
            rows.iter()
                .enumerate()
                .filter_map(|(i, row)| {
                    if row.depth > hidden {
                        return None;
                    }
                    hidden = if self.is_folded(row) {
                        row.depth
                    } else {
                        usize::MAX
                    };
                    Some(i)
                })
                .collect()
        } else {
            // Walk children before parents so a PID/command match keeps its
            // ancestry, even if the matching branch was previously folded.
            let mut keep = vec![false; rows.len()];
            let mut matching_child = None;
            for (i, row) in rows.iter().enumerate().rev() {
                let pane = self.pane(row);
                let matches = if let Some(p) = &row.process {
                    p.pid.to_string().contains(&query) || p.command.to_lowercase().contains(&query)
                } else {
                    format!("{} {} {}", pane.target(), pane.id, pane.window_name)
                        .to_lowercase()
                        .contains(&query)
                };
                let ancestor = matching_child.is_some_and(|depth| row.depth < depth);
                keep[i] = matches || ancestor;
                if row.depth == 0 {
                    matching_child = None;
                } else if keep[i] {
                    matching_child = Some(row.depth);
                }
            }
            keep.into_iter()
                .enumerate()
                .filter_map(|(i, keep)| keep.then_some(i))
                .collect()
        };
        if self.cursor().is_none() {
            let first_process = self
                .visible
                .iter()
                .position(|&i| self.rows()[i].process.is_some());
            let fallback = if query.is_empty() {
                // When a selected process exits, keep its pane selected.
                self.selected.as_ref().and_then(|id| {
                    self.visible.iter().position(|&i| {
                        let row = &self.rows()[i];
                        row.process.is_none()
                            && row.id.pane == id.pane
                            && row.id.session == id.session
                    })
                })
            } else {
                None
            };
            self.select(fallback.or(first_process).unwrap_or(0));
        }
    }

    pub fn cycle_scope(&mut self) -> bool {
        let selected_pane = self.selected_row().map(|r| self.pane(r));
        let next = match (&self.scope, selected_pane) {
            (Scope::Pane(_), Some(pane)) => {
                Scope::Window(format!("{}:{}", pane.session, pane.window))
            }
            (Scope::Pane(_), None) | (Scope::Window(_), _) => Scope::Server,
            (Scope::Server, Some(pane)) => Scope::Pane(pane.id.clone()),
            (Scope::Server, None) => return false,
        };
        self.scope = next;
        self.generation += 1;
        self.switching = true;
        self.error = None;
        self.detail = None;
        self.detail_scroll = 0;
        true
    }

    pub fn set_facet(&mut self, facet: Facet) {
        if self.facet != facet {
            self.facet = facet;
            self.detail_scroll = 0;
        }
    }

    pub fn cycle_facet(&mut self, step: isize) {
        let index = self.facet as isize + step;
        self.set_facet(Facet::ALL[index.rem_euclid(Facet::ALL.len() as isize) as usize]);
    }

    pub fn process_key(&self) -> Option<ProcessKey> {
        if self.switching {
            return None;
        }
        let process = self.selected_row()?.process.as_ref()?;
        Some(ProcessKey {
            pid: process.pid,
            started: process.profile.started.clone(),
        })
    }

    pub fn detail_key(&self) -> Option<DetailKey> {
        if self.switching {
            return None;
        }
        let row = self.selected_row()?;
        match self.facet {
            Facet::Overview => Some(DetailKey::Overview(self.process_key()?)),
            Facet::Output => Some(DetailKey::Output(self.pane(row).id.clone())),
            Facet::Files => Some(DetailKey::Files(self.process_key()?)),
            Facet::Network => Some(DetailKey::Network(self.process_key()?)),
            Facet::Env => Some(DetailKey::Env(self.process_key()?)),
            Facet::Streams => Some(DetailKey::Streams(
                self.process_key()?,
                self.pane(row).id.clone(),
            )),
            Facet::Stack | Facet::Packets => None,
        }
    }

    pub fn apply_detail(&mut self, key: DetailKey, result: Result<Detail>) -> bool {
        if self.detail.as_ref().is_none_or(|(old, _, _)| *old != key) {
            self.detail = Some((key, None, None));
        }
        let Some((_, data, error)) = &mut self.detail else {
            return false;
        };
        match result {
            Ok(value) => {
                let changed = error.take().is_some() || data.as_ref() != Some(&value);
                *data = Some(value);
                changed
            }
            Err(value) => {
                let message = format!("{value:#}");
                let changed = error.as_ref() != Some(&message);
                *error = Some(message);
                changed
            }
        }
    }
}

#[cfg(test)]
mod tests;

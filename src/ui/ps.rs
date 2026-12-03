//! Input and background collection for the pane process explorer.

mod detail;
mod jobs;
mod model;
mod packets;
mod view;

use std::io;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::terminal::EnterAlternateScreen;
use ratatui::{Terminal, backend::CrosstermBackend};

use crate::ps::Scope;

use super::{app, status::Status, theme::Theme};
use detail::Facet;
use jobs::Jobs;
use model::Model;

const RESIZE_DELAY: Duration = Duration::from_millis(30);

pub fn run(scope: Scope) -> Result<()> {
    let theme = Theme::detect();
    // Restore the terminal before waiting for any canceled capture to reap.
    let mut jobs = Jobs::default();
    app::restore_terminal_on_panic();
    let _tty = app::TerminalSetupGuard::arm()?;
    let mut out = io::stdout();
    crossterm::execute!(out, EnterAlternateScreen)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(out))?;
    let mut model = Model::new(scope);
    let mut dirty = true;
    let mut resize = None;

    loop {
        let now = Instant::now();
        dirty |= jobs.update(&mut model, now);
        if resize.is_some_and(|at| now >= at) {
            resize = None;
            dirty = true;
        }
        if dirty && resize.is_none() {
            terminal.draw(|frame| view::draw(frame, &model, &jobs.status, &theme))?;
            dirty = false;
        }

        if event::poll(jobs.wait(resize))? {
            match event::read()? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    if handle_key(&mut model, &mut jobs, key, terminal.size()?.into()) {
                        return Ok(());
                    }
                    dirty = true;
                }
                Event::Resize(_, _) => resize = Some(Instant::now() + RESIZE_DELAY),
                _ => {}
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Action {
    Quit,
    Back,
    Help,
    Search,
    Refresh,
    Up,
    Down,
    First,
    Last,
    Fold,
    Expand,
    Scope,
    Facet(Facet),
    NextFacet,
    PreviousFacet,
    DetailUp,
    DetailDown,
    Sample,
    Capture,
    ConfirmCapture,
}

struct Binding {
    keys: &'static [KeyCode],
    label: &'static str,
    description: &'static str,
    footer: bool,
    action: Action,
}

use KeyCode::*;

const KEYS: &[Binding] = &[
    Binding {
        keys: &[Char('q')],
        label: "q",
        description: "quit",
        footer: true,
        action: Action::Quit,
    },
    Binding {
        keys: &[Char('?')],
        label: "?",
        description: "help",
        footer: true,
        action: Action::Help,
    },
    Binding {
        keys: &[Up, Char('k')],
        label: "Up / k",
        description: "select previous row",
        footer: false,
        action: Action::Up,
    },
    Binding {
        keys: &[Down, Char('j')],
        label: "j/k",
        description: "move",
        footer: true,
        action: Action::Down,
    },
    Binding {
        keys: &[Char('w')],
        label: "w",
        description: "scope",
        footer: true,
        action: Action::Scope,
    },
    Binding {
        keys: &[Tab],
        label: "Tab",
        description: "detail",
        footer: true,
        action: Action::NextFacet,
    },
    Binding {
        keys: &[Char('/')],
        label: "/",
        description: "search",
        footer: true,
        action: Action::Search,
    },
    Binding {
        keys: &[Char('r')],
        label: "r",
        description: "refresh",
        footer: true,
        action: Action::Refresh,
    },
    Binding {
        keys: &[Esc],
        label: "Esc",
        description: "close search/help or clear filter",
        footer: false,
        action: Action::Back,
    },
    Binding {
        keys: &[Home, Char('g')],
        label: "Home / g",
        description: "first row",
        footer: false,
        action: Action::First,
    },
    Binding {
        keys: &[End, Char('G')],
        label: "End / G",
        description: "last row",
        footer: false,
        action: Action::Last,
    },
    Binding {
        keys: &[Left, Char('h')],
        label: "Left / h",
        description: "fold or select parent",
        footer: false,
        action: Action::Fold,
    },
    Binding {
        keys: &[Right, Char('l')],
        label: "Right / l",
        description: "expand or select child",
        footer: false,
        action: Action::Expand,
    },
    Binding {
        keys: &[BackTab],
        label: "Shift+Tab",
        description: "previous detail tab",
        footer: false,
        action: Action::PreviousFacet,
    },
    Binding {
        keys: &[Char('1')],
        label: "1",
        description: "overview",
        footer: false,
        action: Action::Facet(Facet::Overview),
    },
    Binding {
        keys: &[Char('2')],
        label: "2",
        description: "network sockets",
        footer: false,
        action: Action::Facet(Facet::Network),
    },
    Binding {
        keys: &[Char('3')],
        label: "3",
        description: "open files",
        footer: false,
        action: Action::Facet(Facet::Files),
    },
    Binding {
        keys: &[Char('4')],
        label: "4",
        description: "pane output",
        footer: false,
        action: Action::Facet(Facet::Output),
    },
    Binding {
        keys: &[Char('5')],
        label: "5",
        description: "stdout and stderr",
        footer: false,
        action: Action::Facet(Facet::Streams),
    },
    Binding {
        keys: &[Char('6')],
        label: "6",
        description: "stack sample",
        footer: false,
        action: Action::Facet(Facet::Stack),
    },
    Binding {
        keys: &[Char('7')],
        label: "7",
        description: "startup environment",
        footer: false,
        action: Action::Facet(Facet::Env),
    },
    Binding {
        keys: &[Char('8')],
        label: "8",
        description: "packets",
        footer: false,
        action: Action::Facet(Facet::Packets),
    },
    Binding {
        keys: &[Char('S')],
        label: "S",
        description: "take a 1 second stack sample",
        footer: false,
        action: Action::Sample,
    },
    Binding {
        keys: &[Char('d')],
        label: "d",
        description: "prepare or stop packet capture",
        footer: false,
        action: Action::Capture,
    },
    Binding {
        keys: &[Char('y')],
        label: "y",
        description: "start the prepared packet capture",
        footer: false,
        action: Action::ConfirmCapture,
    },
    Binding {
        keys: &[PageUp],
        label: "PgUp",
        description: "scroll detail up",
        footer: false,
        action: Action::DetailUp,
    },
    Binding {
        keys: &[PageDown],
        label: "PgDn",
        description: "scroll detail down",
        footer: false,
        action: Action::DetailDown,
    },
];

fn handle_key(
    model: &mut Model,
    jobs: &mut Jobs,
    key: KeyEvent,
    area: ratatui::layout::Rect,
) -> bool {
    if key
        .modifiers
        .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL | KeyModifiers::SUPER)
    {
        return false;
    }
    jobs.status.on_key(Instant::now());
    if model.searching {
        model.search_key(key.code);
        return false;
    }
    let code = crate::keymap::normalize(key.code, key.modifiers);
    let Some(binding) = KEYS.iter().find(|binding| binding.keys.contains(&code)) else {
        return false;
    };
    if model.help {
        match binding.action {
            Action::Up | Action::DetailUp => {
                model.help_scroll = model.help_scroll.saturating_sub(1)
            }
            Action::Down | Action::DetailDown => {
                model.help_scroll = (model.help_scroll + 1).min(view::help_scroll_limit(area))
            }
            Action::Quit | Action::Back | Action::Help => {}
            _ => return false,
        }
        if !matches!(binding.action, Action::Quit | Action::Back | Action::Help) {
            return false;
        }
    }
    match binding.action {
        Action::Quit => return true,
        Action::Back if model.help => model.help = false,
        Action::Back => {
            if !jobs.packets.abort(model) {
                model.clear_search();
            }
        }
        Action::Help => {
            model.help = !model.help;
            model.help_scroll = 0;
        }
        Action::Search => model.start_search(),
        Action::Refresh => {
            jobs.reload();
            jobs.status.info("Refreshing");
        }
        Action::Up => model.step(-1),
        Action::Down => model.step(1),
        Action::First => model.edge(false),
        Action::Last => model.edge(true),
        Action::Fold => model.fold(true),
        Action::Expand => model.fold(false),
        Action::Scope => {
            if model.cycle_scope() {
                jobs.reload();
            } else {
                jobs.status.warn("Select a pane to change scope");
            }
        }
        Action::Facet(facet) => model.set_facet(facet),
        Action::NextFacet => model.cycle_facet(1),
        Action::PreviousFacet => model.cycle_facet(-1),
        Action::Sample => jobs.sample(model),
        Action::Capture => jobs.packets.request(model),
        Action::ConfirmCapture => jobs.packets.confirm(model),
        Action::DetailUp | Action::DetailDown => {
            let limit = view::detail_scroll_limit(area, model);
            let step = if matches!(binding.action, Action::DetailUp) {
                -5
            } else {
                5
            };
            model.detail_scroll = model
                .detail_scroll
                .min(limit)
                .saturating_add_signed(step)
                .min(limit);
        }
    }
    false
}

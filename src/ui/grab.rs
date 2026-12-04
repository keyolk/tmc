//! The link picker: every link in sight from one tmux window, chosen and
//! handed to a command (`tmux-chrome add` adds each to the window's Chrome
//! tab group).
//!
//! It opens at once and fills in as the sources answer (`collect::grab`):
//! the panes' text in milliseconds, a nested host over ssh in a second or
//! so. The cursor and the marks follow the link, not the row, so a row
//! arriving above does not move what was picked.

use std::collections::{BTreeSet, HashSet};
use std::io;
use std::process::Command;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::link;
use super::render::truncate;
use super::theme::Theme;
use crate::collect::grab::{self, Group, Link};

/// State of the picker, kept apart from the terminal so it can be tested.
pub struct Picker {
    groups: Vec<Group>,
    pub links: Vec<Link>,
    /// What each link is matched on: label, URL and source.
    hay: Vec<String>,
    pub filter: String,
    /// The URL under the cursor, kept across arrivals and filtering.
    cursor_url: Option<String>,
    pub marked: BTreeSet<String>,
    /// Sources still reading, in the order they started.
    pub reading: Vec<String>,
    pub failed: Vec<(String, String)>,
    /// What Enter does, for the top line: "add to tab group 'tmc'".
    pub title: String,
    pub chosen: Option<Vec<String>>,
    pub quit: bool,
    pub note: Option<String>,
    pub launcher: link::Launcher,
}

impl Picker {
    pub fn new(title: String) -> Self {
        Self {
            groups: Vec::new(),
            links: Vec::new(),
            hay: Vec::new(),
            filter: String::new(),
            cursor_url: None,
            marked: BTreeSet::new(),
            reading: Vec::new(),
            failed: Vec::new(),
            title,
            chosen: None,
            quit: false,
            note: None,
            launcher: link::DEFAULT,
        }
    }

    pub fn event(&mut self, event: grab::Event) {
        match event {
            grab::Event::Reading(source) => self.reading.push(source),
            grab::Event::Read { source, groups } => {
                self.reading.retain(|s| *s != source);
                if !groups.is_empty() {
                    self.groups.extend(groups);
                    self.links = grab::merge(&self.groups);
                    self.hay = self
                        .links
                        .iter()
                        .map(|l| format!("{} {} {}", l.label, l.url, l.source))
                        .collect();
                }
            }
            grab::Event::Failed { source, error } => {
                self.reading.retain(|s| *s != source);
                self.failed.push((source, error));
            }
        }
    }

    /// Indices of the links matching the filter: in source order without
    /// one, best match first with one.
    pub fn visible(&self) -> Vec<usize> {
        if self.filter.is_empty() {
            return (0..self.links.len()).collect();
        }
        crate::fuzzy::rank(&self.filter, &self.hay, |h| h.as_str())
    }

    /// The cursor's row among the visible links.
    pub fn cursor(&self) -> usize {
        let visible = self.visible();
        self.cursor_url
            .as_ref()
            .and_then(|u| visible.iter().position(|&i| self.links[i].url == *u))
            .unwrap_or(0)
    }

    pub fn current(&self) -> Option<&Link> {
        self.visible().get(self.cursor()).map(|&i| &self.links[i])
    }

    fn move_cursor(&mut self, delta: isize) {
        let visible = self.visible();
        if visible.is_empty() {
            return;
        }
        let at = (self.cursor() as isize + delta).clamp(0, visible.len() as isize - 1) as usize;
        self.cursor_url = Some(self.links[visible[at]].url.clone());
    }

    fn toggle(&mut self) {
        if let Some(url) = self.current().map(|l| l.url.clone())
            && !self.marked.remove(&url)
        {
            self.marked.insert(url);
        }
    }

    pub fn key(&mut self, code: KeyCode, mods: KeyModifiers) {
        self.note = None;
        let ctrl = mods.contains(KeyModifiers::CONTROL);
        match code {
            KeyCode::Esc => self.quit = true,
            KeyCode::Char('c') if ctrl => self.quit = true,
            KeyCode::Down => self.move_cursor(1),
            KeyCode::Up => self.move_cursor(-1),
            KeyCode::PageDown => self.move_cursor(10),
            KeyCode::PageUp => self.move_cursor(-10),
            KeyCode::Char('n' | 'j') if ctrl => self.move_cursor(1),
            KeyCode::Char('p' | 'k') if ctrl => self.move_cursor(-1),
            // fzf's: Tab marks and moves on, shift-Tab marks and moves back.
            KeyCode::Tab => {
                self.toggle();
                self.move_cursor(1);
            }
            KeyCode::BackTab => {
                self.toggle();
                self.move_cursor(-1);
            }
            KeyCode::Char('a') if ctrl => self.mark_visible(),
            KeyCode::Char('o') if ctrl => self.open(),
            KeyCode::Enter => {
                let picked: Vec<String> = if self.marked.is_empty() {
                    self.current().map(|l| l.url.clone()).into_iter().collect()
                } else {
                    // In the list's order, not the marks' alphabetical one:
                    // the last one added is the tab left in front.
                    let marked: HashSet<&String> = self.marked.iter().collect();
                    self.links
                        .iter()
                        .filter(|l| marked.contains(&l.url))
                        .map(|l| l.url.clone())
                        .collect()
                };
                if !picked.is_empty() {
                    self.chosen = Some(picked);
                    self.quit = true;
                }
            }
            KeyCode::Backspace => {
                self.filter.pop();
            }
            // Every other printable key types: the list is searched by what
            // the link says, so letters cannot be movement keys.
            KeyCode::Char(c) if !ctrl => self.filter.push(c),
            _ => {}
        }
    }

    /// Mark every visible link, or clear them when all already are.
    fn mark_visible(&mut self) {
        let urls: Vec<String> = self
            .visible()
            .iter()
            .map(|&i| self.links[i].url.clone())
            .collect();
        if urls.iter().all(|u| self.marked.contains(u)) {
            for u in &urls {
                self.marked.remove(u);
            }
        } else {
            self.marked.extend(urls);
        }
    }

    fn open(&mut self) {
        let Some(url) = self.current().map(|l| l.url.clone()) else {
            self.note = Some("no link selected".into());
            return;
        };
        self.note = Some(link::open_first(self.launcher, &[url]).note());
    }

    /// The right side of the top line: what is still being read, else the
    /// count, and failures.
    fn progress(&self) -> String {
        let mut parts = Vec::new();
        if !self.reading.is_empty() {
            parts.push(format!("reading {}…", self.reading.join(", ")));
        } else {
            parts.push(format!("{} links", self.links.len()));
        }
        if !self.marked.is_empty() {
            parts.push(format!("{} marked", self.marked.len()));
        }
        if !self.failed.is_empty() {
            let names: Vec<&str> = self.failed.iter().map(|(s, _)| s.as_str()).collect();
            parts.push(format!("failed: {}", names.join(", ")));
        }
        parts.join(" · ")
    }
}

/// Show the picker for `target`'s window; hand the chosen URLs to `then`
/// as its arguments — all at once, or one run per URL with `each` — or
/// print them one per line without a command.
pub fn run(target: &str, title: Option<String>, each: bool, then: &[String]) -> Result<()> {
    let events = grab::start(target)?;
    let title = title.unwrap_or_else(|| match then.first() {
        Some(_) => format!("enter: {}", then.join(" ")),
        None => "enter: print".into(),
    });
    let mut picker = Picker::new(title);
    let chosen = show(&mut picker, events)?;
    let Some(urls) = chosen else {
        return Ok(());
    };
    let Some((program, args)) = then.split_first() else {
        for u in &urls {
            println!("{u}");
        }
        return Ok(());
    };
    let batches: Vec<&[String]> = if each {
        urls.chunks(1).collect()
    } else {
        vec![&urls[..]]
    };
    let mut failed = Vec::new();
    for batch in batches {
        // Quiet: in a popup this output would flash and vanish; the
        // summary goes to the status line instead.
        let out = Command::new(program)
            .args(args)
            .args(batch)
            .output()
            .with_context(|| format!("run {program}"))?;
        if !out.status.success() {
            let why = String::from_utf8_lossy(&out.stderr).trim().to_string();
            failed.push(format!("{}: {why}", batch.join(" ")));
        }
    }
    let summary = match failed.first() {
        None => format!("tmc grab: {} link(s) to {}", urls.len(), then.join(" ")),
        Some(first) => format!(
            "tmc grab: {} of {} failed; {first}",
            failed.len(),
            urls.len()
        ),
    };
    // ok: the status line is only where the summary is shown.
    let _ = crate::collect::cmd::run(
        "tmux",
        &["display-message", &summary],
        crate::collect::cmd::FAST,
    );
    if !failed.is_empty() {
        bail!(summary);
    }
    Ok(())
}

fn show(picker: &mut Picker, events: Receiver<grab::Event>) -> Result<Option<Vec<String>>> {
    let theme = Theme::detect();
    super::app::restore_terminal_on_panic();
    let mut guard = super::app::TerminalSetupGuard::arm()?;
    let mut out = io::stdout();
    crossterm::execute!(out, EnterAlternateScreen)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(out))?;
    guard.disarm();

    let mut open = true;
    let result: Result<()> = (|| {
        loop {
            while open {
                match events.try_recv() {
                    Ok(e) => picker.event(e),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => open = false,
                }
            }
            terminal.draw(|frame| draw(frame, picker, &theme))?;
            // Poll rather than block: a source answering must redraw even
            // when no key comes.
            if event::poll(Duration::from_millis(50))?
                && let Event::Key(key) = event::read()?
                && key.kind == KeyEventKind::Press
            {
                picker.key(key.code, key.modifiers);
                if picker.quit {
                    return Ok(());
                }
            }
        }
    })();

    let raw = disable_raw_mode();
    let screen = crossterm::execute!(terminal.backend_mut(), LeaveAlternateScreen);
    let cursor = terminal.show_cursor();
    raw?;
    screen?;
    cursor?;
    result?;
    Ok(picker.chosen.take())
}

fn rows(area: Rect) -> std::rc::Rc<[Rect]> {
    Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(area)
}

fn list_offset(cursor: usize, total: usize, height: usize) -> usize {
    cursor
        .saturating_sub(height / 2)
        .min(total.saturating_sub(height))
}

fn draw(frame: &mut ratatui::Frame, picker: &Picker, t: &Theme) {
    let area = frame.area();
    let rows = rows(area);
    let ell = t.glyphs.ellipsis;

    let head = Line::from(vec![
        Span::styled("grab  ", t.subtle()),
        Span::raw(picker.filter.clone()),
        Span::styled(t.glyphs.caret, t.accent()),
    ]);
    let side = picker.note.clone().unwrap_or_else(|| picker.progress());
    let room = (rows[0].width as usize).saturating_sub(head.width() + 2);
    frame.render_widget(Paragraph::new(head), rows[0]);
    if room > 0 {
        let style = if picker.note.is_none() && !picker.failed.is_empty() {
            t.warn()
        } else {
            t.subtle()
        };
        frame.render_widget(
            Paragraph::new(truncate(&side, room, ell))
                .style(style)
                .alignment(Alignment::Right),
            rows[0],
        );
    }

    let visible = picker.visible();
    let height = rows[1].height as usize;
    let cursor = picker.cursor();
    let offset = list_offset(cursor, visible.len(), height);
    let width = rows[1].width as usize;
    let lines: Vec<Line> = visible
        .iter()
        .enumerate()
        .skip(offset)
        .take(height)
        .map(|(pos, &i)| {
            let l = &picker.links[i];
            let here = pos == cursor;
            let mark = if picker.marked.contains(&l.url) {
                "● "
            } else {
                "  "
            };
            // Label first, as a person reads it; the URL and where it was
            // seen after it, dimmed. A bare URL is its own label.
            let (label, url) = if l.label.is_empty() || l.label == l.url {
                (l.url.as_str(), "")
            } else {
                (l.label.as_str(), l.url.as_str())
            };
            let mut room = width.saturating_sub(4);
            let label = truncate(label, room.min(70), ell);
            room = room.saturating_sub(label.chars().count() + 2);
            let source = truncate(&l.source, room.min(24), ell);
            room = room.saturating_sub(source.chars().count() + 2);
            let url = truncate(url, room, ell);
            let mut spans = vec![
                Span::raw(if here { "> " } else { "  " }),
                Span::styled(mark, t.accent()),
                Span::styled(label, if here { t.selected() } else { t.text() }),
            ];
            if !url.is_empty() {
                spans.push(Span::styled(format!("  {url}"), t.subtle()));
            }
            spans.push(Span::styled(format!("  {source}"), t.muted()));
            Line::from(spans)
        })
        .collect();
    let body = if lines.is_empty() && picker.reading.is_empty() {
        Paragraph::new(Line::styled("  no links in sight", t.subtle()))
    } else {
        Paragraph::new(lines)
    };
    frame.render_widget(body, rows[1]);

    let foot = format!(
        "{} · tab mark · ctrl-a mark all · ctrl-o open · esc cancel",
        picker.title
    );
    frame.render_widget(
        Paragraph::new(truncate(&foot, rows[2].width as usize, ell)).style(t.subtle()),
        rows[2],
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group(rank: u8, source: &str, links: &[(&str, &str)]) -> Group {
        Group {
            rank: (rank, 0, 0),
            source: source.into(),
            links: links
                .iter()
                .map(|(u, l)| (u.to_string(), l.to_string()))
                .collect(),
        }
    }

    fn read(p: &mut Picker, g: Group) {
        let source = g.source.clone();
        p.event(grab::Event::Reading(source.clone()));
        p.event(grab::Event::Read {
            source,
            groups: vec![g],
        });
    }

    fn picker() -> Picker {
        let mut p = Picker::new("enter: add".into());
        read(
            &mut p,
            group(
                4,
                "pane %1",
                &[("https://a.example/1", ""), ("https://b.example/2", "")],
            ),
        );
        p
    }

    const NONE: KeyModifiers = KeyModifiers::NONE;

    #[test]
    fn a_source_arriving_above_keeps_the_cursor_on_its_link() {
        let mut p = picker();
        p.key(KeyCode::Down, NONE);
        assert_eq!(p.current().unwrap().url, "https://b.example/2");
        read(
            &mut p,
            group(0, "chrome: t", &[("https://c.example/3", "Three")]),
        );
        assert_eq!(p.links[0].url, "https://c.example/3", "chrome ranks first");
        assert_eq!(p.current().unwrap().url, "https://b.example/2");
    }

    #[test]
    fn enter_takes_the_marked_links_in_list_order_or_else_the_current_one() {
        let mut p = picker();
        p.key(KeyCode::Enter, NONE);
        assert_eq!(
            p.chosen.as_deref(),
            Some(&["https://a.example/1".to_string()][..])
        );

        let mut p = picker();
        p.key(KeyCode::Down, NONE);
        p.key(KeyCode::Tab, NONE); // marks b
        p.key(KeyCode::Up, NONE);
        p.key(KeyCode::Tab, NONE); // marks a
        p.key(KeyCode::Enter, NONE);
        assert_eq!(
            p.chosen.unwrap(),
            ["https://a.example/1", "https://b.example/2"]
        );
    }

    #[test]
    fn tab_marks_and_unmarks() {
        let mut p = picker();
        p.key(KeyCode::Tab, NONE);
        assert!(p.marked.contains("https://a.example/1"));
        p.key(KeyCode::BackTab, NONE);
        assert!(p.marked.contains("https://b.example/2"));
        // shift-Tab moved back to a: a second mark there takes it off.
        p.key(KeyCode::Tab, NONE);
        assert!(
            !p.marked.contains("https://a.example/1"),
            "a second tab unmarks"
        );
        assert!(p.marked.contains("https://b.example/2"));
    }

    #[test]
    fn ctrl_a_marks_what_the_filter_shows_and_again_clears_it() {
        let mut p = picker();
        for c in "b.ex".chars() {
            p.key(KeyCode::Char(c), NONE);
        }
        p.key(KeyCode::Char('a'), KeyModifiers::CONTROL);
        assert_eq!(p.marked.len(), 1);
        assert!(p.marked.contains("https://b.example/2"));
        p.key(KeyCode::Char('a'), KeyModifiers::CONTROL);
        assert!(p.marked.is_empty());
    }

    #[test]
    fn letters_type_into_the_filter_and_match_the_label() {
        let mut p = picker();
        read(
            &mut p,
            group(0, "chrome: t", &[("https://z.example/q", "design review")]),
        );
        for c in "design".chars() {
            p.key(KeyCode::Char(c), NONE);
        }
        assert_eq!(p.current().unwrap().url, "https://z.example/q");
        assert_eq!(p.filter, "design");
    }

    #[test]
    fn escape_and_an_empty_list_choose_nothing() {
        let mut p = Picker::new("x".into());
        p.key(KeyCode::Enter, NONE);
        assert!(p.chosen.is_none() && !p.quit);
        p.key(KeyCode::Esc, NONE);
        assert!(p.quit && p.chosen.is_none());
    }

    #[test]
    fn the_top_line_says_what_is_still_reading_and_what_failed() {
        let mut p = picker();
        p.event(grab::Event::Reading("ssh warren.default".into()));
        assert_eq!(p.progress(), "reading ssh warren.default…");
        p.event(grab::Event::Failed {
            source: "ssh warren.default".into(),
            error: "timed out".into(),
        });
        assert_eq!(p.progress(), "2 links · failed: ssh warren.default");
    }

    #[test]
    fn ctrl_o_opens_the_current_link_without_choosing() {
        let mut p = picker();
        p.launcher = link::stub::record;
        p.key(KeyCode::Char('o'), KeyModifiers::CONTROL);
        assert_eq!(link::stub::take(), ["https://a.example/1"]);
        assert!(p.chosen.is_none() && !p.quit);
        assert!(p.filter.is_empty());
    }

    #[test]
    fn a_row_shows_the_label_then_the_url_and_source() {
        let mut p = picker();
        read(
            &mut p,
            group(0, "chrome: t", &[("https://c.example/3", "Three")]),
        );
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 6)).unwrap();
        terminal.draw(|f| draw(f, &p, &Theme::default())).unwrap();
        let row: String = (0..80)
            .map(|x| terminal.backend().buffer()[(x, 1)].symbol().to_string())
            .collect();
        assert!(
            row.starts_with(">   Three  https://c.example/3  chrome: t"),
            "{row:?}"
        );
    }
}

mod body;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use unicode_width::UnicodeWidthChar;

use super::model::{Model, Process};
use super::{KEYS, Status, Theme};
use crate::ps::Scope;
use crate::ui::{guard, render::truncate};

use body::detail_lines;

pub(super) fn draw(frame: &mut Frame, model: &Model, status: &Status, theme: &Theme) {
    let area = frame.area();
    if area.width < 36 || area.height < 12 {
        frame.render_widget(
            Paragraph::new("Terminal too small. Resize or press q.").style(theme.muted()),
            area,
        );
        return;
    }
    let [header, context, body, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .areas(area);
    let scope = match &model.scope {
        Scope::Pane(target) => format!("Pane {target}"),
        // The default target is the invoking pane id; name the window the
        // snapshot actually listed instead.
        Scope::Window(target) => match model.snapshot.as_ref().and_then(|s| s.panes.first()) {
            Some(pane) => format!(
                "Window {}:{} ({})",
                pane.session, pane.window, pane.window_name
            ),
            None => format!("Window {target}"),
        },
        Scope::Server => "Server".into(),
    };
    let count = model.rows().iter().filter(|r| r.process.is_some()).count();
    put_line(
        frame,
        header,
        &format!("tmc ps  |  {scope}  |  {count} processes"),
        theme,
        theme.accent(),
    );
    let (context_text, style) = if model.searching {
        (
            format!(
                "/ {}{}  [Enter apply, Esc cancel]",
                clean(&model.query),
                theme.glyphs.caret
            ),
            theme.text(),
        )
    } else if let Some(error) = &model.error {
        let state = if model.snapshot.is_some() {
            "Stale"
        } else {
            "Unavailable"
        };
        (format!("{state}  |  {}", clean(error)), theme.error())
    } else if model.switching || model.snapshot.is_none() {
        ("Loading process tree...".into(), theme.muted())
    } else if !status.text().is_empty() {
        let (prefix, style) = theme.status(status.level());
        (format!("{prefix} {}", status.text()), style)
    } else if !model.query.is_empty() {
        (format!("Filter  {}", clean(&model.query)), theme.info())
    } else if let Some(row) = model.selected_row() {
        let pane = model.pane(row);
        (
            clean(&format!(
                "{}  {}  {}",
                pane.target(),
                pane.window_name,
                pane.path
            )),
            theme.muted(),
        )
    } else {
        (String::new(), theme.muted())
    };
    put_line(frame, context, &context_text, theme, style);
    let hint = KEYS
        .iter()
        .filter(|binding| binding.footer)
        .map(|binding| format!("{} {}", binding.label, binding.description))
        .collect::<Vec<_>>()
        .join("  ");
    put_line(frame, footer, &hint, theme, theme.muted());

    let [tree, detail] = panels(body);
    guard::pane(frame, tree, "ps tree", theme, false, |frame| {
        draw_tree(frame, tree, model, theme)
    });
    guard::pane(frame, detail, "ps detail", theme, false, |frame| {
        draw_detail(frame, detail, model, theme)
    });
    if model.help {
        let width = area.width.min(58).saturating_sub(4);
        let height = help_height(area);
        let overlay = Rect::new(
            area.x + (area.width - width) / 2,
            area.y + (area.height - height) / 2,
            width,
            height,
        );
        guard::pane(frame, overlay, "ps help", theme, true, |frame| {
            draw_help(frame, overlay, theme, model.help_scroll);
        });
    }
}

fn panels(body: Rect) -> [Rect; 2] {
    if body.width >= 74 {
        Layout::horizontal([Constraint::Percentage(46), Constraint::Fill(1)]).areas(body)
    } else {
        Layout::vertical([Constraint::Percentage(48), Constraint::Fill(1)]).areas(body)
    }
}

fn help_height(area: Rect) -> u16 {
    area.height.min(KEYS.len() as u16 + 3)
}

pub(super) fn help_scroll_limit(area: Rect) -> usize {
    KEYS.len()
        .saturating_sub(help_height(area).saturating_sub(2) as usize)
}

pub(super) fn detail_scroll_limit(area: Rect, model: &Model) -> usize {
    let [_, detail] = panels(Rect::new(
        area.x,
        area.y,
        area.width,
        area.height.saturating_sub(3),
    ));
    let width = detail.width.saturating_sub(2) as usize;
    let height = detail.height.saturating_sub(3) as usize;
    if width == 0 || height == 0 {
        return 0;
    }
    let lines = wrapped_detail(model, width).len();
    lines.saturating_sub(page_size(height, lines))
}

fn page_size(height: usize, lines: usize) -> usize {
    height - usize::from(lines > height && height > 1)
}

fn panel(title: &'static str, theme: &Theme) -> Block<'static> {
    Block::default()
        .title(Span::styled(title, theme.accent()))
        .borders(Borders::ALL)
        .border_set(theme.glyphs.border)
        .border_style(theme.border())
}

fn put_line(
    frame: &mut Frame,
    area: Rect,
    line: &str,
    theme: &Theme,
    style: ratatui::style::Style,
) {
    frame.render_widget(
        Paragraph::new(truncate(line, area.width as usize, theme.glyphs.ellipsis)).style(style),
        area,
    );
}

fn draw_tree(frame: &mut Frame, area: Rect, model: &Model, theme: &Theme) {
    let block = panel(" Processes ", theme);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let width = inner.width as usize;
    let rows = inner.height as usize;
    if rows == 0 || width == 0 {
        return;
    }
    if model.visible.is_empty() {
        let empty = if model.snapshot.is_some() {
            "No matches"
        } else {
            "Waiting for a process snapshot"
        };
        put_line(frame, inner, empty, theme, theme.muted());
        return;
    }

    let metrics = width >= 32 && rows >= 3;
    let header = usize::from(metrics);
    let overflow =
        usize::from(model.visible.len() > rows.saturating_sub(header) && rows > header + 1);
    let limit = rows - header - overflow;
    let cursor = model.cursor().unwrap_or(0);
    let start = cursor
        .saturating_sub(limit / 2)
        .min(model.visible.len().saturating_sub(limit));
    let end = (start + limit).min(model.visible.len());
    let mut lines = Vec::with_capacity(rows);
    if metrics {
        lines.push(Line::styled(
            format!(
                "{:<name$} {:>6} {:>7}",
                "PID / process",
                "CPU%",
                "RSS",
                name = width - 15
            ),
            theme.muted(),
        ));
    }
    for (i, &row_index) in model.visible[start..end].iter().enumerate() {
        let row = &model.rows()[row_index];
        let picked = start + i == cursor;
        let selection = if picked { '>' } else { ' ' };
        let branch = if model.is_folded(row) {
            '+'
        } else if model.has_child(row_index) {
            '-'
        } else {
            ' '
        };
        let indent = "  ".repeat(row.depth.min(width / 6));
        let mut line = match &row.process {
            Some(p) => format!("{selection}{indent}{branch} {} {}", p.pid, clean(&p.name)),
            None => {
                let pane = model.pane(row);
                let state = if pane.dead {
                    " [exited]"
                } else if !model.has_child(row_index) {
                    " [no PID]"
                } else {
                    ""
                };
                format!(
                    "{selection}{branch} {} ({}){state}",
                    clean(&pane.target()),
                    pane.id
                )
            }
        };
        if metrics && let Some(p) = &row.process {
            let name_width = width - 15;
            line = truncate(&line, name_width, theme.glyphs.ellipsis);
            let gap =
                name_width.saturating_sub(unicode_width::UnicodeWidthStr::width(line.as_str()));
            line = format!(
                "{line}{:gap$} {:>6} {:>7}",
                "",
                cpu(p),
                rss(p.profile.rss_kib)
            );
        }
        let style = if picked {
            theme.selected()
        } else if row.process.is_none() {
            theme.info()
        } else {
            theme.text()
        };
        lines.push(Line::styled(
            truncate(&line, width, theme.glyphs.ellipsis),
            style,
        ));
    }
    if overflow > 0 {
        lines.push(Line::styled(
            format!("{start} above  |  {} below", model.visible.len() - end),
            theme.muted(),
        ));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn draw_detail(frame: &mut Frame, area: Rect, model: &Model, theme: &Theme) {
    let block = panel(" Detail ", theme);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let [tabs, body] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(inner);
    let render_tabs = |full| {
        let mut labels: Vec<_> = KEYS
            .iter()
            .filter_map(|binding| match binding.action {
                super::Action::Facet(facet) => Some(Span::styled(
                    if full {
                        format!("{} {}  ", binding.label, facet.title())
                    } else {
                        format!("{} ", binding.label)
                    },
                    if model.facet == facet {
                        theme.replaceable()
                    } else {
                        theme.muted()
                    },
                )),
                _ => None,
            })
            .collect();
        if !full {
            labels.push(Span::styled(
                format!("| {}", model.facet.title()),
                theme.accent(),
            ));
        }
        Line::from(labels)
    };
    let full = render_tabs(true);
    let labels = if full.width() <= tabs.width as usize {
        full
    } else {
        render_tabs(false)
    };
    frame.render_widget(Paragraph::new(labels), tabs);
    if body.is_empty() {
        return;
    }

    let wrapped = wrapped_detail(model, body.width as usize);
    let page = page_size(body.height as usize, wrapped.len());
    let start = model.detail_scroll.min(wrapped.len().saturating_sub(page));
    let mut lines: Vec<_> = wrapped
        .iter()
        .skip(start)
        .take(page)
        .map(|line| Line::raw(line.as_str()))
        .collect();
    if page < body.height as usize {
        lines.push(Line::styled(
            format!(
                "{start} above  |  {} below",
                wrapped.len().saturating_sub(start + page)
            ),
            theme.muted(),
        ));
    }
    frame.render_widget(Paragraph::new(lines), body);
}

fn wrapped_detail(model: &Model, width: usize) -> Vec<String> {
    detail_lines(model)
        .iter()
        .flat_map(|line| wrap(line, width))
        .collect()
}

fn cpu(process: &Process) -> String {
    process
        .cpu
        .map_or_else(|| "n/a".into(), |value| format!("{value:.1}"))
}

fn rss(kib: u64) -> String {
    if kib >= 1 << 20 {
        format!("{:.1}G", kib as f64 / (1 << 20) as f64)
    } else if kib >= 1024 {
        format!("{:.1}M", kib as f64 / 1024.0)
    } else {
        format!("{kib}K")
    }
}

fn clean(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn wrap(line: &str, width: usize) -> Vec<String> {
    let line = clean(line);
    let mut lines = Vec::new();
    let mut start = 0;
    let mut used = 0;
    for (i, ch) in line.char_indices() {
        let cells = ch.width().unwrap_or(0);
        if used > 0 && used + cells > width {
            lines.push(line[start..i].into());
            start = i;
            used = 0;
        }
        used += cells;
    }
    lines.push(line[start..].into());
    lines
}

fn draw_help(frame: &mut Frame, area: Rect, theme: &Theme, scroll: usize) {
    frame.render_widget(Clear, area);
    let block = panel(" Keys  |  Esc close ", theme);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let limit = inner.height as usize;
    let start = scroll.min(KEYS.len().saturating_sub(limit));
    let lines = KEYS
        .iter()
        .skip(start)
        .take(limit)
        .map(|binding| {
            let row = format!("{:<13} {}", binding.label, binding.description);
            Line::raw(truncate(&row, inner.width as usize, theme.glyphs.ellipsis))
        })
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(lines), inner);
}

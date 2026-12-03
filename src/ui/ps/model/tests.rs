use super::*;
use crate::ui::{status::Status, theme::Theme};
use ratatui::{Terminal, backend::TestBackend};
use std::time::Duration;

fn pane() -> tmux::Pane {
    tmux::Pane {
        session: "fixture".into(),
        session_attached: true,
        window_index: 1,
        window_id: "@1".into(),
        window_name: "test".into(),
        window_layout: String::new(),
        window_active: true,
        pane_index: 0,
        pane_id: "%2".into(),
        pid: 100,
        path: "/tmp".into(),
        current_command: "fish".into(),
        active: true,
        pane_cc_session: String::new(),
        cc_session: String::new(),
        cc_state: String::new(),
        pane_cc_state: String::new(),
        dead: false,
    }
}

const SHELL: &str = "100 1 501 S+ 00:09 0:01.25 512 ttys000 Tue Dec 1 12:33:01 2026 fish";
const CHILD: &str = "101 100 501 R+ 00:08 0:02.00 4096 ttys000 Tue Dec 1 12:33:02 2026 worker";
const GRANDCHILD: &str = "102 101 501 S 00:07 0:01.00 9000 ?? Tue Dec 1 12:33:03 2026 watcher";
const SIBLING: &str = "103 100 501 S 00:07 0:00.00 444 ?? Tue Dec 1 12:33:03 2026 sleep";

fn snapshot(lines: &[&str], at: Instant) -> Snapshot {
    let tree = proc::Tree::parse_profile(&lines.join("\n"));
    Snapshot::build(vec![pane()], &tree, at)
}

#[test]
fn refresh_keeps_selection_by_identity_and_updates_cpu_from_two_samples() {
    let at = Instant::now();
    let mut model = Model::new(Scope::Pane("%2".into()));
    model.apply(snapshot(&[SHELL, CHILD, GRANDCHILD], at));
    model.step(1);
    let selected = model.selected.clone();
    assert!(
        model
            .selected_row()
            .unwrap()
            .process
            .as_ref()
            .unwrap()
            .cpu
            .is_none()
    );

    let busy = CHILD.replace("0:02.00", "0:02.75");
    model.apply(snapshot(
        &[SHELL, &busy, GRANDCHILD],
        at + Duration::from_secs(3),
    ));
    assert_eq!(model.selected, selected);
    assert_eq!(
        model.selected_row().unwrap().process.as_ref().unwrap().cpu,
        Some(25.0)
    );

    let reused = CHILD.replace("12:33:02", "12:34:02");
    model.apply(snapshot(&[SHELL, &reused], at + Duration::from_secs(5)));
    assert!(model.selected_row().unwrap().process.is_none());
}

#[test]
fn wider_scope_keeps_the_selection_and_adds_the_other_pane() {
    let at = Instant::now();
    let mut model = Model::new(Scope::Pane("%2".into()));
    model.apply(snapshot(&[SHELL, CHILD], at));
    model.step(1);
    let selected = model.selected.clone();

    assert!(model.cycle_scope());
    assert_eq!(model.scope, Scope::Window("fixture:1".into()));
    let mut sibling = pane();
    sibling.pane_id = "%3".into();
    sibling.pane_index = 1;
    sibling.pid = 104;
    let tree = proc::Tree::parse_profile(&format!(
        "{SHELL}\n{CHILD}\n104 1 501 S 00:07 0:00.00 512 ?? Tue Dec 1 12:33:03 2026 bash"
    ));
    model.apply(Snapshot::build(vec![pane(), sibling], &tree, at));
    assert_eq!(model.selected, selected);
    assert_eq!(model.visible.len(), 5);
    assert_eq!(model.pane(model.selected_row().unwrap()).id, "%2");

    assert!(model.cycle_scope());
    assert_eq!(model.scope, Scope::Server);
    assert!(model.cycle_scope());
    assert_eq!(model.scope, Scope::Pane("%2".into()));
}

#[test]
fn search_recovers_folded_ancestors_and_excludes_other_branches() {
    let mut model = Model::new(Scope::Pane("%2".into()));
    model.apply(snapshot(
        &[SHELL, CHILD, GRANDCHILD, SIBLING],
        Instant::now(),
    ));
    model.fold(true);
    assert_eq!(model.visible, [0, 1]);
    model.start_search();
    for ch in "watch".chars() {
        model.search_key(KeyCode::Char(ch));
    }
    assert_eq!(model.visible, [0, 1, 2, 3]);
    model.search_key(KeyCode::Esc);
    assert_eq!(model.visible, [0, 1]);
}

#[test]
fn detail_uses_selected_process_at_regular_and_narrow_widths() {
    let mut model = Model::new(Scope::Pane("%2".into()));
    model.apply(snapshot(&[SHELL, CHILD], Instant::now()));
    model.step(1);
    for width in [80, 60] {
        let mut terminal = Terminal::new(TestBackend::new(width, 24)).unwrap();
        terminal
            .draw(|frame| {
                super::super::view::draw(frame, &model, &Status::default(), &Theme::default());
            })
            .unwrap();
        let text = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(text.contains("PID 101   PPID 100   UID 501"));
        assert!(text.contains("State R+"));
        assert!(text.contains("RSS 4.0M"));
        assert!(text.contains("worker"));
        assert!(!text.contains("PID 100   PPID 1"));
    }
}

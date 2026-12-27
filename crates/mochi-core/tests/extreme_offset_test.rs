// A work area offset at either end of what a config number can hold still tiles into real rectangles.
use mochi_core::config::Config;
use mochi_core::geometry::Rect;
use mochi_core::model::{Monitor, State, Window, WindowId};

fn tiles(config: &str) -> Vec<Rect> {
    let config = Config::from_json(config).unwrap();
    let mut state = State::new();
    let mut monitor = Monitor::new(1, Rect::new(0, 0, 3840, 2160), Rect::new(0, 0, 3840, 2112));
    monitor.ensure_workspaces(2);
    state.add_monitor(monitor);
    config.apply_to(&mut state);
    for id in 1..=3 {
        state.add_window(Window::new(id)).unwrap();
    }
    (1..=3)
        .map(|id| state.rect_for_window(WindowId(id)).unwrap())
        .collect()
}

fn assert_real(config: &str) {
    for rect in tiles(config) {
        let width = i64::from(rect.right) - i64::from(rect.left);
        let height = i64::from(rect.bottom) - i64::from(rect.top);
        assert!(width >= 1 && height >= 1, "{config}: {rect:?}");
    }
}

#[test]
fn one_side_at_either_end_of_the_range_gives_every_window_a_rectangle() {
    for key in ["work_area_offset", "global_work_area_offset"] {
        for side in ["left", "top", "right", "bottom"] {
            for value in [i32::MIN, i32::MIN + 1, i32::MAX - 1, i32::MAX] {
                assert_real(&format!(r#"{{ "{key}": {{ "{side}": {value} }} }}"#));
            }
        }
    }
}

#[test]
fn all_four_sides_at_the_ends_of_the_range_give_every_window_a_rectangle() {
    let (min, max) = (i32::MIN, i32::MAX);
    for (left, top, right, bottom) in [
        (max, max, min, min),
        (min, min, max, max),
        (max, max, max, max),
        (min, min, min, min),
    ] {
        assert_real(&format!(
            r#"{{ "work_area_offset": {{ "left": {left}, "top": {top}, "right": {right}, "bottom": {bottom} }} }}"#
        ));
    }
}

#[test]
fn a_monitor_s_own_offset_at_the_end_of_the_range_gives_every_window_a_rectangle() {
    assert_real(&format!(
        r#"{{ "monitors": [ {{ "work_area_offset": {{ "top": {} }} }} ] }}"#,
        i32::MAX
    ));
}

#[test]
fn an_everyday_offset_is_applied_as_written() {
    let rects = tiles(
        r#"{ "work_area_offset": { "top": 40 }, "default_workspace_padding": 0, "default_container_padding": 0 }"#,
    );
    assert_eq!(rects[0], Rect::new(0, 40, 1920, 2112));
}

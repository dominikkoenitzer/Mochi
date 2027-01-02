//! A monitor: its geometry and the workspaces that live on it.

use serde::{Deserialize, Serialize};

use crate::geometry::{Offset, Rect};
use crate::layout::Layout;

use super::ring::Ring;
use super::window::WindowId;
use super::workspace::Workspace;

/// The DPI of a display that has not been probed yet.
pub const DEFAULT_DPI: u32 = 96;

/// A logical pixel length in physical pixels on a display with that scale
/// factor, rounded to the nearest pixel.
///
/// Paddings and the minimum tile size are configured in logical pixels, the
/// way the rest of Windows talks about sizes, but the layout works in physical
/// pixels.
#[must_use]
pub fn scale_padding(logical: i32, scale: f32) -> i32 {
    if scale == 1.0 {
        return logical;
    }
    (logical as f32 * scale).round() as i32
}

/// One display, with its own ring of workspaces.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct Monitor {
    /// The platform handle, an `HMONITOR` on Windows.
    pub id: isize,
    /// The friendly name, for example `DISPLAY1`.
    pub name: String,
    /// The GDI device name, for example `\\.\DISPLAY1`.
    pub device: String,
    /// The display's model name, from `EnumDisplayDevicesW`'s `DeviceString`.
    ///
    /// This is the identifier `display_index_preferences` pins a `monitors`
    /// entry to. It is stable across a reboot, a cable swap and a
    /// `DisplayPort` renegotiation, but it is a model name such as `Wide Q8`
    /// or `Generic PnP Monitor`, never a serial number, so two panels of the
    /// same model carry the same string and nothing here can tell them apart.
    ///
    /// That last part is why the daemon does not carry monitors across a
    /// display change by this field: it would match both panels at once.
    pub device_id: String,
    /// The full display rectangle in virtual desktop coordinates.
    pub size: Rect,
    /// The part of `size` that is not covered by the taskbar.
    pub work_area: Rect,
    /// The display's DPI. 96 is 100 percent scaling.
    pub dpi: u32,
    /// The workspaces on this monitor.
    workspaces: Ring<Workspace>,
    /// The workspace that was focused before the current one, for
    /// `focus-last-workspace`.
    pub last_focused_workspace: Option<usize>,
    /// An extra offset applied to the work area of every workspace here.
    pub work_area_offset: Option<Offset>,
    /// An offset applied only to workspaces that opt in with
    /// [`Workspace::apply_window_based_work_area_offset`].
    pub window_based_work_area_offset: Option<Offset>,
    /// The offset above only applies while the workspace holds at most this
    /// many containers.
    pub window_based_work_area_offset_limit: usize,
}

impl Default for Monitor {
    fn default() -> Self {
        Self {
            id: 0,
            name: String::new(),
            device: String::new(),
            device_id: String::new(),
            size: Rect::default(),
            work_area: Rect::default(),
            dpi: DEFAULT_DPI,
            workspaces: Ring::new(),
            last_focused_workspace: None,
            work_area_offset: None,
            window_based_work_area_offset: None,
            window_based_work_area_offset_limit: 1,
        }
    }
}

impl Monitor {
    /// A monitor with one empty workspace in the layout that suits its shape.
    #[must_use]
    pub fn new(id: isize, size: Rect, work_area: Rect) -> Self {
        let mut monitor = Self {
            id,
            size,
            work_area,
            ..Self::default()
        };
        monitor.workspaces = Ring::from_vec(vec![monitor.new_workspace()]);
        monitor
    }

    /// Sets the friendly name, builder style.
    #[must_use]
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    /// Sets the device and device id, builder style.
    #[must_use]
    pub fn with_device(mut self, device: impl Into<String>, device_id: impl Into<String>) -> Self {
        self.device = device.into();
        self.device_id = device_id.into();
        self
    }

    /// Sets the DPI, builder style.
    #[must_use]
    pub fn with_dpi(mut self, dpi: u32) -> Self {
        self.dpi = dpi;
        self
    }

    /// The scaling factor, where 1.0 means 96 DPI.
    #[must_use]
    pub fn scale_factor(&self) -> f32 {
        if self.dpi == 0 {
            return 1.0;
        }
        self.dpi as f32 / DEFAULT_DPI as f32
    }

    /// A logical pixel length in the physical pixels of this display.
    #[must_use]
    pub fn scaled_padding(&self, logical: i32) -> i32 {
        scale_padding(logical, self.scale_factor())
    }

    /// `true` when the display is taller than it is wide.
    #[must_use]
    pub fn is_portrait(&self) -> bool {
        self.size.height() > self.size.width()
    }

    /// The layout a workspace created on this display starts with, until a
    /// configuration or a command names another.
    ///
    /// Rows on a portrait display: every window a full width row and every
    /// row the same height, so two windows split the screen in half along a
    /// horizontal line. The BSP default would cut a tall, narrow screen into
    /// columns that most applications refuse to shrink into.
    #[must_use]
    pub fn default_layout(&self) -> Layout {
        if self.is_portrait() {
            Layout::Rows
        } else {
            Layout::default()
        }
    }

    /// An empty workspace in [`Monitor::default_layout`].
    fn new_workspace(&self) -> Workspace {
        let mut workspace = Workspace::new();
        workspace.layout = self.default_layout();
        workspace
    }

    /// The workspaces on this monitor.
    #[must_use]
    pub fn workspaces(&self) -> &Ring<Workspace> {
        &self.workspaces
    }

    /// The workspaces, mutably.
    pub fn workspaces_mut(&mut self) -> &mut Ring<Workspace> {
        &mut self.workspaces
    }

    /// The index of the focused workspace.
    #[must_use]
    pub fn focused_workspace_idx(&self) -> usize {
        self.workspaces.focused_idx()
    }

    /// The focused workspace.
    #[must_use]
    pub fn focused_workspace(&self) -> Option<&Workspace> {
        self.workspaces.focused()
    }

    /// The focused workspace, mutably.
    pub fn focused_workspace_mut(&mut self) -> Option<&mut Workspace> {
        self.workspaces.focused_mut()
    }

    /// Focuses a workspace by index, remembering the one we came from.
    ///
    /// Returns `false` when the index is out of range.
    pub fn focus_workspace(&mut self, idx: usize) -> bool {
        let previous = self.workspaces.focused_idx();
        if !self.workspaces.focus(idx) {
            return false;
        }
        if previous != idx {
            self.last_focused_workspace = Some(previous);
        }
        true
    }

    /// Makes sure there are at least `count` workspaces, creating empty ones
    /// with numeric names as needed, each in [`Monitor::default_layout`].
    ///
    /// Returns the number that were created.
    pub fn ensure_workspaces(&mut self, count: usize) -> usize {
        let mut created = 0;
        while self.workspaces.len() < count {
            let workspace = self.new_workspace();
            self.workspaces.push(workspace);
            created += 1;
        }
        created
    }

    /// The name of a workspace, falling back to its one-based index.
    #[must_use]
    pub fn workspace_name(&self, idx: usize) -> String {
        self.workspaces
            .get(idx)
            .and_then(|w| w.name.clone())
            .unwrap_or_else(|| (idx + 1).to_string())
    }

    /// The area a workspace tiles into, with every configured offset applied.
    ///
    /// `scale` converts the offsets from the logical pixels they are written in
    /// to the physical pixels the layout works in, exactly as the paddings are
    /// converted. Pass 1.0 to apply them raw. An offset that leaves no area is
    /// ignored: the tiles would go where the screen is not.
    #[must_use]
    pub fn work_area_for(&self, idx: usize, global_offset: Option<Offset>, scale: f32) -> Rect {
        let shrink = |area: Rect, offset: Offset| {
            let rest = offset.scaled(scale).apply(area);
            if rest.left < rest.right && rest.top < rest.bottom {
                rest
            } else {
                area
            }
        };
        let mut area = self.work_area;
        if let Some(offset) = self.work_area_offset.or(global_offset) {
            area = shrink(area, offset);
        }
        if let Some(workspace) = self.workspaces.get(idx)
            && workspace.apply_window_based_work_area_offset
            && workspace.containers().len() <= self.window_based_work_area_offset_limit
            && let Some(offset) = self.window_based_work_area_offset
        {
            area = shrink(area, offset);
        }
        area
    }

    /// The index of the workspace holding a window.
    #[must_use]
    pub fn workspace_idx_for_window(&self, id: WindowId) -> Option<usize> {
        self.workspaces.position(|w| w.contains_window(id))
    }

    /// `true` when any workspace on this monitor holds the window.
    #[must_use]
    pub fn contains_window(&self, id: WindowId) -> bool {
        self.workspace_idx_for_window(id).is_some()
    }

    /// Every window handle on this monitor.
    pub fn all_window_ids(&self) -> impl Iterator<Item = WindowId> + '_ {
        self.workspaces.iter().flat_map(Workspace::all_window_ids)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Window;

    const SIZE: Rect = Rect::new(0, 0, 3840, 2160);
    const WORK_AREA: Rect = Rect::new(0, 0, 3840, 2120);

    fn monitor() -> Monitor {
        let mut m = Monitor::new(1, SIZE, WORK_AREA)
            .with_name("DISPLAY1")
            .with_device(r"\\.\DISPLAY1", "G8-12345")
            .with_dpi(144);
        m.ensure_workspaces(9);
        m
    }

    #[test]
    fn a_portrait_monitor_starts_its_workspaces_in_rows() {
        let size = Rect::new(3840, 120, 4920, 2040);
        let mut m = Monitor::new(2, size, size);
        assert!(m.is_portrait());
        m.ensure_workspaces(9);
        assert!(m.workspaces().iter().all(|w| w.layout == Layout::Rows));
    }

    #[test]
    fn a_landscape_or_square_monitor_starts_its_workspaces_in_bsp() {
        for size in [SIZE, Rect::new(0, 0, 1200, 1200)] {
            let mut m = Monitor::new(1, size, size);
            m.ensure_workspaces(3);
            assert!(
                m.workspaces().iter().all(|w| w.layout == Layout::Bsp),
                "{size:?}"
            );
        }
    }

    #[test]
    fn a_new_monitor_has_one_workspace() {
        let m = Monitor::new(1, SIZE, WORK_AREA);
        assert_eq!(m.workspaces().len(), 1);
        assert_eq!(m.focused_workspace_idx(), 0);
        assert!(m.focused_workspace().is_some());
        assert_eq!(m.dpi, DEFAULT_DPI);
        assert_eq!(m.last_focused_workspace, None);
    }

    #[test]
    fn builders_fill_the_identity() {
        let m = monitor();
        assert_eq!(m.name, "DISPLAY1");
        assert_eq!(m.device, r"\\.\DISPLAY1");
        assert_eq!(m.device_id, "G8-12345");
        assert_eq!(m.dpi, 144);
    }

    #[test]
    fn scale_factor_follows_the_dpi() {
        assert!((Monitor::default().scale_factor() - 1.0).abs() < f32::EPSILON);
        assert!((monitor().scale_factor() - 1.5).abs() < f32::EPSILON);
        let broken = Monitor {
            dpi: 0,
            ..Monitor::default()
        };
        assert!((broken.scale_factor() - 1.0).abs() < f32::EPSILON);
    }

    #[test]
    fn portrait_displays_are_recognised() {
        assert!(!monitor().is_portrait());
        let portrait = Monitor::new(2, Rect::new(0, 0, 1080, 1920), Rect::new(0, 0, 1080, 1920));
        assert!(portrait.is_portrait());
    }

    #[test]
    fn ensure_workspaces_only_ever_adds() {
        let mut m = Monitor::new(1, SIZE, WORK_AREA);
        assert_eq!(m.ensure_workspaces(9), 8);
        assert_eq!(m.workspaces().len(), 9);
        assert_eq!(m.ensure_workspaces(4), 0, "never removes");
        assert_eq!(m.workspaces().len(), 9);
    }

    #[test]
    fn focusing_a_workspace_remembers_the_previous_one() {
        let mut m = monitor();
        assert!(m.focus_workspace(3));
        assert_eq!(m.focused_workspace_idx(), 3);
        assert_eq!(m.last_focused_workspace, Some(0));

        assert!(m.focus_workspace(5));
        assert_eq!(m.last_focused_workspace, Some(3));

        assert!(m.focus_workspace(5));
        assert_eq!(m.last_focused_workspace, Some(3), "no self reference");

        assert!(!m.focus_workspace(99));
        assert_eq!(m.focused_workspace_idx(), 5);
    }

    #[test]
    fn workspace_names_fall_back_to_the_index() {
        let mut m = monitor();
        m.workspaces_mut().get_mut(0).unwrap().name = Some("code".into());
        assert_eq!(m.workspace_name(0), "code");
        assert_eq!(m.workspace_name(4), "5");
        assert_eq!(m.workspace_name(99), "100");
    }

    #[test]
    fn work_area_offsets_stack_up() {
        let mut m = monitor();
        assert_eq!(m.work_area_for(0, None, 1.0), WORK_AREA);

        assert_eq!(
            m.work_area_for(0, Some(Offset::new(0, 40, 0, 0)), 1.0),
            Rect::new(0, 40, 3840, 2120),
            "the global offset applies when the monitor has none"
        );

        m.work_area_offset = Some(Offset::new(10, 10, 10, 10));
        assert_eq!(
            m.work_area_for(0, Some(Offset::new(0, 400, 0, 0)), 1.0),
            Rect::new(10, 10, 3830, 2110),
            "the monitor offset overrides the global one"
        );
    }

    #[test]
    fn an_offset_larger_than_the_screen_is_ignored() {
        let mut m = monitor();
        for offset in [
            Offset::new(5000, 0, 0, 0),
            Offset::new(0, 0, 0, 5000),
            Offset::new(2000, 0, 2000, 0),
            Offset::new(i32::MAX, 0, i32::MAX, 0),
        ] {
            assert_eq!(m.work_area_for(0, Some(offset), 1.0), WORK_AREA);
        }

        // Each is fine alone, the second leaves nothing of what the first left.
        m.work_area_offset = Some(Offset::new(2000, 0, 0, 0));
        m.window_based_work_area_offset = Some(Offset::new(0, 0, 2000, 0));
        m.workspaces_mut()
            .get_mut(0)
            .unwrap()
            .apply_window_based_work_area_offset = true;
        assert_eq!(
            m.work_area_for(0, None, 1.0),
            Rect::new(2000, 0, 3840, 2120)
        );
    }

    #[test]
    fn the_window_based_offset_needs_the_opt_in_and_the_limit() {
        let mut m = monitor();
        m.window_based_work_area_offset = Some(Offset::new(100, 0, 100, 0));
        assert_eq!(m.work_area_for(0, None, 1.0), WORK_AREA, "not opted in");

        m.workspaces_mut()
            .get_mut(0)
            .unwrap()
            .apply_window_based_work_area_offset = true;
        assert_eq!(m.work_area_for(0, None, 1.0), Rect::new(100, 0, 3740, 2120));

        let ws = m.workspaces_mut().get_mut(0).unwrap();
        ws.add_window(Window::new(1));
        ws.add_window(Window::new(2));
        assert_eq!(
            m.work_area_for(0, None, 1.0),
            WORK_AREA,
            "over the container limit"
        );
    }

    #[test]
    fn windows_are_found_by_workspace() {
        let mut m = monitor();
        m.workspaces_mut()
            .get_mut(2)
            .unwrap()
            .add_window(Window::new(7));
        assert_eq!(m.workspace_idx_for_window(WindowId(7)), Some(2));
        assert!(m.contains_window(WindowId(7)));
        assert!(!m.contains_window(WindowId(8)));
        assert_eq!(m.all_window_ids().collect::<Vec<_>>(), vec![WindowId(7)]);
    }

    #[test]
    fn round_trips_through_json() {
        let m = monitor();
        let json = serde_json::to_string(&m).unwrap();
        assert_eq!(serde_json::from_str::<Monitor>(&json).unwrap(), m);
    }

    #[test]
    fn an_offset_is_scaled_like_the_paddings_are() {
        // Offsets exist to reserve room for a status bar, and a bar is sized in
        // logical pixels like everything else in Windows. Applied raw they only
        // reserved the right number of pixels at 100 percent: on a 150 percent
        // screen a 40 pixel bar occupies 60 physical pixels and the top row of
        // tiles sat 20 pixels underneath it.
        let m = monitor();
        let offset = Some(Offset::new(0, 40, 0, 0));
        assert_eq!(
            m.work_area_for(0, offset, 1.5).top,
            m.work_area.top + 60,
            "a 40 logical pixel bar is 60 physical pixels at 150 percent"
        );
        assert_eq!(
            m.work_area_for(0, offset, 1.0).top,
            m.work_area.top + 40,
            "and is left exactly alone at 100 percent"
        );
    }

    #[test]
    fn a_silly_offset_clamps_instead_of_wrapping() {
        // Straight out of the configuration file with no validation, and
        // applied on the tiling path. Wrapping inverts the rectangle, which
        // makes `width()` wrap in turn and puts windows at coordinates nowhere
        // near the screen; clamping merely gives an empty area.
        let m = monitor();
        let huge = Some(Offset::new(i32::MAX, i32::MAX, i32::MAX, i32::MAX));
        let area = m.work_area_for(0, huge, 1.0);
        assert!(area.left >= m.work_area.left, "the left edge wrapped");
        assert!(area.top >= m.work_area.top, "the top edge wrapped");
        assert!(area.right <= m.work_area.right, "the right edge wrapped");
        assert!(area.bottom <= m.work_area.bottom, "the bottom edge wrapped");
    }
}

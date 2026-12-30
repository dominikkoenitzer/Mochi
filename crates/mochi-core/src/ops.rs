//! Every command the daemon and the CLI can run, as pure methods on [`State`].
//!
//! All of them return a [`Changes`] describing what the daemon has to do to
//! the real windows. Nothing here talks to Win32, which is why every one of
//! them is unit tested.
//!
//! While [`State::is_paused`] is set, every command except
//! [`State::toggle_pause`] and [`State::remove_window`] is a no-op, so the game
//! mode hotkey really does stop the window manager dead.

use crate::error::{Error, Result};
use crate::geometry::{Axis, Direction, Rect};
use crate::layout::{Layout, MinSize, Sizing};
use crate::model::{
    Changes, Container, CycleDirection, MoveBehaviour, State, Window, WindowContainerBehaviour,
    WindowId, Workspace,
};
use crate::rules::RuleDecision;

/// Where a tile stood on its workspace, for the way back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TilePlace {
    workspace: usize,
    /// The windows of every container then, its own among them.
    row: Vec<Vec<WindowId>>,
    sizes: Vec<Option<Rect>>,
}

impl TilePlace {
    fn on(source: &Workspace, workspace: usize) -> Self {
        Self {
            workspace,
            row: rows_of(source),
            sizes: (0..source.containers().len())
                .map(|idx| source.resize_dimension(idx))
                .collect(),
        }
    }

    /// Whether the workspace still is as it was, but for the tiles that left.
    fn still_fits(&self, source: &Workspace) -> bool {
        let left: Vec<Vec<WindowId>> = self
            .row
            .iter()
            .map(|stack| {
                let here = |id: &WindowId| source.container_idx_for_window(*id).is_some();
                stack.iter().copied().filter(here).collect::<Vec<_>>()
            })
            .filter(|stack| !stack.is_empty())
            .collect();
        left == rows_of(source)
    }

    /// Puts the window back between the neighbours it had. Numbers would not
    /// do: another tile may have left or come since.
    fn put_back(&self, destination: &mut Workspace, window: Window) {
        let id = window.id;
        let own = self.row.iter().position(|stack| stack.contains(&id));
        let own = own.unwrap_or(self.row.len());
        let find = |stack: &Vec<WindowId>, destination: &Workspace| {
            stack
                .iter()
                .find_map(|other| destination.container_idx_for_window(*other))
        };
        let (before, rest) = self.row.split_at(own);
        let stack = rest
            .first()
            .and_then(|own| Some((own, find(own, destination)?)));
        if let Some((own, idx)) = stack
            && let Some(container) = destination.containers_mut().get_mut(idx)
        {
            let in_front = own.iter().take_while(|other| **other != id);
            let at = in_front
                .filter_map(|other| container.idx_for(*other))
                .max()
                .map_or(0, |last| last + 1);
            container.insert_window(at, window);
        } else {
            let at = before
                .iter()
                .rev()
                .find_map(|stack| find(stack, destination))
                .map(|idx| idx + 1)
                .or_else(|| rest.iter().find_map(|stack| find(stack, destination)))
                .unwrap_or_default();
            destination.insert_window(at, window);
        }
        if rows_of(destination) == self.row {
            for (idx, size) in self.sizes.iter().enumerate() {
                destination.set_resize_dimension(idx, *size);
            }
        }
    }
}

fn rows_of(workspace: &Workspace) -> Vec<Vec<WindowId>> {
    workspace
        .containers()
        .iter()
        .map(|container| container.window_ids().collect())
        .collect()
}

impl State {
    // -- internal helpers ---------------------------------------------------

    /// Recomputes the layout of one workspace.
    fn refresh(&mut self, monitor: usize, workspace: usize) {
        let Some(work_area) = self.work_area_for(monitor, workspace) else {
            return;
        };
        let workspace_padding = self.default_workspace_padding;
        let container_padding = self.default_container_padding;
        let scale = self.padding_scale(monitor);
        let display = self.display_scale(monitor);
        if let Ok(target) = self.workspace_mut(monitor, workspace) {
            target.update_layout_scaled(
                work_area,
                workspace_padding,
                container_padding,
                scale,
                display,
            );
        }
    }

    /// Recomputes one workspace and reports it as needing a redraw.
    fn retiled(&mut self, monitor: usize, workspace: usize) -> Changes {
        self.refresh(monitor, workspace);
        Changes::none().retile(monitor, workspace)
    }

    /// The focus part of a change set, including the mouse warp when it is on.
    fn focus_changes(&self, id: Option<WindowId>) -> Changes {
        let mut changes = Changes::none();
        changes.focus = id;
        if self.mouse_follows_focus
            && let Some(id) = id
        {
            changes.warp_mouse_to = self.rect_for_window(id);
        }
        changes
    }

    /// Fills in `show` and `hide` from what changed since `before`.
    fn visibility_delta(&self, before: &[WindowId], changes: &mut Changes) {
        let after = self.visible_window_ids();
        changes
            .show
            .extend(after.iter().copied().filter(|id| !before.contains(id)));
        changes
            .hide
            .extend(before.iter().copied().filter(|id| !after.contains(id)));
        changes.settle();
    }

    /// `true` when the focused window of that workspace is not in its
    /// container ring.
    ///
    /// [`Workspace::focused_window_id`] resolves a maximized, monocled or
    /// floating window before it ever looks at the ring, and all three have
    /// been lifted out of it. Every op that rearranges containers works
    /// through the ring's focus index instead, so with one of those focused it
    /// would take hold of a completely different window: `move-to-monitor`
    /// teleported an unrelated tile to the other screen and dragged the focus
    /// along with it.
    ///
    /// The ops refuse in that case rather than moving the focused window.
    /// Refusing is the choice because there is no honest translation of the
    /// command: a floating window has no tile to trade places with, a monocle
    /// belongs to the workspace it was turned on in and cannot travel with the
    /// window, and a maximized window is a mode, not a container. Doing
    /// nothing is the only outcome that can never touch a window the user did
    /// not point at. The modes are one keystroke away from being off, and then
    /// the move does exactly what it says.
    fn focus_outside_the_ring(&self, monitor: usize, workspace: usize) -> bool {
        self.workspace(monitor, workspace).is_ok_and(|target| {
            target.is_maximized() || target.is_monocle() || target.focus_is_floating()
        })
    }

    /// The window that is focused right now, for a follow-up focus change.
    fn focused_window_after(&self) -> Option<WindowId> {
        self.focused_workspace()
            .ok()
            .and_then(Workspace::focused_window_id)
    }

    /// Adds the windows that appeared while the manager was paused.
    ///
    /// They go to the focused workspace through [`State::add_window_to`], so
    /// the ignore, float and workspace rules still get their say.
    fn take_pending_windows(&mut self) -> Changes {
        let mut changes = Changes::none();
        if self.pending_windows.is_empty() {
            return changes;
        }
        let Ok((monitor, workspace)) = self.focused_indices() else {
            return changes;
        };
        for window in std::mem::take(&mut self.pending_windows) {
            if let Ok(added) = self.add_window_to(monitor, workspace, window) {
                changes.merge(added);
            }
        }
        changes
    }

    // -- pause --------------------------------------------------------------

    /// Turns the window manager off and on again without unmanaging anything.
    ///
    /// Unpausing retiles every visible workspace, so whatever the user did to
    /// their windows while paused is undone in one go.
    ///
    /// # Errors
    ///
    /// Never fails today; the result is there so the command surface is uniform.
    pub fn toggle_pause(&mut self) -> Result<Changes> {
        self.is_paused = !self.is_paused;
        if self.is_paused {
            return Ok(Changes::none());
        }
        self.retile()
    }

    /// Recomputes and reapplies the layout of every visible workspace.
    ///
    /// # Errors
    ///
    /// Never fails today; the result is there so the command surface is uniform.
    pub fn retile(&mut self) -> Result<Changes> {
        let mut changes = Changes::none();
        if self.is_paused {
            return Ok(changes);
        }
        changes.merge(self.take_pending_windows());
        for monitor in 0..self.monitors().len() {
            let Some(workspace) = self
                .monitors()
                .get(monitor)
                .map(|m| m.focused_workspace_idx())
            else {
                continue;
            };
            changes.merge(self.retiled(monitor, workspace));
        }
        changes.show.extend(self.visible_window_ids());
        changes.settle();
        Ok(changes)
    }

    /// Records the smallest size a window accepts, in logical pixels, and lays
    /// its workspace out again when that changes anything.
    ///
    /// The layout leaves every window at least the room it accepts, so a new
    /// answer can move every tile around it. A workspace nobody is looking at
    /// is laid out too, so its rectangles are right for whatever reads them,
    /// but only one on screen is reported as needing a redraw. Nothing comes
    /// back for a window Mochi does not manage or for an answer it already
    /// had, which is what keeps asking cheap to repeat.
    pub fn set_window_min_size(&mut self, id: WindowId, min_size: Option<MinSize>) -> Changes {
        let Some((monitor, workspace)) = self.locate_window(id) else {
            return Changes::none();
        };
        let changed = self
            .workspace_mut(monitor, workspace)
            .is_ok_and(|target| target.set_window_min_size(id, min_size));
        if !changed {
            return Changes::none();
        }
        let shown = self
            .monitors()
            .get(monitor)
            .is_some_and(|m| m.focused_workspace_idx() == workspace);
        if self.is_paused || !shown {
            self.refresh(monitor, workspace);
            return Changes::none();
        }
        self.retiled(monitor, workspace)
    }

    /// Turns tiling off and on for the focused workspace.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no focused workspace.
    pub fn toggle_tiling(&mut self) -> Result<Changes> {
        if self.is_paused {
            return Ok(Changes::none());
        }
        let (monitor, workspace) = self.focused_indices()?;
        let target = self.workspace_mut(monitor, workspace)?;
        target.tile = !target.tile;
        Ok(self.retiled(monitor, workspace))
    }

    // -- focus --------------------------------------------------------------

    /// Focuses the container in `direction`, crossing to the adjacent monitor
    /// when the focused container is already at the edge.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no focused workspace.
    pub fn focus_direction(&mut self, direction: Direction) -> Result<Changes> {
        if self.is_paused {
            return Ok(Changes::none());
        }
        let (monitor, workspace) = self.focused_indices()?;

        if let Some(idx) = self
            .workspace(monitor, workspace)?
            .container_idx_in_direction(direction)
        {
            let target = self.workspace_mut(monitor, workspace)?;
            target.focus_container(idx);
            let id = target.focused_window_id();
            return Ok(self.focus_changes(id));
        }

        match self.monitor_idx_in_direction(direction) {
            Some(target) => self.focus_monitor(target),
            None => Ok(Changes::none()),
        }
    }

    /// Moves the focus one container along the ring, wrapping.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no focused workspace.
    pub fn cycle_focus(&mut self, direction: CycleDirection) -> Result<Changes> {
        if self.is_paused {
            return Ok(Changes::none());
        }
        let (monitor, workspace) = self.focused_indices()?;
        // A maximize, a monocle or a floating focus is in front of the ring, so
        // the ring is not what the user is looking at. Without this, the
        // command moves the focus to a window that is currently hidden behind
        // that mode: the daemon is told to foreground a cloaked window, it
        // jumps in front of the maximized one, and with mouse-follows-focus the
        // pointer warps onto a tile nothing is showing. Every other op that
        // works through the ring already refuses here.
        if self.focus_outside_the_ring(monitor, workspace) {
            return Ok(Changes::none());
        }
        let target = self.workspace_mut(monitor, workspace)?;
        target.cycle_container_focus(direction);
        let id = target.focused_window_id();
        Ok(self.focus_changes(id))
    }

    /// Moves the focus through the windows of the focused stack, wrapping.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no focused workspace.
    pub fn cycle_stack(&mut self, direction: CycleDirection) -> Result<Changes> {
        if self.is_paused {
            return Ok(Changes::none());
        }
        let (monitor, workspace) = self.focused_indices()?;
        // A maximize, a monocle or a floating focus is in front of the ring, so
        // the ring is not what the user is looking at. Without this, the
        // command moves the focus to a window that is currently hidden behind
        // that mode: the daemon is told to foreground a cloaked window, it
        // jumps in front of the maximized one, and with mouse-follows-focus the
        // pointer warps onto a tile nothing is showing. Every other op that
        // works through the ring already refuses here.
        if self.focus_outside_the_ring(monitor, workspace) {
            return Ok(Changes::none());
        }
        let before = self.visible_window_ids();
        let target = self.workspace_mut(monitor, workspace)?;
        let Some(id) = target
            .focused_container_mut()
            .and_then(|c| c.cycle_focus(direction))
        else {
            return Ok(Changes::none());
        };
        // The window the container now shows has been sitting wherever the
        // layout last left it, which for a freshly stacked window is its old
        // tile. Without the retile it comes forward in the wrong place.
        let mut changes = self.retiled(monitor, workspace);
        changes.merge(self.focus_changes(Some(id)));
        self.visibility_delta(&before, &mut changes);
        Ok(changes)
    }

    /// Focuses the window at `index` inside the focused container.
    ///
    /// What [`State::cycle_stack`] does one step at a time, in one step. The
    /// pair it exists for is `stack-all` on a hotkey and a row of keys that go
    /// straight to a window, which is the reason to collapse a workspace into
    /// a stack at all.
    ///
    /// An index past the end of the stack does nothing rather than wrapping:
    /// the point of asking for a position is to land on it.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no focused workspace.
    pub fn focus_stack_window(&mut self, index: usize) -> Result<Changes> {
        if self.is_paused {
            return Ok(Changes::none());
        }
        let (monitor, workspace) = self.focused_indices()?;
        // A maximize, a monocle or a floating focus is in front of the ring, so
        // the ring is not what the user is looking at. Without this, the
        // command moves the focus to a window that is currently hidden behind
        // that mode: the daemon is told to foreground a cloaked window, it
        // jumps in front of the maximized one, and with mouse-follows-focus the
        // pointer warps onto a tile nothing is showing. Every other op that
        // works through the ring already refuses here.
        if self.focus_outside_the_ring(monitor, workspace) {
            return Ok(Changes::none());
        }
        let before = self.visible_window_ids();
        let target = self.workspace_mut(monitor, workspace)?;
        let Some(container) = target.focused_container_mut() else {
            return Ok(Changes::none());
        };
        if index >= container.len() || container.windows().focused_idx() == index {
            return Ok(Changes::none());
        }
        container.windows_mut().focus(index);
        let id = container.focused_window_id();
        let mut changes = self.retiled(monitor, workspace);
        changes.merge(self.focus_changes(id));
        self.visibility_delta(&before, &mut changes);
        Ok(changes)
    }

    /// Focuses a window the daemon saw take the foreground.
    ///
    /// A no-op while paused, like every other mutating command: this one moves
    /// the focused monitor and workspace of the model, and the retile that
    /// unpausing does would then be aimed at whichever workspace the user
    /// happened to click on in the meantime.
    ///
    /// # Errors
    ///
    /// Returns [`Error::WindowNotFound`] when the window is not managed.
    pub fn focus_window(&mut self, id: WindowId) -> Result<Changes> {
        if self.is_paused {
            return Ok(Changes::none());
        }
        let (monitor, workspace) = self.locate_window(id).ok_or(Error::WindowNotFound(id))?;
        let before = self.visible_window_ids();
        self.monitors_mut().focus(monitor);
        let mut called_back = false;
        if let Some(target) = self.monitors_mut().get_mut(monitor) {
            called_back = target.focused_workspace_idx() != workspace;
            target.focus_workspace(workspace);
        }
        let target = self.workspace_mut(monitor, workspace)?;
        target.focus_window(id);
        // Under a maximize or a monocle it would have the keyboard and stay
        // hidden, so whatever covers it ends, as for a window that opens.
        let mut released = None;
        let covered = !target.visible_window_ids().contains(&id);
        if covered {
            if target.is_maximized() {
                released = target.maximized_window().map(|w| w.id);
                target.toggle_maximize();
            } else if target.is_monocle() {
                target.toggle_monocle();
            }
            target.focus_window(id);
        }
        // Its tiles are from when it was last in view, maybe on another screen.
        let mut changes = if called_back || covered {
            self.retiled(monitor, workspace)
        } else {
            Changes::none()
        };
        changes.restore.extend(released);
        changes.merge(Changes::none().focus(id));
        self.visibility_delta(&before, &mut changes);
        Ok(changes)
    }

    // -- moving containers around -------------------------------------------

    /// Swaps the focused container with the one in `direction`, or moves it to
    /// the adjacent monitor when it is already at the edge.
    ///
    /// What happens at the edge is decided by
    /// [`State::cross_monitor_move_behaviour`].
    ///
    /// Does nothing when the focused window is outside the container ring; see
    /// `focus_outside_the_ring`.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no focused workspace.
    pub fn move_direction(&mut self, direction: Direction) -> Result<Changes> {
        if self.is_paused {
            return Ok(Changes::none());
        }
        let (monitor, workspace) = self.focused_indices()?;
        if self.focus_outside_the_ring(monitor, workspace) {
            return Ok(Changes::none());
        }

        if let Some(idx) = self
            .workspace(monitor, workspace)?
            .container_idx_in_direction(direction)
        {
            let target = self.workspace_mut(monitor, workspace)?;
            target.swap_focused_container(idx);
            let id = target.focused_window_id();
            let mut changes = self.retiled(monitor, workspace);
            changes.merge(self.focus_changes(id));
            return Ok(changes);
        }

        if self.cross_monitor_move_behaviour == MoveBehaviour::NoOp {
            return Ok(Changes::none());
        }
        let Some(target) = self.monitor_idx_in_direction(direction) else {
            return Ok(Changes::none());
        };
        let target_workspace = self
            .monitors()
            .get(target)
            .map_or(0, crate::model::Monitor::focused_workspace_idx);
        self.move_container_to(target, target_workspace, true, Some(direction))
    }

    /// Swaps the focused container with its neighbour in the ring, wrapping.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no focused workspace.
    pub fn cycle_move(&mut self, direction: CycleDirection) -> Result<Changes> {
        if self.is_paused {
            return Ok(Changes::none());
        }
        let (monitor, workspace) = self.focused_indices()?;
        if self.focus_outside_the_ring(monitor, workspace) {
            return Ok(Changes::none());
        }
        let target = self.workspace_mut(monitor, workspace)?;
        target.cycle_container_move(direction);
        let id = target.focused_window_id();
        let mut changes = self.retiled(monitor, workspace);
        changes.merge(self.focus_changes(id));
        Ok(changes)
    }

    /// Moves the focused container to the front of the ring, where most
    /// layouts give it the biggest tile.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no focused workspace.
    pub fn promote(&mut self) -> Result<Changes> {
        if self.is_paused {
            return Ok(Changes::none());
        }
        let (monitor, workspace) = self.focused_indices()?;
        if self.focus_outside_the_ring(monitor, workspace) {
            return Ok(Changes::none());
        }
        let target = self.workspace_mut(monitor, workspace)?;
        if !target.promote_focused_container() {
            return Ok(Changes::none());
        }
        let id = target.focused_window_id();
        let mut changes = self.retiled(monitor, workspace);
        changes.merge(self.focus_changes(id));
        Ok(changes)
    }

    /// Focuses the container at the front of the ring.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no focused workspace.
    pub fn promote_focus(&mut self) -> Result<Changes> {
        if self.is_paused {
            return Ok(Changes::none());
        }
        let (monitor, workspace) = self.focused_indices()?;
        // A maximize, a monocle or a floating focus is in front of the ring, so
        // the ring is not what the user is looking at. Without this, the
        // command moves the focus to a window that is currently hidden behind
        // that mode: the daemon is told to foreground a cloaked window, it
        // jumps in front of the maximized one, and with mouse-follows-focus the
        // pointer warps onto a tile nothing is showing. Every other op that
        // works through the ring already refuses here.
        if self.focus_outside_the_ring(monitor, workspace) {
            return Ok(Changes::none());
        }
        let target = self.workspace_mut(monitor, workspace)?;
        if !target.focus_container(0) {
            return Ok(Changes::none());
        }
        let id = target.focused_window_id();
        Ok(self.focus_changes(id))
    }

    // -- stacking -----------------------------------------------------------

    /// Stacks the focused window onto the container in `direction`.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no focused workspace.
    pub fn stack(&mut self, direction: Direction) -> Result<Changes> {
        if self.is_paused {
            return Ok(Changes::none());
        }
        let (monitor, workspace) = self.focused_indices()?;
        if self.focus_outside_the_ring(monitor, workspace) {
            return Ok(Changes::none());
        }
        let Some(idx) = self
            .workspace(monitor, workspace)?
            .container_idx_in_direction(direction)
        else {
            return Ok(Changes::none());
        };
        let before = self.visible_window_ids();
        let target = self.workspace_mut(monitor, workspace)?;
        if !target.stack_focused_window_into(idx) {
            return Ok(Changes::none());
        }
        let id = target.focused_window_id();
        let mut changes = self.retiled(monitor, workspace);
        changes.merge(self.focus_changes(id));
        self.visibility_delta(&before, &mut changes);
        Ok(changes)
    }

    /// Takes the focused window out of its stack into a container of its own.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no focused workspace.
    pub fn unstack(&mut self) -> Result<Changes> {
        if self.is_paused {
            return Ok(Changes::none());
        }
        let (monitor, workspace) = self.focused_indices()?;
        if self.focus_outside_the_ring(monitor, workspace) {
            return Ok(Changes::none());
        }
        let before = self.visible_window_ids();
        let target = self.workspace_mut(monitor, workspace)?;
        if !target.unstack_focused_window() {
            return Ok(Changes::none());
        }
        let id = target.focused_window_id();
        let mut changes = self.retiled(monitor, workspace);
        changes.merge(self.focus_changes(id));
        self.visibility_delta(&before, &mut changes);
        Ok(changes)
    }

    /// Collapses every container in the focused workspace into one stack.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no focused workspace.
    pub fn stack_all(&mut self) -> Result<Changes> {
        if self.is_paused {
            return Ok(Changes::none());
        }
        let (monitor, workspace) = self.focused_indices()?;
        // The same guard `stack` and `unstack` use. With a floating, monocled
        // or maximized window focused, the focus is not in the container ring
        // at all, so rebuilding the ring cannot keep it: the promise that the
        // window you were looking at stays in front silently became "the focus
        // moves to a tiled window you did not point at".
        if self.focus_outside_the_ring(monitor, workspace) {
            return Ok(Changes::none());
        }
        let before = self.visible_window_ids();
        let target = self.workspace_mut(monitor, workspace)?;
        if !target.stack_all() {
            return Ok(Changes::none());
        }
        let id = target.focused_window_id();
        let mut changes = self.retiled(monitor, workspace);
        changes.merge(self.focus_changes(id));
        self.visibility_delta(&before, &mut changes);
        Ok(changes)
    }

    /// Gives every stacked window in the focused workspace its own container.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no focused workspace.
    pub fn unstack_all(&mut self) -> Result<Changes> {
        if self.is_paused {
            return Ok(Changes::none());
        }
        let (monitor, workspace) = self.focused_indices()?;
        // The same guard `stack` and `unstack` use. With a floating, monocled
        // or maximized window focused, the focus is not in the container ring
        // at all, so rebuilding the ring cannot keep it: the promise that the
        // window you were looking at stays in front silently became "the focus
        // moves to a tiled window you did not point at".
        if self.focus_outside_the_ring(monitor, workspace) {
            return Ok(Changes::none());
        }
        let before = self.visible_window_ids();
        let target = self.workspace_mut(monitor, workspace)?;
        if !target.unstack_all() {
            return Ok(Changes::none());
        }
        let id = target.focused_window_id();
        let mut changes = self.retiled(monitor, workspace);
        changes.merge(self.focus_changes(id));
        self.visibility_delta(&before, &mut changes);
        Ok(changes)
    }

    // -- window states ------------------------------------------------------

    /// Moves the focused window between the tiled containers and the floating
    /// list.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no focused workspace.
    pub fn toggle_float(&mut self) -> Result<Changes> {
        if self.is_paused {
            return Ok(Changes::none());
        }
        let (monitor, workspace) = self.focused_indices()?;
        let before = self.visible_window_ids();
        let target = self.workspace_mut(monitor, workspace)?;
        // Floating drops the maximized state from the model, and the real
        // window then stays SW_SHOWMAXIMIZED and ignores every rectangle the
        // layout gives it. `float_window` has always restored it here; this
        // path is the one a key is bound to and did not.
        let maximized = target.maximized_window().map(|window| window.id);
        let toggled = target.focused_window_id();
        // A tile put under a maximize would go off screen, so the maximize goes first.
        if target.focus_is_floating()
            && target.is_maximized()
            && let Some(toggled) = toggled
        {
            target.toggle_maximize();
            target.focus_window(toggled);
        }
        let floats = target.toggle_float();
        let id = target.focused_window_id();
        if let Some(toggled) = toggled {
            self.floats_by_hand.insert(toggled, floats);
        }
        let mut changes = self.retiled(monitor, workspace);
        if let Some(maximized) = maximized
            && !self.workspace(monitor, workspace)?.is_maximized()
        {
            changes.restore.push(maximized);
        }
        changes.merge(self.focus_changes(id));
        self.visibility_delta(&before, &mut changes);
        Ok(changes)
    }

    /// Whether the user tiled this window by hand, which no float rule undoes.
    #[must_use]
    pub fn is_tiled_by_hand(&self, id: WindowId) -> bool {
        self.floats_by_hand.get(&id) == Some(&false)
    }

    /// Whether the user floated this window by hand.
    #[must_use]
    pub fn is_floated_by_hand(&self, id: WindowId) -> bool {
        self.floats_by_hand.get(&id) == Some(&true)
    }

    /// Drops what the user chose for a window that is gone: its handle can be
    /// given to another one.
    pub fn forget_choice(&mut self, id: WindowId) {
        self.floats_by_hand.remove(&id);
    }

    /// Blows the focused container up to fill the workspace, or puts it back.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no focused workspace.
    pub fn toggle_monocle(&mut self) -> Result<Changes> {
        if self.is_paused {
            return Ok(Changes::none());
        }
        let (monitor, workspace) = self.focused_indices()?;
        let before = self.visible_window_ids();
        let target = self.workspace_mut(monitor, workspace)?;
        let was_monocle = target.is_monocle();
        if target.toggle_monocle() == was_monocle {
            // Refused, as `toggle_maximize` is: there is nothing to retile and
            // focus stays where the user put it.
            return Ok(Changes::none());
        }
        let id = target.focused_window_id();
        let mut changes = self.retiled(monitor, workspace);
        changes.merge(self.focus_changes(id));
        self.visibility_delta(&before, &mut changes);
        Ok(changes)
    }

    /// Maximizes the focused window, or restores it.
    ///
    /// Does nothing while monocle mode is on: the two modes both fill the
    /// workspace and are exclusive.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no focused workspace.
    pub fn toggle_maximize(&mut self) -> Result<Changes> {
        if self.is_paused {
            return Ok(Changes::none());
        }
        let (monitor, workspace) = self.focused_indices()?;
        let before = self.visible_window_ids();
        let target = self.workspace_mut(monitor, workspace)?;
        let was_maximized = target.is_maximized();
        let maximized = target.toggle_maximize();
        if maximized == was_maximized {
            // Nothing happened: monocle mode refuses the maximize, and an
            // empty workspace has nothing to maximize. Falling through would
            // tell the daemon to restore a window that was never maximized.
            return Ok(Changes::none());
        }
        let id = target.focused_window_id();

        let mut changes = self.retiled(monitor, workspace);
        if maximized {
            changes.maximize = id;
        } else {
            changes.restore.extend(id);
        }
        changes.merge(self.focus_changes(id));
        self.visibility_delta(&before, &mut changes);
        Ok(changes)
    }

    /// Lets go of the maximize of a window that Windows has at its normal size
    /// again, on whatever workspace it is, and leaves the focus where it is.
    ///
    /// Does nothing when the window is not the maximized one of its workspace.
    ///
    /// # Errors
    ///
    /// Returns an error when the workspace of the window is gone.
    pub fn release_maximize(&mut self, id: WindowId) -> Result<Changes> {
        if self.is_paused {
            return Ok(Changes::none());
        }
        let Some((monitor, workspace)) = self.locate_window(id) else {
            return Ok(Changes::none());
        };
        let before = self.visible_window_ids();
        let target = self.workspace_mut(monitor, workspace)?;
        if target.maximized_window().map(|w| w.id) != Some(id) {
            return Ok(Changes::none());
        }
        let focused = target.focused_window_id();
        target.toggle_maximize();
        // A floating window over the maximize can be the one with the focus.
        if let Some(focused) = focused {
            target.focus_window(focused);
        }
        let mut changes = self.retiled(monitor, workspace);
        self.visibility_delta(&before, &mut changes);
        Ok(changes)
    }

    /// Minimizes the focused window and drops it from the workspace.
    ///
    /// The daemon adds it back when Windows says it was restored.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no focused workspace.
    pub fn minimize_focused_window(&mut self) -> Result<Changes> {
        if self.is_paused {
            return Ok(Changes::none());
        }
        let (monitor, workspace) = self.focused_indices()?;
        let before = self.visible_window_ids();
        let target = self.workspace_mut(monitor, workspace)?;
        let Some(id) = target.focused_window_id() else {
            return Ok(Changes::none());
        };
        let was_maximized = target.is_maximized();
        target.remove_window(id);
        let mut changes = self.retiled(monitor, workspace);
        if was_maximized {
            // The model forgets the window was maximized, but Windows does
            // not: without this the user un-minimizes it and it comes back
            // filling the screen with nothing in the model saying so. The
            // daemon restores before it minimizes, so the order works out.
            changes.restore.push(id);
        }
        changes.minimize.push(id);
        changes.merge(self.focus_changes(self.focused_window_after()));
        // Minimizing the visible window of a stack leaves the one underneath
        // cloaked while it holds the tile, and in monocle mode it blanks the
        // whole workspace. The delta is what brings the replacement back.
        self.visibility_delta(&before, &mut changes);
        Ok(changes)
    }

    /// Asks the daemon to close the focused window.
    ///
    /// The window stays in the model until the daemon reports that it is gone.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no focused workspace.
    pub fn close_focused_window(&mut self) -> Result<Changes> {
        if self.is_paused {
            return Ok(Changes::none());
        }
        let mut changes = Changes::none();
        changes.close = self.focused_workspace()?.focused_window_id();
        Ok(changes)
    }

    // -- layouts ------------------------------------------------------------

    /// Sets the layout of the focused workspace.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no focused workspace.
    pub fn change_layout(&mut self, layout: Layout) -> Result<Changes> {
        if self.is_paused {
            return Ok(Changes::none());
        }
        let (monitor, workspace) = self.focused_indices()?;
        let target = self.workspace_mut(monitor, workspace)?;
        target.layout = layout;
        target.layout_rules.clear();
        Ok(self.retiled(monitor, workspace))
    }

    /// Moves the focused workspace to the next or previous layout.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no focused workspace.
    pub fn cycle_layout(&mut self, direction: CycleDirection) -> Result<Changes> {
        let next = self
            .focused_workspace()?
            .effective_layout()
            .cycle(direction);
        self.change_layout(next)
    }

    /// Mirrors the focused workspace's layout on `axis`.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no focused workspace.
    pub fn flip_layout(&mut self, axis: Axis) -> Result<Changes> {
        if self.is_paused {
            return Ok(Changes::none());
        }
        let (monitor, workspace) = self.focused_indices()?;
        let target = self.workspace_mut(monitor, workspace)?;
        target.layout_flip = target.layout_flip.toggled(axis);
        Ok(self.retiled(monitor, workspace))
    }

    /// Grows or shrinks the focused container along `axis`.
    ///
    /// Tries the container's far edge first and its near edge second, so the
    /// command does something sensible whichever side of the layout the
    /// container happens to sit on. The near edge is only for a container with
    /// no boundary on its far side: a far edge the clamp refuses stays the one
    /// the command works on, so the same number of presses back always lands
    /// on the layout it started from. A resize that the clamps refuse leaves
    /// the layout untouched.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no focused workspace or no container.
    pub fn resize_axis(&mut self, axis: Axis, sizing: Sizing) -> Result<Changes> {
        if self.is_paused {
            return Ok(Changes::none());
        }
        let (monitor, workspace) = self.focused_indices()?;
        if self.focus_outside_the_ring(monitor, workspace) {
            return Ok(Changes::none());
        }
        let delta = sizing.signed(self.resize_delta);
        let Some(work_area) = self.work_area_for(monitor, workspace) else {
            return Err(Error::MonitorNotFound(monitor));
        };
        let workspace_padding = self.default_workspace_padding;
        let container_padding = self.default_container_padding;
        let scale = self.padding_scale(monitor);
        let display = self.display_scale(monitor);

        let target = self.workspace_mut(monitor, workspace)?;
        if target.containers().is_empty() {
            return Err(Error::NoFocusedContainer);
        }
        let idx = target.focused_container_idx();

        target.update_layout_scaled(
            work_area,
            workspace_padding,
            container_padding,
            scale,
            display,
        );
        let original = target.resize_dimension(idx);
        let before = target.latest_tiles().get(idx).copied();
        let relayout = |w: &mut Workspace| {
            w.update_layout_scaled(
                work_area,
                workspace_padding,
                container_padding,
                scale,
                display,
            );
        };
        let reach = work_area.width().max(work_area.height());

        for far_edge in [true, false] {
            let step = (axis, far_edge, delta);
            let start = original.unwrap_or_default();
            if Self::first_moving_step(target, idx, start, step, before, reach, &relayout) {
                // The step is stored the size it was asked for, even when the
                // clamp could only grant part of it. Storing what the boundary
                // really did instead throws the rest of the step away, and
                // then the same number of presses back lands short of where
                // the layout started: leaning on the key drifts. The stored
                // delta still cannot run away, because a press that moves
                // nothing at all is not stored at all, so it stays within one
                // delta of what the clamp allows.
                return Ok(Changes::none().retile(monitor, workspace));
            }

            // Nothing moved. Either this edge is no boundary at all and the
            // container sits at that side of the layout, or the clamp refuses
            // this direction. Pushing the other way tells the two apart, and
            // only the first is worth falling back to the near edge for: a
            // container grown from both sides cannot be shrunk back by the
            // same number of presses, because every one of them comes off
            // whichever edge is tried first.
            let probe = Self::nudged(original.unwrap_or_default(), axis, far_edge, -delta);
            target.set_resize_dimension(idx, Some(probe));
            target.update_layout_scaled(
                work_area,
                workspace_padding,
                container_padding,
                scale,
                display,
            );
            if target.latest_tiles().get(idx).copied() != before {
                break;
            }
        }

        target.set_resize_dimension(idx, original);
        target.update_layout_scaled(
            work_area,
            workspace_padding,
            container_padding,
            scale,
            display,
        );
        Ok(Changes::none())
    }

    /// Grows or shrinks the focused container by moving the edge it names.
    ///
    /// [`State::resize_axis`] picks the edge itself, which is the right thing
    /// on a layout where only one of the two is a boundary. This one moves the
    /// edge it was given and nothing else, so a binding per edge does what the
    /// key it sits under looks like it does. A resize that the clamps refuse
    /// leaves the layout untouched, exactly as on the axis command.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no focused workspace or no container.
    pub fn resize_edge(&mut self, direction: Direction, sizing: Sizing) -> Result<Changes> {
        if self.is_paused {
            return Ok(Changes::none());
        }
        let (monitor, workspace) = self.focused_indices()?;
        if self.focus_outside_the_ring(monitor, workspace) {
            return Ok(Changes::none());
        }
        let delta = sizing.signed(self.resize_delta);
        let Some(work_area) = self.work_area_for(monitor, workspace) else {
            return Err(Error::MonitorNotFound(monitor));
        };
        let workspace_padding = self.default_workspace_padding;
        let container_padding = self.default_container_padding;
        let scale = self.padding_scale(monitor);
        let display = self.display_scale(monitor);

        let target = self.workspace_mut(monitor, workspace)?;
        if target.containers().is_empty() {
            return Err(Error::NoFocusedContainer);
        }
        let idx = target.focused_container_idx();

        target.update_layout_scaled(
            work_area,
            workspace_padding,
            container_padding,
            scale,
            display,
        );
        let original = target.resize_dimension(idx);
        let before = target.latest_tiles().get(idx).copied();
        let relayout = |w: &mut Workspace| {
            w.update_layout_scaled(
                work_area,
                workspace_padding,
                container_padding,
                scale,
                display,
            );
        };
        let reach = work_area.width().max(work_area.height());

        // Right and down are the far edges of their axis; left and up are the
        // near ones, which `nudged` already counts the other way round so that
        // `increase` always grows the container.
        let (axis, far_edge) = match direction {
            Direction::Left => (Axis::Horizontal, false),
            Direction::Right => (Axis::Horizontal, true),
            Direction::Up => (Axis::Vertical, false),
            Direction::Down => (Axis::Vertical, true),
        };

        // The edge chosen above is in model space, and the layout is mirrored
        // afterwards. Everything else in the model is screen relative: focus
        // and move in a direction read the post-flip rectangles, so on a
        // flipped workspace `resize-edge right` grew the container on its
        // screen-left side and the two bindings were effectively swapped.
        let far_edge = far_edge
            != match axis {
                Axis::Horizontal => target.layout_flip.horizontal,
                Axis::Vertical => target.layout_flip.vertical,
            };
        let step = (axis, far_edge, delta);
        let start = original.unwrap_or_default();
        if Self::first_moving_step(target, idx, start, step, before, reach, &relayout) {
            // Stored as asked for rather than as granted, for the reason
            // `resize_axis` spells out: anything else drifts under a held key.
            return Ok(Changes::none().retile(monitor, workspace));
        }

        // That edge is no boundary, or the clamp refused. Either way there is
        // no second edge to fall back to: this command was given one.
        target.set_resize_dimension(idx, original);
        target.update_layout_scaled(
            work_area,
            workspace_padding,
            container_padding,
            scale,
            display,
        );
        Ok(Changes::none())
    }

    /// Steps the stored delta of one edge `delta` at a time from `start`
    /// until the container's tile moves, and leaves the first such delta
    /// stored. `false`, with nothing useful stored, when no step moves it.
    ///
    /// One step is all it takes while the stored delta is within a step of
    /// what the clamps grant, which is where pressing a resize key keeps it.
    /// A window's minimum that arrives later can clamp the tile far short of
    /// what was stored, though, and a single step back from there still lands
    /// inside the clamp: the key went dead, with nothing logged, until the
    /// minimum went away. So it keeps stepping, never further than `reach`,
    /// the longest side of the area, past where it started.
    fn first_moving_step(
        target: &mut Workspace,
        idx: usize,
        start: crate::geometry::Rect,
        (axis, far_edge, delta): (Axis, bool, i32),
        before: Option<crate::geometry::Rect>,
        reach: i32,
        relayout: &dyn Fn(&mut Workspace),
    ) -> bool {
        let stored = if far_edge {
            start.end(axis)
        } else {
            start.start(axis)
        };
        let steps = (i64::from(stored).abs() + i64::from(reach.max(0)))
            / i64::from(delta.unsigned_abs().max(1))
            + 1;
        for step in 1..=steps.clamp(1, 1000) as i32 {
            let next = Self::nudged(start, axis, far_edge, delta.saturating_mul(step));
            target.set_resize_dimension(idx, Some(next));
            relayout(target);
            if target.latest_tiles().get(idx).copied() != before {
                return true;
            }
        }
        false
    }

    /// One resize delta with `by` pixels added to the edge the command is
    /// working on. The near edge counts the other way round, because pulling
    /// it back is what makes the container grow.
    fn nudged(
        mut delta: crate::geometry::Rect,
        axis: Axis,
        far_edge: bool,
        by: i32,
    ) -> crate::geometry::Rect {
        match (axis, far_edge) {
            (Axis::Horizontal, true) => delta.right += by,
            (Axis::Horizontal, false) => delta.left -= by,
            (Axis::Vertical, true) => delta.bottom += by,
            (Axis::Vertical, false) => delta.top -= by,
        }
        delta
    }

    // -- workspaces ---------------------------------------------------------

    /// Focuses a workspace on the focused monitor, creating it if needed.
    ///
    /// # Errors
    ///
    /// Returns [`Error::WorkspaceIndexOutOfRange`] past
    /// [`crate::MAX_WORKSPACES`], or an error when there is no monitor.
    pub fn focus_workspace(&mut self, idx: usize) -> Result<Changes> {
        if self.is_paused {
            return Ok(Changes::none());
        }
        let monitor = self.focused_monitor_idx();
        self.check_workspace_idx_on(monitor, idx)?;
        let before = self.visible_window_ids();

        let target = self.focused_monitor_mut()?;
        target.ensure_workspaces(idx + 1);
        target.focus_workspace(idx);

        let mut changes = self.retiled(monitor, idx);
        self.visibility_delta(&before, &mut changes);
        changes.merge(self.focus_changes(self.focused_window_after()));
        Ok(changes)
    }

    /// Goes back to the workspace that was focused before this one.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no monitor.
    pub fn focus_last_workspace(&mut self) -> Result<Changes> {
        if self.is_paused {
            return Ok(Changes::none());
        }
        let Some(last) = self.focused_monitor()?.last_focused_workspace else {
            return Ok(Changes::none());
        };
        self.focus_workspace(last)
    }

    /// Focuses the next or previous workspace on the focused monitor.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no monitor.
    pub fn cycle_workspace(&mut self, direction: CycleDirection) -> Result<Changes> {
        if self.is_paused {
            return Ok(Changes::none());
        }
        let monitor = self.focused_monitor()?;
        let Some(idx) = direction.step(monitor.focused_workspace_idx(), monitor.workspaces().len())
        else {
            return Ok(Changes::none());
        };
        self.focus_workspace(idx)
    }

    /// Moves the focused container to another workspace on the same monitor.
    ///
    /// # Errors
    ///
    /// Returns [`Error::WorkspaceIndexOutOfRange`] past
    /// [`crate::MAX_WORKSPACES`], or an error when there is no workspace.
    pub fn move_to_workspace(&mut self, idx: usize, follow: bool) -> Result<Changes> {
        if self.is_paused {
            return Ok(Changes::none());
        }
        let monitor = self.focused_monitor_idx();
        self.check_workspace_idx_on(monitor, idx)?;
        self.focused_monitor_mut()?.ensure_workspaces(idx + 1);
        self.move_focused_container(monitor, idx, follow)
    }

    /// Where the workspace with this name is, searching every monitor.
    ///
    /// The search starts at the focused monitor so that a name used on more
    /// than one screen resolves to the one in front of you, which is the one
    /// you meant. Names are compared case insensitively: a name is typed at a
    /// keyboard, not parsed.
    #[must_use]
    pub fn named_workspace(&self, name: &str) -> Option<(usize, usize)> {
        let count = self.monitors().len();
        let first = self.focused_monitor_idx();
        (0..count)
            .map(|step| (first + step) % count)
            .find_map(|monitor| {
                let idx = self.monitors().get(monitor)?.workspaces().position(|w| {
                    w.name
                        .as_deref()
                        .is_some_and(|n| n.eq_ignore_ascii_case(name))
                })?;
                Some((monitor, idx))
            })
    }

    /// Focuses the workspace with this name, wherever it is.
    ///
    /// # Errors
    ///
    /// Returns [`Error::WorkspaceNameNotFound`] when no workspace carries it.
    pub fn focus_named_workspace(&mut self, name: &str) -> Result<Changes> {
        if self.is_paused {
            return Ok(Changes::none());
        }
        let (monitor, workspace) = self
            .named_workspace(name)
            .ok_or_else(|| Error::WorkspaceNameNotFound(name.to_string()))?;
        let mut changes = self.focus_monitor(monitor)?;
        changes.merge(self.focus_workspace(workspace)?);
        Ok(changes)
    }

    /// Moves the focused container to the workspace with this name.
    ///
    /// # Errors
    ///
    /// Returns [`Error::WorkspaceNameNotFound`] when no workspace carries it.
    pub fn move_to_named_workspace(&mut self, name: &str, follow: bool) -> Result<Changes> {
        if self.is_paused {
            return Ok(Changes::none());
        }
        let (monitor, workspace) = self
            .named_workspace(name)
            .ok_or_else(|| Error::WorkspaceNameNotFound(name.to_string()))?;
        self.move_focused_container(monitor, workspace, follow)
    }

    // -- monitors -----------------------------------------------------------

    /// Focuses another monitor.
    ///
    /// # Errors
    ///
    /// Returns [`Error::MonitorNotFound`] for an index that does not exist.
    pub fn focus_monitor(&mut self, idx: usize) -> Result<Changes> {
        if self.is_paused {
            return Ok(Changes::none());
        }
        if idx >= self.monitors().len() {
            return Err(Error::MonitorNotFound(idx));
        }
        let previous = self.focused_monitor_idx();
        self.monitors_mut().focus(idx);
        let mut changes = self.focus_changes(self.focused_window_after());
        changes.focused_monitor_changed = previous != idx;
        Ok(changes)
    }

    /// Focuses the next or previous monitor.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no monitor.
    pub fn cycle_monitor(&mut self, direction: CycleDirection) -> Result<Changes> {
        if self.is_paused {
            return Ok(Changes::none());
        }
        let Some(idx) = direction.step(self.focused_monitor_idx(), self.monitors().len()) else {
            return Ok(Changes::none());
        };
        self.focus_monitor(idx)
    }

    /// Moves the focused container to the focused workspace of another monitor.
    ///
    /// # Errors
    ///
    /// Returns [`Error::MonitorNotFound`] for an index that does not exist.
    pub fn move_to_monitor(&mut self, idx: usize, follow: bool) -> Result<Changes> {
        if self.is_paused {
            return Ok(Changes::none());
        }
        let workspace = self
            .monitors()
            .get(idx)
            .ok_or(Error::MonitorNotFound(idx))?
            .focused_workspace_idx();
        self.move_focused_container(idx, workspace, follow)
    }

    /// Moves the focused container to any workspace on any monitor.
    ///
    /// Honours [`State::cross_monitor_move_behaviour`] when the destination is
    /// on another monitor: `Swap` trades places with whatever is focused at the
    /// destination, `Insert` slots the container in next to it. A move to
    /// another workspace of the same monitor never swaps, whatever the setting
    /// says, because the setting is about monitor edges.
    ///
    /// Does nothing when the focused window is outside the container ring; see
    /// `focus_outside_the_ring`. A swap also does nothing when the destination
    /// is maximized or monocled, because the tile it would trade with is hidden.
    ///
    /// # Errors
    ///
    /// Returns an error when either end does not exist.
    pub fn move_focused_container(
        &mut self,
        to_monitor: usize,
        to_workspace: usize,
        follow: bool,
    ) -> Result<Changes> {
        self.move_container_to(to_monitor, to_workspace, follow, None)
    }

    /// The body of [`State::move_focused_container`].
    ///
    /// `entering_from` is the direction the container is travelling in when the
    /// move came from [`State::move_direction`] crossing a monitor edge. It
    /// decides which end of the destination ring an inserted container joins:
    /// a container travelling right or down enters through the near edge of
    /// the next monitor and goes to the front, one travelling left or up
    /// enters through the far edge and goes to the back. Without a direction
    /// the container lands next to whatever is focused at the destination.
    fn move_container_to(
        &mut self,
        to_monitor: usize,
        to_workspace: usize,
        follow: bool,
        entering_from: Option<Direction>,
    ) -> Result<Changes> {
        if self.is_paused {
            return Ok(Changes::none());
        }
        let (from_monitor, from_workspace) = self.focused_indices()?;
        if (from_monitor, from_workspace) == (to_monitor, to_workspace) {
            return Ok(Changes::none());
        }
        if self.focus_outside_the_ring(from_monitor, from_workspace) {
            return Ok(Changes::none());
        }
        // Make sure the destination exists before anything is taken apart.
        let destination = self.workspace(to_monitor, to_workspace)?;
        let swapping =
            self.cross_monitor_move_behaviour == MoveBehaviour::Swap && to_monitor != from_monitor;
        // A swap trades with the ring's focused tile, which a maximize or a monocle hides.
        if swapping && (destination.is_maximized() || destination.is_monocle()) {
            return Ok(Changes::none());
        }

        let before = self.visible_window_ids();
        let source = self.workspace_mut(from_monitor, from_workspace)?;
        let source_idx = source.focused_container_idx();
        let Some(container) = source.remove_focused_container() else {
            return Ok(Changes::none());
        };
        let moved: Vec<WindowId> = container.window_ids().collect();

        // The slot the container is going into has to be read before the
        // container that may be swapped out of it is removed, or the moved
        // container lands one place short of where it should.
        let destination = self.workspace_mut(to_monitor, to_workspace)?;
        let at = match entering_from {
            Some(direction) if !swapping => {
                if direction.is_forward() {
                    0
                } else {
                    destination.containers().len()
                }
            }
            _ => destination.focused_container_idx(),
        };

        let swap_back = if swapping {
            self.workspace_mut(to_monitor, to_workspace)?
                .remove_focused_container()
        } else {
            None
        };

        let destination = self.workspace_mut(to_monitor, to_workspace)?;
        destination.insert_container(at, container);

        if let Some(container) = swap_back {
            self.workspace_mut(from_monitor, from_workspace)?
                .insert_container(source_idx, container);
        }

        let mut changes = self.retiled(from_monitor, from_workspace);
        changes.merge(self.retiled(to_monitor, to_workspace));

        if follow {
            self.monitors_mut().focus(to_monitor);
            if let Some(target) = self.monitors_mut().get_mut(to_monitor) {
                target.focus_workspace(to_workspace);
            }
            // A maximize or monocle there hides the moved window, and the keys go to the one in front.
            changes.merge(self.focus_changes(self.focused_window_after()));
            changes.focused_monitor_changed = from_monitor != to_monitor;
        } else {
            changes.merge(self.focus_changes(self.focused_window_after()));
            changes.sent_away = moved;
        }

        self.visibility_delta(&before, &mut changes);
        Ok(changes)
    }

    // -- window lifecycle ---------------------------------------------------

    /// Adds a new window to the focused workspace, obeying the rules.
    ///
    /// Returns an empty change set for a window an ignore rule matches. The
    /// daemon routes a window to a specific workspace with
    /// [`State::add_window_to`] instead.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no focused workspace.
    pub fn add_window(&mut self, window: Window) -> Result<Changes> {
        let (monitor, workspace) = self.focused_indices()?;
        self.add_window_to(monitor, workspace, window)
    }

    /// Adds a new window to a specific workspace, obeying the rules.
    ///
    /// # Errors
    ///
    /// Returns an error when the workspace does not exist.
    pub fn add_window_to(
        &mut self,
        monitor: usize,
        workspace: usize,
        window: Window,
    ) -> Result<Changes> {
        let decision = self.rules.decide(&window.info());
        if decision == RuleDecision::Ignore {
            return Ok(Changes::none());
        }
        if self.is_paused {
            // Nothing may move while the manager is paused, but a window that
            // is forgotten here would never be tiled at all, so it waits.
            if !self.is_managed(window.id)
                && !self.pending_windows.iter().any(|w| w.id == window.id)
            {
                self.pending_windows.push(window);
            }
            return Ok(Changes::none());
        }
        if self.is_managed(window.id) {
            return self.focus_window(window.id);
        }

        let before = self.visible_window_ids();
        let stack_it = self.window_container_behaviour == WindowContainerBehaviour::Append;
        let float_override = self.float_override;
        let by_hand = self.floats_by_hand.get(&window.id).copied();
        let in_view = self
            .monitors()
            .get(monitor)
            .is_some_and(|m| m.focused_workspace_idx() == workspace);

        let target = self.workspace_mut(monitor, workspace)?;
        let id = window.id;
        let floats = by_hand
            .unwrap_or(decision == RuleDecision::Float || float_override || target.float_override);
        // A window opened on the workspace in front of the user has to be seen.
        // With a window maximized there it would go into the layout underneath
        // and be taken off screen the moment it appeared, which looks exactly
        // like the application failing to start. So the maximize is released
        // first. A floating window needs none of this: it sits above anyway.
        let mut released = None;
        if in_view && !floats && target.is_maximized() {
            released = target.maximized_window().map(|w| w.id);
            target.toggle_maximize();
        }
        if floats {
            target.add_floating_window(window);
        } else if stack_it && target.focused_container().is_some() {
            if let Some(container) = target.focused_container_mut() {
                container.add_window(window);
            }
            // A floating window that had the focus gives it up, unless a monocle hides the new one.
            if !target.is_monocle() {
                target.focus_window(id);
            }
        } else {
            let at = if target.containers().is_empty() {
                0
            } else {
                target.focused_container_idx() + 1
            };
            // As for a stacked one: a monocle hides the new window, so a floating focus stays.
            let kept = target
                .focused_window_id()
                .filter(|_| target.is_monocle() && target.focus_is_floating());
            target.insert_window(at, window);
            if let Some(kept) = kept {
                target.focus_window(kept);
            }
        }

        let mut changes = self.retiled(monitor, workspace);
        changes.restore.extend(released);
        // A window that opens on a workspace nobody is looking at, or behind a
        // monocle, has to be taken off screen: it is on screen right now
        // because Windows just created it, and it is not in `before`, so the
        // visibility delta alone would leave it there. It does not get the
        // foreground either, for the same reason.
        if self.visible_window_ids().contains(&id) {
            changes.merge(self.focus_changes(Some(id)));
        } else {
            changes.hide.push(id);
        }
        self.visibility_delta(&before, &mut changes);
        Ok(changes)
    }

    /// Drops a window that is gone from wherever it was.
    ///
    /// Works while paused, because a destroyed window must never stay in the
    /// model.
    ///
    /// # Errors
    ///
    /// Returns [`Error::WindowNotFound`] when the window was not managed.
    pub fn remove_window(&mut self, id: WindowId) -> Result<Changes> {
        if let Some(idx) = self.pending_windows.iter().position(|w| w.id == id) {
            self.pending_windows.remove(idx);
            return Ok(Changes::none());
        }
        let (monitor, workspace) = self.locate_window(id).ok_or(Error::WindowNotFound(id))?;
        let before = self.visible_window_ids();
        self.workspace_mut(monitor, workspace)?.remove_window(id);

        if self.is_paused {
            return Ok(Changes::none());
        }

        let mut changes = self.retiled(monitor, workspace);
        if (monitor, workspace) == self.focused_indices()? {
            changes.merge(self.focus_changes(self.focused_window_after()));
        }
        self.visibility_delta(&before, &mut changes);
        // The window that was just removed is not a window to take off screen.
        // `visibility_delta` finds it on screen before and absent after, which
        // is exactly the shape of a window that moved to an inactive workspace,
        // and it cannot tell the two apart. Left in, it cloaked every window
        // the daemon let go of: an elevated window Mochi had just admitted it
        // could not move vanished from the desktop instead of being left alone,
        // and `mochic unmanage` hid the very window it was asked to release.
        changes.hide.retain(|hidden| *hidden != id);
        Ok(changes)
    }

    /// Moves a managed window into the floating list of its workspace.
    ///
    /// # Errors
    ///
    /// Returns [`Error::WindowNotFound`] when the window is not managed.
    pub fn float_window(&mut self, id: WindowId) -> Result<Changes> {
        if self.is_paused {
            return Ok(Changes::none());
        }
        let (monitor, workspace) = self.locate_window(id).ok_or(Error::WindowNotFound(id))?;
        let before = self.visible_window_ids();
        let was_maximized = self
            .workspace(monitor, workspace)?
            .maximized_window()
            .is_some_and(|window| window.id == id);
        let target = self.workspace_mut(monitor, workspace)?;
        let had_focus = target.focused_window_id();
        if !target.float_window(id) {
            return Ok(Changes::none());
        }
        // A rule floats windows in the background too, and the keys stay with the one in use.
        if let Some(other) = had_focus.filter(|other| *other != id) {
            target.focus_window(other);
        }
        let mut changes = self.retiled(monitor, workspace);
        if was_maximized {
            // Floating drops the maximized state from the model; the real
            // window stays SW_SHOWMAXIMIZED unless it is restored here, and a
            // maximized window ignores the rectangle the layout gives it.
            changes.restore.push(id);
        }
        self.visibility_delta(&before, &mut changes);
        Ok(changes)
    }

    /// Files a floating window under the workspace in view on another monitor.
    ///
    /// For a window that already went there by itself: it keeps its place and
    /// size, so nothing has to be moved or laid out. With `focus` the model's
    /// focus goes with it, without it every focus stays where it was.
    ///
    /// Returns false when there was nothing to do: paused, not floating, or on
    /// that monitor already.
    ///
    /// # Errors
    ///
    /// Returns an error when the window is not managed or the monitor does not
    /// exist.
    pub fn refile_floating(&mut self, id: WindowId, to: usize, focus: bool) -> Result<bool> {
        let (from, workspace) = self.locate_window(id).ok_or(Error::WindowNotFound(id))?;
        let target = self
            .monitors()
            .get(to)
            .ok_or(Error::MonitorNotFound(to))?
            .focused_workspace_idx();
        let floats = self
            .workspace(from, workspace)?
            .floating_windows()
            .position(|window| window.id == id)
            .is_some();
        if self.is_paused || from == to || !floats {
            return Ok(false);
        }
        self.workspace(to, target)?;
        let Some(window) = self.workspace_mut(from, workspace)?.remove_window(id) else {
            return Ok(false);
        };
        self.float_on(to, target, window, focus)?;
        Ok(true)
    }

    /// Adds a window to the floating ones of a workspace. Without `focus`
    /// every focus stays where it was.
    fn float_on(&mut self, to: usize, target: usize, window: Window, focus: bool) -> Result<()> {
        let destination = self.workspace_mut(to, target)?;
        if focus {
            destination.add_floating_window(window);
            self.monitors_mut().focus(to);
        } else if destination.focused_window_id().is_none() {
            // Alone there, it is what the keys find when they go to that screen.
            destination.add_floating_window(window);
        } else {
            destination.floating_windows_mut().push(window);
        }
        Ok(())
    }

    /// Files a tile that covers another monitor under the workspace in view
    /// there. It floats, so the tiles there keep their places.
    ///
    /// Returns where it stood, for [`State::return_tile`], or `None` when it
    /// had no tile. `away` are the places of tiles lent before: while nothing
    /// else changed they know the row, and its sizes, from before any left.
    ///
    /// # Errors
    ///
    /// Returns an error when the window is not managed or the monitor does not
    /// exist.
    pub fn lend_tile<'a>(
        &mut self,
        id: WindowId,
        to: usize,
        focus: bool,
        away: impl Iterator<Item = &'a TilePlace>,
    ) -> Result<(Changes, Option<TilePlace>)> {
        let (from, workspace) = self.locate_window(id).ok_or(Error::WindowNotFound(id))?;
        let target = self
            .monitors()
            .get(to)
            .ok_or(Error::MonitorNotFound(to))?
            .focused_workspace_idx();
        if self.is_paused || from == to {
            return Ok((Changes::none(), None));
        }
        self.workspace(to, target)?;
        let before = self.visible_window_ids();
        let source = self.workspace_mut(from, workspace)?;
        // Both modes take it out of its tile, and end with it.
        let maximized = source.maximized_window().is_some_and(|w| w.id == id);
        if maximized {
            source.toggle_maximize();
        } else if source.monocle_container().is_some_and(|c| c.contains(id)) {
            source.toggle_monocle();
        }
        let place = source.container_idx_for_window(id).map(|_| {
            let known = |place: &&TilePlace| {
                place.workspace == workspace
                    && place.row.iter().flatten().any(|other| *other == id)
                    && place.still_fits(source)
            };
            away.filter(known)
                .max_by_key(|place| place.row.iter().flatten().count())
                .cloned()
                .unwrap_or_else(|| TilePlace::on(source, workspace))
        });
        let Some(window) = source.remove_window(id) else {
            return Ok((Changes::none(), None));
        };
        self.float_on(to, target, window, focus)?;
        let mut changes = self.retiled(from, workspace);
        if maximized {
            changes.restore.push(id);
        }
        self.visibility_delta(&before, &mut changes);
        Ok((changes, place))
    }

    /// Makes a window a tile of the workspace in view on a monitor: in its old
    /// place when that is known and in view, at the end otherwise.
    ///
    /// With `focus` it has the keyboard, so a monocle or a maximize there ends
    /// rather than hiding it.
    ///
    /// # Errors
    ///
    /// Returns an error when the window is not managed or the monitor does not
    /// exist.
    pub fn return_tile(
        &mut self,
        id: WindowId,
        to: usize,
        place: Option<&TilePlace>,
        focus: bool,
    ) -> Result<Changes> {
        let (from, workspace) = self.locate_window(id).ok_or(Error::WindowNotFound(id))?;
        let target = self
            .monitors()
            .get(to)
            .ok_or(Error::MonitorNotFound(to))?
            .focused_workspace_idx();
        if self.is_paused {
            return Ok(Changes::none());
        }
        self.workspace(to, target)?;
        let before = self.visible_window_ids();
        let Some(window) = self.workspace_mut(from, workspace)?.remove_window(id) else {
            return Ok(Changes::none());
        };
        let destination = self.workspace_mut(to, target)?;
        let mut released = None;
        if focus {
            if destination.is_maximized() {
                released = destination.maximized_window().map(|w| w.id);
                destination.toggle_maximize();
            } else if destination.is_monocle() {
                destination.toggle_monocle();
            }
        }
        let focused = destination.focused_window_id();
        match place.filter(|place| place.workspace == target) {
            Some(place) => place.put_back(destination, window),
            None => {
                destination.add_window(window);
            }
        }
        if focus {
            destination.focus_window(id);
            self.monitors_mut().focus(to);
        } else if let Some(focused) = focused {
            destination.focus_window(focused);
        }
        self.refresh(from, workspace);
        let mut changes = self.retiled(to, target).retile(from, workspace);
        changes.restore.extend(released);
        self.visibility_delta(&before, &mut changes);
        Ok(changes)
    }

    /// Drops a tiled window at a point on the virtual desktop.
    ///
    /// This is the model half of drag and drop: the daemon notices the user
    /// let go of a managed window, hands the cursor position over, and applies
    /// the returned [`Changes`]. The retile in them is what snaps the dragged
    /// window back into a tile, so a drop that lands nowhere useful still
    /// returns one.
    ///
    /// - Dropped on another container of the same monitor, the two containers
    ///   swap places, deltas and all, and the dragged one keeps the focus.
    /// - Dropped on its own tile, or on nothing at all, only the retile comes
    ///   back and the window snaps home.
    /// - Dropped on another monitor, the container moves to the focused
    ///   workspace of that monitor and is inserted at the container it landed
    ///   on, or appended when it landed on free space. The destination monitor
    ///   and its new container take the focus, since that is where the cursor
    ///   now is.
    /// - A floating window is left where the user dropped it: nothing moves
    ///   and the change set is empty.
    ///
    /// # Errors
    ///
    /// Returns [`Error::WindowNotFound`] when the window is not managed.
    pub fn swap_window_at_point(&mut self, window: WindowId, x: i32, y: i32) -> Result<Changes> {
        if self.is_paused {
            return Ok(Changes::none());
        }
        let (from_monitor, from_workspace) = self
            .locate_window(window)
            .ok_or(Error::WindowNotFound(window))?;
        let Some(from_container) = self
            .workspace(from_monitor, from_workspace)?
            .container_idx_for_window(window)
        else {
            // A floating window was never in a tile, so there is nothing to
            // swap it with and nothing to snap it back to.
            return Ok(Changes::none());
        };

        let snap_back = self.retiled(from_monitor, from_workspace);
        let Some(to_monitor) = self.monitor_idx_at(x, y) else {
            return Ok(snap_back);
        };
        let hit = self.container_at_point(to_monitor, x, y);

        if to_monitor == from_monitor {
            // Only a drop on the workspace the window is on can swap: the
            // hit test ran against the focused workspace of this monitor.
            let focused_workspace = self
                .monitors()
                .get(to_monitor)
                .map_or(from_workspace, |m| m.focused_workspace_idx());
            let (Some(target), true) = (hit, focused_workspace == from_workspace) else {
                return Ok(snap_back);
            };
            if target == from_container {
                return Ok(snap_back);
            }
            let workspace = self.workspace_mut(from_monitor, from_workspace)?;
            workspace.focus_container(from_container);
            if !workspace.swap_focused_container(target) {
                return Ok(snap_back);
            }
            return Ok(self.retiled(from_monitor, from_workspace));
        }

        let to_workspace = self
            .monitors()
            .get(to_monitor)
            .ok_or(Error::MonitorNotFound(to_monitor))?
            .focused_workspace_idx();

        let before = self.visible_window_ids();
        let source = self.workspace_mut(from_monitor, from_workspace)?;
        source.focus_container(from_container);
        let Some(container) = source.remove_focused_container() else {
            return Ok(snap_back);
        };

        let destination = self.workspace_mut(to_monitor, to_workspace)?;
        let at = hit
            .unwrap_or(usize::MAX)
            .min(destination.containers().len());
        destination.insert_container(at, container);

        let mut changes = self.retiled(from_monitor, from_workspace);
        changes.merge(self.retiled(to_monitor, to_workspace));
        self.monitors_mut().focus(to_monitor);
        changes.focused_monitor_changed = true;
        self.visibility_delta(&before, &mut changes);
        Ok(changes)
    }

    /// The container the focused window sits in, as a value the daemon can
    /// hand to a stackbar.
    #[must_use]
    pub fn focused_container(&self) -> Option<&Container> {
        // Monocle takes its container out of the ring, so the ring's focused
        // one is another window's.
        let workspace = self.focused_workspace().ok()?;
        workspace
            .monocle_container()
            .or_else(|| workspace.focused_container())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::Rect;
    use crate::layout::Flip;
    use crate::model::HidingBehaviour;
    use crate::model::Monitor;
    use crate::rules::{ApplicationIdentifier, MatchingRule, MatchingStrategy};

    const MAIN: Rect = Rect::new(0, 0, 1920, 1080);
    const SIDE: Rect = Rect::new(1920, 0, 3000, 1920);

    fn state() -> State {
        let mut state = State::new();
        state.default_workspace_padding = 0;
        state.default_container_padding = 0;
        let mut main = Monitor::new(1, MAIN, MAIN).with_name("DISPLAY1");
        main.ensure_workspaces(9);
        let mut side = Monitor::new(2, SIDE, SIDE).with_name("DISPLAY2");
        side.ensure_workspaces(9);
        state.add_monitor(main);
        state.add_monitor(side);
        state
    }

    fn with_windows(count: usize) -> State {
        let mut state = state();
        for id in 1..=count {
            state.add_window(Window::new(id as isize)).unwrap();
        }
        state
    }

    fn focused(state: &State) -> Option<WindowId> {
        state.focused_window_id()
    }

    // -- adding and removing ------------------------------------------------

    #[test]
    fn adding_windows_tiles_them_and_focuses_the_newest() {
        let state = with_windows(3);
        let workspace = state.workspace(0, 0).unwrap();
        assert_eq!(workspace.containers().len(), 3);
        assert_eq!(focused(&state), Some(WindowId(3)));
        assert_eq!(workspace.latest_layout().len(), 3);
        assert_eq!(workspace.latest_layout()[0], Rect::new(0, 0, 960, 1080));
    }

    #[test]
    fn a_new_window_lands_next_to_the_focused_one() {
        let mut state = with_windows(3);
        state.focus_window(WindowId(1)).unwrap();
        state.add_window(Window::new(9)).unwrap();
        let ids: Vec<_> = state
            .workspace(0, 0)
            .unwrap()
            .containers()
            .iter()
            .filter_map(crate::model::Container::focused_window_id)
            .collect();
        assert_eq!(
            ids,
            vec![WindowId(1), WindowId(9), WindowId(2), WindowId(3)]
        );
    }

    #[test]
    fn an_ignored_window_is_never_added() {
        let mut state = state();
        state.rules.ignore_rules.push(MatchingRule::simple(
            ApplicationIdentifier::Exe,
            "bar.exe",
            MatchingStrategy::Equals,
        ));
        let changes = state
            .add_window(Window::new(1).with_exe("bar.exe"))
            .unwrap();
        assert!(changes.is_empty());
        assert!(!state.is_managed(WindowId(1)));
    }

    #[test]
    fn a_floating_rule_puts_the_window_in_the_floating_list() {
        let mut state = state();
        state.rules.floating_applications.push(MatchingRule::simple(
            ApplicationIdentifier::Exe,
            "Calculator.exe",
            MatchingStrategy::Equals,
        ));
        state
            .add_window(Window::new(1).with_exe("Calculator.exe"))
            .unwrap();
        let workspace = state.workspace(0, 0).unwrap();
        assert!(workspace.containers().is_empty());
        assert_eq!(workspace.floating_windows().len(), 1);
        assert_eq!(focused(&state), Some(WindowId(1)));
    }

    #[test]
    fn float_override_floats_everything() {
        let mut state = state();
        state.float_override = true;
        state.add_window(Window::new(1)).unwrap();
        assert_eq!(state.workspace(0, 0).unwrap().floating_windows().len(), 1);
    }

    #[test]
    fn a_workspace_float_override_floats_what_opens_there() {
        let mut state = state();
        state.workspace_mut(0, 0).unwrap().float_override = true;
        state.add_window(Window::new(1)).unwrap();
        assert_eq!(state.workspace(0, 0).unwrap().floating_windows().len(), 1);
    }

    #[test]
    fn append_behaviour_stacks_new_windows() {
        let mut state = state();
        state.window_container_behaviour = WindowContainerBehaviour::Append;
        state.add_window(Window::new(1)).unwrap();
        state.add_window(Window::new(2)).unwrap();
        let workspace = state.workspace(0, 0).unwrap();
        assert_eq!(workspace.containers().len(), 1);
        assert_eq!(workspace.containers().get(0).unwrap().len(), 2);
        assert_eq!(focused(&state), Some(WindowId(2)));
    }

    #[test]
    fn a_window_stacked_while_a_floating_one_has_focus_takes_the_focus() {
        let mut state = state();
        state.window_container_behaviour = WindowContainerBehaviour::Append;
        state.add_window(Window::new(1)).unwrap();
        state.add_window(Window::new(2)).unwrap();
        state.toggle_float().unwrap();
        let changes = state.add_window(Window::new(3)).unwrap();
        assert_eq!(changes.focus, Some(WindowId(3)));
        assert_eq!(
            focused(&state),
            Some(WindowId(3)),
            "the model agrees with the keyboard"
        );
    }

    #[test]
    fn a_window_stacked_behind_a_monocle_leaves_the_floating_focus_alone() {
        let mut state = with_windows(2);
        state.focus_window(WindowId(1)).unwrap();
        state.toggle_monocle().unwrap();
        state.float_override = true;
        state.add_window(Window::new(4)).unwrap();
        state.float_override = false;
        state.window_container_behaviour = WindowContainerBehaviour::Append;
        let changes = state.add_window(Window::new(3)).unwrap();
        assert!(changes.hide.contains(&WindowId(3)));
        assert_eq!(focused(&state), Some(WindowId(4)));
    }

    #[test]
    fn a_window_tiled_behind_a_monocle_leaves_the_floating_focus_alone() {
        let mut state = with_windows(2);
        state.toggle_monocle().unwrap();
        state.float_override = true;
        state.add_window(Window::new(4)).unwrap();
        state.float_override = false;
        let changes = state.add_window(Window::new(3)).unwrap();
        assert!(changes.hide.contains(&WindowId(3)));
        assert_eq!(changes.focus, None, "the keys stay on the floating window");
        assert_eq!(focused(&state), Some(WindowId(4)));
        assert_eq!(
            state.close_focused_window().unwrap().close,
            Some(WindowId(4))
        );
    }

    #[test]
    fn adding_a_window_managed_on_another_workspace_keeps_it_in_one_place() {
        let mut state = with_windows(1);
        state.focus_workspace(1).unwrap();
        state.add_window(Window::new(1)).unwrap();
        assert_eq!(
            state
                .all_window_ids()
                .filter(|id| *id == WindowId(1))
                .count(),
            1
        );
        assert_eq!(focused(&state), Some(WindowId(1)));
    }

    #[test]
    fn a_window_moved_with_follow_takes_the_focus_along() {
        let mut state = with_windows(2);
        let changes = state.move_to_workspace(3, true).unwrap();
        assert_eq!(changes.focus, Some(WindowId(2)));
        assert!(!changes.focused_monitor_changed);
        let changes = state.move_to_monitor(1, true).unwrap();
        assert_eq!(changes.focus, Some(WindowId(2)));
        assert!(changes.focused_monitor_changed);
        assert_eq!(focused(&state), Some(WindowId(2)));
    }

    #[test]
    fn a_window_followed_under_a_maximize_or_monocle_hands_the_keys_to_the_one_in_front() {
        for monocle in [false, true] {
            let mut state = with_windows(1);
            if monocle {
                state.toggle_monocle().unwrap();
            } else {
                state.toggle_maximize().unwrap();
            }
            state.focus_workspace(1).unwrap();
            state.add_window(Window::new(2)).unwrap();
            let changes = state.move_to_workspace(0, true).unwrap();
            assert!(changes.hide.contains(&WindowId(2)), "{changes:?}");
            assert_eq!(focused(&state), Some(WindowId(1)));
            assert_eq!(changes.focus, Some(WindowId(1)), "monocle {monocle}");

            state.cross_monitor_move_behaviour = MoveBehaviour::Insert;
            state.focus_monitor(1).unwrap();
            state.add_window(Window::new(3)).unwrap();
            let changes = state.move_to_monitor(0, true).unwrap();
            assert_eq!(focused(&state), Some(WindowId(1)));
            assert_eq!(changes.focus, Some(WindowId(1)), "monocle {monocle}");
        }
    }

    #[test]
    fn adding_a_window_twice_only_focuses_it() {
        let mut state = with_windows(3);
        state.add_window(Window::new(1)).unwrap();
        assert_eq!(state.workspace(0, 0).unwrap().containers().len(), 3);
        assert_eq!(focused(&state), Some(WindowId(1)));
    }

    #[test]
    fn removing_a_window_retiles_and_moves_the_focus() {
        let mut state = with_windows(3);
        let changes = state.remove_window(WindowId(3)).unwrap();
        assert_eq!(state.workspace(0, 0).unwrap().containers().len(), 2);
        assert!(
            changes
                .retiled
                .contains(&crate::model::WorkspaceRef::new(0, 0))
        );
        assert_eq!(changes.focus, focused(&state));
        assert_eq!(
            state.remove_window(WindowId(99)).unwrap_err(),
            Error::WindowNotFound(WindowId(99))
        );
    }

    #[test]
    fn a_removed_window_is_never_asked_to_be_hidden() {
        // A window that leaves the model is not Mochi's to take off screen.
        // The visibility delta sees it on screen before and absent after and
        // draws the obvious conclusion, which is right for a window that moved
        // to an inactive workspace and badly wrong here: on the real desktop it
        // cloaked every window the daemon let go of, so an elevated Task
        // Manager that Mochi could not move vanished instead of being left
        // alone, and `mochic unmanage` hid the window it was asked to release.
        let mut state = with_windows(3);
        let changes = state.remove_window(WindowId(2)).unwrap();
        assert!(
            !changes.hide.contains(&WindowId(2)),
            "removing a window asked for it to be hidden: {:?}",
            changes.hide
        );
    }

    #[test]
    fn a_window_can_be_added_to_another_workspace() {
        let mut state = state();
        let changes = state.add_window_to(1, 4, Window::new(7)).unwrap();
        assert_eq!(state.locate_window(WindowId(7)), Some((1, 4)));
        assert!(
            changes.hide.contains(&WindowId(7)) || !changes.show.contains(&WindowId(7)),
            "a window added to an unfocused workspace is not shown"
        );
        assert!(state.add_window_to(0, 99, Window::new(8)).is_err());
    }

    // -- focus --------------------------------------------------------------

    #[test]
    fn directional_focus_walks_the_bsp_tree() {
        let mut state = with_windows(3);
        state.focus_window(WindowId(1)).unwrap();

        state.focus_direction(Direction::Right).unwrap();
        assert_eq!(focused(&state), Some(WindowId(2)));

        state.focus_direction(Direction::Down).unwrap();
        assert_eq!(focused(&state), Some(WindowId(3)));

        state.focus_direction(Direction::Left).unwrap();
        assert_eq!(focused(&state), Some(WindowId(1)));
    }

    #[test]
    fn directional_focus_crosses_to_the_next_monitor_at_the_edge() {
        let mut state = with_windows(1);
        state.add_window_to(1, 0, Window::new(50)).unwrap();
        state.focus_window(WindowId(1)).unwrap();

        let changes = state.focus_direction(Direction::Right).unwrap();
        assert_eq!(state.focused_monitor_idx(), 1);
        assert_eq!(focused(&state), Some(WindowId(50)));
        assert!(changes.focused_monitor_changed);

        state.focus_direction(Direction::Left).unwrap();
        assert_eq!(state.focused_monitor_idx(), 0);
    }

    #[test]
    fn directional_focus_at_the_outer_edge_does_nothing() {
        let mut state = with_windows(1);
        assert!(state.focus_direction(Direction::Left).unwrap().is_empty());
        assert!(state.focus_direction(Direction::Up).unwrap().is_empty());
        assert_eq!(focused(&state), Some(WindowId(1)));
    }

    #[test]
    fn cycling_focus_wraps_through_the_containers() {
        let mut state = with_windows(3);
        state.focus_window(WindowId(1)).unwrap();
        state.cycle_focus(CycleDirection::Next).unwrap();
        assert_eq!(focused(&state), Some(WindowId(2)));
        state.cycle_focus(CycleDirection::Previous).unwrap();
        state.cycle_focus(CycleDirection::Previous).unwrap();
        assert_eq!(focused(&state), Some(WindowId(3)), "wrapped round");
    }

    #[test]
    fn cycling_a_stack_swaps_which_window_is_visible() {
        let mut state = with_windows(2);
        state.window_container_behaviour = WindowContainerBehaviour::Append;
        state.add_window(Window::new(3)).unwrap();

        let changes = state.cycle_stack(CycleDirection::Next).unwrap();
        assert_eq!(focused(&state), Some(WindowId(2)));
        assert!(changes.show.contains(&WindowId(2)));
        assert!(changes.hide.contains(&WindowId(3)));
        assert!(
            changes
                .retiled
                .iter()
                .any(|target| target.monitor == 0 && target.workspace == 0),
            "the window coming forward is still on the tile it had before the stack"
        );
    }

    #[test]
    fn focusing_a_window_follows_it_to_its_monitor_and_workspace() {
        let mut state = with_windows(1);
        state.add_window_to(1, 5, Window::new(60)).unwrap();
        let changes = state.focus_window(WindowId(60)).unwrap();
        assert_eq!(state.focused_indices().unwrap(), (1, 5));
        assert_eq!(changes.focus, Some(WindowId(60)));
        assert!(changes.show.contains(&WindowId(60)));
        assert!(state.focus_window(WindowId(99)).is_err());
    }

    #[test]
    fn mouse_follows_focus_reports_where_to_warp() {
        let mut state = with_windows(2);
        state.mouse_follows_focus = true;
        let changes = state.focus_direction(Direction::Left).unwrap();
        assert_eq!(changes.focus, Some(WindowId(1)));
        assert_eq!(changes.warp_mouse_to, Some(Rect::new(0, 0, 960, 1080)));
    }

    // -- moving -------------------------------------------------------------

    #[test]
    fn moving_a_window_swaps_it_with_its_neighbour() {
        let mut state = with_windows(2);
        state.focus_window(WindowId(1)).unwrap();
        state.move_direction(Direction::Right).unwrap();

        let ids: Vec<_> = state
            .workspace(0, 0)
            .unwrap()
            .containers()
            .iter()
            .filter_map(crate::model::Container::focused_window_id)
            .collect();
        assert_eq!(ids, vec![WindowId(2), WindowId(1)]);
        assert_eq!(focused(&state), Some(WindowId(1)), "the focus follows");
    }

    #[test]
    fn moving_past_the_edge_inserts_on_the_next_monitor() {
        let mut state = with_windows(1);
        state.cross_monitor_move_behaviour = MoveBehaviour::Insert;
        state.add_window_to(1, 0, Window::new(50)).unwrap();
        state.focus_window(WindowId(1)).unwrap();

        state.move_direction(Direction::Right).unwrap();
        assert_eq!(state.locate_window(WindowId(1)), Some((1, 0)));
        assert_eq!(state.workspace(0, 0).unwrap().containers().len(), 0);
        assert_eq!(state.workspace(1, 0).unwrap().containers().len(), 2);
        assert_eq!(state.focused_monitor_idx(), 1, "the focus follows");
        assert_eq!(focused(&state), Some(WindowId(1)));
    }

    #[test]
    fn moving_past_the_edge_can_swap_instead() {
        let mut state = with_windows(1);
        state.cross_monitor_move_behaviour = MoveBehaviour::Swap;
        state.add_window_to(1, 0, Window::new(50)).unwrap();
        state.focus_window(WindowId(1)).unwrap();

        state.move_direction(Direction::Right).unwrap();
        assert_eq!(state.locate_window(WindowId(1)), Some((1, 0)));
        assert_eq!(
            state.locate_window(WindowId(50)),
            Some((0, 0)),
            "the other window came back the other way"
        );
    }

    fn with_a_covered_side_monitor(maximize: bool) -> State {
        let mut state = with_windows(1);
        state.cross_monitor_move_behaviour = MoveBehaviour::Swap;
        state.add_window_to(1, 0, Window::new(50)).unwrap();
        state.add_window_to(1, 0, Window::new(51)).unwrap();
        state.focus_window(WindowId(51)).unwrap();
        if maximize {
            state.toggle_maximize().unwrap();
        } else {
            state.toggle_monocle().unwrap();
        }
        state.focus_window(WindowId(1)).unwrap();
        state
    }

    fn assert_nothing_crossed(state: &State, maximize: bool, changes: &Changes) {
        assert!(changes.is_empty(), "{changes:?}");
        assert_eq!(state.locate_window(WindowId(1)), Some((0, 0)));
        assert_eq!(state.locate_window(WindowId(50)), Some((1, 0)));
        assert_eq!(state.locate_window(WindowId(51)), Some((1, 0)));
        let side = state.workspace(1, 0).unwrap();
        if maximize {
            assert_eq!(side.maximized_window().map(|w| w.id), Some(WindowId(51)));
        } else {
            assert_eq!(
                side.monocle_container()
                    .and_then(crate::model::Container::focused_window_id),
                Some(WindowId(51))
            );
        }
        assert_eq!(focused(state), Some(WindowId(1)));
    }

    #[test]
    fn moving_past_the_edge_never_swaps_with_a_tile_a_maximize_or_monocle_hides() {
        for maximize in [true, false] {
            let mut state = with_a_covered_side_monitor(maximize);
            let changes = state.move_direction(Direction::Right).unwrap();
            assert_nothing_crossed(&state, maximize, &changes);
        }
    }

    #[test]
    fn moving_to_a_covered_monitor_never_swaps_with_a_hidden_tile() {
        for maximize in [true, false] {
            let mut state = with_a_covered_side_monitor(maximize);
            let changes = state.move_focused_container(1, 0, true).unwrap();
            assert_nothing_crossed(&state, maximize, &changes);
        }
    }

    #[test]
    fn a_no_op_cross_monitor_behaviour_keeps_the_window_put() {
        let mut state = with_windows(1);
        state.cross_monitor_move_behaviour = MoveBehaviour::NoOp;
        state.add_window_to(1, 0, Window::new(50)).unwrap();
        state.focus_window(WindowId(1)).unwrap();
        assert!(state.move_direction(Direction::Right).unwrap().is_empty());
        assert_eq!(state.locate_window(WindowId(1)), Some((0, 0)));
    }

    #[test]
    fn cycle_move_reorders_the_ring() {
        let mut state = with_windows(3);
        state.focus_window(WindowId(1)).unwrap();
        state.cycle_move(CycleDirection::Next).unwrap();
        let ids: Vec<_> = state
            .workspace(0, 0)
            .unwrap()
            .containers()
            .iter()
            .filter_map(crate::model::Container::focused_window_id)
            .collect();
        assert_eq!(ids, vec![WindowId(2), WindowId(1), WindowId(3)]);
        assert_eq!(focused(&state), Some(WindowId(1)));
    }

    #[test]
    fn promote_moves_the_window_to_the_biggest_tile() {
        let mut state = with_windows(3);
        state.focus_window(WindowId(3)).unwrap();
        state.promote().unwrap();
        assert_eq!(
            state.rect_for_window(WindowId(3)),
            Some(Rect::new(0, 0, 960, 1080))
        );
        assert_eq!(focused(&state), Some(WindowId(3)));
        assert!(state.promote().unwrap().is_empty(), "already promoted");
    }

    #[test]
    fn promote_focus_jumps_to_the_first_container() {
        let mut state = with_windows(3);
        state.focus_window(WindowId(3)).unwrap();
        state.promote_focus().unwrap();
        assert_eq!(focused(&state), Some(WindowId(1)));
        assert!(State::new().promote_focus().is_err());
    }

    // -- stacking -----------------------------------------------------------

    #[test]
    fn stacking_and_unstacking_in_a_direction() {
        let mut state = with_windows(2);
        state.focus_window(WindowId(1)).unwrap();

        let changes = state.stack(Direction::Right).unwrap();
        assert_eq!(state.workspace(0, 0).unwrap().containers().len(), 1);
        assert_eq!(focused(&state), Some(WindowId(1)));
        assert!(changes.hide.contains(&WindowId(2)));

        let changes = state.unstack().unwrap();
        assert_eq!(state.workspace(0, 0).unwrap().containers().len(), 2);
        assert!(changes.show.contains(&WindowId(2)));
    }

    #[test]
    fn up_and_down_move_the_edge_they_name() {
        for flipped in [false, true] {
            for direction in [Direction::Up, Direction::Down] {
                let mut state = with_windows(3);
                state.change_layout(Layout::Rows).unwrap();
                if flipped {
                    state.flip_layout(Axis::Vertical).unwrap();
                }
                state.focus_window(WindowId(2)).unwrap();
                let before = state.rect_for_window(WindowId(2)).unwrap();
                state.resize_edge(direction, Sizing::Increase).unwrap();
                let after = state.rect_for_window(WindowId(2)).unwrap();
                let moved = (before.top - after.top, after.bottom - before.bottom);
                let what = format!("{direction:?}, flipped {flipped}: {before:?} -> {after:?}");
                match direction {
                    Direction::Up => assert!(moved.0 > 0 && moved.1 == 0, "{what}"),
                    _ => assert!(moved.0 == 0 && moved.1 > 0, "{what}"),
                }
            }
        }
    }

    #[test]
    fn resize_edge_moves_the_edge_the_key_points_at_even_when_flipped() {
        let mut state = with_windows(3);
        state.change_layout(Layout::Columns).unwrap();
        state.flip_layout(Axis::Horizontal).unwrap();
        state.focus_window(WindowId(2)).unwrap();

        let idx = state.workspace(0, 0).unwrap().focused_container_idx();
        let before = state.workspace(0, 0).unwrap().latest_layout()[idx];

        state
            .resize_edge(Direction::Right, Sizing::Increase)
            .unwrap();
        let after = state.workspace(0, 0).unwrap().latest_layout()[idx];

        // The edge is chosen in model space and the layout is mirrored after
        // it, so on a flipped workspace this key used to move the container's
        // screen-LEFT boundary: "resize right" and "resize left" were swapped.
        // Everything else in the model is screen relative.
        assert_eq!(
            after.left, before.left,
            "resize-edge right moved the left edge: {before:?} -> {after:?}"
        );
        assert!(
            after.right > before.right,
            "the right edge did not grow: {before:?} -> {after:?}"
        );
    }

    #[test]
    fn floating_a_maximized_window_puts_the_real_window_back_to_its_size() {
        let mut state = with_windows(2);
        state.toggle_maximize().unwrap();
        let id = focused(&state).unwrap();

        let changes = state.toggle_float().unwrap();
        assert!(!state.workspace(0, 0).unwrap().is_maximized());
        // The model drops the maximize; without this the real window stays
        // SW_SHOWMAXIMIZED and ignores every rectangle the layout gives it.
        assert!(
            changes.restore.contains(&id),
            "the window was left maximized on screen: {changes:?}"
        );
    }

    #[test]
    fn no_ring_command_focuses_a_window_hidden_behind_a_mode() {
        // The invariant nothing asserted: a change set must never name a window
        // that is currently hidden. A maximize or a monocle is in front of the
        // ring, so every command that works through the ring has to refuse
        // while one is up. Four of them did not, and `Changes::settle` cannot
        // save them: it only clears a focus that appears in `hide`, and these
        // windows were already hidden before the command ran, so nothing about
        // the visible set changes.
        //
        // What the user saw: press cycle-stack or focus-next while a window is
        // maximized, and the daemon is told to foreground a cloaked window,
        // which then jumps in front of the maximized one.
        for maximize in [true, false] {
            let mut state = with_windows(3);
            let changes = if maximize {
                state.toggle_maximize()
            } else {
                state.toggle_monocle()
            }
            .expect("the mode goes on");
            let _ = changes;

            let hidden = state
                .workspace(0, 0)
                .expect("a workspace")
                .hidden_window_ids();
            assert!(!hidden.is_empty(), "the mode should be covering something");

            for (name, result) in [
                ("cycle_stack", state.cycle_stack(CycleDirection::Next)),
                ("focus_stack_window", state.focus_stack_window(0)),
                ("cycle_focus", state.cycle_focus(CycleDirection::Next)),
                ("promote_focus", state.promote_focus()),
            ] {
                let changes = result.expect("the op should not error");
                if let Some(focus) = changes.focus {
                    assert!(
                        !hidden.contains(&focus),
                        "{name} asked to focus {focus:?}, which is hidden behind a {}",
                        if maximize { "maximize" } else { "monocle" }
                    );
                }
            }
        }
    }

    #[test]
    fn monocle_and_maximize_are_exclusive_in_both_directions() {
        let mut state = with_windows(3);
        // One direction was already refused.
        state.toggle_monocle().unwrap();
        state.toggle_maximize().unwrap();
        assert!(!state.workspace(0, 0).unwrap().is_maximized());
        state.toggle_monocle().unwrap();

        // The other was not. Monocling while maximized lifted a window the
        // user could not see out of the ring, left both modes on at once, and
        // the next un-maximize sent its restore to the monocled window, so the
        // maximized one stayed full size with nothing left to put it back.
        state.toggle_maximize().unwrap();
        assert!(state.workspace(0, 0).unwrap().is_maximized());
        state.toggle_monocle().unwrap();
        let workspace = state.workspace(0, 0).unwrap();
        assert!(
            !workspace.is_monocle(),
            "monocle was allowed on top of a maximized window"
        );
        assert!(workspace.is_maximized());
    }

    #[test]
    fn monocle_with_a_floating_window_focused_lifts_out_nothing() {
        let mut state = with_windows(3);
        state.toggle_float().unwrap();
        assert!(state.workspace(0, 0).unwrap().focus_is_floating());
        let floating = focused(&state);

        // The ring's focused tile is a window the user did not point at.
        let changes = state.toggle_monocle().unwrap();
        assert!(changes.is_empty(), "{changes:?}");
        let workspace = state.workspace(0, 0).unwrap();
        assert!(!workspace.is_monocle());
        assert!(workspace.focus_is_floating());
        assert_eq!(focused(&state), floating);

        // Turning it off still works whatever has focus.
        state.focus_window(WindowId(1)).unwrap();
        state.toggle_monocle().unwrap();
        assert!(state.workspace(0, 0).unwrap().is_monocle());
        state.focus_window(floating.unwrap()).unwrap();
        assert!(state.workspace(0, 0).unwrap().focus_is_floating());
        state.toggle_monocle().unwrap();
        assert!(!state.workspace(0, 0).unwrap().is_monocle());
    }

    #[test]
    fn a_stacked_window_can_be_focused_by_its_position() {
        let mut state = with_windows(3);
        state.stack_all().unwrap();

        state.focus_stack_window(0).unwrap();
        assert_eq!(focused(&state), Some(WindowId(1)));
        state.focus_stack_window(2).unwrap();
        assert_eq!(focused(&state), Some(WindowId(3)));

        // Past the end does nothing, rather than wrapping round to a window
        // that is not the one the key was asking for.
        assert!(state.focus_stack_window(7).unwrap().is_empty());
        assert_eq!(focused(&state), Some(WindowId(3)));

        // And asking for the one already in front is not a change either.
        assert!(state.focus_stack_window(2).unwrap().is_empty());
    }

    #[test]
    fn stacking_the_whole_workspace_keeps_the_window_you_were_looking_at() {
        let mut state = with_windows(4);
        state.focus_window(WindowId(2)).unwrap();

        let changes = state.stack_all().unwrap();
        let workspace = state.workspace(0, 0).unwrap();
        assert_eq!(workspace.containers().len(), 1);
        assert_eq!(workspace.containers().get(0).unwrap().len(), 4);
        // The point of the command: one window on screen, and it is the one
        // that was focused rather than whichever happened to be first.
        assert_eq!(focused(&state), Some(WindowId(2)));
        for id in [1, 3, 4] {
            assert!(changes.hide.contains(&WindowId(id)), "{id} stayed visible");
        }

        // And back, with the same window still in hand.
        let changes = state.unstack_all().unwrap();
        assert_eq!(state.workspace(0, 0).unwrap().containers().len(), 4);
        assert_eq!(focused(&state), Some(WindowId(2)));
        for id in [1, 3, 4] {
            assert!(changes.show.contains(&WindowId(id)), "{id} stayed hidden");
        }
    }

    #[test]
    fn unstacking_everything_keeps_the_order_the_windows_were_stacked_in() {
        let mut state = with_windows(3);
        state.stack_all().unwrap();
        state.unstack_all().unwrap();

        let order: Vec<_> = state
            .workspace(0, 0)
            .unwrap()
            .containers()
            .iter()
            .map(|c| c.focused_window_id().unwrap())
            .collect();
        assert_eq!(order, vec![WindowId(1), WindowId(2), WindowId(3)]);
    }

    #[test]
    fn stacking_a_workspace_that_is_already_one_container_changes_nothing() {
        let mut state = with_windows(1);
        assert!(state.stack_all().unwrap().is_empty());
        // Nothing is stacked, so there is nothing to take apart either.
        assert!(state.unstack_all().unwrap().is_empty());
    }

    // -- named workspaces ---------------------------------------------------

    #[test]
    fn a_workspace_is_found_by_its_name_whatever_the_case() {
        let mut state = state();
        state
            .monitors_mut()
            .get_mut(0)
            .unwrap()
            .workspaces_mut()
            .get_mut(3)
            .unwrap()
            .name = Some("Code".to_string());

        assert_eq!(state.named_workspace("code"), Some((0, 3)));
        assert_eq!(state.named_workspace("CODE"), Some((0, 3)));
        assert_eq!(state.named_workspace("codex"), None);

        state.focus_named_workspace("code").unwrap();
        assert_eq!(state.focused_indices().unwrap(), (0, 3));
    }

    #[test]
    fn a_named_workspace_on_the_other_screen_is_focused_there() {
        let mut state = state();
        state
            .monitors_mut()
            .get_mut(1)
            .unwrap()
            .workspaces_mut()
            .get_mut(3)
            .unwrap()
            .name = Some("code".to_string());

        state.focus_named_workspace("code").unwrap();
        assert_eq!(state.focused_indices().unwrap(), (1, 3));
    }

    #[test]
    fn a_monitor_index_one_past_the_last_is_not_found() {
        let mut state = state();
        let count = state.monitors().len();
        assert!(matches!(
            state.focus_monitor(count),
            Err(Error::MonitorNotFound(idx)) if idx == count
        ));
    }

    #[test]
    fn a_name_used_on_both_screens_resolves_to_the_one_in_front_of_you() {
        let mut state = state();
        for monitor in 0..2 {
            state
                .monitors_mut()
                .get_mut(monitor)
                .unwrap()
                .workspaces_mut()
                .get_mut(2)
                .unwrap()
                .name = Some("mail".to_string());
        }

        state.focus_monitor(1).unwrap();
        // Not monitor 0, which is what a plain search from the front would
        // have found: the workspace you meant is the one on the screen you are
        // looking at.
        assert_eq!(state.named_workspace("mail"), Some((1, 2)));
    }

    #[test]
    fn a_name_nothing_carries_is_an_error_rather_than_a_silent_no_op() {
        let mut state = with_windows(2);
        assert!(matches!(
            state.focus_named_workspace("nowhere"),
            Err(Error::WorkspaceNameNotFound(name)) if name == "nowhere"
        ));
        assert!(state.move_to_named_workspace("nowhere", true).is_err());
    }

    #[test]
    fn a_window_can_be_sent_to_a_named_workspace_without_following_it() {
        let mut state = with_windows(2);
        state
            .monitors_mut()
            .get_mut(1)
            .unwrap()
            .workspaces_mut()
            .get_mut(4)
            .unwrap()
            .name = Some("media".to_string());

        state.move_to_named_workspace("media", false).unwrap();
        assert_eq!(state.focused_indices().unwrap(), (0, 0));
        assert_eq!(state.workspace(1, 4).unwrap().containers().len(), 1);
    }

    #[test]
    fn stacking_with_nothing_in_that_direction_is_a_no_op() {
        let mut state = with_windows(1);
        assert!(state.stack(Direction::Right).unwrap().is_empty());
        assert!(state.unstack().unwrap().is_empty());
    }

    // -- window states ------------------------------------------------------

    #[test]
    fn toggling_float_moves_the_window_out_of_the_layout_and_back() {
        let mut state = with_windows(2);
        state.toggle_float().unwrap();
        assert_eq!(state.workspace(0, 0).unwrap().containers().len(), 1);
        assert_eq!(state.workspace(0, 0).unwrap().floating_windows().len(), 1);
        assert_eq!(focused(&state), Some(WindowId(2)));

        state.toggle_float().unwrap();
        assert_eq!(state.workspace(0, 0).unwrap().containers().len(), 2);
        assert!(state.workspace(0, 0).unwrap().floating_windows().is_empty());
    }

    #[test]
    fn float_window_by_handle() {
        let mut state = with_windows(2);
        state.float_window(WindowId(1)).unwrap();
        assert_eq!(state.workspace(0, 0).unwrap().floating_windows().len(), 1);
        assert!(state.float_window(WindowId(1)).unwrap().is_empty());
        assert!(state.float_window(WindowId(99)).is_err());
    }

    #[test]
    fn floating_a_window_by_rule_leaves_the_focus_where_it_was() {
        let mut state = with_windows(2);
        assert_eq!(focused(&state), Some(WindowId(2)));

        state.float_window(WindowId(1)).unwrap();

        assert_eq!(focused(&state), Some(WindowId(2)));
        assert_eq!(
            state.close_focused_window().unwrap().close,
            Some(WindowId(2)),
            "close would go to the window a rule floated in the background"
        );
    }

    /// A floating window 1 and a focused tile 2 on workspace 0 of screen 0.
    fn a_float_under_a_focused_tile() -> State {
        let mut state = state();
        state.add_window(Window::new(1)).unwrap();
        state.toggle_float().unwrap();
        state.add_window(Window::new(2)).unwrap();
        assert_eq!(focused(&state), Some(WindowId(2)));
        state
    }

    #[test]
    fn the_floating_window_left_when_the_last_tile_goes_has_the_focus() {
        for way in ["close", "minimize", "move to workspace", "move to monitor"] {
            let mut state = a_float_under_a_focused_tile();
            let changes = match way {
                "close" => state.remove_window(WindowId(2)),
                "minimize" => state.minimize_focused_window(),
                "move to workspace" => state.move_to_workspace(1, false),
                _ => state.move_to_monitor(1, false),
            }
            .unwrap();
            assert_eq!(focused(&state), Some(WindowId(1)), "after {way}");
            assert_eq!(changes.focus, Some(WindowId(1)), "after {way}");
            assert!(state.toggle_float().is_ok());
            assert_eq!(
                state.workspace(0, 0).unwrap().containers().len(),
                1,
                "toggle-float did nothing after {way}"
            );
        }
    }

    #[test]
    fn a_workspace_left_with_only_floating_windows_gives_the_focus_back_on_return() {
        let mut state = a_float_under_a_focused_tile();
        state.move_to_workspace(1, true).unwrap();
        state.focus_workspace(0).unwrap();
        assert_eq!(focused(&state), Some(WindowId(1)));

        let mut state = a_float_under_a_focused_tile();
        state.move_direction(Direction::Right).unwrap();
        assert_eq!(
            focused(&state),
            Some(WindowId(2)),
            "the moved tile keeps the keys"
        );
        let changes = state.focus_monitor(0).unwrap();
        assert_eq!(changes.focus, Some(WindowId(1)));
    }

    #[test]
    fn the_floating_window_used_last_takes_the_focus_when_the_tiles_go() {
        let mut state = state();
        for id in [1, 2] {
            state.add_window(Window::new(id)).unwrap();
            state.toggle_float().unwrap();
        }
        state.focus_window(WindowId(1)).unwrap();
        state.add_window(Window::new(3)).unwrap();
        state.remove_window(WindowId(3)).unwrap();
        assert_eq!(focused(&state), Some(WindowId(1)));
    }

    #[test]
    fn monocle_hides_everything_else_and_gives_it_back() {
        let mut state = with_windows(3);
        let changes = state.toggle_monocle().unwrap();
        assert!(state.workspace(0, 0).unwrap().is_monocle());
        assert!(changes.hide.contains(&WindowId(1)));
        assert!(changes.hide.contains(&WindowId(2)));
        assert_eq!(changes.focus, Some(WindowId(3)));

        let changes = state.toggle_monocle().unwrap();
        assert!(!state.workspace(0, 0).unwrap().is_monocle());
        assert!(changes.show.contains(&WindowId(1)));
        assert_eq!(focused(&state), Some(WindowId(3)));
    }

    #[test]
    fn maximize_reports_the_window_to_maximize_and_to_restore() {
        let mut state = with_windows(2);
        let changes = state.toggle_maximize().unwrap();
        assert_eq!(changes.maximize, Some(WindowId(2)));
        assert!(changes.restore.is_empty());
        assert!(state.workspace(0, 0).unwrap().is_maximized());

        let changes = state.toggle_maximize().unwrap();
        assert_eq!(changes.maximize, None);
        assert_eq!(changes.restore, vec![WindowId(2)]);
        assert!(!state.workspace(0, 0).unwrap().is_maximized());
    }

    #[test]
    fn a_window_opened_over_a_maximize_releases_it_and_is_shown() {
        let mut state = with_windows(2);
        state.toggle_maximize().unwrap();

        let changes = state.add_window(Window::new(3)).unwrap();

        assert!(!state.workspace(0, 0).unwrap().is_maximized());
        assert_eq!(changes.restore, vec![WindowId(2)], "{changes:?}");
        assert!(!changes.hide.contains(&WindowId(3)), "{changes:?}");
        assert_eq!(changes.focus, Some(WindowId(3)), "{changes:?}");
        assert!(
            changes.show.contains(&WindowId(1)),
            "the window the maximize covered comes back: {changes:?}"
        );
        assert_eq!(state.workspace(0, 0).unwrap().containers().len(), 3);
    }

    #[test]
    fn a_window_opened_on_a_workspace_out_of_view_leaves_its_maximize_alone() {
        let mut state = with_windows(2);
        state.toggle_maximize().unwrap();
        state.focus_workspace(1).unwrap();

        let changes = state.add_window_to(0, 0, Window::new(3)).unwrap();

        assert!(state.workspace(0, 0).unwrap().is_maximized());
        assert!(changes.restore.is_empty(), "{changes:?}");
        assert!(changes.hide.contains(&WindowId(3)), "{changes:?}");
    }

    #[test]
    fn a_floating_window_opened_over_a_maximize_keeps_it() {
        let mut state = with_windows(2);
        state.toggle_maximize().unwrap();
        state.float_override = true;

        let changes = state.add_window(Window::new(3)).unwrap();

        assert!(state.workspace(0, 0).unwrap().is_maximized());
        assert!(changes.restore.is_empty(), "{changes:?}");
        assert!(!changes.hide.contains(&WindowId(3)), "{changes:?}");
    }

    #[test]
    fn minimize_drops_the_window_and_retiles() {
        let mut state = with_windows(2);
        let changes = state.minimize_focused_window().unwrap();
        assert_eq!(changes.minimize, vec![WindowId(2)]);
        assert!(!state.is_managed(WindowId(2)));
        assert_eq!(focused(&state), Some(WindowId(1)));
        assert_eq!(
            state.rect_for_window(WindowId(1)),
            Some(MAIN),
            "the survivor takes the whole workspace"
        );
    }

    #[test]
    fn close_only_reports_the_window_and_leaves_the_model_alone() {
        let mut state = with_windows(2);
        let changes = state.close_focused_window().unwrap();
        assert_eq!(changes.close, Some(WindowId(2)));
        assert!(state.is_managed(WindowId(2)), "the destroy event does that");
    }

    #[test]
    fn minimize_and_close_on_an_empty_workspace_do_nothing() {
        let mut state = state();
        assert!(state.minimize_focused_window().unwrap().is_empty());
        assert!(state.close_focused_window().unwrap().is_empty());
    }

    // -- layouts ------------------------------------------------------------

    #[test]
    fn changing_the_layout_retiles() {
        let mut state = with_windows(3);
        state.change_layout(Layout::Columns).unwrap();
        assert_eq!(state.workspace(0, 0).unwrap().layout, Layout::Columns);
        assert_eq!(
            state.rect_for_window(WindowId(1)),
            Some(Rect::new(0, 0, 640, 1080))
        );
    }

    #[test]
    fn cycling_the_layout_walks_the_list() {
        let mut state = with_windows(2);
        state.cycle_layout(CycleDirection::Next).unwrap();
        assert_eq!(state.workspace(0, 0).unwrap().layout, Layout::Columns);
        state.cycle_layout(CycleDirection::Previous).unwrap();
        assert_eq!(state.workspace(0, 0).unwrap().layout, Layout::Bsp);
    }

    #[test]
    fn cycling_the_layout_steps_from_the_layout_on_screen() {
        let mut state = with_windows(2);
        state
            .workspace_mut(0, 0)
            .unwrap()
            .layout_rules
            .insert(2, Layout::Columns);
        state.cycle_layout(CycleDirection::Next).unwrap();
        assert_eq!(
            state.workspace(0, 0).unwrap().effective_layout(),
            Layout::Rows
        );
        state
            .workspace_mut(0, 0)
            .unwrap()
            .layout_rules
            .insert(2, Layout::Columns);
        state.cycle_layout(CycleDirection::Previous).unwrap();
        assert_eq!(
            state.workspace(0, 0).unwrap().effective_layout(),
            Layout::Bsp
        );
    }

    #[test]
    fn changing_the_layout_drops_the_layout_rules() {
        let mut state = with_windows(2);
        state
            .workspace_mut(0, 0)
            .unwrap()
            .layout_rules
            .insert(1, Layout::Grid);
        state.change_layout(Layout::Rows).unwrap();
        assert!(state.workspace(0, 0).unwrap().layout_rules.is_empty());
        assert_eq!(
            state.workspace(0, 0).unwrap().effective_layout(),
            Layout::Rows
        );
    }

    #[test]
    fn flipping_mirrors_the_layout_and_toggles_back() {
        let mut state = with_windows(2);
        state.flip_layout(Axis::Horizontal).unwrap();
        assert_eq!(
            state.workspace(0, 0).unwrap().layout_flip,
            Flip::horizontal()
        );
        assert_eq!(
            state.rect_for_window(WindowId(1)),
            Some(Rect::new(960, 0, 1920, 1080))
        );

        state.flip_layout(Axis::Vertical).unwrap();
        assert_eq!(state.workspace(0, 0).unwrap().layout_flip, Flip::both());
        state.flip_layout(Axis::Horizontal).unwrap();
        assert_eq!(state.workspace(0, 0).unwrap().layout_flip, Flip::vertical());
    }

    // -- resizing -----------------------------------------------------------

    #[test]
    fn resizing_horizontally_moves_the_first_bsp_cut() {
        let mut state = with_windows(2);
        state.focus_window(WindowId(1)).unwrap();
        state
            .resize_axis(Axis::Horizontal, Sizing::Increase)
            .unwrap();
        assert_eq!(
            state.rect_for_window(WindowId(1)),
            Some(Rect::new(0, 0, 1010, 1080)),
            "960 plus the 50 pixel step"
        );

        state
            .resize_axis(Axis::Horizontal, Sizing::Decrease)
            .unwrap();
        assert_eq!(
            state.rect_for_window(WindowId(1)),
            Some(Rect::new(0, 0, 960, 1080))
        );
    }

    #[test]
    fn resizing_works_from_the_other_side_of_the_cut_too() {
        let mut state = with_windows(2);
        state.focus_window(WindowId(2)).unwrap();
        state
            .resize_axis(Axis::Horizontal, Sizing::Increase)
            .unwrap();
        assert_eq!(
            state.rect_for_window(WindowId(2)),
            Some(Rect::new(910, 0, 1920, 1080)),
            "the near edge moved because the far edge is the screen edge"
        );
    }

    #[test]
    fn resizing_one_edge_moves_that_edge_and_no_other() {
        let mut state = with_windows(2);
        state.focus_window(WindowId(2)).unwrap();
        state
            .resize_edge(Direction::Left, Sizing::Increase)
            .unwrap();
        assert_eq!(
            state.rect_for_window(WindowId(2)),
            Some(Rect::new(910, 0, 1920, 1080)),
            "the left edge moved out by one step"
        );

        state
            .resize_edge(Direction::Left, Sizing::Decrease)
            .unwrap();
        assert_eq!(
            state.rect_for_window(WindowId(2)),
            Some(Rect::new(960, 0, 1920, 1080))
        );
    }

    #[test]
    fn the_third_window_of_three_can_move_its_left_edge() {
        let mut state = with_windows(3);
        state.focus_window(WindowId(3)).unwrap();
        state
            .resize_edge(Direction::Left, Sizing::Increase)
            .unwrap();
        assert_eq!(
            state.rect_for_window(WindowId(3)),
            Some(Rect::new(910, 540, 1920, 1080)),
            "the left edge is the first cut, not the screen edge"
        );
    }

    #[test]
    fn resizing_an_edge_that_is_the_screen_edge_does_nothing() {
        // The whole point of naming the edge: `resize_axis` would quietly
        // move the other one instead, which on a per edge binding is the key
        // doing something the user did not press.
        let mut state = with_windows(2);
        state.focus_window(WindowId(2)).unwrap();
        let before = state.rect_for_window(WindowId(2));
        let changes = state
            .resize_edge(Direction::Right, Sizing::Increase)
            .unwrap();
        assert!(changes.is_empty());
        assert_eq!(state.rect_for_window(WindowId(2)), before);
        assert_eq!(state.workspace(0, 0).unwrap().resize_dimension(1), None);
    }

    #[test]
    fn resizing_along_an_axis_with_no_cut_does_nothing() {
        let mut state = with_windows(2);
        state.focus_window(WindowId(1)).unwrap();
        let before = state.rect_for_window(WindowId(1));
        let changes = state.resize_axis(Axis::Vertical, Sizing::Increase).unwrap();
        assert!(changes.is_empty());
        assert_eq!(state.rect_for_window(WindowId(1)), before);
        assert_eq!(state.workspace(0, 0).unwrap().resize_dimension(0), None);
    }

    #[test]
    fn resizing_the_vertical_cut_of_a_three_window_bsp() {
        let mut state = with_windows(3);
        state.focus_window(WindowId(2)).unwrap();
        state.resize_axis(Axis::Vertical, Sizing::Increase).unwrap();
        assert_eq!(
            state.rect_for_window(WindowId(2)),
            Some(Rect::new(960, 0, 1920, 590))
        );
        assert_eq!(
            state.rect_for_window(WindowId(3)),
            Some(Rect::new(960, 590, 1920, 1080))
        );
    }

    #[test]
    fn resizing_is_clamped_and_repeated_steps_keep_the_layout_valid() {
        let mut state = with_windows(2);
        state.focus_window(WindowId(1)).unwrap();
        for _ in 0..100 {
            state
                .resize_axis(Axis::Horizontal, Sizing::Increase)
                .unwrap();
        }
        let first = state.rect_for_window(WindowId(1)).unwrap();
        let second = state.rect_for_window(WindowId(2)).unwrap();
        assert!(second.width() > 0, "the other window never disappears");
        assert_eq!(first.right, second.left, "the tiling still holds");
    }

    #[test]
    fn a_saturated_resize_steps_back_by_at_most_one_delta_and_then_by_a_full_one() {
        // Twenty presses run into the clamp long before the twentieth. The
        // press that reached the clamp only got part of a step, so the first
        // press back hands that part back: less than a full delta, but never
        // nothing. Every press after that is a full step.
        //
        // This used to be a full step straight away, because the press that
        // reached the clamp stored what the boundary really moved instead of
        // the step it asked for. That is what made the same number of presses
        // each way drift; see `resizing_is_reversible_and_bounded`.
        for axis in [Axis::Horizontal, Axis::Vertical] {
            for sizing in [Sizing::Increase, Sizing::Decrease] {
                let mut state = with_windows(3);
                state.focus_window(WindowId(2)).unwrap();
                for _ in 0..20 {
                    state.resize_axis(axis, sizing).unwrap();
                }
                let saturated = state.rect_for_window(WindowId(2)).unwrap();

                state.resize_axis(axis, sizing.opposite()).unwrap();
                let first = state.rect_for_window(WindowId(2)).unwrap();
                let back = (saturated.extent(axis) - first.extent(axis)).abs();
                assert!(
                    back > 0 && back <= state.resize_delta,
                    "{axis:?} {sizing:?} stepped back by {back}, not by at most one delta"
                );

                state.resize_axis(axis, sizing.opposite()).unwrap();
                let second = state.rect_for_window(WindowId(2)).unwrap();
                assert_eq!(
                    (first.extent(axis) - second.extent(axis)).abs(),
                    state.resize_delta,
                    "{axis:?} {sizing:?} did not give a full second step back"
                );
            }
        }
    }

    #[test]
    fn a_clamped_resize_stores_the_step_it_asked_for() {
        let mut state = with_windows(2);
        state.focus_window(WindowId(1)).unwrap();
        for _ in 0..40 {
            state
                .resize_axis(Axis::Horizontal, Sizing::Increase)
                .unwrap();
        }
        let stored = state.workspace(0, 0).unwrap().resize_dimension(0).unwrap();
        let achieved = state.rect_for_window(WindowId(1)).unwrap().width() - 960;
        assert!(
            stored.right >= achieved,
            "the stored delta is the step that was asked for, not the part of it \
             the clamp granted: {} against {achieved}",
            stored.right
        );
        // The presses after the clamp move nothing at all and are not stored
        // at all, so the delta stays within one step of what the layout can do
        // with it and one press back is always visible.
        assert!(stored.right < achieved + state.resize_delta);
        assert!(stored.right < 40 * state.resize_delta);
    }

    #[test]
    fn no_tile_is_ever_resized_below_the_minimum_tile_size() {
        let mut state = with_windows(4);
        for idx in 1..=4 {
            state.focus_window(WindowId(idx)).unwrap();
            for axis in [Axis::Horizontal, Axis::Vertical] {
                for _ in 0..50 {
                    state.resize_axis(axis, Sizing::Decrease).unwrap();
                    state.resize_axis(axis, Sizing::Increase).unwrap();
                }
            }
        }
        for rect in state.workspace(0, 0).unwrap().latest_layout() {
            assert!(
                rect.width() >= crate::layout::MIN_TILE_SIZE
                    && rect.height() >= crate::layout::MIN_TILE_SIZE,
                "{rect:?} is smaller than the minimum tile"
            );
        }
    }

    // -- window minimums ----------------------------------------------------

    const fn min_size(width: i32, height: i32) -> Option<MinSize> {
        Some(MinSize { width, height })
    }

    #[test]
    fn a_new_window_minimum_retiles_the_workspace_on_screen() {
        let mut state = with_windows(2);
        let changes = state.set_window_min_size(WindowId(2), min_size(1200, 0));
        assert_eq!(changes, Changes::none().retile(0, 0));
        assert_eq!(
            state.rect_for_window(WindowId(1)),
            Some(Rect::new(0, 0, 720, 1080))
        );
        assert_eq!(
            state.rect_for_window(WindowId(2)),
            Some(Rect::new(720, 0, 1920, 1080))
        );
    }

    #[test]
    fn a_window_minimum_on_the_other_monitor_retiles_that_monitor() {
        // Workspace 0 of the side monitor is on screen even though the main
        // monitor has the focus.
        let mut state = with_windows(1);
        state.add_window_to(1, 0, Window::new(7)).unwrap();
        state.add_window_to(1, 0, Window::new(8)).unwrap();
        assert_eq!(
            state.set_window_min_size(WindowId(8), min_size(0, 1500)),
            Changes::none().retile(1, 0)
        );
        assert!(state.rect_for_window(WindowId(8)).unwrap().height() >= 1500);
    }

    #[test]
    fn an_unchanged_or_unknown_window_minimum_does_nothing() {
        let mut state = with_windows(2);
        assert!(
            !state
                .set_window_min_size(WindowId(2), min_size(1200, 0))
                .is_empty()
        );
        let before = state.workspace(0, 0).unwrap().latest_layout().to_vec();
        assert_eq!(
            state.set_window_min_size(WindowId(2), min_size(1200, 0)),
            Changes::none()
        );
        assert_eq!(
            state.set_window_min_size(WindowId(99), min_size(1200, 0)),
            Changes::none()
        );
        assert_eq!(
            state.set_window_min_size(WindowId(99), None),
            Changes::none()
        );
        assert_eq!(state.workspace(0, 0).unwrap().latest_layout(), before);
    }

    #[test]
    fn a_window_minimum_on_a_hidden_workspace_relays_it_out_without_a_redraw() {
        let mut state = with_windows(1);
        state.add_window_to(0, 3, Window::new(7)).unwrap();
        state.add_window_to(0, 3, Window::new(8)).unwrap();
        let changes = state.set_window_min_size(WindowId(8), min_size(1200, 0));
        assert_eq!(changes, Changes::none());
        assert_eq!(
            state.rect_for_window(WindowId(8)),
            Some(Rect::new(720, 0, 1920, 1080)),
            "whatever reads the hidden workspace gets the new rectangles"
        );
    }

    #[test]
    fn a_window_minimum_while_paused_is_recorded_but_moves_nothing() {
        let mut state = with_windows(2);
        state.toggle_pause().unwrap();
        let changes = state.set_window_min_size(WindowId(2), min_size(1200, 0));
        assert!(changes.is_empty(), "{changes:?}");
        assert_eq!(
            state.window(WindowId(2)).and_then(|w| w.min_size),
            min_size(1200, 0)
        );

        let changes = state.toggle_pause().unwrap();
        assert!(!changes.retiled.is_empty());
        assert_eq!(
            state.rect_for_window(WindowId(2)),
            Some(Rect::new(720, 0, 1920, 1080))
        );
    }

    #[test]
    fn a_window_minimum_follows_the_display_scale_even_when_the_paddings_do_not() {
        let mut state = State::new();
        let area = Rect::new(0, 0, 3840, 2160);
        state.add_monitor(Monitor::new(1, area, area).with_dpi(144));
        state.default_workspace_padding = 0;
        state.default_container_padding = 0;
        state.scale_padding_with_dpi = false;
        state.add_window(Window::new(1)).unwrap();
        state.add_window(Window::new(2)).unwrap();

        state.set_window_min_size(WindowId(2), min_size(2000, 0));
        assert_eq!(
            state.rect_for_window(WindowId(2)),
            Some(Rect::new(840, 0, 3840, 2160)),
            "2000 logical pixels are 3000 physical ones at 150 percent"
        );
    }

    #[test]
    fn resizing_never_shrinks_a_tile_below_its_windows_minimum() {
        let mut state = with_windows(2);
        state.set_window_min_size(WindowId(2), min_size(1000, 0));
        assert_eq!(
            state.rect_for_window(WindowId(1)),
            Some(Rect::new(0, 0, 920, 1080)),
            "the cut already sits as far right as window 2 allows"
        );

        state.focus_window(WindowId(1)).unwrap();
        let changes = state
            .resize_axis(Axis::Horizontal, Sizing::Increase)
            .unwrap();
        assert!(changes.is_empty(), "{changes:?}");
        let changes = state
            .resize_edge(Direction::Right, Sizing::Increase)
            .unwrap();
        assert!(changes.is_empty(), "{changes:?}");
        assert_eq!(state.workspace(0, 0).unwrap().resize_dimension(0), None);

        state.focus_window(WindowId(2)).unwrap();
        let changes = state
            .resize_axis(Axis::Horizontal, Sizing::Decrease)
            .unwrap();
        assert!(changes.is_empty(), "{changes:?}");
        let changes = state
            .resize_edge(Direction::Left, Sizing::Decrease)
            .unwrap();
        assert!(changes.is_empty(), "{changes:?}");
        assert_eq!(state.workspace(0, 0).unwrap().resize_dimension(1), None);
        assert_eq!(
            state.rect_for_window(WindowId(2)),
            Some(Rect::new(920, 0, 1920, 1080))
        );
    }

    #[test]
    fn leaning_on_the_resize_key_stops_at_the_neighbours_window_minimum() {
        let mut state = with_windows(2);
        state.set_window_min_size(WindowId(2), min_size(900, 0));
        state.focus_window(WindowId(1)).unwrap();
        let mut presses = 0;
        while !state
            .resize_axis(Axis::Horizontal, Sizing::Increase)
            .unwrap()
            .is_empty()
        {
            presses += 1;
            assert!(presses < 100, "the clamp never stopped the key");
        }
        assert_eq!(presses, 2, "960 to 1010, then the last 10 pixels to 1020");
        assert_eq!(
            state.rect_for_window(WindowId(2)),
            Some(Rect::new(1020, 0, 1920, 1080))
        );
    }

    #[test]
    fn a_resize_key_still_works_after_a_neighbours_minimum_clamps_it() {
        // Ten presses store 500 pixels for window 1. Window 2 then turns out
        // to need 1200 of the 1920, which clamps window 1 to 720: a press back
        // has to move the cut, not land inside the clamp and do nothing.
        for by_edge in [false, true] {
            let mut state = with_windows(2);
            state.focus_window(WindowId(1)).unwrap();
            let press = |state: &mut State, sizing| {
                if by_edge {
                    state.resize_edge(Direction::Right, sizing).unwrap()
                } else {
                    state.resize_axis(Axis::Horizontal, sizing).unwrap()
                }
            };
            for _ in 0..10 {
                press(&mut state, Sizing::Increase);
            }
            state.set_window_min_size(WindowId(2), min_size(1200, 0));
            assert_eq!(state.rect_for_window(WindowId(1)).unwrap().width(), 720);

            let changes = press(&mut state, Sizing::Decrease);
            assert!(!changes.is_empty(), "edge {by_edge}: the key went dead");
            assert!(
                state.rect_for_window(WindowId(1)).unwrap().width() < 720,
                "edge {by_edge}: {:?}",
                state.rect_for_window(WindowId(1))
            );
            // And it still stops where it should, rather than run away.
            for _ in 0..100 {
                press(&mut state, Sizing::Increase);
            }
            assert_eq!(state.rect_for_window(WindowId(1)).unwrap().width(), 720);
        }
    }

    #[test]
    fn direction_and_position_read_the_tiles_when_grown_windows_overlap() {
        // Two windows that each need 1400 of 1920 cannot both fit: each is
        // grown out of its 960 pixel tile and the two overlap on 520..1400.
        let mut state = with_windows(2);
        state.set_window_min_size(WindowId(1), min_size(1400, 0));
        state.set_window_min_size(WindowId(2), min_size(1400, 0));
        let workspace = state.workspace(0, 0).unwrap();
        let placed = workspace.latest_layout();
        assert!(
            placed[0].intersects(&placed[1]),
            "meant to overlap: {placed:?}"
        );

        state.focus_window(WindowId(1)).unwrap();
        state.focus_direction(Direction::Right).unwrap();
        assert_eq!(state.focused_window_id(), Some(WindowId(2)));
        state.focus_direction(Direction::Left).unwrap();
        assert_eq!(state.focused_window_id(), Some(WindowId(1)));

        // A point in the overlap belongs to the tile it was cut for.
        assert_eq!(state.container_at_point(0, 1200, 500), Some(1));
        assert_eq!(state.container_at_point(0, 600, 500), Some(0));
    }

    #[test]
    fn resizing_a_neighbour_of_a_deep_window_in_a_bsp_keeps_its_minimum() {
        let mut state = with_windows(4);
        state.set_window_min_size(WindowId(4), min_size(0, 900));
        for id in 1..=4 {
            state.focus_window(WindowId(id)).unwrap();
            for axis in [Axis::Horizontal, Axis::Vertical] {
                for sizing in [Sizing::Increase, Sizing::Decrease] {
                    for _ in 0..30 {
                        state.resize_axis(axis, sizing).unwrap();
                    }
                    let rect = state.rect_for_window(WindowId(4)).unwrap();
                    assert!(
                        rect.height() >= 900,
                        "window {id} {axis:?} {sizing}: window 4 is {rect:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn resizing_without_a_container_is_an_error() {
        let mut state = state();
        assert_eq!(
            state
                .resize_axis(Axis::Horizontal, Sizing::Increase)
                .unwrap_err(),
            Error::NoFocusedContainer
        );
    }

    // -- workspaces ---------------------------------------------------------

    #[test]
    fn switching_workspaces_hides_one_set_and_shows_the_other() {
        let mut state = with_windows(2);
        let changes = state.focus_workspace(1).unwrap();
        assert_eq!(state.focused_indices().unwrap(), (0, 1));
        assert!(changes.hide.contains(&WindowId(1)));
        assert!(changes.hide.contains(&WindowId(2)));
        assert!(changes.show.is_empty());

        state.add_window(Window::new(3)).unwrap();
        let changes = state.focus_workspace(0).unwrap();
        assert!(changes.show.contains(&WindowId(1)));
        assert!(changes.hide.contains(&WindowId(3)));
        assert_eq!(changes.focus, Some(WindowId(2)));
    }

    #[test]
    fn workspaces_are_created_on_demand_up_to_the_limit() {
        let mut state = state();
        state
            .monitors_mut()
            .get_mut(0)
            .unwrap()
            .workspaces_mut()
            .clear();
        state
            .monitors_mut()
            .get_mut(0)
            .unwrap()
            .ensure_workspaces(1);
        assert_eq!(state.monitors().get(0).unwrap().workspaces().len(), 1);

        state.focus_workspace(8).unwrap();
        assert_eq!(state.monitors().get(0).unwrap().workspaces().len(), 9);
        assert_eq!(
            state.focus_workspace(crate::MAX_WORKSPACES).unwrap_err(),
            Error::WorkspaceIndexOutOfRange(crate::MAX_WORKSPACES)
        );
    }

    #[test]
    fn focus_last_workspace_goes_back_and_forth() {
        let mut state = with_windows(1);
        assert!(
            state.focus_last_workspace().unwrap().is_empty(),
            "nothing to go back to yet"
        );
        state.focus_workspace(4).unwrap();
        state.focus_last_workspace().unwrap();
        assert_eq!(state.focused_indices().unwrap(), (0, 0));
        state.focus_last_workspace().unwrap();
        assert_eq!(state.focused_indices().unwrap(), (0, 4));
    }

    #[test]
    fn cycling_workspaces_wraps_round() {
        let mut state = state();
        state.cycle_workspace(CycleDirection::Next).unwrap();
        assert_eq!(state.focused_indices().unwrap(), (0, 1));
        state.cycle_workspace(CycleDirection::Previous).unwrap();
        state.cycle_workspace(CycleDirection::Previous).unwrap();
        assert_eq!(state.focused_indices().unwrap(), (0, 8), "wrapped round");
    }

    #[test]
    fn moving_to_a_workspace_takes_the_window_along() {
        let mut state = with_windows(2);
        let changes = state.move_to_workspace(3, true).unwrap();
        assert_eq!(state.locate_window(WindowId(2)), Some((0, 3)));
        assert_eq!(state.focused_indices().unwrap(), (0, 3));
        assert_eq!(focused(&state), Some(WindowId(2)));
        assert!(changes.hide.contains(&WindowId(1)));
    }

    #[test]
    fn sending_to_a_workspace_stays_put() {
        let mut state = with_windows(2);
        let changes = state.move_to_workspace(3, false).unwrap();
        assert_eq!(state.locate_window(WindowId(2)), Some((0, 3)));
        assert_eq!(state.focused_indices().unwrap(), (0, 0));
        assert_eq!(focused(&state), Some(WindowId(1)));
        assert!(changes.hide.contains(&WindowId(2)));
    }

    #[test]
    fn moving_to_the_workspace_you_are_on_is_a_no_op() {
        let mut state = with_windows(2);
        assert!(state.move_to_workspace(0, true).unwrap().is_empty());
        assert_eq!(state.workspace(0, 0).unwrap().containers().len(), 2);
    }

    // -- monitors -----------------------------------------------------------

    #[test]
    fn focusing_and_cycling_monitors() {
        let mut state = with_windows(1);
        state.add_window_to(1, 0, Window::new(50)).unwrap();

        let changes = state.focus_monitor(1).unwrap();
        assert_eq!(state.focused_monitor_idx(), 1);
        assert!(changes.focused_monitor_changed);
        assert_eq!(changes.focus, Some(WindowId(50)));

        state.cycle_monitor(CycleDirection::Next).unwrap();
        assert_eq!(state.focused_monitor_idx(), 0, "wrapped round");
        assert_eq!(
            state.focus_monitor(9).unwrap_err(),
            Error::MonitorNotFound(9)
        );
    }

    #[test]
    fn moving_to_another_monitor_by_index() {
        let mut state = with_windows(2);
        state.move_to_monitor(1, true).unwrap();
        assert_eq!(state.locate_window(WindowId(2)), Some((1, 0)));
        assert_eq!(state.focused_monitor_idx(), 1);
        assert!(state.move_to_monitor(9, true).is_err());
    }

    #[test]
    fn a_window_moved_to_a_hidden_workspace_is_hidden() {
        let mut state = with_windows(2);
        state.monitors_mut().get_mut(1).unwrap().focus_workspace(2);
        let changes = state.move_focused_container(1, 5, false).unwrap();
        assert_eq!(state.locate_window(WindowId(2)), Some((1, 5)));
        assert!(changes.hide.contains(&WindowId(2)));
    }

    #[test]
    fn sending_the_only_window_to_another_monitor_says_it_went() {
        let mut state = with_windows(1);
        let changes = state.move_to_monitor(1, false).unwrap();
        assert_eq!(state.locate_window(WindowId(1)), Some((1, 0)));
        assert_eq!(state.focused_monitor_idx(), 0, "send stays where it is");
        // Nothing is focused, hidden or crossed: only this tells the daemon where the keys went.
        assert_eq!(changes.focus, None);
        assert!(changes.hide.is_empty(), "{changes:?}");
        assert!(!changes.focused_monitor_changed);
        assert_eq!(changes.sent_away, vec![WindowId(1)]);
    }

    #[test]
    fn only_a_send_names_the_window_it_sent_away() {
        let mut state = with_windows(2);
        let changes = state.move_to_monitor(1, false).unwrap();
        assert_eq!(
            changes.focus,
            Some(WindowId(1)),
            "the keys go to the one left"
        );
        assert_eq!(changes.sent_away, vec![WindowId(2)]);

        let changes = state.move_to_monitor(1, true).unwrap();
        assert_eq!(changes.focus, Some(WindowId(1)), "followed");
        assert!(changes.sent_away.is_empty(), "{changes:?}");
    }

    // -- retile, pause and tiling -------------------------------------------

    #[test]
    fn retile_touches_every_visible_workspace() {
        let mut state = with_windows(2);
        state.add_window_to(1, 0, Window::new(50)).unwrap();
        let changes = state.retile().unwrap();
        assert_eq!(changes.retiled.len(), 2);
        assert!(changes.show.contains(&WindowId(50)));
    }

    #[test]
    fn pausing_stops_every_command() {
        let mut state = with_windows(2);
        assert!(state.toggle_pause().unwrap().is_empty());
        assert!(state.is_paused);

        assert!(state.focus_direction(Direction::Left).unwrap().is_empty());
        assert!(state.move_direction(Direction::Left).unwrap().is_empty());
        assert!(state.cycle_focus(CycleDirection::Next).unwrap().is_empty());
        assert!(state.cycle_move(CycleDirection::Next).unwrap().is_empty());
        assert!(state.cycle_stack(CycleDirection::Next).unwrap().is_empty());
        assert!(state.toggle_float().unwrap().is_empty());
        assert!(state.toggle_monocle().unwrap().is_empty());
        assert!(state.toggle_maximize().unwrap().is_empty());
        assert!(state.toggle_tiling().unwrap().is_empty());
        assert!(state.promote().unwrap().is_empty());
        assert!(state.promote_focus().unwrap().is_empty());
        assert!(state.stack(Direction::Left).unwrap().is_empty());
        assert!(state.unstack().unwrap().is_empty());
        assert!(state.change_layout(Layout::Grid).unwrap().is_empty());
        assert!(state.cycle_layout(CycleDirection::Next).unwrap().is_empty());
        assert!(state.flip_layout(Axis::Horizontal).unwrap().is_empty());
        assert!(
            state
                .resize_axis(Axis::Horizontal, Sizing::Increase)
                .unwrap()
                .is_empty()
        );
        assert!(state.focus_workspace(4).unwrap().is_empty());
        assert!(state.focus_last_workspace().unwrap().is_empty());
        assert!(
            state
                .cycle_workspace(CycleDirection::Next)
                .unwrap()
                .is_empty()
        );
        assert!(state.move_to_workspace(4, true).unwrap().is_empty());
        assert!(state.focus_monitor(1).unwrap().is_empty());
        assert!(
            state
                .cycle_monitor(CycleDirection::Next)
                .unwrap()
                .is_empty()
        );
        assert!(state.move_to_monitor(1, true).unwrap().is_empty());
        assert!(state.add_window(Window::new(9)).unwrap().is_empty());
        assert!(state.float_window(WindowId(1)).unwrap().is_empty());
        assert!(state.minimize_focused_window().unwrap().is_empty());
        assert!(state.close_focused_window().unwrap().is_empty());
        assert!(state.retile().unwrap().is_empty());

        assert_eq!(state.workspace(0, 0).unwrap().layout, Layout::Bsp);
        assert_eq!(state.focused_indices().unwrap(), (0, 0));
        assert!(!state.is_managed(WindowId(9)));
    }

    #[test]
    fn a_configured_workspace_past_the_creation_cap_still_works() {
        let mut state = with_windows(1);
        state
            .monitors_mut()
            .get_mut(0)
            .unwrap()
            .ensure_workspaces(12);

        state.focus_workspace(11).unwrap();
        assert_eq!(state.focused_indices().unwrap(), (0, 11));

        state.focus_workspace(0).unwrap();
        state.move_to_workspace(11, true).unwrap();
        assert_eq!(state.locate_window(WindowId(1)), Some((0, 11)));

        // Twelve workspaces exist, a thirteenth is still out of range, and the
        // monitor that was left at nine workspaces keeps the old cap.
        assert_eq!(
            state.focus_workspace(12).unwrap_err(),
            Error::WorkspaceIndexOutOfRange(12)
        );
        assert!(state.check_workspace_idx_on(0, 11).is_ok());
        assert!(state.check_workspace_idx_on(1, 11).is_err());
        assert!(State::check_workspace_idx(11).is_err());
    }

    #[test]
    fn a_window_that_appears_while_paused_waits_instead_of_being_dropped() {
        let mut state = with_windows(1);
        state.toggle_pause().unwrap();

        let changes = state.add_window(Window::new(2)).unwrap();
        assert!(
            changes.is_empty(),
            "nothing moves while the manager is paused"
        );
        assert!(!state.is_managed(WindowId(2)));
        assert_eq!(state.pending_windows.len(), 1);

        // A second event for the same window does not queue it twice.
        state.add_window(Window::new(2)).unwrap();
        assert_eq!(state.pending_windows.len(), 1);

        state.toggle_pause().unwrap();
        assert!(state.pending_windows.is_empty());
        assert!(state.is_managed(WindowId(2)));
        assert_eq!(
            state.rect_for_window(WindowId(2)),
            Some(Rect::new(960, 0, 1920, 1080))
        );
    }

    #[test]
    fn retile_picks_up_the_windows_that_waited() {
        let mut state = with_windows(1);
        state.toggle_pause().unwrap();
        state.add_window(Window::new(2)).unwrap();
        state.add_window(Window::new(3)).unwrap();
        assert!(state.retile().unwrap().is_empty(), "still paused");

        state.is_paused = false;
        let changes = state.retile().unwrap();
        assert!(state.is_managed(WindowId(2)) && state.is_managed(WindowId(3)));
        assert!(changes.show.contains(&WindowId(3)));
        assert_eq!(state.workspace(0, 0).unwrap().containers().len(), 3);
    }

    #[test]
    fn a_floating_window_that_waited_is_focused_without_the_warp_of_a_tiled_one() {
        let mut state = with_windows(1);
        state.mouse_follows_focus = true;
        state.rules.floating_applications.push(MatchingRule::simple(
            ApplicationIdentifier::Exe,
            "Calculator.exe",
            MatchingStrategy::Equals,
        ));
        state.toggle_pause().unwrap();
        state.add_window(Window::new(2)).unwrap();
        state
            .add_window(Window::new(3).with_exe("Calculator.exe"))
            .unwrap();

        let changes = state.toggle_pause().unwrap();
        assert_eq!(state.workspace(0, 0).unwrap().floating_windows().len(), 1);
        assert_eq!(changes.focus, Some(WindowId(3)));
        assert_eq!(
            changes.warp_mouse_to, None,
            "the cursor must not jump to the tile of window 2"
        );
    }

    #[test]
    fn a_window_that_closes_again_while_paused_is_forgotten() {
        let mut state = with_windows(1);
        state.toggle_pause().unwrap();
        state.add_window(Window::new(2)).unwrap();
        assert!(state.remove_window(WindowId(2)).unwrap().is_empty());
        assert!(state.pending_windows.is_empty());

        state.toggle_pause().unwrap();
        assert!(!state.is_managed(WindowId(2)));
    }

    #[test]
    fn an_ignored_window_is_not_queued_while_paused() {
        let mut state = with_windows(1);
        state.rules.ignore_rules.push(MatchingRule::simple(
            ApplicationIdentifier::Exe,
            "ignored.exe",
            MatchingStrategy::Equals,
        ));
        state.toggle_pause().unwrap();
        state
            .add_window(Window::new(2).with_exe("ignored.exe"))
            .unwrap();
        assert!(state.pending_windows.is_empty());
    }

    #[test]
    fn the_paddings_scale_with_the_monitor_dpi() {
        // The real pair: the 4K panel at 150 percent and the portrait one at
        // 100 percent. Fourteen logical pixels are 21 physical on the 4K.
        let mut state = State::new();
        let main_area = Rect::new(0, 0, 3840, 2160);
        let side_area = Rect::new(3840, 0, 4920, 1920);
        state.add_monitor(Monitor::new(1, main_area, main_area).with_dpi(144));
        state.add_monitor(Monitor::new(2, side_area, side_area).with_dpi(96));
        state.default_workspace_padding = 14;
        state.default_container_padding = 0;

        assert!((state.padding_scale(0) - 1.5).abs() < f32::EPSILON);
        assert!((state.padding_scale(1) - 1.0).abs() < f32::EPSILON);

        state.add_window(Window::new(1)).unwrap();
        assert_eq!(
            state.rect_for_window(WindowId(1)),
            Some(Rect::new(21, 21, 3819, 2139)),
            "14 logical pixels are 21 physical ones at 150 percent"
        );

        state.focus_monitor(1).unwrap();
        state.add_window(Window::new(2)).unwrap();
        assert_eq!(
            state.rect_for_window(WindowId(2)),
            Some(Rect::new(3854, 14, 4906, 1906)),
            "the portrait panel is at 100 percent, so the padding is literal"
        );

        state.scale_padding_with_dpi = false;
        state.retile().unwrap();
        assert_eq!(
            state.rect_for_window(WindowId(1)),
            Some(Rect::new(14, 14, 3826, 2146))
        );
    }

    #[test]
    fn a_destroyed_window_still_leaves_the_model_while_paused() {
        let mut state = with_windows(2);
        state.toggle_pause().unwrap();
        assert!(state.remove_window(WindowId(2)).unwrap().is_empty());
        assert!(!state.is_managed(WindowId(2)));
    }

    #[test]
    fn unpausing_retiles_everything() {
        let mut state = with_windows(2);
        state.toggle_pause().unwrap();
        let changes = state.toggle_pause().unwrap();
        assert!(!state.is_paused);
        assert!(!changes.retiled.is_empty());
        assert!(changes.show.contains(&WindowId(1)));
    }

    #[test]
    fn turning_tiling_off_leaves_the_windows_where_they_are() {
        let mut state = with_windows(2);
        state.toggle_tiling().unwrap();
        assert!(!state.workspace(0, 0).unwrap().tile);
        assert!(state.workspace(0, 0).unwrap().latest_layout().is_empty());
        state.toggle_tiling().unwrap();
        assert_eq!(state.workspace(0, 0).unwrap().latest_layout().len(), 2);
    }

    // -- the hotkeys the user actually has ----------------------------------

    #[test]
    fn every_command_in_the_whkdrc_runs() {
        let mut state = with_windows(3);
        state.window_hiding_behaviour = HidingBehaviour::Cloak;

        for direction in Direction::ALL {
            state.focus_direction(direction).unwrap();
        }
        for direction in Direction::ALL {
            state.move_direction(direction).unwrap();
        }
        for axis in [Axis::Horizontal, Axis::Vertical] {
            for sizing in [Sizing::Increase, Sizing::Decrease] {
                state.resize_axis(axis, sizing).unwrap();
            }
        }
        state.toggle_float().unwrap();
        state.toggle_float().unwrap();
        state.toggle_maximize().unwrap();
        state.toggle_maximize().unwrap();
        state.toggle_monocle().unwrap();
        state.toggle_monocle().unwrap();
        state.minimize_focused_window().unwrap();
        state.close_focused_window().unwrap();
        state.cycle_layout(CycleDirection::Next).unwrap();
        state.flip_layout(Axis::Horizontal).unwrap();
        state.flip_layout(Axis::Vertical).unwrap();
        state.cycle_workspace(CycleDirection::Previous).unwrap();
        state.cycle_workspace(CycleDirection::Next).unwrap();
        state.focus_last_workspace().unwrap();
        for idx in 0..9 {
            state.focus_workspace(idx).unwrap();
        }
        state.focus_workspace(0).unwrap();
        for idx in 0..9 {
            state.move_to_workspace(idx, true).unwrap();
        }
        state.toggle_pause().unwrap();
        state.toggle_pause().unwrap();
        state.retile().unwrap();

        // Nothing was lost along the way.
        assert_eq!(state.all_window_ids().count(), 2, "one was minimized");
    }

    // -- drop swap ----------------------------------------------------------

    fn container_ids(state: &State, monitor: usize, workspace: usize) -> Vec<WindowId> {
        state
            .workspace(monitor, workspace)
            .unwrap()
            .containers()
            .iter()
            .filter_map(Container::focused_window_id)
            .collect()
    }

    #[test]
    fn a_point_hit_tests_the_tiles_of_the_focused_workspace() {
        let state = with_windows(2);
        assert_eq!(state.container_at_point(0, 10, 10), Some(0));
        assert_eq!(state.container_at_point(0, 1000, 500), Some(1));
        assert_eq!(state.container_at_point(0, 5000, 10), None, "off the tiles");
        assert_eq!(state.container_at_point(1, 2000, 10), None, "no containers");
        assert_eq!(state.container_at_point(9, 10, 10), None, "no monitor");
    }

    #[test]
    fn dropping_a_window_on_another_tile_swaps_the_two_containers() {
        let mut state = with_windows(2);
        assert_eq!(container_ids(&state, 0, 0), vec![WindowId(1), WindowId(2)]);

        let changes = state.swap_window_at_point(WindowId(1), 1000, 500).unwrap();

        assert_eq!(container_ids(&state, 0, 0), vec![WindowId(2), WindowId(1)]);
        assert_eq!(changes.retiled, vec![crate::model::WorkspaceRef::new(0, 0)]);
        assert_eq!(
            state.rect_for_window(WindowId(1)),
            Some(Rect::new(960, 0, 1920, 1080)),
            "the dragged window took the tile it was dropped on"
        );
        assert_eq!(
            state.workspace(0, 0).unwrap().focused_container_idx(),
            1,
            "the focus follows the dragged container"
        );
    }

    #[test]
    fn dropping_a_window_on_its_own_tile_only_retiles() {
        let mut state = with_windows(3);
        let before = container_ids(&state, 0, 0);
        let rect = state.rect_for_window(WindowId(1)).unwrap();

        let changes = state
            .swap_window_at_point(WindowId(1), rect.left + 5, rect.top + 5)
            .unwrap();

        assert_eq!(container_ids(&state, 0, 0), before, "nothing moved");
        assert_eq!(changes.retiled, vec![crate::model::WorkspaceRef::new(0, 0)]);
        assert!(changes.show.is_empty() && changes.hide.is_empty());
    }

    #[test]
    fn dropping_a_window_off_every_monitor_snaps_it_back() {
        let mut state = with_windows(2);
        let before = container_ids(&state, 0, 0);

        let changes = state.swap_window_at_point(WindowId(1), -500, -500).unwrap();

        assert_eq!(container_ids(&state, 0, 0), before);
        assert_eq!(changes.retiled, vec![crate::model::WorkspaceRef::new(0, 0)]);
    }

    #[test]
    fn dropping_a_window_on_free_space_of_its_own_monitor_snaps_it_back() {
        let mut state = state();
        state.default_workspace_padding = 200;
        state.add_window(Window::new(1)).unwrap();
        let before = container_ids(&state, 0, 0);

        // The workspace padding leaves a margin that belongs to no tile.
        let changes = state.swap_window_at_point(WindowId(1), 5, 5).unwrap();

        assert_eq!(container_ids(&state, 0, 0), before);
        assert_eq!(changes.retiled, vec![crate::model::WorkspaceRef::new(0, 0)]);
    }

    #[test]
    fn dropping_a_window_on_another_monitor_moves_it_there() {
        let mut state = with_windows(2);
        state.add_window_to(1, 0, Window::new(5)).unwrap();
        state.add_window_to(1, 0, Window::new(6)).unwrap();
        let target = state.rect_for_window(WindowId(5)).unwrap();

        let changes = state
            .swap_window_at_point(WindowId(1), target.left + 5, target.top + 5)
            .unwrap();

        assert_eq!(container_ids(&state, 0, 0), vec![WindowId(2)]);
        assert_eq!(
            container_ids(&state, 1, 0),
            vec![WindowId(1), WindowId(5), WindowId(6)],
            "inserted at the container it was dropped on"
        );
        assert!(changes.focused_monitor_changed);
        assert_eq!(state.focused_monitor_idx(), 1);
        assert!(state.visible_window_ids().contains(&WindowId(1)));
        assert_eq!(changes.retiled.len(), 2);
    }

    #[test]
    fn dropping_a_window_on_the_free_space_of_another_monitor_appends_it() {
        let mut state = with_windows(2);
        state.add_window_to(1, 0, Window::new(5)).unwrap();
        state.default_workspace_padding = 400;
        state.retile().unwrap();

        let changes = state.swap_window_at_point(WindowId(1), 1925, 5).unwrap();

        assert_eq!(
            container_ids(&state, 1, 0),
            vec![WindowId(5), WindowId(1)],
            "a drop on free space goes to the back"
        );
        assert!(!changes.retiled.is_empty());
    }

    #[test]
    fn dropping_a_floating_window_changes_nothing() {
        let mut state = with_windows(2);
        state.float_window(WindowId(1)).unwrap();
        let changes = state.swap_window_at_point(WindowId(1), 1000, 500).unwrap();
        assert!(changes.is_empty());
        assert_eq!(container_ids(&state, 0, 0), vec![WindowId(2)]);
    }

    #[test]
    fn dropping_an_unmanaged_window_is_an_error_and_a_paused_drop_does_nothing() {
        let mut state = with_windows(2);
        assert_eq!(
            state
                .swap_window_at_point(WindowId(99), 10, 10)
                .unwrap_err(),
            Error::WindowNotFound(WindowId(99))
        );
        state.is_paused = true;
        assert!(
            state
                .swap_window_at_point(WindowId(1), 1000, 500)
                .unwrap()
                .is_empty()
        );
        assert_eq!(container_ids(&state, 0, 0), vec![WindowId(1), WindowId(2)]);
    }

    // -- monitor reconciliation ---------------------------------------------

    // -- regressions --------------------------------------------------------

    #[test]
    fn minimizing_the_visible_window_of_a_stack_shows_the_one_underneath() {
        let mut state = with_windows(3);
        state.stack(Direction::Left).unwrap();
        assert_eq!(state.visible_window_ids(), vec![WindowId(3), WindowId(2)]);

        let changes = state.minimize_focused_window().unwrap();

        assert_eq!(changes.minimize, vec![WindowId(3)]);
        assert_eq!(
            changes.show,
            vec![WindowId(1)],
            "the window the stack now shows is still cloaked: {changes:?}"
        );
        assert_eq!(state.visible_window_ids(), vec![WindowId(1), WindowId(2)]);
    }

    #[test]
    fn minimizing_a_maximized_window_takes_it_out_of_the_maximized_state() {
        let mut state = with_windows(2);
        state.toggle_maximize().unwrap();

        let changes = state.minimize_focused_window().unwrap();

        assert_eq!(changes.minimize, vec![WindowId(2)]);
        assert_eq!(
            changes.restore,
            vec![WindowId(2)],
            "the real window is still SW_SHOWMAXIMIZED: {changes:?}"
        );
        assert!(!state.workspace(0, 0).unwrap().is_maximized());
    }

    #[test]
    fn tiling_a_floating_window_over_a_maximize_keeps_it_on_screen() {
        let mut state = with_windows(2);
        state.toggle_float().unwrap();
        state.focus_window(WindowId(1)).unwrap();
        state.toggle_maximize().unwrap();
        state.focus_window(WindowId(2)).unwrap();

        let changes = state.toggle_float().unwrap();

        assert!(
            !changes.hide.contains(&WindowId(2)),
            "the window the key was pressed on went off screen: {changes:?}"
        );
        assert_eq!(focused(&state), Some(WindowId(2)));
        assert!(!state.workspace(0, 0).unwrap().is_maximized());
        assert_eq!(changes.restore, vec![WindowId(1)]);
    }

    #[test]
    fn floating_a_maximized_window_takes_it_out_of_the_maximized_state() {
        let mut state = with_windows(2);
        state.toggle_maximize().unwrap();

        let changes = state.float_window(WindowId(2)).unwrap();

        assert_eq!(
            changes.restore,
            vec![WindowId(2)],
            "the real window is still SW_SHOWMAXIMIZED: {changes:?}"
        );
        assert!(!state.workspace(0, 0).unwrap().is_maximized());
        assert_eq!(state.workspace(0, 0).unwrap().floating_windows().len(), 1);
    }

    #[test]
    fn focusing_a_window_while_paused_leaves_the_model_alone() {
        let mut state = with_windows(1);
        state.focus_workspace(1).unwrap();
        state.add_window(Window::new(2)).unwrap();
        state.toggle_pause().unwrap();

        let changes = state.focus_window(WindowId(1)).unwrap();

        assert!(changes.is_empty(), "{changes:?}");
        assert_eq!(
            state.focused_indices().unwrap(),
            (0, 1),
            "a paused manager keeps the workspace it had"
        );
    }

    #[test]
    fn moving_a_floating_window_to_another_monitor_leaves_the_tiled_ones_alone() {
        let mut state = with_windows(2);
        state.toggle_float().unwrap();

        let changes = state.move_to_monitor(1, true).unwrap();

        assert!(changes.is_empty(), "{changes:?}");
        assert_eq!(container_ids(&state, 0, 0), vec![WindowId(1)]);
        assert!(state.workspace(1, 0).unwrap().is_empty());
        assert_eq!(focused(&state), Some(WindowId(2)));
    }

    #[test]
    fn moving_a_monocled_window_to_another_workspace_leaves_the_ring_alone() {
        let mut state = with_windows(2);
        state.toggle_monocle().unwrap();

        let changes = state.move_to_workspace(1, false).unwrap();

        assert!(changes.is_empty(), "{changes:?}");
        assert!(state.workspace(0, 1).unwrap().is_empty());
        assert_eq!(container_ids(&state, 0, 0), vec![WindowId(1)]);
    }

    #[test]
    fn promoting_while_a_floating_window_is_focused_moves_nothing() {
        let mut state = with_windows(3);
        state.toggle_float().unwrap();

        let changes = state.promote().unwrap();

        assert!(changes.is_empty(), "{changes:?}");
        assert_eq!(container_ids(&state, 0, 0), vec![WindowId(1), WindowId(2)]);
    }

    #[test]
    fn resizing_while_a_floating_window_is_focused_leaves_the_tiles_alone() {
        let mut state = with_windows(3);
        state.toggle_float().unwrap();

        let changes = state
            .resize_axis(Axis::Horizontal, Sizing::Increase)
            .unwrap();

        assert!(changes.is_empty(), "{changes:?}");
        assert_eq!(state.workspace(0, 0).unwrap().resize_dimension(0), None);
    }

    #[test]
    fn stacking_while_a_floating_window_is_focused_leaves_the_stacks_alone() {
        let mut state = with_windows(3);
        state.toggle_float().unwrap();

        let changes = state.stack(Direction::Left).unwrap();

        assert!(changes.is_empty(), "{changes:?}");
        assert_eq!(container_ids(&state, 0, 0), vec![WindowId(1), WindowId(2)]);
    }

    #[test]
    fn a_window_moved_behind_a_maximized_one_never_takes_the_foreground() {
        let mut state = with_windows(1);
        // A swap refuses a maximized destination; an insert still goes behind it.
        state.cross_monitor_move_behaviour = MoveBehaviour::Insert;
        state.focus_monitor(1).unwrap();
        state.add_window(Window::new(2)).unwrap();
        state.toggle_maximize().unwrap();
        state.focus_monitor(0).unwrap();

        let changes = state.move_to_monitor(1, true).unwrap();

        assert!(changes.hide.contains(&WindowId(1)), "{changes:?}");
        assert_ne!(
            changes.focus,
            Some(WindowId(1)),
            "the daemon would cloak the window and then type into it: {changes:?}"
        );
    }

    #[test]
    fn a_floating_window_is_refiled_under_the_workspace_in_view() {
        let mut state = with_windows(2);
        state.float_window(WindowId(1)).unwrap();
        state.monitors_mut().get_mut(1).unwrap().focus_workspace(3);
        assert!(state.refile_floating(WindowId(1), 1, true).unwrap());
        assert_eq!(state.locate_window(WindowId(1)), Some((1, 3)));
        assert_eq!(focused(&state), Some(WindowId(1)));
        assert_eq!(
            state.workspace(0, 0).unwrap().focused_window_id(),
            Some(WindowId(2))
        );
        assert!(!state.refile_floating(WindowId(1), 1, true).unwrap());
    }

    #[test]
    fn refiling_without_the_focus_moves_no_focus() {
        let mut state = with_windows(3);
        state.float_window(WindowId(1)).unwrap();
        state.focus_window(WindowId(2)).unwrap();
        assert!(state.refile_floating(WindowId(1), 1, false).unwrap());
        assert_eq!(state.locate_window(WindowId(1)), Some((1, 0)));
        assert_eq!(focused(&state), Some(WindowId(2)));
    }

    #[test]
    fn only_a_floating_window_is_refiled_and_never_while_paused() {
        let mut state = with_windows(2);
        assert!(!state.refile_floating(WindowId(1), 1, true).unwrap());
        state.float_window(WindowId(1)).unwrap();
        assert!(state.refile_floating(WindowId(1), 7, true).is_err());
        state.is_paused = true;
        assert!(!state.refile_floating(WindowId(1), 1, true).unwrap());
        assert_eq!(state.locate_window(WindowId(1)), Some((0, 0)));
    }

    /// Lends a window to the other screen, does `meanwhile`, takes it back.
    fn row_after(state: &mut State, id: isize, meanwhile: impl FnOnce(&mut State)) -> Vec<isize> {
        let none = std::iter::empty();
        let (_, place) = state.lend_tile(WindowId(id), 1, false, none).unwrap();
        meanwhile(state);
        state
            .return_tile(WindowId(id), 0, place.as_ref(), false)
            .unwrap();
        let row = rows_of(state.workspace(0, 0).unwrap());
        row.into_iter().flatten().map(|id| id.0).collect()
    }

    #[test]
    fn a_tile_goes_back_beside_the_neighbours_it_had() {
        let mut state = with_windows(3);
        assert_eq!(row_after(&mut state, 3, |_| ()), [1, 2, 3]);
        // A tile that came to the front of the row does not come between.
        let front = |state: &mut State| {
            let workspace = state.workspace_mut(0, 0).unwrap();
            workspace.insert_window(0, Window::new(9));
        };
        assert_eq!(row_after(&mut state, 1, front), [9, 1, 2, 3]);
    }

    #[test]
    fn a_size_from_before_is_not_put_on_another_row() {
        let mut state = with_windows(3);
        let sized = Some(Rect::new(0, 0, 100, 0));
        let workspace = state.workspace_mut(0, 0).unwrap();
        workspace.set_resize_dimension(1, sized);
        row_after(&mut state, 1, |state| {
            state.remove_window(WindowId(3)).unwrap();
            let workspace = state.workspace_mut(0, 0).unwrap();
            workspace.clear_resize_dimensions();
        });
        let workspace = state.workspace(0, 0).unwrap();
        assert_eq!(workspace.resize_dimension(1), None);
    }

    #[test]
    fn a_row_that_changed_since_another_tile_left_is_read_anew() {
        let mut state = with_windows(3);
        let none = std::iter::empty();
        let (_, first) = state.lend_tile(WindowId(1), 1, false, none).unwrap();
        // The two that stayed change places: 3, 2.
        let workspace = state.workspace_mut(0, 0).unwrap();
        let moved = workspace.remove_window(WindowId(3)).unwrap();
        workspace.insert_window(0, moved);
        let (_, second) = state
            .lend_tile(WindowId(2), 1, false, first.iter())
            .unwrap();
        state
            .return_tile(WindowId(2), 0, second.as_ref(), false)
            .unwrap();
        let row = rows_of(state.workspace(0, 0).unwrap());
        assert_eq!(row, [[WindowId(3)], [WindowId(2)]]);
    }

    #[test]
    fn a_tile_coming_back_with_the_keyboard_ends_a_maximize_there() {
        let mut state = with_windows(2);
        let none = std::iter::empty();
        let (_, place) = state.lend_tile(WindowId(1), 1, true, none).unwrap();
        // Meanwhile the other window is maximized on the first screen.
        state.focus_window(WindowId(2)).unwrap();
        state.toggle_maximize().unwrap();
        assert!(state.workspace(0, 0).unwrap().is_maximized());

        let changes = state
            .return_tile(WindowId(1), 0, place.as_ref(), true)
            .unwrap();
        let workspace = state.workspace(0, 0).unwrap();
        assert!(
            !workspace.is_maximized(),
            "the window with the keyboard went in behind a maximize: {changes:?}"
        );
        assert!(state.visible_window_ids().contains(&WindowId(1)));
        assert_eq!(focused(&state), Some(WindowId(1)));
        assert_eq!(changes.restore, vec![WindowId(2)], "{changes:?}");
    }

    #[test]
    fn focusing_a_window_under_a_maximize_releases_it() {
        let mut state = with_windows(3);
        state.toggle_maximize().unwrap();
        let changes = state.focus_window(WindowId(1)).unwrap();
        assert!(!state.workspace(0, 0).unwrap().is_maximized());
        assert_eq!(changes.restore, vec![WindowId(3)], "{changes:?}");
        assert!(changes.show.contains(&WindowId(1)), "{changes:?}");
        assert!(!changes.retiled.is_empty(), "{changes:?}");
        assert_eq!(focused(&state), Some(WindowId(1)));
    }

    #[test]
    fn focusing_a_window_under_a_monocle_ends_it() {
        let mut state = with_windows(3);
        state.toggle_monocle().unwrap();
        let changes = state.focus_window(WindowId(1)).unwrap();
        assert!(!state.workspace(0, 0).unwrap().is_monocle());
        assert!(changes.show.contains(&WindowId(1)), "{changes:?}");
        assert!(changes.restore.is_empty(), "{changes:?}");
        assert_eq!(focused(&state), Some(WindowId(1)));
    }

    #[test]
    fn focusing_a_window_in_view_leaves_a_maximize_and_a_monocle_alone() {
        for maximize in [true, false] {
            let mut state = with_windows(2);
            state.toggle_float().unwrap();
            state.focus_window(WindowId(1)).unwrap();
            if maximize {
                state.toggle_maximize().unwrap();
            } else {
                state.toggle_monocle().unwrap();
            }
            for id in [2, 1] {
                let changes = state.focus_window(WindowId(id)).unwrap();
                assert!(changes.retiled.is_empty(), "{changes:?}");
            }
            let workspace = state.workspace(0, 0).unwrap();
            assert!(workspace.is_maximized() || workspace.is_monocle());
        }
    }
}

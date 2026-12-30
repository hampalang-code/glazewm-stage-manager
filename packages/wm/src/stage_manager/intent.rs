use std::time::Instant;

use anyhow::Result;
use tracing::warn;
use uuid::Uuid;
use wm_common::{
  DisplayState, InvokeCommand, InvokeFocusCommand, StageManagerConfig,
  WindowState, WmEvent,
};

use crate::{
  commands::{
    container::set_focused_descendant,
    general::{platform_sync, window_frame_rect},
    window::update_window_state,
  },
  models::{RootContainer, WindowContainer},
  stage_manager::StageManager,
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm::WindowManager,
  wm_state::WmState,
};

/// An interaction with a card in the stage manager strip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StageIntent {
  /// Switch the monitor's displayed workspace to the card's stage:
  /// restore all windows of the card, minimize the visible windows of
  /// every other application, and focus the card's front window.
  SwitchToCard {
    /// Applications of the card; their visible windows stay visible.
    app_keys: Vec<String>,

    /// IDs of the card's windows, front window first; the front window
    /// is focused after all windows are restored.
    window_ids: Vec<Uuid>,
  },

  /// Close all windows of a card.
  CloseWindows {
    /// IDs of the card's windows, front window first.
    window_ids: Vec<Uuid>,
  },

  /// Add a card to the stage: restore all windows of the card, focus its
  /// front window, minimize nothing, and group the card's stage
  /// applications with every application that has a visible window in
  /// the card's workspace.
  AddToStage {
    /// Applications of the card's stage (the whole group of a group
    /// card, or the single application of any other card).
    app_keys: Vec<String>,

    /// IDs of the card's windows, front window first.
    window_ids: Vec<Uuid>,
  },

  /// Ungroup the applications of a card, giving each its own card again.
  UngroupCard {
    /// Applications of the card.
    app_keys: Vec<String>,
  },
}

/// Plans the commands an intent runs on the WM thread, in order: each
/// command paired with the subject container ID it applies to (if any).
///
/// `SwitchToCard` first minimizes every visible window of the card's
/// workspace that belongs to another application (`SetMinimized`), then
/// restores the card's windows back to front (`ToggleMinimized`), so that
/// the front window's native restore is the last foreground grab, and
/// focuses the front window. The minimizes come first so that the stage
/// switches without an intermediate layout in which the outgoing and the
/// incoming windows share the screen: a minimize is asynchronous (the
/// window's WM state only becomes `Minimized` when its OS event arrives),
/// but while it is pending the window takes no part in the tiling layout
/// and is never repositioned (`PendingMinimize`), and a redraw never
/// restores it (`needs_native_restore`). The restored windows are laid
/// out at their final rects at once. `AddToStage` runs the same restores
/// and focus, without the minimizes. `CloseWindows` closes every window
/// that is still in the tree, in order. The card's workspace is the
/// workspace of its first window that is still in the tree; windows that
/// are gone are skipped, and an intent whose windows are all gone yields
/// no commands. Ungrouping changes no window and yields no commands.
pub fn commands_for(
  state: &WmState,
  intent: &StageIntent,
) -> Vec<(InvokeCommand, Option<Uuid>)> {
  match intent {
    StageIntent::SwitchToCard {
      app_keys,
      window_ids,
    } => switch_commands(state, app_keys, window_ids),
    StageIntent::CloseWindows { window_ids } => window_ids
      .iter()
      .filter(|window_id| state.container_by_id(**window_id).is_some())
      .map(|window_id| (InvokeCommand::Close, Some(*window_id)))
      .collect(),
    StageIntent::AddToStage { window_ids, .. } => {
      restore_commands(&card_windows_in_tree(state, window_ids))
    }
    StageIntent::UngroupCard { .. } => Vec::new(),
  }
}

/// Applications a card is grouped with when it is added to the stage: the
/// sorted, deduplicated `process_name`s of every window of the card's
/// workspace whose state is not `Minimized`.
///
/// The card's workspace is the workspace of its first window that is
/// still in the tree (`window_ids` order, so the front window when it
/// exists). A card without such a window has no workspace and yields no
/// applications.
pub fn stage_group_keys(
  root: &RootContainer,
  window_ids: &[Uuid],
) -> Vec<String> {
  let Some(workspace) =
    front_window(root, window_ids).and_then(|window| window.workspace())
  else {
    return Vec::new();
  };

  let mut keys: Vec<String> = workspace
    .descendant_focus_order()
    .filter_map(|container| container.as_window_container().ok())
    .filter(|window| window.state() != WindowState::Minimized)
    .map(|window| window.native_properties().process_name)
    .collect();

  keys.sort();
  keys.dedup();
  keys
}

/// The first window of `window_ids` (front window order) that is still in
/// the container tree under `root`.
fn front_window(
  root: &RootContainer,
  window_ids: &[Uuid],
) -> Option<WindowContainer> {
  window_ids.iter().find_map(|window_id| {
    root
      .self_and_descendants()
      .find(|container| container.id() == *window_id)
      .and_then(|container| container.as_window_container().ok())
  })
}

/// Windows of the card that are still in the container tree, front window
/// first.
fn card_windows_in_tree(
  state: &WmState,
  window_ids: &[Uuid],
) -> Vec<WindowContainer> {
  window_ids
    .iter()
    .filter_map(|window_id| state.container_by_id(*window_id))
    .filter_map(|container| container.as_window_container().ok())
    .collect()
}

/// The strip the card with the windows `window_ids` is shown on: the
/// monitor of its first window that is still in the tree.
fn card_strip(
  root: &RootContainer,
  window_ids: &[Uuid],
) -> Option<String> {
  front_window(root, window_ids)
    .and_then(|window| StageManager::strip_of(&window))
}

/// The strip the card of the applications `app_keys` is shown on: the
/// monitor of its first minimized window in the tree.
fn card_strip_of_apps(
  root: &RootContainer,
  app_keys: &[String],
) -> Option<String> {
  root
    .descendants()
    .filter_map(|container| container.as_window_container().ok())
    .filter(|window| window.state() == WindowState::Minimized)
    .find(|window| {
      app_keys.contains(&window.native_properties().process_name)
    })
    .and_then(|window| StageManager::strip_of(&window))
}

/// Plans the restore half of a stage switch: the card's windows are
/// unminimized back to front (`ToggleMinimized`), so that the front
/// window's native restore is the last foreground grab, and the first
/// (front) window is focused. Yields no command without a window.
fn restore_commands(
  card_windows: &[WindowContainer],
) -> Vec<(InvokeCommand, Option<Uuid>)> {
  let Some(front) = card_windows.first() else {
    return Vec::new();
  };

  let mut commands: Vec<(InvokeCommand, Option<Uuid>)> = card_windows
    .iter()
    .rev()
    .map(|window| (InvokeCommand::ToggleMinimized, Some(window.id())))
    .collect();

  commands.push((
    InvokeCommand::Focus(InvokeFocusCommand {
      container_id: Some(front.id()),
      ..InvokeFocusCommand::default()
    }),
    None,
  ));

  commands
}

/// Plans a stage switch to the card with the given applications and
/// windows (front window first).
///
/// The card's workspace is the workspace of its first window that is
/// still in the tree; without such a window nothing happens. First every
/// other visible window of the workspace whose application is not one of
/// the card's is minimized, then the card's windows are unminimized back
/// to front and the first window still in the tree (the front window,
/// normally) is focused (see [`commands_for`]).
fn switch_commands(
  state: &WmState,
  app_keys: &[String],
  window_ids: &[Uuid],
) -> Vec<(InvokeCommand, Option<Uuid>)> {
  let card_windows = card_windows_in_tree(state, window_ids);

  let Some(front) = card_windows.first() else {
    return Vec::new();
  };

  let Some(workspace) = front.workspace() else {
    return Vec::new();
  };

  let mut commands: Vec<(InvokeCommand, Option<Uuid>)> = workspace
    .descendant_focus_order()
    .filter_map(|container| container.as_window_container().ok())
    .filter(|window| window.state() != WindowState::Minimized)
    .filter(|window| {
      !app_keys.contains(&window.native_properties().process_name)
    })
    .map(|window| (InvokeCommand::SetMinimized, Some(window.id())))
    .collect();

  commands.extend(restore_commands(&card_windows));

  commands
}

/// Whether a window is entering the stage: a `Tiling` or `Fullscreen`
/// window that is visible on its monitor's displayed workspace.
///
/// This is the state-only half of [`is_entering`]: it ignores whether the
/// WM finished its initial population, so `StageManager::sync` can use it
/// to drop entering marks of windows that stopped qualifying.
pub(crate) fn is_entering_window(window: &WindowContainer) -> bool {
  let is_tiling_or_fullscreen = matches!(
    window.state(),
    WindowState::Tiling | WindowState::Fullscreen(_)
  );

  is_tiling_or_fullscreen
    && window
      .workspace()
      .is_some_and(|workspace| workspace.is_displayed())
}

/// Whether a window that becomes visible on the stage is **entering** it:
/// a `Tiling` or `Fullscreen` window of a displayed workspace, once the WM
/// has finished its initial population, while the stage manager is
/// enabled and the WM is not paused.
///
/// Entering windows become the stage when they receive focus (see
/// [`windows_to_minimize_for`]); floating windows, minimized windows,
/// windows on hidden workspaces and the windows managed during startup
/// never enter.
pub fn is_entering(
  state: &WmState,
  window: &WindowContainer,
  stage_manager: &StageManagerConfig,
) -> bool {
  stage_manager.enabled
    && state.has_initialized()
    && !state.is_paused
    && is_entering_window(window)
}

/// Plans the switch of an entering window becoming the stage: every other
/// visible window of the entering window's workspace whose application is
/// not in its group, in focus order.
///
/// Windows of the entering window's own application and of its
/// [`StageManager::group_of`](crate::stage_manager::StageManager::group_of)
/// group stay; minimized windows, hidden windows, windows whose minimize
/// is pending and windows on other workspaces are not included.
/// Floating windows of other applications are included. The entering
/// window itself is never included.
pub fn windows_to_minimize_for(
  state: &WmState,
  window: &WindowContainer,
) -> Vec<WindowContainer> {
  let Some(workspace) = window.workspace() else {
    return Vec::new();
  };

  let app_key = window.native_properties().process_name;
  let now = Instant::now();

  let mut kept_app_keys: Vec<String> = state
    .stage_manager
    .group_of(&app_key)
    .map_or_else(|| vec![app_key], <[String]>::to_vec);
  kept_app_keys.dedup();

  workspace
    .descendant_focus_order()
    .filter_map(|container| container.as_window_container().ok())
    .filter(|other| other.id() != window.id())
    .filter(|other| other.state() != WindowState::Minimized)
    .filter(|other| {
      !matches!(
        other.display_state(),
        DisplayState::Hidden | DisplayState::Hiding
      )
    })
    .filter(|other| !other.is_minimize_pending(now))
    .filter(|other| {
      !kept_app_keys.contains(&other.native_properties().process_name)
    })
    .collect()
}

/// Switches the stage to an entering window that received focus: every
/// other visible window of its workspace outside its group is minimized
/// (`SetMinimized` semantics) and the focus override is restarted, like
/// the minimize step of a card click.
///
/// The minimized windows are recorded beforehand
/// ([`StageManager::note_switch_minimized`](crate::stage_manager::StageManager::note_switch_minimized)),
/// so their minimize keeps their applications in their groups, and the
/// cards they create take the slot of the card the entering window came
/// from, when it did ([`StageManager::expect_card_swap`]). The strips see
/// the switch in one snapshot
/// ([`StageManager::hold_snapshots`](crate::stage_manager::StageManager::hold_snapshots)).
/// Focus stays on the entering window. The caller syncs the WM afterwards.
pub fn switch_stage_to_entering(
  state: &mut WmState,
  window: &WindowContainer,
  config: &UserConfig,
) -> Result<()> {
  let to_minimize = windows_to_minimize_for(state, window);

  if to_minimize.is_empty() {
    state.stage_manager.release_snapshots();
    return Ok(());
  }

  let window_ids: Vec<Uuid> =
    to_minimize.iter().map(WindowContainer::id).collect();
  state.stage_manager.note_switch_minimized(&window_ids);
  state.stage_manager.hold_snapshots();
  state.stage_manager.expect_card_swap(&to_minimize);

  for other in to_minimize {
    update_window_state(other, WindowState::Minimized, state, config)?;
  }

  state.stage_manager.release_snapshots();

  state.unmanaged_or_minimized_timestamp = Some(Instant::now());

  Ok(())
}

/// A newly managed window that enters the stage: when it already is the
/// WM's focused container or holds the OS foreground, the stage switches
/// to it right here — inside `manage_window`, before the event's
/// `platform_sync` — so its very first layout is the final one (the other
/// applications' windows are minimized at once and, pending, take no part
/// in it, see [`enter_stage`]). Otherwise its mark is stored as for any
/// entering window, and its focus event (or the foreground re-check)
/// switches the stage.
pub fn window_managed(
  window: &WindowContainer,
  state: &mut WmState,
  config: &UserConfig,
) {
  #[cfg(target_os = "windows")]
  let foreground = state.dispatcher.focused_window().ok();
  #[cfg(not(target_os = "windows"))]
  let foreground: Option<wm_platform::NativeWindow> = None;

  enter_stage(window, state, config, foreground.as_ref());
}

/// Records a window that entered the stage ([`is_entering`]).
///
/// When the window already is the WM's focused container or holds the OS
/// foreground (`foreground`), the stage switches to it right away — the
/// window takes the WM focus first if needed — so no entering mark is
/// left for a later focus event to switch a second time. Otherwise the
/// mark is stored: the window's next accepted focus event
/// (`handle_window_focused`) or the foreground re-check
/// ([`recheck_entering_windows`]) switches the stage.
///
/// Note that `manage_window` makes a newly managed window the WM's
/// focused container for its window rules, so in practice every new
/// entering window switches at once; the mark remains for a window whose
/// rules moved the focus elsewhere.
fn enter_stage(
  window: &WindowContainer,
  state: &mut WmState,
  config: &UserConfig,
  foreground: Option<&wm_platform::NativeWindow>,
) {
  if !is_entering(state, window, &config.value.stage_manager) {
    return;
  }

  let is_focused = state
    .focused_container()
    .is_some_and(|focused| focused.id() == window.id());
  // `native()` lends a `Ref`; compare through a borrowed temporary so
  // nothing below holds it.
  let is_foreground =
    foreground.is_some_and(|foreground| *foreground == *window.native());

  if !(is_focused || is_foreground) {
    state.stage_manager.note_entering(window.id());
    return;
  }

  if !is_focused {
    focus_activated_window(window, state);
  }

  if let Err(err) = switch_stage_to_entering(state, window, config) {
    warn!("Could not switch the stage to {window}: {err}");
  }
}

/// Records a window that was restored from `Minimized` on the WM thread.
///
/// - The window enters the stage when it qualifies ([`is_entering`]). An
///   OS-initiated restore (taskbar, Alt+Tab) activates the window in the
///   OS before its `MinimizeEnded` event arrives, and the foreground event
///   does not always reach the WM (a taskbar restore was observed to
///   deliver only `MinimizeEnded`): when the window already is the focused
///   container or holds the OS foreground it takes the focus (if needed)
///   and the stage switches here, otherwise its next focus event switches
///   it ([`enter_stage`]).
/// - On a displayed workspace its picture flies out of its card
///   ([`StageManager::fly_from_card`]). A WM-initiated restore (the window
///   is still natively minimized, or still cloaked as a live card)
///   additionally defers the native side until the flight lands
///   ([`StageManager::defer_restore`]); an OS-initiated restore (the OS
///   already showed the window, e.g. from the taskbar or Alt+Tab) only
///   plays the flight over the visible window.
pub fn window_restored(
  window: &WindowContainer,
  state: &mut WmState,
  config: &UserConfig,
) {
  #[cfg(target_os = "windows")]
  let foreground = state.dispatcher.focused_window().ok();
  #[cfg(not(target_os = "windows"))]
  let foreground: Option<wm_platform::NativeWindow> = None;

  window_restored_with_foreground(
    window,
    state,
    config,
    foreground.as_ref(),
  );
}

/// [`window_restored`] with the OS foreground window passed in, so the
/// decision can be tested without a real desktop.
pub(crate) fn window_restored_with_foreground(
  window: &WindowContainer,
  state: &mut WmState,
  config: &UserConfig,
  foreground: Option<&wm_platform::NativeWindow>,
) {
  // The window stops being a card here, whatever happens below.
  let was_live_card = state.stage_manager.take_live_card(window.id());

  // A card whose last minimized window returns to the stage hands its
  // slot to the applications the switch minimizes; the strips see the
  // exchange in one snapshot.
  if is_entering(state, window, &config.value.stage_manager)
    && card_leaves_with(state, window)
  {
    state.stage_manager.vacate_window_card(window);
    state.stage_manager.hold_snapshots();
  }

  enter_stage(window, state, config, foreground);

  let Some(workspace) = window.workspace() else {
    return;
  };

  if !workspace.is_displayed() {
    return;
  }

  let Some(device_name) = window
    .monitor()
    .map(|monitor| monitor.native_properties().device_name)
  else {
    return;
  };

  let to_rect = match window_frame_rect(window) {
    Ok(rect) => rect,
    Err(err) => {
      warn!("Could not compute the restore flight of {window}: {err}");
      return;
    }
  };

  // A WM-initiated restore leaves the window hidden while it flies, and
  // the landing shows it: natively minimized until then, or — for a live
  // card — natively restored but cloaked until the landing uncloaks it.
  // An OS-initiated restore has already shown the window.
  if was_live_card || window.native().is_minimized().unwrap_or(false) {
    state.stage_manager.defer_restore(window.id());
  }

  state
    .stage_manager
    .fly_from_card(&device_name, window.id(), to_rect);
}

/// Whether the card leaves the strip with `window`: `window` is already
/// visible, and no other window of the card's stage applications is
/// minimized on its workspace. A card whose other windows are still
/// minimized keeps its slot.
fn card_leaves_with(state: &WmState, window: &WindowContainer) -> bool {
  let Some(workspace) = window.workspace() else {
    return false;
  };

  let key = state
    .stage_manager
    .card_key_of(&window.native_properties().process_name);

  let other_minimized = workspace
    .descendant_focus_order()
    .filter_map(|container| container.as_window_container().ok())
    .filter(|other| other.state() == WindowState::Minimized)
    .any(|other| {
      state
        .stage_manager
        .card_key_of(&other.native_properties().process_name)
        == key
    });

  !other_minimized
}

/// Re-checks the entering windows against the OS foreground, run by the
/// WM loop `ENTERING_RECHECK_DELAY` after a mark was stored.
///
/// The OS can activate a restored window (a taskbar click) without a
/// foreground event reaching the WM — observed on the real desktop: the
/// foreground moved, only `MinimizeEnded` was delivered — and at the time
/// of that event the activation may not have happened yet. Every marked
/// window that now is the focused container or the OS foreground takes
/// the focus (if needed) and switches the stage; the other marks keep
/// waiting for their focus event.
pub fn recheck_entering_windows(state: &mut WmState, config: &UserConfig) {
  #[cfg(target_os = "windows")]
  let foreground = state.dispatcher.focused_window().ok();
  #[cfg(not(target_os = "windows"))]
  let foreground: Option<wm_platform::NativeWindow> = None;

  recheck_entering_windows_with_foreground(
    state,
    config,
    foreground.as_ref(),
  );
}

/// [`recheck_entering_windows`] with the OS foreground window passed in,
/// so the decision can be tested without a real desktop.
pub(crate) fn recheck_entering_windows_with_foreground(
  state: &mut WmState,
  config: &UserConfig,
  foreground: Option<&wm_platform::NativeWindow>,
) {
  for window_id in
    state.stage_manager.entering_windows().collect::<Vec<_>>()
  {
    let Some(window) = state
      .container_by_id(window_id)
      .and_then(|container| container.as_window_container().ok())
    else {
      continue;
    };

    let is_focused = state
      .focused_container()
      .is_some_and(|focused| focused.id() == window_id);
    let is_foreground =
      foreground.is_some_and(|foreground| *foreground == *window.native());

    if !(is_focused || is_foreground) {
      continue;
    }

    state.stage_manager.take_entering(window_id);

    if !is_focused {
      focus_activated_window(&window, state);
    }

    if let Err(err) = switch_stage_to_entering(state, &window, config) {
      warn!("Could not switch the stage to {window}: {err}");
    }
  }

  state.stage_manager.drop_entering_recheck();
}

/// Makes a window the WM's focused container after the OS activated it
/// without a foreground event reaching the WM (a taskbar restore, a newly
/// managed window that already holds the foreground): mirrors the
/// manual-focus path of `handle_window_focused` (focus state and sync,
/// focus effects, workspace z-order, `FocusChanged` event).
fn focus_activated_window(window: &WindowContainer, state: &mut WmState) {
  set_focused_descendant(&window.clone().into(), None);
  state.is_focus_synced = true;
  state.pending_sync.queue_focused_effect_update();

  if let Some(workspace) = window.workspace() {
    state.pending_sync.queue_workspace_to_reorder(workspace);
  }

  if let Ok(focused_container) = window.to_dto() {
    state.emit_event(WmEvent::FocusChanged { focused_container });
  }
}

/// Runs a strip intent on the WM thread.
///
/// Switching and closing run the commands planned by [`commands_for`]
/// one after another. A switch minimizes the other applications' windows
/// first; each command is followed by a `platform_sync`, so the layout
/// the restores produce already excludes the pending minimizes — the
/// outgoing windows keep their rects until they vanish and the restored
/// ones appear at their final rects, with no intermediate layout shared
/// between them. Adding a card to the stage groups its applications
/// with the applications that have a visible window in the card's
/// workspace (taken from the tree before the restores run), runs the
/// restores and the focus, and syncs the strips. Ungrouping changes the
/// stage manager's groups and syncs the strips with the new snapshot.
///
/// After a stage switch, the focus override window is restarted: the
/// minimizes change the OS focus asynchronously, and within the next
/// 100 ms those focus events are reassigned to the WM's focus container
/// (see `handle_window_focused::should_override_focus`). The windows the
/// switch minimizes are recorded beforehand, so that their minimize does
/// not detach their applications from their groups.
pub fn apply_intent(
  intent: &StageIntent,
  wm: &mut WindowManager,
  config: &mut UserConfig,
) -> Result<()> {
  match intent {
    StageIntent::UngroupCard { app_keys } => {
      // The group card splits in place: the cards of its applications
      // take its slot, in the order their windows were minimized.
      if let Some(strip) =
        card_strip_of_apps(&wm.state.root_container, app_keys)
      {
        wm.state.stage_manager.vacate_card_slot(&strip, app_keys);
        let split: Vec<Vec<String>> =
          app_keys.iter().map(|key| vec![key.clone()]).collect();
        wm.state.stage_manager.expect_card_keys(&strip, split);
      }

      wm.state.stage_manager.ungroup(app_keys);
      sync_strips(wm, config)
    }
    StageIntent::AddToStage {
      app_keys,
      window_ids,
    } => {
      let visible_apps =
        stage_group_keys(&wm.state.root_container, window_ids);
      // The grouped card takes the dragged card's slot.
      if let Some(strip) = card_strip(&wm.state.root_container, window_ids)
      {
        wm.state.stage_manager.vacate_card_slot(&strip, app_keys);
        wm.state.stage_manager.group(app_keys, &visible_apps);
        let group_key = wm.state.stage_manager.card_key_of(&app_keys[0]);
        wm.state
          .stage_manager
          .expect_card_keys(&strip, vec![group_key]);
      } else {
        wm.state.stage_manager.group(app_keys, &visible_apps);
      }

      run_commands(intent, wm, config)?;
      sync_strips(wm, config)
    }
    StageIntent::SwitchToCard { .. }
    | StageIntent::CloseWindows { .. } => run_commands(intent, wm, config),
  }
}

/// Runs the commands planned for a stage switch, an add-to-stage or a
/// close, one after another.
///
/// A switch first records the windows its planned `SetMinimized`
/// commands will minimize, so their minimize events keep their
/// applications in their groups (see
/// `StageManager::window_minimized`), hands the clicked card's slot to
/// the cards the switch creates (see
/// `StageManager::vacate_card_slot`/`expect_card_swap`), and afterwards
/// restarts the focus override. The strips see the exchange in one
/// snapshot: the switch holds them while its windows are still a card
/// and releases them here. The windows a switch or an add-to-stage
/// restore form the stage themselves, so their entering marks are
/// dropped: their focus events never switch the stage again.
fn run_commands(
  intent: &StageIntent,
  wm: &mut WindowManager,
  config: &mut UserConfig,
) -> Result<()> {
  let commands = commands_for(&wm.state, intent);
  let is_switch = matches!(intent, StageIntent::SwitchToCard { .. });

  let restored_window_ids: &[Uuid] = match intent {
    StageIntent::SwitchToCard { window_ids, .. }
    | StageIntent::AddToStage { window_ids, .. } => window_ids,
    _ => &[],
  };

  if is_switch {
    let minimized: Vec<Uuid> = commands
      .iter()
      .filter(|(command, _)| {
        matches!(command, InvokeCommand::SetMinimized)
      })
      .filter_map(|(_, subject_container_id)| *subject_container_id)
      .collect();

    wm.state.stage_manager.note_switch_minimized(&minimized);
    wm.state.stage_manager.hold_snapshots();

    if let StageIntent::SwitchToCard {
      app_keys,
      window_ids,
    } = intent
    {
      if let Some(strip) = card_strip(&wm.state.root_container, window_ids)
      {
        wm.state.stage_manager.vacate_card_slot(&strip, app_keys);
      }
    }

    let windows: Vec<WindowContainer> = minimized
      .iter()
      .filter_map(|window_id| wm.state.container_by_id(*window_id))
      .filter_map(|container| container.as_window_container().ok())
      .collect();

    wm.state.stage_manager.expect_card_swap(&windows);
  }

  for (command, subject_container_id) in commands {
    wm.process_commands(&vec![command], subject_container_id, config)?;
  }

  wm.state.stage_manager.drop_entering(restored_window_ids);

  if is_switch {
    wm.state.unmanaged_or_minimized_timestamp = Some(Instant::now());
    wm.state.stage_manager.release_snapshots();
    sync_strips(wm, config)?;
  }

  Ok(())
}

/// Rebuilds the strip snapshots after the groups changed.
fn sync_strips(
  wm: &mut WindowManager,
  config: &mut UserConfig,
) -> Result<()> {
  platform_sync(&mut wm.state, config)
}

#[cfg(test)]
mod tests {
  use std::time::Instant;

  use tokio::sync::mpsc;
  use uuid::Uuid;
  use wm_common::{
    DisplayState, InvokeCommand, InvokeFocusCommand, StageManagerConfig,
    WindowState,
  };
  use wm_platform::{Dispatcher, NativeWindow, NativeWindowWindowsExt};

  use crate::{
    commands::container::{attach_container, set_focused_descendant},
    models::{
      Monitor, NonTilingWindow, RootContainer, TilingWindow,
      WindowContainer, Workspace,
    },
    stage_manager::intent::{
      commands_for, enter_stage, is_entering,
      recheck_entering_windows_with_foreground, stage_group_keys,
      window_restored, window_restored_with_foreground,
      windows_to_minimize_for, StageIntent,
    },
    traits::{CommonGetters, WindowGetters},
    user_config::UserConfig,
    wm_state::WmState,
  };

  /// Windows of the mock tree, see [`tree`].
  struct Tree {
    /// The WM state holding the tree.
    state: WmState,

    /// Minimized window of `alpha` (back layer of the card).
    a1: Uuid,

    /// Visible tiling window of `beta`.
    b1: Uuid,

    /// Minimized window of `alpha` (front layer of the card).
    a2: Uuid,

    /// Visible floating window of `gamma`.
    c1: Uuid,

    /// Visible tiling window of `beta` on another (stowed) workspace.
    b2: Uuid,
  }

  /// Builds a WM state with one monitor displaying workspace "1", which
  /// holds the `alpha` card (a1 and a2 minimized, a2 in front) next to
  /// the visible windows b1 (`beta`, tiling) and c1 (`gamma`, floating),
  /// and a stowed workspace "2" with b2 (`beta`, tiling).
  fn tree() -> Tree {
    let a1 = TilingWindow::mock()
      .title("a1".to_string())
      .process_name("alpha".to_string())
      .call();
    a1.set_state(WindowState::Minimized);
    let b1 = TilingWindow::mock()
      .title("b1".to_string())
      .process_name("beta".to_string())
      .call();
    let a2 = TilingWindow::mock()
      .title("a2".to_string())
      .process_name("alpha".to_string())
      .call();
    a2.set_state(WindowState::Minimized);
    let c1 = NonTilingWindow::mock()
      .title("c1".to_string())
      .process_name("gamma".to_string())
      .call();
    let b2 = TilingWindow::mock()
      .title("b2".to_string())
      .process_name("beta".to_string())
      .call();

    let displayed = Workspace::mock()
      .name("1".to_string())
      .tiling_containers(vec![
        a1.clone().into(),
        b1.clone().into(),
        a2.clone().into(),
      ])
      .non_tiling_windows(vec![c1.clone()])
      .call();
    let stowed = Workspace::mock()
      .name("2".to_string())
      .tiling_containers(vec![b2.clone().into()])
      .call();
    let monitor =
      Monitor::mock().workspaces(vec![displayed, stowed]).call();
    let root = RootContainer::new();
    attach_container(&monitor.clone().into(), &root.clone().into(), None)
      .unwrap();

    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let (exit_tx, _exit_rx) = mpsc::unbounded_channel();
    let mut state = WmState::new(Dispatcher::mock(), event_tx, exit_tx);
    state.root_container = root;

    Tree {
      state,
      a1: a1.id(),
      b1: b1.id(),
      a2: a2.id(),
      c1: c1.id(),
      b2: b2.id(),
    }
  }

  fn keys(values: &[&str]) -> Vec<String> {
    values.iter().map(ToString::to_string).collect()
  }

  /// Switching to the card first minimizes exactly the visible windows of
  /// the other applications in the card's workspace (in focus order), then
  /// restores the card's windows back to front and focuses the front
  /// window. Windows of other applications elsewhere are untouched.
  #[test]
  fn switch_to_card_minimizes_other_apps_then_restores_and_focuses() {
    let tree = tree();

    let commands = commands_for(
      &tree.state,
      &StageIntent::SwitchToCard {
        app_keys: keys(&["alpha"]),
        window_ids: vec![tree.a2, tree.a1],
      },
    );

    assert_eq!(
      commands,
      vec![
        (InvokeCommand::SetMinimized, Some(tree.b1)),
        (InvokeCommand::SetMinimized, Some(tree.c1)),
        (InvokeCommand::ToggleMinimized, Some(tree.a1)),
        (InvokeCommand::ToggleMinimized, Some(tree.a2)),
        (
          InvokeCommand::Focus(InvokeFocusCommand {
            container_id: Some(tree.a2),
            ..InvokeFocusCommand::default()
          }),
          None,
        ),
      ]
    );
  }

  /// A grouped card keeps the visible windows of all its applications:
  /// only the applications outside the card are minimized, before the
  /// card's windows are restored.
  #[test]
  fn switch_to_group_card_keeps_visible_windows_of_its_apps() {
    let tree = tree();

    // A visible `alpha` window joins the displayed workspace.
    let a3 = TilingWindow::mock()
      .title("a3".to_string())
      .process_name("alpha".to_string())
      .call();
    let displayed = tree
      .state
      .root_container
      .monitors()
      .pop()
      .unwrap()
      .displayed_workspace()
      .unwrap();
    attach_container(
      &a3.clone().into(),
      &displayed.clone().into(),
      Some(displayed.child_count()),
    )
    .unwrap();

    // b1 belongs to the group as well, so it stays visible.
    let commands = commands_for(
      &tree.state,
      &StageIntent::SwitchToCard {
        app_keys: keys(&["alpha", "beta"]),
        window_ids: vec![tree.a2, tree.a1],
      },
    );

    assert_eq!(
      commands,
      vec![
        (InvokeCommand::SetMinimized, Some(tree.c1)),
        (InvokeCommand::ToggleMinimized, Some(tree.a1)),
        (InvokeCommand::ToggleMinimized, Some(tree.a2)),
        (
          InvokeCommand::Focus(InvokeFocusCommand {
            container_id: Some(tree.a2),
            ..InvokeFocusCommand::default()
          }),
          None,
        ),
      ]
    );

    // Neither the visible `alpha` window nor `beta`'s window on the
    // stowed workspace is touched.
    for untouched in [a3.id(), tree.b2] {
      assert!(
        !commands
          .iter()
          .any(|(_, subject)| *subject == Some(untouched)),
        "window {untouched} must not be touched by the switch"
      );
    }
  }

  /// Card windows that are gone from the tree are skipped; when every
  /// window is gone the card has no workspace and nothing happens.
  #[test]
  fn switch_to_card_skips_missing_card_windows() {
    let tree = tree();
    let gone = Uuid::new_v4();

    let commands = commands_for(
      &tree.state,
      &StageIntent::SwitchToCard {
        app_keys: keys(&["alpha"]),
        window_ids: vec![gone, tree.a2],
      },
    );

    assert_eq!(
      commands,
      vec![
        (InvokeCommand::SetMinimized, Some(tree.b1)),
        (InvokeCommand::SetMinimized, Some(tree.c1)),
        (InvokeCommand::ToggleMinimized, Some(tree.a2)),
        (
          InvokeCommand::Focus(InvokeFocusCommand {
            container_id: Some(tree.a2),
            ..InvokeFocusCommand::default()
          }),
          None,
        ),
      ]
    );

    // With the front window gone, the first window still in the tree
    // (a1) is restored and focused.
    let commands = commands_for(
      &tree.state,
      &StageIntent::SwitchToCard {
        app_keys: keys(&["alpha"]),
        window_ids: vec![gone, tree.a1],
      },
    );

    assert_eq!(
      commands,
      vec![
        (InvokeCommand::SetMinimized, Some(tree.b1)),
        (InvokeCommand::SetMinimized, Some(tree.c1)),
        (InvokeCommand::ToggleMinimized, Some(tree.a1)),
        (
          InvokeCommand::Focus(InvokeFocusCommand {
            container_id: Some(tree.a1),
            ..InvokeFocusCommand::default()
          }),
          None,
        ),
      ]
    );

    let commands = commands_for(
      &tree.state,
      &StageIntent::SwitchToCard {
        app_keys: keys(&["alpha"]),
        window_ids: vec![gone],
      },
    );

    assert_eq!(commands, Vec::new());
  }

  /// Closing skips windows that are gone from the tree.
  #[test]
  fn close_windows_skips_missing_windows() {
    let tree = tree();
    let gone = Uuid::new_v4();

    let commands = commands_for(
      &tree.state,
      &StageIntent::CloseWindows {
        window_ids: vec![tree.a2, gone, tree.a1],
      },
    );

    assert_eq!(
      commands,
      vec![
        (InvokeCommand::Close, Some(tree.a2)),
        (InvokeCommand::Close, Some(tree.a1)),
      ]
    );
  }

  /// Adding a card to the stage restores the card's windows back to front
  /// and focuses the front window, and minimizes nothing: the visible
  /// windows of the other applications (b1, c1) stay as they are.
  #[test]
  fn add_to_stage_restores_and_focuses_without_minimizing() {
    let tree = tree();

    let commands = commands_for(
      &tree.state,
      &StageIntent::AddToStage {
        app_keys: keys(&["alpha"]),
        window_ids: vec![tree.a2, tree.a1],
      },
    );

    assert_eq!(
      commands,
      vec![
        (InvokeCommand::ToggleMinimized, Some(tree.a1)),
        (InvokeCommand::ToggleMinimized, Some(tree.a2)),
        (
          InvokeCommand::Focus(InvokeFocusCommand {
            container_id: Some(tree.a2),
            ..InvokeFocusCommand::default()
          }),
          None,
        ),
      ]
    );
  }

  /// Windows gone from the tree are skipped; a card without any window
  /// left in the tree, or without windows at all, yields no command.
  #[test]
  fn add_to_stage_skips_missing_windows_and_yields_nothing_alone() {
    let tree = tree();
    let gone = Uuid::new_v4();

    let commands = commands_for(
      &tree.state,
      &StageIntent::AddToStage {
        app_keys: keys(&["alpha"]),
        window_ids: vec![gone, tree.a1],
      },
    );

    assert_eq!(
      commands,
      vec![
        (InvokeCommand::ToggleMinimized, Some(tree.a1)),
        (
          InvokeCommand::Focus(InvokeFocusCommand {
            container_id: Some(tree.a1),
            ..InvokeFocusCommand::default()
          }),
          None,
        ),
      ]
    );

    for window_ids in [vec![gone], Vec::new()] {
      assert_eq!(
        commands_for(
          &tree.state,
          &StageIntent::AddToStage {
            app_keys: keys(&["alpha"]),
            window_ids,
          }
        ),
        Vec::new()
      );
    }
  }

  /// A card added to the stage is grouped with every application that has
  /// a visible window in the card's workspace: minimized windows and
  /// windows on other workspaces do not count, and the applications are
  /// sorted. A card without a window in the tree has no workspace and is
  /// grouped with nothing.
  #[test]
  fn stage_group_keys_are_the_visible_apps_of_the_card_workspace() {
    let tree = tree();

    // Workspace 1 shows b1 (`beta`) and c1 (`gamma`); a1 and a2 are
    // minimized, and b2 (`beta`) is visible but on the stowed workspace 2.
    assert_eq!(
      stage_group_keys(&tree.state.root_container, &[tree.a2, tree.a1]),
      keys(&["beta", "gamma"])
    );

    // Minimizing b1 and c1 leaves no visible application.
    for id in [tree.b1, tree.c1] {
      tree
        .state
        .container_by_id(id)
        .unwrap()
        .as_window_container()
        .unwrap()
        .set_state(WindowState::Minimized);
    }

    assert_eq!(
      stage_group_keys(&tree.state.root_container, &[tree.a2, tree.a1]),
      Vec::<String>::new()
    );

    assert_eq!(
      stage_group_keys(&tree.state.root_container, &[Uuid::new_v4()]),
      Vec::<String>::new()
    );
  }

  /// The ungroup intent changes no window and runs no command.
  #[test]
  fn ungroup_intent_yields_no_commands() {
    let tree = tree();

    assert_eq!(
      commands_for(
        &tree.state,
        &StageIntent::UngroupCard {
          app_keys: keys(&["alpha", "beta"]),
        }
      ),
      Vec::new()
    );
  }

  /// The entering predicate: a tiling or fullscreen window of a displayed
  /// workspace enters once the WM finished populating and while the stage
  /// manager is enabled; floating windows, minimized windows, windows on
  /// hidden workspaces, windows managed during startup and windows managed
  /// while paused do not.
  #[test]
  fn entering_windows_are_visible_tiling_or_fullscreen_windows_on_a_displayed_workspace(
  ) {
    let mut tree = entering_tree();
    let window = |state: &WmState, id: Uuid| {
      state
        .container_by_id(id)
        .unwrap()
        .as_window_container()
        .unwrap()
    };
    let enabled = StageManagerConfig {
      enabled: true,
      ..StageManagerConfig::default()
    };
    let disabled = StageManagerConfig::default();
    let beta = tree.beta.id();

    // `beta` is a visible tiling window of the displayed workspace, but
    // the WM has not finished its initial population yet.
    tree.state.set_has_initialized(false);
    assert!(!is_entering(
      &tree.state,
      &window(&tree.state, beta),
      &enabled
    ));

    tree.state.set_has_initialized(true);
    assert!(is_entering(
      &tree.state,
      &window(&tree.state, beta),
      &enabled
    ));

    // A disabled stage manager never enters.
    assert!(!is_entering(
      &tree.state,
      &window(&tree.state, beta),
      &disabled
    ));

    // Fullscreen windows enter as well.
    window(&tree.state, beta).set_state(WindowState::Fullscreen(
      wm_common::FullscreenStateConfig::default(),
    ));
    assert!(is_entering(
      &tree.state,
      &window(&tree.state, beta),
      &enabled
    ));
    window(&tree.state, beta).set_state(WindowState::Tiling);

    // Floating windows never enter.
    let gamma = tree.gamma.id();
    assert!(!is_entering(
      &tree.state,
      &window(&tree.state, gamma),
      &enabled
    ));

    // Minimized windows never enter.
    let gamma_min = tree.gamma_min.id();
    assert!(!is_entering(
      &tree.state,
      &window(&tree.state, gamma_min),
      &enabled
    ));

    // A tiling window of a hidden (stowed) workspace does not enter.
    let gamma_stowed = tree.gamma_stowed.id();
    assert!(!is_entering(
      &tree.state,
      &window(&tree.state, gamma_stowed),
      &enabled
    ));

    // A visible tiling window managed while the WM is paused does not
    // enter.
    tree.state.is_paused = true;
    assert!(!is_entering(
      &tree.state,
      &window(&tree.state, beta),
      &enabled
    ));
    tree.state.is_paused = false;
    assert!(is_entering(
      &tree.state,
      &window(&tree.state, beta),
      &enabled
    ));
  }

  /// A visible tiling window `beta` enters, with a visible window of its
  /// own application (`beta2`), a floating window of another application
  /// (`gamma`), a floating window of its own group (`delta`), a minimized
  /// window (`gamma-min`), a window whose minimize is pending
  /// (`gamma-pending`), a hidden window (`gamma-hidden`) and a window on a
  /// stowed workspace (`gamma-stowed`).
  fn entering_tree() -> EnteringTree {
    let alpha = TilingWindow::mock()
      .title("alpha".to_string())
      .process_name("alpha".to_string())
      .call();
    let alpha2 = TilingWindow::mock()
      .title("alpha2".to_string())
      .process_name("alpha".to_string())
      .call();
    let beta = TilingWindow::mock()
      .title("beta".to_string())
      .process_name("beta".to_string())
      .call();
    let beta2 = TilingWindow::mock()
      .title("beta2".to_string())
      .process_name("beta".to_string())
      .call();
    let gamma = NonTilingWindow::mock()
      .title("gamma".to_string())
      .process_name("gamma".to_string())
      .call();
    let delta = NonTilingWindow::mock()
      .title("delta".to_string())
      .process_name("delta".to_string())
      .call();
    let gamma_min = TilingWindow::mock()
      .title("gamma-min".to_string())
      .process_name("gamma".to_string())
      .call();
    gamma_min.set_state(WindowState::Minimized);
    let gamma_pending = TilingWindow::mock()
      .title("gamma-pending".to_string())
      .process_name("gamma".to_string())
      .call();
    gamma_pending.update_native_properties(|properties| {
      properties.note_minimize_requested(
        Instant::now(),
        wm_platform::Rect::from_xy(0, 0, 0, 0),
      );
    });
    let gamma_hidden = TilingWindow::mock()
      .title("gamma-hidden".to_string())
      .process_name("gamma".to_string())
      .call();
    gamma_hidden.set_display_state(DisplayState::Hidden);
    let gamma_stowed = TilingWindow::mock()
      .title("gamma-stowed".to_string())
      .process_name("gamma".to_string())
      .call();

    let displayed = Workspace::mock()
      .name("1".to_string())
      .tiling_containers(vec![
        alpha.clone().into(),
        alpha2.clone().into(),
        beta2.clone().into(),
        gamma_min.clone().into(),
        gamma_pending.clone().into(),
        gamma_hidden.clone().into(),
        beta.clone().into(),
      ])
      .non_tiling_windows(vec![gamma.clone(), delta.clone()])
      .call();
    let stowed = Workspace::mock()
      .name("2".to_string())
      .tiling_containers(vec![gamma_stowed.clone().into()])
      .call();
    let monitor =
      Monitor::mock().workspaces(vec![displayed, stowed]).call();
    let root = RootContainer::new();
    attach_container(&monitor.clone().into(), &root.clone().into(), None)
      .unwrap();

    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let (exit_tx, _exit_rx) = mpsc::unbounded_channel();
    let mut state = WmState::new(Dispatcher::mock(), event_tx, exit_tx);
    state.root_container = root;
    state.set_has_initialized(true);

    EnteringTree {
      state,
      alpha,
      beta,
      gamma,
      gamma_min,
      gamma_stowed,
    }
  }

  /// Windows of [`entering_tree`] that the tests refer to.
  struct EnteringTree {
    state: WmState,
    alpha: TilingWindow,
    beta: TilingWindow,
    gamma: NonTilingWindow,
    gamma_min: TilingWindow,
    gamma_stowed: TilingWindow,
  }

  /// The switch of an entering window minimizes the visible windows of
  /// other applications in its workspace, floating ones included, and
  /// keeps its own application's windows; minimized, hidden, pending and
  /// other-workspace windows are left alone.
  #[test]
  fn windows_to_minimize_for_keeps_the_entering_app_and_skips_non_visible_windows(
  ) {
    let tree = entering_tree();

    let titles: Vec<String> =
      windows_to_minimize_for(&tree.state, &tree.alpha.clone().into())
        .iter()
        .map(|window| window.native_properties().title)
        .collect();

    assert_eq!(
      titles,
      vec![
        "beta2".to_string(),
        "beta".to_string(),
        "gamma".to_string(),
        "delta".to_string()
      ],
      "other applications' visible windows (floating ones included) are \
       minimized, in focus order; alpha's own windows stay, and minimized, \
       pending, hidden and stowed windows are left alone"
    );

    // The entering window itself never appears.
    assert!(!windows_to_minimize_for(
      &tree.state,
      &tree.alpha.clone().into()
    )
    .iter()
    .any(|window| window.id() == tree.alpha.id()));
  }

  /// The entering window's group stays visible: only applications outside
  /// the group are minimized, including a floating window of the group
  /// while a group member enters, and a floating window of another group
  /// while a member of the entering window's group has no window.
  #[test]
  fn windows_to_minimize_for_keeps_the_group_of_the_entering_window() {
    // `alpha` is grouped with the floating `delta`.
    let mut tree = entering_tree();
    tree
      .state
      .stage_manager
      .group(&keys(&["alpha"]), &keys(&["delta"]));

    let titles: Vec<String> =
      windows_to_minimize_for(&tree.state, &tree.alpha.clone().into())
        .iter()
        .map(|window| window.native_properties().title)
        .collect();

    assert_eq!(
      titles,
      vec!["beta2".to_string(), "beta".to_string(), "gamma".to_string()],
      "the floating window of the entering window's group stays visible"
    );

    // `beta` is grouped with the floating `delta`; delta is a window of
    // another application of beta's group, so it stays too.
    let mut tree = entering_tree();
    tree
      .state
      .stage_manager
      .group(&keys(&["beta"]), &keys(&["delta"]));

    let titles: Vec<String> =
      windows_to_minimize_for(&tree.state, &tree.beta.clone().into())
        .iter()
        .map(|window| window.native_properties().title)
        .collect();

    assert_eq!(
      titles,
      vec![
        "alpha".to_string(),
        "alpha2".to_string(),
        "gamma".to_string()
      ],
      "the entering app's windows and the window of its group's other \
       application (delta) stay; beta2 is beta's own application"
    );
  }

  /// Builds a displayed workspace with `alpha` (visible tiling, the
  /// restored window), `beta` (visible tiling, other application) and
  /// `gamma` (visible floating, other application).
  #[allow(clippy::type_complexity)]
  fn restored_tree() -> (
    WmState,
    TilingWindow,
    TilingWindow,
    NonTilingWindow,
    UserConfig,
  ) {
    let alpha = TilingWindow::mock()
      .title("alpha".to_string())
      .process_name("alpha".to_string())
      .native(NativeWindow::from_handle(42))
      .call();
    let beta = TilingWindow::mock()
      .title("beta".to_string())
      .process_name("beta".to_string())
      .call();
    let gamma = NonTilingWindow::mock()
      .title("gamma".to_string())
      .process_name("gamma".to_string())
      .call();

    let displayed = Workspace::mock()
      .name("1".to_string())
      .tiling_containers(vec![alpha.clone().into(), beta.clone().into()])
      .non_tiling_windows(vec![gamma.clone()])
      .call();
    let monitor = Monitor::mock().workspaces(vec![displayed]).call();
    let root = RootContainer::new();
    attach_container(&monitor.clone().into(), &root.clone().into(), None)
      .unwrap();

    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let (exit_tx, _exit_rx) = mpsc::unbounded_channel();
    let mut state = WmState::new(Dispatcher::mock(), event_tx, exit_tx);
    state.root_container = root;
    state.set_has_initialized(true);

    let config_path = std::env::temp_dir()
      .join(format!("glazewm-stage-intent-test-{}.yaml", Uuid::new_v4()));
    std::fs::write(&config_path, "stage_manager:\n  enabled: true\n")
      .unwrap();
    let config = UserConfig::new(Some(config_path.clone())).unwrap();
    let _ = std::fs::remove_file(&config_path);

    (state, alpha, beta, gamma, config)
  }

  /// An OS-initiated restore (Alt+Tab, taskbar) activates the window
  /// before its `MinimizeEnded` event arrives, so its accepted focus event
  /// has already run when `window_restored` sees the window: the stage
  /// switch happens right there (the focus override is restarted, as after
  /// any switch) instead of waiting for a later focus event.
  #[test]
  fn focused_restored_window_switches_the_stage_at_once() {
    let (mut state, alpha, _beta, _gamma, config) = restored_tree();
    set_focused_descendant(&alpha.clone().into(), None);

    window_restored(&alpha.clone().into(), &mut state, &config);

    assert!(
      state.unmanaged_or_minimized_timestamp.is_some(),
      "the switch ran at once and restarted the focus override"
    );
    assert!(
      !state.stage_manager.take_entering(alpha.id()),
      "the switch happened right away, no mark is left for a later focus"
    );
  }

  /// When the restored window is not focused yet, nothing is minimized
  /// until its focus event; the entering mark waits for it.
  #[test]
  fn unfocused_restored_window_switches_on_its_next_focus() {
    let (mut state, alpha, beta, _gamma, config) = restored_tree();
    set_focused_descendant(&beta.clone().into(), None);

    window_restored(&alpha.clone().into(), &mut state, &config);

    assert!(
      state.unmanaged_or_minimized_timestamp.is_none(),
      "no switch before the restored window is focused"
    );
    assert!(state.stage_manager.take_entering(alpha.id()));
  }

  /// A taskbar restore activates the window in the OS, but no foreground
  /// event reaches the WM (observed on the real desktop: only
  /// `MinimizeEnded` arrived, the WM's focus container stayed on the other
  /// window). When the restored window holds the OS foreground it takes
  /// the WM focus and switches the stage right there.
  #[test]
  fn restored_window_holding_the_os_foreground_takes_focus_and_switches() {
    let (mut state, alpha, beta, _gamma, config) = restored_tree();
    set_focused_descendant(&beta.clone().into(), None);
    let foreground = NativeWindow::from_handle(42);

    window_restored_with_foreground(
      &alpha.clone().into(),
      &mut state,
      &config,
      Some(&foreground),
    );

    assert_eq!(
      state.focused_container().unwrap().id(),
      alpha.id(),
      "the restored window takes the WM focus"
    );
    assert!(
      state.unmanaged_or_minimized_timestamp.is_some(),
      "the stage switch ran and restarted the focus override"
    );
    assert!(!state.stage_manager.take_entering(alpha.id()));
  }

  /// When the restored window is neither the focused container nor the OS
  /// foreground window, nothing happens until its focus event; the
  /// entering mark waits for it.
  #[test]
  fn restored_window_that_is_neither_focused_nor_foreground_waits() {
    let (mut state, alpha, beta, _gamma, config) = restored_tree();
    set_focused_descendant(&beta.clone().into(), None);
    let other = NativeWindow::from_handle(43);

    window_restored_with_foreground(
      &alpha.clone().into(),
      &mut state,
      &config,
      Some(&other),
    );

    assert_eq!(state.focused_container().unwrap().id(), beta.id());
    assert!(state.unmanaged_or_minimized_timestamp.is_none());
    assert!(state.stage_manager.take_entering(alpha.id()));
  }

  /// Stage applications of the cards of the first strip, in slot order.
  fn card_apps_of(
    state: &mut WmState,
    config: &UserConfig,
  ) -> Vec<String> {
    state
      .stage_manager
      .snapshot_of(&state.root_container, &config.value.stage_manager)
      .monitors[0]
      .cards
      .iter()
      .map(|card| card.stage_app_keys.join("+"))
      .collect()
  }

  /// A restored card hands its slot to the cards the stage switch
  /// creates: `delta` and `alpha` are cards, `alpha` returns to the stage
  /// and the switch minimizes `beta` (tiling) and `gamma` (floating),
  /// whose cards take `alpha`'s slot in the order they were minimized.
  #[test]
  fn restored_card_hands_its_slot_to_the_switches_new_cards() {
    let (mut state, alpha, beta, gamma, config) = restored_tree();
    let delta = TilingWindow::mock()
      .title("delta".to_string())
      .process_name("delta".to_string())
      .call();
    let workspace = alpha.workspace().expect("workspace");
    attach_container(&delta.clone().into(), &workspace.into(), None)
      .unwrap();

    delta.set_state(WindowState::Minimized);
    state.stage_manager.record_minimized(delta.id());
    alpha.set_state(WindowState::Minimized);
    state.stage_manager.record_minimized(alpha.id());
    state
      .stage_manager
      .sync(&state.root_container, &config.value.stage_manager);
    assert_eq!(card_apps_of(&mut state, &config), vec!["delta", "alpha"]);

    // `alpha` is restored and focused: the switch runs right away and
    // requests the minimizes (a mock handle cannot be minimized natively,
    // so the OS events are simulated).
    alpha.set_state(WindowState::Tiling);
    set_focused_descendant(&alpha.clone().into(), None);
    window_restored(&alpha.clone().into(), &mut state, &config);
    assert!(state.unmanaged_or_minimized_timestamp.is_some());

    for window in
      [beta.clone().into(), gamma.clone().into()] as [WindowContainer; 2]
    {
      window.set_state(WindowState::Minimized);
      state.stage_manager.record_minimized(window.id());
    }

    assert_eq!(
      card_apps_of(&mut state, &config),
      vec!["delta", "beta", "gamma"],
      "the switch's cards take the restored card's slot"
    );
  }

  /// A card whose other windows are still minimized keeps its slot when
  /// one of its windows returns to the stage: the switch's cards are
  /// appended.
  #[test]
  fn card_with_other_minimized_windows_keeps_its_slot() {
    let (mut state, alpha, beta, gamma, config) = restored_tree();
    let delta = TilingWindow::mock()
      .title("delta".to_string())
      .process_name("delta".to_string())
      .call();
    let alpha2 = TilingWindow::mock()
      .title("alpha2".to_string())
      .process_name("alpha".to_string())
      .call();
    let workspace = alpha.workspace().expect("workspace");
    attach_container(
      &delta.clone().into(),
      &workspace.clone().into(),
      None,
    )
    .unwrap();
    attach_container(&alpha2.clone().into(), &workspace.into(), None)
      .unwrap();

    delta.set_state(WindowState::Minimized);
    state.stage_manager.record_minimized(delta.id());
    alpha.set_state(WindowState::Minimized);
    state.stage_manager.record_minimized(alpha.id());
    alpha2.set_state(WindowState::Minimized);
    state.stage_manager.record_minimized(alpha2.id());
    state
      .stage_manager
      .sync(&state.root_container, &config.value.stage_manager);
    assert_eq!(card_apps_of(&mut state, &config), vec!["delta", "alpha"]);

    alpha.set_state(WindowState::Tiling);
    set_focused_descendant(&alpha.clone().into(), None);
    window_restored(&alpha.clone().into(), &mut state, &config);

    for window in
      [beta.clone().into(), gamma.clone().into()] as [WindowContainer; 2]
    {
      window.set_state(WindowState::Minimized);
      state.stage_manager.record_minimized(window.id());
    }

    assert_eq!(
      card_apps_of(&mut state, &config),
      vec!["delta", "alpha", "beta", "gamma"],
      "the card stays, the switch's cards are appended"
    );
  }

  /// A newly managed window that enters the stage switches the stage at
  /// once when it already holds the OS foreground — it takes the WM focus
  /// and no entering mark is left — and also when it already is the WM's
  /// focused container, which `manage_window` makes of every new window
  /// for its rules. Only a window that is neither keeps its mark, and
  /// nothing is minimized until its focus event.
  #[test]
  fn managed_window_switches_at_once_when_foreground_or_focused() {
    let config = restored_tree().4;

    // The OS foreground, not yet the WM's focus: the switch runs at once.
    let (mut state, alpha, beta, _gamma, _) = restored_tree();
    set_focused_descendant(&beta.clone().into(), None);
    enter_stage(
      &alpha.clone().into(),
      &mut state,
      &config,
      Some(&NativeWindow::from_handle(42)),
    );
    assert_eq!(state.focused_container().unwrap().id(), alpha.id());
    assert!(
      state.unmanaged_or_minimized_timestamp.is_some(),
      "the stage switched at manage time"
    );
    assert!(
      !state.stage_manager.take_entering(alpha.id()),
      "no mark is left for a later focus"
    );

    // The WM's focused window (as `manage_window` leaves it), the OS
    // foreground elsewhere: the switch runs at once as well.
    let (mut state, alpha, _beta, _gamma, _) = restored_tree();
    set_focused_descendant(&alpha.clone().into(), None);
    enter_stage(
      &alpha.clone().into(),
      &mut state,
      &config,
      Some(&NativeWindow::from_handle(43)),
    );
    assert!(state.unmanaged_or_minimized_timestamp.is_some());
    assert!(!state.stage_manager.take_entering(alpha.id()));

    // Neither: the mark waits for the focus event.
    let (mut state, alpha, beta, _gamma, _) = restored_tree();
    set_focused_descendant(&beta.clone().into(), None);
    enter_stage(
      &alpha.clone().into(),
      &mut state,
      &config,
      Some(&NativeWindow::from_handle(43)),
    );
    assert_eq!(state.focused_container().unwrap().id(), beta.id());
    assert!(
      state.unmanaged_or_minimized_timestamp.is_none(),
      "nothing is minimized before the window is focused"
    );
    assert!(state.stage_manager.take_entering(alpha.id()));
  }

  /// The re-check finds a marked window that became the OS foreground
  /// after its restore (a taskbar activation without a foreground event):
  /// it takes the WM focus and the stage switches; a marked window that is
  /// not the foreground keeps its mark and the focus stays put.
  #[test]
  fn foreground_recheck_switches_marked_windows_that_became_foreground() {
    let (mut state, alpha, beta, _gamma, config) = restored_tree();
    set_focused_descendant(&beta.clone().into(), None);
    let other = NativeWindow::from_handle(43);

    // At restore time the OS had not activated alpha yet: only the mark.
    window_restored_with_foreground(
      &alpha.clone().into(),
      &mut state,
      &config,
      Some(&other),
    );
    assert!(state.unmanaged_or_minimized_timestamp.is_none());

    // Not foreground yet: the re-check leaves everything alone.
    recheck_entering_windows_with_foreground(
      &mut state,
      &config,
      Some(&other),
    );
    assert_eq!(state.focused_container().unwrap().id(), beta.id());
    assert!(state.unmanaged_or_minimized_timestamp.is_none());

    // Foreground now: the re-check focuses alpha and switches the stage.
    let foreground = NativeWindow::from_handle(42);
    recheck_entering_windows_with_foreground(
      &mut state,
      &config,
      Some(&foreground),
    );
    assert_eq!(state.focused_container().unwrap().id(), alpha.id());
    assert!(state.unmanaged_or_minimized_timestamp.is_some());
    assert!(!state.stage_manager.take_entering(alpha.id()));
  }
}

use anyhow::Context;
use tracing::info;
use wm_common::{DisplayState, WindowRuleEvent, WmEvent};
use wm_platform::NativeWindow;

use crate::{
  commands::{
    container::set_focused_descendant, window::run_window_rules,
    workspace::focus_workspace,
  },
  models::WorkspaceTarget,
  stage_manager::{intent, live_card},
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Handles the OS focus event of a window.
///
/// A focus event on a live card is an OS-initiated restore (taskbar
/// button, Alt+Tab) unless the focus override window after a minimize is
/// active: a stage switch focuses its windows itself, and the foreground
/// events that causes arrive after the switch minimized the window that
/// held the foreground as a live card — restoring that card would undo
/// the switch.
pub fn handle_window_focused(
  native_window: &NativeWindow,
  state: &mut WmState,
  config: &mut UserConfig,
) -> anyhow::Result<()> {
  #[cfg(target_os = "windows")]
  let foreground = state.dispatcher.focused_window().ok();
  #[cfg(not(target_os = "windows"))]
  let foreground: Option<NativeWindow> = None;

  handle_window_focused_with_foreground(
    native_window,
    foreground.as_ref(),
    state,
    config,
  )
}

/// [`handle_window_focused`] with the OS foreground window passed in, so
/// the decision can be tested without a real desktop.
pub(crate) fn handle_window_focused_with_foreground(
  native_window: &NativeWindow,
  foreground: Option<&NativeWindow>,
  state: &mut WmState,
  config: &mut UserConfig,
) -> anyhow::Result<()> {
  let mut found_window = state.window_from_native(native_window);
  let mut focused_container =
    state.focused_container().context("No focused container.")?;

  // WinEvents are delivered asynchronously, and the WM thread can be busy
  // for a while (e.g. restoring the windows of a stage switch), so a
  // queued foreground event can describe a window whose activation was
  // already superseded by a later one. Such a stale event carries no
  // state: taking it as a manual focus change would desynchronize the
  // WM's focus container from the actual foreground window.
  #[cfg(target_os = "windows")]
  if foreground.is_some_and(|foreground| foreground != native_window) {
    return Ok(());
  }

  // Update the focus sync state. If the OS focused window is not same as
  // the WM's focused container, then the focus is not synced.
  state.is_focus_synced = match focused_container.as_window_container() {
    Ok(window) => *window.native() == *native_window,
    _ => native_window.is_desktop_window().unwrap_or(false),
  };

  // Handle overriding focus on close/minimize. After a window is closed
  // or minimized, the OS or the closed application might automatically
  // switch focus to a different window. To force focus to go to the WM's
  // target focus container, we reassign any focus events 100ms after
  // close/minimize. This will cause focus to briefly flicker to the OS
  // focus target and then to the WM's focus target. A live card is not
  // restored by such an event either: a stage switch focuses its windows
  // itself, and the foreground events that causes can arrive after the
  // switch minimized the window that held the foreground.
  if should_override_focus(state) {
    state.pending_sync.queue_focus_change();
    return Ok(());
  }

  // The OS activated a live card (taskbar button, Alt+Tab): that is an
  // OS-initiated restore. The window takes its previous state again and
  // is uncloaked at once, before the focus is handled below; the entering
  // rule then applies to it like to any restored window.
  if let Some(window) = &found_window {
    if state.stage_manager.is_live_card(window.id()) {
      live_card::restore_activated(window, state, config)?;

      // The restore replaced the minimized container (the window's WM
      // state changed) and may have moved the WM focus to the window:
      // look both up again, the stale container is detached and has no
      // workspace anymore.
      found_window = state.window_from_native(native_window);
      focused_container =
        state.focused_container().context("No focused container.")?;
    }
  }

  // Ignore the focus event if window is being hidden by the WM.
  if let Some(window) = &found_window {
    if window.display_state() == DisplayState::Hiding {
      return Ok(());
    }
  }

  // Focus effect should be updated for any change in focus that shouldn't
  // be overwritten. The incoming focus event at this point is either:
  //  1. WM's focus container (window or workspace). This is the desktop
  //     window in the case of a workspace.
  //  2. An ignored window.
  //  3. A window that received manual focus.
  state.pending_sync.queue_focused_effect_update();

  if let Some(window) = found_window {
    let workspace = window.workspace().context("No workspace")?;

    // Native focus has been synced to the WM's focused container.
    if focused_container == window.clone().into() {
      state.is_focus_synced = true;
      state.pending_sync.queue_workspace_to_reorder(workspace);
    } else {
      info!("Window manually focused: {window}");

      // Handle focus events from windows on hidden workspaces. For
      // example, if Discord is forcefully shown by the OS when it's on a
      // hidden workspace, switch focus to Discord's workspace.
      if window.display_state() == DisplayState::Hidden {
        info!("Focusing off-screen window: {window}");

        focus_workspace(
          WorkspaceTarget::Name(workspace.config().name),
          state,
          config,
        )?;
      }

      // Update the WM's focus state.
      set_focused_descendant(&window.clone().into(), None);

      // Run window rules for focus events.
      run_window_rules(
        window.clone(),
        &WindowRuleEvent::Focus,
        state,
        config,
      )?;

      state.is_focus_synced = true;
      state.pending_sync.queue_workspace_to_reorder(workspace);

      // Broadcast the focus change event.
      state.emit_event(WmEvent::FocusChanged {
        focused_container: window.to_dto()?,
      });
    }

    // A window that just entered the stage becomes the stage: the other
    // applications' visible windows of its workspace are minimized. The
    // entering mark is consumed by this focus event, so focus changes
    // between windows already on the stage never switch.
    if !state.is_paused && state.stage_manager.take_entering(window.id()) {
      intent::switch_stage_to_entering(state, &window, config)?;
    }
  }

  Ok(())
}

/// Returns true if focus should be reassigned to the WM's focus container.
fn should_override_focus(state: &WmState) -> bool {
  let has_recent_unmanage = state
    .unmanaged_or_minimized_timestamp
    .is_some_and(|time| time.elapsed().as_millis() < 100);

  has_recent_unmanage && !state.is_focus_synced
}

#[cfg(test)]
mod tests {
  use std::time::{Duration, Instant};

  use tokio::sync::mpsc;
  use wm_common::WindowState;
  use wm_platform::{Dispatcher, NativeWindow, NativeWindowWindowsExt};

  use super::handle_window_focused_with_foreground;
  use crate::{
    commands::container::{attach_container, set_focused_descendant},
    models::{
      Monitor, NonTilingWindow, RootContainer, TilingWindow, Workspace,
    },
    traits::{CommonGetters, WindowGetters},
    user_config::UserConfig,
    wm_state::WmState,
  };

  /// A displayed workspace with the minimized live card `card` (native
  /// handle 42) and the visible, focused window `other`.
  fn tree() -> (WmState, NonTilingWindow, UserConfig) {
    let card = NonTilingWindow::mock()
      .title("card".to_string())
      .process_name("card-app".to_string())
      .state(WindowState::Minimized)
      .native(NativeWindow::from_handle(42))
      .call();
    let other = TilingWindow::mock()
      .title("other".to_string())
      .process_name("other-app".to_string())
      .native(NativeWindow::from_handle(43))
      .call();

    let displayed = Workspace::mock()
      .name("1".to_string())
      .tiling_containers(vec![other.clone().into()])
      .non_tiling_windows(vec![card.clone()])
      .call();
    let monitor = Monitor::mock().workspaces(vec![displayed]).call();
    let root = RootContainer::new();
    attach_container(&monitor.clone().into(), &root.clone().into(), None)
      .unwrap();
    set_focused_descendant(&other.clone().into(), None);

    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let (exit_tx, _exit_rx) = mpsc::unbounded_channel();
    let mut state = WmState::new(Dispatcher::mock(), event_tx, exit_tx);
    state.root_container = root;
    state.stage_manager.enable_live_cards(true);
    state.stage_manager.mark_live_card(card.id());

    let config_path = std::env::temp_dir().join(format!(
      "glazewm-focus-live-card-test-{}.yaml",
      uuid::Uuid::new_v4()
    ));
    std::fs::write(&config_path, "stage_manager:\n  enabled: true\n")
      .unwrap();
    let config = UserConfig::new(Some(config_path.clone())).unwrap();
    let _ = std::fs::remove_file(&config_path);

    (state, card, config)
  }

  fn state_of(state: &WmState, card: &NonTilingWindow) -> WindowState {
    state
      .container_by_id(card.id())
      .unwrap()
      .as_window_container()
      .unwrap()
      .state()
  }

  /// A foreground event for a live card right after a minimize is the
  /// WM's own doing (a stage switch focuses its windows, and the event
  /// arrives after the switch minimized the window that held the
  /// foreground): the focus override wins and the card stays a card.
  #[test]
  fn focus_event_for_a_live_card_within_the_override_window_keeps_it() {
    let (mut state, card, mut config) = tree();
    let native = NativeWindow::from_handle(42);
    state.unmanaged_or_minimized_timestamp = Some(Instant::now());

    handle_window_focused_with_foreground(
      &native,
      Some(&native),
      &mut state,
      &mut config,
    )
    .unwrap();

    assert_eq!(state_of(&state, &card), WindowState::Minimized);
    assert!(
      state.stage_manager.is_live_card(card.id()),
      "the card is not restored by the WM's own focus event"
    );
    assert_eq!(
      state.focused_container().unwrap().id(),
      state
        .window_from_native(&NativeWindow::from_handle(43))
        .unwrap()
        .id(),
      "the WM focus stays on its focus container"
    );
  }

  /// A foreground event for a live card after the override window is an
  /// OS-initiated restore (taskbar button, Alt+Tab).
  #[test]
  fn focus_event_for_a_live_card_after_the_override_window_restores_it() {
    let (mut state, card, mut config) = tree();
    let native = NativeWindow::from_handle(42);
    state.unmanaged_or_minimized_timestamp =
      Instant::now().checked_sub(Duration::from_millis(500));

    handle_window_focused_with_foreground(
      &native,
      Some(&native),
      &mut state,
      &mut config,
    )
    .unwrap();

    assert_eq!(state_of(&state, &card), WindowState::Tiling);
    assert!(!state.stage_manager.is_live_card(card.id()));
  }
}

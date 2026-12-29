use tracing::info;
use wm_common::{DisplayState, HideMethod};
use wm_platform::NativeWindow;

use crate::{
  commands::window::manage_window,
  stage_manager::live_card,
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Handles the OS show event of a window.
///
/// A window the WM is showing (`Showing`) becomes `Shown`. The uncloak of
/// a live card arrives here as well (`EVENT_OBJECT_UNCLOAKED`): the shell
/// showed the card's window (a taskbar button, Alt+Tab), which is an
/// OS-initiated restore.
pub fn handle_window_shown(
  native_window: NativeWindow,
  state: &mut WmState,
  config: &mut UserConfig,
) -> anyhow::Result<()> {
  let found_window = state.window_from_native(&native_window);

  if let Some(window) = found_window {
    if state.stage_manager.is_live_card(window.id()) {
      return live_card::restore_activated(&window, state, config);
    }

    info!("Window shown: {window}");

    // Update display state if window is already managed.
    if config.value.general.hide_method != HideMethod::PlaceInCorner
      && window.display_state() == DisplayState::Showing
    {
      window.set_display_state(DisplayState::Shown);
    } else {
      state.pending_sync.queue_container_to_redraw(window);
    }
  } else if !state.ignored_windows.contains(&native_window) {
    // If the window is not managed and not explicitly ignored, manage it.
    manage_window(native_window, None, state, config)?;
  }

  Ok(())
}

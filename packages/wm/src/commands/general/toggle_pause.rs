use wm_common::WmEvent;

use crate::{stage_manager::live_card, wm_state::WmState};

/// Pauses or unpauses the WM.
///
/// While the WM is paused its live cards would stay hidden by the shell
/// without anything showing them again, so pausing turns every live card
/// into a real minimize (uncloaked and natively minimized); unpausing
/// revives them, so the cards are live again.
pub fn toggle_pause(state: &mut WmState) {
  let is_paused = !state.is_paused;
  state.is_paused = is_paused;

  // The stage manager strip hides while paused; its reservations are
  // kept.
  state.stage_manager.set_paused(is_paused);

  if is_paused {
    live_card::minimize_live_cards(state);
  } else {
    live_card::revive_minimized(state);

    // Redraw full container tree on unpause.
    state
      .pending_sync
      .queue_container_to_redraw(state.root_container.clone());
  }

  state.emit_event(WmEvent::PauseChanged { is_paused });
}

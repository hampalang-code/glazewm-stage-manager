use std::time::Instant;

use anyhow::Context;
#[cfg(target_os = "windows")]
use wm_common::WindowEffectConfig;
use wm_common::{
  CursorJumpTrigger, DisplayState, HideCorner, HideMethod, UniqueExt,
  WindowState, WmEvent,
};
#[cfg(target_os = "windows")]
use wm_platform::NativeWindowWindowsExt;
#[cfg(target_os = "windows")]
use wm_platform::{CornerStyle, OpacityValue};
use wm_platform::{Rect, WindowZOrder};

use crate::{
  models::{Container, WindowContainer, PENDING_MINIMIZE_TIMEOUT},
  traits::{CommonGetters, PositionGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

pub fn platform_sync(
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  // Sync the stage manager first, so the strip reservations apply to the
  // rects computed below. A changed reservation re-lays out every window.
  if state
    .stage_manager
    .sync(&state.root_container, &config.value.stage_manager)
  {
    state
      .pending_sync
      .queue_container_to_redraw(state.root_container.clone());
  }

  let focused_container =
    state.focused_container().context("No focused container.")?;

  if state.pending_sync.needs_focus_update() {
    sync_focus(&focused_container, state)?;
  }

  if !state.pending_sync.containers_to_redraw().is_empty()
    || !state.pending_sync.workspaces_to_reorder().is_empty()
  {
    redraw_containers(&focused_container, state, config)?;
  }

  if state.pending_sync.needs_cursor_jump()
    && config.value.general.cursor_jump.enabled
  {
    jump_cursor(focused_container.clone(), state, config)?;
  }

  if state.pending_sync.needs_focused_effect_update()
    || state.pending_sync.needs_all_effects_update()
  {
    // Keep reference to the previous window that had focus effects
    // applied.
    let prev_effects_window = state.prev_effects_window.clone();

    if let Ok(window) = focused_container.as_window_container() {
      apply_window_effects(&window, true, config);
      state.prev_effects_window = Some(window.clone());
    } else {
      state.prev_effects_window = None;
    }

    // Get windows that should have the unfocused border applied to them.
    // For the sake of performance, we only update the border of the
    // previously focused window. If the `reset_window_effects` flag is
    // passed, the unfocused border is applied to all unfocused windows.
    let unfocused_windows =
      if state.pending_sync.needs_all_effects_update() {
        state.windows()
      } else {
        prev_effects_window.into_iter().collect()
      }
      .into_iter()
      .filter(|window| window.id() != focused_container.id());

    for window in unfocused_windows {
      apply_window_effects(&window, false, config);
    }
  }

  state.pending_sync.clear();

  Ok(())
}

fn sync_focus(
  focused_container: &Container,
  state: &mut WmState,
) -> anyhow::Result<()> {
  let native_window = focused_container.as_window_container().ok();

  // Sets focus to the appropriate target:
  // - If the container is a window, focuses that window.
  // - If the container is a workspace, "resets" focus by focusing the
  //   desktop window.
  //
  // In either case, a `PlatformEvent::WindowFocused` event is subsequently
  // triggered.
  let result = if let Some(window) = native_window {
    if state.stage_manager.is_in_flight(window.id()) {
      // The window's native restore is deferred until its flight from the
      // card lands; the landing focuses the window once it is visible, so
      // focusing it now would fight the deferral.
      tracing::info!(
        "Deferring focus to the landing of the in-flight restore: {window}"
      );
      Ok(())
    } else if state.stage_manager.is_live_card(window.id()) {
      // A live card is minimized as far as the WM is concerned (a
      // minimized window can be the focus container when everything is
      // minimized); activating its cloaked window would be an OS-initiated
      // restore.
      tracing::info!("Not focusing a live card: {window}");
      Ok(())
    } else {
      tracing::info!("Setting focus to window: {window}");
      window.native().focus()
    }
  } else {
    tracing::info!("Setting focus to the desktop window.");
    state.dispatcher.reset_focus()
  };

  if let Err(err) = result {
    tracing::warn!("Failed to set focus: {}", err);
  }

  state.emit_event(WmEvent::FocusChanged {
    focused_container: focused_container.to_dto()?,
  });

  Ok(())
}

/// Finds windows that should be brought to the top of their workspace's
/// z-order.
///
/// Windows are brought to front if they match the focused window's state
/// (floating/tiling) and any of these conditions are met:
///  * Focus has changed to a different window.
///  * Focused window's state has changed (e.g. tiling -> floating).
///  * Focused window has moved to a different workspace.
///
/// Minimized windows are never brought to front: `set_z_order` shows the
/// window, which would restore a window whose minimize is still in flight
/// (the WM asked the OS to minimize it, but its `Minimized` event has not
/// updated the window's state yet). Such a window is skipped while its
/// minimize is pending (`WindowGetters::is_minimize_pending`) and when the
/// OS already reports it iconic. A live card — natively restored but
/// cloaked — is skipped as well: showing it would undo its cloak.
fn windows_to_bring_to_front(
  focused_container: &Container,
  state: &WmState,
) -> anyhow::Result<Vec<WindowContainer>> {
  let focused_workspace =
    focused_container.workspace().context("No workspace.")?;
  let now = Instant::now();

  // Add focused workspace if there's been a focus change.
  let workspaces_to_reorder = state
    .pending_sync
    .workspaces_to_reorder()
    .iter()
    .chain(
      state
        .pending_sync
        .needs_focus_update()
        .then_some(&focused_workspace),
    )
    .unique_by(|workspace| workspace.id());

  // Bring forward windows that match the focused state. Only do this for
  // tiling/floating windows.
  let windows_to_bring_to_front = workspaces_to_reorder
    .flat_map(|workspace| {
      let focused_descendant = workspace
        .descendant_focus_order()
        .next()
        .and_then(|container| container.as_window_container().ok());

      match focused_descendant {
        Some(focused_descendant) => workspace
          .descendants()
          .filter_map(|descendant| descendant.as_window_container().ok())
          .filter(|window| {
            let is_floating_or_tiling = matches!(
              window.state(),
              WindowState::Floating(_) | WindowState::Tiling
            );

            is_floating_or_tiling
              && window.state().is_same_state(&focused_descendant.state())
          })
          .filter(|window| {
            !window.is_minimize_pending(now)
              && !window.native().is_minimized().unwrap_or(false)
              && !state.stage_manager.is_live_card(window.id())
          })
          .collect(),
        None => vec![],
      }
    })
    .collect::<Vec<_>>();

  Ok(windows_to_bring_to_front)
}

/// A window a redraw updates, and why.
#[derive(Clone)]
struct WindowToUpdate {
  /// The window.
  window: WindowContainer,

  /// Whether it was queued for a redraw, i.e. its position is set.
  is_redraw: bool,

  /// Whether it is brought to the front of its workspace's z-order.
  is_bring_to_front: bool,
}

/// The windows a redraw updates, most recently focused first: those queued
/// for a redraw or to be brought to front, each once.
///
/// A window whose minimize is pending is left out entirely: it keeps its
/// last rect until the OS minimized it, so it is neither repositioned nor
/// brought to front (`WindowGetters::is_minimize_pending`). A live card is
/// left out as well: its window is natively restored but cloaked, and a
/// redraw would minimize it (`reposition_window`) or show it — it keeps
/// its rect until it is restored.
fn windows_to_update(
  focused_container: &Container,
  state: &WmState,
) -> anyhow::Result<Vec<WindowToUpdate>> {
  let now = Instant::now();
  let windows_to_redraw: Vec<WindowContainer> = state
    .windows_to_redraw()
    .into_iter()
    .filter(|window| !window.is_minimize_pending(now))
    .filter(|window| !state.stage_manager.is_live_card(window.id()))
    .collect();
  let windows_to_bring_to_front =
    windows_to_bring_to_front(focused_container, state)?;

  let mut windows: Vec<WindowToUpdate> =
    windows_to_redraw
      .iter()
      .map(|window| WindowToUpdate {
        window: window.clone(),
        is_redraw: true,
        is_bring_to_front: windows_to_bring_to_front.contains(window),
      })
      .chain(windows_to_bring_to_front.iter().map(|window| {
        WindowToUpdate {
          window: window.clone(),
          is_redraw: false,
          is_bring_to_front: true,
        }
      }))
      .unique_by(|to_update| to_update.window.id())
      .collect();

  let descendant_focus_order = state
    .root_container
    .descendant_focus_order()
    .collect::<Vec<_>>();

  // Sort the windows to update by their focus order. The most recently
  // focused window will be updated first.
  // TODO: To reduce flicker, redraw windows that will be shown first,
  // then redraw the ones to be hidden last.
  windows.sort_by_key(|to_update| {
    descendant_focus_order
      .iter()
      .position(|order| order.id() == to_update.window.id())
  });

  Ok(windows)
}

#[allow(clippy::too_many_lines)]
fn redraw_containers(
  focused_container: &Container,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  // Get monitors by their optimal hide corner.
  let monitors_by_hide_corner = state.monitors_by_hide_corner();

  for WindowToUpdate {
    window,
    is_redraw,
    is_bring_to_front: should_bring_to_front,
  } in windows_to_update(focused_container, state)?
    .into_iter()
    .rev()
  {
    let workspace =
      window.workspace().context("Window has no workspace.")?;

    let monitor = window.monitor().context("No monitor.")?;
    let hide_corner = monitors_by_hide_corner
      .iter()
      .find(|(m, _)| m.id() == monitor.id())
      .map(|(_, hide_corner)| hide_corner)
      .context("Monitor not found in hide corner map.")?;

    // Whether the window should be shown above all other windows.
    let z_order = match window.state() {
      WindowState::Floating(config) if config.shown_on_top => {
        WindowZOrder::TopMost
      }
      WindowState::Fullscreen(config) if config.shown_on_top => {
        WindowZOrder::TopMost
      }
      _ if should_bring_to_front => {
        let focused_descendant = workspace
          .descendant_focus_order()
          .next()
          .and_then(|container| container.as_window_container().ok());

        if let Some(focused_descendant) = focused_descendant {
          if window.id() == focused_descendant.id() {
            WindowZOrder::Normal
          } else {
            WindowZOrder::AfterWindow(focused_descendant.native().id())
          }
        } else {
          WindowZOrder::Normal
        }
      }
      _ => WindowZOrder::Normal,
    };

    // Set the z-order of the window.
    //
    // NOTE: macOS doesn't have a robust public API for setting the z-order
    // of a window. See `NativeWindow::raise` for more details.
    #[cfg(target_os = "windows")]
    if should_bring_to_front && !is_redraw {
      tracing::info!("Updating window z-order: {window}");

      if let Err(err) = window.native().set_z_order(&z_order) {
        tracing::warn!("Failed to set window z-order: {}", err);
      }
    }

    // Skip updating the window's position if it only required a z-order
    // change.
    if !is_redraw {
      continue;
    }

    // Transition display state depending on whether window will be
    // shown or hidden.
    window.set_display_state(
      match (window.display_state(), workspace.is_displayed()) {
        (DisplayState::Hidden | DisplayState::Hiding, true) => {
          DisplayState::Showing
        }
        (DisplayState::Shown | DisplayState::Showing, false) => {
          DisplayState::Hiding
        }
        _ => window.display_state(),
      },
    );

    let is_visible = matches!(
      window.display_state(),
      DisplayState::Showing | DisplayState::Shown
    );

    if let Err(err) = reposition_window(
      &window,
      *hide_corner,
      &z_order,
      is_visible,
      state,
      config,
    ) {
      tracing::warn!("Failed to set window position: {}", err);
    }

    // Whether the window is either transitioning to or from fullscreen.
    // TODO: This check can be improved since `prev_state` can be
    // fullscreen without it needing to be marked as not fullscreen.
    #[cfg(target_os = "windows")]
    {
      let is_transitioning_fullscreen =
        match (window.prev_state(), window.state()) {
          (Some(_), WindowState::Fullscreen(s)) if !s.maximized => true,
          (Some(WindowState::Fullscreen(_)), _) => true,
          _ => false,
        };

      if is_transitioning_fullscreen {
        if let Err(err) = window.native().mark_fullscreen(matches!(
          window.state(),
          WindowState::Fullscreen(_)
        )) {
          tracing::warn!("Failed to mark window as fullscreen: {}", err);
        }
      }
    }

    // Skip setting taskbar visibility if the window is hidden (has no
    // effect). Since cloaked windows are normally always visible in the
    // taskbar, we only need to set visibility if `show_all_in_taskbar` is
    // `false`.
    #[cfg(target_os = "windows")]
    if config.value.general.hide_method == HideMethod::Cloak
      && !config.value.general.show_all_in_taskbar
      && matches!(
        window.display_state(),
        DisplayState::Showing | DisplayState::Hiding
      )
    {
      if let Err(err) = window.native().set_taskbar_visibility(is_visible)
      {
        tracing::warn!("Failed to set taskbar visibility: {}", err);
      }
    }
  }

  Ok(())
}

/// Whether `reposition_window` has to restore a window natively before it
/// can be positioned: a maximized window that should not be, or a
/// minimized one that should be visible.
///
/// `minimize_pending` is the window's `is_minimize_pending`: the WM asked
/// the OS to minimize it and its `Minimized` event has not arrived within
/// `PENDING_MINIMIZE_TIMEOUT`. Until then its WM state is still a visible
/// one, so a redraw in the meantime (e.g. the sibling redraw another
/// window's minimize queues) must not restore it — that would silently
/// undo the minimize. A request the OS did not complete in time is no
/// longer pending, so the hung window is restored and laid out again.
///
/// `in_flight` is true while a WM-initiated restore of the window is
/// deferred until its flight out of the card lands (`StageManager`): the
/// window stays natively minimized (or, for a live card, cloaked) and is
/// shown by the landing, so a redraw in the meantime must not restore it
/// early either. A live card itself has the `Minimized` state, for which
/// no restore is ever needed: it is natively restored already.
#[allow(clippy::fn_params_excessive_bools)]
fn needs_native_restore(
  state: &WindowState,
  minimize_pending: bool,
  in_flight: bool,
  native_minimized: bool,
  native_maximized: bool,
) -> bool {
  match state {
    // Restore when transitioning from maximized fullscreen to
    // non-maximized fullscreen.
    WindowState::Fullscreen(fullscreen) => {
      !in_flight && !fullscreen.maximized && native_maximized
    }
    // No need to restore a window that will be minimized; transitioning
    // from maximized to minimized works without restoring.
    WindowState::Minimized => false,
    _ => {
      !minimize_pending
        && !in_flight
        && (native_minimized || native_maximized)
    }
  }
}

/// Outer frame rectangle of a window: its layout rect with its border
/// delta applied, as `reposition_window` positions it and as native
/// minimize/restore calls place it.
///
/// While a minimize is pending (`PendingMinimize`), it is the frame rect
/// recorded when the minimize was requested: the window keeps it until the
/// OS minimized it, and the flight into its card starts from it (once the
/// OS did, the native rect is gone and the layout rect is no longer its
/// own).
pub(crate) fn window_frame_rect(
  window: &WindowContainer,
) -> anyhow::Result<Rect> {
  let now = Instant::now();

  if let Some(pending) = window
    .pending_minimize()
    .filter(|pending| pending.is_pending_at(now))
  {
    return Ok(pending.frame_rect);
  }

  Ok(
    window
      .to_rect()?
      .apply_delta(&window.total_border_delta()?, None),
  )
}

/// Safety valve for a hung window: forgets every pending minimize the OS
/// did not complete within `PENDING_MINIMIZE_TIMEOUT`.
///
/// A window the OS did not minimize in time is cleared of its request and
/// flag and, with its siblings, queued for a redraw, so it takes part in
/// the tiling layout again instead of being excluded forever. A window the
/// OS minimized after all only loses the request: its `Minimized` event
/// still converts it as usual. The WM loop runs this at
/// [`WmState::pending_minimize_expiry`].
///
/// Returns whether any window was laid out again, in which case the caller
/// syncs the WM.
pub fn forget_expired_pending_minimizes(state: &mut WmState) -> bool {
  let now = Instant::now();
  let mut changed = false;

  for window in state.windows() {
    let Some(pending) = window.pending_minimize() else {
      continue;
    };

    if pending.is_pending_at(now) {
      continue;
    }

    let is_minimized = window.native().is_minimized().unwrap_or(false);

    tracing::info!(
      "Forgetting the pending minimize of {window}: the OS {} within \
       {PENDING_MINIMIZE_TIMEOUT:?}.",
      if is_minimized {
        "minimized it without an event"
      } else {
        "did not minimize it"
      }
    );

    window.update_native_properties(|properties| {
      properties.set_minimized(is_minimized);
    });

    // A window the OS minimized after all waits for its event; any other
    // is laid out again right away.
    if !is_minimized && window.as_tiling_container().is_ok() {
      if let Some(parent) = window.parent() {
        state
          .pending_sync
          .queue_containers_to_redraw(parent.tiling_children());
        changed = true;
      }
    }
  }

  changed
}

fn reposition_window(
  window: &WindowContainer,
  hide_corner: HideCorner,
  // LINT: `z_order` is only used on Windows.
  #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
  z_order: &WindowZOrder,
  is_visible: bool,
  // LINT: `state` is only used on Windows.
  #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
  state: &WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let rect = window_frame_rect(window)?;

  // For `HideMethod::PlaceInCorner`, we need to reposition hidden windows
  // to the corner of the monitor.
  if config.value.general.hide_method == HideMethod::PlaceInCorner
    && !is_visible
  {
    const VISIBLE_SLIVER: i32 = 1;

    let monitor_rect = window
      .monitor()
      .context("No monitor.")?
      .native_properties()
      .working_area;

    let frame = window.native_properties().frame;

    let position_y = monitor_rect.bottom - VISIBLE_SLIVER;
    let position_x = match hide_corner {
      HideCorner::BottomLeft => {
        monitor_rect.left + VISIBLE_SLIVER - frame.width()
      }
      HideCorner::BottomRight => monitor_rect.right - VISIBLE_SLIVER,
    };

    // Even though the window size is unchanged, `NativeWindow::set_frame`
    // is used instead of `NativeWindow::reposition` because the latter
    // resulted in occasional incorrect positionings on macOS.
    window.native().set_frame(&Rect::from_xy(
      position_x,
      position_y,
      frame.width(),
      frame.height(),
    ))?;

    return Ok(());
  }

  if window.active_drag().is_some() {
    window.native().resize(rect.width(), rect.height())?;
  } else {
    #[cfg(target_os = "macos")]
    window.native().set_frame(&rect)?;

    #[cfg(target_os = "windows")]
    {
      use wm_platform::{
        SWP_ASYNCWINDOWPOS, SWP_FRAMECHANGED, SWP_NOACTIVATE,
        SWP_NOCOPYBITS, SWP_NOSENDCHANGING, WS_MAXIMIZEBOX,
      };

      // Restore window if it's minimized/maximized and shouldn't be. This
      // is needed to be able to move and resize it.
      let in_flight = state.stage_manager.is_in_flight(window.id());
      let should_restore = needs_native_restore(
        &window.state(),
        window.is_minimize_pending(Instant::now()),
        in_flight,
        window.native().is_minimized()?,
        window.native().is_maximized()?,
      );

      if should_restore {
        // Restoring to position has the same effect as `ShowWindow` with
        // `SW_RESTORE`, but doesn't cause a flicker.
        window.native().restore(Some(&rect))?;
      }

      let mut swp_flags = SWP_NOACTIVATE
        | SWP_NOCOPYBITS
        | SWP_NOSENDCHANGING
        | SWP_ASYNCWINDOWPOS;

      match &window.state() {
        // A live card is natively restored (and cloaked): only a window
        // the OS minimized is kept minimized here.
        WindowState::Minimized => {
          if !window.native().is_minimized()?
            && !state.stage_manager.is_live_card(window.id())
          {
            window.native().minimize()?;
          }
        }
        WindowState::Fullscreen(fullscreen)
          if fullscreen.maximized
            && window.native().has_window_style(WS_MAXIMIZEBOX) =>
        {
          if !window.native().is_maximized()? {
            window.native().maximize()?;
          }

          window.native().set_window_pos(z_order, &rect, swp_flags)?;
        }
        _ => {
          swp_flags |= SWP_FRAMECHANGED;

          window.native().set_window_pos(z_order, &rect, swp_flags)?;

          // When there's a mismatch between the DPI of the monitor and the
          // window, the window might be sized incorrectly after the first
          // move. If we set the position twice, inconsistencies after the
          // first move are resolved.
          if window.has_pending_dpi_adjustment() {
            window.native().set_window_pos(z_order, &rect, swp_flags)?;
          }
        }
      }

      // Set visibility based on the hide method. A window whose restore is
      // in flight stays as it is — natively minimized, or cloaked as a
      // live card — until its flight lands: the landing shows it at the
      // rect it lands on. (The window is on a displayed workspace then, so
      // the update below would otherwise show it early.)
      if !in_flight {
        if config.value.general.hide_method == HideMethod::Cloak {
          window.native().set_cloaked(!is_visible)?;
        } else if is_visible {
          window.native().show()?;
        } else {
          window.native().hide()?;
        }
      }
    }
  }

  Ok(())
}

fn jump_cursor(
  focused_container: Container,
  state: &WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let cursor_jump = &config.value.general.cursor_jump;

  let jump_target = match cursor_jump.trigger {
    CursorJumpTrigger::WindowFocus => Some(focused_container),
    CursorJumpTrigger::MonitorFocus => {
      let target_monitor =
        focused_container.monitor().context("No monitor.")?;

      let cursor_monitor = state
        .dispatcher
        .cursor_position()
        .ok()
        .and_then(|pos| state.monitor_at_point(&pos));

      // Jump to the target monitor if the cursor is not already on it.
      cursor_monitor
        .filter(|monitor| monitor.id() != target_monitor.id())
        .map(|_| target_monitor.into())
    }
  };

  if let Some(jump_target) = jump_target {
    let center = jump_target.to_rect()?.center_point();

    if let Err(err) = state.dispatcher.set_cursor_position(&center) {
      tracing::warn!("Failed to set cursor position: {}", err);
    }
  }

  Ok(())
}

fn apply_window_effects(
  // LINT: `window` is only used on Windows.
  #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
  window: &WindowContainer,
  is_focused: bool,
  config: &UserConfig,
) {
  let window_effects = &config.value.window_effects;

  // LINT: `effect_config` is only used on Windows.
  #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
  let effect_config = if is_focused {
    &window_effects.focused_window
  } else {
    &window_effects.other_windows
  };

  // Skip if both focused + non-focused window effects are disabled.
  #[cfg(target_os = "windows")]
  if window_effects.focused_window.border.enabled
    || window_effects.other_windows.border.enabled
  {
    apply_border_effect(window, effect_config);
  }

  #[cfg(target_os = "windows")]
  if window_effects.focused_window.hide_title_bar.enabled
    || window_effects.other_windows.hide_title_bar.enabled
  {
    apply_hide_title_bar_effect(window, effect_config);
  }

  #[cfg(target_os = "windows")]
  if window_effects.focused_window.corner_style.enabled
    || window_effects.other_windows.corner_style.enabled
  {
    apply_corner_effect(window, effect_config);
  }

  #[cfg(target_os = "windows")]
  if window_effects.focused_window.transparency.enabled
    || window_effects.other_windows.transparency.enabled
  {
    apply_transparency_effect(window, effect_config);
  }
}

#[cfg(target_os = "windows")]
fn apply_border_effect(
  window: &WindowContainer,
  effect_config: &WindowEffectConfig,
) {
  let border_color = if effect_config.border.enabled {
    Some(&effect_config.border.color)
  } else {
    None
  };

  _ = window.native().set_border_color(border_color);

  let native = window.native().clone();
  let border_color = border_color.cloned();

  // Re-apply border color after a short delay to better handle
  // windows that change it themselves.
  tokio::task::spawn(async move {
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    _ = native.set_border_color(border_color.as_ref());
  });
}

#[cfg(target_os = "windows")]
fn apply_hide_title_bar_effect(
  window: &WindowContainer,
  effect_config: &WindowEffectConfig,
) {
  _ = window
    .native()
    .set_title_bar_visibility(!effect_config.hide_title_bar.enabled);
}

#[cfg(target_os = "windows")]
fn apply_corner_effect(
  window: &WindowContainer,
  effect_config: &WindowEffectConfig,
) {
  let corner_style = if effect_config.corner_style.enabled {
    &effect_config.corner_style.style
  } else {
    &CornerStyle::Default
  };

  _ = window.native().set_corner_style(corner_style);
}

#[cfg(target_os = "windows")]
fn apply_transparency_effect(
  window: &WindowContainer,
  effect_config: &WindowEffectConfig,
) {
  let transparency = if effect_config.transparency.enabled {
    &effect_config.transparency.opacity
  } else {
    // Reset the transparency to default.
    &OpacityValue::from_alpha(u8::MAX)
  };

  _ = window.native().set_transparency(transparency);
}

#[cfg(test)]
mod tests {
  use std::time::{Duration, Instant};

  use tokio::sync::mpsc;
  use wm_common::{FullscreenStateConfig, WindowState};
  use wm_platform::{Dispatcher, Rect};

  use crate::{
    commands::{
      container::{attach_container, set_focused_descendant},
      general::platform_sync::{
        forget_expired_pending_minimizes, needs_native_restore,
        window_frame_rect, windows_to_bring_to_front, windows_to_update,
      },
    },
    models::{
      Monitor, RootContainer, TilingWindow, WindowContainer, Workspace,
      PENDING_MINIMIZE_TIMEOUT,
    },
    traits::{CommonGetters, WindowGetters},
    wm_state::WmState,
  };

  /// A displayed workspace with three tiling windows (`a` focused) on one
  /// monitor, with its workspace queued for a z-order update.
  fn state_with_windows() -> (WmState, TilingWindow, TilingWindow) {
    let a = TilingWindow::mock().title("a".to_string()).call();
    let b = TilingWindow::mock().title("b".to_string()).call();
    let c = TilingWindow::mock().title("c".to_string()).call();

    let workspace = Workspace::mock()
      .name("1".to_string())
      .tiling_containers(vec![
        a.clone().into(),
        b.clone().into(),
        c.clone().into(),
      ])
      .call();
    let monitor =
      Monitor::mock().workspaces(vec![workspace.clone()]).call();
    let root = RootContainer::new();
    attach_container(&monitor.clone().into(), &root.clone().into(), None)
      .unwrap();

    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let (exit_tx, _exit_rx) = mpsc::unbounded_channel();
    let mut state = WmState::new(Dispatcher::mock(), event_tx, exit_tx);
    state.root_container = root;
    set_focused_descendant(&a.clone().into(), None);
    state.pending_sync.queue_workspace_to_reorder(workspace);

    (state, a, b)
  }

  /// Windows whose minimize is still in flight (recorded by the WM's
  /// minimize request) are not brought to front: `set_z_order` would
  /// show, i.e. restore, them.
  #[test]
  fn windows_being_minimized_are_not_brought_to_front() {
    let (state, a, b) = state_with_windows();

    assert_eq!(
      titles(
        windows_to_bring_to_front(&a.clone().into(), &state).unwrap()
      ),
      vec!["a", "b", "c"]
    );

    request_minimize(&b.clone().into(), Instant::now());

    assert_eq!(
      titles(
        windows_to_bring_to_front(&a.clone().into(), &state).unwrap()
      ),
      vec!["a", "c"],
      "a window with a pending minimize must not be shown again"
    );
  }

  /// A redraw must not restore a window whose minimize the WM requested
  /// but whose `Minimized` event has not arrived yet; only a window that
  /// is natively minimized or maximized without such a pending request is
  /// restored, and a window about to be minimized never is. A window
  /// whose restore is deferred until its flight lands (`in_flight`) is
  /// not restored either; the landing restores it.
  #[test]
  fn pending_minimize_is_not_undone_by_a_redraw() {
    assert!(needs_native_restore(
      &WindowState::Tiling,
      false,
      false,
      true,
      false
    ));
    assert!(!needs_native_restore(
      &WindowState::Tiling,
      true,
      false,
      true,
      false
    ));
    assert!(!needs_native_restore(
      &WindowState::Tiling,
      true,
      false,
      false,
      true
    ));
    // Fullscreen windows are restored only when they should not be
    // maximized.
    let fullscreen = FullscreenStateConfig {
      maximized: false,
      ..FullscreenStateConfig::default()
    };
    assert!(needs_native_restore(
      &WindowState::Fullscreen(fullscreen.clone()),
      false,
      false,
      false,
      true
    ));
    assert!(!needs_native_restore(
      &WindowState::Fullscreen(fullscreen.clone()),
      false,
      true,
      true,
      true
    ));
    assert!(!needs_native_restore(
      &WindowState::Fullscreen(FullscreenStateConfig {
        maximized: true,
        ..fullscreen
      }),
      false,
      false,
      false,
      true
    ));
    assert!(!needs_native_restore(
      &WindowState::Minimized,
      false,
      false,
      true,
      true
    ));
  }

  /// A window whose restore is deferred until its flight out of the card
  /// lands stays natively minimized through any redraw: its WM state is
  /// visible, but `in_flight` keeps `needs_native_restore` false.
  #[test]
  fn in_flight_restore_is_not_done_by_a_redraw() {
    for state in [
      WindowState::Tiling,
      WindowState::Floating(wm_common::FloatingStateConfig::default()),
    ] {
      assert!(
        needs_native_restore(&state, false, false, true, false),
        "{state:?} should be restored once the flight landed"
      );
      assert!(
        !needs_native_restore(&state, false, true, true, false),
        "{state:?} must stay minimized while its restore is in flight"
      );
    }

    // A non-maximized fullscreen window that a redraw would restore
    // (because it is natively maximized) also waits for its landing.
    let fullscreen = WindowState::Fullscreen(FullscreenStateConfig {
      maximized: false,
      ..FullscreenStateConfig::default()
    });
    assert!(needs_native_restore(&fullscreen, false, false, false, true));
    assert!(!needs_native_restore(&fullscreen, false, true, false, true));
  }

  /// Sorted titles of the given windows.
  fn titles(
    windows: impl IntoIterator<Item = WindowContainer>,
  ) -> Vec<String> {
    let mut titles: Vec<String> = windows
      .into_iter()
      .map(|window| window.native_properties().title)
      .collect();
    titles.sort();
    titles
  }

  /// Marks `window`'s minimize as requested at `requested_at`, keeping the
  /// frame rect (11, 22, 333 × 444).
  fn request_minimize(window: &WindowContainer, requested_at: Instant) {
    window.update_native_properties(|properties| {
      properties.note_minimize_requested(
        requested_at,
        Rect::from_xy(11, 22, 333, 444),
      );
    });
  }

  /// Marks `window`'s minimize as requested too long ago to be pending.
  fn request_expired_minimize(window: &WindowContainer) {
    request_minimize(
      window,
      Instant::now()
        .checked_sub(PENDING_MINIMIZE_TIMEOUT + Duration::from_secs(1))
        .unwrap(),
    );
  }

  /// Through the window's predicate: a minimize pending within the
  /// timeout is not undone by a redraw, and one the OS did not complete in
  /// time is, so the window is laid out again.
  #[test]
  fn expired_pending_minimize_is_undone_by_a_redraw() {
    let (_state, _a, b) = state_with_windows();
    let window = b.clone().into();

    request_minimize(&window, Instant::now());
    assert!(!needs_native_restore(
      &WindowState::Tiling,
      window.is_minimize_pending(Instant::now()),
      false,
      true,
      false
    ));

    request_expired_minimize(&window);
    assert!(needs_native_restore(
      &WindowState::Tiling,
      window.is_minimize_pending(Instant::now()),
      false,
      true,
      false
    ));
  }

  /// While a minimize is pending, a window's frame rect is the one
  /// recorded when the minimize was requested (the flight into its card
  /// starts from it, since the native rect is gone by then); once the
  /// pending phase is over, it is the layout rect again.
  #[test]
  fn pending_window_keeps_its_recorded_frame_rect() {
    let (_state, _a, b) = state_with_windows();
    let window = b.clone().into();

    let layout_rect = window_frame_rect(&window).unwrap();
    assert_eq!(layout_rect, Rect::from_xy(560, 0, 560, 1000));

    request_minimize(&window, Instant::now());
    assert_eq!(
      window_frame_rect(&window).unwrap(),
      Rect::from_xy(11, 22, 333, 444),
      "a pending window keeps its recorded frame rect"
    );

    request_expired_minimize(&window);
    assert_eq!(
      window_frame_rect(&window).unwrap(),
      layout_rect,
      "after the timeout the layout rect applies again"
    );
  }

  /// A redraw updates the windows queued for it or to be brought to front,
  /// most recently focused first, but never a window whose minimize is
  /// pending: it keeps its last rect until the OS minimized it. Once the
  /// timeout passed, it is laid out again.
  #[test]
  fn windows_to_update_skip_pending_minimizes() {
    let (state, a, b) = state_with_windows();
    let updated = |state: &WmState| {
      titles(
        windows_to_update(&a.clone().into(), state)
          .unwrap()
          .into_iter()
          .map(|to_update| to_update.window),
      )
    };

    assert_eq!(updated(&state), vec!["a", "b", "c"]);

    request_minimize(&b.clone().into(), Instant::now());
    assert_eq!(
      updated(&state),
      vec!["a", "c"],
      "a window whose minimize is pending is neither repositioned nor \
       brought to front"
    );

    request_expired_minimize(&b.clone().into());
    assert_eq!(updated(&state), vec!["a", "b", "c"]);
  }

  /// A live card is left alone by a redraw: its window is natively
  /// restored but cloaked, so repositioning it would minimize it and
  /// bringing it to front would show it. It is neither repositioned nor
  /// brought to front, and no restore is ever needed for it.
  #[test]
  fn windows_to_update_skip_live_cards() {
    let (mut state, a, b) = state_with_windows();
    state.stage_manager.enable_live_cards(true);
    state.stage_manager.mark_live_card(b.id());

    assert_eq!(
      titles(
        windows_to_update(&a.clone().into(), &state)
          .unwrap()
          .into_iter()
          .map(|to_update| to_update.window),
      ),
      vec!["a", "c"],
      "a live card is neither repositioned nor brought to front"
    );
    assert_eq!(
      titles(
        windows_to_bring_to_front(&a.clone().into(), &state).unwrap()
      ),
      vec!["a", "c"],
      "a live card is never brought to front"
    );
    assert!(!needs_native_restore(
      &WindowState::Minimized,
      false,
      false,
      false,
      false
    ));
  }

  /// Safety valve for a hung window: a minimize the OS did not complete
  /// within `PENDING_MINIMIZE_TIMEOUT` is forgotten — the window's flag
  /// and request are cleared and its siblings are queued for a redraw, so
  /// it is laid out again — while a request within the timeout is kept.
  /// The WM loop runs the valve at the earliest expiry.
  #[test]
  fn expired_pending_minimize_is_forgotten_and_laid_out_again() {
    let (mut state, _a, b) = state_with_windows();
    let window = b.clone().into();
    let requested_at = Instant::now();

    request_minimize(&window, requested_at);
    assert_eq!(
      state.pending_minimize_expiry(),
      Some(requested_at + PENDING_MINIMIZE_TIMEOUT),
      "the valve is due one timeout after the request"
    );

    assert!(
      !forget_expired_pending_minimizes(&mut state),
      "a request within the timeout is kept"
    );
    assert!(window.is_minimize_pending(Instant::now()));
    assert_eq!(state.windows_to_redraw(), Vec::<WindowContainer>::new());

    request_expired_minimize(&window);
    assert!(state
      .pending_minimize_expiry()
      .is_some_and(|expiry| expiry <= Instant::now()));

    assert!(forget_expired_pending_minimizes(&mut state));
    assert!(window.pending_minimize().is_none());
    assert!(!window.native_properties().is_minimized);
    assert_eq!(
      titles(state.windows_to_redraw()),
      vec!["a", "b", "c"],
      "the window and its siblings are laid out again"
    );
    assert_eq!(state.pending_minimize_expiry(), None);
  }
}

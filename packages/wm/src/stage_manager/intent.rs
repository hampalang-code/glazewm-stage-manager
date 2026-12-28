use uuid::Uuid;
use wm_common::{InvokeCommand, InvokeFocusCommand};

/// An interaction with a card in the stage manager strip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StageIntent {
  /// Restore (unminimize) all windows of a card and focus the card's
  /// front window.
  RestoreWindows {
    /// IDs of the card's windows, front window first; the first window
    /// is focused after all windows are restored.
    window_ids: Vec<Uuid>,
  },

  /// Close all windows of a card.
  CloseWindows {
    /// IDs of the card's windows, front window first.
    window_ids: Vec<Uuid>,
  },
}

impl StageIntent {
  /// Converts the intent into the sequence of command pairs that
  /// `WindowManager::process_commands` takes: each command to run and
  /// the subject container ID it applies to (if any).
  ///
  /// `RestoreWindows` unminimizes every window and then focuses the front
  /// window; an intent without windows yields no commands.
  /// `CloseWindows` closes every window in order.
  ///
  /// Windows are unminimized back to front so that the front window's
  /// native restore is the last foreground change (restoring a window
  /// activates it, and the OS focus events from the restores arrive
  /// after the commands have been queued). The explicit focus of the
  /// front window then matches the last restore, so the front window
  /// ends up focused.
  pub fn to_commands(&self) -> Vec<(InvokeCommand, Option<Uuid>)> {
    match self {
      StageIntent::RestoreWindows { window_ids } => {
        let mut commands: Vec<(InvokeCommand, Option<Uuid>)> = window_ids
          .iter()
          .rev()
          .map(|window_id| {
            (InvokeCommand::ToggleMinimized, Some(*window_id))
          })
          .collect();

        if let Some(front_window_id) = window_ids.first() {
          commands.push((
            InvokeCommand::Focus(InvokeFocusCommand {
              container_id: Some(*front_window_id),
              ..InvokeFocusCommand::default()
            }),
            None,
          ));
        }

        commands
      }
      StageIntent::CloseWindows { window_ids } => window_ids
        .iter()
        .map(|window_id| (InvokeCommand::Close, Some(*window_id)))
        .collect(),
    }
  }
}

#[cfg(test)]
mod tests {
  use uuid::Uuid;
  use wm_common::{InvokeCommand, InvokeFocusCommand};

  use crate::stage_manager::intent::StageIntent;

  #[test]
  fn restore_windows_intent_unminimizes_all_then_focuses_front_window() {
    let front = Uuid::new_v4();
    let middle = Uuid::new_v4();
    let back = Uuid::new_v4();

    let intent = StageIntent::RestoreWindows {
      window_ids: vec![front, middle, back],
    };

    assert_eq!(
      intent.to_commands(),
      vec![
        (InvokeCommand::ToggleMinimized, Some(back)),
        (InvokeCommand::ToggleMinimized, Some(middle)),
        (InvokeCommand::ToggleMinimized, Some(front)),
        (
          InvokeCommand::Focus(InvokeFocusCommand {
            container_id: Some(front),
            ..InvokeFocusCommand::default()
          }),
          None,
        ),
      ]
    );
  }

  #[test]
  fn restore_windows_intent_without_windows_yields_no_commands() {
    let intent = StageIntent::RestoreWindows {
      window_ids: Vec::new(),
    };

    assert_eq!(intent.to_commands(), Vec::new());
  }

  #[test]
  fn close_windows_intent_maps_each_window_to_close_command() {
    let front = Uuid::new_v4();
    let back = Uuid::new_v4();

    let intent = StageIntent::CloseWindows {
      window_ids: vec![front, back],
    };

    assert_eq!(
      intent.to_commands(),
      vec![
        (InvokeCommand::Close, Some(front)),
        (InvokeCommand::Close, Some(back)),
      ]
    );
  }

  #[test]
  fn close_windows_intent_without_windows_yields_no_commands() {
    let intent = StageIntent::CloseWindows {
      window_ids: Vec::new(),
    };

    assert_eq!(intent.to_commands(), Vec::new());
  }
}

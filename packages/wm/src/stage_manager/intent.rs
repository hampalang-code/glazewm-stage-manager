use uuid::Uuid;
use wm_common::{InvokeCommand, InvokeFocusCommand};

/// An interaction with a card in the stage manager strip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StageIntent {
  /// Restore (unminimize) and focus a minimized window.
  RestoreWindow {
    /// ID of the window to restore.
    window_id: Uuid,
  },

  /// Close a minimized window.
  CloseWindow {
    /// ID of the window to close.
    window_id: Uuid,
  },
}

impl StageIntent {
  /// Converts the intent into the sequence of command pairs that
  /// `WindowManager::process_commands` takes: each command to run and
  /// the subject container ID it applies to (if any).
  pub fn to_commands(&self) -> Vec<(InvokeCommand, Option<Uuid>)> {
    match self {
      StageIntent::RestoreWindow { window_id } => vec![
        (InvokeCommand::ToggleMinimized, Some(*window_id)),
        (
          InvokeCommand::Focus(InvokeFocusCommand {
            container_id: Some(*window_id),
            ..InvokeFocusCommand::default()
          }),
          None,
        ),
      ],
      StageIntent::CloseWindow { window_id } => {
        vec![(InvokeCommand::Close, Some(*window_id))]
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use uuid::Uuid;
  use wm_common::{InvokeCommand, InvokeFocusCommand};

  use crate::stage_manager::intent::StageIntent;

  #[test]
  fn restore_window_intent_unminimizes_then_focuses_window() {
    let window_id = Uuid::new_v4();

    let intent = StageIntent::RestoreWindow { window_id };

    assert_eq!(
      intent.to_commands(),
      vec![
        (InvokeCommand::ToggleMinimized, Some(window_id)),
        (
          InvokeCommand::Focus(InvokeFocusCommand {
            container_id: Some(window_id),
            ..InvokeFocusCommand::default()
          }),
          None,
        ),
      ]
    );
  }

  #[test]
  fn close_window_intent_maps_to_close_command_with_subject() {
    let window_id = Uuid::new_v4();

    let intent = StageIntent::CloseWindow { window_id };

    assert_eq!(
      intent.to_commands(),
      vec![(InvokeCommand::Close, Some(window_id))]
    );
  }
}

use uuid::Uuid;
use wm_common::{InvokeCommand, InvokeFocusCommand};

/// An interaction with a pile in the stage manager strip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StageIntent {
  /// Activate the stowed workspace of a pile.
  FocusWorkspace {
    /// Name of the workspace to focus.
    name: String,
  },

  /// Close one of the pile's windows.
  CloseWindow {
    /// ID of the window to close.
    window_id: Uuid,
  },
}

impl StageIntent {
  /// Converts the intent into the command pair that
  /// `WindowManager::process_commands` takes: the command to run and the
  /// subject container ID it applies to (if any).
  pub fn to_command(&self) -> (InvokeCommand, Option<Uuid>) {
    match self {
      StageIntent::FocusWorkspace { name } => (
        InvokeCommand::Focus(InvokeFocusCommand {
          workspace: Some(name.clone()),
          ..InvokeFocusCommand::default()
        }),
        None,
      ),
      StageIntent::CloseWindow { window_id } => {
        (InvokeCommand::Close, Some(*window_id))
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
  fn focus_workspace_intent_maps_to_focus_command() {
    let intent = StageIntent::FocusWorkspace {
      name: "2".to_string(),
    };

    let (command, subject_container_id) = intent.to_command();

    assert_eq!(
      command,
      InvokeCommand::Focus(InvokeFocusCommand {
        workspace: Some("2".to_string()),
        ..InvokeFocusCommand::default()
      })
    );
    assert_eq!(subject_container_id, None);
  }

  #[test]
  fn close_window_intent_maps_to_close_command_with_subject() {
    let window_id = Uuid::new_v4();

    let intent = StageIntent::CloseWindow { window_id };

    let (command, subject_container_id) = intent.to_command();

    assert_eq!(command, InvokeCommand::Close);
    assert_eq!(subject_container_id, Some(window_id));
  }
}

//! The Connect panel: the one command a harness is pointed at Zeus with.
//!
//! A harness is configured once with a stable stdio command, not with a URL and a token. The command
//! runs `zeus mcp-bridge --profile <id>`; the bridge follows the listener's port from the session card
//! and then pairs, so the first call asks the owner to approve a code. A moving port, a restart or a
//! rotated credential therefore never makes the copied snippet stale, and there is no secret in it.
//!
//! Two shapes of the same command are drawn because harnesses differ only in where the command goes:
//! Claude Code's own add line, and the JSON every other harness reads.

use super::CONTROL;
use crate::gui::ui::common::section_heading;
use egui::{Align, RichText, Ui, vec2};
use egui_elements::{Button, Label, Theme};
use serde_json::json;
use zeus_core::persisted::{PersistedFile, file_path};

/// What one pass of the panel did: what to say about a press.
#[derive(Default)]
pub struct Outcome {
   /// The words the panel raised, when a copy is worth saying out loud.
   pub notice: Option<String>,
}

/// Draw the bridge command for one profile.
///
/// `running` only colours the status sentence: the command is stable whether the listener is up now or
/// the harness will start it before Zeus.
pub fn show(ui: &mut Ui, theme: &Theme, profile: &str, running: bool) -> Outcome {
   section_heading(ui, theme.typography.large, "Connect");

   let intro = concat!(
      "Paste one of these into the harness once. It starts the bridge, which reads Zeus's ",
      "session file as it runs and then asks you to approve a short code in Zeus. There is ",
      "no port or token in the snippet, so it survives a restart or a moved listener.",
   );
   let status = match running {
      true => {
         "Zeus is listening; the bridge will connect on the harness's next start, and ask you \
               to approve its code."
      }
      false => {
         "Zeus is not listening yet; start it and the bridge will connect and ask for approval."
      }
   };

   ui.add(Label::text(RichText::new(intro).size(theme.typography.normal)).wrap());
   ui.add_space(theme.spacing.xs);
   ui.add(Label::text(RichText::new(status).size(theme.typography.normal)).wrap());

   ui.add_space(theme.spacing.md);

   let executable = executable();
   let session = session_path();
   let json = fill_json(&executable, profile, &session);
   let command = fill_command(&executable, profile, &session);
   let mut outcome = Outcome::default();

   ui.label(RichText::new("Any harness with a JSON config").size(theme.typography.large));
   ui.add_space(theme.spacing.sm);
   plate(ui, theme, &json);

   ui.add_space(theme.spacing.sm);

   if copy_button(ui, theme, "Copy JSON snippet") {
      ui.ctx().copy_text(json);
      outcome.notice = Some("Bridge snippet copied; no token or port in it.".to_owned());
   }

   ui.add_space(theme.spacing.md);

   ui.label(RichText::new("Claude Code").size(theme.typography.large));
   ui.add_space(theme.spacing.sm);
   plate(ui, theme, &command);

   ui.add_space(theme.spacing.sm);

   if copy_button(ui, theme, "Copy command") {
      ui.ctx().copy_text(command);
      outcome.notice = Some("Bridge command copied; no token or port in it.".to_owned());
   }

   outcome
}

/// The executable a harness should spawn.
///
/// The running binary is the installed app; a build artifact is still a working path for a developer.
fn executable() -> String {
   std::env::current_exe()
      .map(|path| path.display().to_string())
      .unwrap_or_else(|_| "zeus".to_owned())
}

/// The session card's absolute path, so the bridge does not depend on the harness's working directory.
fn session_path() -> String {
   let path = file_path(PersistedFile::Mcp).unwrap_or_else(|_| "data/mcp.json".into());

   std::env::current_dir()
      .map(|cwd| cwd.join(&path))
      .unwrap_or(path)
      .display()
      .to_string()
}

/// The JSON every generic harness reads.
fn fill_json(executable: &str, profile: &str, session: &str) -> String {
   let config = json!({
       "mcpServers": {
           "zeus": {
               "command": executable,
               "args": ["mcp-bridge", "--profile", profile, "--session", session],
           }
       }
   });

   serde_json::to_string_pretty(&config).expect("the bridge config is JSON")
}

/// The Claude Code line.
fn fill_command(executable: &str, profile: &str, session: &str) -> String {
   format!(
      "claude mcp add --transport stdio zeus -- \"{executable}\" mcp-bridge --profile {profile} \
       --session \"{session}\""
   )
}

/// One monospaced plate, the frame telling a reader where the text starts and ends.
fn plate(ui: &mut Ui, theme: &Theme, text: &str) {
   theme.frame1.show(ui, |ui| {
      ui.add(Label::text(RichText::new(text).monospace().size(theme.typography.normal)).wrap());
   });
}

/// One copy control, at the page's button height so the rows line up.
fn copy_button(ui: &mut Ui, theme: &Theme, label: &str) -> bool {
   let button = Button::new(RichText::new(label).size(theme.typography.normal))
      .min_size(vec2(220.0, CONTROL))
      .label_align(Align::Center);

   ui.add(button).clicked()
}

#[cfg(test)]
mod tests {
   use super::*;

   const PROFILE: &str = "0123456789abcdef0123456789abcdef";
   const SESSION: &str = "/tmp/zeus/data/mcp.json";

   #[test]
   fn the_json_names_the_bridge_the_profile_and_the_session() {
      let snippet = fill_json("/opt/zeus/zeus", PROFILE, SESSION);
      let parsed: serde_json::Value = serde_json::from_str(&snippet).expect("valid JSON");

      assert_eq!(
         parsed.pointer("/mcpServers/zeus/command").and_then(|v| v.as_str()),
         Some("/opt/zeus/zeus")
      );
      assert_eq!(
         parsed.pointer("/mcpServers/zeus/args"),
         Some(&json!([
            "mcp-bridge",
            "--profile",
            PROFILE,
            "--session",
            SESSION
         ]))
      );
   }

   #[test]
   fn the_command_names_the_bridge_the_profile_and_the_session() {
      let command = fill_command("/opt/zeus/zeus", PROFILE, SESSION);

      assert!(command.contains("/opt/zeus/zeus"), "{command}");
      assert!(command.contains("mcp-bridge"), "{command}");
      assert!(command.contains(PROFILE), "{command}");
      assert!(command.contains(SESSION), "{command}");
      assert!(!command.contains("http"), "{command}");
   }

   #[test]
   fn neither_shape_carries_a_port_or_a_token() {
      let json = fill_json("/opt/zeus/zeus", PROFILE, SESSION);
      let command = fill_command("/opt/zeus/zeus", PROFILE, SESSION);

      for snippet in [json, command] {
         assert!(!snippet.contains("127.0.0.1"), "{snippet}");
         assert!(!snippet.contains("Bearer"), "{snippet}");
         assert!(!snippet.contains("65502"), "{snippet}");
      }
   }
}

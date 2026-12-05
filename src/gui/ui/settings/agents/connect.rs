//! The Connect panel: the one command a harness is pointed at Zeus with.
//!
//! A harness is configured once with a stable stdio command, not with a URL and a token. The command
//! runs `zeus mcp-bridge --profile <id>`; the bridge follows the listener's port from the session card
//! and then pairs, so the first call asks the owner to approve a code. A moving port, a restart or a new
//! pairing therefore never makes the copied snippet stale, and there is no secret in it.
//!
//! One shape is drawn: the JSON every harness reads, which its own config file takes as it stands. The
//! two paths it names are properties of the process — where the binary is, and where the session card
//! is — so they are resolved once, on a worker, and the snippet is rebuilt only when the agent whose id
//! it carries changes. Drawing the panel costs neither a syscall nor a JSON serialisation.
//!
//! The first call pairs, and the server's own instructions are what carry the rest: the bridge shows the
//! run's identity and stops, so a user looking at Zeus's window has the words to compare in front of
//! them. Nothing in the snippet is specific to that — it names a command, a profile and a card.

use super::CONTROL;
use crate::gui::ui::common::section_heading;
use egui::{Align, RichText, Ui, vec2};
use egui_elements::{Button, Label, Theme};
use serde_json::json;
use std::path::PathBuf;
use std::sync::OnceLock;
use zeus_core::agent::AgentProfileId;
use zeus_core::persisted::{PersistedFile, file_path};

/// What one pass of the panel did: what to say about a press.
#[derive(Default)]
pub struct Outcome {
   /// The words the panel raised, when a copy is worth saying out loud.
   pub notice: Option<String>,
}

/// The Connect panel, and the snippet it is about.
///
/// The panel is opened for an agent, not drawn blind: [`Connect::open`] starts the one worker that
/// resolves [`PATHS`], and the frame after it draws a real command instead of a placeholder.
#[derive(Default)]
pub struct Connect {
   /// The snippet, and the agent whose id is in it. Rebuilt only when a different agent is drawn.
   snippet: Option<(AgentProfileId, String)>,
   /// Whether the worker that resolves the paths is running, so a frame that draws the panel while it
   /// is still working asks for no second one.
   resolving: bool,
}

impl Connect {
   /// Open the panel for an agent, resolving the two paths its snippet names.
   ///
   /// Called where the agent is selected rather than from the draw: the frame already holds the context
   /// write lock, so this is the only place an answer can be waited for without a reader waiting too.
   /// The second call is a no-op, because the paths are a property of the process rather than of a run.
   pub fn open(&mut self) {
      if PATHS.get().is_some() || self.resolving {
         return;
      }

      self.resolving = true;

      crate::runtime::rt().spawn_blocking(|| {
         resolve();

         // The next frame draws the real command; without this it would wait for the pointer to move.
         crate::gui::SHARED_GUI.read(|gui| gui.request_repaint());
      });
   }

   /// Draw the bridge snippet for one agent.
   fn show(&mut self, ui: &mut Ui, theme: &Theme, profile: &AgentProfileId) -> Outcome {
      section_heading(ui, theme.typography.large, "Connect");

      let intro = "Give this snippet below to your AI Agent";

      ui.add(Label::text(
         RichText::new(intro).size(theme.typography.normal),
      ));

      // The first call stops here, and the agent is told to show the identity it stops on: saying so
      // on the panel is what keeps the window from arriving as a question with no context.
      let pairing = "Its first call asks you to approve the connection in Zeus. The agent shows you \
         the six-word identity to compare with the window.";

      ui.add(Label::text(RichText::new(pairing).size(theme.typography.small)).wrap());

      ui.add_space(theme.spacing.md);

      let mut outcome = Outcome::default();

      let Some(snippet) = self.snippet_for(profile) else {
         // The first frame or two, while the worker resolves the paths the command names.
         ui.add(Label::text(
            RichText::new("Preparing the bridge command…").size(theme.typography.normal),
         ));

         return outcome;
      };

      plate(ui, theme, &snippet);

      ui.add_space(theme.spacing.sm);

      if copy_button(ui, theme, "Copy JSON snippet") {
         ui.ctx().copy_text(snippet);
         outcome.notice = Some("Snippet copied".to_owned());
      }

      outcome
   }

   /// The snippet for this agent, built from the resolved paths.
   ///
   /// `None` until the worker has answered: a command naming an invented path would be pasted into a
   /// harness and fail at its own start, which is worse than a frame that says it is preparing one.
   fn snippet_for(&mut self, profile: &AgentProfileId) -> Option<String> {
      if let Some((for_profile, snippet)) = &self.snippet
         && for_profile == profile
      {
         return Some(snippet.clone());
      }

      let paths = PATHS.get()?;
      let snippet = fill_json(
         &paths.executable,
         profile.as_str(),
         &paths.session,
      );

      self.snippet = Some((profile.clone(), snippet.clone()));

      Some(snippet)
   }
}

/// Draw the Connect panel for one profile.
pub fn show(
   connect: &mut Connect,
   ui: &mut Ui,
   theme: &Theme,
   profile: &AgentProfileId,
) -> Outcome {
   connect.show(ui, theme, profile)
}

/// The two places a bridge command names, resolved once for the life of the process.
static PATHS: OnceLock<Paths> = OnceLock::new();

/// The two places a bridge command names.
pub struct Paths {
   /// The running binary, as a harness should spawn it.
   executable: String,
   /// The session card, absolute so the bridge does not depend on the harness's working directory.
   session: String,
}

/// Resolve [`PATHS`] now, if nothing has yet. Never on the frame path.
fn resolve() -> &'static Paths {
   PATHS.get_or_init(|| Paths {
      executable: executable(),
      session: session_path(),
   })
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
   let path: PathBuf = file_path(PersistedFile::Mcp).unwrap_or_else(|_| "data/mcp.json".into());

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

   fn id(profile: &str) -> AgentProfileId {
      serde_json::from_str(&format!("\"{profile}\"")).expect("a profile id")
   }

   /// The panel after the worker has answered, which is the state every frame after the first is in.
   fn resolved() -> Connect {
      resolve();

      Connect::default()
   }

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
   fn the_snippet_carries_no_port_and_no_token() {
      let snippet = fill_json("/opt/zeus/zeus", PROFILE, SESSION);

      assert!(!snippet.contains("127.0.0.1"), "{snippet}");
      assert!(!snippet.contains("Bearer"), "{snippet}");
      assert!(!snippet.contains("65502"), "{snippet}");
   }

   /// The whole point of the state: a frame that redraws the same agent must not rebuild the snippet,
   /// and two panels in one process share the paths resolved once.
   #[test]
   fn the_snippet_is_built_once_per_agent() {
      let mut connect = resolved();
      let profile = id(PROFILE);
      let first = connect.snippet_for(&profile).expect("the resolved paths");

      assert_eq!(
         connect.snippet_for(&profile).as_deref(),
         Some(first.as_str())
      );

      // A second panel shares those paths without resolving them again.
      let mut elsewhere = Connect::default();

      assert_eq!(
         elsewhere.snippet_for(&profile).as_deref(),
         Some(first.as_str())
      );

      // A different agent is a different command, so that one is rebuilt.
      let other = id("fedcba9876543210fedcba9876543210");
      let other_snippet = connect.snippet_for(&other).expect("the resolved paths");

      assert!(
         other_snippet.contains(other.as_str()),
         "{other_snippet}"
      );
      assert_ne!(other_snippet, first);
   }

   #[test]
   fn the_paths_name_the_running_binary_and_the_session_card() {
      let paths = resolve();

      // Not "ends with zeus": under cargo test the running binary is the test harness, which is
      // exactly why the panel resolves this rather than spelling it.
      assert!(
         !paths.executable.is_empty(),
         "a harness needs a binary to spawn"
      );
      assert!(
         paths.session.ends_with("mcp.json"),
         "{}",
         paths.session
      );
      assert!(
         std::path::Path::new(&paths.session).is_absolute(),
         "{} must not depend on the harness's working directory",
         paths.session
      );
   }
}

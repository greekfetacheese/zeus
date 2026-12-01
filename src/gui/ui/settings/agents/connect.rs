//! The Connect panel: the one config a harness is pointed at Zeus with.
//!
//! The snippet is a complete file the user can paste without assembling JSON by hand -- that is the
//! difference between a feature a blind user can turn on and one that needs sighted help. A second
//! snippet is a second shape of the same address, so the panel offers the one every harness reads.
//!
//! The token is not drawn beside it: it is inside the snippet, which is the only thing a user does
//! with it, so the panel also carries the Done that dismisses it.

use super::CONTROL;
use crate::gui::ui::common::section_heading;
use egui::{Align, RichText, Ui, vec2};
use egui_elements::{Button, Label, Theme};

/// The harness the panel offers, named so the heading says how it connects as well as where.
const HARNESS: &str = "Any harness with a JSON config (http)";

/// The words to paste: `{port}` and `{token}` are replaced.
const TEMPLATE: &str = "{\n  \"mcpServers\": {\n    \"zeus\": {\n      \
                  \"type\": \"http\",\n      \
                  \"url\": \"http://127.0.0.1:{port}/mcp\",\n      \
                  \"headers\": { \"Authorization\": \"Bearer {token}\" }\n    }\n  }\n}";

/// What one pass of the panel did: whether the token was dismissed, and what to say about a press.
#[derive(Default)]
pub struct Outcome {
   /// Whether Done was pressed: the token is not kept on screen after it.
   pub done: bool,
   /// The words the panel raised, when a press is worth saying out loud.
   pub notice: Option<String>,
}

/// Draw the panel for a credential in hand, and answer what its presses did.
///
/// The snippet is where the token is read: it is shown once and this is the only screen that carries
/// it, so the panel is also the only place the credential is copied from and dismissed.
///
/// `port` is `None` while the listener has not come up: the snippet still names the harness, but
/// the address it would carry is not known, and a snippet with a guessed port is worse than none.
pub fn show(ui: &mut Ui, theme: &Theme, port: Option<u16>, token: &str) -> Outcome {
   section_heading(ui, theme.typography.large, "Connect");

   let intro = "Paste this into the harness. The token in the snippet is shown once, so copy it \
                now: Zeus keeps only its hash.";

   ui.add(Label::text(RichText::new(intro).size(theme.typography.normal)).wrap());

   ui.add_space(theme.spacing.md);

   ui.label(RichText::new(HARNESS).size(theme.typography.large));

   ui.add_space(theme.spacing.sm);

   let snippet = port.map(|port| fill(TEMPLATE, port, token));

   match &snippet {
      // The config is a file rather than a line of prose, so it sits on its own plate: the frame is
      // what says where the text starts and ends, which is what makes it one thing to copy.
      Some(snippet) => {
         theme.frame1.show(ui, |ui| {
            ui.add(
               Label::text(RichText::new(snippet).monospace().size(theme.typography.normal)).wrap(),
            );
         });
      }
      None => {
         ui.add(
            Label::text(
               RichText::new("The server has not come up yet, so the address is not known.")
                  .size(theme.typography.normal),
            )
            .wrap(),
         );
      }
   }

   ui.add_space(theme.spacing.sm);

   // One row: the snippet is what a user copies, and Done is how this screen ends. Both are always
   // drawn — a button that appears a frame after the address does is a row that jumps under the
   // pointer — and the copy is greyed out until there is something to copy. Done stays live either
   // way, because the token still has to be dismissed from here.
   let mut outcome = Outcome::default();

   ui.horizontal(|ui| {
      ui.spacing_mut().item_spacing.x = theme.spacing.sm;

      let copy = Button::new(RichText::new("Copy JSON snippet").size(theme.typography.normal))
         .min_size(vec2(220.0, CONTROL))
         .label_align(Align::Center);

      if ui.add_enabled(snippet.is_some(), copy).clicked()
         && let Some(snippet) = &snippet
      {
         ui.ctx().copy_text(snippet.clone());

         // The copy is the only thing a user does with the credential, so it is said out loud: a
         // press that copies silently is a press a reader cannot tell from one that missed.
         outcome.notice = Some("Snippet copied, token and all.".to_owned());
      }

      let done = Button::new(RichText::new("Done").size(theme.typography.normal))
         .min_size(vec2(90.0, CONTROL))
         .label_align(Align::Center);

      outcome.done = ui.add(done).clicked();
   });

   outcome
}

/// The snippet with the port and the token filled in.
fn fill(template: &str, port: u16, token: &str) -> String {
   template.replace("{port}", &port.to_string()).replace("{token}", token)
}

#[cfg(test)]
mod tests {
   use super::*;

   const TOKEN: &str = "zk_0123456789abcdef";

   #[test]
   fn the_snippet_carries_the_address_and_the_token() {
      let snippet = fill(TEMPLATE, 65502, TOKEN);

      assert!(
         snippet.contains("http://127.0.0.1:65502/mcp"),
         "{snippet}"
      );
      assert!(snippet.contains(TOKEN), "{snippet}");
      assert!(
         !snippet.contains("{port}"),
         "{snippet} left its port placeholder"
      );
      assert!(
         !snippet.contains("{token}"),
         "{snippet} left its token placeholder"
      );
   }

   #[test]
   fn the_snippet_is_valid_json() {
      let snippet = fill(TEMPLATE, 65502, TOKEN);
      let parsed: serde_json::Value =
         serde_json::from_str(&snippet).expect("the JSON row must parse");

      assert_eq!(
         parsed.pointer("/mcpServers/zeus/url").and_then(|v| v.as_str()),
         Some("http://127.0.0.1:65502/mcp")
      );
   }
}

//! What connecting an agent can cost, said once and in full.
//!
//! The page's switches answer *what* an agent may do; this dialog answers *what that means*. It is
//! deliberately not a warning with a dismiss button that only agrees: the protections and the four
//! things the design does not protect against are both named, because an agent that reads "granted"
//! and stops reading is exactly the agent this page is about. The text is the security section of the
//! feature's own design, said in the words a user needs rather than a reviewer.
//!
//! It lives at the top of the page, beside the endpoint's light, so it is reachable before anything is
//! created rather than after something has gone wrong.

use super::CONTROL;
use egui::{Align, Id, Order, RichText, ScrollArea, vec2};
use egui_elements::{Button, Label, Modal, Theme};

/// The dialog's width: wide enough for a sentence to be read rather than scanned, and no wider.
const DIALOG_WIDTH: f32 = 560.0;

/// The risks that are a paragraph rather than a sentence, and the sentence under each of them.
///
/// Each is a claim the design stands behind, so it is the same on this page as it is in the guide: a
/// broad grant, an action a profile runs without asking, a ceiling a user moved, and another process
/// running as the same user.
///
/// What the bridge changed is when a person is asked, not what a credential is worth: a token still
/// lives in memory alone and dies with the run, and discovery is now open, so a same-user process can
/// read the catalogue without a window. Both lists say that rather than the older wording.
const PROTECTED: &[(&str, &str)] = &[
   // The one thing a page cannot do, said before the things that are not covered: a reader who hears
   // only the risks concludes that the web is one of them, and the endpoint refuses a browser twice over.
   (
      "A page cannot reach the endpoint",
      "No request carrying an Origin is accepted, the Host header has to name this loopback endpoint, \
       and there is no CORS header to read an answer with. A page can reach neither the tool list nor \
       anything else — the catalogue is open to this machine's own processes, never to the web.",
   ),
   (
      "Another OS user",
      "Zeus's data is read/write for the owner only. Another user cannot read or modify its files.",
   ),
   (
      "A stale credential",
      "Nothing is written to disk. A token lives in the listener's memory and in the harness's own \
       process, and ends when Zeus restarts, the vault locks, or twelve hours pass, so there is no file to lift \
       and nothing to replay tomorrow.",
   ),
];

const NOT_PROTECTED: &[(&str, &str)] = &[
   (
      "A process running as you",
      "With the vault unlocked, another program running as your user can read the tool list and ask for \
       its own pairing. A window is drawn for the asking, so refusing it is your responsibility, what bounds an \
       agent is the grant, and the window is what makes each action yours.",
   ),
   (
      "An agent inside a broad grant",
      "The grant is the bound. An agent granted a whole wallet, or every token, may move what it was \
       granted.",
   ),
   (
      "An action that never asked",
      "A new agent asks before every action. With that switch off, it can act autonomously which may lead to unexpected results.",
   ),
   (
      "A ceiling you moved",
      "Max price impact and max shortfall are what a swap may lose. Raised together they allow a trade \
       that loses more than you expect.",
   ),
];

/// Draw the Risks button, and the dialog it opens.
///
/// The open state is the caller's, so the page keeps one owner for it: a dialog drawn from a widget
/// that owned the flag would forget it could be closed by the keyboard.
pub fn show_button(ui: &mut egui::Ui, theme: &Theme, open: &mut bool) {
   let button = Button::new(RichText::new("Risks").size(theme.typography.normal))
      .min_size(vec2(100.0, CONTROL))
      .label_align(Align::Center);

   if ui.add(button).clicked() {
      *open = true;
   }
}

/// The dialog itself: what is protected, what is not, and the one answer.
pub fn show_dialog(ui: &mut egui::Ui, theme: &Theme, open: &mut bool) {
   if !*open {
      return;
   }

   let mut showing = true;
   let mut read = false;

   let heading = RichText::new("What an agent can do").size(theme.typography.heading);
   let subtitle =
      RichText::new("Read this before you grant one anything.").size(theme.typography.normal);
   let frame = theme.window_frame.fill(theme.frame1.fill);

   Modal::new(Id::unique("agent_risks"), &mut showing)
      .backdrop_order(Order::Middle)
      .content_order(Order::Foreground)
      .heading(heading)
      .subtitle(subtitle)
      .accessible_name("Risks of connecting an agent")
      .header_separator(false)
      .center_header(true)
      .closable(false)
      .close_on_backdrop(false)
      .close_on_escape(true)
      .max_width(DIALOG_WIDTH)
      .frame(frame)
      .show(ui.ctx(), |ui| {
         ui.set_width(DIALOG_WIDTH - theme.frame1.inner_margin.sum().x);

         ScrollArea::vertical().content_margin(15).max_height(420.0).show(ui, |ui| {
            section(ui, theme, "What is protected", PROTECTED);
            section(ui, theme, "What is not", NOT_PROTECTED);
         });

         ui.add_space(theme.spacing.md);

         let size = vec2(ui.available_width(), CONTROL + 4.0);
         let button = Button::new(RichText::new("I understand").size(theme.typography.large))
            .min_size(size)
            .label_align(Align::Center);

         if ui.add(button).clicked() {
            read = true;
         }
      });

   if !showing || read {
      *open = false;
   }
}

/// One heading and its rows.
fn section(ui: &mut egui::Ui, theme: &Theme, heading: &str, rows: &[(&str, &str)]) {
   let text = RichText::new(heading).size(theme.typography.very_large);
   ui.add(Label::text(text));

   ui.add_space(theme.spacing.xs);

   for (title, sentence) in rows {
      // The name is the claim and the sentence is what it means: drawn as two nodes so a reader hears
      // the claim before the paragraph rather than one long line that starts mid-sentence.
      ui.horizontal_wrapped(|ui| {
         let title = RichText::new(*title).size(theme.typography.large).underline();
         ui.add(Label::text(title));

         let sentence = RichText::new(*sentence).size(theme.typography.normal);
         ui.add(Label::text(sentence).wrap());
      });

      ui.add_space(theme.spacing.xs);
   }

   ui.add_space(theme.spacing.sm);
}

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
use egui::{Align, Id, Order, RichText, vec2};
use egui_elements::{Button, Label, Modal, Theme};

/// The dialog's width: wide enough for a sentence to be read rather than scanned, and no wider.
const DIALOG_WIDTH: f32 = 560.0;

/// The risks that are a paragraph rather than a sentence, and the sentence under each of them.
///
/// Each is a claim the design stands behind, so it is the same on this page as it is in the guide: a
/// broad grant, an action a profile runs without asking, a ceiling a user moved, and another process
/// running as the same user.
const PROTECTED: &[(&str, &str)] = &[
   (
      "Another program on the web",
      "A page cannot reach the endpoint: no Origin is accepted, Host is checked, and the only credential \
       it takes is one a pairing minted.",
   ),
   (
      "Another OS user",
      "The listener is loopback-only and Zeus's data is owner-only, so another user on this machine \
       cannot read the pairing or the credential it protects.",
   ),
   (
      "A stale credential",
      "Nothing long-lived is stored. A token lives in the listener's memory and in the harness's own \
       process, and it ends when Zeus restarts or the vault locks — so there is no file for a reader to \
       lift and no credential to replay tomorrow.",
   ),
];

const NOT_PROTECTED: &[(&str, &str)] = &[
   (
      "A process running as you",
      "With the vault unlocked, another program running as your user can ask for its own pairing — a \
       window is drawn for it, so it is yours to refuse. What bounds an agent is the grant; the window \
       is what makes each action yours.",
   ),
   (
      "An agent inside a broad grant",
      "The grant is the bound. An agent granted a whole wallet, or every token, may move what it was \
       granted: nothing here second-guesses a permission the user wrote.",
   ),
   (
      "An action that never asked",
      "A new agent asks before every action; a profile that has that turned off runs its writes on its \
       own authority. Each one is announced and recorded in Activity, but no window stands between it \
       and the wallet.",
   ),
   (
      "A ceiling you moved",
      "Max price impact and max shortfall are what a swap may lose. Raised together they allow a trade \
       that loses what the user no longer expects.",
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

         // The body scrolls under a ceiling rather than growing the dialog past the window: the two
         // lists together are taller than a laptop display, and a dialog that overflows hides its own
         // answer under the title bar.
         egui::ScrollArea::vertical().max_height(420.0).show(ui, |ui| {
            section(ui, theme, "What is protected", PROTECTED);
            section(ui, theme, "What is not", NOT_PROTECTED);

            let closing = "The grant is the whole of it: an agent may do exactly what you granted, \
               and nothing you did not. Grant it nothing and it can see nothing.";

            let text = Label::text(
               RichText::new(closing).size(theme.typography.normal).color(theme.colors.warning),
            )
            .wrap();

            ui.add(text);
         });

         ui.add_space(theme.spacing.md);

         let size = vec2(ui.available_width(), CONTROL + 4.0);
         let button = Button::new(RichText::new("I understand").size(theme.typography.normal))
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
   let text = RichText::new(heading).size(theme.typography.large);
   ui.add(Label::text(text));

   ui.add_space(theme.spacing.xs);

   for (title, sentence) in rows {
      // The name is the claim and the sentence is what it means: drawn as two nodes so a reader hears
      // the claim before the paragraph rather than one long line that starts mid-sentence.
      ui.horizontal_wrapped(|ui| {
         let title = RichText::new(*title).size(theme.typography.normal).strong();
         ui.add(Label::text(title));

         let sentence = RichText::new(*sentence).size(theme.typography.small);
         ui.add(Label::text(sentence).wrap());
      });

      ui.add_space(theme.spacing.xs);
   }

   ui.add_space(theme.spacing.sm);
}

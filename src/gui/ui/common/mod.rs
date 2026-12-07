//! Common UI components

pub mod address;
pub mod amount_field;
pub mod autolock_timing;
pub mod blocked;
pub mod chain_select;
pub mod chain_switch;
pub mod fade;
pub mod field_controls;
pub mod focus;
pub mod heading;
pub mod naming;
pub mod notices;
pub mod recipient_field;
pub mod spoken_row;
pub mod status_pill;
pub mod token_speech;
pub mod wallet_identity;
pub mod wallet_list;
pub mod wallet_select;
pub mod wallet_switch;
pub mod windows;

pub use address::{
   SpokenAddress, address_for_speech, copied_words, drawn_and_spoken, name_address,
   transfer_for_speech,
};
pub use amount_field::{AmountField, AmountFieldParams};
pub use autolock_timing::{GRACE_NOTICE, LockNotices, effective_idle_secs};
pub use blocked::{blocked_announcement, blocked_reason_line};
pub use chain_select::ChainSelect;
pub use chain_switch::switch_chain;
pub use fade::{panel_fade, show_with_fade};
pub use focus::{DeferredFocus, FocusHome, hand_focus_back};
pub use heading::{heading, section_heading};
pub use naming::{clickable_row, name_alert, name_picker, name_text, place_in_list};
pub use recipient_field::recipient_field;
pub use spoken_row::spoken_row;
pub use token_speech::{SpokenToken, currency_for_speech, name_token, token_for_speech};
pub use wallet_identity::{spoken_wallet_name, wallet_identity};
pub use wallet_list::WalletListByValue;
pub use wallet_select::WalletSelect;
pub use wallet_switch::switch_wallet;
pub use windows::{ConfirmWindow, ConfirmWindowClaim, LoadingWindow, MsgWindow, UpdateWindow};

use crate::core::ZeusContext;
use crate::gui::SHARED_GUI;
use crate::gui::ui::dapps::railgun::RailgunMode;
use crate::utils::TimeStamp;
use egui::{Align, Layout, Response, RichText, Role, Ui, Vec2, WidgetInfo, pos2, vec2};
use egui_elements::{Button, Chip, ChipRole, Switch, Theme, ToggleVisuals};
use egui_lucide::Lucide;
use std::time::{Duration, Instant};
use zeus_eth::types::ChainId;

/// The chain a stored id names, when Zeus has an entry for it.
///
/// Rows rebuilt from the sealed stores — `tx_history.db`, the Railgun spent-note db, the approval
/// manager — carry whatever chain id was persisted, and nothing re-validates it on load. Everything
/// that needs a real [`ChainId`] for such a row asks here first instead of converting it: a chain
/// Zeus knows comes back, and one it has no entry for is `None` — there is no explorer, no contract
/// address book, no fork spec, and `ChainId::from` would panic. The caller names the refused id in
/// its own message, so the row can still say which chain it was on.
pub fn usable_chain(id: u64) -> Option<ChainId> {
   ChainId::new(id).ok()
}

/// The name to draw for a chain id that came out of a store.
///
/// A chain Zeus knows is named as usual; one it has no entry for is labelled with its own id, so a
/// row can still say what it was, rather than aborting the whole wallet. See [`usable_chain`] for
/// the same split where an action needs the chain itself.
pub fn chain_label(id: u64) -> String {
   let mut label = String::new();
   push_chain_label(&mut label, id);
   label
}

/// The same name as [`chain_label`], appended into `out`.
///
/// A caller that names several chains in one sentence builds it in one buffer with this, so a
/// known chain is written without a string of its own.
pub fn push_chain_label(out: &mut String, id: u64) {
   match usable_chain(id) {
      Some(chain) => out.push_str(chain.name()),
      None => {
         out.push_str("Unknown chain (");
         out.push_str(&id.to_string());
         out.push(')');
      }
   }
}

/// Delay before Sign/Confirm is clickable after a prompt is brought to the front.
pub const ACTION_UNLOCK_DELAY: Duration = Duration::from_secs(2);

/// The whole seconds left before a delayed action is available, or `None` when it already is.
///
/// `None` in and `None` out both mean "no wait": an in-app Zeus prompt opens with no
/// `opened_at` at all, and a prompt whose delay has run out reports the same.
pub fn delayed_action_remaining(opened_at: Option<Instant>) -> Option<u64> {
   let opened_at = opened_at?;
   let remaining = ACTION_UNLOCK_DELAY.saturating_sub(opened_at.elapsed());

   if remaining.is_zero() {
      None
   } else {
      Some(remaining.as_secs_f32().ceil() as u64)
   }
}

/// The sentence a delayed action says while it waits, or `None` once it is available.
///
/// One wording for every prompt, and the long one: `Available in 2 seconds` is what a reader
/// hears, so no prompt abbreviates the wait on its own.
pub fn delayed_action_description(opened_at: Option<Instant>) -> Option<String> {
   delayed_action_remaining(opened_at).map(|secs| format!("Available in {secs} seconds"))
}

/// The wait before a prompt's action is available, and the one announcement that it ended.
///
/// A prompt that puts its Sign/Connect/Confirm button behind [`ACTION_UNLOCK_DELAY`] holds one of
/// these instead of an `Option<Instant>` and a flag: it starts the wait when the prompt becomes
/// visible, asks for the sentence that describes the wait while it runs, and asks for the
/// announcement once. Every question is answered by [`delayed_action_remaining`], so one countdown
/// stands behind all of them and none of the prompts can drift from another.
#[derive(Default)]
pub struct DelayedAction {
   /// When the prompt became visible. `None` skips the delay (in-app Zeus prompts).
   opened_at: Option<Instant>,
   /// The countdown's one announcement has been raised.
   announced: bool,
}

impl DelayedAction {
   /// Start the wait now, for a prompt the user is about to see.
   pub fn start(&mut self) {
      self.set(Some(Instant::now()));
   }

   /// Put the wait where the caller needs it: starting now, or not at all.
   ///
   /// The confirmation window learns from whoever raised the prompt whether it waits at all, and
   /// only knows that once it has fetched the analysis; a test stands a prompt up either still
   /// counting or already run out. Both hand the start in rather than waiting for it.
   pub fn set(&mut self, opened_at: Option<Instant>) {
      self.opened_at = opened_at;
      self.announced = false;
   }

   /// The whole seconds left before the action is available, or `None` when it is.
   pub fn remaining(&self) -> Option<u64> {
      delayed_action_remaining(self.opened_at)
   }

   /// Whether the delayed action can be used now.
   pub fn is_ready(&self) -> bool {
      self.remaining().is_none()
   }

   /// The sentence for a control that cannot be used yet, or `None` once it can.
   pub fn description(&self) -> Option<String> {
      delayed_action_description(self.opened_at)
   }

   /// The action's visible text while it waits, or `action` once it is available.
   ///
   /// The seconds sit beside the verb rather than replacing it: a button whose whole text is a
   /// timer leaves nothing on screen that says what the click does. They are drawn, never named
   /// — a node whose name moves every second is a new control to a reader on each frame — so
   /// every caller pins the name to the verb itself.
   pub fn label(&self, action: &str) -> String {
      match self.remaining() {
         Some(secs) => format!("{action} (wait {secs}s)"),
         None => action.to_string(),
      }
   }

   /// The sentence for the frame the wait ended, once per prompt.
   ///
   /// `ready` is the caller's own answer to the same countdown, and a prompt that never waited — an
   /// in-app Zeus one — has no wait to have ended, so neither gets anything. `label` names the
   /// action. The prompt is marked announced before the sentence is handed back, not when the
   /// caller speaks it: a caller that decides it cannot — a wallet that still cannot pay must not be
   /// told Confirm is available — has spent the one announcement either way, so a later frame says
   /// nothing.
   pub fn announcement(&mut self, ready: bool, label: &str) -> Option<String> {
      if self.opened_at.is_none() || !ready || self.announced {
         return None;
      }

      self.announced = true;
      Some(format!("{label} is now available."))
   }
}

/// Events that count as the user doing something (they reset the auto-lock
/// idle timer).
///
/// An AccessKit action request is input: only an assistive technology sends
/// one, and it is what its user produces by moving to a node or activating one.
/// Reading a page with a screen reader otherwise arrives as no activity at all,
/// and the wallet would lock mid-read. Reading without moving focus ("read
/// all") is undetectable from inside the process, which is why the idle timeout
/// itself is longer while a reader is attached.
///
/// Window/focus and modifier events are deliberately excluded: they fire
/// without the user interacting and would keep the app unlocked on their own.
pub fn is_user_input_event(event: &egui::Event) -> bool {
   use egui::Event;
   matches!(
      event,
      Event::PointerMoved(_)
         | Event::MouseMoved(_)
         | Event::PointerButton { .. }
         | Event::MouseWheel { .. }
         | Event::Zoom(_)
         | Event::Key { pressed: true, .. }
         | Event::Text(_)
         | Event::Paste(_)
         | Event::Cut
         | Event::Copy
         | Event::Touch { .. }
         | Event::Ime(_)
         | Event::AccessKitActionRequest(_)
   )
}

/// Refresh the auto-lock idle timer when this frame carried real user input.
///
/// Called on the root viewport's pass, which draws every surface the user can touch.
pub fn record_input_activity(egui_ctx: &egui::Context, ctx: &mut ZeusContext) {
   if egui_ctx.input(|input| input.events.iter().any(is_user_input_event)) {
      ctx.last_activity_ms = TimeStamp::now_as_millis().unwrap_or_default().timestamp();
   }
}

pub fn privacy_mode_switch(ctx: &mut ZeusContext, theme: &Theme, ui: &mut Ui) {
   let text = match ctx.privacy_mode {
      true => "Privacy mode",
      false => "Public mode",
   };

   let icon = match ctx.privacy_mode {
      true => Lucide::EyeOff.size(20.0).color(theme.colors.text).image(),
      false => Lucide::Eye.size(20.0).color(theme.colors.text).image(),
   };

   let rich_text = RichText::new(text).size(theme.typography.normal);

   let green = ToggleVisuals {
      bg_checked: theme.colors.success,
      border_checked: theme.colors.success,
      mark: theme.colors.ink_on(theme.colors.success),
      ..ToggleVisuals::from_theme(theme.colors)
   };
   let switch = Switch::new(&mut ctx.privacy_mode, rich_text).visuals(green);

   let size = vec2(150.0, 20.0);
   let mut clicked = false;

   let mut switch_response = None;

   ui.allocate_ui(size, |ui| {
      ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
         switch_response = Some(ui.add(switch));
         ui.add_space(3.0);

         let eye = ui.add(icon);

         // The switch says the state in words; the eye beside it draws the same state, so the
         // picture carries no words of its own (and none of its texture's name either).
         ui.ctx().accesskit_node_builder(eye.id, |node| {
            node.clear_label();
            node.clear_description();
         });
      });
   });

   // The switch has already applied a click to `ctx.privacy_mode` when it is added, so reading it
   // here describes the state the switch now shows rather than the one it had last frame.
   if let Some(response) = switch_response {
      let checked = ctx.privacy_mode;

      // The drawn word flips between "Privacy mode" and "Public mode", which makes the node's name
      // disagree with its state ("Public mode, switch, on"). The node keeps the stable name and lets
      // `checked` say the rest; the visible text still flips.
      response.widget_info(|| {
         WidgetInfo::selected(
            Role::Switch,
            ui.is_enabled(),
            checked,
            "Privacy mode",
         )
      });

      clicked = response.clicked();
   }

   if clicked {
      crate::runtime::rt().spawn_blocking(move || {
         let ctx = SHARED_GUI.read(|gui| gui.ctx.clone());
         let chain = ctx.chain();
         let owner = ctx.current_wallet_info().address;
         let privacy_mode = ctx.read(|ctx| ctx.privacy_mode);

         let new_mode = match privacy_mode {
            false => RailgunMode::Shield,
            true => RailgunMode::Unshield,
         };

         SHARED_GUI.write(|gui| {
            gui.shield_ui.set_mode(new_mode);
            gui.shield_ui.default_currency(chain.id());
            gui.send_crypto.default_currency(privacy_mode, chain.id());
            gui.token_selection.process_currencies(privacy_mode, chain.id(), owner);
            gui.wallet_ui.calc_wallet_value();
            gui.recipient_selection.calc_wallet_value();
         });
      });
   }
}

pub fn dots_button(theme: &Theme, size: Vec2, ui: &mut Ui) -> Response {
   let visuals = theme.button_visuals();
   let btn = Button::new("").small().min_size(size).visuals(visuals);

   let resp = ui.add(btn);

   if ui.is_rect_visible(resp.rect) {
      let color = if resp.hovered() {
         visuals.border_hover.color
      } else {
         theme.colors.text
      };

      let center = resp.rect.center();
      let spacing = 4.0;
      let radius = 1.4;
      for dx in [-spacing, 0.0, spacing] {
         ui.painter().circle_filled(pos2(center.x + dx, center.y), radius, color);
      }
   }
   resp
}

/// The `?` chip beside a setting, which says what the setting means.
///
/// The chip keeps its drawn question mark, and its node carries the name and the sentence, because a
/// hover is not reachable without a pointer. Draw it as the last thing in a row, so two rows'
/// tooltips cannot stack.
pub fn q_mark(ui: &mut Ui, theme: &Theme, says: &'static str) -> Response {
   let q_mark = RichText::new("?").size(theme.typography.normal);
   let chip = ui.add(Chip::new(q_mark).role(ChipRole::Info)).on_hover_text(says);

   ui.ctx().accesskit_node_builder(chip.id, |node| {
      node.set_label("What this means");
      node.set_description(says);
   });

   chip
}

/// Name what a control holds for a reader, without changing the words drawn beside it.
pub fn describe(ui: &Ui, response: &Response, description: impl Into<String>) {
   let description = description.into();

   ui.ctx().accesskit_node_builder(response.id, |node| {
      node.set_description(description)
   });
}

#[cfg(test)]
mod tests {
   use super::*;
   use egui::accesskit::{Action, ActionRequest, NodeId, TreeId};
   use egui::{Event, Key, Modifiers, Pos2};

   fn key(pressed: bool) -> Event {
      Event::Key {
         key: Key::A,
         physical_key: None,
         pressed,
         repeat: false,
         modifiers: Modifiers::NONE,
      }
   }

   /// The action a screen reader sends when it moves to a node or activates one.
   fn accesskit_action() -> Event {
      Event::AccessKitActionRequest(ActionRequest {
         action: Action::Focus,
         target_tree: TreeId::ROOT,
         target_node: NodeId(1),
         data: None,
      })
   }

   /// Events that fire on their own must not reset the idle timer.
   #[test]
   fn is_user_input_event_accepts_only_real_input() {
      // Case: user_input_events_are_recognized
      assert!(is_user_input_event(&Event::PointerMoved(
         Pos2::ZERO
      )));
      assert!(is_user_input_event(&Event::Text("a".to_string())));
      assert!(is_user_input_event(&Event::Copy));
      assert!(is_user_input_event(&key(true)));
      // Case: a_screen_reader_driving_the_interface_is_input
      assert!(is_user_input_event(&accesskit_action()));

      // Case: passive_events_are_not_user_input
      assert!(!is_user_input_event(&key(false)));
      assert!(!is_user_input_event(&Event::WindowFocused(true)));
      assert!(!is_user_input_event(&Event::WindowFocused(false)));
      assert!(!is_user_input_event(&Event::ModifiersChanged(
         Modifiers::NONE
      )));
   }

   /// A stored chain id is named when Zeus knows the chain and labelled when it does not — never
   /// converted with the panicking `ChainId::from`. Swept over every supported chain so a new chain
   /// picks up its own name, and over an ordinary unsupported id and one that cannot even be a chain
   /// id, which must fall back without panicking.
   #[test]
   fn chain_label_names_supported_chains_and_labels_the_rest() {
      use zeus_eth::types::SUPPORTED_CHAINS;

      for id in SUPPORTED_CHAINS {
         let chain = ChainId::new(id).unwrap();
         assert_eq!(chain_label(id), chain.name(), "chain {id}");
      }

      for id in [137, u64::MAX] {
         let label = chain_label(id);
         assert!(label.starts_with("Unknown chain ("), "{label}");
         assert!(label.contains(&id.to_string()), "{label}");
      }
   }

   /// Every action that needs a real `ChainId` for a stored row asks this, so it has to accept
   /// exactly Zeus's chains and refuse everything else — the refused id is what the callers name in
   /// their message and what keeps `ChainId::from` off the path. Swept over the supported set so a
   /// new chain is picked up, plus an ordinary unsupported id and one that cannot be a chain at all.
   #[test]
   fn usable_chain_accepts_exactly_zeus_chains() {
      use zeus_eth::types::SUPPORTED_CHAINS;

      for id in SUPPORTED_CHAINS {
         assert_eq!(
            usable_chain(id).map(|c| c.id()),
            Some(id),
            "chain {id}"
         );
      }

      assert!(usable_chain(137).is_none());
      assert!(usable_chain(u64::MAX).is_none());
   }
}

use egui::{Align, FontId, Layout, RichText, Ui, vec2};

use crate::gui::SHARED_GUI;
use crate::gui::ui::common;
use egui_elements::{Checkbox, Frame, SecureTextEdit, Slider, Theme};

const DEFAULT_SLIPPAGE: f64 = 0.10;

const MIN_SLIPPAGE: f64 = 0.05;

const MAX_SLIPPAGE: f64 = 10.0;

const SLIPPAGE_STEP: f64 = 0.10;

const MIN_DEADLINE: u64 = 1; // minutes

const MAX_DEADLINE: u64 = 10; // minutes

const CONTROL_ROW_HEIGHT: f32 = 28.0;

pub(crate) const SLIPPAGE_TIP: &str =
   "Your transaction will revert if the price changes unfavorably by more than this percentage.";

pub(crate) const DEADLINE_TIP: &str =
   "The transaction will revert if it is pending for more than this time.";

fn sanitise_slippage(raw: &str) -> f64 {
   let parsed = match raw.parse::<f64>() {
      Ok(value) if value.is_finite() => value,
      _ => return DEFAULT_SLIPPAGE,
   };

   clamp_slippage(parsed)
}

fn clamp_slippage(value: f64) -> f64 {
   value.clamp(MIN_SLIPPAGE, MAX_SLIPPAGE)
}

/// The slippage as both the field and the rail write it: `0.05`, never `0.0500`.
fn format_slippage(value: f64) -> String {
   value.to_string()
}

fn plate(
   theme: &Theme,
   ui: &mut Ui,
   label: &str,
   tip: Option<&'static str>,
   add: impl FnOnce(&mut Ui),
) {
   card(theme, ui, Some((label, tip)), |ui| {
      let row = vec2(ui.available_width(), CONTROL_ROW_HEIGHT);
      ui.allocate_ui_with_layout(row, Layout::right_to_left(Align::Center), add);
   });
}

fn card(
   theme: &Theme,
   ui: &mut Ui,
   heading: Option<(&str, Option<&'static str>)>,
   add: impl FnOnce(&mut Ui),
) {
   let frame = Frame::new()
      .inner_margin(theme.spacing.margin(theme.spacing.md))
      .corner_radius(theme.corner_radius)
      .visuals(theme.frame2_visuals())
      .fill_width(true);

   frame.show(ui, |ui| {
      ui.spacing_mut().item_spacing = vec2(theme.spacing.sm, theme.spacing.sm);

      if let Some((label, tip)) = heading {
         let text = RichText::new(label).size(theme.typography.normal);

         match tip {
            Some(tip) => {
               let row = vec2(ui.available_width(), ui.spacing().interact_size.y);
               ui.allocate_ui_with_layout(row, Layout::left_to_right(Align::Center), |ui| {
                  ui.spacing_mut().item_spacing.x = theme.spacing.xs;

                  let caption = ui.label(text);
                  ui.ctx().accesskit_node_builder(caption.id, |node| node.set_hidden());

                  common::q_mark(ui, theme, tip);
               });
            }
            None => {
               let caption = ui.label(text);
               ui.ctx().accesskit_node_builder(caption.id, |node| node.set_hidden());
            }
         }
      }

      add(ui);
   });
}

#[derive(Clone)]
pub struct UniswapSettingsUi {
   pub swap_on_v2: bool,
   pub swap_on_v3: bool,
   pub swap_on_v4: bool,
   pub split_routing_enabled: bool,
   pub max_hops: usize,
   pub max_split_routes: usize,
   /// Deadline in minutes
   pub deadline: u64,
   pub slippage: String,
   slippage_f64: f64,
   /// Applies only to [SwapUi]
   pub simulate_mode: bool,
   /// Days to go back to sync positions
   /// Applies only to [ViewPositionsUi]
   pub days: String,
   /// The sentence the page wants said, drained by the window right after it has drawn.
   notice: Option<String>,
}

impl UniswapSettingsUi {
   pub fn new() -> Self {
      Self {
         swap_on_v2: true,
         swap_on_v3: true,
         swap_on_v4: true,
         split_routing_enabled: true,
         max_hops: 2,
         max_split_routes: 3,
         deadline: 5,
         slippage: format_slippage(DEFAULT_SLIPPAGE),
         slippage_f64: DEFAULT_SLIPPAGE,
         simulate_mode: false,
         days: String::new(),
         notice: None,
      }
   }

   pub fn slippage_f64(&self) -> f64 {
      self.slippage_f64
   }

   /// The words the window should say, drained by it right after the page has drawn.
   pub fn take_notice(&mut self) -> Option<String> {
      self.notice.take()
   }

   /// Sanitise [Self::slippage] and write the result back into both the displayed string and
   /// the numeric field the swap flow enforces, so the two can never disagree.
   ///
   /// The write-back can change what the field shows, and a correction nobody hears is a number the
   /// user never chose: when it differs from what was typed, the page says what the field holds now.
   fn apply_slippage_input(&mut self) {
      let typed = std::mem::take(&mut self.slippage);
      let sanitised = sanitise_slippage(&typed);
      self.slippage_f64 = sanitised;
      self.slippage = format_slippage(sanitised);

      if self.slippage != typed {
         self.notice = Some(format!(
            "Slippage set to {} percent.",
            self.slippage
         ));
      }
   }

   pub fn show(
      &mut self,
      swap_ui_open: bool,
      view_position_open: bool,
      theme: &Theme,
      ui: &mut Ui,
   ) {
      ui.spacing_mut().item_spacing = vec2(theme.spacing.sm, theme.spacing.md);

      let normal = theme.typography.normal;

      // Slippage
      plate(
         theme,
         ui,
         "Slippage (%)",
         Some(SLIPPAGE_TIP),
         |ui| {
            let output = SecureTextEdit::singleline(&mut self.slippage)
               .accessible_name("Slippage percent")
               .desired_width(30.0)
               .font(FontId::proportional(normal))
               .margin(5)
               .show(ui);

            ui.ctx().accesskit_node_builder(output.response.id, |node| {
               node.set_description(SLIPPAGE_TIP);
            });

            if output.response.changed() {
               self.apply_slippage_input();
            }

            let mut value = self.slippage_f64;
            let slider = ui.add(
               Slider::new(&mut value, 0.0..=MAX_SLIPPAGE)
                  .step_by(SLIPPAGE_STEP)
                  .show_value(false)
                  .custom_formatter(|value, _| format_slippage(value)),
            );

            let held = clamp_slippage(value);
            ui.ctx().accesskit_node_builder(slider.id, |node| {
               node.set_label("Slippage percent");
               node.set_numeric_value(held);
               node.set_description(format!(
                  "Now {} percent. {SLIPPAGE_TIP}",
                  format_slippage(held)
               ));
            });

            if slider.changed() {
               self.slippage_f64 = held;
               self.slippage = format_slippage(held);
            }
         },
      );

      // Swap deadline
      plate(
         theme,
         ui,
         "Deadline (minutes)",
         Some(DEADLINE_TIP),
         |ui| {
            let number =
               ui.label(RichText::new(self.deadline.to_string()).size(theme.typography.normal));
            ui.ctx().accesskit_node_builder(number.id, |node| node.set_hidden());

            let slider = ui.add(
               Slider::new(&mut self.deadline, MIN_DEADLINE..=MAX_DEADLINE)
                  .show_value(false)
                  .markers(true),
            );

            ui.ctx().accesskit_node_builder(slider.id, |node| {
               node.set_label("Deadline in minutes");
               node.set_description(format!(
                  "Now {} minutes. {}",
                  self.deadline, DEADLINE_TIP
               ));
            });
         },
      );

      if swap_ui_open {
         // Max Hops
         let mut hops_changed = false;
         plate(theme, ui, "Max Hops", None, |ui| {
            let number =
               ui.label(RichText::new(self.max_hops.to_string()).size(theme.typography.normal));
            ui.ctx().accesskit_node_builder(number.id, |node| node.set_hidden());

            let slider =
               ui.add(Slider::new(&mut self.max_hops, 1..=10).show_value(false).markers(true));

            ui.ctx().accesskit_node_builder(slider.id, |node| {
               node.set_label("Max hops");
               node.set_description(format!("Now {} hops", self.max_hops));
            });

            hops_changed = slider.changed();
         });

         if hops_changed {
            // The quote is fetched by a worker, so the page says the work started rather than
            // claiming it finished.
            self.notice = Some("Refreshing the quote.".to_string());
            self.refresh_quote();
         }

         // Max Split Routes
         let mut routes_changed = false;
         plate(theme, ui, "Max Routes", None, |ui| {
            let number = ui.label(
               RichText::new(self.max_split_routes.to_string()).size(theme.typography.normal),
            );
            ui.ctx().accesskit_node_builder(number.id, |node| node.set_hidden());

            let slider = ui.add(
               Slider::new(&mut self.max_split_routes, 1..=10).show_value(false).markers(true),
            );

            ui.ctx().accesskit_node_builder(slider.id, |node| {
               node.set_label("Max routes");
               node.set_description(format!("Now {} routes", self.max_split_routes));
            });

            routes_changed = slider.changed();
         });

         if routes_changed {
            // The quote is fetched by a worker, so the page says the work started rather than
            // claiming it finished.
            self.notice = Some("Refreshing the quote.".to_string());
            self.refresh_quote();
         }

         let mut split_routing_changed = false;

         card(theme, ui, Some(("Routing", None)), |ui| {
            let text = RichText::new("Split Routing").size(theme.typography.normal);
            let checkbox = Checkbox::new(&mut self.split_routing_enabled, text);
            split_routing_changed = ui.add(checkbox).changed();

            let text = RichText::new("Swap on V2").size(theme.typography.normal);
            let v2_was_on = self.swap_on_v2;
            let v2_res = ui.add(Checkbox::new(&mut self.swap_on_v2, text));

            let text = RichText::new("Swap on V3").size(theme.typography.normal);
            let v3_was_on = self.swap_on_v3;
            let v3_res = ui.add(Checkbox::new(&mut self.swap_on_v3, text));

            let text = RichText::new("Swap on V4").size(theme.typography.normal);
            let v4_was_on = self.swap_on_v4;
            let v4_res = ui.add(Checkbox::new(&mut self.swap_on_v4, text));

            if v2_res.changed() || v3_res.changed() || v4_res.changed() {
               let update_v2 = self.swap_on_v2 && !v2_was_on;
               let update_v3 = self.swap_on_v3 && !v3_was_on;
               let update_v4 = self.swap_on_v4 && !v4_was_on;
               crate::runtime::rt().spawn_blocking(move || {
                  SHARED_GUI.write(|gui| {
                     gui.uniswap.swap_ui.update_pool_state(update_v2, update_v3, update_v4);
                  });
               });
            }

            let text = RichText::new("Simulate Mode").size(theme.typography.normal);
            ui.add(Checkbox::new(&mut self.simulate_mode, text));
         });

         if split_routing_changed {
            self.refresh_quote();
         }
      }

      if view_position_open {
         let visuals = theme.text_edit_visuals();
         let text = RichText::new("Number of Days to go back").size(theme.typography.normal);
         ui.label(text);
         ui.add(SecureTextEdit::singleline(&mut self.days).desired_width(25.0).visuals(visuals));
      }
   }

   /// Ask the swap page for a fresh quote after a knob that changes it.
   ///
   /// The quote is fetched by a worker, so the caller says the work started rather than claiming it
   /// finished.
   fn refresh_quote(&mut self) {
      crate::runtime::rt().spawn_blocking(move || {
         SHARED_GUI.write(|gui| {
            let ctx = gui.ctx.clone();
            let settings = &gui.uniswap.settings;
            gui.uniswap.swap_ui.get_quote(ctx, settings);
         });
      });
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn sanitise_slippage_clamps_and_rejects_invalid() {
      // A negative tolerance, and a zero one, are lifted to the floor rather than kept: a swap that
      // reverts on any movement at all is not a tolerance the user chose.
      assert_eq!(sanitise_slippage("-1"), MIN_SLIPPAGE);
      assert_eq!(sanitise_slippage("0"), MIN_SLIPPAGE);
      assert_eq!(sanitise_slippage("0.01"), MIN_SLIPPAGE);
      assert_eq!(sanitise_slippage("0.5"), 0.5);

      // Non-finite input is rejected in favour of the default.
      assert_eq!(sanitise_slippage("nan"), DEFAULT_SLIPPAGE);
      assert_eq!(sanitise_slippage("inf"), DEFAULT_SLIPPAGE);

      // Above the cap is clamped to the cap.
      let above_max = (MAX_SLIPPAGE + 1.0).to_string();
      assert_eq!(sanitise_slippage(&above_max), MAX_SLIPPAGE);

      // Non-numeric text falls back to the default.
      assert_eq!(sanitise_slippage("abc"), DEFAULT_SLIPPAGE);
      assert_eq!(sanitise_slippage(""), DEFAULT_SLIPPAGE);
   }

   /// The bug: a negative entry left the field displaying "-1" while the swap enforced a
   /// zero-tolerance (100%-of-quote) floor. After the write-back both agree, at the floor.
   #[test]
   fn negative_entry_keeps_displayed_and_enforced_in_sync() {
      let mut settings = UniswapSettingsUi::new();
      settings.slippage = "-1".to_string();

      settings.apply_slippage_input();

      assert_eq!(settings.slippage, "0.05");
      assert_eq!(settings.slippage_f64(), MIN_SLIPPAGE);

      // The displayed string round-trips through the same sanitiser that produced the field.
      assert_eq!(
         sanitise_slippage(&settings.slippage),
         settings.slippage_f64()
      );
   }
}

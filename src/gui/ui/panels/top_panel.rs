use crate::core::{RpcFunctionality, ZeusContext};
use crate::gui::ui::common::status_pill;
use crate::gui::{GUI, SHARED_GUI};
use crate::utils::TimeStamp;
use egui::{Align, Align2, Area, Id, Layout, Margin, Order, RichText, Ui, vec2};
use egui_elements::{Button, ChipRole, Label, Spinner, Toast, Toasts};
use std::time::Duration;

const DATA_SYNCING_MSG: &str = "Zeus is still syncing important data";
const ON_STARTUP_SYNC_MSG: &str = "Zeus is syncing your wallet state";
const VAULT_SAVE_IN_PROGRESS_MSG: &str = "Saving vault. Do not close Zeus.";
const WALLET_STATE_SAVE_IN_PROGRESS_MSG: &str = "Saving wallet state. Do not close Zeus.";
const RAILGUN_SYNCING_MSG: &str = "Syncing Railgun state. Do not close Zeus.";
const RAILGUN_RESYNCING_MSG: &str = "Resyncing Railgun state. Do not close Zeus.";
const RAILGUN_DB_LOADING_MSG: &str = "Loading the Railgun database";
const CIRCUITS_DOWNLOAD_MSG: &str = "Downloading Railgun circuits. Do not close Zeus.";

const AVAILABLE_RPCS_CHECK_THRESHOLD: u64 = 100;
const RAILGUN_CHECK_THRESHOLD: u64 = 250;

const MALFUNCTION_TOAST_DURATION_SECS: u64 = 30;

const DEGRADED_RPC_MSG: &str = "At least one RPC is not working. Some features may not work.";

const AUTOLOCK_FIRST_NOTICE_MS: u64 = 10 * 1000;
const AUTOLOCK_NOTICE_REPEAT_MS: u64 = 60 * 60 * 1000;

/// What the panel reserves for the RPC warning and the sync pill.
/// What the top panel keeps for the RPC warning bar and the sync pill.
///
/// On a synced wallet it draws neither, so this is empty space above the page in the central panel —
/// the space every page is centred in. A warning or a status pill still sizes the panel by its own
/// content either way.
pub const RESERVE: f32 = 200.0;

pub fn show(gui: &mut GUI, ctx: &mut ZeusContext, ui: &mut Ui) {
   let chain = ctx.chain;

   let now = TimeStamp::now_as_millis().unwrap_or_default().timestamp();

   let has_available_rpcs =
      ctx.check_for_available_rpcs(now, chain.id(), AVAILABLE_RPCS_CHECK_THRESHOLD);

   let has_malfunction = ctx.check_for_malfunction(
      MALFUNCTION_TOAST_DURATION_SECS * 1000,
      now,
      chain.id(),
      AVAILABLE_RPCS_CHECK_THRESHOLD,
   );

   let should_check_railgun_provider_sync =
      ctx.should_check_railgun_provider_sync(now, chain.id(), RAILGUN_CHECK_THRESHOLD);

   if should_check_railgun_provider_sync {
      check_railgun(chain.id());
   }

   let icons = gui.icons.clone();

   // Speak the pill's transitions only: the panel draws it every frame it is up, and reading it
   // out every frame would repeat the same sentence for as long as the work runs.
   let status_msg = status_pill_message(ctx);
   let transition = status_pill::announcement(gui.last_status_pill.as_deref(), status_msg);

   if let Some(text) = transition {
      gui.announce(text);
   }

   gui.last_status_pill = status_msg.map(str::to_string);

   // Read before the borrows below: the body's closure takes `gui` mutably.
   let top_reserve = RESERVE;

   let theme = &gui.theme;

   let frame = theme.frame1.outer_margin(Margin::same(10));

   ui.spacing_mut().item_spacing = vec2(0.0, theme.spacing.sm);
   ui.spacing_mut().button_padding = theme.button_padding;

   let available_width = ui.available_width();

   // What the notification window queued while it was drawn, handed to the announcer below.
   let mut notification_notice = None;

   ui.horizontal(|ui| {
      ui.set_min_height(top_reserve);

      if !has_available_rpcs {
         ui.with_layout(Layout::left_to_right(Align::Min), |ui| {
            ui.set_width(available_width * 0.6);

            frame.show(ui, |ui| {
               ui.set_max_height(50.0);

               ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                  let text = format!(
                     "No functional RPC for the {} network",
                     chain.name()
                  );
                  let rich_text = RichText::new(text).size(theme.typography.normal);
                  ui.add(Label::new(rich_text, None).interactive(false));

                  ui.add_space(10.0);

                  let text = RichText::new("Network Settings").size(theme.typography.normal);
                  let button = Button::new(text).visuals(theme.button_visuals());
                  if ui.add(button).clicked() {
                     gui.settings.open_network_settings(ctx, &mut gui.appearance_settings);
                  }
               });
            });
         });
      }

      gui.notification.show(ctx, &gui.theme, icons, ui);

      // Drained here, but said after the closure: the announcer is on the whole GUI, and the
      // `theme` borrow this closure carries keeps that out of reach in here.
      notification_notice = gui.notification.take_notice();

      if let Some(msg) = status_msg {
         // Paint above modal backdrops (Middle) so the pill stays full-bright
         Area::new(Id::unique("top_panel_status"))
            .order(Order::Debug)
            .anchor(Align2::RIGHT_TOP, vec2(-12.0, 12.0))
            .interactable(false)
            .show(ui.ctx(), |ui| {
               frame.show(ui, |ui| {
                  ui.horizontal(|ui| {
                     ui.add(Spinner::new().size(20.0));
                     ui.add_space(10.0);
                     ui.label(RichText::new(msg).size(theme.typography.normal));
                  });
               });
            });
      }
   });

   if let Some(text) = notification_notice {
      gui.announce(text);
   }

   if has_malfunction {
      let missing = ctx.unavailable_rpc_functionalities(chain.id());

      Toast::new("Check your network settings")
         .tone(ChipRole::Warning)
         .description(malfunction_description(&missing))
         .duration(Duration::from_secs(
            MALFUNCTION_TOAST_DURATION_SECS,
         ))
         .show(&gui.egui_ctx);
   }

   if ctx.should_warn_autolock(
      now,
      AUTOLOCK_FIRST_NOTICE_MS,
      AUTOLOCK_NOTICE_REPEAT_MS,
   ) {
      Toast::new("Auto-lock is not configured")
         .tone(ChipRole::Warning)
         .description(
            "Zeus is on the default 1 hour auto-lock. Choose a timeout in Settings, on the Security page.",
         )
         .duration(Duration::from_secs(
            MALFUNCTION_TOAST_DURATION_SECS,
         ))
         .show(&gui.egui_ctx);
   }

   let offset = vec2(12.0, 70.0);
   Toasts::new().anchor(Align2::RIGHT_TOP).offset(offset).render(ui.ctx());
}

/// The one message the status pill reports this frame, in priority order.
///
/// `None` means nothing is running, so the panel draws no pill.
fn status_pill_message(ctx: &ZeusContext) -> Option<&'static str> {
   let chain = ctx.chain;

   let is_railgun_syncing = ctx.is_railgun_provider_syncing(chain.id());
   let is_railgun_resyncing = ctx.railgun_status.resync_in_progress(chain.id());
   let is_railgun_db_loading = ctx.is_railgun_db_loading(chain.id());
   let chain_syncing = ctx.state_sync.get(&chain.id()).cloned().unwrap_or(false);

   if ctx.data_syncing {
      Some(DATA_SYNCING_MSG)
   } else if is_railgun_resyncing {
      Some(RAILGUN_RESYNCING_MSG)
   } else if is_railgun_syncing {
      Some(RAILGUN_SYNCING_MSG)
   } else if is_railgun_db_loading {
      Some(RAILGUN_DB_LOADING_MSG)
   } else if ctx.on_startup_syncing || chain_syncing {
      Some(ON_STARTUP_SYNC_MSG)
   } else if ctx.save_vault_in_progress {
      Some(VAULT_SAVE_IN_PROGRESS_MSG)
   } else if ctx.save_wallet_state_in_progress {
      Some(WALLET_STATE_SAVE_IN_PROGRESS_MSG)
   } else if ctx.railgun_status.circuits_download_in_progress() {
      Some(CIRCUITS_DOWNLOAD_MSG)
   } else {
      None
   }
}

fn check_railgun(chain: u64) {
   crate::runtime::rt().spawn(async move {
      let ctx = SHARED_GUI.read(|gui| gui.ctx.clone());
      if !ctx.railgun_is_supported(chain.into()) || !ctx.is_railgun_enabled(chain) {
         return;
      }

      let can_check =
         ctx.write(|ctx| ctx.railgun_status.ui_can_check.get(&chain).cloned().unwrap_or(false));

      if !can_check {
         return;
      }

      ctx.write(|ctx| {
         ctx.railgun_status.set_op_in_progress(chain, true);
      });

      let railgun_provider = match ctx.get_railgun_provider(chain, false).await {
         Ok(provider) => provider,
         Err(_e) => {
            ctx.write(|ctx| {
               ctx.railgun_status.set_op_in_progress(chain, false);
            });
            return;
         }
      };

      let is_syncing = railgun_provider.is_syncing().await;

      ctx.write(|ctx| {
         ctx.railgun_status.set_op_in_progress(chain, false);
         ctx.railgun_status.set_sync_in_progress(chain, is_syncing);
      });

      SHARED_GUI.write(|gui| {
         gui.request_repaint();
      });
   });
}

/// The warning's second line: which capabilities no enabled RPC can answer, or the
/// generic note when every one of them is covered somewhere and the endpoints are merely
/// degraded.
fn malfunction_description(missing: &[RpcFunctionality]) -> String {
   if missing.is_empty() {
      return DEGRADED_RPC_MSG.to_string();
   }

   let names = missing.iter().map(|f| f.label()).collect::<Vec<_>>().join(", ");

   format!("No enabled RPC supports {names} — transaction eligibility may not work")
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn malfunction_description_names_each_missing_capability_or_falls_back() {
      // Case: malfunction_description_names_every_missing_capability
      let description =
         malfunction_description(&[RpcFunctionality::Multicall, RpcFunctionality::JsonRpcBatch]);
      let multicall = description.find("Multicall").expect("the note names Multicall");
      let batch = description.find("JSON-RPC Batch").expect("the note names JSON-RPC Batch");
      assert!(
         multicall < batch,
         "the note names both capabilities in order: {description}"
      );

      // Case: malfunction_description_falls_back_to_the_generic_note
      assert_eq!(malfunction_description(&[]), DEGRADED_RPC_MSG);
   }
}

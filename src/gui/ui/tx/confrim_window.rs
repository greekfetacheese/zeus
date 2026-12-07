use egui::{
   Align, CollapsingHeader, Id, Key, Layout, Order, Rect, RichText, Role, ScrollArea, Sense, Ui,
   WidgetInfo, vec2,
};
use egui_elements::{Button, Modal, Theme};

use super::{
   AVAIL_WIDTH_MARGIN, FeeSelection, address, chain_chip, clear_display_ui, events::*,
   show_analysis_buttons, show_calldata_modal, show_state_changes_block, show_tx_diffs_modal,
   show_tx_options_modal, simulated_block, tx_cost, value,
};
use crate::assets::icons::Icons;
use crate::core::clear_signing::{self, ClearDisplay};
use crate::core::tx::{FeeTiers, PriorityTier};
use crate::core::ui::TxConfirmAnswer;
use crate::core::{DecodedEvent, TransactionAnalysis, ZeusContext, ZeusCtx, default_gas_limit};
use crate::gui::SHARED_GUI;
use crate::gui::appearance::AppearanceSettings;
use crate::gui::ui::common::windows::PromptGate;
use crate::gui::ui::common::{
   DeferredFocus, DelayedAction, address::name_address, address_for_speech, blocked_reason_line,
   hand_focus_back, heading, name_alert, name_text, wallet_identity,
};
use crate::utils::estimate_tx_cost;
use zeus_eth::{
   alloy_primitives::{Address, U256},
   currency::NativeCurrency,
   types::ChainId,
   utils::NumericValue,
};

use std::sync::Arc;
use std::time::{Duration, Instant};

pub struct TxConfirmationWindow {
   open: bool,
   /// A flow has claimed this window's gate ([`Self::claim`]) and holds it until it is done
   /// with the prompt. Claimed under the same lock that checks [`Self::is_busy`], so
   /// a second flow cannot claim it while the first is still fetching the analysis
   /// for its prompt — the phase where no prompt can be shown yet.
   gate: PromptGate,
   /// True if the tx is coming from Zeus
   source_is_zeus: bool,
   decoded_events: DecodedEvents,
   /// True to confirm, false to reject
   confirmed_or_rejected: Option<bool>,
   /// Bumped on every `open` and `close`. Late clear-signing tasks must not apply to a
   /// newer prompt, or re-open one that has been closed.
   open_generation: u64,
   dapp: String,
   chain: ChainId,
   native_currency: NativeCurrency,
   /// Tx to be confirmed and sent to the network
   tx: Option<TransactionAnalysis>,
   tx_main_event: Option<DecodedEvent>,
   /// The three-tier recommendation this prompt was opened with, if the chain has one.
   tiers: Option<FeeTiers>,
   /// The tier the user picked.
   tier: PriorityTier,
   /// Whether the free-text value overrides the tier.
   custom: bool,
   /// The free-text priority fee in gwei — the Custom escape hatch, and the only path where
   /// `tiers` is absent.
   priority_fee: String,
   mev_protect: bool,
   /// True if the tx is sponsored by another account
   sponsored: bool,
   /// The name the user picked for the recipient, with the address it was picked for: the main
   /// event's recipient row repeats it instead of a reverse-lookup name. `None` for a flow with
   /// no picked name.
   recipient_name: Option<(Address, String)>,
   gas_used: u64,
   /// Adjust gas limit
   gas_limit: u64,
   adjusted_gas_limit: String,
   tx_cost: NumericValue,
   tx_cost_usd: NumericValue,
   /// Each rung's cost in the native currency's USD, in `PriorityTier::ALL` order. Recomputed with the
   /// rest of the cost, and like `tx_cost` it prices the simulated gas — the gas-limit override moves
   /// neither.
   tier_costs_usd: Vec<NumericValue>,
   show_calldata: bool,
   show_diffs: bool,
   /// Priority fee / gas limit / MEV status
   show_tx_options: bool,
   clear_display: Option<ClearDisplay>,
   /// The Sign/Confirm delay before the button is usable, and the one announcement that says the
   /// wait ended. It starts when the analysis arrives, and not at all for an in-app Zeus tx.
   delayed: DelayedAction,
   /// The control the user was on when the prompt took the screen over: the keyboard goes back to
   /// it once the prompt closes.
   opener: Option<Id>,
   /// True once the opening frame has read [`Self::opener`] off the focus.
   opener_read: bool,
   focus: DeferredFocus,
   /// The words this window hands back to the frame, which owns the announcement channel.
   notice: Option<String>,
   size: (f32, f32),
}

impl TxConfirmationWindow {
   pub fn new() -> Self {
      Self {
         open: false,
         gate: PromptGate::default(),
         source_is_zeus: false,
         decoded_events: DecodedEvents::new(),
         confirmed_or_rejected: None,
         open_generation: 0,
         dapp: String::new(),
         chain: ChainId::default(),
         native_currency: NativeCurrency::default(),
         tx: None,
         tx_main_event: None,
         tiers: None,
         tier: PriorityTier::default(),
         custom: false,
         priority_fee: String::new(),
         mev_protect: false,
         sponsored: false,
         recipient_name: None,
         gas_used: 0,
         gas_limit: 0,
         adjusted_gas_limit: String::new(),
         tx_cost: NumericValue::default(),
         tx_cost_usd: NumericValue::default(),
         tier_costs_usd: Vec::new(),
         show_calldata: false,
         show_diffs: false,
         show_tx_options: false,
         clear_display: None,
         delayed: DelayedAction::default(),
         opener: None,
         opener_read: false,
         focus: DeferredFocus::default(),
         notice: None,
         size: (550.0, 400.0),
      }
   }

   pub fn is_open(&self) -> bool {
      self.open
   }

   /// True while a confirmation is in flight: a flow holds the window's gate
   /// ([`PromptGate::pending`]) or the prompt is up.
   ///
   /// `confirm_tx` refuses to raise a second prompt while this holds, so two sends
   /// can never share one window — and therefore one Confirm click.
   ///
   /// An answer still waiting in `confirmed_or_rejected` is deliberately *not* busy: the flow that
   /// owns the window holds the claim until it has collected the answer, so an uncollected answer
   /// can only exist once that flow is gone — and reading it as busy would let a flow that died
   /// after the user answered wedge every later send.
   pub fn is_busy(&self) -> bool {
      self.gate.pending() || self.open
   }

   /// Claim the window for one flow, from just before its prompt is built until it
   /// is done with it. Returns false when another flow already holds it.
   ///
   /// Call under the same lock as the [`Self::is_busy`] check (`confirm_tx` does),
   /// or two flows can both pass the check. [`Self::release`] hands it back.
   pub(crate) fn claim(&mut self) -> bool {
      self.gate.claim()
   }

   pub fn release(&mut self) {
      self.gate.release()
   }

   pub fn reset(&mut self) {
      self.close();
      *self = Self::new();
   }

   /// Close a prompt whose caller has stopped waiting for it, leaving its claim alone.
   ///
   /// Unlike `[Self::reset]`, this keeps the generation monotonic and the gate held: the flow that
   /// raised the prompt is still unwinding and drops its claim a moment later, so a prompt raised in
   /// that gap must not be left unclaimed — and an in-flight preparation started for this one must
   /// not match the next prompt's generation.
   pub(crate) fn dismiss(&mut self) {
      // The prompt is closed, so the answer it recorded nobody is left to collect must not wait for
      // whoever raises the next one to clear it.
      self.confirmed_or_rejected = None;
      self.close();
   }

   pub fn close(&mut self) {
      self.open = false;
      // Invalidate an in-flight preparation (`open_inner`): its write-back is guarded on
      // this generation, so a close — auto-lock's `reject()` included — drops it instead
      // of letting it re-open the window as a prompt with no flow behind it after unlock.
      self.open_generation = self.open_generation.wrapping_add(1);
   }

   /// Open this [TxConfirmationWindow]
   pub fn open(
      &mut self,
      ctx: ZeusCtx,
      source_is_zeus: bool,
      dapp: String,
      chain: ChainId,
      tx: TransactionAnalysis,
      priority_fee: String,
      tiers: Option<FeeTiers>,
      mev_protect: bool,
      sponsored: bool,
      recipient_name: Option<(Address, String)>,
   ) {
      self.open_inner(
         ctx,
         source_is_zeus,
         dapp,
         chain,
         tx,
         priority_fee,
         tiers,
         mev_protect,
         sponsored,
         recipient_name,
         None,
      );
   }

   /// Open with a pre-built ERC-7730 display (dev dummy; skips registry lookup).
   pub fn open_with_clear_display(
      &mut self,
      ctx: ZeusCtx,
      dapp: String,
      chain: ChainId,
      tx: TransactionAnalysis,
      priority_fee: String,
      mev_protect: bool,
      sponsored: bool,
      display: ClearDisplay,
   ) {
      self.open_inner(
         ctx,
         false,
         dapp,
         chain,
         tx,
         priority_fee,
         None,
         mev_protect,
         sponsored,
         None,
         Some(display),
      );
   }

   fn open_inner(
      &mut self,
      ctx: ZeusCtx,
      source_is_zeus: bool,
      dapp: String,
      chain: ChainId,
      tx: TransactionAnalysis,
      priority_fee: String,
      tiers: Option<FeeTiers>,
      mev_protect: bool,
      sponsored: bool,
      recipient_name: Option<(Address, String)>,
      prebuilt_display: Option<ClearDisplay>,
   ) {
      if self.is_busy() {
         return;
      }

      self.sponsored = sponsored;
      self.source_is_zeus = source_is_zeus;
      self.recipient_name = recipient_name;
      // A fresh prompt starts on the default tier and on the tier path: a previous prompt's
      // Custom toggle must not leak into this one.
      self.custom = false;
      self.tier = PriorityTier::default();
      // `send_transaction` polls this immediately. Confirm/Reject only `close()`
      // the window, so the previous answer stays in this field and would be
      // treated as the new prompt (auto-confirm + spinner while this task
      // is still fetching a clear-signing descriptor).
      self.confirmed_or_rejected = None;
      // A prompt the user has not seen yet starts with the action focused, the countdown
      // still to say, and nothing of the previous prompt's words left over. The control it is
      // raised from is read again on its first frame; this one belongs to a stale prompt.
      self.opener = None;
      self.opener_read = false;
      self.focus.request();
      self.delayed.set(None);
      self.notice = None;
      self.open_generation = self.open_generation.wrapping_add(1);
      let generation = self.open_generation;

      if sponsored {
         self.tx_cost = NumericValue::default();
         self.tx_cost_usd = NumericValue::default();
      }

      crate::runtime::rt().spawn(async move {
         let native = NativeCurrency::from(chain.id());
         let main_event = tx.infer_main_event(ctx.clone(), chain.id());
         let gas_used = tx.gas_used;
         let gas_limit = default_gas_limit(gas_used);

         let clear_display = if prebuilt_display.is_some() {
            prebuilt_display
         } else if tx.contract_interact && tx.call_data.len() >= 4 {
            clear_signing::try_clear_sign_calldata(
               ctx.clone(),
               chain.id(),
               tx.sender,
               tx.interact_to,
               tx.value,
               &tx.call_data,
            )
            .await
         } else {
            None
         };

         SHARED_GUI.write(|gui| {
            // A withdrawn prompt keeps neither its window nor the loading spinner that was
            // standing in for it: this flow is being answered with a rejection, so nothing else
            // is going on screen and the spinner must not outlive it.
            if gui.tx_confirmation_window.open_generation != generation {
               gui.loading_window.reset();
               return;
            }

            gui.tx_confirmation_window.dapp = dapp;
            gui.tx_confirmation_window.priority_fee = priority_fee;
            gui.tx_confirmation_window.tiers = tiers;
            gui.tx_confirmation_window.tier = PriorityTier::default();
            gui.tx_confirmation_window.mev_protect = mev_protect;
            gui.tx_confirmation_window.gas_used = gas_used;
            gui.tx_confirmation_window.gas_limit = gas_limit;
            gui.tx_confirmation_window.adjusted_gas_limit = gas_limit.to_string();
            gui.tx_confirmation_window.chain = chain;
            gui.tx_confirmation_window.native_currency = native;
            gui.tx_confirmation_window.tx = Some(tx);
            gui.tx_confirmation_window.tx_main_event = Some(main_event);
            gui.tx_confirmation_window.clear_display = clear_display;
            gui.tx_confirmation_window.open = true;
            gui.tx_confirmation_window.confirmed_or_rejected = None;
            gui.tx_confirmation_window.delayed.set(if source_is_zeus {
               None
            } else {
               Some(Instant::now())
            });

            ctx.write(|ctx| {
               gui.tx_confirmation_window.calculate_tx_cost(ctx, gas_used);
            });

            // The confirmation takes the screen over in this frame, so the spinner it stood in
            // for goes with it — not a frame earlier (see `GuiHost::open_tx_confirm`).
            gui.loading_window.reset();
            gui.request_repaint();
         });
      });
   }

   /// Collect the answer, consuming it.
   ///
   /// Single-use on purpose: an answer that could be read twice would answer two
   /// flows from one Confirm click, and the second would broadcast a transaction
   /// the user never reviewed.
   pub fn take_confirmed_or_rejected(&mut self) -> Option<bool> {
      self.confirmed_or_rejected.take()
   }

   /// The words this window should say, drained by the frame right after it is drawn.
   pub fn take_notice(&mut self) -> Option<String> {
      self.notice.take()
   }

   /// Collect the answer and close the prompt in one step.
   ///
   /// The answer is single-use: one Confirm click must only ever be acted on once.
   /// A rejection is reported as [`TxConfirmAnswer::rejected`], which carries its own
   /// `accepted: false` rather than leaving the meaning to a field value.
   pub fn take_answer(&mut self) -> Option<TxConfirmAnswer> {
      let accepted = self.take_confirmed_or_rejected()?;
      self.close();

      Some(if accepted {
         TxConfirmAnswer {
            accepted: true,
            priority_fee: self.get_priority_fee(),
            gas_limit: self.get_gas_limit(),
            fee_ceiling_bps: self.get_fee_ceiling_bps(),
            clear_display: self.get_clear_display(),
         }
      } else {
         TxConfirmAnswer::rejected()
      })
   }

   /// Close without confirming and record a rejection, so the awaiting
   /// `confirm_tx` errors out instead of hanging. Used when auto-lock fires.
   pub fn reject(&mut self) {
      self.confirmed_or_rejected = Some(false);
      // A prompt withdrawn rather than answered — auto-lock's cancel included — has no control to
      // go back to: the page it was raised from is not the page the user comes back to.
      self.opener = None;
      self.close();
   }

   pub fn get_priority_fee(&self) -> NumericValue {
      match (self.tiers, self.custom) {
         (Some(tiers), false) => NumericValue::format_to_gwei(tiers.tip(self.tier)),
         _ => NumericValue::parse_to_gwei(&self.priority_fee),
      }
   }

   /// The max-fee headroom the answer carries: the tier's, or the pre-existing 10% margin for a
   /// custom value and for chains with no recommendation.
   pub fn get_fee_ceiling_bps(&self) -> u32 {
      match (self.tiers, self.custom) {
         (Some(_), false) => self.tier.fee_ceiling_bps(),
         _ => 11_000,
      }
   }

   /// The gas limit the transaction is sent with.
   ///
   /// The window's "Gas Limit" field is an override: whatever the user typed wins, and the simulated
   /// limit is only the fallback for a field that is empty or unparseable. It can only ever add
   /// headroom — a value below what the simulation used is floored, since a limit under the
   /// requirement can only produce an out-of-gas revert.
   pub fn get_gas_limit(&self) -> u64 {
      self
         .adjusted_gas_limit
         .trim()
         .parse::<u64>()
         .unwrap_or(self.gas_limit)
         .max(self.gas_used)
   }

   pub fn get_clear_display(&self) -> Option<ClearDisplay> {
      self.clear_display.clone()
   }

   /// Calculate the cost of the transaction
   fn calculate_tx_cost(&mut self, ctx: &mut ZeusContext, gas_used: u64) {
      if self.sponsored {
         return;
      }

      let chain = self.chain;
      let fee = self.get_priority_fee();
      let fee = if fee.is_zero() && chain.supports_type_2_tx() {
         NumericValue::parse_to_gwei("1")
      } else {
         fee
      };

      let (cost_in_wei, cost_in_usd) = estimate_tx_cost(ctx, chain.id(), gas_used, fee.wei());
      self.tx_cost = cost_in_wei;
      self.tx_cost_usd = cost_in_usd;

      self.tier_costs_usd.clear();
      if let Some(tiers) = self.tiers {
         self.tier_costs_usd = PriorityTier::ALL
            .into_iter()
            .map(|tier| estimate_tx_cost(ctx, chain.id(), gas_used, tiers.tip(tier)).1)
            .collect();
      }
   }

   /// Whether one of the window's own sheets is drawn over it.
   ///
   /// Every sheet — the decoded events, the calldata, the state changes, the options — is a
   /// `Modal`, and a `Modal` answers Escape for itself whether or not it is closable. The window
   /// reads the same key as its way out, so it has to know when a press belongs to a sheet above
   /// it: a dismissal would otherwise reject the transaction the reader only asked to stop
   /// reading about.
   fn a_sheet_is_open(&self) -> bool {
      self.decoded_events.is_open() || self.show_calldata || self.show_diffs || self.show_tx_options
   }

   pub fn show(
      &mut self,
      ctx: &mut ZeusContext,
      theme: &Theme,
      icons: Arc<Icons>,
      appearance: &AppearanceSettings,
      ui: &mut Ui,
   ) {
      if !self.open {
         return;
      }

      // Read on the prompt's first frame, before the modal layer joins the stack: from the next
      // frame on egui has already dropped the focus of the page under it, and the control the
      // prompt was raised from could no longer be named.
      if !self.opener_read {
         self.opener = ui.ctx().memory(|memory| memory.focused());
         self.opener_read = true;
      }

      let mut open = self.open;
      let mut escape = false;
      let id = Id::unique("tx_confirmation_window");
      let frame = theme.window_frame.fill(theme.frame1.fill);
      let title = self.heading(theme);
      // Read before the sheets are shown: the frame that closes one writes its flag back, and
      // this is the state the key was pressed in.
      let sheet_is_open = self.a_sheet_is_open();

      Modal::new(id, &mut open)
         .backdrop_order(Order::Middle)
         .content_order(Order::Foreground)
         .heading(title)
         .header_separator(false)
         .center_header(true)
         .closable(false)
         // The key is read in the body and answered as a rejection; the modal's own use of it
         // is off exactly when a sheet is the one that should answer it.
         .close_on_escape(!sheet_is_open)
         .frame(frame)
         .show(ui.ctx(), |ui| {
            // Escape is the window's own way out: `closable(false)` keeps the close button
            // from taking focus, so the key has to be read here and answered as a rejection —
            // unless a sheet is drawn above it, which owns the key for that frame.
            escape = !sheet_is_open && ui.input(|input| input.key_pressed(Key::Escape));

            // The action comes first for a reader: a zero-size heading at the top of the body,
            // focused once when the window opens and never again — a prompt must not keep
            // pulling the focus back from what the user reached next.
            let action_heading = heading(ui, self.action_name());
            self.focus.grab(ui, action_heading.id);

            ui.set_width(self.size.0);
            // A maximum, not a fixed height: `set_height` also sets the *minimum*, and
            // that is what left a band of empty space under the buttons of a short
            // window. The content decides the height now.
            ui.set_max_height(self.size.1);

            let button_visuals = theme.button_visuals();

            ui.vertical_centered(|ui| {
               ui.spacing_mut().item_spacing = vec2(0.0, theme.spacing.md);
               ui.spacing_mut().button_padding = theme.button_padding;

               let (Some(analysis), Some(main_event)) =
                  (self.tx.as_ref(), self.tx_main_event.as_ref())
               else {
                  // A paragraph alone is walked past: this is the window's alert, not prose.
                  let text = "Could not read this transaction. Do not confirm.";
                  let label = ui.label(RichText::new(text).size(theme.typography.large));
                  name_alert(ui, &label, text);
                  return;
               };

               let frame = theme.frame2;
               let frame_size = vec2(ui.available_width() * AVAIL_WIDTH_MARGIN, 45.0);

               // Decoded events window
               self.decoded_events.show(
                  ctx,
                  self.chain,
                  theme,
                  icons.clone(),
                  analysis,
                  frame_size,
                  frame,
                  self.size,
                  ui,
               );

               let calldata = analysis.call_data.to_string();
               // Read before `clear_display` borrows its field: this asks the whole window.
               let descriptor_leads = self.descriptor_leads();
               let clear_display = self.clear_display.as_ref();

               // Calldata window
               show_calldata_modal(
                  &mut self.show_calldata,
                  theme,
                  ctx,
                  self.chain,
                  icons.clone(),
                  clear_display,
                  calldata,
                  ui,
               );

               show_tx_diffs_modal(
                  &mut self.show_diffs,
                  theme,
                  ctx,
                  self.chain,
                  icons.clone(),
                  &analysis.balance_diff,
                  &analysis.approval_diff,
                  ui,
               );

               // Priority fee, gas limit and the MEV status live behind this modal: the
               // fields are set once in a while, and the height they used to hold is
               // worth more to what the transaction does.
               let mut fee = FeeSelection {
                  tiers: self.tiers,
                  tier: &mut self.tier,
                  custom: &mut self.custom,
                  custom_value: &mut self.priority_fee,
                  costs_usd: &self.tier_costs_usd,
               };

               let fee_changed = show_tx_options_modal(
                  &mut self.show_tx_options,
                  theme,
                  self.chain,
                  &mut fee,
                  &mut self.adjusted_gas_limit,
                  self.gas_used,
                  self.mev_protect,
                  (!main_event.is_other() && main_event.is_mev_vulnerable())
                     || main_event.is_other_or_eoa_delegate(),
                  ui,
               );

               // The wallet that signs this transaction, on the chain it goes out on
               ui.allocate_ui(frame_size, |ui| {
                  frame.show(ui, |ui| {
                     // Who asked is the first thing after the action, and the line is drawn in
                     // the words it is read as: a name written over a label's own glyphs is a
                     // second spelling of the row, and the Windows reader says both. An in-app
                     // send has no origin line at all today: its node says Zeus, and it draws no
                     // glyphs to say the same thing twice.
                     if !self.dapp.is_empty() {
                        let text = format!("Requested by {}", self.dapp);
                        ui.label(RichText::new(text).size(theme.typography.large));
                        ui.separator();
                     } else {
                        let id = ui.scope_id().with("tx_confirmation_origin");
                        let rect = Rect::from_min_size(ui.next_widget_position(), vec2(0.0, 0.0));
                        let response = ui.interact(rect, id, Sense::focusable_noninteractive());
                        name_text(ui, &response, "Requested by Zeus");
                     }

                     // A dapp gets its own account, so the signing wallet is not
                     // necessarily the one selected in the sidebar: name it next to the
                     // origin that asked for it.
                     ui.horizontal(|ui| {
                        let (identity, spoken) = wallet_identity(
                           ctx,
                           self.chain.id(),
                           analysis.sender,
                           theme,
                           icons.clone(),
                        );

                        let identity = ui.add(identity);
                        name_address(ui, &identity, &spoken);

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                           chain_chip(self.chain, theme, icons.clone(), ui);
                        });
                     });
                  });
               });

               let completely_unknown = main_event.is_other() && self.clear_display.is_none();
               let has_more_than_one_diff =
                  analysis.balance_diff.len() > 1 || analysis.approval_diff.len() > 1;
               let show_extra_warning =
                  main_event.is_other_or_eoa_delegate() && has_more_than_one_diff;

               let msg = "Review the transaction details before proceeding";

               if show_extra_warning || completely_unknown {
                  ui.label(
                     RichText::new(msg).size(theme.typography.large).color(theme.colors.warning),
                  );
               }

               // An unlimited approval changes the heading's colour and nothing else, and a
               // colour is not a sentence: the spender and the grant are said here, before the
               // event that carries them, so the warning cannot be missed by ear.
               if let Some(spender) = self.unlimited_approval() {
                  let name = ctx.get_address_name(self.chain.id(), spender);
                  let spoken = address_for_speech(name.as_deref(), &spender.to_string());
                  let sentence = format!(
                     "Unlimited allowance. This approval lets {} take all of this token, now and later.",
                     spoken.name
                  );
                  let response = ui.label(
                     RichText::new(&sentence)
                        .size(theme.typography.large)
                        .color(theme.colors.warning),
                  );
                  name_alert(ui, &response, sentence);
               }

               // A bare asset movement gives way to the descriptor, which says what the call was
               // for; the state change rows below still say what moved.
               // Main event details
               if !main_event.is_other() && !descriptor_leads {
                  // The name the user picked for the recipient; the event renderer matches it
                  // against the row's own address before showing it.
                  let recipient_name =
                     self.recipient_name.as_ref().map(|(address, name)| (*address, name.as_str()));

                  ui.allocate_ui(frame_size, |ui| {
                     frame.show(ui, |ui| {
                        show_event(
                           ctx,
                           self.chain,
                           theme,
                           icons.clone(),
                           main_event,
                           recipient_name,
                           ui,
                        );
                     });
                  });
               }

               // Clear display UI
               if main_event.is_other() || descriptor_leads {
                  let frame_size = vec2(ui.available_width() * AVAIL_WIDTH_MARGIN, 300.0);

                  if let Some(display) = self.clear_display.clone() {
                     ui.allocate_ui(frame_size, |ui| {
                        frame.show(ui, |ui| {
                           ScrollArea::vertical()
                              .id_salt("clear_diplay_ui")
                              .max_height(300.0)
                              .show(ui, |ui| {
                                 clear_display_ui(
                                    ctx,
                                    self.chain,
                                    &display,
                                    theme,
                                    icons.clone(),
                                    ui,
                                 );
                              });
                        });
                     });
                  }
               }

               // Show the state changes, if empty it early returns
               // so it doesn't affect the UI in any way.
               show_state_changes_block(
                  ctx,
                  self.chain,
                  theme,
                  icons.clone(),
                  &analysis.balance_diff,
                  &analysis.approval_diff,
                  ui,
               );

               // Transaction cost, then the raw details behind a toggle.
               //
               // The cost stays outside the toggle: it is what the balance check above
               // is measured against, so it cannot be hidden by default. Chain and
               // sender are not repeated here — the identity line names both.
               ui.allocate_ui(frame_size, |ui| {
                  frame.show(ui, |ui| {
                     tx_cost(
                        self.chain,
                        &self.tx_cost,
                        &self.tx_cost_usd,
                        theme,
                        ui,
                     );

                     CollapsingHeader::new(
                        RichText::new("Transaction details").size(theme.typography.large),
                     )
                     .id_salt(("tx_details", self.open_generation))
                     .show(ui, |ui| {
                        // Contract interaction
                        if analysis.contract_interact {
                           let label = "Contract interaction";
                           address(
                              ctx,
                              self.chain,
                              label,
                              analysis.interact_to,
                              theme,
                              ui,
                           );
                        }

                        // Value to be sent
                        value(ctx, self.chain, analysis.value_sent(), theme, ui);

                        // The block the numbers above were read at
                        if let Some(block_number) = analysis.block_number {
                           simulated_block(self.chain, block_number, theme, ui);
                        }
                     });
                  });
               });

               /*
               // Show ETH received
               if !analysis.eth_received().is_zero()
                  && !analysis.is_unwrap_weth()
                  && !analysis.is_swap()
               {
                  let text = "You will receive";
                  ui.allocate_ui(frame_size, |ui| {
                     frame.show(ui, |ui| {
                        eth_received(
                           self.chain.id(),
                           analysis.eth_received(),
                           analysis.eth_received_usd(ctx),
                           theme,
                           icons.clone(),
                           text,
                           ui,
                        );
                     });
                  });
               }
               */

               // Decoded Events / Calldata / State / Tx Options
               let buttons_size = ui.available_width() * AVAIL_WIDTH_MARGIN;
               let buttons = show_analysis_buttons(analysis, theme, buttons_size, true, ui);

               if buttons.events {
                  self.decoded_events.open();
               }

               if buttons.calldata {
                  self.show_calldata = true;
               }

               if buttons.balance_and_approvals {
                  self.show_diffs = true;
               }

               if buttons.tx_options {
                  self.show_tx_options = true;
               }

               // Read before the cost is recalculated: `analysis` borrows `self.tx`, and
               // `calculate_tx_cost` needs the whole `self`.
               let sender = analysis.sender;
               let value_sent = analysis.value_sent().wei();

               if fee_changed {
                  self.calculate_tx_cost(ctx, self.gas_used);
               }

               let sufficient_balance = self.sufficient_balance(ctx, value_sent, sender);

               // The action row is a different decision from the row of inspectors above
               // it, so it gets a gap rather than just `item_spacing`.
               ui.add_space(theme.spacing.lg);

               // A wallet that cannot cover value + cost says so above the buttons: a disabled
               // button takes no focus, so a reason drawn inside its label is unreachable
               // exactly while it matters. The sentence is shared with the Send form.
               let insufficient = format!(
                  "Insufficient {}. This wallet cannot cover the amount plus the network fee.",
                  self.native_currency.symbol
               );

               if !sufficient_balance {
                  blocked_reason_line(ui, theme, &insufficient);
               }

               // Buttons
               let size = vec2(ui.available_width() * AVAIL_WIDTH_MARGIN, 45.0);
               ui.allocate_ui(size, |ui| {
                  ui.horizontal(|ui| {
                     ui.spacing_mut().item_spacing.x = theme.spacing.xl;

                     // leave room for the gap between the two buttons,
                     // otherwise the row overflows to the right
                     let button_size = vec2(
                        (ui.available_width() - theme.spacing.xl) * 0.5,
                        45.0,
                     );

                     // The countdown changes the button's description, never its name: a name
                     // that moves every second makes the same control a new one each frame.
                     let confirm_ready = self.delayed.is_ready();
                     if !confirm_ready {
                        ui.ctx().request_repaint_after(Duration::from_millis(100));
                     }

                     // A button whose whole text is a timer has no verb on screen either, so the
                     // wait sits beside the verb instead of replacing it.
                     let text = RichText::new(self.delayed.label("Confirm")).size(theme.typography.large);
                     let confirm = Button::new(text).min_size(button_size).visuals(button_visuals);

                     // Copy the settings out first: the widget needs an owned
                     // value, and `HoldSettings` is `Copy`.
                     let hold = appearance.button_settings(theme.colors.accent);
                     let confirm = match &hold {
                        Some(settings) => confirm.hold_settings(settings),
                        None => confirm,
                     };

                     // The crate's hold reports a completed hold as a click and
                     // ignores the widget's enabled state, so readiness is required
                     // again at the click site: a hold that began while the wallet
                     // could pay must not confirm after the balance drops mid-hold.
                     let actionable = Self::confirm_actionable(sufficient_balance, confirm_ready);
                     let response = ui.add_enabled(actionable, confirm);

                     // The wait is drawn beside the verb, so the name stays the verb.
                     let enabled = response.enabled();
                     response.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, "Confirm"));

                     // A disabled control is still a node, and its description is the one part
                     // of it a reader can reach: the wait and the short balance both go there.
                     let mut description = self.delayed.description().unwrap_or_default();
                     if !sufficient_balance {
                        if !description.is_empty() {
                           description.push(' ');
                        }
                        description.push_str(&insufficient);
                     }
                     if !description.is_empty() {
                        ui.ctx().accesskit_node_builder(response.id, |node| {
                           node.set_description(description);
                        });
                     }

                     // Say the wait once, and only when it actually opens the button: speaking
                     // "now available" over a wallet that still cannot pay would be a lie.
                     if let Some(words) = self.delayed.announcement(confirm_ready, "Confirm")
                        && actionable
                     {
                        self.notice = Some(words);
                     }

                     if response.clicked() && actionable {
                        self.confirmed_or_rejected = Some(true);
                        self.close();
                     }

                     let text = RichText::new("Reject").size(theme.typography.large);
                     let reject = Button::new(text).min_size(button_size).visuals(button_visuals);

                     if ui.add(reject).clicked() {
                        self.confirmed_or_rejected = Some(false);
                        self.close();
                     }
                  });
               });
            });
         });

      if escape {
         open = false;
      }

      // Every way out that is not Confirm is a Reject. The local `open` flag is written back
      // here — it never was before, so a dismissal could not stick — and the answer is
      // recorded once so the awaiting flow cannot hang. A Confirm click already recorded
      // `Some(true)` and must not be turned into a no.
      if !open || !self.open {
         self.open = false;

         if self.confirmed_or_rejected.is_none() {
            self.confirmed_or_rejected = Some(false);
         }

         if self.confirmed_or_rejected == Some(false) {
            self.notice = Some("Transaction rejected.".to_string());
         }
      }
   }

   /// Give the keyboard back to the control the prompt was raised from.
   ///
   /// Called by `central_panel` once every surface of the pass has drawn — see
   /// [`hand_focus_back`] for why the window cannot do it from its own draw.
   pub fn give_focus_back(&mut self, ctx: &egui::Context) {
      if self.open {
         return;
      }

      hand_focus_back(ctx, &mut self.opener);
   }

   /// True when a resolved ERC-7730 display should lead the window instead of the decoded main
   /// event.
   ///
   /// A decoded event outranks the descriptor everywhere except one shape: a bare asset movement.
   /// `Transfer` / `NftTransfer` say what the transaction moved, not what it was for — and when the
   /// call's own target is not the asset contract, that movement is an effect of the call. Aave's
   /// `supply()` pulls the token with an internal `transferFrom`, which is the only log Zeus decodes
   /// (the aToken mint is a `Transfer` from the zero address, which the decoder refuses), so the
   /// window headlined "ERC20 Transfer" over the descriptor that named the call "Supply". A wallet
   /// `transfer()` / `transferFrom()` on the token itself keeps its card: there the target *is* the
   /// asset, so the movement is the intent.
   fn descriptor_leads(&self) -> bool {
      let (Some(analysis), Some(main_event), Some(_)) = (
         self.tx.as_ref(),
         self.tx_main_event.as_ref(),
         self.clear_display.as_ref(),
      ) else {
         return false;
      };

      // Only bare movements are eligible. A decoded swap, bridge, approval, position op or Railgun
      // op names an intent of its own — one Zeus composes with amounts and prices — and stays the
      // headline.
      let asset = match main_event {
         DecodedEvent::Transfer(params) if params.currency.is_erc20() => {
            Some(params.currency.address())
         }
         DecodedEvent::NftTransfer(params) => Some(params.collection),
         _ => None,
      };

      asset.is_some_and(|asset| asset != analysis.interact_to)
   }

   /// The action this window is confirming, in words: the dialog title and the heading node a
   /// reader lands on first.
   fn action_name(&self) -> String {
      let (Some(_), Some(main_event)) = (self.tx.as_ref(), self.tx_main_event.as_ref()) else {
         return "Confirm Transaction".to_string();
      };

      if main_event.is_other() || self.descriptor_leads() {
         self
            .clear_display
            .as_ref()
            .map(|d| d.heading.clone())
            .unwrap_or_else(|| main_event.name().to_string())
      } else {
         main_event.name().to_string()
      }
   }

   /// The spender of an unlimited permit/token approval, when this transaction grants one.
   ///
   /// One predicate for the red title and the warning line in the body: a colour says nothing to
   /// a reader, and the two must never disagree about what is unlimited.
   fn unlimited_approval(&self) -> Option<Address> {
      let main_event = self.tx_main_event.as_ref()?;

      if main_event.is_permit() && main_event.permit_params().is_unlimited() {
         Some(main_event.permit_params().spender)
      } else if main_event.is_token_approval() && main_event.token_approval_params().is_unlimited()
      {
         Some(main_event.token_approval_params().spender)
      } else {
         None
      }
   }

   /// The window's title: what the transaction does.
   ///
   /// A decoded main event names itself; an undecodable calldata falls back to the
   /// ERC-7730 heading, and a resolved descriptor also leads when the main event is only an
   /// asset movement ([`Self::descriptor_leads`]). An unlimited approval is called out in the
   /// error colour — the same treatment the signing window gives its own title.
   fn heading(&self, theme: &Theme) -> RichText {
      let mut text = RichText::new(self.action_name()).size(theme.typography.heading);

      let Some(main_event) = self.tx_main_event.as_ref() else {
         return text;
      };

      if !self.source_is_zeus && self.unlimited_approval().is_some() {
         text = text.color(theme.colors.error);
      }

      if main_event.is_other() && self.clear_display.is_none() {
         text = text.color(theme.colors.warning);
      }

      text
   }

   /// The confirm action is available only while the button is enabled: a hold that
   /// began before the button disabled must not confirm afterwards.
   fn confirm_actionable(sufficient_balance: bool, confirm_ready: bool) -> bool {
      sufficient_balance && confirm_ready
   }

   fn sufficient_balance(&self, ctx: &mut ZeusContext, eth_spent: U256, sender: Address) -> bool {
      let balance = ctx.get_eth_balance(self.chain.id(), sender);
      let total_cost = eth_spent + self.tx_cost.wei();
      balance.wei() >= total_cost
   }

   /// The window as the confirmation path leaves it, minus the parts of `open_inner` that cannot
   /// run in a test (it spawns through `runtime::rt()` and writes back through `SHARED_GUI`).
   ///
   /// The accessibility tests live outside this module, so this is the one way they can stand up
   /// a prompt; it asks for no cost calculation, which keeps a wallet with no balance sufficient
   /// for the fixtures that move no value.
   #[cfg(test)]
   pub(crate) fn for_test(
      handle: &ZeusCtx,
      analysis: TransactionAnalysis,
      dapp: &str,
      clear_display: bool,
      opened_at: Option<Instant>,
   ) -> Self {
      let chain = handle.chain();
      let gas_used = analysis.gas_used;
      let gas_limit = default_gas_limit(gas_used);

      let mut window = TxConfirmationWindow::new();
      window.chain = chain;
      window.native_currency = NativeCurrency::from(chain.id());
      window.dapp = dapp.to_string();
      window.gas_used = gas_used;
      window.gas_limit = gas_limit;
      window.adjusted_gas_limit = gas_limit.to_string();
      window.priority_fee = "1".to_string();
      window.tx_main_event = Some(analysis.infer_main_event(handle.clone(), chain.id()));
      window.tx = Some(analysis);
      window.clear_display = clear_display.then(ClearDisplay::dummy_calldata);
      window.delayed.set(opened_at);
      window.focus.request();
      window.open = true;

      window
   }

   /// The window with one of its sheets standing open, the way the button that opens it leaves
   /// it: the flags are private to this module, so this is how a test outside it hands the
   /// keyboard to a sheet.
   #[cfg(test)]
   pub(crate) fn with_sheet(mut self, sheet: PromptSheet) -> Self {
      match sheet {
         PromptSheet::Events => self.decoded_events.open(),
         PromptSheet::Calldata => self.show_calldata = true,
         PromptSheet::StateChanges => self.show_diffs = true,
         PromptSheet::Options => self.show_tx_options = true,
      }
      self
   }
}

/// Which of the confirmation window's sheets a test stands open over it.
#[cfg(test)]
#[derive(Clone, Copy)]
pub(crate) enum PromptSheet {
   Events,
   Calldata,
   StateChanges,
   Options,
}

#[cfg(test)]
mod tests {
   use super::*;

   /// Auto-lock cancels a pending confirmation: the window closes, the awaiting
   /// `confirm_tx` is answered "rejected" so it errors out, and any in-flight
   /// preparation is invalidated so it cannot re-open the window after unlock.
   #[test]
   fn reject_answers_rejected_and_closes() {
      let mut window = TxConfirmationWindow::new();
      window.open = true;

      let generation = window.open_generation;
      window.reject();

      assert!(!window.is_open());
      assert_eq!(window.take_confirmed_or_rejected(), Some(false));
      assert_ne!(
         window.open_generation, generation,
         "an in-flight preparation must not survive the lock-time reject"
      );
   }

   /// A confirmed transaction whose gas limit resolves to zero is still a confirmation:
   /// acceptance is the field, not a value of some other field; a rejection carries no acceptance.
   #[test]
   fn take_answer_reports_the_click_not_the_gas_limit() {
      // Case: a_confirmation_with_a_zero_gas_limit_is_still_a_confirmation
      let mut window = TxConfirmationWindow::new();
      window.open = true;
      window.gas_used = 0;
      window.gas_limit = 0;
      window.adjusted_gas_limit = String::new();
      window.confirmed_or_rejected = Some(true);

      let answer = window.take_answer().expect("the click is answered exactly once");

      assert!(answer.accepted);
      assert!(
         !answer.is_rejected(),
         "a zero gas limit must not be read as a rejection"
      );

      // Case: a_rejection_carries_no_acceptance
      let mut window = TxConfirmationWindow::new();
      window.open = true;
      window.confirmed_or_rejected = Some(false);

      let answer = window.take_answer().expect("the click is answered exactly once");

      assert!(!answer.accepted);
      assert!(answer.is_rejected());
   }

   /// Every close path invalidates an in-flight preparation, not just the auto-lock
   /// reject: that is why the bump lives in `close()` rather than in `reject()`.
   #[test]
   fn a_plain_close_invalidates_an_in_flight_preparation() {
      let mut window = TxConfirmationWindow::new();

      let generation = window.open_generation;
      window.close();

      assert_ne!(window.open_generation, generation);
   }

   /// One Confirm click answers exactly one flow: the answer is collected once, so
   /// a second awaiting `confirm_tx` cannot read it and broadcast again.
   #[test]
   fn a_confirmation_stays_busy_until_its_answer_is_collected() {
      let mut window = TxConfirmationWindow::new();

      // Nothing in flight: a flow may claim the window.
      assert!(!window.is_busy());
      assert!(window.claim());
      assert!(window.is_busy());

      // The claim is exclusive for as long as the flow holds it — including while
      // the prompt's analysis is still being fetched and no prompt is up yet.
      assert!(!window.claim());

      // The prompt is up.
      window.open = true;
      assert!(window.is_busy());

      // Answered, but the awaiting flow has not collected it yet: still busy, and
      // the answer is collected once and only once.
      window.confirmed_or_rejected = Some(true);
      window.close();
      assert!(window.is_busy());
      assert_eq!(window.take_confirmed_or_rejected(), Some(true));
      assert_eq!(window.take_confirmed_or_rejected(), None);

      // The owning flow releases the window when it is done with it.
      window.release();
      assert!(!window.is_busy());
   }

   /// A completed hold must not confirm a button that has since disabled: the crate
   /// reports the hold as a click without checking whether the widget is enabled, so
   /// the click site re-requires readiness.
   #[test]
   fn confirm_is_only_actionable_while_the_button_is_enabled() {
      assert!(!TxConfirmationWindow::confirm_actionable(
         false, false
      ));
      assert!(!TxConfirmationWindow::confirm_actionable(
         false, true
      ));
      assert!(!TxConfirmationWindow::confirm_actionable(
         true, false
      ));
      assert!(TxConfirmationWindow::confirm_actionable(
         true, true
      ));
   }

   /// The "Gas Limit" field is an override, not decoration. It was written and edited but never read
   /// back, so a typed value was discarded and the transaction went out with the simulated limit —
   /// which on a chain where a new storage slot costs ~98,000 gas cannot be raised from the UI at all.
   #[test]
   fn the_typed_gas_limit_overrides_the_simulated_one() {
      let mut window = TxConfirmationWindow::new();
      window.gas_used = 45_000;
      window.gas_limit = 67_500;

      window.adjusted_gas_limit = "600000".to_string();
      assert_eq!(
         window.get_gas_limit(),
         600_000,
         "the typed value wins"
      );

      window.adjusted_gas_limit = " 600000 ".to_string();
      assert_eq!(
         window.get_gas_limit(),
         600_000,
         "surrounding space is tolerated"
      );

      window.adjusted_gas_limit = String::new();
      assert_eq!(
         window.get_gas_limit(),
         67_500,
         "an empty field falls back to the simulated limit"
      );

      window.adjusted_gas_limit = "not a number".to_string();
      assert_eq!(
         window.get_gas_limit(),
         67_500,
         "an unparseable field falls back too"
      );

      window.adjusted_gas_limit = "1000".to_string();
      assert_eq!(
         window.get_gas_limit(),
         45_000,
         "never below what the simulation used"
      );
   }

   /// The picked name is prompt state: a fresh window has none, `open` stores it with the address
   /// it was picked for, and the next open replaces it — a later flow must not inherit the
   /// previous recipient's name.
   #[test]
   fn open_stores_the_picked_name_and_the_next_open_clears_it() {
      let handle = ZeusCtx::new(crate::runtime::test_handle());
      let mut window = TxConfirmationWindow::new();

      assert_eq!(window.recipient_name, None);

      let picked = Address::repeat_byte(0xaa);
      window.open(
         handle.clone(),
         true,
         String::new(),
         ChainId::default(),
         TransactionAnalysis::dummy_transfer(),
         "1".to_string(),
         None,
         false,
         false,
         Some((picked, "alice.eth".to_string())),
      );

      assert_eq!(
         window.recipient_name.as_ref().map(|(address, name)| (*address, name.as_str())),
         Some((picked, "alice.eth"))
      );

      // The spawn behind `open` writes back to the global window, not this one, so the local
      // `open` flag never flips; close anyway so the second open is never refused as busy.
      window.close();

      window.open(
         handle,
         true,
         String::new(),
         ChainId::default(),
         TransactionAnalysis::dummy_transfer(),
         "1".to_string(),
         None,
         false,
         false,
         None,
      );

      assert_eq!(window.recipient_name, None);
   }
}

#[cfg(test)]
mod height_budget {
   use super::*;
   use crate::core::clear_signing::ClearDisplay;
   use crate::tests::unlock_ctx;
   use egui::{CentralPanel, Context, RawInput, Rect, pos2};
   use egui_elements::ThemeKind;

   /// The confirmation window's height budget.
   ///
   /// Height is the constraint this window keeps tripping over: every row it carries
   /// is a row the confirmation itself cannot use. Each sample therefore names the
   /// height it renders at today plus ~25 px — about one row — so that re-adding a
   /// row fails here instead of being found in a screenshot. Measured with the same
   /// instrument before the wallet identity / transaction options work these samples
   /// were 594–730 px tall; they are 446–826 px now.
   ///
   /// Ignored by default: it renders the real window and needs this machine's `data/`.
   /// Run it alone: `cargo test -p zeus -- --ignored height_budget --nocapture`.
   #[test]
   #[ignore = "renders the real window: needs this machine's data/ for unlock_ctx"]
   fn the_confirmation_window_fits_its_height_budget() {
      let handle = unlock_ctx();

      let cases = [
         (
            "eoa delegate",
            TransactionAnalysis::dummy_eoa_delegate(),
            "",
            false,
            505.0,
         ),
         (
            "unknown",
            TransactionAnalysis::unknown_tx_1(),
            "app.uniswap.org",
            false,
            470.0,
         ),
         (
            // The tallest combination the window can reach: an undecodable
            // transaction with a clear-signing display and more state changes than
            // the inline block shows at once.
            "unknown with diffs",
            TransactionAnalysis::dummy_with_diffs(),
            "",
            true,
            855.0,
         ),
         (
            // Decoded main event plus both kinds of change: the tallest a dapp
            // transaction can render.
            "swap with diffs",
            decoded_swap_with_diffs(),
            "app.uniswap.org",
            false,
            825.0,
         ),
         (
            // One capped section per kind of change: a long balance list must cost no
            // more than a short one.
            "long balance list",
            analysis_with_many_changes(),
            "app.uniswap.org",
            false,
            745.0,
         ),
         (
            "clear signed",
            TransactionAnalysis::dummy_clear_signed(),
            "app.aave.com",
            true,
            605.0,
         ),
         (
            "shield",
            TransactionAnalysis::dummy_shield(),
            "",
            false,
            510.0,
         ),
         (
            "unshield",
            TransactionAnalysis::dummy_unshield(),
            "",
            false,
            550.0,
         ),
      ];

      for (name, analysis, dapp, clear_display, budget) in cases {
         let mut window = window_for(&handle, analysis, dapp, clear_display);
         let height = modal_height(&mut window, &handle);

         println!("{name}: {height:.0} px (budget {budget:.0})");

         assert!(
            height <= budget,
            "{name} renders {height:.0} px tall, past its {budget:.0} px budget"
         );
      }
   }

   /// Render the window headlessly and return the settled height of the modal card.
   ///
   /// Read on several frames: a centred modal header re-asserts the width it measured
   /// on the previous one, so a single frame shows a size that is still moving.
   fn modal_height(window: &mut TxConfirmationWindow, handle: &ZeusCtx) -> f32 {
      let egui_ctx = Context::default();
      let mut theme = Theme::new(ThemeKind::TokyoNight);
      theme.install(&egui_ctx);
      egui_extras::install_image_loaders(&egui_ctx);
      let icons = Arc::new(Icons::new(&egui_ctx).expect("icons"));
      let appearance = AppearanceSettings::new();

      // How `egui_elements::Modal` registers its card: the Area id it salts with the
      // id passed to `Modal::new`.
      let card =
         Id::unique("elegance_modal_window").with(Id::unique(Id::unique("tx_confirmation_window")));

      let mut height = 0.0;

      for _ in 0..4 {
         let handle = handle.clone();

         let mut out = egui_ctx.run_ui(
            RawInput {
               screen_rect: Some(Rect::from_min_size(
                  pos2(0.0, 0.0),
                  vec2(1290.0, 950.0),
               )),
               ..Default::default()
            },
            |egui_ctx| {
               CentralPanel::default().show(egui_ctx, |ui| {
                  handle.write(|c| window.show(c, &theme, icons.clone(), &appearance, ui));
               });
            },
         );
         out.textures_delta.clear();

         height = egui_ctx
            .memory(|m| m.area_rect(card))
            .map(|rect| rect.height())
            .unwrap_or(height);
      }

      height
   }

   /// The `with diffs` fixture with a long balance list: ten rows behind one capped
   /// section, so a transaction with a dozen movements costs no more than a short one.
   fn analysis_with_many_changes() -> TransactionAnalysis {
      let mut analysis = TransactionAnalysis::dummy_with_diffs();
      let tokens = analysis.balance_diff.tokens.clone();

      for i in 0..10 {
         analysis.balance_diff.tokens.push(tokens[i % tokens.len()].clone());
      }

      analysis
   }

   /// A decoded main event *and* state changes: what a dapp transaction looks like now
   /// that the inline block is not gated on the main event being undecodable.
   fn decoded_swap_with_diffs() -> TransactionAnalysis {
      let mut analysis = TransactionAnalysis::dummy_swap();
      let with_diffs = TransactionAnalysis::dummy_with_diffs();
      analysis.set_diffs(with_diffs.balance_diff, with_diffs.approval_diff);
      analysis
   }

   /// The window as the confirmation path leaves it, minus the parts of `open_inner`
   /// that cannot run in a test (it spawns through `runtime::rt()` and writes back through
   /// `SHARED_GUI`).
   fn window_for(
      handle: &ZeusCtx,
      analysis: TransactionAnalysis,
      dapp: &str,
      clear_display: bool,
   ) -> TxConfirmationWindow {
      let chain = handle.chain();
      let gas_used = analysis.gas_used;
      let gas_limit = default_gas_limit(gas_used);

      let mut window = TxConfirmationWindow::new();
      window.chain = chain;
      window.native_currency = NativeCurrency::from(chain.id());
      window.dapp = dapp.to_string();
      window.gas_used = gas_used;
      window.gas_limit = gas_limit;
      window.adjusted_gas_limit = gas_limit.to_string();
      window.priority_fee = "1".to_string();
      window.tx_main_event = Some(analysis.infer_main_event(handle.clone(), chain.id()));
      window.tx = Some(analysis);
      window.clear_display = clear_display.then(ClearDisplay::dummy_calldata);
      window.open = true;

      handle.write(|c| window.calculate_tx_cost(c, gas_used));

      window
   }
}

#[cfg(test)]
mod descriptor_precedence {
   use super::*;
   use crate::core::clear_signing::ClearDisplay;
   use crate::core::{DecodedEvent, TransactionAnalysis};
   use crate::tests::test_ctx;
   use egui_elements::ThemeKind;
   use zeus_eth::currency::ERC20Token;
   use zeus_eth::utils::address_book::universal_router_v2;

   /// The reported shape: `supply()` decodes to exactly one ERC-20 `Transfer` — the `transferFrom`
   /// the Pool made on the user's behalf.
   fn aave_supply() -> TransactionAnalysis {
      let mut analysis = TransactionAnalysis::dummy_clear_signed();
      analysis.decoded_events = vec![DecodedEvent::dummy_erc20_transfer()];
      analysis
   }

   fn window(analysis: TransactionAnalysis, display: Option<ClearDisplay>) -> TxConfirmationWindow {
      let mut window = TxConfirmationWindow::new();
      window.tx_main_event =
         Some(analysis.infer_main_event(test_ctx(analysis.chain), analysis.chain));
      window.tx = Some(analysis);
      window.clear_display = display;
      window
   }

   fn heading_of(window: &TxConfirmationWindow) -> String {
      let theme = Theme::new(ThemeKind::TokyoNight);
      window.heading(&theme).text().to_string()
   }

   #[test]
   fn the_heading_follows_descriptor_precedence() {
      // Case: a_pulled_token_transfer_yields_to_the_descriptor
      {
         let window = window(
            aave_supply(),
            Some(ClearDisplay::dummy_calldata()),
         );

         assert_eq!(
            window.tx_main_event.as_ref().unwrap().name(),
            "ERC20 Transfer",
            "the fixture must still rank as the bare movement it reports"
         );
         assert!(window.descriptor_leads());
         assert_eq!(heading_of(&window), "Supply");
      }

      // Case: a_direct_token_call_keeps_its_own_card
      {
         let mut analysis = aave_supply();
         analysis.interact_to = ERC20Token::weth().address;
         let window = window(analysis, Some(ClearDisplay::dummy_calldata()));

         assert!(!window.descriptor_leads());
         assert_eq!(heading_of(&window), "ERC20 Transfer");
      }

      // Case: a_decoded_protocol_intent_still_leads
      {
         let mut analysis = TransactionAnalysis::dummy_swap();
         analysis.interact_to = universal_router_v2(1).unwrap();
         let window = window(analysis, Some(ClearDisplay::dummy_calldata()));
         let main_event_name = window.tx_main_event.as_ref().unwrap().name();

         assert!(!window.descriptor_leads());
         assert_eq!(heading_of(&window), main_event_name);
      }

      // Case: no_descriptor_changes_nothing
      {
         let window = window(aave_supply(), None);

         assert!(!window.descriptor_leads());
         assert_eq!(heading_of(&window), "ERC20 Transfer");
      }
   }
}

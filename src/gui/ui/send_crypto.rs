//! UI that allows the user to send ETH or ERC20 tokens (public) or private
//! Railgun (zk → zk) transfers when privacy mode is enabled.

use eframe::egui::{Align, FontId, Frame, Layout, Margin, RichText, Role, Ui, WidgetInfo, vec2};

use std::{
   collections::HashMap,
   str::FromStr,
   sync::Arc,
   time::{Duration, Instant},
};

use crate::core::sim::diff::DiffProbe;
use crate::core::types::EnsRecipientGuard;
use crate::core::{
   AgentEnv, Amount, DecodedEvent, DiffWatch, SendTxOptions, SendTxRequest, TransactionAnalysis,
   TransactionRich, TransferParams, TxPromise, ZeusContext, ZeusCtx,
   ensure_recipient_is_not_contract, send_transaction,
};
use crate::utils::{TimeStamp, estimate_tx_cost, simulate};

use crate::assets::icons::Icons;
use crate::gui::ui::common::notices;
use crate::gui::{
   SHARED_GUI,
   ui::{
      ContactsUi, RecipientSelectionWindow, TokenSelectionWindow,
      common::{
         AmountField, AmountFieldParams, blocked_announcement, blocked_reason_line,
         recipient_field, section_heading, show_with_fade,
      },
      dapps::railgun::{RailgunAsset, private_transfer},
      token_selection::{PickerMode, nft_collection_name},
   },
};
use crate::utils::simulate::{
   AccountPrefetch, fetch_accounts_info, native_balance_at, pinned_head,
};
use egui_elements::{Button, Label, SecureTextEdit, Theme};

use zeus_eth::{
   abi::{erc721, erc1155},
   alloy_primitives::{Address, Bytes, U256},
   alloy_rpc_types::BlockId,
   currency::{Currency, ERC20Token, NativeCurrency},
   nft::{NftCollection, NftStandard, NftToken, verify_ownership},
   revm_utils::{ForkFactory, Host, new_evm, simulate as revm_simulate},
   types::ChainId,
   utils::{NumericValue, batch},
};

use anyhow::{anyhow, bail};

const POOL_UPDATE_TIMEOUT: u64 = 60;

/// What the Send view is sending.
///
/// One of two things rather than two booleans: an NFT has no `Currency`, no decimals and no price, so
/// it cannot ride the amount field at all — the two paths share the recipient and the pipeline and
/// nothing else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendMode {
   Fungible,
   Nft,
}

pub struct SendCryptoUi {
   open: bool,
   /// What this view is sending. The fungible path is the default and is unchanged.
   mode: SendMode,
   /// The NFT being sent, when `mode` is [`SendMode::Nft`].
   pub selected_nft: Option<NftToken>,
   /// How many units of it. ERC-721 always sends exactly one and ignores this.
   pub nft_amount: String,
   pub currency: Currency,
   pub amount_field: AmountField,
   pub recipient: String,
   pub recipient_name: Option<String>,
   pub search_query: String,
   /// Optional memo for private (zk → zk) transfers.
   pub memo: String,
   pub size: (f32, f32),
   pub price_syncing: bool,
   pub syncing_balance: bool,
   pub sending_tx: bool,
   /// The words the page hands back to the frame, which owns the announcement channel.
   notice: Option<String>,
   /// The reason Send was blocked by last frame, so the same one is not said twice.
   blocked_reason: Option<String>,
   /// Whether a shortcut asked this page to press its own Send button on its next draw.
   send_requested: bool,
   last_price_update: HashMap<Address, Instant>,
}

impl SendCryptoUi {
   pub fn new() -> Self {
      Self {
         open: false,
         mode: SendMode::Fungible,
         selected_nft: None,
         nft_amount: String::new(),
         currency: Currency::from(
            NativeCurrency::from_chain_id(1).expect("mainnet is a supported chain"),
         ),
         amount_field: AmountField::new(),
         recipient: String::new(),
         recipient_name: None,
         search_query: String::new(),
         memo: String::new(),
         size: (500.0, 690.0),
         price_syncing: false,
         syncing_balance: false,
         sending_tx: false,
         notice: None,
         blocked_reason: None,
         send_requested: false,
         last_price_update: HashMap::new(),
      }
   }

   pub fn is_open(&self) -> bool {
      self.open
   }

   pub fn open(&mut self) {
      self.open = true;
      self.send_requested = false;
   }

   /// Ask this page to press its own Send button on its next draw.
   ///
   /// The button's own handler then decides everything: the disabled reasons, the NFT branch and
   /// the confirmation window it opens. A shortcut never signs anything on its own.
   pub fn request_send(&mut self) {
      self.send_requested = true;
   }

   /// Take this frame's request, if a shortcut made one.
   fn take_send_request(&mut self) -> bool {
      std::mem::take(&mut self.send_requested)
   }

   /// Whether a shortcut's send request is still waiting for the page to draw.
   #[cfg(test)]
   pub fn send_requested(&self) -> bool {
      self.send_requested
   }

   pub fn close(&mut self) {
      self.open = false;
      self.send_requested = false;
      self.clear_recipient();
      self.amount_field.reset();
      self.clear_search_query();
      self.memo.clear();
      self.clear_nft();
      // A reopen is a new arrival: the reason this visit was showing was not necessarily heard,
      // so it is said again rather than assumed.
      self.blocked_reason = None;
      self.notice = None;
   }

   pub fn set_currency(&mut self, currency: Currency) {
      self.clear_nft();
      self.currency = currency;
   }

   /// Default token for the active mode / chain (native for public, WETH for private).
   pub fn default_currency(&mut self, privacy_mode: bool, chain_id: u64) {
      self.clear_nft();

      self.currency = if privacy_mode {
         Currency::from(ERC20Token::wrapped_native_token(chain_id))
      } else {
         Currency::from(NativeCurrency::from(chain_id))
      };
   }

   pub fn get_mode(&self) -> SendMode {
      self.mode
   }

   /// Send this NFT.
   ///
   /// Sets the mode too: a selection that leaves the view on the fungible path is not a state any
   /// caller wants, so there is no way to get it.
   ///
   /// The typed quantity goes with the previous selection. `nft_amount` belongs to the *selection*, and
   /// carrying it over would offer a number the user never entered for this token: type 8 for one
   /// ERC-1155, pick another, and the button would offer 8 of the new one. (The shield picker clears it
   /// for the same reason.)
   pub fn set_nft(&mut self, nft: NftToken) {
      self.mode = SendMode::Nft;
      self.selected_nft = Some(nft);
      self.nft_amount.clear();
   }

   /// Back to the fungible path, forgetting the NFT.
   ///
   /// Called from every hook that means "the token for this chain changed" (`close`, `set_currency`,
   /// `default_currency`): an NFT picked on the previous chain cannot be sent on the new one, and a
   /// reopened view must never come back in a mode the user left behind.
   fn clear_nft(&mut self) {
      self.mode = SendMode::Fungible;
      self.selected_nft = None;
      self.nft_amount.clear();
   }

   pub fn clear_recipient(&mut self) {
      self.recipient_name = None;
      self.recipient = String::new();
   }

   pub fn clear_search_query(&mut self) {
      self.search_query = String::new();
   }

   /// The words this page should say, drained by the frame right after it is drawn.
   pub fn take_notice(&mut self) -> Option<String> {
      self.notice.take()
   }

   /// Announce why Send is blocked, once, and only when the reason changes.
   ///
   /// The sentence is drawn beside the button either way; hearing it as well is what tells a
   /// reader who never left the amount field that the button they were heading for is not going
   /// to work, and what to fix.
   fn say_blocked(&mut self, reason: Option<&str>) {
      if let Some(text) = blocked_announcement(self.blocked_reason.as_deref(), reason) {
         self.notice = Some(text);
      }

      self.blocked_reason = reason.map(str::to_string);
   }

   pub fn show(
      &mut self,
      ctx: &mut ZeusContext,
      icons: Arc<Icons>,
      theme: &Theme,
      token_selection: &mut TokenSelectionWindow,
      recipient_selection: &mut RecipientSelectionWindow,
      contacts_ui: &mut ContactsUi,
      ui: &mut Ui,
   ) {
      show_with_fade(ui, "send_crypto_ui_fade", self.open, |ui| {
         let privacy_mode = ctx.privacy_mode;
         // Private transfer: both tokens and recipients are private (notes + 0zk).
         let token_privacy_mode = privacy_mode;
         let recipient_privacy_mode = privacy_mode;

         let frame = theme.frame1;

         ui.vertical_centered(|ui| {
            frame.show(ui, |ui| {
               Frame::new().inner_margin(Margin::same(10)).show(ui, |ui| {
                  ui.set_width(self.size.0);
                  ui.set_max_height(self.size.1);
                  ui.spacing_mut().item_spacing = vec2(0.0, theme.spacing.sm);
                  ui.spacing_mut().button_padding = theme.button_padding;

                  if privacy_mode && !ctx.railgun_is_supported(ctx.chain) {
                     notices::notice_panel(
                        theme,
                        self.size,
                        "Railgun is not supported for the selected chain",
                        None,
                        ui,
                     );
                     return;
                  }

                  if privacy_mode && !ctx.is_railgun_enabled(ctx.chain.id()) {
                     notices::notice_panel(
                        theme,
                        self.size,
                        "Railgun is disabled",
                        Some("Enable it in Settings/Railgun to send private transfers."),
                        ui,
                     );
                     return;
                  }

                  let text_edit_visuals = theme.text_edit_visuals();

                  let title_text = if privacy_mode {
                     "Private Transfer"
                  } else {
                     "Send Crypto"
                  };
                  // The form's own title is a heading of the page, not a line of prose beside it.
                  section_heading(ui, theme.typography.heading, title_text);

                  let owner = ctx.current_wallet_info().address;
                  let owner_zk = ctx.current_wallet_info().zk_address();
                  let chain = ctx.chain;
                  let inner_frame = theme.frame2;

                  // NFT mode replaces the whole amount block below: an NFT has no decimals, no price
                  // and no `Currency`, so `AmountField` cannot describe it. Not public-only any more —
                  // a shielded NFT is transferable zk → zk, so the same block serves both modes.
                  if self.mode == SendMode::Nft {
                     inner_frame.show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        self.show_nft_selection(
                           ctx,
                           theme,
                           icons.clone(),
                           token_selection,
                           owner,
                           privacy_mode,
                           ui,
                        );
                     });
                  } else {
                     // Currency Selection
                     let balance = self.balance_for_mode(ctx, owner, privacy_mode);
                     let cost = self.cost(ctx, privacy_mode);
                     let max_amount = if privacy_mode || self.currency.is_erc20() {
                        balance.clone()
                     } else if balance.wei() < cost.wei() {
                        NumericValue::default()
                     } else {
                        NumericValue::format_wei(
                           balance.wei() - cost.wei(),
                           self.currency.decimals(),
                        )
                     };

                     let amount = self.amount_field.amount.clone();
                     let currency = self.currency.clone();
                     let data_syncing = self.price_syncing || self.syncing_balance;
                     let should_calculate_price = self.should_calculate_price(&currency);
                     let value = value(ctx, currency, amount, should_calculate_price);

                     inner_frame.show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        self.amount_field.show(
                           AmountFieldParams::new(
                              theme,
                              icons.clone(),
                              &self.currency,
                              owner,
                              chain.id(),
                           )
                           .privacy_mode(token_privacy_mode)
                           .balance(balance)
                           .max_amount(max_amount)
                           .value(value)
                           .label("Amount")
                           .token_selection(token_selection, None)
                           .loading(data_syncing)
                           .show_slider(true),
                           ui,
                        );
                     });
                  }

                  // The picker's own Tokens/NFTs switch decides the mode, so picking an NFT there is
                  // what makes this an NFT send — there is no second switch to keep in sync.
                  if let Some(currency) = token_selection.get_selected_currency() {
                     self.currency = currency.clone();
                     // A fungible pick means the fungible path, however the view got here.
                     self.clear_nft();
                     token_selection.reset();
                     self.sync_balance(owner, privacy_mode);
                  }

                  // Either mode takes an NFT: a private transfer moves a shielded one zk → zk, and the
                  // picker was opened for the side this mode spends.
                  if let Some(nft) = token_selection.get_selected_nft() {
                     self.set_nft(nft.clone());
                     token_selection.reset();
                  }

                  // Hoisted: `show` takes `ctx` mutably, so read the chain before the call.
                  let send_chain = ctx.chain.id();

                  recipient_field(
                     ctx,
                     theme,
                     icons.clone(),
                     recipient_selection,
                     contacts_ui,
                     recipient_privacy_mode,
                     send_chain,
                     chain,
                     ui,
                  );
                  let recipient = recipient_selection.get_recipient();

                  // A name whose registration lapsed past its grace period may now belong to
                  // someone else, so the address it resolved to is no longer what the name means.
                  let now = TimeStamp::now_as_secs().unwrap_or_default().timestamp();
                  let recipient_name_lapsed = !recipient.name_binding_trusted(now);

                  if privacy_mode {
                     inner_frame.show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                           let drawn = ui.label(RichText::new("Memo").size(theme.typography.large));
                           ui.ctx().accesskit_node_builder(drawn.id, |node| node.set_hidden());

                           ui.add_space(8.0);

                           let optional = ui.label(
                              RichText::new("(optional)")
                                 .size(theme.typography.small)
                                 .color(theme.colors.text_muted),
                           );
                           ui.ctx().accesskit_node_builder(optional.id, |node| node.set_hidden());
                        });
                        // The memo is written into the private history, so it is public by design:
                        // an ordinary field whose value is the text it holds, named with the
                        // optionality the drawn words carried.
                        ui.add(
                           SecureTextEdit::singleline(&mut self.memo)
                              .accessible_name("Memo, optional")
                              .visuals(text_edit_visuals)
                              .hint_text(
                                 RichText::new("Shown in private history")
                                    .size(theme.typography.normal)
                                    .color(theme.colors.text_muted),
                              )
                              .min_size(vec2(ui.available_width(), 25.0))
                              .margin(Margin::same(10))
                              .font(FontId::proportional(theme.typography.normal)),
                        );
                     });
                  }

                  // A recipient resolved from an ERC-7828 name carries the chain it resolved
                  // for. Read it before the address fields are moved out of `recipient`.
                  let recipient_chain = recipient.chain;

                  // Carried to the confirm step, which re-checks the name with its own clock.
                  let recipient_guard = recipient.ens_guard();

                  // The name the user picked, carried to the confirmation so the recipient row
                  // repeats it instead of a reverse lookup. Display only.
                  let recipient_name = recipient.name.clone();

                  let recipient_str = if recipient_privacy_mode {
                     recipient.zk_address
                  } else {
                     recipient.evm_address
                  };

                  self.send_button(
                     ctx,
                     theme,
                     owner,
                     owner_zk,
                     recipient_str,
                     recipient_chain,
                     recipient_name_lapsed,
                     recipient_guard,
                     recipient_name,
                     privacy_mode,
                     ui,
                  );
               });
            });
         });
      });
   }

   /// The NFT-mode replacement for the amount block.
   ///
   /// `AmountField` needs a `Currency` and shows a balance, a fiat value and a slider — none of which
   /// an NFT has. This shows what is being sent and, for the standards that have more than one, how
   /// many; the button opens the picker, which owns the Tokens/NFTs switch.
   /// `privacy_mode` picks which side the picker lists: a private transfer spends shielded tokens, a
   /// public send spends owned ones — the same rule the shield/unshield selector follows.
   fn show_nft_selection(
      &mut self,
      ctx: &mut ZeusContext,
      theme: &Theme,
      icons: Arc<Icons>,
      token_selection: &mut TokenSelectionWindow,
      owner: Address,
      privacy_mode: bool,
      ui: &mut Ui,
   ) {
      let chain_id = ctx.chain.id();
      let text_edit_visuals = theme.text_edit_visuals();
      let selected = self.selected_nft.clone();

      ui.set_width(ui.available_width());

      ui.horizontal(|ui| {
         ui.label(RichText::new("NFT").size(theme.typography.large));
         ui.add_space(10.0);

         match &selected {
            None => {
               ui.label(
                  RichText::new("None selected")
                     .size(theme.typography.normal)
                     .color(theme.colors.text_muted),
               );
            }
            Some(nft) => {
               // The same label widget a picker row uses, so the art goes through one code path and
               // falls back to the placeholder the same way.
               let name = nft_collection_name(
                  ctx.nft_db.get_collection(chain_id, nft.collection).as_ref(),
                  nft.collection,
               );
               let text = format!("{}\n#{}", name, nft.token_id);
               let icon = icons.nft_icon_x64(
                  chain_id,
                  nft.collection,
                  nft.token_id,
                  theme.image_tint_recommended,
               );
               let label = Label::new(
                  RichText::new(text).size(theme.typography.normal),
                  Some(icon),
               )
               .interactive(false)
               .wrap()
               .image_on_left();

               ui.add(label);
            }
         }

         ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let text = RichText::new(match selected.is_some() {
               true => "Change",
               false => "Select NFT",
            })
            .size(theme.typography.normal);

            let button =
               Button::new(text).min_size(vec2(90.0, 25.0)).visuals(theme.button_visuals());

            let picker = ui.add(button);

            // "Select NFT" already says what it opens; "Change" does not say what it changes, so
            // both are named after the thing they act on.
            let name = match selected.is_some() {
               true => "Change NFT",
               false => "Select NFT",
            };
            picker.widget_info(|| WidgetInfo::labeled(Role::Button, ui.is_enabled(), name));

            if picker.clicked() {
               // `open` restores the fungible default, so the mode is set *after* it. The privacy flag
               // is the mode's own: shielded tokens for a private transfer, owned ones otherwise.
               token_selection.open(privacy_mode, chain_id, owner);
               token_selection.set_mode(PickerMode::Nft);
            }
         });
      });

      let Some(nft) = &selected else {
         return;
      };

      if nft.standard == NftStandard::Erc1155 {
         ui.add_space(theme.spacing.sm);
         ui.horizontal(|ui| {
            // "Amount" is the field's own name below, so the drawn word would be a second reading.
            let label = ui.label(RichText::new("Amount").size(theme.typography.large));
            ui.ctx().accesskit_node_builder(label.id, |node| node.set_hidden());
            ui.add_space(10.0);
            // How many of the token picked above to move.
            ui.add(
               SecureTextEdit::singleline(&mut self.nft_amount)
                  .accessible_name("Amount")
                  .visuals(text_edit_visuals)
                  .hint_text(
                     RichText::new("How many to send")
                        .size(theme.typography.normal)
                        .color(theme.colors.text_muted),
                  )
                  .desired_width(ui.available_width() * 0.5)
                  .margin(Margin::same(10))
                  .font(FontId::proportional(theme.typography.normal)),
            );
         });
      } else {
         // ERC-721: the id is the whole payload, so it is shown read-only. There is nothing to edit —
         // one token, and its id came from the selection.
         ui.add_space(theme.spacing.xs);
         ui.label(
            RichText::new(format!("Token ID {}", nft.token_id))
               .size(theme.typography.small)
               .color(theme.colors.text_muted),
         );
      }
   }

   /// The NFT-mode send button: the fungible button's states with NFT checks.
   ///
   /// `privacy_mode` changes what "enough" means. A public send asks nothing about ownership here — the
   /// simulation refuses a token this wallet does not hold — while a private transfer can only spend what
   /// is *shielded*, and the notes are the only place that is written down.
   fn nft_send_button(
      &mut self,
      ctx: &mut ZeusContext,
      theme: &Theme,
      owner: Address,
      owner_zk: String,
      recipient: String,
      recipient_chain: Option<u64>,
      recipient_name_lapsed: bool,
      recipient_guard: Option<EnsRecipientGuard>,
      recipient_name: Option<String>,
      privacy_mode: bool,
      ui: &mut Ui,
   ) {
      let button_visuals = theme.button_visuals();
      let sending_tx = self.sending_tx;
      let valid_recipient = self.valid_recipient(&recipient, privacy_mode);
      let recipient_is_sender =
         self.recipient_is_sender(owner, &owner_zk, &recipient, privacy_mode);
      let has_entered_recipient = !recipient.trim().is_empty();
      let nft = self.selected_nft.clone();
      let amount = self.nft_transfer_amount();
      // A private transfer goes to a `0zk` address, which has no chain.
      let wrong_chain = match privacy_mode {
         true => None,
         false => recipient_chain.filter(|chain| *chain != ctx.chain.id()),
      };

      // Only a shielded token can be spent zk → zk, and only as far as its notes say. A token the scan
      // did not find is not in the shielded set at all, so there is nothing to move — unlike the public
      // side, where «not asked» is not «not owned».
      let shielded_max = match privacy_mode {
         true => self.private_nft_max(ctx, owner),
         false => None,
      };
      let has_private_balance = !privacy_mode
         || shielded_enough(
            amount.and_then(|amount| u64::try_from(amount).ok()),
            shielded_max,
         );

      // A private transfer of an ERC-721 is sound now that the asset is *recognized* rather than read back
      // out of the note's 32-byte `asset.hash()` (see `TokenRegistry`) — without that it used to arrive as a
      // phantom ERC-20 at a random address, with a leaf that no longer matches the tree, and could never be
      // proved, spent, or seen again.
      //
      // ERC-1155 stays refused: Railgun's transact circuit does not support it, so there is nothing to prove
      // against, and refusing here beats failing at the prover.
      let nft_transfer_supported =
         !privacy_mode || nft.as_ref().is_none_or(|n| n.standard == NftStandard::Erc721);

      let mut blocked = match nft.is_some() {
         true => None,
         false => Some("Select an NFT".to_string()),
      };

      if nft.is_some() && amount.is_none() {
         blocked = Some("Amount is not valid".to_string());
      }

      // Nothing to spend, and no fee or simulation would explain it any better.
      if nft.is_some() && privacy_mode && !has_private_balance {
         blocked = Some("Not enough shielded".to_string());
      }

      // Last of the NFT states, so it wins: nothing else about this operation matters while it cannot be
      // done at all.
      if nft.is_some() && !nft_transfer_supported {
         blocked = Some("Private ERC-1155 transfers are not supported".to_string());
      }

      if has_entered_recipient && !valid_recipient {
         blocked = Some("Recipient address is not valid".to_string());
      }

      if has_entered_recipient && recipient_is_sender {
         blocked = Some("Recipient is this wallet".to_string());
      }

      if recipient_name_lapsed {
         blocked = Some("ENS name expired".to_string());
      }

      // Last, for the same reason as the fungible button: on the wrong chain every check above is
      // about the wrong chain, and sending there is the mistake worth blocking.
      if let Some(chain) = wrong_chain {
         blocked = Some(match ChainId::new(chain) {
            Ok(chain) => format!("Switch to {} to send", chain.name()),
            Err(_) => "Unsupported chain".to_string(),
         });
      }

      let valid_inputs = nft.is_some()
         && nft_transfer_supported
         && amount.is_some()
         && has_private_balance
         && valid_recipient
         && !recipient_is_sender
         && has_entered_recipient
         && wrong_chain.is_none()
         && !recipient_name_lapsed
         && !sending_tx;

      // Said once, then drawn directly above the button: a disabled button takes no focus, so a
      // reason that lived in its label could never be reached.
      self.say_blocked(blocked.as_deref());

      if let Some(reason) = &blocked {
         blocked_reason_line(ui, theme, reason);
      }

      let text = RichText::new("Send").size(theme.typography.large);
      let send = Button::new(text)
         .min_size(vec2(ui.available_width() * 0.8, 45.0))
         .visuals(button_visuals);

      let send = ui.add_enabled(valid_inputs, send);

      // The button keeps the name of what it does whatever is blocking it.
      send.widget_info(|| WidgetInfo::labeled(Role::Button, valid_inputs, "Send"));

      let requested = self.take_send_request();

      // A shortcut on an incomplete form says what is missing instead of doing nothing.
      if requested && !valid_inputs {
         self.notice = blocked.clone();
      }

      if (send.clicked() || requested)
         && valid_inputs
         && let (Some(nft), Some(amount)) = (nft, amount)
      {
         self.sending_tx = true;

         match self.send_nft_transaction(
            ctx,
            nft,
            amount,
            recipient,
            privacy_mode,
            recipient_guard,
            recipient_name,
         ) {
            Ok(_) => {}
            Err(e) => {
               self.sending_tx = false;

               crate::runtime::rt().spawn_blocking(move || {
                  SHARED_GUI.write(|gui| {
                     let msg = format!("Error while sending transaction: {}", e);
                     gui.open_msg_window(msg);
                  });
               });
            }
         }
      }
   }

   /// How many units to move: ERC-721 always exactly one, ERC-1155 whatever the user typed.
   ///
   /// `None` means the input is not a usable amount, which blocks the send. The chain would revert
   /// anyway, but a revert *after* the confirm window is a worse way to learn that zero is not an
   /// amount — and for an amount above the balance the simulation is what refuses.
   fn nft_transfer_amount(&self) -> Option<U256> {
      let nft = self.selected_nft.as_ref()?;

      if nft.standard == NftStandard::Erc721 {
         return Some(U256::from(1));
      }

      let amount = U256::from_str(self.nft_amount.trim()).ok()?;

      match amount.is_zero() {
         true => None,
         false => Some(amount),
      }
   }

   /// Spawn the NFT send: `send_nft` for an owned token, a private zk → zk transfer of its note for a
   /// shielded one.
   ///
   /// The two disagree about what the recipient even is — an EVM address against a `0zk` address — so the
   /// branch is here rather than inside the senders.
   fn send_nft_transaction(
      &mut self,
      ctx: &mut ZeusContext,
      nft: NftToken,
      amount: U256,
      recipient: String,
      privacy_mode: bool,
      recipient_guard: Option<EnsRecipientGuard>,
      recipient_name: Option<String>,
   ) -> Result<(), anyhow::Error> {
      let chain = ctx.chain;
      let from = ctx.current_wallet_info().address;

      if privacy_mode {
         return self.send_private_nft_transfer(ctx, nft, amount, recipient);
      }

      let recipient_address = Address::from_str(&recipient)?;

      crate::runtime::rt().spawn(async move {
         let ctx = SHARED_GUI.write(|gui| {
            gui.loading_window.open("Sending your transaction…");
            gui.request_repaint();
            gui.ctx.clone()
         });

         match send_nft(
            ctx.clone(),
            AgentEnv::user(),
            chain,
            from,
            recipient_address,
            nft,
            amount,
            recipient_guard,
            recipient_name,
         )
         .await
         {
            Ok(_) => {
               SHARED_GUI.write(|gui| {
                  gui.send_crypto.sending_tx = false;
                  // The token left this wallet, so it cannot stay selected: sending it again would
                  // revert. The mode stays, so another NFT can be picked without a detour.
                  gui.send_crypto.selected_nft = None;
                  gui.send_crypto.nft_amount.clear();
               });
            }
            Err(e) => {
               tracing::error!("Error sending NFT: {:?}", e);
               SHARED_GUI.write(|gui| {
                  gui.send_crypto.sending_tx = false;
                  gui.notification.reset();
                  gui.loading_window.reset();
                  let msg = format!("Transaction Error: {}", e);
                  gui.msg_window.open(msg);
               });
            }
         }
      });

      Ok(())
   }

   /// Spawn a private (zk → zk) transfer of a shielded NFT, the NFT counterpart of
   /// [`SendCryptoUi::send_private_transfer`].
   fn send_private_nft_transfer(
      &mut self,
      ctx: &mut ZeusContext,
      nft: NftToken,
      amount: U256,
      recipient_zk: String,
   ) -> Result<(), anyhow::Error> {
      let chain = ctx.chain;
      let from = ctx.current_wallet_info().address;
      // Whole units: a count of an id for an ERC-1155, one for an ERC-721 — the same answer `value()`
      // gives the builder, so the receipt and the transfer agree.
      let amount = NumericValue::format_wei(amount, 0);
      let memo = self.memo.clone();

      ctx.railgun_status.set_op_in_progress(chain.id(), true);

      crate::runtime::rt().spawn_blocking(move || {
         let ctx = SHARED_GUI.write(|gui| {
            gui.loading_window.open(
               "Generating the private proof. This takes a few seconds and cannot be cancelled.",
            );
            gui.request_repaint();
            gui.ctx.clone()
         });

         let result = crate::runtime::rt().block_on(private_transfer(
            ctx.clone(),
            AgentEnv::user(),
            chain,
            RailgunAsset::Nft(nft),
            amount,
            from,
            recipient_zk,
            memo,
         ));

         match result {
            Ok(_) => {
               SHARED_GUI.write(|gui| {
                  gui.send_crypto.sending_tx = false;
                  // The note left this wallet, so the token cannot stay selected: sending it again would
                  // spend notes that are no longer there.
                  gui.send_crypto.selected_nft = None;
                  gui.send_crypto.nft_amount.clear();
                  gui.send_crypto.memo.clear();
                  gui.loading_window.reset();
                  gui.request_repaint();
               });
            }
            Err(e) => {
               tracing::error!("Error sending private NFT transfer: {:?}", e);
               SHARED_GUI.write(|gui| {
                  gui.send_crypto.sending_tx = false;
                  gui.notification.reset();
                  gui.loading_window.reset();
                  let msg = format!("Private Transfer Error: {}", e);
                  gui.msg_window.open(msg);
                  gui.request_repaint();
               });
            }
         }

         ctx.write(|ctx| {
            ctx.railgun_status.set_op_in_progress(chain.id(), false);
         });
      });

      Ok(())
   }

   /// How much of the selected NFT the wallet holds *shielded*, from the notes the last balance scan read.
   ///
   /// `None` means the token is not in the shielded set at all — there is no note to spend, which is a
   /// different thing from «not asked», so it refuses rather than waits. Only the private count lives
   /// here; the public one is the balance manager's.
   fn private_nft_max(&self, ctx: &mut ZeusContext, owner: Address) -> Option<u64> {
      let nft = self.selected_nft.as_ref()?;
      let chain = ctx.chain.id();

      ctx.read_wallet_state(|ws| {
         ws.portfolio_db
            .get(chain, owner)
            .private_nft_amounts()
            .get(&(nft.collection, nft.token_id))
            .copied()
      })
   }

   fn should_calculate_price(&self, currency: &Currency) -> bool {
      let now = Instant::now();
      let last_updated = self.last_price_update.get(&currency.address()).cloned();
      let Some(last_updated) = last_updated else {
         return true;
      };
      let timeout = Duration::from_secs(POOL_UPDATE_TIMEOUT);
      let time_passed = now.duration_since(last_updated);
      time_passed > timeout
   }

   fn send_button(
      &mut self,
      ctx: &mut ZeusContext,
      theme: &Theme,
      owner: Address,
      owner_zk: String,
      recipient: String,
      recipient_chain: Option<u64>,
      recipient_name_lapsed: bool,
      recipient_guard: Option<EnsRecipientGuard>,
      recipient_name: Option<String>,
      privacy_mode: bool,
      ui: &mut Ui,
   ) {
      // NFT mode shares none of the checks below — no currency, no balance manager, no amount field —
      // so it leaves early, which is what keeps this path untouched. Both modes reach it now: a private
      // transfer checks the shielded count instead of a balance.
      if self.mode == SendMode::Nft {
         self.nft_send_button(
            ctx,
            theme,
            owner,
            owner_zk,
            recipient,
            recipient_chain,
            recipient_name_lapsed,
            recipient_guard,
            recipient_name,
            privacy_mode,
            ui,
         );
         return;
      }

      let button_visuals = theme.button_visuals();
      let sending_tx = self.sending_tx;
      let recipient_is_sender =
         self.recipient_is_sender(owner, &owner_zk, &recipient, privacy_mode);
      let valid_recipient = self.valid_recipient(&recipient, privacy_mode);
      let valid_amount = self.valid_amount();
      let has_balance = self.sufficient_balance(ctx, owner, privacy_mode);
      let has_entered_amount = !self.amount_field.amount.is_empty();
      let has_entered_recipient = !recipient.trim().is_empty();
      let valid_token = if privacy_mode {
         self.currency.is_erc20()
      } else {
         true
      };

      // A chain-specific recipient may only be sent to on the chain it resolved for. The picker
      // asks before switching, so reaching here means the active chain moved (or the address was
      // edited) afterwards — refuse instead of sending on a chain the user did not pick.
      //
      // Public sends only: a private transfer goes to a `0zk` address, which has no chain.
      let wrong_chain = match privacy_mode {
         true => None,
         false => recipient_chain.filter(|chain| *chain != ctx.chain.id()),
      };

      let valid_inputs = valid_recipient
         && !recipient_is_sender
         && has_balance
         && has_entered_amount
         && valid_amount
         && valid_token
         && has_entered_recipient
         && wrong_chain.is_none()
         && !recipient_name_lapsed
         && !sending_tx;

      let mut blocked = None;

      if has_entered_amount && !valid_amount {
         blocked = Some("Amount is not valid".to_string());
      }

      if has_entered_recipient && !valid_recipient {
         blocked = Some("Recipient address is not valid".to_string());
      }

      if has_entered_recipient && recipient_is_sender {
         blocked = Some("Recipient is this wallet".to_string());
      }

      if !has_balance {
         blocked = Some(format!(
            "Insufficient {} Balance",
            self.currency.symbol()
         ));
      }

      if privacy_mode && !valid_token {
         blocked = Some("Invalid Token".to_string());
      }

      if recipient_name_lapsed {
         blocked = Some("ENS name expired".to_string());
      }

      // Last, so it wins: on the wrong chain every balance figure above is for the wrong chain,
      // and sending there is the mistake worth blocking.
      if let Some(chain) = wrong_chain {
         blocked = Some(match ChainId::new(chain) {
            Ok(chain) => format!("Switch to {} to send", chain.name()),
            Err(_) => "Unsupported chain".to_string(),
         });
      }

      // Said once, then drawn directly above the button: a disabled button takes no focus, so a
      // reason that lived in its label could never be reached.
      self.say_blocked(blocked.as_deref());

      if let Some(reason) = &blocked {
         blocked_reason_line(ui, theme, reason);
      }

      let text = RichText::new("Send").size(theme.typography.large);
      let send = Button::new(text)
         .min_size(vec2(ui.available_width() * 0.8, 45.0))
         .visuals(button_visuals);

      let send = ui.add_enabled(valid_inputs, send);

      // The button keeps the name of what it does whatever is blocking it.
      send.widget_info(|| WidgetInfo::labeled(Role::Button, valid_inputs, "Send"));

      let requested = self.take_send_request();

      // A shortcut on an incomplete form says what is missing instead of doing nothing.
      if requested && !valid_inputs {
         self.notice = blocked.clone();
      }

      if (send.clicked() || requested) && valid_inputs {
         self.sending_tx = true;

         if privacy_mode {
            self.send_private_transfer(ctx, recipient);
         } else {
            match self.send_public_transaction(ctx, recipient, recipient_guard, recipient_name) {
               Ok(_) => {}
               Err(e) => {
                  self.sending_tx = false;

                  crate::runtime::rt().spawn_blocking(move || {
                     SHARED_GUI.write(|gui| {
                        let msg = format!("Error while sending transaction: {}", e);
                        gui.open_msg_window(msg);
                     });
                  });
               }
            }
         }
      }
   }

   fn sync_balance(&mut self, owner: Address, privacy_mode: bool) {
      self.syncing_balance = true;
      let currency = self.currency.clone();
      let chain = currency.chain_id();

      crate::runtime::rt().spawn(async move {
         let ctx = SHARED_GUI.read(|gui| gui.ctx.clone());

         if privacy_mode {
            ctx.update_private_data(chain, owner).await;
         } else {
            let balance_manager = ctx.balance_manager();
            if currency.is_native() {
               match balance_manager
                  .update_eth_balance(ctx.clone(), chain, vec![owner], false)
                  .await
               {
                  Ok(_) => {}
                  Err(e) => {
                     tracing::error!("Failed to update ETH balance: {}", e);
                  }
               }
            } else {
               let token = currency.to_erc20().into_owned();
               match balance_manager
                  .update_tokens_balance(ctx.clone(), chain, owner, vec![token], false)
                  .await
               {
                  Ok(_) => {}
                  Err(e) => {
                     tracing::error!("Failed to update token balance: {}", e);
                  }
               }
            }
         }
         SHARED_GUI.write(|gui| {
            gui.send_crypto.syncing_balance = false;
         });
      });
   }

   fn cost(&self, ctx: &mut ZeusContext, privacy_mode: bool) -> NumericValue {
      // The reserve sizes **Max**, so it has to be priced by the fork the confirm simulation will
      // run on — which the chain's own node decides. `None` (no cached node answer) leaves the
      // chain's shipped spec, exactly as the simulation does.
      let spec = ctx.client_manager.cached_node_spec(ctx.chain.id());
      let gas_used = if privacy_mode {
         ctx.chain.privacy_transfer_gas(spec)
      } else if self.currency.is_native() {
         ctx.chain.transfer_gas(spec)
      } else {
         ctx.chain.erc20_transfer_gas(spec)
      };

      let fee = ctx.priority_fee.get(ctx.chain.id()).cloned().unwrap_or_default();
      let (cost_in_wei, _) = estimate_tx_cost(ctx, ctx.chain.id(), gas_used, fee.wei());
      cost_in_wei
   }

   fn valid_recipient(&self, recipient: &str, privacy_mode: bool) -> bool {
      if privacy_mode {
         // Full 0zk parse is expensive (~15–20ms)
         // Actual check happens on execution path
         let r = recipient.trim();
         r.starts_with("0zk") && r.len() > 20
      } else {
         let recipient = Address::from_str(recipient).unwrap_or(Address::ZERO);
         recipient != Address::ZERO
      }
   }

   fn recipient_is_sender(
      &self,
      owner: Address,
      owner_zk: &str,
      recipient: &str,
      privacy_mode: bool,
   ) -> bool {
      if privacy_mode {
         !owner_zk.is_empty() && owner_zk == recipient.trim()
      } else {
         let recipient = Address::from_str(recipient).unwrap_or(Address::ZERO);
         recipient == owner
      }
   }

   fn valid_amount(&self) -> bool {
      let amount = self.amount_field.amount.parse().unwrap_or(0.0);
      amount > 0.0
   }

   fn balance_for_mode(
      &self,
      ctx: &mut ZeusContext,
      owner: Address,
      privacy_mode: bool,
   ) -> NumericValue {
      if !privacy_mode {
         return ctx.get_currency_balance(ctx.chain.id(), owner, &self.currency);
      }

      let portfolio = ctx.read_wallet_state(|ws| ws.portfolio_db.get(ctx.chain.id(), owner));
      if let Some(token) = self.currency.erc20_opt() {
         for (t, balance, _value, _price) in portfolio.private_tokens() {
            if t.address == token.address {
               return balance.clone();
            }
         }
      }
      NumericValue::default()
   }

   fn sufficient_balance(
      &self,
      ctx: &mut ZeusContext,
      sender: Address,
      privacy_mode: bool,
   ) -> bool {
      let balance = self.balance_for_mode(ctx, sender, privacy_mode);
      let amount = NumericValue::parse_to_wei(
         &self.amount_field.amount,
         self.currency.decimals(),
      );
      balance.wei() >= amount.wei()
   }

   fn send_private_transfer(&mut self, ctx: &mut ZeusContext, recipient: String) {
      let chain = ctx.chain;
      let from = ctx.current_wallet_info().address;
      let currency = self.currency.clone();
      let amount = NumericValue::parse_to_wei(
         &self.amount_field.amount,
         self.currency.decimals(),
      );
      let memo = self.memo.clone();

      ctx.railgun_status.set_op_in_progress(chain.id(), true);

      crate::runtime::rt().spawn_blocking(move || {
         let ctx = SHARED_GUI.write(|gui| {
            gui.loading_window.open(
               "Generating the private proof. This takes a few seconds and cannot be cancelled.",
            );
            gui.request_repaint();
            gui.ctx.clone()
         });

         let result = crate::runtime::rt().block_on(private_transfer(
            ctx.clone(),
            AgentEnv::user(),
            chain,
            RailgunAsset::Fungible(currency),
            amount,
            from,
            recipient,
            memo,
         ));

         match result {
            Ok(_) => {
               SHARED_GUI.write(|gui| {
                  gui.send_crypto.sending_tx = false;
                  gui.send_crypto.amount_field.reset();
                  gui.send_crypto.memo.clear();
                  gui.loading_window.reset();
                  gui.request_repaint();
               });
            }
            Err(e) => {
               tracing::error!("Error sending private transfer: {:?}", e);
               SHARED_GUI.write(|gui| {
                  gui.send_crypto.sending_tx = false;
                  gui.notification.reset();
                  gui.loading_window.reset();
                  let msg = format!("Private Transfer Error: {}", e);
                  gui.msg_window.open(msg);
                  gui.request_repaint();
               });
            }
         }

         ctx.write(|ctx| {
            ctx.railgun_status.set_op_in_progress(chain.id(), false);
         });
      });
   }

   fn send_public_transaction(
      &mut self,
      ctx: &mut ZeusContext,
      recipient: String,
      recipient_guard: Option<EnsRecipientGuard>,
      recipient_name: Option<String>,
   ) -> Result<(), anyhow::Error> {
      let chain = ctx.chain;
      let from = ctx.current_wallet_info().address;
      let currency = self.currency.clone();
      let recipient_address = Address::from_str(&recipient)?;
      let amount = NumericValue::parse_to_wei(
         &self.amount_field.amount,
         self.currency.decimals(),
      );

      crate::runtime::rt().spawn(async move {
         let ctx = SHARED_GUI.write(|gui| {
            gui.loading_window.open("Sending your transaction…");
            gui.request_repaint();
            gui.ctx.clone()
         });

         if currency.is_native() {
            match send_eth(
               ctx.clone(),
               AgentEnv::user(),
               chain,
               from,
               recipient_address,
               amount,
               currency,
               recipient_guard,
               recipient_name,
            )
            .await
            {
               Ok(_) => {
                  SHARED_GUI.write(|gui| {
                     gui.send_crypto.sending_tx = false;
                     gui.send_crypto.amount_field.reset();
                  });
               }
               Err(e) => {
                  tracing::error!("Error sending transaction: {:?}", e);
                  SHARED_GUI.write(|gui| {
                     gui.send_crypto.sending_tx = false;
                     gui.notification.reset();
                     gui.loading_window.reset();
                     let msg = format!("Transaction Error: {}", e);
                     gui.msg_window.open(msg);
                  });
               }
            }
         } else {
            match send_token(
               ctx.clone(),
               AgentEnv::user(),
               chain,
               from,
               recipient_address,
               currency,
               amount,
               recipient_guard,
               recipient_name,
            )
            .await
            {
               Ok(_) => {
                  SHARED_GUI.write(|gui| {
                     gui.send_crypto.sending_tx = false;
                     gui.send_crypto.amount_field.reset();
                  });
               }
               Err(e) => {
                  tracing::error!("Error sending transaction: {:?}", e);
                  SHARED_GUI.write(|gui| {
                     gui.send_crypto.sending_tx = false;
                     gui.notification.reset();
                     gui.loading_window.reset();
                     let msg = format!("Transaction Error: {}", e);
                     gui.msg_window.open(msg);
                  });
               }
            }
         }
      });
      Ok(())
   }
}

/// Whether a private transfer can move `count` of a token, given `max` as the notes report it.
///
/// Either side being `None` is a refusal, and that is deliberate: unlike ownership on the public side
/// (where «not asked» is not «not owned»), the notes *are* the whole record of what is shielded — a token
/// the scan did not find has nothing to spend, so waiting would only delay the same answer.
fn shielded_enough(count: Option<u64>, max: Option<u64>) -> bool {
   match (count, max) {
      (Some(count), Some(max)) => count <= max,
      _ => false,
   }
}

fn value(
   ctx: &mut ZeusContext,
   currency: Currency,
   amount: String,
   should_fetch_price: bool,
) -> NumericValue {
   let price = ctx.get_currency_price(&currency);
   let amount = amount.parse().unwrap_or(0.0);
   let value = NumericValue::value(amount, price.f64());

   if should_fetch_price {
      let price_manager = ctx.price_manager.clone();
      let pool_manager = ctx.pool_manager.clone();
      let chain = currency.chain_id();

      crate::runtime::rt().spawn(async move {
         let ctx = SHARED_GUI.write(|gui| {
            gui.send_crypto.price_syncing = true;
            gui.send_crypto.last_price_update.insert(currency.address(), Instant::now());
            gui.ctx.clone()
         });

         match price_manager
            .calculate_prices(
               ctx,
               chain,
               pool_manager,
               vec![currency.to_erc20().into_owned()],
            )
            .await
         {
            Ok(_) => {
               SHARED_GUI.write(|gui| {
                  gui.send_crypto.price_syncing = false;
               });
            }
            Err(_e) => {
               SHARED_GUI.write(|gui| {
                  gui.send_crypto.price_syncing = false;
               });
               #[cfg(feature = "dev")]
               tracing::error!("Error calculating price: {:?}", _e);
            }
         }
      });
   }

   value
}

pub(crate) async fn send_eth(
   ctx: ZeusCtx,
   env: AgentEnv,
   chain: ChainId,
   from: Address,
   recipient: Address,
   amount: NumericValue,
   currency: Currency,
   recipient_guard: Option<EnsRecipientGuard>,
   recipient_name: Option<String>,
) -> Result<TransactionRich, anyhow::Error> {
   // Funds must never go straight to a contract: verify the recipient before anything
   // is simulated.
   ensure_recipient_is_not_contract(ctx.clone(), chain, recipient).await?;

   let mev_protect = false;
   let dapp = "".to_string();
   let interact_to = recipient;
   let value = amount.wei();
   let call_data = Bytes::default();
   let auth_list = Vec::new();
   let eth = NativeCurrency::from(chain.id());

   let client = ctx.get_client_manager();

   let (block, block_id) = pinned_head(ctx.clone(), chain, BlockId::latest()).await?;

   let accounts = vec![from, recipient];

   let eth_balance_before = client
      .request_with(
         chain.id(),
         accounts.clone(),
         |client, accounts2| async move {
            batch::get_eth_balances(
               client,
               chain.id(),
               Some(block_id),
               accounts2.clone(),
            )
            .await
         },
      )
      .await?;

   if eth_balance_before.len() != accounts.len() {
      return Err(anyhow!(
         "Failed to fetch ETH balances for accounts"
      ));
   }

   let sender_eth_balance_before = &eth_balance_before[0].balance;
   let recipient_eth_balance_before = &eth_balance_before[1].balance;

   let prefetch_accounts = vec![
      AccountPrefetch::eoa(from),
      AccountPrefetch::eoa(recipient),
      AccountPrefetch::eoa(block.header.beneficiary),
   ];

   let accounts_info = fetch_accounts_info(
      ctx.clone(),
      chain.id(),
      block_id,
      prefetch_accounts,
   )
   .await;

   let fork_client = ctx.get_client(chain.id()).await?;
   let mut factory =
      ForkFactory::new_sandbox_factory(fork_client, chain.id(), None, Some(block_id));

   for info in accounts_info {
      factory.insert_account_info(info.address, info.info);
   }

   let fork_db = factory.new_sandbox_fork();

   // Zeus builds this transfer itself, to a recipient already screened as an EOA: the only contract
   // the call names is that recipient, and a native send moves no token at all.
   let watch = DiffWatch::exact([]);
   let probe = DiffProbe::start(
      ctx.clone(),
      chain,
      block_id,
      from,
      interact_to,
      call_data.clone(),
      &watch,
   );

   let mut transfer_params = TransferParams {
      currency: eth.clone().into(),
      sender: from,
      recipient,
      ..Default::default()
   };

   let sender_eth_balance_after;
   let _real_amount_sent;
   let logs;
   let gas_used;
   let measured;

   {
      let spec = ctx.node_spec(chain).await;
      let mut evm = new_evm(chain, Some(&block), fork_db, spec);

      let res = simulate::simulate_transaction(
         &mut evm,
         from,
         recipient,
         call_data.clone(),
         value,
         auth_list,
      )?;

      let state = evm.balance(recipient);
      let recipient_eth_balance_after = if let Some(state) = state {
         state.data
      } else {
         U256::ZERO
      };

      _real_amount_sent = if recipient_eth_balance_after > *recipient_eth_balance_before {
         recipient_eth_balance_after - recipient_eth_balance_before
      } else {
         return Err(anyhow!(
            "Simulation Error: Recipient did not receive any ETH after the transfer"
         ));
      };

      let state = evm.balance(from);
      sender_eth_balance_after = if let Some(state) = state {
         state.data
      } else {
         U256::ZERO
      };

      gas_used = res.tx_gas_used();
      logs = res.logs().to_vec();
      measured = probe.measure(ctx.clone(), chain, block_id, &logs, &mut evm);
   }

   let (balance_diff, approval_diff) = measured
      .resolve(
         ctx.clone(),
         chain,
         *sender_eth_balance_before,
         sender_eth_balance_after,
      )
      .await?;

   let eth_cur = eth.clone().into();
   let amount_usd = ctx.get_currency_value_for_amount(amount.f64(), &eth_cur);
   // What the recipient's balance actually gained in the simulation: the number a transfer tax would show up
   // in, and the one the confirmation reads against the amount asked for.
   let real_amount_sent = NumericValue::format_wei(_real_amount_sent, eth.decimals);
   let real_amount_send_usd = ctx.get_currency_value_for_amount(real_amount_sent.f64(), &eth_cur);

   transfer_params.amount = amount.clone();
   transfer_params.amount_usd = Some(amount_usd);
   transfer_params.real_amount_sent = Some(real_amount_sent.clone());
   transfer_params.real_amount_sent_usd = Some(real_amount_send_usd);
   let real_amount_sent_proof = real_amount_sent.clone();

   let contract_interact = Some(false);
   let auth_list = Vec::new();
   let source_is_zeus = true;

   let mut tx_analysis = TransactionAnalysis::new(
      ctx.clone(),
      chain.id(),
      from,
      interact_to,
      contract_interact,
      call_data.clone(),
      value,
      logs,
      gas_used,
      *sender_eth_balance_before,
      sender_eth_balance_after,
      auth_list.clone(),
   )
   .await?;

   tx_analysis.set_block_number(block.header.number);
   tx_analysis.set_diffs(balance_diff, approval_diff);
   tx_analysis.set_main_event(DecodedEvent::Transfer(transfer_params));
   // What the recipient's own balance gained in the simulation: the amount a transfer tax would leave.
   tx_analysis.set_measured_out(real_amount_sent_proof.clone());

   let (_, rich) = send_transaction(
      ctx.clone(),
      source_is_zeus,
      SendTxRequest::new(chain, from, interact_to)
         .call_data(call_data)
         .value(value)
         .authorization_list(auth_list)
         .analysis(tx_analysis),
      SendTxOptions {
         dapp,
         mev_protect,
         ens_recipient: recipient_guard,
         recipient_name: recipient_name.map(|name| (recipient, name)),
         priority: env.priority,
         authority: env.authority.clone(),
         // What the recipient was promised. The simulation above says what it actually gets.
         promise: Some(TxPromise::Transfer {
            amount: Amount::new(currency.clone(), amount.clone()),
         }),
         ..Default::default()
      },
   )
   .await?;

   match update_balances(ctx.clone(), chain.id(), currency, from, recipient).await {
      Ok(_) => {}
      Err(e) => {
         tracing::error!("Error updating balances: {:?}", e);
      }
   }

   Ok(rich)
}

pub(crate) async fn send_token(
   ctx: ZeusCtx,
   env: AgentEnv,
   chain: ChainId,
   from: Address,
   recipient: Address,
   currency: Currency,
   amount: NumericValue,
   recipient_guard: Option<EnsRecipientGuard>,
   recipient_name: Option<String>,
) -> Result<TransactionRich, anyhow::Error> {
   // Funds must never go straight to a contract: verify the recipient before anything
   // is simulated.
   ensure_recipient_is_not_contract(ctx.clone(), chain, recipient).await?;

   let token = currency.to_erc20().into_owned();

   let mev_protect = false;
   let dapp = "".to_string();
   let interact_to = token.address;
   let value = U256::ZERO;
   let call_data = token.encode_transfer(recipient, amount.wei());
   let auth_list = Vec::new();

   let client = ctx.get_client_manager();

   let (block, block_id) = pinned_head(ctx.clone(), chain, BlockId::latest()).await?;

   let eth_balance_before = native_balance_at(ctx.clone(), chain, from, block_id).await?;

   let recipient_token_balance_before = client
      .request_with(
         chain.id(),
         token.clone(),
         |client, token_clone| async move {
            token_clone.balance_of(client.clone(), recipient, Some(block_id)).await
         },
      )
      .await?;

   let accounts = vec![
      AccountPrefetch::eoa(from),
      AccountPrefetch::eoa(recipient),
      AccountPrefetch::contract(token.address),
      AccountPrefetch::eoa(block.header.beneficiary),
   ];

   let accounts_info = fetch_accounts_info(ctx.clone(), chain.id(), block_id, accounts).await;

   let fork_client = ctx.get_client(chain.id()).await?;
   let mut factory =
      ForkFactory::new_sandbox_factory(fork_client, chain.id(), None, Some(block_id));

   for info in accounts_info {
      factory.insert_account_info(info.address, info.info);
   }

   let fork_db = factory.new_sandbox_fork();

   // The token this flow transfers is the only contract the call names: a plain transfer moves
   // that token and no allowance.
   let watch = DiffWatch::exact([token.address]);
   let probe = DiffProbe::start(
      ctx.clone(),
      chain,
      block_id,
      from,
      interact_to,
      call_data.clone(),
      &watch,
   );

   let mut transfer_params = TransferParams {
      currency: token.clone().into(),
      sender: from,
      recipient,
      ..Default::default()
   };

   let real_amount_sent;
   let eth_balance_after;
   let logs;
   let gas_used;
   let measured;

   {
      let spec = ctx.node_spec(chain).await;
      let mut evm = new_evm(chain, Some(&block), fork_db, spec);

      let res = simulate::simulate_transaction(
         &mut evm,
         from,
         interact_to,
         call_data.clone(),
         value,
         auth_list,
      )?;

      let recipient_token_balance_after =
         revm_simulate::erc20_balance(&mut evm, token.address, recipient)?;

      let real_amount = if recipient_token_balance_after > recipient_token_balance_before {
         recipient_token_balance_after - recipient_token_balance_before
      } else {
         return Err(anyhow!(
            "Simulation Error: Recipient did not receive any tokens after transfer, you are probably try to interact with a malicious token"
         ));
      };

      let state = evm.balance(from);
      eth_balance_after = if let Some(state) = state {
         state.data
      } else {
         U256::ZERO
      };

      real_amount_sent = real_amount;
      gas_used = res.tx_gas_used();
      logs = res.logs().to_vec();
      measured = probe.measure(ctx.clone(), chain, block_id, &logs, &mut evm);
   }

   let (balance_diff, approval_diff) = measured
      .resolve(
         ctx.clone(),
         chain,
         eth_balance_before,
         eth_balance_after,
      )
      .await?;

   let amount_usd = ctx.get_token_value_for_amount(amount.f64(), &token);
   let real_amount_sent = NumericValue::format_wei(real_amount_sent, token.decimals);
   let real_amount_send_usd = ctx.get_token_value_for_amount(real_amount_sent.f64(), &token);

   transfer_params.amount = amount.clone();
   transfer_params.amount_usd = Some(amount_usd);
   transfer_params.real_amount_sent = Some(real_amount_sent.clone());
   transfer_params.real_amount_sent_usd = Some(real_amount_send_usd);
   let real_amount_sent_proof = real_amount_sent.clone();

   let contract_interact = Some(true);
   let auth_list = Vec::new();
   let source_is_zeus = true;

   let mut tx_analysis = TransactionAnalysis::new(
      ctx.clone(),
      chain.id(),
      from,
      interact_to,
      contract_interact,
      call_data.clone(),
      value,
      logs,
      gas_used,
      eth_balance_before,
      eth_balance_after,
      auth_list.clone(),
   )
   .await?;

   tx_analysis.set_block_number(block.header.number);
   tx_analysis.set_diffs(balance_diff, approval_diff);
   tx_analysis.set_main_event(DecodedEvent::Transfer(transfer_params));
   // What the recipient's own balance gained in the simulation: the amount a transfer tax would leave.
   tx_analysis.set_measured_out(real_amount_sent_proof.clone());

   let (_, rich) = send_transaction(
      ctx.clone(),
      source_is_zeus,
      SendTxRequest::new(chain, from, interact_to)
         .call_data(call_data)
         .value(value)
         .authorization_list(auth_list)
         .analysis(tx_analysis),
      SendTxOptions {
         dapp,
         mev_protect,
         ens_recipient: recipient_guard,
         recipient_name: recipient_name.map(|name| (recipient, name)),
         priority: env.priority,
         authority: env.authority.clone(),
         // What the recipient was promised. The simulation above says what it actually gets.
         promise: Some(TxPromise::Transfer {
            amount: Amount::new(currency.clone(), amount.clone()),
         }),
         ..Default::default()
      },
   )
   .await?;

   match update_balances(ctx.clone(), chain.id(), currency, from, recipient).await {
      Ok(_) => {}
      Err(e) => {
         tracing::error!("Error updating balances: {:?}", e);
      }
   }

   Ok(rich)
}

/// Send one NFT to `recipient`.
///
/// The NFT counterpart of [`send_token`], sharing its stages: pin a head, prefetch the accounts the
/// call touches, fork, simulate, analyse, then the one send pipeline. `interact_to` is the
/// **collection** — an NFT is not an ERC-20 contract and the collection is what the call goes to —
/// and `value` stays zero, since no ether moves.
///
/// Deliberately no `set_main_event`: the simulation's own logs decode into what the confirm window
/// shows, and an ERC-721/1155 transfer is one of them (`DecodedEvent::NftTransfer`, shown as
/// "NFT Transfer") — so this path leaves the main event to them rather than synthesizing one.
pub(crate) async fn send_nft(
   ctx: ZeusCtx,
   env: AgentEnv,
   chain: ChainId,
   from: Address,
   recipient: Address,
   nft: NftToken,
   amount: U256,
   recipient_guard: Option<EnsRecipientGuard>,
   recipient_name: Option<String>,
) -> Result<TransactionRich, anyhow::Error> {
   let mev_protect = false;
   let dapp = String::new();
   let interact_to = nft.collection;
   let value = U256::ZERO;
   let auth_list = Vec::new();

   // `amount` is always 1 for ERC-721 (its `safeTransferFrom` has no amount), and the user's number
   // for ERC-1155. Empty `data`: nothing is notified of a receiver hook.
   let call_data = match nft.standard {
      NftStandard::Erc721 => erc721::encode_safe_transfer_from(from, recipient, nft.token_id),
      NftStandard::Erc1155 => erc1155::encode_safe_transfer_from(
         from,
         recipient,
         nft.token_id,
         amount,
         Bytes::new(),
      ),
   };

   let (block, block_id) = pinned_head(ctx.clone(), chain, BlockId::latest()).await?;

   let eth_balance_before = native_balance_at(ctx.clone(), chain, from, block_id).await?;

   let accounts = vec![
      AccountPrefetch::eoa(from),
      AccountPrefetch::eoa(recipient),
      AccountPrefetch::contract(nft.collection),
      AccountPrefetch::eoa(block.header.beneficiary),
   ];

   let accounts_info = fetch_accounts_info(ctx.clone(), chain.id(), block_id, accounts).await;

   let fork_client = ctx.get_client(chain.id()).await?;
   let mut factory =
      ForkFactory::new_sandbox_factory(fork_client, chain.id(), None, Some(block_id));

   for info in accounts_info {
      factory.insert_account_info(info.address, info.info);
   }

   let fork_db = factory.new_sandbox_fork();

   let eth_balance_after;
   let logs;
   let gas_used;

   {
      let spec = ctx.node_spec(chain).await;
      let mut evm = new_evm(chain, Some(&block), fork_db, spec);

      // The pre-state comes from the same fork the simulation runs on, and `transact` does not commit,
      // so this read leaves it untouched. ERC-721 needs no pre-read: `ownerOf` after the transfer says
      // everything, and a sender who was not the owner never gets past the simulation.
      let received_before = match nft.standard {
         NftStandard::Erc1155 => Some(revm_simulate::erc1155_balance_of(
            &mut evm,
            interact_to,
            recipient,
            nft.token_id,
         )?),
         NftStandard::Erc721 => None,
      };

      // A revert here (not the owner, not approved, not enough copies) is what refuses the send before
      // the user ever sees a confirm window.
      let res = simulate::simulate_transaction(
         &mut evm,
         from,
         interact_to,
         call_data.clone(),
         value,
         auth_list,
      )?;

      // A call that *succeeds* while moving nothing is what a broken or hostile collection does, and
      // the simulation is the only place to catch it before the user pays for it. `send_token` reads
      // the recipient's balance for the same reason; here the collection itself has to report the new
      // state — the logs cannot be trusted, a fake `Transfer` is one `emit` away.
      let moved = match nft.standard {
         NftStandard::Erc721 => {
            let owner = revm_simulate::erc721_owner_of(&mut evm, interact_to, nft.token_id)
               .map_err(|e| anyhow!("Could not verify the transfer: {}", e))?;

            owner == recipient
         }
         NftStandard::Erc1155 => {
            let received_after =
               revm_simulate::erc1155_balance_of(&mut evm, interact_to, recipient, nft.token_id)
                  .map_err(|e| anyhow!("Could not verify the transfer: {}", e))?;

            received_after.saturating_sub(received_before.unwrap_or_default()) >= amount
         }
      };

      if !moved {
         bail!(
            "Simulation Error: the transfer did not move token #{} — the collection may be broken or malicious",
            nft.token_id
         );
      }

      let state = evm.balance(from);
      eth_balance_after = if let Some(state) = state {
         state.data
      } else {
         U256::ZERO
      };

      gas_used = res.tx_gas_used();
      logs = res.logs().to_vec();
   }

   let contract_interact = Some(true);
   let auth_list = Vec::new();
   let source_is_zeus = true;

   let mut tx_analysis = TransactionAnalysis::new(
      ctx.clone(),
      chain.id(),
      from,
      interact_to,
      contract_interact,
      call_data.clone(),
      value,
      logs,
      gas_used,
      eth_balance_before,
      eth_balance_after,
      auth_list.clone(),
   )
   .await?;

   tx_analysis.set_block_number(block.header.number);

   let (_, rich) = send_transaction(
      ctx.clone(),
      source_is_zeus,
      SendTxRequest::new(chain, from, interact_to)
         .call_data(call_data)
         .value(value)
         .authorization_list(auth_list)
         .analysis(tx_analysis),
      SendTxOptions {
         dapp,
         mev_protect,
         ens_recipient: recipient_guard,
         recipient_name: recipient_name.map(|name| (recipient, name)),
         priority: env.priority,
         authority: env.authority.clone(),
         ..Default::default()
      },
   )
   .await?;

   // What the transfer changed is the public side of both wallets, and possibly this wallet's own
   // record of the NFT.
   if ctx.wallet_exists(recipient) {
      ctx.update_public_data(chain.id(), recipient);
   }

   ctx.update_public_data(chain.id(), from);

   match update_nft(ctx.clone(), chain.id(), from, nft).await {
      Ok(_) => {}
      Err(e) => {
         tracing::error!("Error refreshing the NFT after send: {:?}", e);
      }
   }

   Ok(rich)
}

/// Re-read one NFT after a send, and make the portfolio agree with the chain.
///
/// Ownership is the chain's answer, never ours: `NftToken` carries no owner on purpose, and a
/// portfolio entry is only a claim about what this wallet holds. So the question is asked over RPC
/// rather than assumed from having just sent it.
///
/// When the wallet no longer holds it, the token leaves the portfolio — that list is what this wallet
/// holds. It stays in the tracked catalog, which is the record of what Zeus has discovered: the picker
/// goes on listing it, marked as not owned, so a token that comes back is already there to be sent
/// again. The cached art stays for the same reason.
///
/// A transport failure changes nothing and is logged by the caller: dropping a token from the wallet
/// because an RPC hiccuped would be far worse than a stale row.
async fn update_nft(
   ctx: ZeusCtx,
   chain_id: u64,
   owner: Address,
   nft: NftToken,
) -> Result<(), anyhow::Error> {
   let client = ctx.get_client(chain_id).await?;

   // The cached collection when we have it (the usual case — a token the picker listed), otherwise
   // one ERC-165 sweep to learn the standard `verify_ownership` needs.
   let collection = match ctx.read(|ctx| ctx.nft_db.get_collection(chain_id, nft.collection)) {
      Some(collection) => collection,
      None => NftCollection::fetch(client.clone(), chain_id, nft.collection).await?,
   };

   if verify_ownership(client, &collection, nft.token_id, owner).await? {
      return Ok(());
   }

   ctx.write_wallet_state(|ws| {
      let mut portfolio = ws.portfolio_db.get(chain_id, owner);
      portfolio.remove_nft(&nft);
      ws.portfolio_db.insert_portfolio(chain_id, owner, portfolio);
   });

   if let Err(e) = ctx.save_wallet_state() {
      tracing::error!(
         "Error saving wallet state after an NFT send: {:?}",
         e
      );
   }

   Ok(())
}

async fn update_balances(
   ctx: ZeusCtx,
   chain: u64,
   currency: Currency,
   sender: Address,
   recipient: Address,
) -> Result<(), anyhow::Error> {
   let exists = ctx.wallet_exists(recipient);
   let manager = ctx.balance_manager();

   manager.update_eth_balance(ctx.clone(), chain, vec![sender], true).await?;

   if currency.is_erc20() {
      let token = currency.to_erc20().into_owned();
      manager
         .update_tokens_balance(ctx.clone(), chain, sender, vec![token], true)
         .await?;
   }

   if exists {
      if currency.is_native() {
         manager.update_eth_balance(ctx.clone(), chain, vec![recipient], true).await?;
      } else {
         let token = currency.to_erc20().into_owned();
         manager
            .update_tokens_balance(ctx.clone(), chain, recipient, vec![token], true)
            .await?;
      }
      ctx.update_public_data(chain, recipient);
   }

   ctx.update_public_data(chain, sender);
   Ok(())
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::core::tx::send::FUNDS_TO_CONTRACT_MSG;
   use zeus_eth::alloy_primitives::address;

   fn nft(token_id: u64, standard: NftStandard) -> NftToken {
      NftToken {
         chain_id: 1,
         collection: Address::from([0xbc; 20]),
         token_id: U256::from(token_id),
         standard,
         metadata_uri: None,
      }
   }

   /// A private NFT transfer can only spend what the notes say is shielded, and neither side may be
   /// invented: a token the scan did not find has no note, and «unknown» is not a quantity. So both
   /// refuse — where the public side leaves it to the simulation, the private side already knows.
   #[test]
   fn a_private_transfer_refuses_what_the_notes_do_not_hold() {
      assert!(
         shielded_enough(Some(1), Some(1)),
         "the note covers it exactly"
      );
      assert!(shielded_enough(Some(2), Some(3)));
      assert!(
         !shielded_enough(Some(3), Some(2)),
         "more than the notes hold"
      );

      assert!(
         !shielded_enough(None, Some(2)),
         "nothing usable typed"
      );
      assert!(
         !shielded_enough(Some(1), None),
         "not shielded at all"
      );
      assert!(!shielded_enough(None, None));
   }

   /// An ERC-721 has no amount to enter — one token, always — so the field is ignored rather than
   /// required, however it happens to be filled. An ERC-1155 with no usable amount cannot be sent:
   /// empty, zero and nonsense all block it, and a real number goes through as typed. Nothing selected
   /// is nothing to send.
   #[test]
   fn nft_transfer_amount_reads_the_selection_and_the_typed_field() {
      // Case: erc721_always_sends_exactly_one
      let mut send = SendCryptoUi::new();
      send.set_nft(nft(7, NftStandard::Erc721));

      assert_eq!(send.nft_transfer_amount(), Some(U256::from(1)));

      send.nft_amount = "9".to_string();
      assert_eq!(
         send.nft_transfer_amount(),
         Some(U256::from(1)),
         "a typed amount cannot turn one ERC-721 into nine"
      );

      // Case: erc1155_amounts_have_to_be_usable
      let mut send = SendCryptoUi::new();
      send.set_nft(nft(7, NftStandard::Erc1155));

      assert_eq!(
         send.nft_transfer_amount(),
         None,
         "nothing typed yet"
      );

      for bad in ["", "  ", "0", "abc", "-3", "1.5"] {
         send.nft_amount = bad.to_string();
         assert_eq!(
            send.nft_transfer_amount(),
            None,
            "{bad:?} is not an amount"
         );
      }

      send.nft_amount = " 12 ".to_string();
      assert_eq!(
         send.nft_transfer_amount(),
         Some(U256::from(12)),
         "padded input still parses"
      );

      // Case: without_a_selection_there_is_no_amount
      let send = SendCryptoUi::new();
      assert_eq!(send.nft_transfer_amount(), None);
   }

   /// `set_nft` is the mode switch — there is no way to hold an NFT while staying on the fungible
   /// path, so the send button can never render NFT state over a token amount field.
   #[test]
   fn selecting_an_nft_switches_the_mode() {
      let mut send = SendCryptoUi::new();
      assert_eq!(send.get_mode(), SendMode::Fungible);

      send.set_nft(nft(7, NftStandard::Erc721));
      assert_eq!(send.get_mode(), SendMode::Nft);
      assert!(send.selected_nft.is_some());
   }

   /// Picking an NFT never inherits the previous selection's quantity.
   ///
   /// `nft_amount` is typed *for* a token, so it is cleared with the selection that it was typed for:
   /// otherwise `nft_transfer_amount` reads a stale string and the button offers a count the user never
   /// entered for the token now selected.
   #[test]
   fn picking_another_nft_does_not_inherit_the_typed_quantity() {
      let mut send = SendCryptoUi::new();
      send.set_nft(nft(7, NftStandard::Erc1155));
      send.nft_amount = "8".to_string();
      assert_eq!(
         send.nft_transfer_amount(),
         Some(U256::from(8)),
         "as typed"
      );

      send.set_nft(nft(9, NftStandard::Erc1155));

      assert_eq!(
         send.selected_nft.as_ref().map(|n| n.token_id),
         Some(U256::from(9)),
         "the new selection is the one that is held"
      );
      assert_eq!(
         send.nft_transfer_amount(),
         None,
         "and it starts with no quantity of its own"
      );
   }

   /// Every hook that means "the token for this chain changed" drops the NFT and returns to the
   /// fungible path, or a reopened view comes back holding a token from the previous chain.
   #[test]
   fn changing_the_token_forgets_the_nft_and_the_mode() {
      for hook in 0..3 {
         let mut send = SendCryptoUi::new();
         send.set_nft(nft(7, NftStandard::Erc1155));
         send.nft_amount = "3".to_string();

         match hook {
            0 => send.close(),
            1 => send.set_currency(Currency::from(
               NativeCurrency::from_chain_id(1).unwrap(),
            )),
            _ => send.default_currency(false, 1),
         }

         assert_eq!(send.get_mode(), SendMode::Fungible, "hook {hook}");
         assert_eq!(send.selected_nft, None, "hook {hook}");
         assert!(send.nft_amount.is_empty(), "hook {hook}");
      }
   }

   /// The screen is the first act of send_eth: a contract recipient is refused before
   /// anything is simulated. Live chain; deleting the screen call makes this test proceed
   /// into simulation instead of returning the refusal.
   #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
   #[ignore = "live chain: needs a working RPC and this machine's data/ profile — see tests/mod.rs"]
   async fn send_eth_refuses_a_contract_recipient() {
      use crate::tests::test_ctx;

      let ctx = test_ctx(1);
      let usdc = address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");

      let err = send_eth(
         ctx,
         AgentEnv::user(),
         ChainId::from(1u64),
         Address::from([9u8; 20]),
         usdc,
         NumericValue::parse_to_wei("0.001", 18),
         Currency::native(1),
         None,
         None,
      )
      .await
      .expect_err("a contract recipient must be refused");

      assert_eq!(err.to_string(), FUNDS_TO_CONTRACT_MSG);
   }

   /// The screen is the first act of send_token: same refusal, before any token state is read.
   #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
   #[ignore = "live chain: needs a working RPC and this machine's data/ profile — see tests/mod.rs"]
   async fn send_token_refuses_a_contract_recipient() {
      use crate::tests::test_ctx;

      let ctx = test_ctx(1);
      let usdc = address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");

      let err = send_token(
         ctx,
         AgentEnv::user(),
         ChainId::from(1u64),
         Address::from([9u8; 20]),
         usdc,
         Currency::wrapped_native(1),
         NumericValue::parse_to_wei("0.001", 18),
         None,
         None,
      )
      .await
      .expect_err("a contract recipient must be refused");

      assert_eq!(err.to_string(), FUNDS_TO_CONTRACT_MSG);
   }
}

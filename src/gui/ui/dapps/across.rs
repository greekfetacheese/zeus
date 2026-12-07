//! UI that allows the user to bridge assets between chains using the Across protocol (https://across.to)

use crate::assets::icons::Icons;
use crate::core::agent::settings::Applied;
use crate::core::persisted::{PersistedFile, ensure_data_dir, file_path};
use crate::core::sim::approval_diff::{ApprovalCandidate, ApprovalKind};
use crate::core::types::EnsRecipientGuard;
use crate::core::urls::ZeusUrl;
use crate::core::{
   AgentEnv, Amount, BridgeParams, DecodedEvent, DiffWatch, SendTxOptions, SendTxRequest,
   TransactionAnalysis, TransactionRich, TxPromise, ZeusContext, ZeusCtx, read_recipient_account,
   refuse_contract_recipient, send_transaction,
};
use crate::gui::ui::common::notices;
use crate::gui::{
   SHARED_GUI,
   ui::{
      ChainSelect, ContactsUi, RecipientSelectionWindow,
      common::{
         AmountField, AmountFieldParams, blocked_announcement, blocked_reason_line, name_alert,
         name_text, recipient_field, section_heading,
      },
      show_with_fade,
   },
};
use crate::utils::TimeStamp;
use crate::utils::simulate::simulate_for_analysis;
use crate::utils::{estimate_tx_cost, write_private};
use anyhow::anyhow;
use egui::{
   Align, CornerRadius, CursorIcon, FontId, Key, Layout, Margin, Order, RichText, Role, Ui,
   WidgetInfo, vec2,
};
use egui_elements::{
   Button, Checkbox, Chip, ChipRole, Label, Modal, SecureTextEdit, Slider, Spinner, Theme,
   visuals::ButtonVisuals,
};
use egui_lucide::Lucide;
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;
use zeus_eth::currency::ERC20Token;
use zeus_eth::{
   abi::protocols::across::{DepositV3Args, encode_deposit_v3},
   abi::protocols::across::{decode_filled_relay_log, filled_relay_signature},
   alloy_primitives::{Address, Bytes, U256},
   alloy_provider::Provider,
   alloy_rpc_types::{BlockNumberOrTag, Filter},
   currency::{Currency, NativeCurrency},
   types::{BSC, ChainId, ETH_SEPOLIA},
   utils::{NumericValue, address_book},
};

use reqwest::Client;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

/// Cache the results for this many seconds
const CACHE_EXPIRE: u64 = 250;

const TIME_BETWEEN_EACH_REQUEST: u64 = 2;

/// Timeout for the dest chain block
const BLOCK_TIMEOUT: u64 = 10;

/// How long a deposit waits for its fill on the destination chain before the outcome is reported.
///
/// The fill deadline the API suggests is far higher, so this is the wait the user is actually in.
pub(crate) const FILL_WAIT_SECS: u64 = 300;

const ACROSS_URL: &str = "https://across.to";

pub(crate) const ACROSS_RISK_WARNING: &str =
   "You can lose funds if Across does not complete the transfer";

pub(crate) const ACROSS_RISK_TIP: &str = "Zeus only submits your deposit on this chain.\n\
Across relayers and contracts deliver it on the destination.\n\
Zeus does not custody or control that step.\n\
If a fill never happens you should get a refund after the deadline, but delays, downtime, or a contract bug can still cost you money.\n\
Only bridge what you can afford to lose.";

const ACROSS_API_NOTICE: [&str; 3] = [
   "Zeus uses the Across API to request the fee calculation.",
   "The URL can be changed or disabled from the Bridge settings.",
   "No telemetry or data collection is involved. This is a simple HTTP request.",
];

/// Why the API URL field is named after its host instead of read out.
const ACROSS_API_URL_TIP: &str = "The text stays out of the reading: a URL like this can carry a provider key. Select the field and type the address you want to use.";

type ChainPath = (u64, u64);

#[derive(Debug, Default, Clone)]
pub struct ApiResCache {
   pub res: ClientResponse,
   pub last_updated: Option<Instant>,
}

/// Inputs that affect `cost`, `bridge_fee`, and `value`.
#[derive(Clone, Copy, PartialEq, Default)]
struct QuoteKey {
   from_chain: u64,
   to_chain: u64,
   amount_wei: U256,
   decimals: u8,
   priority_fee: U256,
   base_fee: u64,
   price_bits: u64,
   api_updated: Option<Instant>,
   use_api: bool,
   fee_to_pay_bits: u64,
}

#[derive(Clone, Default)]
struct QuoteCache {
   key: QuoteKey,
   cost_wei: NumericValue,
   cost_usd: NumericValue,
   bridge_fee: NumericValue,
   amount_value: NumericValue,
   total_fee: NumericValue,
}

#[derive(Clone, Serialize, Deserialize)]
struct Settings {
   api_url: String,
   use_api: bool,
   fee_to_pay: f64,
   /// Set after the first-open API notice is dismissed.
   #[serde(default)]
   api_notice_shown: bool,
}

impl Default for Settings {
   fn default() -> Self {
      Self {
         api_url: ZeusUrl::AcrossSuggestedFees.base().to_string(),
         use_api: true,
         fee_to_pay: 0.1,
         api_notice_shown: false,
      }
   }
}

fn load_settings() -> Result<Settings, anyhow::Error> {
   let dir = file_path(PersistedFile::AcrossSettings)?;
   let data = std::fs::read(dir)?;
   let settings = serde_json::from_slice(&data)?;
   Ok(settings)
}

fn save_settings(settings: Settings) -> Result<(), anyhow::Error> {
   let data = serde_json::to_string(&settings)?;
   ensure_data_dir()?;
   let dir = file_path(PersistedFile::AcrossSettings)?;
   write_private(&dir, data.as_bytes())?;
   Ok(())
}

/// A UI for bridging assets between chains using the Across protocol (https://across.to)
///
/// For simplicity currently only bridges Native Currencies (ETH)
pub struct AcrossBridge {
   open: bool,
   pub currency: Currency,
   pub amount_field: AmountField,
   pub from_chain: ChainSelect,
   pub to_chain: ChainSelect,
   pub balance_syncing: bool,
   pub sending_tx: bool,
   /// API request in progress
   pub requesting: bool,
   /// time passed since last request
   pub last_request_time: Option<Instant>,
   /// Cache API responses
   pub api_res_cache: HashMap<ChainPath, ApiResCache>,
   /// Cached `cost` / `bridge_fee` / `value` — recomputed only when [QuoteKey] changes
   quote_cache: QuoteCache,
   /// What blocks the bridge, in the words the button used to carry. Drawn above the button and
   /// said once when it changes.
   blocked: Option<String>,
   /// The total the fee card last said, as it printed it, so a change is said once.
   last_total: Option<String>,
   /// The words this page wants said, drained by the frame right after it is drawn.
   notice: Option<String>,
   settings: Settings,
   pub settings_open: bool,
   pub size: (f32, f32),
}

impl AcrossBridge {
   pub fn new() -> Self {
      let settings = load_settings().unwrap_or_default();
      let from_chain = ChainSelect::new("across_bridge_from_chain", 1)
         .size(vec2(180.0, 25.0))
         .caption("From chain");
      let to_chain = ChainSelect::new("across_bridge_to_chain", 10)
         .size(vec2(180.0, 25.0))
         .caption("Destination chain");

      Self {
         open: false,
         currency: NativeCurrency::from(1).into(),
         amount_field: AmountField::new(),
         from_chain,
         to_chain,
         balance_syncing: false,
         sending_tx: false,
         requesting: false,
         last_request_time: None,
         api_res_cache: HashMap::new(),
         quote_cache: QuoteCache::default(),
         blocked: None,
         last_total: None,
         notice: None,
         settings,
         settings_open: false,
         size: (450.0, 570.0),
      }
   }

   pub fn is_open(&self) -> bool {
      self.open
   }

   pub fn open_settings(&mut self) {
      self.settings_open = true;
   }

   pub fn close_settings(&mut self) {
      self.settings_open = false;
   }

   pub fn open(&mut self) {
      self.open = true;
   }

   pub fn close(&mut self) {
      self.open = false;
      self.amount_field.reset();
      // A sentence about a form that no longer exists is not news about the next one, and the
      // figures it was said about went with the form.
      self.notice = None;
      self.blocked = None;
      self.last_total = None;
   }

   /// The words this page should say, drained by the frame right after it is drawn.
   pub fn take_notice(&mut self) -> Option<String> {
      self.notice.take()
   }

   pub fn set_currency(&mut self, currency: Currency) {
      self.currency = currency;
   }

   pub fn show(
      &mut self,
      ctx: &mut ZeusContext,
      theme: &Theme,
      icons: Arc<Icons>,
      recipient_selection: &mut RecipientSelectionWindow,
      contacts_ui: &mut ContactsUi,
      ui: &mut Ui,
   ) {
      if self.open && !self.settings.api_notice_shown {
         self.api_notice_window(theme, ui);
      }

      if self.settings_open {
         self.settings_window(theme, ui);
      }

      let recipient = recipient_selection.get_recipient();
      let from_chain = self.from_chain.chain.id();

      // A name whose registration lapsed past its grace period may now belong to someone else.
      let now = TimeStamp::now_as_secs().unwrap_or_default().timestamp();
      let recipient_name_lapsed = !recipient.name_binding_trusted(now);

      // Carried to the confirm step, which re-checks the name with its own clock.
      let recipient_guard = recipient.ens_guard();

      let depositor = ctx.current_wallet_info().address;
      self.currency = NativeCurrency::from(from_chain).into();

      self.get_suggested_fees(ctx, depositor, &recipient.evm_address);

      let frame = theme.frame1;
      let button_visuals = theme.button_visuals();

      show_with_fade(ui, "across_bridge_ui_fade", self.open, |ui| {
         if ctx.privacy_mode {
            notices::notice_panel(
               theme,
               self.size,
               "Bridge is not supported on Private Mode",
               None,
               ui,
            );
            return;
         }

         // The recipient lands on the bridge's *destination* chain, not the active one, so a
         // chain-specific recipient has to agree with `to_chain`. The picker is drawn with the
         // rest of the form, below.
         let send_chain = self.to_chain.chain.id();

         ui.vertical_centered(|ui| {
            frame.show(ui, |ui| {
               ui.set_width(self.size.0);
               ui.set_height(self.size.1);
               ui.vertical_centered(|ui| {
                  ui.spacing_mut().item_spacing = vec2(0.0, theme.spacing.sm);
                  ui.spacing_mut().button_padding = theme.button_padding;
                  let ui_width = ui.available_width();

                  let warning = "Bridge functionality is powered by the Across Protocol";
                  let warning_text = RichText::new(warning)
                     .size(theme.typography.normal)
                     .underline()
                     .color(theme.colors.warning);

                  let warning_text2 = RichText::new(ACROSS_RISK_WARNING)
                     .size(theme.typography.normal)
                     .color(theme.colors.warning);

                  ui.horizontal(|ui| {
                     let size = vec2(ui.available_width(), 80.0);
                     ui.allocate_ui(size, |ui| {
                        ui.vertical_centered(|ui| {
                           ui.spacing_mut().item_spacing = vec2(0.0, theme.spacing.sm);
                           ui.visuals_mut().hyperlink_color = theme.colors.warning;

                           // The page's own title, so a reader can move between pages by heading
                           // instead of reading every line of prose.
                           section_heading(ui, theme.typography.heading, "Bridge");

                           // The drawn sentence says what the link is about, not what pressing it
                           // does: a link whose whole name is a sentence about itself leaves a
                           // reader guessing where it goes.
                           let link = ui.hyperlink_to(warning_text, ACROSS_URL);
                           name_text(
                              ui,
                              &link,
                              "Across protocol, opens across.to in your browser",
                           );

                           ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                              ui.spacing_mut().item_spacing.x = theme.spacing.xs;
                              let risk = ui.label(warning_text2);

                              // The drawn words are a fragment of the warning; the alert is the
                              // whole sentence, and it says it once.
                              name_alert(ui, &risk, ACROSS_RISK_WARNING);

                              let q_mark = RichText::new("?").size(theme.typography.normal);
                              let badge = Chip::new(q_mark).role(ChipRole::Warning);
                              let tip_text =
                                 RichText::new(ACROSS_RISK_TIP).size(theme.typography.normal);
                              let chip = ui.add(badge).on_hover_text(tip_text);

                              // The tip only answers a mouse: the chip says what it explains, and
                              // the whole warning travels with it for whoever asks.
                              name_text(ui, &chip, "Bridge risk");
                              ui.ctx().accesskit_node_builder(chip.id, |node| {
                                 node.set_description(ACROSS_RISK_TIP);
                              });
                           });
                        });
                     });

                     ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                        let icon = Lucide::Settings.size(20.0).color(theme.colors.text).image();

                        let visuals = ButtonVisuals {
                           bg_hover: button_visuals.bg_hover,
                           corner_radius: CornerRadius::same(25),
                           ..Default::default()
                        };
                        // A picture of a gear: the text alternative says which settings it opens.
                        let button = Button::image(icon)
                           .small()
                           .visuals(visuals)
                           .alt("Across bridge settings");
                        let res = ui.add(button).on_hover_cursor(CursorIcon::PointingHand);

                        if res.clicked() {
                           self.open_settings();
                        }
                     });
                  });

                  ui.add_space(5.0);

                  let inner_frame = theme.frame2;

                  let owner = ctx.current_wallet_info().address;
                  let cost_wei = self.quote_cache.cost_wei.wei();
                  let value = self.quote_cache.amount_value.clone();
                  let balance = ctx.get_currency_balance(from_chain, owner, &self.currency);

                  let max_amount = if balance.wei() > cost_wei {
                     NumericValue::format_wei(balance.wei() - cost_wei, self.currency.decimals())
                  } else {
                     NumericValue::default()
                  };

                  inner_frame.show(ui, |ui| {
                     ui.set_width(ui_width);

                     self.amount_field.show(
                        AmountFieldParams::new(
                           theme,
                           icons.clone(),
                           &self.currency,
                           owner,
                           self.currency.chain_id(),
                        )
                        .balance(balance)
                        .max_amount(max_amount)
                        .value(value)
                        .label("Amount")
                        .show_slider(true),
                        ui,
                     );
                  });

                  // Recipient
                  recipient_field(
                     ctx,
                     theme,
                     icons.clone(),
                     recipient_selection,
                     contacts_ui,
                     false,
                     send_chain,
                     self.to_chain.chain,
                     ui,
                  );
                  // The picker may have just changed it.
                  let recipient = recipient_selection.get_recipient();

                  let size = vec2(ui.available_width() * 0.83, 25.0);

                  // From Chain
                  inner_frame.show(ui, |ui| {
                     ui.set_width(ui_width);

                     ui.allocate_ui(size, |ui| {
                        ui.vertical_centered(|ui| {
                           ui.horizontal(|ui| {
                              let ignore_chains = [BSC, ETH_SEPOLIA];

                              // From Chain
                              self.from_chain.show(ctx, &ignore_chains, theme, icons.clone(), ui);

                              ui.add_space(5.0);

                              let icon =
                                 Lucide::ArrowRight.size(20.0).color(theme.colors.text).image();
                              let arrow = ui.add(icon);

                              // Both pickers are named for their direction ("From chain",
                              // "Destination chain"), so the arrow between them is decoration: it
                              // carries no words of its own, and none of its asset's name either.
                              ui.ctx().accesskit_node_builder(arrow.id, |node| {
                                 node.clear_label();
                                 node.clear_description();
                              });

                              ui.add_space(5.0);

                              // To Chain
                              self.to_chain.show(ctx, &ignore_chains, theme, icons.clone(), ui);
                           });
                        });
                     });
                  });

                  self.refresh_quote_cache(ctx);
                  let network_fee_text = format!(
                     "Network fee about ${}",
                     self.quote_cache.cost_usd.abbreviated()
                  );
                  let bridge_fee_text = format!(
                     "Bridge fee about ${}",
                     self.quote_cache.bridge_fee.abbreviated()
                  );
                  let total = self.quote_cache.total_fee.abbreviated().to_string();
                  let total_text = format!("Total about ${total}");

                  // The card is a column of figures a reader lands on one at a time, so a total
                  // that moved is said as a sentence, and only when the printed figure changes.
                  self.say_total(&total);

                  inner_frame.show(ui, |ui| {
                     ui.spacing_mut().item_spacing = vec2(0.0, theme.spacing.xs);

                     ui.label(RichText::new(network_fee_text).size(theme.typography.small));

                     ui.label(RichText::new(bridge_fee_text).size(theme.typography.small));

                     ui.label(RichText::new(total_text).size(theme.typography.small));

                     if self.requesting {
                        let spinner = ui.add(Spinner::new().size(20.0));
                        // A spinner is a picture with no words: it says what is being fetched.
                        spinner.widget_info(|| {
                           WidgetInfo::labeled(
                              Role::ProgressIndicator,
                              ui.is_enabled(),
                              "Loading the bridge fee",
                           )
                        });
                     }

                     // Estimated time to fill
                     let fill_time = self
                        .api_res_cache
                        .get(&(
                           self.from_chain.chain.id(),
                           self.to_chain.chain.id(),
                        ))
                        .map(|c| c.res.suggested_fees.estimated_fill_time_sec);
                     if let Some(fill_time) = fill_time {
                        ui.label(
                           RichText::new(format!(
                              "Estimated fill time: {} seconds",
                              fill_time
                           ))
                           .size(theme.typography.normal),
                        );
                     }
                  });

                  ui.add_space(10.0);

                  // Read before the address field is moved out of `recipient`.
                  let recipient_chain = recipient.chain;

                  self.bridge_button(
                     ctx,
                     theme,
                     depositor,
                     recipient.evm_address,
                     recipient_chain,
                     recipient_name_lapsed,
                     recipient_guard,
                     ui,
                  );
               });
            });
         });
      });
   }

   /// Announce why Bridge is blocked, once, and only when the reason changes.
   ///
   /// The sentence is drawn above the button either way; hearing it as well is what tells a reader
   /// who never left the amount field that the button they were heading for is not going to work,
   /// and what to fix.
   fn say_blocked(&mut self, reason: Option<&str>) {
      if let Some(text) = blocked_announcement(self.blocked.as_deref(), reason) {
         self.notice = Some(text);
      }

      self.blocked = reason.map(str::to_string);
   }

   /// Say the total once, when the figure the card prints changes.
   ///
   /// The card is a column of numbers a reader lands on one at a time, so the sentence says which
   /// one moved. Nothing is said while the fee is being fetched: the figure on screen is about to
   /// be replaced, and announcing it would be announcing a stale number.
   fn say_total(&mut self, total: &str) {
      if self.requesting || self.last_total.as_deref() == Some(total) {
         return;
      }

      self.last_total = Some(total.to_string());
      self.notice = Some(format!("Bridge fee: total about ${total}."));
   }

   fn bridge_button(
      &mut self,
      ctx: &mut ZeusContext,
      theme: &Theme,
      depositor: Address,
      recipient: String,
      recipient_chain: Option<u64>,
      recipient_name_lapsed: bool,
      recipient_guard: Option<EnsRecipientGuard>,
      ui: &mut Ui,
   ) {
      let sending_tx = self.sending_tx;
      let valid_recipient = self.valid_recipient(&recipient);
      let valid_amount = self.valid_amount();
      let has_balance = self.sufficient_balance(ctx, depositor);
      let has_entered_amount = !self.amount_field.amount.is_empty();

      // A chain-specific recipient lands on the bridge's *destination* chain, so it has to agree
      // with `to_chain`. This window owns that selector, so unlike a send it can offer the fix
      // instead of only refusing.
      let wrong_chain = recipient_chain.filter(|chain| *chain != self.to_chain.chain.id());

      let valid_inputs = valid_amount
         && valid_recipient
         && has_balance
         && wrong_chain.is_none()
         && !recipient_name_lapsed
         && !sending_tx;

      let mut blocked = None;

      if !valid_recipient {
         blocked = Some("Recipient address is not valid".to_string());
      }

      if !valid_amount {
         blocked = Some("Amount is not valid".to_string());
      }

      if !has_entered_amount {
         blocked = Some("Enter Amount".to_string());
      }

      if !has_balance {
         blocked = Some(format!(
            "Insufficient {} Balance",
            self.currency.symbol()
         ));
      }

      if recipient_name_lapsed {
         blocked = Some("ENS name expired".to_string());
      }

      // Last, so it wins: the recipient was resolved for another chain.
      if let Some(chain) = wrong_chain {
         blocked = Some(match ChainId::new(chain) {
            Ok(chain) => format!("Bridge is off: recipient is on {}", chain.name()),
            Err(_) => "Unsupported chain".to_string(),
         });
      }

      // Said once, then drawn directly above the button: a disabled button takes no focus, so a
      // reason that lived in its label could never be reached.
      self.say_blocked(blocked.as_deref());

      if let Some(reason) = &blocked {
         blocked_reason_line(ui, theme, reason);
      }

      let visuals = theme.button_visuals();
      let text = RichText::new("Bridge").size(theme.typography.large);
      let button = Button::new(text)
         .min_size(vec2(ui.available_width() * 0.8, 45.0))
         .visuals(visuals);

      let response = ui.add_enabled(valid_inputs, button);

      // The button keeps the name of what it does whatever is blocking it.
      response.widget_info(|| WidgetInfo::labeled(Role::Button, valid_inputs, "Bridge"));

      if response.clicked() {
         self.sending_tx = true;

         match self.send_transaction(ctx, recipient, recipient_guard) {
            Ok(_) => {}
            Err(e) => {
               self.sending_tx = false;
               crate::runtime::rt().spawn_blocking(move || {
                  SHARED_GUI.write(|gui| {
                     gui.open_msg_window(format!("Error while sending transaction: {}", e));
                     gui.request_repaint();
                  });
               });
            }
         }
      }

      // The bridge can fix this itself: point the destination at the recipient's chain. The quote
      // cache is refreshed every frame, so setting the selector is all that is needed.
      if let Some(chain) = wrong_chain
         && let Ok(chain) = ChainId::new(chain)
      {
         ui.add_space(6.0);

         let text = RichText::new(format!("Set destination to {}", chain.name()))
            .size(theme.typography.normal);
         let button = Button::new(text).visuals(visuals);

         if ui.add(button).clicked() {
            self.to_chain.chain = chain;
         }
      }
   }

   fn sufficient_balance(&self, ctx: &mut ZeusContext, depositor: Address) -> bool {
      let balance = ctx.get_eth_balance(self.from_chain.chain.id(), depositor);
      let amount = self.amount_field.amount_wei;
      balance.wei() >= amount
   }

   fn quote_key(&self, ctx: &ZeusContext) -> QuoteKey {
      let from_chain = self.from_chain.chain.id();
      let to_chain = self.to_chain.chain.id();
      let priority_fee =
         ctx.priority_fee.get(from_chain).map(|fee| fee.wei()).unwrap_or(U256::ZERO);
      let base_fee = ctx.get_base_fee(from_chain).map(|fee| fee.next).unwrap_or(0);
      let price = ctx.get_currency_price(&self.currency);
      let api_updated = if self.settings.use_api {
         self
            .api_res_cache
            .get(&(from_chain, to_chain))
            .and_then(|cache| cache.last_updated)
      } else {
         None
      };

      QuoteKey {
         from_chain,
         to_chain,
         amount_wei: self.amount_field.amount_wei,
         decimals: self.currency.decimals(),
         priority_fee,
         base_fee,
         price_bits: price.f64().to_bits(),
         api_updated,
         use_api: self.settings.use_api,
         fee_to_pay_bits: self.settings.fee_to_pay.to_bits(),
      }
   }

   fn refresh_quote_cache(&mut self, ctx: &mut ZeusContext) {
      let key = self.quote_key(ctx);
      if key == self.quote_cache.key {
         return;
      }

      let (cost_wei, cost_usd) = self.cost(ctx);
      let amount = self.amount_field.amount.parse().unwrap_or(0.0);
      let amount_value = self.value(ctx, amount);
      let bridge_fee = self.bridge_fee(ctx);
      let total_fee = NumericValue::from_f64(cost_usd.f64() + bridge_fee.f64());

      self.quote_cache = QuoteCache {
         key,
         cost_wei,
         cost_usd,
         bridge_fee,
         amount_value,
         total_fee,
      };
   }

   /// Estimated cost of the transaction
   ///
   /// Returns (cost_wei, cost_usd)
   fn cost(&self, ctx: &mut ZeusContext) -> (NumericValue, NumericValue) {
      let chain = self.from_chain.chain;
      let gas_used: u64 = 70_000;
      let fee = ctx.priority_fee.get(chain.id()).map(|fee| fee.wei()).unwrap_or(U256::ZERO);

      estimate_tx_cost(ctx, chain.id(), gas_used, fee)
   }

   /// Input amount - Minimum amount
   fn bridge_fee(&self, ctx: &mut ZeusContext) -> NumericValue {
      let input_amount = NumericValue::parse_to_wei(
         &self.amount_field.amount,
         self.currency.decimals(),
      );
      if input_amount.is_zero() {
         return NumericValue::default();
      }

      let minimum_amount = self.minimum_amount();
      if minimum_amount.is_zero() {
         return NumericValue::default();
      }

      let amount = input_amount.f64() - minimum_amount.f64();
      self.value(ctx, amount)
   }

   /// Calculate the minimum amount to receive
   fn minimum_amount(&self) -> NumericValue {
      let scale = U256::from(10).pow(U256::from(self.currency.decimals()));
      let input_amount = self.amount_field.amount_wei;
      let input_amount = NumericValue::format_wei(input_amount, self.currency.decimals());

      let cache = self.api_res_cache.get(&(
         self.from_chain.chain.id(),
         self.to_chain.chain.id(),
      ));

      if let Some(cache) = cache {
         let fee_pct = cache.res.suggested_fees.total_relay_fee.pct.clone();
         let fee_pct = U256::from_str(&fee_pct).unwrap_or_default();
         let fee_amount = (input_amount.wei() * fee_pct) / scale;
         let amount_after_fee = input_amount.wei() - fee_amount;

         NumericValue::format_wei(amount_after_fee, self.currency.decimals())
      } else if !self.settings.use_api {
         let fee = self.settings.fee_to_pay;
         input_amount.calc_slippage(fee, self.currency.decimals())
      } else {
         NumericValue::default()
      }
   }

   /// Currency value
   fn value(&self, ctx: &mut ZeusContext, amount: f64) -> NumericValue {
      if amount == 0.0 {
         return NumericValue::default();
      }

      let price = ctx.get_currency_price(&self.currency);
      NumericValue::value(amount, price.f64())
   }

   fn valid_recipient(&self, recipient: &str) -> bool {
      let recipient = Address::from_str(recipient).unwrap_or(Address::ZERO);
      recipient != Address::ZERO
   }

   fn valid_amount(&self) -> bool {
      let amount = self.amount_field.amount.parse().unwrap_or(0.0);
      amount > 0.0
   }

   fn valid_inputs(&self, ctx: &mut ZeusContext, depositor: Address, recipient: &str) -> bool {
      self.valid_recipient(recipient)
         && self.valid_amount()
         && self.sufficient_balance(ctx, depositor)
   }

   fn should_get_suggested_fees(
      &mut self,
      ctx: &mut ZeusContext,
      depositor: Address,
      recipient: &str,
   ) -> bool {
      if self.requesting {
         return false;
      }

      if !self.valid_inputs(ctx, depositor, recipient) {
         return false;
      }

      let chain_path = (
         self.from_chain.chain.id(),
         self.to_chain.chain.id(),
      );

      let now = Instant::now();

      // Check cache
      match self.api_res_cache.get(&chain_path) {
         None => {
            // No cache exists, check rate limit
            if let Some(last_time) = self.last_request_time {
               let elapsed = now.duration_since(last_time).as_secs();
               if elapsed < TIME_BETWEEN_EACH_REQUEST {
                  return false;
               }
            }
            self.requesting = true;
            return true;
         }
         Some(cache) => {
            // Check if chain path changed
            if cache.res.origin_chain != self.from_chain.chain.id()
               || cache.res.destination_chain != self.to_chain.chain.id()
            {
               self.requesting = true;
               return true;
            }

            // Check cache expiration
            if let Some(last_updated) = cache.last_updated {
               let elapsed = last_updated.elapsed().as_secs();
               if elapsed <= CACHE_EXPIRE {
                  return false; // Cache is valid, no need to request
               }
               // Cache expired, check rate limit
               if let Some(last_time) = self.last_request_time {
                  let elapsed_since_last = now.duration_since(last_time).as_secs();
                  if elapsed_since_last < TIME_BETWEEN_EACH_REQUEST {
                     return false;
                  }
               }
               self.requesting = true;
               return true;
            } else {
               self.requesting = true;
               return true;
            }
         }
      }
   }

   fn api_notice_window(&mut self, theme: &Theme, ui: &mut Ui) {
      let mut open = true;
      let title = RichText::new("Across API").size(theme.typography.heading);
      let frame = theme.window_frame.fill(theme.frame1.fill);

      Modal::new("across_api_notice", &mut open)
         .backdrop_order(Order::Middle)
         .content_order(Order::Foreground)
         .heading(title)
         .header_separator(false)
         .center_header(true)
         .closable(false)
         .frame(frame)
         .show(ui.ctx(), |ui| {
            ui.set_width(450.0);
            ui.spacing_mut().item_spacing.y = theme.spacing.md;
            ui.spacing_mut().button_padding = theme.button_padding;

            let content_width = ui.available_width();
            ui.vertical(|ui| {
               ui.set_width(content_width);
               for line in ACROSS_API_NOTICE {
                  let text = RichText::new(line).size(theme.typography.normal);
                  ui.add(Label::new(text, None).wrap().fill_width(true).interactive(false));
               }
            });

            ui.vertical_centered(|ui| {
               let text = RichText::new("OK").size(theme.typography.normal);
               let ok_button = Button::new(text).min_size(vec2(content_width * 0.9, 45.0));
               if ui.add(ok_button).clicked() {
                  self.dismiss_api_notice();
               }
            });

            // Escape gives the answer OK gives: the notice is read, and it never comes back.
            // `closable(false)` keeps the backdrop from dismissing it, so the key is read here.
            if escape_belongs_here(ui) {
               self.dismiss_api_notice();
            }
         });
   }

   /// Mark the first-run API notice as read, and keep that across restarts.
   fn dismiss_api_notice(&mut self) {
      self.settings.api_notice_shown = true;
      let settings = self.settings.clone();
      crate::runtime::rt().spawn_blocking(move || {
         if let Err(e) = save_settings(settings) {
            tracing::error!("Error saving settings: {:?}", e);
         }
      });
   }

   fn settings_window(&mut self, theme: &Theme, ui: &mut Ui) {
      let mut open = self.settings_open;
      let mut escape = false;

      Modal::new("Across Settings", &mut open)
         .backdrop_order(Order::Middle)
         .content_order(Order::Foreground)
         .closable(false)
         .show(ui.ctx(), |ui| {
            ui.set_width(350.0);
            ui.set_height(150.0);
            ui.spacing_mut().item_spacing = vec2(0.0, theme.spacing.xs);
            ui.spacing_mut().button_padding = theme.button_padding;

            let visuals = theme.text_edit_visuals();
            let size = vec2(ui.available_width() * 0.9, 45.0);

            ui.allocate_ui(size, |ui| {
               ui.horizontal_centered(|ui| {
                  let caption = ui.label(RichText::new("API URL").size(theme.typography.normal));
                  ui.ctx().accesskit_node_builder(caption.id, |node| node.set_hidden());
                  ui.add_space(10.0);

                  let field = SecureTextEdit::singleline(&mut self.settings.api_url)
                     .font(FontId::proportional(theme.typography.small))
                     .margin(Margin::same(5))
                     .desired_width(ui.available_width())
                     .visuals(visuals)
                     .show(ui);

                  // A URL can carry a provider key, so its text never enters the accessibility
                  // tree: the host names the field and the value is cleared before the tree is
                  // built.
                  let host = api_host(&self.settings.api_url);
                  let response =
                     field.response.accessible_name(format!("Across API URL at {host}"));
                  ui.ctx().accesskit_node_builder(response.id, |node| {
                     node.set_description(ACROSS_API_URL_TIP);
                     node.clear_value();
                  });
               });
            });

            ui.allocate_ui(size, |ui| {
               ui.horizontal_centered(|ui| {
                  let caption = ui.label(RichText::new("Use API").size(theme.typography.normal));
                  ui.ctx().accesskit_node_builder(caption.id, |node| node.set_hidden());
                  ui.add_space(10.0);

                  let checkbox = ui.add(Checkbox::without_text(&mut self.settings.use_api));

                  // The box draws no words, so it is named for what it turns on or off. The flag
                  // is read after the widget ran, so a click frame reports the new state.
                  checkbox.widget_info(|| {
                     WidgetInfo::selected(
                        Role::CheckBox,
                        ui.is_enabled(),
                        self.settings.use_api,
                        "Use API",
                     )
                  });
               });
            });

            if !self.settings.use_api {
               ui.allocate_ui(size, |ui| {
                  ui.horizontal_centered(|ui| {
                     ui.label(
                        RichText::new("Fee to pay, in percent").size(theme.typography.normal),
                     );
                     ui.add_space(10.0);
                     let slider = ui.add(
                        Slider::new(&mut self.settings.fee_to_pay, 0.01..=1.0)
                           .width(ui.spacing().slider_width),
                     );

                     // The slider says what its number counts, and the number it currently sets
                     // sits in the description behind the name.
                     ui.ctx().accesskit_node_builder(slider.id, |node| {
                        node.set_label("Fee to pay, in percent");
                        node.set_description(format!(
                           "Now {:.2} percent",
                           self.settings.fee_to_pay
                        ));
                     });
                  });
               });
            }

            let text = RichText::new("Save").size(theme.typography.large);
            let button = Button::new(text)
               .visuals(theme.button_visuals())
               .min_size(vec2(ui.available_width() * 0.3, 15.0));

            let res = ui.vertical_centered(|ui| ui.add(button).clicked());

            if res.inner {
               let settings = self.settings.clone();
               self.close_settings();
               crate::runtime::rt().spawn_blocking(move || match save_settings(settings) {
                  Ok(_) => {
                     // The dialog is gone before the write finishes, so the sentence waits on
                     // the page's channel for the next frame.
                     SHARED_GUI.write(|gui| {
                        gui.across_bridge.notice = Some("Across settings saved.".to_string());
                     });
                  }
                  Err(e) => {
                     tracing::error!("Error saving settings: {:?}", e);
                  }
               });
            }

            // Escape is this dialog's own way out: `closable(false)` keeps the backdrop from
            // dismissing it, so the key is read here and answered as leaving without saving.
            escape = escape_belongs_here(ui);
         });

      if escape {
         self.close_settings();
      }
   }

   fn _sync_balance(&mut self, ctx: ZeusCtx, depositor: Address) {
      let chain = self.from_chain.chain.id();
      let ctx_clone = ctx.clone();
      self.balance_syncing = true;
      crate::runtime::rt().spawn(async move {
         let manager = ctx_clone.balance_manager();
         match manager
            .update_eth_balance(ctx_clone.clone(), chain, vec![depositor], false)
            .await
         {
            Ok(_) => {}
            Err(e) => {
               tracing::error!("Failed to update ETH balance: {}", e);
            }
         }
         SHARED_GUI.write(|gui| {
            gui.across_bridge.balance_syncing = false;
         });
      });
   }

   fn get_suggested_fees(&mut self, ctx: &mut ZeusContext, depositor: Address, recipient: &str) {
      if !self.settings.use_api {
         return;
      }

      if !self.should_get_suggested_fees(ctx, depositor, recipient) {
         return;
      }

      let from_chain = self.from_chain.chain;
      let to_chain = self.to_chain.chain;
      let input_token = ERC20Token::wrapped_native_token(from_chain.id());
      let output_token = ERC20Token::wrapped_native_token(to_chain.id());
      let amount = NumericValue::parse_to_wei(
         &self.amount_field.amount,
         self.currency.decimals(),
      );

      request_suggested_fees(
         from_chain.id(),
         to_chain.id(),
         input_token.address,
         output_token.address,
         amount.wei(),
      );
      tracing::info!("Requested suggested fees");
   }

   fn send_transaction(
      &mut self,
      ctx: &mut ZeusContext,
      recipient: String,
      recipient_guard: Option<EnsRecipientGuard>,
   ) -> Result<(), anyhow::Error> {
      let cache_opt = self
         .api_res_cache
         .get(&(
            self.from_chain.chain.id(),
            self.to_chain.chain.id(),
         ))
         .cloned();

      let from_chain = self.from_chain.chain;
      let to_chain = self.to_chain.chain;

      // Despite we are bridging from native to native, we still need to use the wrapped token in the call
      let input_token = ERC20Token::wrapped_native_token(from_chain.id());
      let output_token = ERC20Token::wrapped_native_token(to_chain.id());
      let input_amount = NumericValue::parse_to_wei(
         &self.amount_field.amount,
         self.currency.decimals(),
      );

      let output_amount = self.minimum_amount();

      if output_amount.is_zero() {
         return Err(anyhow!("Output amount is zero"));
      }

      let signer = ctx.get_current_wallet().key;
      let depositor = signer.address();
      let recipient = Address::from_str(&recipient)?;

      // add a five minute deadline, because the fill deadline from the api is very high
      let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
      let deadline: u32 = (now.as_secs() + FILL_WAIT_SECS) as u32;

      let (relayer, timestamp, exclusivity_deadline) = if self.settings.use_api {
         match cache_opt {
            Some(cache) => (
               cache.res.suggested_fees.exclusive_relayer,
               u32::from_str(&cache.res.suggested_fees.timestamp)?,
               cache.res.suggested_fees.exclusivity_deadline,
            ),
            None => {
               return Err(anyhow!(
                  "Failed to get suggested fees, you may need to check the settings in case you changed them"
               ));
            }
         }
      } else {
         let timestamp = now.as_secs() as u32 - 60;
         (Address::ZERO, timestamp, 0)
      };

      let deposit_args = DepositV3Args {
         depositor,
         recipient,
         input_token: input_token.address,
         output_token: output_token.address,
         input_amount: input_amount.wei(),
         output_amount: output_amount.wei(),
         destination_chain_id: to_chain.id(),
         exclusive_relayer: relayer,
         quote_timestamp: timestamp,
         fill_deadline: deadline,
         exclusivity_deadline,
         message: Bytes::default(),
      };

      let call_data = encode_deposit_v3(deposit_args.clone());
      let transact_to = address_book::across_spoke_pool_v2(from_chain.id())?;

      crate::runtime::rt().spawn(async move {
         let ctx = SHARED_GUI.write(|gui| {
            // The window announces whatever it is opened with, so it names the step the work
            // is on instead of promising magic.
            gui.loading_window.open("Preparing the deposit…");
            gui.request_repaint();
            gui.ctx.clone()
         });

         match across_bridge(
            ctx,
            AgentEnv::user(),
            from_chain,
            to_chain,
            deadline,
            depositor,
            recipient,
            transact_to,
            call_data,
            input_amount,
            recipient_guard,
         )
         .await
         {
            Ok(_) => {
               SHARED_GUI.write(|gui| {
                  gui.across_bridge.sending_tx = false;
                  gui.across_bridge.amount_field.reset();
                  gui.request_repaint();
               });
            }
            Err(e) => {
               SHARED_GUI.write(|gui| {
                  gui.across_bridge.sending_tx = false;
                  gui.across_bridge.amount_field.reset();
                  gui.notification.reset();
                  gui.loading_window.reset();
                  // The message window is silent on its own; this raises its words on the
                  // channel every other prompt is heard through.
                  gui.open_msg_window(format!("Transaction Error: {}", e));
                  gui.request_repaint();
               });
            }
         }
      });
      Ok(())
   }

   /// The Across API the page would call, as the agent port reads it.
   ///
   /// A URL can carry a provider key, so only its host ever leaves this module.
   pub(crate) fn agent_api_url(&self) -> &str {
      &self.settings.api_url
   }

   /// Whether the page asks the Across API for a fee, as the agent port reads it.
   pub(crate) fn agent_use_api(&self) -> bool {
      self.settings.use_api
   }

   /// The cut the page takes when it is not asking the API, as the agent port reads it.
   pub(crate) fn agent_fee_to_pay(&self) -> f64 {
      self.settings.fee_to_pay
   }

   /// The endpoint the page ships with, so a reader can tell a chosen one from the stock one.
   pub(crate) fn agent_default_api_url() -> String {
      Settings::default().api_url
   }

   /// Seal the page's settings document, with one patch applied, to its file.
   ///
   /// Called by the settings screen before the page is touched, so a write that cannot be made leaves the
   /// dialog and the agent's answer agreeing that nothing changed. The document is read here rather than
   /// handed in, because it is the page's own value — including anything the dialog is holding — that the
   /// file has to match.
   pub(crate) fn save_agent_settings(
      api_url: Option<String>,
      use_api: Option<bool>,
   ) -> Result<(), anyhow::Error> {
      let mut next = SHARED_GUI.read(|gui| gui.across_bridge.settings.clone());

      if let Some(url) = api_url {
         next.api_url = url;
      }

      if let Some(use_api) = use_api {
         next.use_api = use_api;
      }

      save_settings(next)
   }

   /// Keep the page in step with the document that was just written.
   ///
   /// Only the fields the patch named are taken: this is a write through the page's own setters, and the
   /// rest of its state — a quote in flight, a notice already shown — is not the file's to replace.
   pub(crate) fn commit_agent_settings(
      &mut self,
      api_url: Option<String>,
      use_api: Option<bool>,
   ) -> Applied {
      let mut changed = Vec::new();

      if let Some(url) = api_url {
         self.settings.api_url = url;
         changed.push("api_url");
      }

      if let Some(use_api) = use_api {
         self.settings.use_api = use_api;
         changed.push("use_api");
      }

      Applied { changed }
   }
}

#[cfg(test)]
impl AcrossBridge {
   /// Whether the first-run API notice has been marked as read.
   pub(crate) fn api_notice_shown_for_test(&self) -> bool {
      self.settings.api_notice_shown
   }

   /// Put the first-run notice back in (or out of) the page's way. The file that normally
   /// remembers this belongs to the machine the tests run on, so a test cannot read it.
   pub(crate) fn set_api_notice_shown_for_test(&mut self, shown: bool) {
      self.settings.api_notice_shown = shown;
   }

   /// Open the settings dialog the way the gear does, over a page whose notice is already read.
   pub(crate) fn open_settings_for_test(&mut self) {
      self.settings.api_notice_shown = true;
      self.settings_open = true;
   }

   /// Point the dialog at an API and turn it on or off, whatever this machine has saved.
   pub(crate) fn set_api_for_test(&mut self, api_url: &str, use_api: bool) {
      self.settings.api_url = api_url.to_string();
      self.settings.use_api = use_api;
   }

   /// The values the dialog would save, for a test that checks a way out leaves them alone.
   pub(crate) fn settings_for_test(&self) -> (String, bool, f64) {
      (
         self.settings.api_url.clone(),
         self.settings.use_api,
         self.settings.fee_to_pay,
      )
   }

   /// Stand a quote up without the network: the three figures the fee card prints, keyed to
   /// the form as it stands so the next draw keeps them instead of recomputing over them.
   pub(crate) fn seed_quote_for_test(
      &mut self,
      ctx: &ZeusContext,
      cost_usd: NumericValue,
      bridge_fee: NumericValue,
      total_fee: NumericValue,
   ) {
      let key = self.quote_key(ctx);

      self.quote_cache = QuoteCache {
         key,
         cost_usd,
         bridge_fee,
         total_fee,
         ..self.quote_cache.clone()
      };
   }
}

fn request_suggested_fees(
   from_chain: u64,
   to_chain: u64,
   input_token: Address,
   output_token: Address,
   amount: U256,
) {
   crate::runtime::rt().spawn(async move {
      let res = match get_suggested_fees(
         input_token,
         output_token,
         from_chain,
         to_chain,
         amount,
      )
      .await
      {
         Ok(res) => res,
         Err(e) => {
            tracing::error!("Failed to get suggested fees: {:?}", e);
            SHARED_GUI.write(|gui| {
               gui.across_bridge.requesting = false;
               gui.across_bridge.last_request_time = Some(Instant::now());
               // The card keeps drawing zero and the button stays enabled, so a request that
               // failed is only knowable by being told.
               gui.announce("Could not fetch the bridge fee.");
            });
            return;
         }
      };

      SHARED_GUI.write(|gui| {
         gui.across_bridge.api_res_cache.insert(
            (from_chain, to_chain),
            ApiResCache {
               res,
               last_updated: Some(Instant::now()),
            },
         );
         gui.across_bridge.requesting = false;
         gui.across_bridge.last_request_time = Some(Instant::now())
      });
   });
}

/// Whether the Escape pressed this frame belongs to this dialog.
///
/// A surface drawn over the bridge — the first-run notice over its settings, the message window
/// over both — keeps the first claim on the key: only a dialog with nothing above it closes on
/// it. The comparison is by layer order, because the top layer id egui reports names the window
/// stack and never a modal content drawn on the foreground order.
fn escape_belongs_here(ui: &Ui) -> bool {
   if !ui.input(|input| input.key_pressed(Key::Escape)) {
      return false;
   }

   let layer = ui.layer_id();

   ui.ctx().memory(|memory| {
      !memory
         .areas()
         .visible_layer_ids()
         .into_iter()
         .any(|other| other.order > layer.order)
   })
}

/// The host of the Across API URL — what the settings dialog may say instead of a URL that can
/// carry a provider key.
///
/// The host is the part between `://` and the first `/` or `?`, so a key in the path never
/// reaches the accessibility tree. A string without those parts falls back to a plain
/// description.
fn api_host(url: &str) -> &str {
   let Some((_, rest)) = url.split_once("://") else {
      return "the configured endpoint";
   };

   match rest.split(['/', '?']).next() {
      Some(host) if !host.is_empty() => host,
      _ => "the configured endpoint",
   }
}

/// Shown when the destination-chain recipient cannot be screened: Zeus refuses the
/// bridge rather than send funds it cannot vouch for.
const RECIPIENT_UNVERIFIABLE_MSG: &str = "Zeus could not check the recipient on the destination chain, so the bridge was not sent. Check that network's RPC in Settings and try again.";

pub(crate) async fn across_bridge(
   ctx: ZeusCtx,
   env: AgentEnv,
   chain: ChainId,
   dest_chain: ChainId,
   deadline: u32,
   from: Address,
   recipient: Address,
   interact_to: Address,
   call_data: Bytes,
   input_amount: NumericValue,
   recipient_guard: Option<EnsRecipientGuard>,
) -> Result<TransactionRich, anyhow::Error> {
   // Across protocol is very fast on filling the orders
   // So we get the latest block from the destination chain now so we dont miss it and the progress window stucks
   let from_block = Arc::new(Mutex::new(None));

   let ctx_clone = ctx.clone();
   let from_block_clone = from_block.clone();
   crate::runtime::rt().spawn(async move {
      if ctx_clone.client_available(dest_chain.id()) {
         let z_client = ctx_clone.get_client_manager();
         let block = z_client
            .request(dest_chain.id(), |client| async move {
               client.get_block_number().await.map_err(|e| anyhow!("{:?}", e))
            })
            .await;

         if let Ok(block) = block {
            let mut guard = from_block_clone.lock().await;
            *guard = Some(block);
         }
      }
   });

   let rich = send_bridge_deposit(
      ctx.clone(),
      env,
      chain,
      dest_chain,
      from,
      recipient,
      interact_to,
      call_data,
      input_amount,
      recipient_guard,
   )
   .await?;

   // Update the sender's balance
   let ctx_clone = ctx.clone();
   crate::runtime::rt().spawn(async move {
      let manager = ctx_clone.balance_manager();
      match manager
         .update_eth_balance(ctx_clone.clone(), chain.id(), vec![from], true)
         .await
      {
         Ok(_) => {}
         Err(e) => {
            tracing::error!("Failed to update ETH balance: {}", e);
         }
      }

      ctx_clone.update_public_data(chain.id(), from);
   });

   // The deposit is out and the wait that follows it is the long one, so the window says what
   // it is waiting for. Nothing cancels the poll, and the sentence says so.
   SHARED_GUI.write(|gui| {
      gui.loading_window.open(format!(
         "Deposit submitted. Waiting for the funds on the {} chain, up to {} minutes. This cannot be cancelled.",
         dest_chain.name(),
         FILL_WAIT_SECS / 60
      ));
      gui.request_repaint();
   });

   let filled = wait_for_fill(
      ctx.clone(),
      dest_chain,
      recipient,
      from_block,
      deadline,
   )
   .await;

   // The window that said "waiting for the funds" is closed whichever way the wait ended: it is the
   // last thing this flow opened, and nothing after it resets the spinner.
   SHARED_GUI.write(|gui| {
      gui.loading_window.reset();
      gui.request_repaint();
   });

   filled?;

   // update the recipients balance if needed
   let exists = ctx.wallet_exists(recipient);
   crate::runtime::rt().spawn(async move {
      let manager = ctx.balance_manager();

      if exists {
         match manager
            .update_eth_balance(
               ctx.clone(),
               dest_chain.id(),
               vec![recipient],
               true,
            )
            .await
         {
            Ok(_) => {}
            Err(e) => {
               tracing::error!("Failed to update ETH balance: {}", e);
            }
         }

         ctx.update_public_data(dest_chain.id(), recipient);
      }
   });

   Ok(rich)
}

/// One bridge deposit: the destination screen, the simulation, and the broadcast.
///
/// Split from the flow above because the wait that follows it is the page's progress, not the deposit: an
/// agent's call has to be answerable while the money is still crossing, and the funds are on their way
/// whether or not this process watches for them land.
pub(crate) async fn send_bridge_deposit(
   ctx: ZeusCtx,
   env: AgentEnv,
   chain: ChainId,
   dest_chain: ChainId,
   from: Address,
   recipient: Address,
   interact_to: Address,
   call_data: Bytes,
   input_amount: NumericValue,
   recipient_guard: Option<EnsRecipientGuard>,
) -> Result<TransactionRich, anyhow::Error> {
   // First thing first: a bridge recipient lives on the destination chain, so the
   // screen must read that chain. A recipient Zeus cannot check is refused outright —
   // sending unscreened would make this guard depend on which RPCs happen to be up.
   let client = ctx.get_client(dest_chain.id()).await.map_err(|e| {
      tracing::error!(
         "Could not open a client for the destination chain: {:?}",
         e
      );
      anyhow!(RECIPIENT_UNVERIFIABLE_MSG)
   })?;

   let recipient_account =
      read_recipient_account(&client, dest_chain.id(), recipient).await.map_err(|e| {
         tracing::error!(
            "Failed to read the destination-chain recipient: {:?}",
            e
         );
         anyhow!(RECIPIENT_UNVERIFIABLE_MSG)
      })?;

   refuse_contract_recipient(recipient, recipient_account)?;

   let mev_protect = false;
   let source_is_zeus = true;
   let auth_list = Vec::new();
   let value = input_amount.wei();

   // This flow builds its own deposit calldata to the SpokePool it names: the only asset the
   // signer can lose is the wrapped native token, and the only allowance the deposit can spend is
   // that token's, to the pool.
   let input_token = ERC20Token::wrapped_native_token(chain.id());
   let watch = DiffWatch::exact([input_token.address]).with_approvals([ApprovalCandidate {
      kind: ApprovalKind::Erc20,
      token: input_token.address,
      spender: interact_to,
   }]);

   let simulated = simulate_for_analysis(
      ctx.clone(),
      chain,
      from,
      interact_to,
      call_data.clone(),
      value,
      Vec::new(),
      Some(watch),
   )
   .await?;

   let mut params = None;

   for log in &simulated.logs {
      if let Ok(p) = BridgeParams::from_log(ctx.clone(), chain.id(), log).await {
         params = Some(p);
         break;
      }
   }

   let Some(params) = params else {
      return Err(anyhow!("Failed to decode funds deposited log"));
   };

   let mut tx_analysis = TransactionAnalysis::new(
      ctx.clone(),
      chain.id(),
      from,
      interact_to,
      Some(true),
      call_data.clone(),
      value,
      simulated.logs,
      simulated.gas_used,
      simulated.balance_before,
      simulated.balance_after,
      auth_list.clone(),
   )
   .await?;
   tx_analysis.set_block_number(simulated.block_number);
   if let Some((balance, approval)) = simulated.diffs {
      tx_analysis.set_diffs(balance, approval);
   }
   // The destination promise is what the deposit's own log says will arrive there; the source chain can
   // only be simulated, so this is the bridge's measured value rather than a public balance delta.
   tx_analysis.set_measured_out(params.received.clone());
   tx_analysis.set_main_event(DecodedEvent::Bridge(params.clone()));

   let (_, rich) = send_transaction(
      ctx.clone(),
      source_is_zeus,
      SendTxRequest::new(chain, from, interact_to)
         .call_data(call_data)
         .value(value)
         .authorization_list(auth_list)
         .analysis(tx_analysis),
      SendTxOptions {
         mev_protect,
         priority: env.priority,
         ens_recipient: recipient_guard,
         authority: env.authority,
         promise: Some(TxPromise::Bridge {
            input: Amount::new(
               params.input_currency.clone(),
               input_amount.clone(),
            ),
            output: params.output_currency.clone(),
            expected_out: params.amount.clone(),
            // The relay fee is part of the bargain, not a loss, and the review excludes it by name.
            fee: bridge_fee(&params),
         }),
         ..Default::default()
      },
   )
   .await?;

   Ok(rich)
}

/// The bridge's own cut, stated only when one unit can hold both legs of the deposit.
///
/// `amount` is the deposit's input amount and `received` its output amount, so their difference is a
/// fee only when the two legs are the same asset at the same scale — the route this flow builds, which
/// deposits the chain's wrapped native on both sides. On a route the flow never builds the difference
/// would be a quantity in neither currency, and the review would then either refuse a legitimate bridge
/// or let the fee ceiling compare against a number that is not the promise.
fn bridge_fee(params: &BridgeParams) -> Option<NumericValue> {
   let one_unit = params.input_currency.symbol() == params.output_currency.symbol()
      && params.input_currency.decimals() == params.output_currency.decimals();

   if !one_unit {
      return None;
   }

   params
      .amount
      .wei()
      .checked_sub(params.received.wei())
      .filter(|fee| !fee.is_zero())
      .map(|fee| NumericValue::format_wei(fee, params.output_currency.decimals()))
}

async fn wait_for_fill(
   ctx: ZeusCtx,
   dest_chain: ChainId,
   recipient: Address,
   from_block: Arc<Mutex<Option<u64>>>,
   deadline: u32,
) -> Result<(), anyhow::Error> {
   let time_passed = Instant::now();
   let mut block = None;

   while time_passed.elapsed().as_secs() < BLOCK_TIMEOUT {
      let guard = from_block.lock().await;
      block = *guard;
      if block.is_some() {
         break;
      }
      tokio::time::sleep(Duration::from_millis(10)).await;
   }

   let Some(from_block) = block else {
      return Ok(());
   };
   let mut sleep_ms = dest_chain.block_time_millis();
   if dest_chain.is_arbitrum() || dest_chain.is_robinhood() {
      // set sleep time to 1 second so we don't spam the rpc
      sleep_ms = 1000;
   }

   let now = std::time::Instant::now();
   let mut funds_received = false;

   let target = address_book::across_spoke_pool_v2(dest_chain.id())?;
   let filter = Filter::new()
      .from_block(BlockNumberOrTag::Number(from_block))
      .address(vec![target])
      .event(filled_relay_signature());

   let z_client = ctx.get_client_manager();

   // Wait for the order to be filled at the destination chain
   while now.elapsed().as_secs() < deadline as u64 {
      let logs = z_client
         .request_with(
            dest_chain.id(),
            filter.clone(),
            |client, filter| async move {
               client.get_logs(&filter).await.map_err(|e| anyhow!("{:?}", e))
            },
         )
         .await?;

      for log in logs {
         if let Ok(decoded) = decode_filled_relay_log(log.data())
            && decoded.recipient == recipient
         {
            funds_received = true;
            break;
         }
      }

      if funds_received {
         break;
      }

      tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
   }

   // I dont expect this to happen
   if funds_received {
      Ok(())
   } else {
      let err = format!(
         "The deadline passed before the funds arrived on the {} chain. \
          Your deposit should be refunded shortly.",
         dest_chain.name(),
      );
      Err(anyhow!(err))
   }
}

#[derive(Debug, Default, Clone)]
pub struct ClientResponse {
   /// The Origin Chain used for the request
   pub origin_chain: u64,
   /// The Destination Chain used for the request
   pub destination_chain: u64,
   /// The input token used for the request
   pub input_token: Address,
   /// The output token used for the request
   pub output_token: Address,
   /// The amount used for the request
   pub amount: U256,
   /// The suggested fees for the request
   pub suggested_fees: SuggestedFeesResponse,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct FeeDetail {
   pub pct: String,   // Percentage as a string (e.g., "78930919924823")
   pub total: String, // Total fee in wei as a string (e.g., "78930919924823")
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Limits {
   #[serde(rename = "minDeposit")]
   pub min_deposit: String,
   #[serde(rename = "maxDeposit")]
   pub max_deposit: String,
   #[serde(rename = "maxDepositInstant")]
   pub max_deposit_instant: String,
   #[serde(rename = "maxDepositShortDelay")]
   pub max_deposit_short_delay: String,
   #[serde(rename = "recommendedDepositInstant")]
   pub recommended_deposit_instant: String,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct SuggestedFeesResponse {
   #[serde(rename = "estimatedFillTimeSec")]
   pub estimated_fill_time_sec: u32,
   #[serde(rename = "capitalFeePct")]
   pub capital_fee_pct: String,
   #[serde(rename = "capitalFeeTotal")]
   pub capital_fee_total: String,
   #[serde(rename = "relayGasFeePct")]
   pub relay_gas_fee_pct: String,
   #[serde(rename = "relayGasFeeTotal")]
   pub relay_gas_fee_total: String,
   #[serde(rename = "relayFeePct")]
   pub relay_fee_pct: String,
   #[serde(rename = "relayFeeTotal")]
   pub relay_fee_total: String,
   #[serde(rename = "lpFeePct")]
   pub lp_fee_pct: String,
   pub timestamp: String,
   #[serde(rename = "isAmountTooLow")]
   pub is_amount_too_low: bool,
   #[serde(rename = "quoteBlock")]
   pub quote_block: String,
   #[serde(rename = "exclusiveRelayer")]
   pub exclusive_relayer: Address,
   #[serde(rename = "exclusivityDeadline")]
   pub exclusivity_deadline: u32,
   #[serde(rename = "spokePoolAddress")]
   pub spoke_pool_address: Address,
   #[serde(rename = "destinationSpokePoolAddress")]
   pub destination_spoke_pool_address: Address,
   #[serde(rename = "totalRelayFee")]
   pub total_relay_fee: FeeDetail,
   #[serde(rename = "relayerCapitalFee")]
   pub relayer_capital_fee: FeeDetail,
   #[serde(rename = "relayerGasFee")]
   pub relayer_gas_fee: FeeDetail,
   #[serde(rename = "lpFee")]
   pub lp_fee: FeeDetail,
   pub limits: Limits,
   #[serde(rename = "fillDeadline")]
   pub fill_deadline: String,
}

/// Across's own refusal, as its fee endpoint states it.
///
/// The endpoint answers a bridge it will not price with a 4xx and this body —
/// `{"type":"AcrossApiError","code":"AMOUNT_TOO_LOW","message":"…"}` — instead of the fee shape. Reading
/// the status is therefore part of parsing: without it the refusal is deserialised as a fee quote and
/// the user is told a field is missing, which says nothing about the amount or the route.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcrossApiError {
   pub code: String,
   pub message: String,
}

/// The bridge's refusal, as a type a caller can tell from a transport failure.
///
/// A flow that only sees an `anyhow` cannot know whether the bridge declined the request or the request
/// never arrived, and the two are graded differently: one is the caller's to fix, the other is not.
#[derive(Debug, Clone)]
pub struct BridgeRefused(pub AcrossApiError);

impl std::fmt::Display for BridgeRefused {
   fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
      write!(
         f,
         "Across refused this bridge: {} — {}",
         self.0.code, self.0.message
      )
   }
}

impl std::error::Error for BridgeRefused {}

pub async fn get_suggested_fees(
   input_token: Address,
   output_token: Address,
   origin_chain_id: u64,
   destination_chain_id: u64,
   amount: U256,
) -> Result<ClientResponse, anyhow::Error> {
   let client = Client::new();
   let url = ZeusUrl::AcrossSuggestedFees.base();

   let params = [
      ("inputToken", input_token.to_string()),
      ("outputToken", output_token.to_string()),
      ("originChainId", origin_chain_id.to_string()),
      (
         "destinationChainId",
         destination_chain_id.to_string(),
      ),
      ("amount", amount.to_string()),
   ];

   let raw = client.get(url).query(&params).send().await?.text().await?;

   // The refusal is typed rather than formatted into the message: the code is what a caller can act on —
   // too low an amount, a route the bridge has not enabled — and the message is its own sentence about it.
   let raw_response = match serde_json::from_str::<AcrossApiError>(&raw) {
      Ok(refusal) => return Err(BridgeRefused(refusal).into()),
      Err(_) => raw,
   };

   let response = serde_json::from_str::<SuggestedFeesResponse>(&raw_response)?;

   let res = ClientResponse {
      origin_chain: origin_chain_id,
      destination_chain: destination_chain_id,
      input_token,
      output_token,
      amount,
      suggested_fees: response,
   };

   Ok(res)
}

#[cfg(test)]
mod tests {
   use super::*;
   use zeus_eth::alloy_primitives::address;

   /// The screen reads the destination chain before any deposit is built: a contract
   /// recipient is refused outright. The refusal happens before the origin chain or the
   /// deadline are ever read, so a cross-chain shape (Optimism → Ethereum) is enough.
   /// Live chain; deleting the screen call makes this proceed into deposit simulation
   /// instead of returning the refusal.
   #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
   #[ignore = "live chain: needs a working RPC and this machine's data/ profile — see tests/mod.rs"]
   async fn a_bridge_to_a_contract_recipient_is_refused() {
      use crate::tests::test_ctx;

      let ctx = test_ctx(1);
      let usdc = address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");

      let err = across_bridge(
         ctx,
         AgentEnv::user(),
         ChainId::from(10u64),
         ChainId::from(1u64),
         0, // deadline: unused — the screen refuses before any deposit is built
         Address::from([9u8; 20]),
         usdc,
         Address::ZERO,
         Bytes::default(),
         NumericValue::parse_to_wei("0.001", 18),
         None,
      )
      .await
      .expect_err("a contract recipient must be refused");

      assert_eq!(
         err.to_string(),
         crate::core::tx::send::FUNDS_TO_CONTRACT_MSG
      );
   }
}

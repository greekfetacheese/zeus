//! The grant editor: the switches that decide what an agent may do.
//!
//! The catalog is the list of switches, not a copy of it: a capability that exists is drawn here,
//! with the tier it carries and the sentence it needs, and one that does not is absent from both.
//! Every switch is the grant, so the page writes the grant and nothing else.
//!
//! Two screens share this editor because they are the same kind of thing -- a list of switches --
//! and differ only in what they apply to: one wallet's row, or the app as a whole. The tiers that
//! only read, or change state without moving value, sit under the switch that owns the wallet. The
//! tiers that move value are hard to undo, so they sit behind their own disclosure, under the one
//! sentence that says what turning them on means.

use super::CONTROL;
use crate::core::WalletInfo;
use crate::core::agent::{
   AgentProfile, CAPABILITIES, Capability, CapabilityScope, CapabilityVerb, MAX_PRICE_IMPACT_BPS,
   MAX_TRANSFER_SHORTFALL_BPS, NftRef, NftScope, ProfileMode, RiskTier, TokenRef, TokenScope,
   capability,
};
use crate::gui::ui::common::{describe, q_mark};
use egui::{Align, CollapsingHeader, FontId, Layout, Response, RichText, Sense, Ui, vec2};
use egui_elements::{Button, Checkbox, ComboBox, Label, Radio, SecureTextEdit, Theme};
use std::collections::HashMap;
use std::str::FromStr;
use zeus_eth::alloy_primitives::Address;
use zeus_eth::types::ChainId;

/// The width of the column the Tokens and NFTs names sit in, so the two rows' answers line up.
const SCOPE_LABEL_WIDTH: f32 = 72.0;

/// The height of one of those rows, and of a switch's cell: tall enough for a tick box and its
/// label, which is the tallest thing either holds.
const ROW_HEIGHT: f32 = 26.0;

/// The narrowest a switch's cell may get before two of them stop fitting their words.
const MIN_SWITCH_CELL: f32 = 150.0;

/// The width of the "Add token" / "Add collection" button beside an address field.
///
/// One number for both, so the two forms' fields end at the same x and the two buttons start at it.
const ADD_BUTTON: f32 = 130.0;

/// The three answers a scope can have, in the order the control offers them.
///
/// Each names what it belongs to — "None" alone beside "Every token" would be the same word for two
/// different questions — and the third is the one that reveals a list.
const TOKEN_MODES: [&str; 3] = ["No token", "Every token", "Only these tokens"];

/// The same three answers for the other scope, said about NFTs.
const NFT_MODES: [&str; 3] = ["No NFT", "Every NFT", "Only these collections"];

/// What the token question asks.
const TOKENS_TIP: &str = "What may leave this wallet: no token at all, every token it holds, or only \
   the ones on the list below.";

/// What the NFT question asks, and why the list is the whole protection.
const NFTS_TIP: &str = "What may leave this wallet: no NFT at all, every NFT it holds, or only the \
   collections on the list below. No price bounds an NFT, so that list is the only thing between it \
   and an agent.";

/// What the price-impact ceiling is for, in one sentence a reader can act on.
const PRICE_IMPACT_TIP: &str = "How much of a price impact the agent should tolerate in a swap. \
Keep in mind this is different from slippage, for example if the agent tries to trade on a pool with low liquidity and the price impact is higher than this setting then the swap is refused. The worst price the swap's own calldata will accept may also not sit further than this below the quote.";

/// What the shortfall ceiling is for.
const TRANSFER_FEE_TAX_TIP: &str =
   "How much of a transfer/fee tax the agent should tolerate in a transaction.
This applies to the following actions: Send, Shield/Unshield and Bridge, including a bridge's own fee.";

/// What the two moving sections hold, in words rather than tier numbers.
const MOVE_TIP: &str = "Sending and trading move money out of this wallet.";

/// What the read section is: the four things an agent can learn about this wallet without changing it.
const WALLET_READ_TIP: &str = "Reading asks the chain about this wallet: what it holds, what it has \
    done, what it has approved, and who the addresses belong to. Nothing here changes anything, so \
    every switch in this section can be on at once.";

/// What the write section is, and the one guarantee it does not give.
const WALLET_WRITE_TIP: &str = "Writing changes this wallet's own state without moving anything out \
    of it: which tokens and NFTs its portfolio lists, whether an approval is revoked, and whether its \
    delegation is handed back to its own key. None of these can send funds or trade them.";

/// What the wallet dialog's one-press grant gives, in the words the chip says it in.
const ALL_WALLET_TIP: &str = "Every permission this wallet has, and every token and every NFT may \
    leave it. It is the grant a harness that is meant to do everything needs; turning it off takes \
    all of them away again.";

/// What the Settings screen's one-press grant gives.
const ALL_SCREENS_TIP: &str = "Every app-wide permission: everything this agent may read and change \
    in Zeus itself. Turning it off takes all of them away again.";

/// A capability the user asked for once, waiting for the second press.
///
/// Tier 3 is the tier that moves value and is hard to undo, so it is the one that states its
/// consequence and takes a second action: the first press flips nothing and raises this.
struct Pending {
   name: String,
   address: Option<Address>,
}

/// What one pass of the editor did: whether the grant changed, and the sentence to announce.
#[derive(Default)]
pub struct Edited {
   pub changed: bool,
   pub notice: Option<String>,
}

/// The grant editor's own state: the pending grant, and the fields a new allowlist entry is typed
/// into, per wallet.
#[derive(Default)]
pub struct ProfileEditor {
   pending: Option<Pending>,
   token_chain: HashMap<Address, u64>,
   token_input: HashMap<Address, String>,
   nft_chain: HashMap<Address, u64>,
   nft_input: HashMap<Address, String>,
}

impl ProfileEditor {
   pub fn reset(&mut self) {
      self.pending = None;
      self.token_chain.clear();
      self.token_input.clear();
      self.nft_chain.clear();
      self.nft_input.clear();
   }

   /// The order the agent acts in, which belongs to no one wallet and so sits above the table.
   ///
   /// Ask-before-every-action and the two ceilings are properties of the agent, not of a wallet, so
   /// they are drawn on the Wallets screen; the per-wallet switches are one wallet's dialog.
   pub fn mode_and_limits(
      &mut self,
      profile: &mut AgentProfile,
      theme: &Theme,
      ui: &mut Ui,
   ) -> Edited {
      let mut edited = Edited::default();

      if self.mode(profile, theme, ui) {
         edited.changed = true;
      }

      if self.guards(profile, theme, ui) {
         edited.changed = true;
      }

      edited
   }

   /// One wallet's whole grant, which is what its dialog holds.
   pub fn wallet(
      &mut self,
      profile: &mut AgentProfile,
      wallet: &WalletInfo,
      theme: &Theme,
      ui: &mut Ui,
   ) -> Edited {
      let mut edited = Edited::default();

      if let Some(sentence) = self.pending_block(profile, theme, ui) {
         edited.notice = Some(sentence);
         edited.changed = true;
      }

      if self.wallet_block(profile, wallet, theme, ui) {
         edited.changed = true;
      }

      edited
   }

   /// The Settings screen: one switch per screen and verb, grouped by screen, with the reason a
   /// consequential one reads the way it does printed under it.
   pub fn screens(&mut self, profile: &mut AgentProfile, theme: &Theme, ui: &mut Ui) -> Edited {
      let mut edited = Edited::default();

      let normal = theme.typography.normal;

      let intro = "What this agent may read and change in the app itself. These are not tied to a wallet, \
          so a write here is a write for every wallet.";
      let text = RichText::new(intro).size(normal);
      let label = Label::text(text).wrap();
      ui.add(label);

      ui.add_space(theme.spacing.sm);

      // One press for every switch under it: a harness that is meant to work in the app itself would
      // otherwise need both verbs on each of the sixteen screens by hand.
      let mut all = all_screens(profile);

      let (row, chip) = switch_row(ui, theme, ALL_SCREENS_TIP, |ui| {
         ui.add(Checkbox::new(
            &mut all,
            RichText::new("All permissions").size(theme.typography.normal),
         ))
      });

      ui.ctx().accesskit_node_builder(row.id, |node| {
         node.set_description(ALL_SCREENS_TIP);
      });

      ui.ctx().accesskit_node_builder(chip.id, |node| {
         node.set_label("What all permissions means");
      });

      if row.changed() {
         if all {
            for cap in CAPABILITIES.iter().filter(|entry| entry.scope == CapabilityScope::Global) {
               apply(profile, cap.name, None, true);
            }
         } else {
            profile.screens.clear();
         }

         edited.changed = true;
      }

      if let Some(sentence) = self.pending_block(profile, theme, ui) {
         edited.notice = Some(sentence);
         edited.changed = true;
      }

      let mut family = "";

      for cap in CAPABILITIES.iter().filter(|entry| entry.scope == CapabilityScope::Global) {
         let next = cap.name.split('.').nth(1).unwrap_or(cap.name);

         if next != family {
            family = next;

            ui.add_space(theme.spacing.md);
            ui.label(RichText::new(words(family)).size(theme.typography.large));
         }

         let granted =
            profile.screens.get(cap.name).is_some_and(|grant| grant.is_granted(cap.verb()));

         let mut on = granted;

         let text = switch_name(cap);

         // One line per switch, and the sentence behind it on the chip beside it: a paragraph under
         // every warning pushed the rest of the section off the bottom of the window, and the two
         // switches a screen owns ended up further apart than the sections themselves.
         let (response, chip) = switch_row(
            ui,
            theme,
            capability_sentence(cap.name, cap.tier),
            |ui| {
               ui.add(Checkbox::new(
                  &mut on,
                  RichText::new(&text).size(theme.typography.normal),
               ))
            },
         );

         // The name says which capability a switch grants; the tier says how far it reaches.
         describe(
            ui,
            &response,
            format!("{text} · tier {}", cap.tier.level()),
         );

         ui.ctx().accesskit_node_builder(chip.id, |node| {
            node.set_label(format!("What {text} may do"));
         });

         if response.changed() && self.toggle(profile, cap.name, None, on) {
            edited.changed = true;
         }
      }

      edited
   }

   /// How the agent acts: on its grant, or asking Zeus's own confirmation window every time.
   fn mode(&mut self, profile: &mut AgentProfile, theme: &Theme, ui: &mut Ui) -> bool {
      let mut confirm_each = profile.mode == ProfileMode::ConfirmEach;

      let sentence = "When on — and it is on for a new agent — a granted action opens Zeus's own \
         confirmation window instead of running on its own.";

      // The sentence rides on the chip beside the switch, not on a line under it: this row sits at the
      // top of the Wallets screen, and the paragraph was the first thing a reader had to get past.
      let (row, chip) = switch_row(ui, theme, sentence, |ui| {
         ui.add(Checkbox::new(
            &mut confirm_each,
            RichText::new("Ask before every action").size(theme.typography.normal),
         ))
      });

      ui.ctx().accesskit_node_builder(row.id, |node| {
         node.set_description(sentence);
      });

      ui.ctx().accesskit_node_builder(chip.id, |node| {
         node.set_label("What asking before every action means");
      });

      if !row.changed() {
         return false;
      }

      profile.mode = match confirm_each {
         true => ProfileMode::ConfirmEach,
         false => ProfileMode::Authorized,
      };

      true
   }

   /// The two ceilings an autonomous action is held to, in percent.
   ///
   /// A swap's price impact is measured against the quote the agent was shown; everything else is
   /// measured as how much of what it promised actually arrives. Both only bound an agent that acts on
   /// its grant -- one that asks before every action is reviewed by the person answering it -- so they
   /// sit behind their own disclosure rather than at the top of the screen.
   fn guards(&mut self, profile: &mut AgentProfile, theme: &Theme, ui: &mut Ui) -> bool {
      use super::percent_slider;

      let mut changed = false;

      ui.add_space(theme.spacing.sm);

      CollapsingHeader::new(RichText::new("Slippage Settings").size(theme.typography.large))
         .id_salt("agent_limits")
         .show(ui, |ui| {
            let text = "These apply when the agent acts without asking you first.";
            let label = Label::text(RichText::new(text).size(theme.typography.normal)).wrap();
            ui.add(label);

            ui.add_space(theme.spacing.sm);

            changed |= percent_slider(
               ui,
               theme,
               "Max price impact",
               PRICE_IMPACT_TIP,
               &mut profile.max_price_impact_bps,
               MAX_PRICE_IMPACT_BPS,
            );

            ui.add_space(theme.spacing.xs);

            changed |= percent_slider(
               ui,
               theme,
               "Max transfer/fee tax",
               TRANSFER_FEE_TAX_TIP,
               &mut profile.max_transfer_shortfall_bps,
               MAX_TRANSFER_SHORTFALL_BPS,
            );
         });

      if changed {
         profile.clamp();
      }

      changed
   }

   /// The tier-3 warning, and the two buttons that answer it.
   fn pending_block(
      &mut self,
      profile: &mut AgentProfile,
      theme: &Theme,
      ui: &mut Ui,
   ) -> Option<String> {
      let (name, address) = {
         let pending = self.pending.as_ref()?;
         (pending.name.clone(), pending.address)
      };

      ui.add_space(theme.spacing.sm);

      let sentence = format!(
         "{} is a tier 3 grant: it changes what this wallet cannot take back on its own. Press Grant it \
          to allow it.",
         grant_name(&name)
      );

      let text = RichText::new(sentence).size(theme.typography.normal);
      let label = Label::text(text).wrap();
      ui.add(label);

      let mut notice = None;

      ui.horizontal(|ui| {
         let grant = Button::new(RichText::new("Grant it").size(theme.typography.normal))
            .min_size(vec2(140.0, CONTROL))
            .label_align(Align::Center);

         if ui.add(grant).clicked() {
            apply(profile, &name, address, true);
            notice = Some(format!("Granted {}.", grant_name(&name)));
         }

         let cancel = Button::new(RichText::new("Cancel").size(theme.typography.normal))
            .min_size(vec2(140.0, CONTROL))
            .label_align(Align::Center);

         if ui.add(cancel).clicked() {
            notice = Some("Left ungranted.".to_owned());
         }
      });

      if notice.is_some() {
         self.pending = None;
      }

      notice
   }

   /// One wallet's slice: its kill switch, what it may read, what it may do, and what may leave it.
   fn wallet_block(
      &mut self,
      profile: &mut AgentProfile,
      wallet: &WalletInfo,
      theme: &Theme,
      ui: &mut Ui,
   ) -> bool {
      let address = wallet.address;
      let mut changed = false;

      let enabled = profile.wallets.get(&address).is_some_and(|grant| grant.enabled);

      {
         // One pitch for the whole dialog: a switch and its question mark are one line, and two
         // switches are further apart than a switch and its own chip. The old pair — xl below every
         // switch, xs beside it — read as a paragraph of checkboxes rather than as a list.
         ui.spacing_mut().item_spacing = vec2(theme.spacing.sm, theme.spacing.xs);

         let mut allow = enabled;
         let mut all = all_wallet(profile, address);

         let sentence = "Off means every switch below is ignored for this wallet.";

         // The master switch says what it turns off on its own chip, like every switch under it: a
         // paragraph under it was the one caption left on this dialog, and the row it cost pushed the
         // first section down the body.
         //
         // The one-press grant rides on the master switch's own line rather than under it: both answer
         // the same question about the same wallet, so a reader compares them instead of reading down
         // to a second line.
         let (allow_row, all_row) = ui
            .horizontal(|ui| {
               ui.spacing_mut().item_spacing.x = theme.spacing.xs;

               let allow_row = switch_in_row(
                  ui,
                  theme,
                  "Allow this wallet",
                  "What allowing this wallet means",
                  sentence,
                  &mut allow,
               );

               ui.add_space(theme.spacing.lg);

               let all_row = switch_in_row(
                  ui,
                  theme,
                  "All permissions",
                  "What all permissions means",
                  ALL_WALLET_TIP,
                  &mut all,
               );

               (allow_row, all_row)
            })
            .inner;

         if allow_row.changed() {
            let grant = profile.wallets.entry(address).or_default();
            grant.enabled = allow;
            changed = true;
         }

         if all_row.changed() {
            let grant = profile.wallets.entry(address).or_default();

            if all {
               grant.enabled = true;
               grant.caps = wallet_caps().collect();
               grant.tokens = TokenScope::All;
               grant.nfts = NftScope::All;
            } else {
               grant.caps.clear();
               grant.tokens = TokenScope::None;
               grant.nfts = NftScope::None;
            }

            changed = true;
         }

         ui.add_enabled_ui(enabled, |ui| {
            if self.capabilities(
               profile,
               address,
               &[RiskTier::Read],
               "Read permissions",
               WALLET_READ_TIP,
               theme,
               ui,
            ) {
               changed = true;
            }

            if self.capabilities(
               profile,
               address,
               &[RiskTier::Low],
               "Write permissions",
               WALLET_WRITE_TIP,
               theme,
               ui,
            ) {
               changed = true;
            }

            // The tiers that move value are behind their own disclosure, under the one sentence
            // that says what turning one on means.
            let mut risky = false;

            CollapsingHeader::new(RichText::new("Moving money").size(theme.typography.large))
               .id_salt(("agent_wallet_risky", address))
               .show(ui, |ui| {
                  // No sentence of its own: the disclosure's heading is what a reader presses, and
                  // "Out of this wallet" carries the chip that says what it means. A line of prose
                  // under a heading is the row this dialog had one too many of.
                  if self.capabilities(
                     profile,
                     address,
                     // Critical sits here rather than in a section of its own: a wallet capability
                     // at that tier moves value and is hard to undo, which is what this section
                     // holds, and the two-press warning is the switch's own chip.
                     &[RiskTier::Money, RiskTier::Critical],
                     "Out of this wallet",
                     MOVE_TIP,
                     theme,
                     ui,
                  ) {
                     risky = true;
                  }

                  if self.movable(profile, address, theme, ui) {
                     risky = true;
                  }
               });

            changed |= risky;
         });
      }

      changed
   }

   /// Every switch of these tiers on one wallet, two to a line.
   ///
   /// They were one per line while each carried its sentence under it, and a row of two would have had
   /// to fit two paragraphs. The sentence moved to the chip beside the switch, so what is left is a box
   /// and a word: a column of eight of those is a column of whitespace, and it is what made this dialog
   /// taller than the window it is drawn on.
   fn capabilities(
      &mut self,
      profile: &mut AgentProfile,
      address: Address,
      tiers: &[RiskTier],
      heading: &'static str,
      section_tip: &'static str,
      theme: &Theme,
      ui: &mut Ui,
   ) -> bool {
      let caps: Vec<&Capability> = CAPABILITIES
         .iter()
         .filter(|entry| entry.scope == CapabilityScope::Wallet && tiers.contains(&entry.tier))
         .collect();

      if caps.is_empty() {
         return false;
      }

      let mut changed = false;

      ui.add_space(theme.spacing.lg);

      // The section's meaning rides on its own heading rather than in a paragraph under it: a reader
      // who wants to know what the section covers asks its question mark, and the four lines that
      // paragraph cost the dialog stay empty. The row's own chip keeps the plain name, so a test —
      // and a reader — can tell the one that explains the section from the one that explains a switch.
      ui.horizontal(|ui| {
         ui.spacing_mut().item_spacing.x = theme.spacing.xs;

         ui.label(RichText::new(heading).size(theme.typography.large));

         let chip = q_mark(ui, theme, section_tip);

         // Named after the section it explains, not "What this means": a dialog of twenty chips with
         // one name is a list a reader has to walk to compare.
         ui.ctx().accesskit_node_builder(chip.id, |node| {
            node.set_label(format!("What {heading} covers"));
         });
      });

      ui.add_space(theme.spacing.xs);

      // Two columns of a fixed width. The switches were one per line while each carried its
      // sentence under it; with the sentence on a chip a line of two fits easily, and eight rows of
      // one are what made this dialog taller than the window it is drawn on.
      let column = ((ui.available_width() - theme.spacing.md) * 0.5).max(MIN_SWITCH_CELL);

      for pair in caps.chunks(2) {
         // Read before the row is drawn: the row borrows the profile to answer what each switch holds,
         // and the press it reports is applied after the row has been laid out.
         let granted = |cap: &Capability| {
            profile.wallets.get(&address).is_some_and(|grant| grant.caps.contains(cap.name))
         };

         let held = [granted(pair[0]), pair.get(1).copied().is_some_and(granted)];

         let pressed = ui
            .horizontal(|ui| {
               ui.spacing_mut().item_spacing.x = theme.spacing.md;

               let first = switch_cell(ui, theme, column, pair[0], held[0]);

               let second =
                  pair.get(1).and_then(|cap| switch_cell(ui, theme, column, cap, held[1]));

               [first, second]
            })
            .inner;

         for (name, on) in pressed.into_iter().flatten() {
            if self.toggle(profile, name, Some(address), on) {
               changed = true;
            }
         }
      }

      changed
   }

   /// What may leave the wallet: the token and NFT scopes, and their allowlists.
   ///
   /// The two are the same question with a different noun, so they are drawn the same way and by the
   /// same function: a name in one column, three answers in the next, and the list that the third
   /// answer needs under them. The answers used to be three radios strung together with the page's
   /// item spacing, so "Every token Only these tokens" read as one phrase and the pointer had no gap
   /// to aim the last one at.
   fn movable(
      &mut self,
      profile: &mut AgentProfile,
      address: Address,
      theme: &Theme,
      ui: &mut Ui,
   ) -> bool {
      let mut changed = false;

      // Its own heading, because the switches above it are permissions on the wallet and these are a
      // bound on what may leave it: without one the scope rows read as two more switches in the list.
      ui.add_space(theme.spacing.lg);

      // The list a scope reveals is indented to the answers' own x, so it reads as belonging to the
      // third answer rather than as a block of its own. egui's default 18 points lands between the
      // name and the answers, which is the one place a list cannot be mistaken for either.
      ui.spacing_mut().indent = SCOPE_LABEL_WIDTH + theme.spacing.md;

      ui.label(RichText::new("What may leave this wallet").size(theme.typography.large));

      ui.add_space(theme.spacing.xs);

      let tokens = profile
         .wallets
         .get(&address)
         .map(|grant| grant.tokens.clone())
         .unwrap_or_default();

      let choice = token_choice(&tokens);
      let mut picked = choice;

      scope_row(
         ui,
         theme,
         "Tokens",
         &mut picked,
         TOKEN_MODES,
         TOKENS_TIP,
      );

      if picked != choice {
         let grant = profile.wallets.entry(address).or_default();
         grant.tokens = from_token_choice(picked, &grant.tokens);
         changed = true;
      }

      if picked == 2 && self.token_allowlist(profile, address, theme, ui) {
         changed = true;
      }

      let nfts = profile
         .wallets
         .get(&address)
         .map(|grant| grant.nfts.clone())
         .unwrap_or_default();

      let choice = nft_choice(&nfts);
      let mut picked = choice;

      ui.add_space(theme.spacing.md);

      scope_row(
         ui,
         theme,
         "NFTs",
         &mut picked,
         NFT_MODES,
         NFTS_TIP,
      );

      if picked != choice {
         let grant = profile.wallets.entry(address).or_default();
         grant.nfts = from_nft_choice(picked, &grant.nfts);
         changed = true;
      }

      if picked == 2 && self.nft_allowlist(profile, address, theme, ui) {
         changed = true;
      }

      changed
   }

   /// The token allowlist: what is on it, and the row that adds to it.
   ///
   /// The list sits in an indent under the answers that revealed it, so a reader can see that it
   /// belongs to "Only these tokens" and not to the section as a whole. The add row is one line —
   /// chain, address, button — because two rows pushed the dialog past its ceiling before the list
   /// itself had anything in it.
   fn token_allowlist(
      &mut self,
      profile: &mut AgentProfile,
      address: Address,
      theme: &Theme,
      ui: &mut Ui,
   ) -> bool {
      let tokens = match profile.wallets.get(&address).map(|grant| grant.tokens.clone()) {
         Some(TokenScope::Allowlist { tokens }) => tokens,
         _ => Vec::new(),
      };

      ui.indent(("agent_token_list", address), |ui| {
         let mut changed = false;

         ui.spacing_mut().item_spacing.y = theme.spacing.xs;

         if tokens.is_empty() {
            let text = RichText::new("No token is allowed yet, so nothing may leave this wallet.")
               .size(theme.typography.small)
               .color(theme.colors.text_muted);

            ui.add(Label::text(text).wrap());
         }

         for token in &tokens {
            let mut remove = false;

            ui.horizontal(|ui| {
               let text = RichText::new(format!(
                  "{} on {}",
                  short(token.address),
                  chain_name(token.chain)
               ))
               .size(theme.typography.normal);

               ui.add(Label::text(text).wrap());

               // The button is the same distance from the right edge on every row, so a list of them
               // reads as a column instead of a ragged edge.
               ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                  let button = Button::new(RichText::new("Remove").size(theme.typography.normal))
                     .min_size(vec2(90.0, CONTROL))
                     .label_align(Align::Center);

                  remove = ui.add(button).clicked();
               });
            });

            if remove
               && let Some(grant) = profile.wallets.get_mut(&address)
               && let TokenScope::Allowlist { tokens } = &mut grant.tokens
            {
               tokens.retain(|entry| entry != token);
               changed = true;
            }
         }

         ui.add_space(theme.spacing.xs);

         let added = self.add_token_row(profile, address, theme, ui);

         changed || added
      })
      .inner
   }

   fn add_token_row(
      &mut self,
      profile: &mut AgentProfile,
      address: Address,
      theme: &Theme,
      ui: &mut Ui,
   ) -> bool {
      let mut chain = *self.token_chain.entry(address).or_insert_with(|| ChainId::Ethereum.id());
      let mut add = false;

      ui.horizontal(|ui| {
         ui.spacing_mut().item_spacing.x = theme.spacing.sm;

         chain_picker(ui, ("token_chain", address), &mut chain);

         let typed = self.token_input.entry(address).or_default();

         // The field takes what the picker and the button leave, so the row ends at the dialog's edge
         // instead of at a fixed 320 with a gap before the button.
         let width = (ui.available_width() - ADD_BUTTON - theme.spacing.sm).max(140.0);

         ui.add(
            SecureTextEdit::singleline(typed)
               .accessible_name("Token address")
               .hint_text("Token address")
               .font(FontId::proportional(theme.typography.normal))
               .desired_width(width)
               .min_size(vec2(width, CONTROL)),
         );

         let button = Button::new(RichText::new("Add token").size(theme.typography.normal))
            .min_size(vec2(ADD_BUTTON, CONTROL))
            .label_align(Align::Center);

         add = ui.add(button).clicked();
      });

      self.token_chain.insert(address, chain);

      if !add {
         return false;
      }

      let text = self.token_input.get(&address).cloned().unwrap_or_default();

      let Ok(token) = Address::from_str(text.trim()) else {
         return false;
      };

      let Some(grant) = profile.wallets.get_mut(&address) else {
         return false;
      };

      let TokenScope::Allowlist { tokens } = &mut grant.tokens else {
         return false;
      };

      tokens.push(TokenRef {
         chain,
         address: token,
      });

      self.token_input.insert(address, String::new());

      true
   }

   /// The NFT allowlist, which is the whole protection an NFT has: no price bounds it.
   fn nft_allowlist(
      &mut self,
      profile: &mut AgentProfile,
      address: Address,
      theme: &Theme,
      ui: &mut Ui,
   ) -> bool {
      let nfts = match profile.wallets.get(&address).map(|grant| grant.nfts.clone()) {
         Some(NftScope::Allowlist { nfts }) => nfts,
         _ => Vec::new(),
      };

      ui.indent(("agent_nft_list", address), |ui| {
         let mut changed = false;

         ui.spacing_mut().item_spacing.y = theme.spacing.xs;

         if nfts.is_empty() {
            let text =
               RichText::new("No collection is allowed yet, so no NFT may leave this wallet.")
                  .size(theme.typography.small)
                  .color(theme.colors.text_muted);

            ui.add(Label::text(text).wrap());
         }

         for nft in &nfts {
            let mut remove = false;

            ui.horizontal(|ui| {
               let text = RichText::new(format!(
                  "{} on {}",
                  short(nft.collection),
                  chain_name(nft.chain)
               ))
               .size(theme.typography.normal);

               ui.add(Label::text(text).wrap());

               ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                  let button = Button::new(RichText::new("Remove").size(theme.typography.normal))
                     .min_size(vec2(90.0, CONTROL))
                     .label_align(Align::Center);

                  remove = ui.add(button).clicked();
               });
            });

            if remove
               && let Some(grant) = profile.wallets.get_mut(&address)
               && let NftScope::Allowlist { nfts } = &mut grant.nfts
            {
               nfts.retain(|entry| entry != nft);
               changed = true;
            }
         }

         ui.add_space(theme.spacing.xs);

         let added = self.add_nft_row(profile, address, theme, ui);

         changed || added
      })
      .inner
   }

   fn add_nft_row(
      &mut self,
      profile: &mut AgentProfile,
      address: Address,
      theme: &Theme,
      ui: &mut Ui,
   ) -> bool {
      let mut chain = *self.nft_chain.entry(address).or_insert_with(|| ChainId::Ethereum.id());
      let mut add = false;

      ui.horizontal(|ui| {
         ui.spacing_mut().item_spacing.x = theme.spacing.sm;

         chain_picker(ui, ("nft_chain", address), &mut chain);

         let typed = self.nft_input.entry(address).or_default();

         let width = (ui.available_width() - ADD_BUTTON - theme.spacing.sm).max(140.0);

         ui.add(
            SecureTextEdit::singleline(typed)
               .accessible_name("Collection address")
               .hint_text("Collection address")
               .font(FontId::proportional(theme.typography.normal))
               .desired_width(width)
               .min_size(vec2(width, CONTROL)),
         );

         let button = Button::new(RichText::new("Add collection").size(theme.typography.normal))
            .min_size(vec2(ADD_BUTTON, CONTROL))
            .label_align(Align::Center);

         add = ui.add(button).clicked();
      });

      self.nft_chain.insert(address, chain);

      if !add {
         return false;
      }

      let text = self.nft_input.get(&address).cloned().unwrap_or_default();

      match Address::from_str(text.trim()) {
         Ok(collection) => {
            let Some(grant) = profile.wallets.get_mut(&address) else {
               return false;
            };

            let NftScope::Allowlist { nfts } = &mut grant.nfts else {
               return false;
            };

            nfts.push(NftRef {
               chain,
               collection,
               token_ids: None,
            });

            self.nft_input.insert(address, String::new());
            true
         }
         Err(_) => false,
      }
   }

   /// Switch one capability, honouring the second press a tier 3 grant needs.
   fn toggle(
      &mut self,
      profile: &mut AgentProfile,
      name: &str,
      address: Option<Address>,
      on: bool,
   ) -> bool {
      let critical = capability(name).is_some_and(|entry| entry.tier == RiskTier::Critical);

      if on && critical && !self.pending_matches(name, address) {
         self.pending = Some(Pending {
            name: name.to_owned(),
            address,
         });

         return false;
      }

      apply(profile, name, address, on);
      true
   }

   fn pending_matches(&self, name: &str, address: Option<Address>) -> bool {
      self
         .pending
         .as_ref()
         .is_some_and(|pending| pending.name == name && pending.address == address)
   }
}

/// Write one switch into the grant the profile holds.
fn apply(profile: &mut AgentProfile, name: &str, address: Option<Address>, on: bool) {
   match address {
      Some(address) => {
         let grant = profile.wallets.entry(address).or_default();

         if on {
            grant.enabled = true;
            grant.caps.insert(name.to_owned());
         } else {
            grant.caps.remove(name);
         }
      }
      None => {
         let Some(entry) = capability(name) else {
            return;
         };

         let mut grant = profile.screens.get(name).copied().unwrap_or_default();

         match entry.verb() {
            CapabilityVerb::Read => grant.read = on,
            CapabilityVerb::Write => grant.write = on,
         }

         profile.screens.insert(name.to_owned(), grant);
      }
   }
}

/// Every capability one wallet can hold, in the order the catalog lists them.
fn wallet_caps() -> impl Iterator<Item = String> {
   CAPABILITIES
      .iter()
      .filter(|entry| entry.scope == CapabilityScope::Wallet)
      .map(|entry| entry.name.to_owned())
}

/// Whether `address` holds every switch, with every token and every NFT allowed to leave it.
///
/// Read from the grant rather than stored: a wallet a user then narrows by hand shows the box unticked,
/// because what it says is what the grant is and not what was pressed last.
fn all_wallet(profile: &AgentProfile, address: Address) -> bool {
   let Some(grant) = profile.wallets.get(&address) else {
      return false;
   };

   grant.enabled
      && grant.tokens == TokenScope::All
      && grant.nfts == NftScope::All
      && wallet_caps().all(|name| grant.caps.contains(&name))
}

/// Whether every app-wide switch is on.
fn all_screens(profile: &AgentProfile) -> bool {
   CAPABILITIES
      .iter()
      .filter(|entry| entry.scope == CapabilityScope::Global)
      .all(|entry| {
         profile
            .screens
            .get(entry.name)
            .is_some_and(|grant| grant.is_granted(entry.verb()))
      })
}

/// The word on a Settings screen's switch: the screen, then the capability inside it.
///
/// The last segment of the capability's name, not its verb: `settings.wallets.derive` and
/// `settings.wallets.import` are both writes, and two switches that read the same grant two
/// different capabilities.
fn switch_name(cap: &Capability) -> String {
   let screen = cap.name.split('.').nth(1).unwrap_or(cap.name);
   let capability = cap.name.rsplit('.').next().unwrap_or(cap.name);

   format!("{} · {}", words(screen), capability)
}

fn token_choice(scope: &TokenScope) -> u8 {
   match scope {
      TokenScope::None => 0,
      TokenScope::All => 1,
      TokenScope::Allowlist { .. } => 2,
   }
}

fn from_token_choice(choice: u8, stored: &TokenScope) -> TokenScope {
   match choice {
      1 => TokenScope::All,
      2 => match stored {
         TokenScope::Allowlist { tokens } => TokenScope::Allowlist {
            tokens: tokens.clone(),
         },
         _ => TokenScope::Allowlist { tokens: Vec::new() },
      },
      _ => TokenScope::None,
   }
}

fn nft_choice(scope: &NftScope) -> u8 {
   match scope {
      NftScope::None => 0,
      NftScope::All => 1,
      NftScope::Allowlist { .. } => 2,
   }
}

fn from_nft_choice(choice: u8, stored: &NftScope) -> NftScope {
   match choice {
      1 => NftScope::All,
      2 => match stored {
         NftScope::Allowlist { nfts } => NftScope::Allowlist { nfts: nfts.clone() },
         _ => NftScope::Allowlist { nfts: Vec::new() },
      },
      _ => NftScope::None,
   }
}

/// A chain picker: the chains Zeus supports, by name.
fn chain_picker(ui: &mut Ui, salt: (&'static str, Address), chain: &mut u64) {
   let chain_name = chain_name(*chain);
   let text = RichText::new(chain_name);
   let label = Label::text(text)
      .interactive(true)
      .sense(Sense::click())
      .fill_width(true)
      .expand(Some(6.0));

   // Narrower than the address field it stands beside: a chain name is a word, and the field is
   // a 42-character address that has to stay readable in one piece.
   ComboBox::new(salt, label).width(150.0).show_ui(ui, |ui| {
      for supported in ChainId::supported_chains() {
         let text = RichText::new(supported.name());
         let label = Label::text(text)
            .interactive(true)
            .sense(Sense::click())
            .fill_width(true)
            .expand(Some(6.0));

         if ui.add(label).clicked() {
            *chain = supported.id();
         }
      }
   });
}

fn chain_name(chain: u64) -> String {
   match ChainId::new(chain) {
      Ok(chain) => chain.name().to_owned(),
      Err(_) => format!("chain {chain}"),
   }
}

/// One switch and the chip that says what it covers, drawn into the row that already holds them.
///
/// [`switch_row`] opens a row of its own for a single switch; this one is for the pair of master
/// switches that belong on one line, where a row each would read as two separate questions.
fn switch_in_row(
   ui: &mut Ui,
   theme: &Theme,
   text: &str,
   chip_name: &str,
   says: &'static str,
   on: &mut bool,
) -> Response {
   let row = ui.add(Checkbox::new(
      on,
      RichText::new(text).size(theme.typography.normal),
   ));

   let chip = q_mark(ui, theme, says);

   ui.ctx().accesskit_node_builder(row.id, |node| {
      node.set_description(says);
   });

   ui.ctx().accesskit_node_builder(chip.id, |node| {
      node.set_label(chip_name);
   });

   row
}

/// One switch and the question mark that says what it covers, on one line.
///
/// The chip is a direct child of a vertical `Ui` otherwise, and every direct child of a vertical `Ui`
/// gets a row of its own — which is what put it under the switch rather than beside it. The row is a
/// plain `ui.horizontal`, whose layout is already `left_to_right(Align::Center)`, so the two are laid
/// out and placed in the same pass: the flex row used elsewhere on this page measures in a sizing pass
/// and places on the next, which is one frame too many for a chip that has to sit on a switch's line.
fn switch_row(
   ui: &mut Ui,
   theme: &Theme,
   says: &'static str,
   switch: impl FnOnce(&mut Ui) -> Response,
) -> (Response, Response) {
   ui.horizontal(|ui| {
      ui.spacing_mut().item_spacing.x = theme.spacing.xs;

      let switch = switch(ui);
      let chip = q_mark(ui, theme, says);

      (switch, chip)
   })
   .inner
}

/// One question about what may leave the wallet, and its three answers on one line.
///
/// The name is a cell of a fixed width so both questions' answers start at the same x, and a chip
/// after the last answer says what the question covers — the answers are three short words, and the
/// difference between "every token" and "only these" is not something a word can carry on its own.
fn scope_row(
   ui: &mut Ui,
   theme: &Theme,
   name: &'static str,
   picked: &mut u8,
   answers: [&'static str; 3],
   says: &'static str,
) {
   ui.horizontal(|ui| {
      ui.spacing_mut().item_spacing.x = theme.spacing.md;

      super::cell(ui, vec2(SCOPE_LABEL_WIDTH, ROW_HEIGHT), |ui| {
         ui.add(Label::text(RichText::new(name).size(theme.typography.normal)).wrap());
      });

      for (index, answer) in answers.into_iter().enumerate() {
         ui.add(Radio::new(&mut *picked, index as u8, answer));
      }

      q_mark(ui, theme, says);
   });
}

/// One switch in a cell of `width`, answering the state it was moved to when it was pressed.
///
/// The cell is exact, not content-sized: two switches to a line only line up if both are told how
/// wide their slot is, and `allocate_ui` would give each the width of its own label.
fn switch_cell(
   ui: &mut Ui,
   theme: &Theme,
   width: f32,
   cap: &Capability,
   granted: bool,
) -> Option<(&'static str, bool)> {
   let mut on = granted;
   let text = grant_name(cap.name);
   let says = capability_sentence(cap.name, cap.tier);

   let (response, chip) = super::cell(ui, vec2(width, ROW_HEIGHT), |ui| {
      switch_row(ui, theme, says, |ui| {
         ui.add(Checkbox::new(
            &mut on,
            RichText::new(&text).size(theme.typography.normal),
         ))
      })
   });

   describe(
      ui,
      &response,
      format!("{text} · tier {}", cap.tier.level()),
   );

   // Named after what it explains, not "What this means": twenty chips with one name is a list a
   // reader has to walk to compare.
   ui.ctx().accesskit_node_builder(chip.id, |node| {
      node.set_label(format!("What {text} may do"));
   });

   response.changed().then_some((cap.name, on))
}

/// The word on a wallet's switch for a capability.
///
/// The verb is the section's, not the row's: a switch under "Read permissions" says `Private`, not
/// `Read private`, and one under "Write permissions" says "Notes merge". Only the two verbs that read
/// alike in a sentence are spelled out — a delegation is *removed*, so the switch that carries it says
/// so rather than claiming the agent may hand the wallet to someone.
fn grant_name(name: &str) -> String {
   match name {
      "wallet.write.delegate" => "Undelegate".to_owned(),
      "wallet.write.shield_to" => "Shield elsewhere".to_owned(),
      _ => words(name),
   }
}

/// The sentence a capability states: the warning it carries when it has one, and what the switch
/// covers when it does not.
///
/// Undelegate is the one Low-tier switch that changes the chain rather than what Zeus shows, so it
/// says so instead of borrowing the tier's sentence — a chip that called an EIP-7702 change "what
/// Zeus shows for this wallet" would be describing something the agent cannot do.
fn capability_sentence(name: &str, tier: RiskTier) -> &'static str {
   if name == "wallet.write.swap" {
      return "Trades this wallet's tokens on Uniswap. When the token's Permit2 allowance is too low, \
              the first swap also sends an unlimited approval to Permit2, Uniswap's canonical \
              allowance contract; the allowance alone cannot move the tokens, a transfer still has to \
              be authorised.";
   }

   if name == "wallet.write.delegate" {
      return "Removes this wallet's EIP-7702 delegation, handing the account back to its own key. \
              An agent can never delegate it to a contract; that is your own action in Zeus.";
   }

   if name == "wallet.write.shield_to" {
      return "Shields this wallet's tokens into a private note somebody else owns. They leave your \
              control, and only the activity trace names the address.";
   }

   match badge_sentence(name) {
      Some(sentence) => sentence,
      None => match tier {
         RiskTier::Read => "Reads this wallet from the chain. It changes nothing.",
         RiskTier::Low => "Changes what Zeus shows for this wallet. It moves no value.",
         RiskTier::Money => "Moves value out of this wallet. It cannot be undone from here.",
         RiskTier::Critical => {
            "Changes something this wallet otherwise cannot take back. Turning it on is asked again."
         }
      },
   }
}

/// The badge sentence a capability states, when it carries one.
fn badge_sentence(name: &str) -> Option<&'static str> {
   match name {
      "wallet.read.private" => {
         Some("Your agent's provider will see your private balances and note counts.")
      }
      "settings.unshield.write" => Some(
         "Switching to self-broadcast links your private funds to your public wallet and your IP.",
      ),
      "settings.networks.write" => {
         Some("The endpoints you add see every request this wallet makes.")
      }
      _ => None,
   }
}

/// The capability's own words: `wallet.read.private` is `Private`, `settings.general.read` is
/// `General read`.
fn words(name: &str) -> String {
   let trimmed = name
      .strip_prefix("wallet.read.")
      .or_else(|| name.strip_prefix("wallet.write."))
      .or_else(|| name.strip_prefix("settings."))
      .unwrap_or(name);

   let mut words = String::with_capacity(trimmed.len());

   for (index, ch) in trimmed.chars().enumerate() {
      match ch {
         '.' | '_' => words.push(' '),
         _ if index == 0 => words.extend(ch.to_uppercase()),
         _ => words.push(ch),
      }
   }

   words
}

fn short(address: Address) -> String {
   let text = format!("{address:#x}");
   format!("{}…{}", &text[..8], &text[text.len() - 6..])
}

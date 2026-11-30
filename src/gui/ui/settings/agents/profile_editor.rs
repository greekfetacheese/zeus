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
use egui::{Align, CollapsingHeader, FontId, Response, RichText, Sense, Ui, vec2};
use egui_elements::{Button, Checkbox, ComboBox, Label, Radio, SecureTextEdit, Theme};
use std::collections::HashMap;
use std::str::FromStr;
use zeus_eth::alloy_primitives::Address;
use zeus_eth::types::ChainId;

/// The width of the column the Tokens and NFTs labels sit in, so the two rows' radios line up.
const SCOPE_LABEL_WIDTH: f32 = 56.0;

/// The height of one of those rows: tall enough for a radio's plate and its label.
const ROW: f32 = 26.0;

/// What the price-impact ceiling is for, in one sentence a reader can act on.
const PRICE_IMPACT_TIP: &str = "How much of a price impact the agent should tolerate in a swap. \
Keep in mind this is different from slippage, for example if the agent tries to trade on a pool with low liquidity and the price impact is higher than this setting then the swap is refused.";

/// What the shortfall ceiling is for.
const TRANSFER_FEE_TAX_TIP: &str =
   "How much of a transfer/fee tax the agent should tolerate in a transaction.
This applies to the folowing actions: Send, Shield/Unshield and Bridge.";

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
            ("agent_screen_switch", cap.name),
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

      let sentence = "When on, a granted action opens Zeus's own confirmation window instead of running on its own.";

      // The sentence rides on the chip beside the switch, not on a line under it: this row sits at the
      // top of the Wallets screen, and the paragraph was the first thing a reader had to get past.
      let (row, chip) = switch_row(ui, "agent_confirm_each", theme, sentence, |ui| {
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
         let row = ui.add(Checkbox::new(
            &mut allow,
            RichText::new("Allow this wallet").size(theme.typography.normal),
         ));

         let sentence = "Off means every switch below is ignored for this wallet.";
         ui.ctx().accesskit_node_builder(row.id, |node| {
            node.set_description(sentence);
         });

         let text = RichText::new(sentence).size(theme.typography.small);
         let label = Label::text(text).wrap();
         ui.add(label);

         if row.changed() {
            let grant = profile.wallets.entry(address).or_default();
            grant.enabled = allow;
            changed = true;
         }

         ui.add_enabled_ui(enabled, |ui| {
            if self.capabilities(
               profile,
               address,
               RiskTier::Read,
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
               RiskTier::Low,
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
                  // The chip sits on the section's own line, right after the sentence it explains:
                  // what the two groups mean is the part a user cannot guess from their names.
                  ui.horizontal(|ui| {
                     ui.spacing_mut().item_spacing.x = theme.spacing.xs;

                     let heading = RichText::new("These move funds out of this wallet.")
                        .size(theme.typography.normal);
                     let sentence = ui.add(Label::text(heading));

                     ui.ctx().accesskit_node_builder(sentence.id, |node| {
                        node.set_description(MOVE_TIP);
                     });

                     q_mark(ui, theme, MOVE_TIP);
                  });

                  if self.capabilities(
                     profile,
                     address,
                     RiskTier::Money,
                     "Out of this wallet",
                     MOVE_TIP,
                     theme,
                     ui,
                  ) {
                     risky = true;
                  }

                  // Handing the account back to its own key is the one delegation change an agent
                  // may make — it is a write to the wallet, not a handover of it — so it stands with
                  // the switches that change something instead of in a section of its own.
                  if self.capabilities(
                     profile,
                     address,
                     RiskTier::Critical,
                     "Wallet",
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

   /// Every switch of one tier on one wallet, as a vertical list.
   ///
   /// A checkbox per row rather than three to a line: the name and the badge sentence are each too
   /// long to share a line, and a grid of them is what made the old page unreadable.
   fn capabilities(
      &mut self,
      profile: &mut AgentProfile,
      address: Address,
      tier: RiskTier,
      heading: &'static str,
      section_tip: &'static str,
      theme: &Theme,
      ui: &mut Ui,
   ) -> bool {
      let caps: Vec<&Capability> = CAPABILITIES
         .iter()
         .filter(|entry| entry.scope == CapabilityScope::Wallet && entry.tier == tier)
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

      for cap in caps {
         let granted =
            profile.wallets.get(&address).is_some_and(|grant| grant.caps.contains(cap.name));

         let mut on = granted;

         let text = grant_name(cap.name);

         // The sentence a capability carries is what it exposes, and a line under every switch is how
         // the page became a wall of prose: it rides on the question mark beside the switch. The two
         // are one row, because every direct child of a vertical `Ui` gets a row of its own — the
         // chip alone on a line under the switch was that rule, not a spacing problem.
         let (response, chip) = switch_row(
            ui,
            ("agent_wallet_switch", cap.name, address),
            theme,
            capability_sentence(cap.name, tier),
            |ui| {
               ui.add(Checkbox::new(
                  &mut on,
                  RichText::new(&text).size(theme.typography.normal),
               ))
            },
         );

         describe(
            ui,
            &response,
            format!("{text} · tier {}", cap.tier.level()),
         );

         // The chip is a second control for the same switch, so it is named after what it explains:
         // twenty of them all called "What this means" is a list a reader has to walk to compare.
         ui.ctx().accesskit_node_builder(chip.id, |node| {
            node.set_label(format!("What {text} may do"));
         });

         if response.changed() && self.toggle(profile, cap.name, Some(address), on) {
            changed = true;
         }
      }

      changed
   }

   /// What may leave the wallet: the token and NFT scopes, and their allowlists.
   fn movable(
      &mut self,
      profile: &mut AgentProfile,
      address: Address,
      theme: &Theme,
      ui: &mut Ui,
   ) -> bool {
      let mut changed = false;

      ui.add_space(theme.spacing.md);

      let tokens = profile
         .wallets
         .get(&address)
         .map(|grant| grant.tokens.clone())
         .unwrap_or_default();

      let choice = token_choice(&tokens);
      let mut picked = choice;

      // The label is a cell of its own, so "Tokens" and "NFTs" start at the same x and the three
      // radios of each row start at the same x as each other. Left to a plain horizontal row, the
      // second row's radios shifted right by the width of the first row's label.
      ui.horizontal(|ui| {
         ui.spacing_mut().item_spacing.x = theme.spacing.sm;

         let label = Label::text(RichText::new("Tokens").size(theme.typography.normal)).wrap();

         ui.allocate_ui(vec2(SCOPE_LABEL_WIDTH, ROW), |ui| {
            ui.add(label);
         });

         // Every scope says what it belongs to, because three radios named Nothing, Everything and
         // Only these are the same words for tokens and for NFTs.
         ui.add(Radio::new(&mut picked, 0, "No token"));
         ui.add(Radio::new(&mut picked, 1, "Every token"));
         ui.add(Radio::new(&mut picked, 2, "Only these tokens"));
      });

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

      ui.horizontal(|ui| {
         ui.spacing_mut().item_spacing.x = theme.spacing.sm;

         let label = Label::text(RichText::new("NFTs").size(theme.typography.normal)).wrap();

         ui.allocate_ui(vec2(SCOPE_LABEL_WIDTH, ROW), |ui| {
            ui.add(label);
         });

         ui.add(Radio::new(&mut picked, 0, "No NFT"));
         ui.add(Radio::new(&mut picked, 1, "Every NFT"));
         ui.add(Radio::new(
            &mut picked,
            2,
            "Only these collections",
         ));
      });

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
   fn token_allowlist(
      &mut self,
      profile: &mut AgentProfile,
      address: Address,
      theme: &Theme,
      ui: &mut Ui,
   ) -> bool {
      let mut changed = false;

      let tokens = match profile.wallets.get(&address).map(|grant| grant.tokens.clone()) {
         Some(TokenScope::Allowlist { tokens }) => tokens,
         _ => Vec::new(),
      };

      if tokens.is_empty() {
         ui.label(
            RichText::new("No token is allowed yet, so nothing may leave this wallet.")
               .size(theme.typography.small),
         );
      }

      for token in &tokens {
         let mut remove = false;

         ui.horizontal(|ui| {
            ui.label(
               RichText::new(format!(
                  "{} on {}",
                  short(token.address),
                  chain_name(token.chain)
               ))
               .size(theme.typography.normal),
            );

            let button = Button::new(RichText::new("Remove").size(theme.typography.normal))
               .min_size(vec2(100.0, CONTROL))
               .label_align(Align::Center);

            remove = ui.add(button).clicked();
         });

         if remove
            && let Some(grant) = profile.wallets.get_mut(&address)
            && let TokenScope::Allowlist { tokens } = &mut grant.tokens
         {
            tokens.retain(|entry| entry != token);
            changed = true;
         }
      }

      let added = self.add_token_row(profile, address, theme, ui);

      changed || added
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
         ui.label(RichText::new("Chain").size(theme.typography.normal));
         chain_picker(ui, ("token_chain", address), &mut chain);
      });

      self.token_chain.insert(address, chain);

      let typed = self.token_input.entry(address).or_default();

      ui.horizontal(|ui| {
         ui.add(
            SecureTextEdit::singleline(typed)
               .accessible_name("Token address")
               .font(FontId::proportional(theme.typography.normal))
               .desired_width(320.0),
         );

         let button = Button::new(RichText::new("Add token").size(theme.typography.normal))
            .min_size(vec2(120.0, CONTROL))
            .label_align(Align::Center);

         add = ui.add(button).clicked();
      });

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
      let mut changed = false;

      let nfts = match profile.wallets.get(&address).map(|grant| grant.nfts.clone()) {
         Some(NftScope::Allowlist { nfts }) => nfts,
         _ => Vec::new(),
      };

      if nfts.is_empty() {
         ui.label(
            RichText::new("No collection is allowed yet, so no NFT may leave this wallet.")
               .size(theme.typography.small),
         );
      }

      for nft in &nfts {
         let mut remove = false;

         ui.horizontal(|ui| {
            ui.label(
               RichText::new(format!(
                  "{} on {}",
                  short(nft.collection),
                  chain_name(nft.chain)
               ))
               .size(theme.typography.normal),
            );

            let button = Button::new(RichText::new("Remove").size(theme.typography.normal))
               .min_size(vec2(100.0, CONTROL))
               .label_align(Align::Center);

            remove = ui.add(button).clicked();
         });

         if remove
            && let Some(grant) = profile.wallets.get_mut(&address)
            && let NftScope::Allowlist { nfts } = &mut grant.nfts
         {
            nfts.retain(|entry| entry != nft);
            changed = true;
         }
      }

      let added = self.add_nft_row(profile, address, theme, ui);

      changed || added
   }

   fn add_nft_row(
      &mut self,
      profile: &mut AgentProfile,
      address: Address,
      theme: &Theme,
      ui: &mut Ui,
   ) -> bool {
      let mut chain = *self.nft_chain.entry(address).or_insert_with(|| ChainId::Ethereum.id());

      ui.horizontal(|ui| {
         ui.label(RichText::new("Chain").size(theme.typography.normal));
         chain_picker(ui, ("nft_chain", address), &mut chain);
      });

      self.nft_chain.insert(address, chain);

      let typed = self.nft_input.entry(address).or_default();
      let mut add = false;

      ui.horizontal(|ui| {
         ui.add(
            SecureTextEdit::singleline(typed)
               .accessible_name("Collection address")
               .font(FontId::proportional(theme.typography.normal))
               .desired_width(320.0),
         );

         let button = Button::new(RichText::new("Add collection").size(theme.typography.normal))
            .min_size(vec2(140.0, CONTROL))
            .label_align(Align::Center);

         add = ui.add(button).clicked();
      });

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

   ComboBox::new(salt, label).width(200.0).show_ui(ui, |ui| {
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

/// One switch and the question mark that says what it covers, on one line.
///
/// The chip is a direct child of a vertical `Ui` otherwise, and every direct child of a vertical `Ui`
/// gets a row of its own — which is what put it under the switch rather than beside it. The row is a
/// plain `ui.horizontal`, whose layout is already `left_to_right(Align::Center)`, so the two are laid
/// out and placed in the same pass: the flex row used elsewhere on this page measures in a sizing pass
/// and places on the next, which is one frame too many for a chip that has to sit on a switch's line.
fn switch_row(
   ui: &mut Ui,
   _salt: impl std::hash::Hash + std::fmt::Debug,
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

/// The word on a wallet's switch for a capability.
///
/// The verb is the section's, not the row's: a switch under "Read permissions" says `Private`, not
/// `Read private`, and one under "Write permissions" says "Notes merge". Only the two verbs that read
/// alike in a sentence are spelled out — a delegation is *removed*, so the switch that carries it says
/// so rather than claiming the agent may hand the wallet to someone.
fn grant_name(name: &str) -> String {
   match name {
      "wallet.write.delegate" => "Undelegate".to_owned(),
      _ => words(name),
   }
}

/// The sentence a capability states: the warning it carries when it has one, and what the switch
/// covers when it does not.
fn capability_sentence(name: &str, tier: RiskTier) -> &'static str {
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

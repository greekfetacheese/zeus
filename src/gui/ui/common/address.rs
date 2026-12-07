//! The words a screen reader gets for an address, where Zeus draws one shortened.
//!
//! Zeus draws an address as six characters from each end joined by an ellipsis. That form cannot
//! tell two addresses apart when they agree on both ends, and the ellipsis drops the EIP-55
//! capitalisation, which is the only self-checking part of an EVM address. A 0zk address is worse
//! off: it carries no checksum at all, so a shortened one can neither be told apart nor verified.
//!
//! So a reader is given the same words the row draws: the name Zeus has for the address when it has
//! one, otherwise the shortening. A name the row does not say is heard twice over the glyphs it
//! draws, and the whole address spelled out is not something a listener can follow — forty hex
//! characters, one at a time, is a wall. The whole address stays as the node's description, for
//! whoever asks for it.

use crate::utils::truncate_address;
use egui::{Response, Ui};

use super::name_text;

/// What a screen reader should say for one address, and what it may add on request.
pub struct SpokenAddress {
   /// The accessible name: the words Zeus draws for this address — the name it has for it, or the
   /// shortening the row shows.
   pub name: String,
   /// The form read on request: the whole address, grouped so it can be followed.
   pub description: Option<String>,
}

/// The words for one address, named or not.
///
/// A name that is empty or only whitespace counts as no name: a failed Sourcify or ERC-7730 insert
/// stores one, and it would otherwise be read out in place of the address. A 0zk address with no
/// name is never read shortened — it says what it is, how long it is and how it ends, which is all
/// a listener can check by ear. Everything else unnamed is read as the shortening it is drawn as,
/// and its whole form waits in the description.
pub fn address_for_speech(name: Option<&str>, address: &str) -> SpokenAddress {
   let name = name.map(str::trim).filter(|name| !name.is_empty());

   // An address that is not there is silent: a sentence counting zero characters would be worse.
   if address.is_empty() {
      return SpokenAddress {
         name: name.unwrap_or_default().to_string(),
         description: None,
      };
   }

   if let Some(name) = name {
      return SpokenAddress {
         name: name.to_string(),
         description: Some(full_address(address)),
      };
   }

   if address.starts_with("0zk") {
      return SpokenAddress {
         name: format!(
            "Unknown 0zk address, {} characters, ending in {}",
            address.chars().count(),
            last_characters(address, 6),
         ),
         description: Some(address.to_string()),
      };
   }

   // The words on screen, so the row says one thing: the name a reader hears is the shortening the
   // label draws, and the address itself is what the description carries.
   SpokenAddress {
      name: truncate_address(address.to_string()),
      description: Some(full_address(address)),
   }
}

/// The sentence copying an address says: that it happened, and the form a listener can check.
///
/// An EVM address is read grouped, so the copy can be followed one group at a time; a 0zk address
/// has no checksum to check, so its ending is the one thing worth comparing.
pub fn copied_words(address: &str) -> String {
   match grouped_evm(address) {
      Some(grouped) => format!("Address copied: {grouped}"),
      None => format!(
         "Address copied, ending in {}",
         last_characters(address, 6)
      ),
   }
}

/// The name to draw for an address, and the words a screen reader gets for it.
///
/// One lookup answers both: a named address is drawn as its name, an unnamed one as the shortened
/// address, and the spoken name is that same string — the whole address waits in the description.
/// A name that is blank counts as no name here too, exactly as it does in [`address_for_speech`],
/// so a stored empty name cannot blank the row that drew the address.
pub fn drawn_and_spoken(name: Option<&str>, address: &str) -> (String, SpokenAddress) {
   let name = name.map(str::trim).filter(|name| !name.is_empty());
   let drawn = match name {
      Some(name) => name.to_string(),
      None => truncate_address(address.to_string()),
   };

   (drawn, address_for_speech(name, address))
}

/// The words for a drawn `from → to` line: two addresses and the arrow between them.
///
/// A transfer's sender and recipient are painted as one row whose parts are never given nodes of
/// their own, so the pair is read as one sentence rather than as two that do not exist.
pub fn transfer_for_speech(from: &SpokenAddress, to: &SpokenAddress) -> SpokenAddress {
   SpokenAddress {
      name: format!("{} to {}", from.name, to.name),
      description: Some(format!(
         "{} to {}",
         from.description.as_deref().unwrap_or(from.name.as_str()),
         to.description.as_deref().unwrap_or(to.name.as_str()),
      )),
   }
}

/// Put a spoken form on the node `response` already created for a drawn address.
///
/// The drawn text keeps its place on screen; the node is what a reader hears. The name goes
/// through [`name_text`], which is the one place a drawn label is named. What is left to this
/// function is the address's own second form: the whole address, for whoever asks for it.
pub fn name_address(ui: &Ui, response: &Response, spoken: &SpokenAddress) {
   name_text(ui, response, spoken.name.clone());

   if let Some(description) = &spoken.description {
      ui.ctx().accesskit_node_builder(response.id, |node| {
         node.set_description(description.as_str());
      });
   }
}

/// The form a reader gets on request: an EVM address in groups of four hex characters, so it can
/// be followed one group at a time. Anything else comes back exactly as it is.
fn full_address(address: &str) -> String {
   grouped_evm(address).unwrap_or_else(|| address.to_string())
}

/// `0x` followed by four hex characters per group — `0x12AB 34CD 56EF`.
///
/// `None` when grouping would not help: a string that is not `0x`-hex, or one with fewer than eight
/// hex characters, is handed back to the caller whole.
fn grouped_evm(address: &str) -> Option<String> {
   let hex = address.strip_prefix("0x")?;

   if hex.chars().count() < 8 || !hex.chars().all(|character| character.is_ascii_hexdigit()) {
      return None;
   }

   let mut grouped = String::with_capacity(address.len() + hex.chars().count() / 4);
   grouped.push_str("0x");

   for (index, character) in hex.chars().enumerate() {
      if index > 0 && index % 4 == 0 {
         grouped.push(' ');
      }

      grouped.push(character);
   }

   Some(grouped)
}

/// The last `taken` characters of `text`.
fn last_characters(text: &str, taken: usize) -> String {
   let characters: Vec<char> = text.chars().collect();
   let start = characters.len().saturating_sub(taken);

   characters[start..].iter().collect()
}

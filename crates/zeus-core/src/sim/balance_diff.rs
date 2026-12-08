//! Signer ETH / ERC-20 balance changes from simulation state, not logs.
//!
//! Log `Transfer` values are untrusted (eg. a Fake Airdrop). Amounts here
//! come from native account balance and ERC-20 `balanceOf`.

use super::approval_diff::ApprovalCandidate;
use serde::{Deserialize, Serialize};
use zeus_eth::{
   abi::{erc721, erc1155},
   alloy_primitives::{Address, Log, U256},
   currency::{Currency, ERC20Token, NativeCurrency},
   nft::NftStandard,
   utils::NumericValue,
};

/// Max token contracts to probe per tx (portfolio + interact_to + log addresses).
pub const MAX_TOKEN_CANDIDATES: usize = 64;

/// Max NFT candidates per tx, shared by the balance and approval collectors.
///
/// One cap for both because a `TransferBatch` can name many ids in a single log: the limit has to be
/// applied *while expanding*, not per log, or one log could blow past any per-log budget.
pub const MAX_NFT_CANDIDATES: usize = 64;

/// One asset whose signer balance changed across the simulated tx.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BalanceChange {
   pub currency: Currency,
   /// USD price of the currency at the time of the tx.
   #[serde(default)]
   pub price: NumericValue,
   pub before: NumericValue,
   pub after: NumericValue,
}

impl BalanceChange {
   pub fn from_wei(
      currency: Currency,
      price: NumericValue,
      before: U256,
      after: U256,
   ) -> Option<Self> {
      if before == after {
         return None;
      }
      let decimals = currency.decimals();
      Some(Self {
         currency,
         price,
         before: NumericValue::format_wei(before, decimals),
         after: NumericValue::format_wei(after, decimals),
      })
   }

   pub fn is_increase(&self) -> bool {
      self.after.wei() > self.before.wei()
   }

   pub fn abs_delta(&self) -> NumericValue {
      let decimals = self.currency.decimals();
      let (hi, lo) = if self.after.wei() > self.before.wei() {
         (self.after.wei(), self.before.wei())
      } else {
         (self.before.wei(), self.after.wei())
      };
      NumericValue::format_wei(hi.saturating_sub(lo), decimals)
   }
}

/// One NFT whose signer ownership changed across the simulated tx.
///
/// Not a [`BalanceChange`], and not a `Currency`: an NFT has no decimals and no USD price, and what
/// moved is ownership of a *specific* id rather than an amount of a fungible thing. `before`/`after`
/// are therefore the shape's own quantity — `0`/`1` for ERC-721 (whether the signer owns it) and a
/// count for ERC-1155.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NftBalanceChange {
   pub collection: Address,
   pub token_id: U256,
   pub standard: NftStandard,
   pub before: U256,
   pub after: U256,
}

impl NftBalanceChange {
   /// Build a change, or `None` when ownership did not move — the same "no row for no delta"
   /// contract [`BalanceChange::from_wei`] has.
   pub fn new(
      collection: Address,
      token_id: U256,
      standard: NftStandard,
      before: U256,
      after: U256,
   ) -> Option<Self> {
      if before == after {
         return None;
      }
      Some(Self {
         collection,
         token_id,
         standard,
         before,
         after,
      })
   }

   /// Whether the signer came out of this holding it — a mint, a receive, or a batch that grew.
   pub fn is_received(&self) -> bool {
      self.after > self.before
   }

   /// How many moved. Always at least 1 for ERC-721.
   pub fn abs_delta(&self) -> U256 {
      if self.after > self.before {
         self.after - self.before
      } else {
         self.before - self.after
      }
   }
}

/// Signer-side balance outcome of a simulated transaction.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BalanceDiff {
   pub native: Option<BalanceChange>,
   pub tokens: Vec<BalanceChange>,
   /// NFT ownership changes, kept apart from `tokens` because a row here is a collection + an id
   /// rather than a currency + an amount. `serde(default)` so an analysis stored before NFT rows
   /// existed still loads.
   #[serde(default)]
   pub nfts: Vec<NftBalanceChange>,
}

impl BalanceDiff {
   pub fn is_empty(&self) -> bool {
      self.native.is_none() && self.tokens.is_empty() && self.nfts.is_empty()
   }

   pub fn len(&self) -> usize {
      self.native.is_some() as usize + self.tokens.len() + self.nfts.len()
   }

   /// Native first, then token rows. Outflows before inflows within tokens.
   pub fn changes(&self) -> Vec<&BalanceChange> {
      let mut tokens: Vec<&BalanceChange> = self.tokens.iter().collect();
      tokens.sort_by_key(|c| c.is_increase());
      let mut out = Vec::with_capacity(tokens.len() + usize::from(self.native.is_some()));
      if let Some(native) = self.native.as_ref() {
         out.push(native);
      }
      out.extend(tokens);
      out
   }

   /// NFT rows, sent before received — the same "outflows first" convention [`Self::changes`] uses
   /// for tokens, so a row you are losing is never below one you are gaining.
   pub fn nft_changes(&self) -> Vec<&NftBalanceChange> {
      let mut rows: Vec<&NftBalanceChange> = self.nfts.iter().collect();
      rows.sort_by_key(|c| c.is_received());
      rows
   }
}

pub fn native_change(
   chain: u64,
   price: NumericValue,
   before: U256,
   after: U256,
) -> Option<BalanceChange> {
   let currency = Currency::from(NativeCurrency::from(chain));
   BalanceChange::from_wei(currency, price, before, after)
}

pub fn token_change(
   token: ERC20Token,
   price: NumericValue,
   before: U256,
   after: U256,
) -> Option<BalanceChange> {
   BalanceChange::from_wei(Currency::from(token), price, before, after)
}

/// Which contracts a diff probe reads.
///
/// The default, `DiffWatch::Discovered`, is what every path has always done: the signer's whole
/// portfolio plus whatever the call and its logs name. That is the safe shape for a callee nobody
/// vetted — a malicious token's `transfer` runs arbitrary code and can move a token the call never
/// mentions, and only the portfolio sweep sees it. It can still name allowances, which are read beside
/// the sweep: naming one is never a reason to stop discovering the rest.
///
/// `DiffWatch::Exact` is for the flows whose movement is known before the fork runs: Zeus builds the
/// calldata itself, to a router or protocol it names, and every contract the move can touch is one the
/// flow can list. The pre-state fetch reads exactly what the watch names, so it overlaps the fork; the
/// simulation's own logs are still folded in afterwards, so a hop through a token the flow did not list
/// still gets its row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiffWatch {
   /// The portfolio, the call target and every log address, plus any allowance named here.
   Discovered {
      /// Allowances read in addition to the ones the sweep discovers. Empty for a plain sweep.
      approvals: Vec<ApprovalCandidate>,
   },
   /// Only these contracts: each one is probed for the signer's balance, and each allowance for its value.
   Exact {
      tokens: Vec<Address>,
      /// The allowances to read, each with the kind of allowance it is — see `watched_allowances` for
      /// why the kind has to travel with the pair instead of being inferred from the spender.
      approvals: Vec<ApprovalCandidate>,
   },
}

impl Default for DiffWatch {
   fn default() -> Self {
      Self::Discovered {
         approvals: Vec::new(),
      }
   }
}

impl DiffWatch {
   /// The contracts the watch names, for a flow that knows them before it builds its calldata.
   pub fn exact(tokens: impl IntoIterator<Item = Address>) -> Self {
      let tokens = tokens.into_iter().filter(|token| !token.is_zero()).collect();

      Self::Exact {
         tokens: dedup(tokens),
         approvals: Vec::new(),
      }
   }

   /// Add the allowances to read, each with its kind. On an exact watch a token joins the balance list
   /// too: an allowance change is always reported beside the balance it belongs to. On a discovered one
   /// the sweep already reads the balances, so only the pairs are added.
   ///
   /// Adding is adding: a watch built in two steps — `exact(a).with_approvals(x).with_approvals(y)` —
   /// watches both sets, because the second call must not be the one that silently stops reading the
   /// first. That holds for a discovered watch too, which used to drop the pairs it was handed. Everything
   /// is deduplicated once, so the same candidate named twice is one read.
   #[must_use]
   pub fn with_approvals(mut self, approvals: impl IntoIterator<Item = ApprovalCandidate>) -> Self {
      let approvals: Vec<ApprovalCandidate> = approvals.into_iter().collect();

      match &mut self {
         Self::Discovered { approvals: held } => merge_candidates(held, approvals),
         Self::Exact {
            tokens,
            approvals: held,
         } => {
            for candidate in &approvals {
               tokens.push(candidate.token);
            }

            *tokens = dedup(std::mem::take(tokens));
            merge_candidates(held, approvals);
         }
      }

      self
   }

   /// Whether the probe should look for addresses it was not told about.
   pub fn discovers(&self) -> bool {
      matches!(self, Self::Discovered { .. })
   }
}

/// Add one set of allowance candidates to another, keeping their first occurrences.
fn merge_candidates(held: &mut Vec<ApprovalCandidate>, more: Vec<ApprovalCandidate>) {
   if more.is_empty() {
      return;
   }

   let mut all = std::mem::take(held);
   all.extend(more);
   *held = dedup_candidates(all);
}

/// The same addresses in order, first occurrence kept.
fn dedup(addresses: Vec<Address>) -> Vec<Address> {
   let mut out = Vec::with_capacity(addresses.len());

   for address in addresses {
      if !out.contains(&address) {
         out.push(address);
      }
   }

   out
}

fn dedup_candidates(candidates: Vec<ApprovalCandidate>) -> Vec<ApprovalCandidate> {
   let mut out = Vec::with_capacity(candidates.len());

   for candidate in candidates {
      if !out.contains(&candidate) {
         out.push(candidate);
      }
   }

   out
}

/// Token contracts to `balanceOf` for the signer.
///
/// Portfolio holdings catch silent drains. `interact_to` and log addresses
/// catch unknown inbound tokens. Values of those logs are ignored.
pub fn collect_token_candidates(
   portfolio: impl IntoIterator<Item = Address>,
   interact_to: Address,
   log_addresses: impl IntoIterator<Item = Address>,
) -> Vec<Address> {
   let mut out = Vec::new();
   for addr in portfolio.into_iter().chain(std::iter::once(interact_to)).chain(log_addresses) {
      if addr.is_zero() {
         continue;
      }
      if out.contains(&addr) {
         continue;
      }
      out.push(addr);
      if out.len() >= MAX_TOKEN_CANDIDATES {
         break;
      }
   }
   out
}

/// One NFT to probe the signer's ownership of.
///
/// The standard travels with the candidate because it is the log (or the held token's own metadata)
/// that knows it: `Transfer` is ERC-721's, `TransferSingle`/`TransferBatch` are ERC-1155's. Without
/// it the probe would have to be guessed or doubled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NftCandidate {
   pub collection: Address,
   pub token_id: U256,
   pub standard: NftStandard,
}

/// The NFT ownership candidates a `(call_data, logs)` pair implies.
///
/// The signer's side of a transfer log is what names them: `Transfer` (ERC-721), `TransferSingle`
/// and every id of a `TransferBatch` — a batch carries all of its ids in one log, so the cap is
/// applied while expanding. Mints and burns come along for free, since the signer is on one side of
/// those too.
///
/// The ids the signer already holds are appended, the same way [`collect_token_candidates`] appends
/// the portfolio: they cost one batched call between them, and they are what still reports a loss
/// when the simulation yielded no usable logs.
///
/// The log shapes cannot be confused with an ERC-20's: ERC-721 indexes `tokenId`, so its `Transfer`
/// carries four topics where an ERC-20 `Transfer` carries three, and the ERC-1155 events have topics
/// of their own. Only a collection that emitted the right event becomes a candidate at all.
pub fn collect_nft_balance_candidates(
   owner: Address,
   logs: &[Log],
   held: impl IntoIterator<Item = NftCandidate>,
) -> Vec<NftCandidate> {
   let mut out: Vec<NftCandidate> = Vec::new();

   for log in logs {
      // ERC-721 `Transfer(from, to, tokenId)`. The three shapes cannot decode into each other — their
      // topics and their data lengths differ — so one log can only be one of them.
      if let Ok(transfer) = erc721::decode_transfer_log(log) {
         if transfer.from == owner || transfer.to == owner {
            push_nft_candidate(
               &mut out,
               NftCandidate {
                  collection: log.address,
                  token_id: transfer.tokenId,
                  standard: NftStandard::Erc721,
               },
            );
         }
         continue;
      }

      if let Ok(single) = erc1155::decode_transfer_single_log(log) {
         if single.from == owner || single.to == owner {
            push_nft_candidate(
               &mut out,
               NftCandidate {
                  collection: log.address,
                  token_id: single.id,
                  standard: NftStandard::Erc1155,
               },
            );
         }
         continue;
      }

      if let Ok(batch) = erc1155::decode_transfer_batch_log(log)
         && (batch.from == owner || batch.to == owner)
      {
         for id in batch.ids {
            push_nft_candidate(
               &mut out,
               NftCandidate {
                  collection: log.address,
                  token_id: id,
                  standard: NftStandard::Erc1155,
               },
            );
         }
      }
   }

   for candidate in held {
      push_nft_candidate(&mut out, candidate);
   }

   out
}

fn push_nft_candidate(out: &mut Vec<NftCandidate>, candidate: NftCandidate) {
   if candidate.collection.is_zero() {
      return;
   }
   if out.contains(&candidate) {
      return;
   }
   if out.len() >= MAX_NFT_CANDIDATES {
      return;
   }
   out.push(candidate);
}

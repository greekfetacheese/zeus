//! Signer ERC-20 / Permit2 allowance changes from simulation state, not logs.
//!
//! Log `Approval` amounts are untrusted. Amounts here come from `allowance()`.

use super::balance_diff::MAX_NFT_CANDIDATES;
use crate::platform::TimeStamp;
use serde::{Deserialize, Serialize};
use zeus_eth::{
   abi::{erc20, erc721, erc1155, permit},
   alloy_primitives::{Address, Bytes, Log, U256, aliases::U160},
   currency::{Currency, ERC20Token},
   nft::NftStandard,
   utils::NumericValue,
};

pub const MAX_APPROVAL_CANDIDATES: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum ApprovalKind {
   #[default]
   Erc20,
   Permit2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ApprovalCandidate {
   pub kind: ApprovalKind,
   pub token: Address,
   pub spender: Address,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalChange {
   pub kind: ApprovalKind,
   pub token: Currency,
   pub spender: Address,
   pub before: NumericValue,
   pub after: NumericValue,
   /// USD price of the currency at the time of the tx.
   #[serde(default)]
   pub price: NumericValue,
   /// Permit2 expiration after the tx. `None` for ERC-20.
   #[serde(default)]
   pub expiration_after: Option<TimeStamp>,
}

impl ApprovalChange {
   pub fn from_wei(
      kind: ApprovalKind,
      token: ERC20Token,
      spender: Address,
      before: U256,
      after: U256,
      price: NumericValue,
      expiration_before: Option<u64>,
      expiration_after: Option<u64>,
   ) -> Option<Self> {
      if before == after && expiration_before == expiration_after {
         return None;
      }
      let decimals = token.decimals;
      Some(Self {
         kind,
         token: Currency::from(token),
         spender,
         before: NumericValue::format_wei(before, decimals),
         after: NumericValue::format_wei(after, decimals),
         price,
         expiration_after: expiration_after.map(TimeStamp::Seconds),
      })
   }

   pub fn is_increase(&self) -> bool {
      self.after.wei() > self.before.wei()
   }

   pub fn is_revoke(&self) -> bool {
      self.after.wei().is_zero()
   }

   pub fn is_unlimited(&self) -> bool {
      unlimited_allowance(self.kind, self.after.wei())
   }
}

/// Which probe answers an NFT approval candidate — the three shapes, as the approval store models
/// them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NftApprovalTarget {
   /// ERC-721 `getApproved(id)`. One id, and one approved address per id.
   Token(U256),
   /// `isApprovedForAll(owner, operator)` — both standards answer it identically.
   ForAll,
   /// ERC-5216 `allowance(owner, operator, id)`.
   Allowance(U256),
}

/// The measured state of one NFT approval, in its shape's own units.
///
/// One variant per shape rather than a single number, because the three do not measure the same
/// thing: an ERC-721 approval *is* an address (and a revoke is the zero address), an
/// `ApprovalForAll` is a flag, and ERC-5216 is an allowance. Encoding them as one integer would mean
/// giving one of them a meaning it does not have.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NftApprovalValue {
   /// ERC-721 per-token: the approved address, the zero address when there is none.
   Approved(Address),
   /// `ApprovalForAll`: the flag.
   ForAll(bool),
   /// ERC-5216: the allowance for this operator and id.
   Allowance(U256),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NftApprovalChange {
   pub collection: Address,
   /// Who the row is about — see [`Self::from_state`] for how that is decided per shape.
   pub operator: Address,
   pub target: NftApprovalTarget,
   pub standard: NftStandard,
   pub before: NftApprovalValue,
   pub after: NftApprovalValue,
}

impl NftApprovalChange {
   /// Build a change from the measured before/after state, or `None` when nothing changed.
   ///
   /// `operator` is the candidate's operator. For the per-token shape that is the address the log
   /// named, and a revoke names the **zero address** — so the row takes its operator from the
   /// measured state instead: the address it is now, or the one it was when the approval was
   /// cleared. Naming zero there would leave the row saying "approved to 0x0" for a revocation.
   pub fn from_state(
      collection: Address,
      operator: Address,
      target: NftApprovalTarget,
      standard: NftStandard,
      before: NftApprovalValue,
      after: NftApprovalValue,
   ) -> Option<Self> {
      if before == after {
         return None;
      }

      let operator = match (&before, &after) {
         (_, NftApprovalValue::Approved(address)) if !address.is_zero() => *address,
         (NftApprovalValue::Approved(address), _) => *address,
         _ => operator,
      };

      Some(Self {
         collection,
         operator,
         target,
         standard,
         before,
         after,
      })
   }

   /// Whether this row takes the approval away. Each shape says no its own way, and none of them is
   /// a missing value.
   pub fn is_revoke(&self) -> bool {
      match self.after {
         NftApprovalValue::Approved(address) => address.is_zero(),
         NftApprovalValue::ForAll(approved) => !approved,
         NftApprovalValue::Allowance(amount) => amount.is_zero(),
      }
   }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ApprovalDiff {
   pub changes: Vec<ApprovalChange>,
   /// NFT approval changes. Their own type because an NFT approval's shape decides what "before" and
   /// "after" are at all. `serde(default)` so an analysis stored before these rows existed loads.
   #[serde(default)]
   pub nft_changes: Vec<NftApprovalChange>,
}

impl ApprovalDiff {
   pub fn is_empty(&self) -> bool {
      self.changes.is_empty() && self.nft_changes.is_empty()
   }

   pub fn len(&self) -> usize {
      self.changes.len() + self.nft_changes.len()
   }

   /// Revokes first, then remaining grants.
   pub fn sorted(&self) -> Vec<&ApprovalChange> {
      let mut rows: Vec<&ApprovalChange> = self.changes.iter().collect();
      rows.sort_by_key(|c| (!c.is_revoke(), c.is_increase()));
      rows
   }

   /// NFT rows: revokes first, then grants — the same order [`Self::sorted`] uses, and for the same
   /// reason (a row that takes access away is the one worth reading first).
   pub fn nft_sorted(&self) -> Vec<&NftApprovalChange> {
      let mut rows: Vec<&NftApprovalChange> = self.nft_changes.iter().collect();
      rows.sort_by_key(|c| !c.is_revoke());
      rows
   }
}

pub fn unlimited_allowance(kind: ApprovalKind, amount: U256) -> bool {
   match kind {
      ApprovalKind::Erc20 => amount == U256::MAX,
      ApprovalKind::Permit2 => amount == U256::from(U160::MAX),
   }
}

/// One NFT approval to probe, as a *question*: which collection, to whom, and of which shape.
///
/// The collection's standard is deliberately absent — `ApprovalForAll` is byte-identical across
/// ERC-721 and ERC-1155 and the probe that answers it is identical too, so the standard only matters
/// once there is a row to draw, and it is resolved for display then.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NftApprovalCandidate {
   pub collection: Address,
   pub operator: Address,
   pub target: NftApprovalTarget,
}

/// NFT approval candidates to probe for the signer, from the same three sources the fungible ones
/// come from.
///
/// - the approval logs this tx emitted, of any of the three shapes;
/// - the calldata, when it is one of the three approval calls;
/// - approvals the user made in-app earlier, but **only when `operator == interact_to`**. That is
///   what catches an approval this tx *consumes* — an ERC-721 token's approval is cleared by its
///   transfer and an ERC-5216 allowance is spent by one — without probing every saved operator, which
///   would be a sequential RPC walk.
///
/// A zero operator is kept: for NFTs the zero address is a **revocation**, not a missing value, and
/// it is exactly what a revoke logs (or a `approve(0, id)` call carries).
pub fn collect_nft_approval_candidates(
   owner: Address,
   interact_to: Address,
   call_data: &Bytes,
   logs: &[Log],
   known_nft: impl IntoIterator<Item = NftApprovalCandidate>,
) -> Vec<NftApprovalCandidate> {
   let mut out = Vec::new();

   for candidate in known_nft {
      if candidate.operator == interact_to {
         push_nft_approval_candidate(&mut out, candidate);
      }
   }

   // `approve(address,uint256)` is byte-identical between ERC-20 and ERC-721 — same selector, same
   // layout — so the calldata alone cannot say which this call is. The *events* differ: the ERC-721
   // `Approval` indexes the token id, so it carries four topics where the ERC-20's leaves the value in
   // data and carries three, and the ERC-20 decoder refuses the four-topic shape. If this tx emitted an
   // ERC-20 `Approval` for `interact_to`, the call was a token approval, not a token approval of a single
   // NFT — and probing `getApproved` on an ERC-20 is a call that can only revert, or, if a contract
   // happens to answer, a bogus row.
   let erc20_approval_fired = logs
      .iter()
      .any(|log| log.address == interact_to && erc20::decode_approve_log(log).is_ok());

   if !erc20_approval_fired && let Ok((to, token_id)) = erc721::decode_approve_call(call_data) {
      push_nft_approval_candidate(
         &mut out,
         NftApprovalCandidate {
            collection: interact_to,
            operator: to,
            target: NftApprovalTarget::Token(token_id),
         },
      );
   }

   if let Ok((operator, _approved)) = erc721::decode_set_approval_for_all_call(call_data) {
      push_nft_approval_candidate(
         &mut out,
         NftApprovalCandidate {
            collection: interact_to,
            operator,
            target: NftApprovalTarget::ForAll,
         },
      );
   }

   if let Ok((operator, id, _amount)) = erc1155::decode_approve_call(call_data) {
      push_nft_approval_candidate(
         &mut out,
         NftApprovalCandidate {
            collection: interact_to,
            operator,
            target: NftApprovalTarget::Allowance(id),
         },
      );
   }

   for log in logs {
      // ERC-721 `Approval(owner, approved, tokenId)`. It has four topics where an ERC-20 `Approval`
      // has three, which is the only thing separating their shared event name.
      if let Ok(approval) = erc721::decode_approval_log(log) {
         if approval.owner == owner {
            push_nft_approval_candidate(
               &mut out,
               NftApprovalCandidate {
                  collection: log.address,
                  operator: approval.approved,
                  target: NftApprovalTarget::Token(approval.tokenId),
               },
            );
         }
         continue;
      }

      // `ApprovalForAll(owner, operator, approved)`. One decoder for both standards: the event and
      // its meaning are the same on either.
      if let Ok(for_all) = erc721::decode_approval_for_all_log(log) {
         if for_all.owner == owner {
            push_nft_approval_candidate(
               &mut out,
               NftApprovalCandidate {
                  collection: log.address,
                  operator: for_all.operator,
                  target: NftApprovalTarget::ForAll,
               },
            );
         }
         continue;
      }

      // ERC-5216 `Approval(account, operator, id, amount)` — note the id is **not** indexed, so it
      // lives in the data beside the amount.
      if let Ok(allowance) = erc1155::decode_approval_log(log)
         && allowance.account == owner
      {
         push_nft_approval_candidate(
            &mut out,
            NftApprovalCandidate {
               collection: log.address,
               operator: allowance.operator,
               target: NftApprovalTarget::Allowance(allowance.id),
            },
         );
      }
   }

   out
}

fn push_nft_approval_candidate(
   out: &mut Vec<NftApprovalCandidate>,
   candidate: NftApprovalCandidate,
) {
   // Only the collection is vetted: a zero *operator* is a revocation here.
   if candidate.collection.is_zero() {
      return;
   }

   // Deduped on what the *row* is about, not on the candidate's fields. A per-token approval's row takes
   // its operator from the measured state (`getApproved(id)`), so the operator is that record's *value*
   // and not part of its identity — the same rule the store keys by (`approval_manager.rs`) — which means
   // the same id reached from the known store (operator A) and from a revoke log (operator 0x0) is one
   // row, probed once. The other two shapes are per operator by construction: an ERC-5216 allowance and an
   // `ApprovalForAll` each belong to their own operator, so those keep it in the key.
   let known = out.iter().any(|existing| {
      existing.collection == candidate.collection
         && existing.target == candidate.target
         && match candidate.target {
            NftApprovalTarget::Token(_) => true,
            _ => existing.operator == candidate.operator,
         }
   });

   if known {
      return;
   }

   if out.len() >= MAX_NFT_CANDIDATES {
      return;
   }
   out.push(candidate);
}

fn push_candidate(
   out: &mut Vec<ApprovalCandidate>,
   kind: ApprovalKind,
   token: Address,
   spender: Address,
) {
   if token.is_zero() || spender.is_zero() {
      return;
   }
   let cand = ApprovalCandidate {
      kind,
      token,
      spender,
   };
   if out.contains(&cand) {
      return;
   }
   if out.len() >= MAX_APPROVAL_CANDIDATES {
      return;
   }
   out.push(cand);
}

/// `(token, spender)` pairs to probe for the signer.
///
/// Known in-app approvals are only included when `spender == interact_to`
/// so we catch silent allowance spends on the contract being called without
/// probing every saved spender (those are sequential RPC calls on the ForkDB so they are slow).
pub fn collect_approval_candidates(
   owner: Address,
   interact_to: Address,
   call_data: &Bytes,
   logs: &[Log],
   known_erc20: impl IntoIterator<Item = (Address, Address)>,
   known_permit2: impl IntoIterator<Item = (Address, Address)>,
) -> Vec<ApprovalCandidate> {
   let mut out = Vec::new();

   for (token, spender) in known_erc20 {
      if spender == interact_to {
         push_candidate(&mut out, ApprovalKind::Erc20, token, spender);
      }
   }
   for (token, spender) in known_permit2 {
      if spender == interact_to {
         push_candidate(&mut out, ApprovalKind::Permit2, token, spender);
      }
   }

   // The mirror of the check in [`collect_nft_approval_candidates`]: `approve(address,uint256)` is
   // byte-identical between ERC-20 and ERC-721, so if this tx emitted the four-topic `Approval` shape
   // for `interact_to` the call approved a single NFT. Probing `allowance` on that collection can only
   // revert, or — for a contract that happens to answer — read as a phantom allowance row.
   let erc721_approval_fired = logs
      .iter()
      .any(|log| log.address == interact_to && erc721::decode_approval_log(log).is_ok());

   if !erc721_approval_fired && let Ok((spender, _amount)) = erc20::decode_approve_call(call_data) {
      push_candidate(
         &mut out,
         ApprovalKind::Erc20,
         interact_to,
         spender,
      );
   }

   for log in logs {
      if let Ok(decoded) = erc20::decode_approve_log(log) {
         if decoded.owner == owner {
            push_candidate(
               &mut out,
               ApprovalKind::Erc20,
               log.address,
               decoded.spender,
            );
         }
         continue;
      }
      if let Ok(decoded) = permit::decode_permit_log(log) {
         if decoded.owner == owner {
            push_candidate(
               &mut out,
               ApprovalKind::Permit2,
               decoded.token,
               decoded.spender,
            );
         }
         continue;
      }
      if let Ok(decoded) = permit::decode_approval_log(log)
         && decoded.owner == owner
      {
         push_candidate(
            &mut out,
            ApprovalKind::Permit2,
            decoded.token,
            decoded.spender,
         );
      }
   }

   out
}

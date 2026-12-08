//! Protocol activity: the deposits a privacy check compares a withdrawal against.
//!
//! Two facts about the persisted events snapshot decide this module's shape.
//!
//! - `Shield.value` is the note's value **after** the protocol fee, which is exactly what the
//!   `Unshield` event reports as its `amount`. The two quantities are directly comparable, so the
//!   check needs no fee math in either direction.
//! - A shield whose transaction also carries a `Nullified` event is a *reshield*: a private note put
//!   back under a fresh commitment rather than a new entry into the pool. railcheck excludes those
//!   ("internal reshields"), and so do we — a reshield is not a deposit anyone can be matched to.
//!
//! `timestamp` is filled by the RPC syncer from the log's `blockTimestamp`, which not every endpoint
//! returns. A zero therefore means "this RPC did not say", never "unknown time": the window's own end
//! block and end timestamp estimate it, so a deposit is not dropped, nor pulled in, for the wrong
//! reason.

use std::collections::HashSet;

use alloy_primitives::B256;

use crate::{caip::AssetId, indexer::syncer::types::SyncEvent};

/// A deposit into the pool, in the asset's own units (wei for an ERC-20).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Deposit {
   pub amount_wei: u128,
   /// Unix seconds. Estimated from the block when the event carried no timestamp.
   pub timestamp: u64,
   pub block: u64,
}

impl Deposit {
   /// The deposit, when its value fits the signed arithmetic the scorer uses. A Railgun value is
   /// bounded by `uint120`, so this only ever rejects data that is not a real deposit.
   pub fn amount_i128(&self) -> Option<i128> {
      i128::try_from(self.amount_wei).ok()
   }
}

/// The window a check runs over: blocks `[start_block, end_block]`, times `[start_ts, end_ts)`.
///
/// Both ends are needed. Blocks select the snapshot range to read (cheap, indexed by chunk), while
/// times decide membership exactly — including for the estimated timestamps above.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct DepositWindow {
   pub start_ts: u64,
   pub end_ts: u64,
   pub start_block: u64,
   pub end_block: u64,
}

impl DepositWindow {
   pub fn new(start_ts: u64, end_ts: u64, start_block: u64, end_block: u64) -> Self {
      Self {
         start_ts,
         end_ts,
         start_block,
         end_block,
      }
   }

   pub fn contains_block(&self, block: u64) -> bool {
      block >= self.start_block && block <= self.end_block
   }

   pub fn contains_ts(&self, timestamp: u64) -> bool {
      timestamp >= self.start_ts && timestamp < self.end_ts
   }
}

/// Unix seconds for `block`, walked back from the window's end at the chain's block time.
///
/// Only ever used for an event whose timestamp the RPC did not return. Being off by a slot is
/// immaterial for a window measured in days, and the block is the one thing the event always has.
pub fn estimated_timestamp(block: u64, end_block: u64, end_ts: u64, block_time_secs: u64) -> u64 {
   let behind = end_block.saturating_sub(block);
   end_ts.saturating_sub(behind.saturating_mul(block_time_secs))
}

/// Every deposit of `asset` inside `window`, oldest first, reshields removed.
///
/// `events` is whatever range the caller loaded (typically the window's blocks); the filter here is
/// the authority on membership, so a caller that over-reads costs only work, never correctness.
pub fn deposits_from_events(
   events: &[SyncEvent],
   asset: AssetId,
   window: &DepositWindow,
   block_time_secs: u64,
) -> Vec<Deposit> {
   // Collected first, in one pass: the nullifier of a reshield may sit anywhere in the range, so the
   // shield cannot be judged while walking events.
   let reshielded: HashSet<B256> = events
      .iter()
      .filter_map(|event| match event {
         SyncEvent::Nullified(nullified, _) => Some(nullified.tx_hash),
         _ => None,
      })
      .collect();

   let mut deposits = Vec::new();

   for event in events {
      let SyncEvent::Shield(shield, block) = event else {
         continue;
      };

      if !window.contains_block(*block) || shield.token != asset {
         continue;
      }

      // A zero hash is an event that never carried one (the Subsquid source), and cannot be matched
      // against anything — it is not a reshield.
      if shield.tx_hash != B256::ZERO && reshielded.contains(&shield.tx_hash) {
         continue;
      }

      let timestamp = if shield.timestamp != 0 {
         shield.timestamp
      } else {
         estimated_timestamp(
            *block,
            window.end_block,
            window.end_ts,
            block_time_secs,
         )
      };

      if !window.contains_ts(timestamp) {
         continue;
      }

      let Ok(amount_wei) = u128::try_from(shield.value) else {
         continue;
      };
      if amount_wei == 0 {
         continue;
      }

      deposits.push(Deposit {
         amount_wei,
         timestamp,
         block: *block,
      });
   }

   deposits.sort_by_key(|deposit| (deposit.block, deposit.timestamp));
   deposits
}

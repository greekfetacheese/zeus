//! Probe a fork simulation in three steps, so the EVM never has to cross an await.

use super::before::fetch_before_state;
use super::probe::{combine_diffs, measure_approval_after, measure_nft_after, measure_token_after};
use super::resolve_raw_diffs;
use super::state::{
   AfterState, BeforeState, NftRequest, known_approvals, not_in, split_approval_pairs,
};
use crate::ZeusCtx;
use crate::sim::approval_diff::{ApprovalCandidate, ApprovalDiff, collect_approval_candidates};
use crate::sim::balance_diff::{BalanceDiff, DiffWatch, collect_token_candidates};
use anyhow::anyhow;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::Semaphore;
use zeus_eth::alloy_primitives::{Address, Bytes, Log, U256};
use zeus_eth::alloy_rpc_types::BlockId;
use zeus_eth::revm_utils::{Database, Evm2};
use zeus_eth::types::ChainId;
use zeus_eth::utils::address_book;

/// Signer diffs a fork simulation can produce, probed in three steps.
///
/// [`DiffProbe::start`] runs before simulating so the "before" RPC overlaps the EVM
/// work; [`DiffProbe::measure`] runs while the EVM is in scope, and has to be sync
/// because the EVM cannot be held across an `await` (it is not `Send`);
/// [`MeasuredDiffs::resolve`] turns the measurements into diffs once it is gone.
///
/// Splitting it this way is what lets a caller with its own fork
/// (`unshield_via_paymaster`, which forges its ephemeral smart account's EIP-7702
/// delegation) produce diffs without duplicating any of this.
pub struct DiffProbe {
   from: Address,
   interact_to: Address,
   call_data: Bytes,
   tokens_pre: Vec<Address>,
   /// The allowance pairs the caller named, kept whole: the kind a candidate carries is part of its
   /// identity, so the measure step needs the candidates themselves and not the split pairs.
   candidates_pre: Vec<ApprovalCandidate>,
   erc20_pre: Vec<(Address, Address)>,
   permit2_pre: Vec<(Address, Address)>,
   nft_pre: NftRequest,
   known_erc20: Vec<(Address, Address)>,
   known_permit2: Vec<(Address, Address)>,
   permit2: Option<Address>,
   /// Whether the caller vetted the callee. An exact probe never sweeps the portfolio, at either step.
   discovers: bool,
   before_handle: Option<tokio::task::JoinHandle<BeforeState>>,
   semaphore: Arc<Semaphore>,
}

impl DiffProbe {
   /// Collect the candidates `call_data` implies and spawn the "before" fetch.
   pub fn start(
      ctx: ZeusCtx,
      chain: ChainId,
      block_id: BlockId,
      from: Address,
      interact_to: Address,
      call_data: Bytes,
      watch: &DiffWatch,
   ) -> Self {
      let (known_erc20, known_permit2) = known_approvals(&ctx, chain.id(), from);
      let permit2 = address_book::permit2_contract(chain.id()).ok();
      let concurrency = ctx.get_client_manager().concurrency();
      let semaphore = Arc::new(Semaphore::new(concurrency));

      let (tokens_pre, candidates_pre): (Vec<Address>, Vec<ApprovalCandidate>) = match watch {
         // A vetted callee: the flow listed every contract it can move, so that list is the whole pre-state.
         DiffWatch::Exact { tokens, approvals } => {
            let tokens = collect_watched(tokens, interact_to);
            let candidates = watched_allowances(approvals);

            (tokens, candidates)
         }
         // Nobody vetted the callee: the portfolio sweep is what catches a token moved by code the call did
         // not name. A pair the watch names is read beside it — the sweep answers what it can find, not
         // what the caller already knows.
         DiffWatch::Discovered { approvals: watched } => {
            let portfolio = ctx.get_portfolio(chain.id(), from);

            let tokens = collect_token_candidates(
               portfolio.tokens().iter().map(|t| t.address),
               interact_to,
               std::iter::empty(),
            );

            let mut candidates = collect_approval_candidates(
               from,
               interact_to,
               &call_data,
               &[],
               known_erc20.clone(),
               known_permit2.clone(),
            );

            for candidate in watched {
               if !candidates.contains(candidate) {
                  candidates.push(*candidate);
               }
            }

            (tokens, candidates)
         }
      };

      let (erc20_pre, permit2_pre) = split_approval_pairs(&candidates_pre);

      // No logs yet: they only exist once the simulation has run, and this pass is what overlaps it.
      let nft_pre = NftRequest::collect(
         &ctx,
         chain.id(),
         from,
         interact_to,
         &call_data,
         &[],
      );

      #[cfg(feature = "dev")]
      {
         tracing::info!("Permit2 Pre {:?}", permit2_pre);
         tracing::info!("ERC20 Pre {:?}", erc20_pre);
         tracing::info!("NFT Pre {:?}", nft_pre.balances);
      }

      let before_handle =
         if BeforeState::is_empty_request(&tokens_pre, &erc20_pre, &permit2_pre, &nft_pre) {
            None
         } else {
            Some(tokio::spawn(fetch_before_state(
               ctx,
               chain.id(),
               from,
               block_id,
               tokens_pre.clone(),
               erc20_pre.clone(),
               permit2_pre.clone(),
               nft_pre.clone(),
               semaphore.clone(),
            )))
         };

      Self {
         from,
         interact_to,
         call_data,
         tokens_pre,
         candidates_pre,
         erc20_pre,
         permit2_pre,
         nft_pre,
         known_erc20,
         known_permit2,
         permit2,
         discovers: watch.discovers(),
         before_handle,
         semaphore,
      }
   }

   /// Measure what the post-simulation EVM knows. Spawns the extras fetch.
   pub fn measure<DB: Database>(
      self,
      ctx: ZeusCtx,
      chain: ChainId,
      block_id: BlockId,
      logs: &[Log],
      evm: &mut Evm2<DB>,
   ) -> MeasuredDiffs {
      // A vetted flow already named every contract it can touch, so the portfolio sweep is the overhead
      // the watch exists to remove: an exact probe reads what the watch named, plus whatever the logs
      // added. A discovered one still reads the portfolio — that is the only thing that catches a token
      // the callee moved without ever naming it.
      //
      // What the watch named is read at *this* step too, and not only when the pre-state is fetched: a
      // candidate the before side has and the after side does not is dropped by `combine_diffs`, so
      // leaving the watch out here would fetch a token's balance and then refuse to report the row — the
      // exact set the flow promised to watch would come back looking unchanged.
      let tokens = if self.discovers {
         let portfolio = ctx.get_portfolio(chain.id(), self.from);

         collect_token_candidates(
            portfolio.tokens().iter().map(|t| t.address),
            self.interact_to,
            logs.iter().map(|log| log.address),
         )
      } else {
         collect_token_candidates(
            self.tokens_pre.iter().copied(),
            self.interact_to,
            logs.iter().map(|log| log.address),
         )
      };

      // Seeded from the watch for the reason the tokens above are: a pair the before side read and the
      // after side never measured is dropped by `combine_diffs`, so an allowance the watch named would
      // come back looking unchanged whether it changed or not.
      let mut candidates = self.candidates_pre.clone();

      for cand in collect_approval_candidates(
         self.from,
         self.interact_to,
         &self.call_data,
         logs,
         self.known_erc20,
         self.known_permit2,
      ) {
         if !candidates.contains(&cand) {
            candidates.push(cand);
         }
      }

      let nft = NftRequest::collect(
         &ctx,
         chain.id(),
         self.from,
         self.interact_to,
         &self.call_data,
         logs,
      );

      let (erc20_pairs, permit2_pairs) = split_approval_pairs(&candidates);

      let extra_tokens = not_in(&tokens, &self.tokens_pre);
      let extra_erc20 = not_in(&erc20_pairs, &self.erc20_pre);
      let extra_permit2 = not_in(&permit2_pairs, &self.permit2_pre);
      let extra_nft = nft.extras(&self.nft_pre);

      let extras_handle = if BeforeState::is_empty_request(
         &extra_tokens,
         &extra_erc20,
         &extra_permit2,
         &extra_nft,
      ) {
         None
      } else {
         Some(tokio::spawn(fetch_before_state(
            ctx,
            chain.id(),
            self.from,
            block_id,
            extra_tokens,
            extra_erc20,
            extra_permit2,
            extra_nft,
            self.semaphore.clone(),
         )))
      };

      let time = Instant::now();
      let after_tokens = measure_token_after(self.from, &tokens, evm);
      let after_approvals = measure_approval_after(self.from, &candidates, self.permit2, evm);
      let after_nft = measure_nft_after(self.from, &nft, evm);

      tracing::info!(
         "measure_after_diffs took {} ms",
         time.elapsed().as_millis()
      );

      MeasuredDiffs {
         before_handle: self.before_handle,
         tokens,
         candidates,
         nft,
         after: AfterState {
            tokens: after_tokens,
            approvals: after_approvals,
            nft: after_nft,
         },
         extras_handle,
      }
   }
}

/// The contracts an exact watch names, plus the call target the logs will add anyway.
///
/// The target is kept so a flow that swaps through a token the caller did not list still sees its row: the
/// log addresses are folded in at measure time regardless of the watch.
fn collect_watched(tokens: &[Address], interact_to: Address) -> Vec<Address> {
   let mut out: Vec<Address> = tokens.iter().copied().filter(|token| !token.is_zero()).collect();

   if !interact_to.is_zero() && !out.contains(&interact_to) {
      out.push(interact_to);
   }

   out
}

/// The allowance candidates an exact watch names, as written.
///
/// The kind is the caller's to state and never inferred here: where an allowance lives is a property of
/// the flow, not of the spender. A swap's `approve` writes the token's own `allowance` for Permit2 as
/// the spender, while the router's spending right is an entry in the permit registry — so reading
/// "spender == Permit2 means the registry" mixes the two up in both directions, and the pair a flow
/// named then returns "unchanged" from a contract that never held the number.
fn watched_allowances(approvals: &[ApprovalCandidate]) -> Vec<ApprovalCandidate> {
   approvals
      .iter()
      .filter(|cand| !cand.token.is_zero() && !cand.spender.is_zero())
      .copied()
      .collect()
}

/// A [`DiffProbe`] measured against a finished simulation.
pub struct MeasuredDiffs {
   before_handle: Option<tokio::task::JoinHandle<BeforeState>>,
   tokens: Vec<Address>,
   candidates: Vec<ApprovalCandidate>,
   nft: NftRequest,
   after: AfterState,
   extras_handle: Option<tokio::task::JoinHandle<BeforeState>>,
}

impl MeasuredDiffs {
   /// Await the "before" fetches and turn them into signer diffs.
   pub async fn resolve(
      self,
      ctx: ZeusCtx,
      chain: ChainId,
      native_before: U256,
      native_after: U256,
   ) -> Result<(BalanceDiff, ApprovalDiff), anyhow::Error> {
      let mut before = BeforeState::empty();

      if let Some(handle) = self.before_handle {
         let pre = handle.await.map_err(|e| anyhow!("before-state: {e}"))?;
         before.merge(pre);
      }

      if let Some(handle) = self.extras_handle {
         let extra = handle.await.map_err(|e| anyhow!("before-state extras: {e}"))?;
         before.merge(extra);
      }

      let raw = combine_diffs(
         &self.tokens,
         &self.candidates,
         &self.nft,
         before,
         self.after,
      );

      Ok(resolve_raw_diffs(ctx, chain.id(), native_before, native_after, raw).await)
   }
}

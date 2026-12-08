//! Infer the primary user-facing intent from a decoded transaction.
//!
//! Decode produces hop-level / atomic [`DecodedEvent`]s; this module ranks and
//! composes them into a single main event for notifications, history, and confirm UI.

use super::analysis::TransactionAnalysis;
use super::events::{
   DecodedEvent, SwapParams, TransferParams, UniswapPositionParams, UnshieldParams,
};
use crate::{ZeusCtx, types::Dapp};
use zeus_eth::{
   alloy_primitives::U256,
   currency::{Currency, NativeCurrency},
   utils::NumericValue,
};

impl TransactionAnalysis {
   /// Try to infer the main event from the analysis.
   ///
   /// If [`Self::set_main_event`] was used, that override wins.
   pub fn infer_main_event(&self, ctx: ZeusCtx, chain: u64) -> DecodedEvent {
      if let Some(event) = self.main_event_override() {
         return event;
      }

      // Priority table (high → low). Keep protocol-agnostic kinds so new
      // bridges/swaps plug in without rewriting ranking.

      // EOA Delegate gets the highest priority, some dapps delegate EOAs
      // nowdays as the default to execute batch transactions.
      if self.eoa_delegates_len() == 1 {
         return DecodedEvent::EOADelegate(self.eoa_delegates()[0].clone());
      }

      if self.shield_len() == 1 {
         return DecodedEvent::Shield(self.shields()[0].clone());
      }

      if self.unshield_len() == 1 {
         return DecodedEvent::Unshield(self.unshields()[0].clone());
      }

      // ETH Transfer (no logs / empty calldata path)
      if self.is_native_transfer() {
         return compose_native_transfer(self, ctx, chain);
      }

      // Simple single-event txs
      if self.decoded_events() == 1 && self.erc20_transfers_len() == 1 {
         return DecodedEvent::Transfer(self.erc20_transfers()[0].clone());
      }

      // A Uniswap V3 position op outranks the NFT transfer that always accompanies it: `mint` and
      // `burn` on the position manager emit the position NFT's `Transfer` *plus*
      // `IncreaseLiquidity`/`DecreaseLiquidity`, so the two events are one intent — and the intent
      // worth showing is the liquidity change, not the minting of the receipt token. The guard is
      // deliberately the ops alone: `decoded_events() == 1` here is exactly what would push every
      // add/remove liquidity into `Other`.
      //
      // The ops are read as one operation rather than counted, because a removal is one call that
      // decodes to two of them — see `position_op_intent`.
      if let Some(op) = position_op_intent(&self.positions_ops()) {
         return DecodedEvent::UniswapPositionOperation(op);
      }

      // NFT transfer / mint / burn. Like the fungible transfer above it is a simple
      // transaction with nothing to compose, and without a case here it ranks as `Other` — which is
      // what "Unknown Interaction" is. An ERC-1155 batch decodes to one event per id: the first is the
      // main one, and the confirm window lists the rest.
      let nft_transfers = self.nft_transfers();
      if let Some(first) = nft_transfers.first() {
         return DecodedEvent::NftTransfer(first.clone());
      }

      // NFT approval, per token or collection-wide. Guarded like its ERC-20 counterpart below: an
      // approval is only the headline of a transaction that does nothing else, so a shield that
      // happens to include a `setApprovalForAll` stays a shield.
      if self.decoded_events() == 1 && self.nft_approvals_len() == 1 {
         return DecodedEvent::NftApprove(self.nft_approvals()[0].clone());
      }

      if self.decoded_events() == 1 && self.token_approvals_len() == 1 {
         return DecodedEvent::TokenApprove(self.token_approvals()[0].clone());
      }

      if self.decoded_events() == 1 && self.permits_len() == 1 {
         return DecodedEvent::Permit(self.permits()[0].clone());
      }

      if self.decoded_events() == 1 && self.eth_wraps_len() == 1 {
         return DecodedEvent::WrapETH(self.eth_wraps()[0].clone());
      }

      if self.decoded_events() == 1 && self.weth_unwraps_len() == 1 {
         return DecodedEvent::UnwrapWETH(self.weth_unwraps()[0].clone());
      }

      if self.bridges_len() == 1 {
         return DecodedEvent::Bridge(self.bridges()[0].clone());
      }

      // Single swap hop
      if self.swaps_len() == 1 {
         return DecodedEvent::SwapToken(compose_single_swap(self));
      }

      // Multi-hop swap composition
      if self.swaps_len() > 1
         && let Some(params) = compose_multi_hop_swap(self)
      {
         return DecodedEvent::SwapToken(params);
      }

      DecodedEvent::Other
   }

   /// Resolve the Unshield that matches a known Zeus-originated intent.
   ///
   /// Bundler `handleOps` receipts are not 1:1 with a single Railgun unshield:
   /// UserOp-scoped logs may omit the validation-phase `Unshield` event, and the
   /// included transaction may contain other UserOps. Ranking then returns
   /// [`DecodedEvent::Other`]. This keeps the known intent (and broadcast fee
   /// metadata that never appears as a public ERC-20 transfer).
   pub fn resolve_unshield_event(&self, known: UnshieldParams) -> DecodedEvent {
      let unshields = self.unshields();
      let mut params = match unshields.as_slice() {
         [] => known.clone(),
         [only] => only.clone(),
         many => many
            .iter()
            .find(|got| unshield_matches_known(got, &known))
            .cloned()
            .unwrap_or_else(|| known.clone()),
      };

      // Broadcast fee is a private note, not recoverable from public logs.
      params.is_self_broadcast = known.is_self_broadcast;
      params.fee_token = known.fee_token.clone();
      params.broadcaster_fee = known.broadcaster_fee.clone();
      params.broadcaster_fee_usd = known.broadcaster_fee_usd.clone();

      // Unwrap-to-ETH unshields to the ephemeral SA; confirm/history show the
      // user-selected recipient.
      if known.recipient != params.recipient {
         params.recipient = known.recipient;
      }

      DecodedEvent::Unshield(params)
   }

   /// Stored override from [`Self::set_main_event`], if any.
   fn main_event_override(&self) -> Option<DecodedEvent> {
      self.main_event_opt().cloned()
   }
}

/// The single Uniswap position op that carries the transaction's intent, if these ops describe one
/// operation.
///
/// A V3 removal is one call that emits two ops: `DecreaseLiquidity`, and the `Collect` carrying the
/// amounts actually returned, which the per-log pass decodes into an op of its own. A removal
/// therefore arrives as a decrease plus collections where an add arrives as a single op — so
/// requiring exactly one op sent every removal past the position rung, to the position NFT's own
/// `Transfer` (burned on a full removal, headlined "NFT Burn") or, when the position is only partly
/// removed, to `Other` ("Unknown Interaction").
///
/// A dapp batch can change more than one position: a rebalance removes liquidity from one and adds
/// to another, and the decoder pushes one op per liquidity change, so both legs arrive together.
/// The transaction is still a position operation and the leg worth headlining is the one that
/// returns tokens to the user, so any non-empty change set yields an intent — the first decrease
/// when there is one, otherwise the first change. Preferring the decrease is what keeps a rebalance
/// off the position NFTs' own `Transfer` logs (the mint for the add, the burn of a full removal) and
/// stops it reading "NFT Mint"/"NFT Burn".
///
/// A lone collection with no change is an intent of its own. Multiple collections with no change, or
/// no ops at all, are left out deliberately: there is no single intent to name.
fn position_op_intent(ops: &[UniswapPositionParams]) -> Option<UniswapPositionParams> {
   let changes: Vec<&UniswapPositionParams> =
      ops.iter().filter(|op| !op.op_is_collect_fees()).collect();

   // No liquidity change: a collection on its own is the intent.
   if changes.is_empty() {
      return (ops.len() == 1).then(|| ops[0].clone());
   }

   // Any change set is one intent. Prefer the removal leg — the tokens coming back to the user —
   // and fall back to the first change (an add) when the batch only adds.
   changes
      .iter()
      .find(|op| op.op_is_decrease_liquidity())
      .or_else(|| changes.first())
      .map(|op| (*op).clone())
}

fn unshield_matches_known(got: &UnshieldParams, known: &UnshieldParams) -> bool {
   let same_token = got.token_data.tokenAddress == known.token_data.tokenAddress;
   if !same_token {
      return false;
   }
   got.recipient == known.recipient || got.amount_wei == known.amount_wei
}

fn compose_native_transfer(
   analysis: &TransactionAnalysis,
   ctx: ZeusCtx,
   chain: u64,
) -> DecodedEvent {
   let native: Currency = NativeCurrency::from(chain).into();
   let amount = NumericValue::format_wei(analysis.value, native.decimals());
   let amount_usd = ctx.get_currency_value_for_amount(amount.f64(), &native);

   DecodedEvent::Transfer(TransferParams {
      currency: native,
      amount,
      amount_usd: Some(amount_usd),
      real_amount_sent: None,
      real_amount_sent_usd: None,
      sender: analysis.sender,
      recipient: analysis.interact_to,
   })
}

fn compose_single_swap(analysis: &TransactionAnalysis) -> SwapParams {
   let erc20_transfers = analysis.erc20_transfers();
   let mut params = analysis.swaps()[0].clone();

   apply_eth_weth_abstraction(analysis, &mut params);

   if params.output_currency.is_erc20() {
      enrich_swap_received_from_transfers(analysis, &mut params, &erc20_transfers);
   }

   params
}

/// Fold multiple pool hops into one user-facing swap (first in → last out).
fn compose_multi_hop_swap(analysis: &TransactionAnalysis) -> Option<SwapParams> {
   let swaps = analysis.swaps();
   let swaps_len = swaps.len();
   if swaps_len < 2 {
      return None;
   }

   let erc20_transfers = analysis.erc20_transfers();
   let mut params = SwapParams {
      dapp: Dapp::Uniswap,
      sender: analysis.sender,
      ..Default::default()
   };

   for (i, swap) in swaps.iter().enumerate() {
      let is_first = i == 0;
      let is_last = i == swaps_len - 1;

      if is_first {
         let mut input = swap.input_currency.clone();
         if input.is_native_wrapped() && analysis.value > U256::ZERO {
            input = NativeCurrency::from(analysis.chain).into();
         }
         params.input_currency = input;
         params.amount_in = swap.amount_in.clone();
         params.amount_in_usd = swap.amount_in_usd.clone();
      }

      if is_last {
         let mut output = swap.output_currency.clone();
         if output.is_native_wrapped() && analysis.weth_unwraps_len() == 1 {
            output = NativeCurrency::from(analysis.chain).into();
         }
         params.output_currency = output;

         if params.output_currency.is_erc20() {
            enrich_swap_received_from_transfers(analysis, &mut params, &erc20_transfers);
         } else {
            params.received = swap.received.clone();
            params.received_usd = swap.received_usd.clone();
         }
      }
   }

   Some(params)
}

fn apply_eth_weth_abstraction(analysis: &TransactionAnalysis, params: &mut SwapParams) {
   if params.input_currency.is_native_wrapped() && analysis.value > U256::ZERO {
      params.input_currency = NativeCurrency::from(analysis.chain).into();
   }

   if params.output_currency.is_native_wrapped() && analysis.weth_unwraps_len() == 1 {
      params.output_currency = NativeCurrency::from(analysis.chain).into();
   }
}

fn enrich_swap_received_from_transfers(
   analysis: &TransactionAnalysis,
   params: &mut SwapParams,
   erc20_transfers: &[TransferParams],
) {
   if let Some(onchain) = analysis.onchain_swap_received() {
      params.received = onchain.amount.clone();
      params.received_usd = onchain.amount_usd.clone();
      params.recipient = Some(analysis.sender);
      return;
   }

   let output = params.output_currency.address();
   // Last output-token transfer to the sender is the post-tax amount the user got.
   // Earlier logs are typically buy-tax (pair → token) or router hops.
   if let Some(transfer) = erc20_transfers.iter().rev().find(|transfer| {
      transfer.currency.address() == output && transfer.recipient == analysis.sender
   }) {
      params.received = transfer.amount.clone();
      params.received_usd = transfer.amount_usd.clone();
      params.recipient = Some(transfer.recipient);
   }
}

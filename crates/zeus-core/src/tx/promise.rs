//! What a transaction promised to do, carried to the confirmation so the simulation can be read against it.
//!
//! A flow builds its calldata and simultaneously knows the bargain it is asking the wallet to strike: this
//! much leaves, at least this much arrives, and the quote that promised it. Nothing else in the pipeline
//! knows those numbers — the analysis can say what moved, never what was wanted — which is why a transfer
//! tax or a bad route can only be noticed by comparing the two.
//!
//! The promise is deliberately **values, not policy**: it says what was asked for, never what is acceptable.
//! Whether a shortfall is a refusal is the grant's business, and it is decided in one place: `review` and
//! the agent's `authorise`.

use serde::{Deserialize, Serialize};
use zeus_eth::{currency::Currency, utils::NumericValue};

/// One side of a trade: a currency and an amount of it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Amount {
   pub currency: Currency,
   pub amount: NumericValue,
}

impl Amount {
   pub fn new(currency: Currency, amount: NumericValue) -> Self {
      Self { currency, amount }
   }
}

/// What a flow asked of the chain, in the terms the user and the agent were promised.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TxPromise {
   /// A swap: `input` leaves, the quote said `expected_out` arrives, and `floor` is the least the
   /// calldata will accept.
   Swap {
      input: Amount,
      output: Currency,
      expected_out: NumericValue,
      floor: NumericValue,
   },
   /// A bridge deposit: `input` leaves on this chain, `expected_out` of `output` is promised on the
   /// other one. `fee` is the bridge's own cut, which is part of the bargain rather than a loss.
   Bridge {
      input: Amount,
      output: Currency,
      expected_out: NumericValue,
      fee: Option<NumericValue>,
   },
   /// A transfer: `amount` is what the recipient is meant to receive.
   Transfer { amount: Amount },
   /// A shield: `amount` is what the caller asked to move, and `fee` is Railgun's own cut of it — the note
   /// that arrives is the two less the fee, which is the shape a bridge's deposit already has.
   Shield {
      amount: Amount,
      fee: Option<NumericValue>,
   },
   /// An unshield: `amount` is what the caller asked to withdraw, and `fee` is Railgun's own cut of it —
   /// taken before the withdrawal, so the recipient receives the two less the fee.
   Unshield {
      amount: Amount,
      fee: Option<NumericValue>,
   },
}

impl TxPromise {
   /// The currency the promise is measured in: what the wallet is meant to end up holding.
   ///
   /// It is the arrival side for every flow — a swap's output token, a transfer's and a shield's own token,
   /// a bridge's destination token. A shortfall is always a shortfall of this.
   pub fn output_currency(&self) -> &Currency {
      match self {
         Self::Swap { output, .. } | Self::Bridge { output, .. } => output,
         Self::Transfer { amount }
         | Self::Shield { amount, .. }
         | Self::Unshield { amount, .. } => &amount.currency,
      }
   }

   /// What was promised to arrive, in `output_currency`.
   pub fn expected_out(&self) -> &NumericValue {
      match self {
         Self::Swap { expected_out, .. } | Self::Bridge { expected_out, .. } => expected_out,
         Self::Transfer { amount }
         | Self::Shield { amount, .. }
         | Self::Unshield { amount, .. } => &amount.amount,
      }
   }

   /// What it costs — the input side, for the USD leg of the review.
   ///
   /// Only a trade has two sides. A transfer, a shield and an unshield move one asset and trade nothing, so
   /// their weight is the amount itself and there is no ratio to take.
   pub fn input(&self) -> Option<&Amount> {
      match self {
         Self::Swap { input, .. } | Self::Bridge { input, .. } => Some(input),
         Self::Transfer { .. } | Self::Shield { .. } | Self::Unshield { .. } => None,
      }
   }

   /// The fee the bargain already allows: a bridge's own cut, or Railgun's on a shield or an unshield.
   ///
   /// The review takes it off the promise before comparing, so a flow that legitimately pays it is not
   /// read as arriving short — and a flow that arrives short *past* it still is. A bridge's fee is also
   /// bounded on its own, because it is stated as the difference the output already excludes.
   pub fn fee(&self) -> Option<&NumericValue> {
      match self {
         Self::Bridge { fee, .. } | Self::Shield { fee, .. } | Self::Unshield { fee, .. } => {
            fee.as_ref()
         }
         _ => None,
      }
   }

   /// The least the calldata will accept, for the one promise that carries a floor.
   ///
   /// A swap states this separately from its quote: the quote is what the route promised, the floor is
   /// what the signed calldata will actually accept, and the difference is the loss a sandwich can take
   /// after the confirmation closes.
   pub fn floor(&self) -> Option<&NumericValue> {
      match self {
         Self::Swap { floor, .. } => Some(floor),
         _ => None,
      }
   }
}

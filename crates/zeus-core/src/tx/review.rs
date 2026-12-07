//! Reading a simulation against the promise it was asked to keep.
//!
//! The confirmation holds two things that never meet anywhere else: what the flow promised, and what the fork
//! says actually happens. This is where they are compared, and it is deliberately pure — no chain, no window,
//! no clock — so the numbers a refusal quotes are the numbers a test can check.
//!
//! Two measures come out of it, and they answer different questions:
//!
//! * **Price impact** — what the trade loses against the market, in USD, from the input side to the output
//!   side. This is the figure the swap page shows a human, and it only exists when both legs are priced.
//! * **Shortfall** — how much of what was promised actually arrives, in the token's own units. It needs no
//!   price at all, which is what makes it the guard for a token nobody quotes.
//!
//! Neither includes gas: the simulated native delta carries no fee (the EVM runs with fee checks off) and the
//! cost is priced separately as `tx_cost_usd`, exactly as the swap page's own `calc_price_impact` does.

use super::analysis::TransactionAnalysis;
use super::promise::TxPromise;
use serde::{Deserialize, Serialize};
use zeus_eth::currency::Currency;
use zeus_eth::utils::NumericValue;

/// How the simulation read against the promise.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SimReview {
   /// What the input leg is worth, when the app has a price for it.
   pub usd_in: Option<NumericValue>,
   /// What the arriving amount is worth, when it has one.
   pub usd_out: Option<NumericValue>,
   /// `1 - usd_out/usd_in` in basis points. `None` when either leg is unpriced, or the trade has one side.
   pub price_impact_bps: Option<u16>,
   /// `1 - measured/expected` in basis points, in the currency's units. `None` when nothing was measured.
   pub shortfall_bps: Option<u16>,
   /// The bridge's own cut, excluded from the comparison because it is part of the bargain.
   pub fee_bps: Option<u16>,
   /// Currencies the review needed a price for and did not get. A grant that refuses an unpriced output reads
   /// this; nothing here is ever reported as a zero dollar amount.
   pub unpriced: Vec<Currency>,
   /// Whether any amount was measured at all. A flow that has not been taught to report one reads as
   /// "nothing measured" rather than "nothing arrived".
   pub measured: bool,
}

impl SimReview {
   /// Whether the review can be enforced: at least one of the two measures was computed.
   pub fn is_complete(&self) -> bool {
      self.price_impact_bps.is_some() || self.shortfall_bps.is_some()
   }

   /// Whether the review has an answer to give about what arrives.
   ///
   /// Two ways to have one, and a grant's ceiling needs either: an amount the flow or the diff measured, or
   /// a ratio the promise's own two legs already state. A promise whose legs both have a price and whose
   /// arrival nobody measured has neither — and that is the one case a ceiling must refuse rather than pass,
   /// because "nothing was measured" reads identically to "nothing was lost" once the numbers are gone.
   pub fn arrives(&self) -> bool {
      self.measured || self.is_complete()
   }
}

/// Read a simulation against the promise.
///
/// `price` answers the USD price of a currency, or `None` when the app has none. It is a parameter rather
/// than the context so this stays pure — and so a test can price a token that no pool quotes.
pub fn review(
   promise: &TxPromise,
   analysis: &TransactionAnalysis,
   price: impl Fn(&Currency) -> Option<NumericValue>,
) -> SimReview {
   // What the review could not price is said whether or not anything was measured: a leg nobody can price
   // is what a grant refuses on, and a promise that measured nothing must still report it rather than look
   // like a trade whose output happened to be free.
   let mut out = SimReview {
      unpriced: unpriced_of(promise, &price),
      ..SimReview::default()
   };

   let output = promise.output_currency();
   let expected = promise.expected_out();

   // What arrived. See [`measured_out`]: the gate asks the same function, so the amount it refuses on is
   // the one this review refused on.
   let Some(measured) = measured_out(promise, analysis) else {
      // Nothing measured: say so instead of reviewing a zero.
      return out;
   };

   out.measured = true;

   // Units first: this needs no price and is what a token with no quote is still held to.
   out.shortfall_bps = shortfall_bps(expected, &measured, promise.fee());

   // USD second: both legs, or neither.
   let usd_out = price(output).map(|price| NumericValue::value(measured.f64(), price.f64()));
   let usd_in = promise.input().and_then(|input| {
      price(&input.currency).map(|price| NumericValue::value(input.amount.f64(), price.f64()))
   });

   out.usd_out = usd_out.filter(|value| !value.is_zero());
   out.usd_in = usd_in.filter(|value| !value.is_zero());

   if let (Some(input), Some(output)) = (&out.usd_in, &out.usd_out) {
      out.fee_bps =
         promise.fee().zip(promise.input()).and_then(|(fee, _)| share_bps(fee, expected));

      let fee_usd = promise
         .fee()
         .zip(price(promise.output_currency()))
         .map(|(fee, price_of_output)| NumericValue::value(fee.f64(), price_of_output.f64()))
         .filter(|fee| !fee.is_zero());

      out.price_impact_bps = price_impact_bps(input.f64(), output.f64(), fee_usd.as_ref());
   }

   out
}

/// Read a simulation against its promise, priced from the app's own table.
///
/// The gate and the record ask the same question, so they ask it the same way. A currency the app does not
/// quote is `None` rather than zero: a zero would make every unpriced leg look like a free trade, which is
/// the opposite of what an unknown price means.
pub fn review_with(
   ctx: &crate::ZeusCtx,
   promise: &TxPromise,
   analysis: &TransactionAnalysis,
) -> SimReview {
   review(promise, analysis, |currency| {
      let usd = ctx.get_currency_price(currency);

      (!usd.is_zero()).then_some(usd)
   })
}

/// `1 - measured/expected` in basis points, less any fee the promise already allows.
///
/// A measurement at or above the promise is 0 rather than a negative: a trade that does better than its quote
/// has no shortfall.
fn shortfall_bps(
   expected: &NumericValue,
   measured: &NumericValue,
   fee: Option<&NumericValue>,
) -> Option<u16> {
   if expected.f64() <= 0.0 || !expected.f64().is_finite() {
      return None;
   }

   // The fee the bargain already allows comes off the promise before the two are compared.
   let allowed = fee.map(|fee| fee.f64()).unwrap_or(0.0);
   let promised = expected.f64() - allowed;

   if promised <= 0.0 {
      // The fee the bargain allows has eaten the whole promise, so what was promised to arrive is
      // nothing. "No answer" is how a ceiling gets bypassed — the gate reads an absent shortfall as a
      // clean bill — so a measurement against a promise of zero is a total shortfall, not an
      // unenforceable one.
      return Some(u16::MAX);
   }

   let shortfall = (1.0 - (measured.f64() / promised)) * 10_000.0;

   Some(clamp_bps(shortfall))
}

/// `1 - usd_out/(usd_in - fee)` in basis points, with the bridge's own cut taken off the spend first.
///
/// The fee arrives already valued, in the currency it is actually paid in, rather than as a basis-point
/// share of the input: a cut of the destination amount is not a share of what the input leg is worth, and
/// only the dollar figure is the same quantity on both sides.
fn price_impact_bps(usd_in: f64, usd_out: f64, fee_usd: Option<&NumericValue>) -> Option<u16> {
   if usd_in <= 0.0 || !usd_in.is_finite() {
      return None;
   }

   // The fee is part of the bargain, so the denominator is what the trade actually had to spend.
   let spend = usd_in - fee_usd.map_or(0.0, |fee| fee.f64());

   if spend <= 0.0 {
      return None;
   }

   let impact = (1.0 - (usd_out / spend)) * 10_000.0;

   Some(clamp_bps(impact))
}

/// One amount as a share of another, in basis points.
fn share_bps(part: &NumericValue, whole: &NumericValue) -> Option<u16> {
   if whole.f64() <= 0.0 {
      return None;
   }

   Some(clamp_bps((part.f64() / whole.f64()) * 10_000.0))
}

/// Basis points, saturating and never negative — an improvement is 0, not a credit.
fn clamp_bps(value: f64) -> u16 {
   if !value.is_finite() {
      return 0;
   }

   value.clamp(0.0, f64::from(u16::MAX)) as u16
}

/// The amount the review measured as arriving, in the promise's own units.
///
/// The flow's own measurement wins; otherwise the analysis' diff for the output currency, which is what
/// every flow that goes through `analyse` already carries. The gate asks this rather than reading
/// `measured_out` itself: the diff fallback is the whole point of the promise for a flow that states one
/// without measuring, and a refusal that re-demanded the field would authorise exactly that flow.
pub fn measured_out(promise: &TxPromise, analysis: &TransactionAnalysis) -> Option<NumericValue> {
   analysis
      .measured_out
      .clone()
      .or_else(|| diff_of(analysis, promise.output_currency()))
}

/// The analysis' own change for a currency, when the flow did not measure it itself.
fn diff_of(analysis: &TransactionAnalysis, currency: &Currency) -> Option<NumericValue> {
   let change = analysis
      .balance_diff
      .tokens
      .iter()
      .find(|change| &change.currency == currency)
      .or_else(|| {
         analysis
            .balance_diff
            .native
            .as_ref()
            .filter(|change| &change.currency == currency)
      })?;

   change.is_increase().then(|| change.abs_delta())
}

/// Which of the currencies the review wanted a price for and did not get.
fn unpriced_of(
   promise: &TxPromise,
   price: &impl Fn(&Currency) -> Option<NumericValue>,
) -> Vec<Currency> {
   // Only a trade has two legs to weigh, and only the ratio between them needs a dollar figure. A
   // transfer, a shield and an unshield move one asset, so their shortfall is measured in that asset's
   // own units and no ceiling of theirs becomes unenforceable for want of a price. Refusing them for one
   // would stop a token the app has no market for from ever leaving the wallet, which is a bound the
   // grant never asked for.
   let Some(input) = promise.input() else {
      return Vec::new();
   };

   let wanted = [promise.output_currency().clone(), input.currency.clone()];

   wanted.into_iter().filter(|currency| price(currency).is_none()).collect()
}

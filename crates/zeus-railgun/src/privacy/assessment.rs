//! Scoring a requested unshield amount against the pool's recent deposits.
//!
//! This is a Rust port of the engine in [railcheck](https://github.com/ddddubbby/railcheck) (MIT),
//! which asks the same question for RAILGUN withdrawals on Ethereum. Two independent things make an
//! amount stand out, and the worse of the two is the verdict:
//!
//! - **Nothing is in its size range.** An amount nobody else uses is one of a kind whatever the sums
//!   say, so how many deposits sit within ±1% and ±10% of it scores on its own ([`crowd_score`]).
//! - **Something adds up to it.** A withdrawal is linked to a deposit when the amount *is* that
//!   deposit, or a small sum of them: the scorer looks for 1-, 2- and 3-deposit subsets that add up
//!   to the requested amount and weights them by how many such subsets the pool admits (a pool of
//!   10,000 deposits where thousands of combinations add up to your amount hides you; a pool of
//!   10,000 where only one deposit does not). That is railcheck's posterior, kept as it is,
//!   crowding term included.
//!
//! They are separate exposures because neither answers the other: a crowd does not stop an amount
//! from pointing at one deposit, and a common size is still worth flagging when nothing sums to it.
//!
//! What differs from railcheck, and why:
//!
//! - railcheck asks the user three questions (address reuse, prior transfers, withdrawing the rest
//!   of a partly withdrawn deposit) and puts a floor under the score from the answers. Zeus has the
//!   user's own history, so [`user_exposure`] *computes* those answers from it.
//! - railcheck's pool stores amounts rounded to nano-ETH, so its match tolerance is `±5000`
//!   nano-ETH. Zeus keeps full wei, so the tolerance here is relative (`1e-9`): it only has to
//!   absorb rounding, not a lossy store.
//! - railcheck scores the posterior alone, and its crowding term only ever dilutes a match, so an
//!   amount that nothing matches and nothing comes near used to score zero — read as safe, directly
//!   above a sentence saying nothing was within 10% of it. The crowd is a score of its own here.
//! - The suggestion search tries smaller amounts, as railcheck does, but takes one only when it
//!   reads [`RiskBand::Low`] on that scale, rather than merely matching nothing.

use std::cmp::Ordering;
use std::collections::HashSet;

use crate::privacy::activity::Deposit;

/// The protocol-activity window both halves of a check run over.
///
/// 180 days is railcheck's window, and it is a judgement call, not a derivation: long enough that a
/// withdrawal is judged against a season of deposits, short enough that the pool still resembles
/// what an observer would compare against today.
pub const ACTIVITY_WINDOW_SECONDS: u64 = 180 * 86_400;

/// How many matching sets the UI is given to show.
pub const MATCH_LIMIT: usize = 5;

/// The crowd the verdict is calibrated around: this many *effective* neighbours (see
/// [`CROWD_TIGHT_WEIGHT`]) is where the score sits mid-scale. It takes several times as many
/// neighbours for an amount to read [`RiskBand::Low`], because the falloff either side is quadratic.
const CROWD_FLOOR: usize = 20;

/// What one deposit inside 1% of the amount is worth against one inside 10%: ten of them. Both bands
/// answer "does this size look like the pool's?", and "someone withdrew this exact size" blurs far
/// better than "someone withdrew something in this ballpark".
const CROWD_TIGHT_WEIGHT: f64 = 10.0;

/// Combination weights, smallest set first: railcheck's.
const SET_WEIGHTS: [f64; 3] = [0.25, 0.1, 0.05];

/// Percentages of the requested amount to try when looking for a safer one, in order.
const SAFER_PERCENTAGES: [u64; 21] = [
   90, 85, 80, 75, 70, 89, 88, 87, 86, 84, 83, 82, 81, 79, 78, 77, 76, 74, 73, 72, 71,
];

/// A per-deposit posterior at or above this (in percent) is worth reporting as a match.
const REPORTABLE_PERCENT: f64 = 6.0;

/// The match tolerance, relative to the requested amount: one part in a billion, never below a wei.
///
/// A tolerance exists to absorb rounding, and the only rounding left here is the caller's own
/// arithmetic — the pool is compared in full wei. A deposit that differs by more than this is a
/// different amount, which is the whole point of the check.
const RELATIVE_TOLERANCE: i128 = 1_000_000_000;

/// The largest a suggested amount is rounded down to: four decimals, as railcheck reports it.
const SUGGESTION_DECIMALS: u8 = 4;

/// The unit fraction standing in for railcheck's absolute match tolerance: a hundred-thousandth of
/// the asset's whole unit.
///
/// railcheck's pool rounds amounts to nano-ETH, so its tolerance is an absolute figure; expressed
/// here against the asset's whole unit, it means the same thing for a 6-decimal token as for an
/// 18-decimal one. This is only that fraction — the factor that turns it into a floor belongs to
/// [`dust_leg`], not to the divisor.
const DUST_LEG_DIVISOR: i128 = 100_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RiskBand {
   Low,
   Medium,
   High,
   Critical,
}

impl RiskBand {
   pub fn from_score(score: u8) -> Self {
      match score {
         0..=5 => Self::Low,
         6..=20 => Self::Medium,
         21..=50 => Self::High,
         _ => Self::Critical,
      }
   }

   pub fn label(&self) -> &'static str {
      match self {
         Self::Low => "Low",
         Self::Medium => "Medium",
         Self::High => "High",
         Self::Critical => "Critical",
      }
   }
}

#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PrivacyError {
   ZeroAmount,
   AmountTooLarge,
   NoRecentActivity(u64),
}

impl std::fmt::Display for PrivacyError {
   fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
      match self {
         Self::ZeroAmount => f.write_str("enter an amount more than zero"),
         Self::AmountTooLarge => f.write_str("this amount is too large to assess"),
         Self::NoRecentActivity(days) => {
            write!(
               f,
               "no deposits of this asset in the last {days} days"
            )
         }
      }
   }
}

impl std::error::Error for PrivacyError {
   fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
      match self {
         Self::ZeroAmount | Self::AmountTooLarge | Self::NoRecentActivity(_) => None,
      }
   }
}

/// What the user's own history says about the requested amount.
///
/// These are railcheck's questions with the answers read from the chain instead of asked: a wallet
/// that shields and then withdraws the same amount has already published the link to anyone watching
/// the pool, whatever the rest of the pool looks like.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UserExposure {
   /// The wallet's own shields in the window whose value is this amount.
   pub duplicate_shields: u32,
   /// The amount is what remains of a shield this wallet has already partly withdrawn.
   pub withdraws_remainder: bool,
}

impl UserExposure {
   /// The floor this puts under the score, on railcheck's scale: a duplicate deposit is the whole
   /// story (100), a split withdrawal is strong evidence (90), and otherwise the pool decides.
   pub fn floor(&self) -> u8 {
      if self.duplicate_shields > 0 {
         100
      } else if self.withdraws_remainder {
         90
      } else {
         0
      }
   }

   pub fn is_exposed(&self) -> bool {
      self.floor() > 0
   }
}

/// The matching deposits a withdrawal resembles, largest set last.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct MatchSets {
   pub singles: Vec<Deposit>,
   pub pairs: Vec<[Deposit; 2]>,
   pub triples: Vec<[Deposit; 3]>,
}

impl MatchSets {
   pub fn is_empty(&self) -> bool {
      self.len() == 0
   }

   pub fn len(&self) -> usize {
      self.singles.len() + self.pairs.len() + self.triples.len()
   }
}

/// How many deposits sit close to the requested size.
///
/// The exact-sum matches answer "could this be one deposit, or a sum of them?" — which is rare, and
/// silence there reads as reassurance. These answer "is this a common size at all?", which is the
/// question a slider amount always fails: a size nobody else uses stands out even when nothing adds
/// up to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Crowding {
   /// Deposits within ±1% of the amount.
   pub within_one_percent: u32,
   /// Deposits within ±10% of the amount.
   pub within_ten_percent: u32,
}

/// The verdict on one requested amount.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnshieldAmountAdvice {
   /// The risk the user is shown: the pool's score, floored by their own history.
   pub score: u8,
   /// The pool's score on its own, before the floor: the worse of the two below.
   pub amount_score: u8,
   /// The part of [`Self::amount_score`] the size range contributes — see [`crowd_score`].
   pub crowd_score: u8,
   /// The part the matching sets contribute: railcheck's posterior, in percent.
   pub match_score: u8,
   pub band: RiskBand,
   /// How many deposits of the asset the window held.
   pub pool_size: u32,
   /// Matching combinations by size: single deposits, pairs, triples.
   pub matches_by_size: [u32; 3],
   pub sets: MatchSets,
   /// How many deposits are near this size, whether or not any of them add up to it.
   pub crowding: Crowding,
   /// A smaller amount the pool hides better, when one was found.
   pub suggestion: Option<u128>,
   pub user: UserExposure,
}

impl UnshieldAmountAdvice {
   /// How many 1/2/3-deposit combinations add up to the amount.
   pub fn matches(&self) -> u32 {
      self.matches_by_size.iter().fold(0u32, |sum, count| sum.saturating_add(*count))
   }
}

/// Score `requested_wei` against `pool` (the protocol's deposits) and the wallet's own history.
///
/// `now_ts` decides the window: only deposits from the last [`ACTIVITY_WINDOW_SECONDS`] count, which
/// is also the only place the pool is trimmed to time — a caller may hand over a wider block range
/// than the window needs.
pub fn assess_amount(
   pool: &[Deposit],
   requested_wei: u128,
   decimals: u8,
   now_ts: u64,
   own_shields: &[Deposit],
   own_unshields: &[Deposit],
) -> Result<UnshieldAmountAdvice, PrivacyError> {
   let target = i128::try_from(requested_wei).map_err(|_| PrivacyError::AmountTooLarge)?;
   if target <= 0 {
      return Err(PrivacyError::ZeroAmount);
   }

   let start_ts = now_ts.saturating_sub(ACTIVITY_WINDOW_SECONDS);
   let window: Vec<Deposit> = pool
      .iter()
      .copied()
      .filter(|deposit| deposit.timestamp >= start_ts && deposit.timestamp < now_ts)
      .collect();

   if window.is_empty() {
      return Err(PrivacyError::NoRecentActivity(
         ACTIVITY_WINDOW_SECONDS / 86_400,
      ));
   }

   let scored = amount_score(&window, target, decimals);
   let user = user_exposure(own_shields, own_unshields, requested_wei, now_ts);
   let score = scored.score.max(user.floor());

   Ok(UnshieldAmountAdvice {
      score,
      amount_score: scored.score,
      crowd_score: scored.crowd_score,
      match_score: scored.match_score,
      band: RiskBand::from_score(score),
      pool_size: window.len().min(u32::MAX as usize) as u32,
      matches_by_size: scored.matches_by_size,
      sets: scored.sets,
      crowding: scored.crowding,
      suggestion: safer_amount(&window, target, decimals, scored.score),
      user,
   })
}

/// What the wallet's own history says about `requested_wei`.
///
/// Only the window matters for the deposit being repeated — an amount shielded years ago and never
/// withdrawn is not the link an observer is looking at today — while a partial withdrawal is judged
/// against the shield it came out of, whenever that was.
pub fn user_exposure(
   own_shields: &[Deposit],
   own_unshields: &[Deposit],
   requested_wei: u128,
   now_ts: u64,
) -> UserExposure {
   let Ok(target) = i128::try_from(requested_wei) else {
      return UserExposure::default();
   };

   let tolerance = tolerance(target);
   let start_ts = now_ts.saturating_sub(ACTIVITY_WINDOW_SECONDS);

   let duplicate_shields = own_shields
      .iter()
      .filter(|deposit| deposit.timestamp >= start_ts && deposit.timestamp < now_ts)
      .filter(|deposit| within(deposit, target, tolerance))
      .count()
      .min(u32::MAX as usize) as u32;

   // The rest of a partly withdrawn shield: what is left after every earlier, smaller withdrawal of
   // the same asset from this wallet. Only shields larger than each withdrawal count — a withdrawal
   // larger than the shield cannot have come out of it.
   let mut withdraws_remainder = false;
   for shield in own_shields.iter().filter(|deposit| deposit.amount_wei > 0) {
      let Some(value) = shield.amount_i128() else {
         continue;
      };
      let drawn: i128 = own_unshields
         .iter()
         .filter(|withdrawal| withdrawal.timestamp >= shield.timestamp)
         .filter_map(|withdrawal| withdrawal.amount_i128())
         .filter(|amount| *amount > 0 && *amount < value)
         .sum();

      if drawn <= 0 {
         continue;
      }

      let remaining = value.saturating_sub(drawn.min(value));
      if remaining > 0 && (target - remaining).abs() <= tolerance {
         withdraws_remainder = true;
         break;
      }
   }

   UserExposure {
      duplicate_shields,
      withdraws_remainder,
   }
}

/// A deposit is this amount, so far as rounding is concerned.
fn within(deposit: &Deposit, target: i128, tolerance: i128) -> bool {
   match deposit.amount_i128() {
      Some(amount) => (amount - target).abs() <= tolerance,
      None => false,
   }
}

/// The match tolerance for `target`: relative, never zero.
fn tolerance(target: i128) -> i128 {
   (target / RELATIVE_TOLERANCE).max(1)
}

/// The floor under a leg of a set: a part of a sum at or below this restates a smaller set rather
/// than being a set of its own.
///
/// The floor is twice the larger of two cuts. The first is a hundred-thousandth of the asset's whole
/// unit ([`DUST_LEG_DIVISOR`]), which scales with the asset's decimals so a 6-decimal token and an
/// 18-decimal one mean the same thing by it — but it scales only with the unit, not with the amount,
/// so for a 6-decimal token it is a flat ten wei however large the sum is. The second is the target's
/// own relative match tolerance ([`tolerance`]: `target / 1e9`, floored at one wei), which scales
/// with the amount — but on its own it collapses to a single wei for a tiny target, too fine to tell
/// a leg from rounding. Taking the larger keeps the floor meaningful at both ends.
///
/// The leading `2` is applied on top of whichever cut wins, not inside [`DUST_LEG_DIVISOR`]. Whether
/// the result reproduces railcheck's own floor is not established here; the value is deliberately
/// left as it is.
fn dust_leg(decimals: u8, target: i128) -> i128 {
   let unit = 10i128.saturating_pow(u32::from(decimals));
   2 * (unit / DUST_LEG_DIVISOR).max(tolerance(target))
}

/// The whole units `amount` is worth, for the crowd band.
fn whole_units(amount: i128, decimals: u8) -> f64 {
   amount as f64 / 10f64.powi(i32::from(decimals))
}

/// What the size range alone says: 0 when the amount is lost among neighbours, 100 when nothing
/// comes near it.
///
/// The two bands [`Crowding`] counts collapse into one number of *effective* neighbours, a deposit
/// inside 1% weighing [`CROWD_TIGHT_WEIGHT`] of one inside 10%, and [`CROWD_FLOOR`] is the knee the
/// score is calibrated at: there the amount is still exposed (the score sits at half), and the
/// quadratic falloff brings it down to [`RiskBand::Low`] several times that crowd later. Nothing
/// near an amount is therefore the worst case, which is what nothing summing to it cannot say.
fn crowd_score(crowding: Crowding) -> u8 {
   let tight = f64::from(crowding.within_one_percent);
   let loose = f64::from(crowding.within_ten_percent.saturating_sub(crowding.within_one_percent));
   let neighbours = tight + loose / CROWD_TIGHT_WEIGHT;

   let floor = CROWD_FLOOR as f64;
   let ratio = floor / (floor + neighbours);

   (100.0 * ratio * ratio).round().clamp(0.0, 100.0) as u8
}

struct Scored {
   /// The worse of the two exposures below.
   score: u8,
   /// What the size range alone scored: [`crowd_score`].
   crowd_score: u8,
   /// What the matching sets alone scored: the highest posterior, in percent.
   match_score: u8,
   /// Matching combinations by size: single deposits, pairs, triples.
   matches_by_size: [u32; 3],
   sets: MatchSets,
   crowding: Crowding,
}

/// railcheck's `amountScore` plus the crowd: the posterior per deposit, the two scores behind the
/// verdict, and the match table.
fn amount_score(pool: &[Deposit], target: i128, decimals: u8) -> Scored {
   let tolerance = tolerance(target);
   let high = target + tolerance;

   let mut sorted: Vec<Deposit> = pool
      .iter()
      .copied()
      .filter(|deposit| deposit.amount_i128().is_some_and(|amount| amount <= high))
      .collect();
   sorted.sort_by_key(|deposit| deposit.amount_wei);

   let amounts: Vec<i128> = sorted.iter().filter_map(Deposit::amount_i128).collect();
   let n = amounts.len();

   // One dust floor for the whole call: what a leg has to exceed to be part of a set of two or more,
   // for the count and for the sets that are listed.
   let dust = dust_leg(decimals, target);
   let counts = count_sets(&amounts, target, tolerance, dust);

   // How crowded the region around the amount is, against the whole pool: a withdrawal of a common
   // size is hidden by everyone else withdrawing the same size.
   let a = whole_units(target, decimals);
   let m = pool
      .iter()
      .filter_map(|deposit| deposit.amount_i128())
      .filter(|amount| {
         let value = whole_units(*amount, decimals);
         value >= 0.8 * a && value <= 1.25 * a
      })
      .count();
   let q = if pool.is_empty() || a <= 0.0 {
      1.0
   } else {
      (((1 + m) as f64 / pool.len() as f64) * 0.00001 / (0.45 * a)).min(1.0)
   };

   // The same neighbourhood `m` counts, reported instead of only weighted: symmetric bands, because
   // "within 10% of this amount" is a sentence the user can check, while `q`'s window is deliberately
   // not symmetric. An amount too small to have whole units has no neighbourhood to speak of.
   let near = |band: f64| -> u32 {
      pool
         .iter()
         .filter_map(|deposit| deposit.amount_i128())
         .filter(|amount| {
            let value = whole_units(*amount, decimals);
            value >= (1.0 - band) * a && value <= (1.0 + band) * a
         })
         .count()
         .min(u32::MAX as usize) as u32
   };
   let crowding = if a <= 0.0 {
      Crowding::default()
   } else {
      Crowding {
         within_one_percent: near(0.01),
         within_ten_percent: near(0.10),
      }
   };

   let choose = [
      n as f64,
      n as f64 * (n as f64 - 1.0) / 2.0,
      n as f64 * (n as f64 - 1.0) * (n as f64 - 2.0) / 6.0,
   ];
   let weights: [f64; 3] = std::array::from_fn(|i| {
      if choose[i] > 0.0 {
         SET_WEIGHTS[i] / choose[i]
      } else {
         0.0
      }
   });

   let denominator = 0.6 * q + (0..3).map(|k| counts.totals[k] as f64 * weights[k]).sum::<f64>();

   let posterior: Vec<f64> = (0..n)
      .map(|i| {
         if denominator > 0.0 {
            (0..3).map(|k| counts.counts[k][i] as f64 * weights[k]).sum::<f64>() / denominator
         } else {
            0.0
         }
      })
      .collect();

   let highest = posterior.iter().copied().fold(0.0, f64::max);
   let match_score = (100.0 * highest).round().clamp(0.0, 100.0) as u8;
   let crowd = crowd_score(crowding);

   // The worse of the two, because they are separate exposures: neighbours around the amount do not
   // stop it from pointing at one deposit, and a sum that adds up to it does not stop it from being
   // the only one of its size.
   let score = crowd.max(match_score);
   let matches_by_size = counts.totals.map(|total| total.min(u32::MAX as u64) as u32);
   let reportable = posterior.iter().any(|p| (100.0 * p).round() >= REPORTABLE_PERCENT);

   let sets = if reportable {
      match_sets(
         &sorted, &amounts, target, tolerance, dust, &posterior,
      )
   } else {
      MatchSets::default()
   };

   Scored {
      score,
      crowd_score: crowd,
      match_score,
      matches_by_size,
      sets,
      crowding,
   }
}

/// Count the 1-, 2- and 3-deposit subsets that sum to `target` within `tolerance`.
///
/// `amounts` must be ascending. railcheck's sliding-window scan, kept as it is: for each pair of
/// outer deposits the eligible third is a contiguous slice, so a moving lower bound and a running
/// difference array cover the range without enumerating it.
///
/// A single deposit can be matched on its own, but a set of two or more legs cannot use a leg at or
/// under `dust`: that sum restates a smaller set rather than being one, which is the rule
/// [`match_sets`] already applies to the sets it lists. Counting them anyway is what let a pool of
/// 1,212 deposits report 108,602 ways of matching one 0.018 withdrawal — 116 of those deposits are
/// 100 wei, and they paired and tripled with everything else.
fn count_sets(amounts: &[i128], target: i128, tolerance: i128, dust: i128) -> SetCounts {
   let n = amounts.len();
   let mut counts = [vec![0u64; n], vec![0u64; n], vec![0u64; n]];
   let mut totals = [0u64; 3];

   if n == 0 {
      return SetCounts { counts, totals };
   }

   let low = target - tolerance;
   let high = target + tolerance;

   // `amounts` is ascending, so the dust legs are its prefix and no leg of a pair or triple can come
   // from before this index.
   let real = amounts.partition_point(|amount| *amount <= dust);

   for i in 0..n {
      if amounts[i] >= low && amounts[i] <= high {
         counts[0][i] += 1;
         totals[0] += 1;
      }
   }

   for k in 2..=3usize {
      let mut diff = vec![0i64; n + 1];
      let outer = if k == 2 { 1 } else { n.saturating_sub(2) };

      for p in 0..outer {
         if k == 3 && amounts[p] <= dust {
            continue;
         }

         if k == 3 && p + 2 < n && amounts[p] + amounts[p + 1] + amounts[p + 2] > high {
            break;
         }

         let base = if k == 2 { 0 } else { amounts[p] };
         let mut lo = n;
         let mut hi = n as isize - 1;
         let mut j = if k == 2 { real } else { p + 1 };

         while j + 1 < n {
            if base + amounts[j] + amounts[j + 1] > high {
               break;
            }

            let min = low - base - amounts[j];
            let max = high - base - amounts[j];

            while lo > real && amounts[lo - 1] >= min {
               lo -= 1;
            }
            while hi >= 0 && amounts[hi as usize] > max {
               hi -= 1;
            }

            let start = (j + 1).max(lo);
            let count = if hi >= start as isize {
               (hi - start as isize + 1) as u64
            } else {
               0
            };

            if count > 0 {
               totals[k - 1] += count;
               counts[k - 1][j] += count;
               if k == 3 {
                  counts[k - 1][p] += count;
               }
               diff[start] += 1;
               diff[hi as usize + 1] -= 1;
            }

            j += 1;
         }
      }

      let mut running = 0i64;
      for i in 0..n {
         running += diff[i];
         if running > 0 {
            counts[k - 1][i] = counts[k - 1][i].saturating_add(running as u64);
         }
      }
   }

   SetCounts { counts, totals }
}

struct SetCounts {
   counts: [Vec<u64>; 3],
   totals: [u64; 3],
}

/// The matching sets to show: `limit` of them, smallest set first, most probable within a size.
fn match_sets(
   sorted: &[Deposit],
   amounts: &[i128],
   target: i128,
   tolerance: i128,
   dust: i128,
   posterior: &[f64],
) -> MatchSets {
   let n = amounts.len();
   let low = target - tolerance;
   let high = target + tolerance;
   let score = |index: usize| posterior.get(index).copied().unwrap_or(0.0);

   let mut table = SetTable::default();

   for i in 0..n {
      if amounts[i] >= low && amounts[i] <= high {
         table.push(vec![i], score(i), amounts, dust);
      }
   }

   let singles = table.sets.len();

   if singles < MATCH_LIMIT {
      for i in 0..n.saturating_sub(1) {
         let mut j = lower_bound(amounts, low - amounts[i], i + 1);
         while j < n && amounts[j] <= high - amounts[i] {
            table.push(vec![i, j], score(i) + score(j), amounts, dust);
            j += 1;
         }
      }
   }

   if table.sets.len() < MATCH_LIMIT {
      let mut order: Vec<usize> = (0..n).collect();
      order.sort_by(|a, b| score(*b).partial_cmp(&score(*a)).unwrap_or(Ordering::Equal));

      'outer: for i in order.iter().take(40) {
         for j in 0..n.saturating_sub(1) {
            if j == *i {
               continue;
            }

            let remainder_low = low - amounts[*i] - amounts[j];
            let remainder_high = high - amounts[*i] - amounts[j];
            if remainder_high < 0 {
               continue;
            }

            let mut k = lower_bound(amounts, remainder_low, j + 1);
            while k < n && amounts[k] <= remainder_high {
               if k != *i {
                  let mut indices = vec![*i, j, k];
                  indices.sort_by_key(|index| (amounts[*index], *index));
                  let rank = indices.iter().map(|index| score(*index)).sum();
                  table.push(indices, rank, amounts, dust);

                  if table.sets.len() >= MATCH_LIMIT * 8 {
                     break 'outer;
                  }
               }
               k += 1;
            }
         }
      }
   }

   table.finish(sorted, MATCH_LIMIT)
}

/// The candidate sets, before they are ordered, deduplicated and cut down to `limit`.
#[derive(Default)]
struct SetTable {
   sets: Vec<(Vec<usize>, f64, i128)>,
}

impl SetTable {
   fn push(&mut self, indices: Vec<usize>, rank: f64, amounts: &[i128], dust: i128) {
      // A sum with a dust part is a smaller set said twice: it is not a distinct match.
      if indices.len() > 1 && indices.iter().any(|index| amounts[*index] <= dust) {
         return;
      }
      let max = indices.iter().map(|index| amounts[*index]).max().unwrap_or(0);
      self.sets.push((indices, rank, max));
   }

   /// Smallest set first, then most probable, then largest — matching railcheck's order.
   fn finish(self, sorted: &[Deposit], limit: usize) -> MatchSets {
      let mut sets = self.sets;
      sets.sort_by(|a, b| {
         a.0.len()
            .cmp(&b.0.len())
            .then(b.1.partial_cmp(&a.1).unwrap_or(Ordering::Equal))
            .then(b.2.cmp(&a.2))
      });

      let mut seen = HashSet::new();
      let mut out = MatchSets::default();

      for (indices, _, _) in sets {
         let mut key = indices.clone();
         key.sort_unstable();
         if !seen.insert(key) {
            continue;
         }

         match indices.as_slice() {
            [i] => out.singles.push(sorted[*i]),
            [i, j] => out.pairs.push([sorted[*i], sorted[*j]]),
            [i, j, k] => out.triples.push([sorted[*i], sorted[*j], sorted[*k]]),
            _ => continue,
         }

         if out.len() >= limit {
            break;
         }
      }

      out
   }
}

/// The first index at or after `from` whose amount is `>= x`.
fn lower_bound(amounts: &[i128], x: i128, from: usize) -> usize {
   let mut lo = from.min(amounts.len());
   let mut hi = amounts.len();
   while lo < hi {
      let mid = (lo + hi) / 2;
      if amounts[mid] < x {
         lo = mid + 1;
      } else {
         hi = mid;
      }
   }
   lo
}

/// A smaller amount the pool hides better, or `None` when the requested amount is already common.
///
/// Only smaller amounts are offered: the user asked for this much, and a privacy tip is no reason to
/// take out more than they said. A candidate has to read [`RiskBand::Low`] on the whole scale — the
/// crowd around it *and* what adds up to it, the same judgement the row above it shows — because
/// anything short of that is an amount this check would still be warning about.
fn safer_amount(pool: &[Deposit], target: i128, decimals: u8, score: u8) -> Option<u128> {
   if RiskBand::from_score(score) == RiskBand::Low {
      return None;
   }

   let step = 10i128
      .saturating_pow(u32::from(
         decimals.saturating_sub(SUGGESTION_DECIMALS),
      ))
      .max(1);

   for percentage in SAFER_PERCENTAGES {
      let candidate = (target * i128::from(percentage) / 100 / step) * step;
      if candidate <= 0 {
         continue;
      }

      if RiskBand::from_score(amount_score(pool, candidate, decimals).score) == RiskBand::Low {
         return u128::try_from(candidate).ok();
      }
   }

   None
}

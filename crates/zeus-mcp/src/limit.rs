//! How often one credential may call.
//!
//! A token bucket per profile, refilled continuously: an agent that reads a portfolio ten times in a
//! minute is doing its job, and one that calls a thousand times is looping, so the budget is generous
//! and the answer says how long to wait rather than closing the door. It is deliberately per profile
//! rather than global — one harness misbehaving must not take the others' budget — and it is not an
//! authentication throttle, because a per-address limit on *failed* attempts would let any local process
//! lock the real agent out by guessing wrong.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use zeus_core::agent::AgentProfileId;

/// How many calls one profile may make per window.
pub const CALLS_PER_WINDOW: u32 = 120;

/// The window a full budget refills over.
pub const WINDOW: Duration = Duration::from_secs(60);

/// What one profile has left.
struct Bucket {
   tokens: f64,
   refilled_at: Instant,
}

/// A budget per credential.
pub struct RateLimiter {
   capacity: f64,
   per_second: f64,
   buckets: Mutex<HashMap<AgentProfileId, Bucket>>,
}

impl RateLimiter {
   pub fn new(calls: u32, window: Duration) -> Self {
      let capacity = f64::from(calls.max(1));
      let seconds = window.as_secs_f64().max(0.001);

      Self {
         capacity,
         per_second: capacity / seconds,
         buckets: Mutex::new(HashMap::new()),
      }
   }

   /// The budget a normal session gets.
   pub fn standard() -> Self {
      Self::new(CALLS_PER_WINDOW, WINDOW)
   }

   /// Take one call from `profile`'s budget, or say how long until there is one.
   pub fn check(&self, profile: &AgentProfileId, now: Instant) -> Result<(), Duration> {
      let mut buckets = self.buckets.lock().unwrap_or_else(|e| e.into_inner());

      let bucket = buckets.entry(profile.clone()).or_insert_with(|| Bucket {
         tokens: self.capacity,
         refilled_at: now,
      });

      let elapsed = now.saturating_duration_since(bucket.refilled_at);
      bucket.tokens = (bucket.tokens + elapsed.as_secs_f64() * self.per_second).min(self.capacity);
      bucket.refilled_at = now;

      if bucket.tokens >= 1.0 {
         bucket.tokens -= 1.0;
         return Ok(());
      }

      let missing = 1.0 - bucket.tokens;
      Err(Duration::from_secs_f64(missing / self.per_second))
   }
}

/// The budget in front of the routes that raise a window.
///
/// One entry per profile, holding both the attempts and the moment of the last ask, so a caller cannot
/// spend its attempts back to back. It is deliberately not keyed by commitment: a commitment is free to
/// mint, so a budget per commitment would bound nothing at all.
pub struct PairingGate {
   attempts: RateLimiter,
   /// When each profile last spent an attempt.
   spent_at: Mutex<HashMap<AgentProfileId, Instant>>,
   gap: Duration,
}

impl PairingGate {
   pub fn new(attempts: u32, window: Duration, gap: Duration) -> Self {
      Self {
         attempts: RateLimiter::new(attempts, window),
         spent_at: Mutex::new(HashMap::new()),
         gap,
      }
   }

   /// Take one attempt from `profile`'s budget and its place in the queue, or say how long to wait.
   ///
   /// Both are checked before either is spent, so a refused call costs nothing: an agent told to wait has
   /// not also burned an attempt by being told.
   pub fn check(&self, profile: &AgentProfileId, now: Instant) -> Result<(), Duration> {
      let mut spent_at = self.spent_at.lock().unwrap_or_else(|e| e.into_inner());

      if let Some(last) = spent_at.get(profile) {
         let since = now.saturating_duration_since(*last);

         if since < self.gap {
            return Err(self.gap - since);
         }
      }

      self.attempts.check(profile, now)?;

      spent_at.insert(profile.clone(), now);
      Ok(())
   }
}

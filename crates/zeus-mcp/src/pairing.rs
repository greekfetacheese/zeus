//! Pairing: one run asks to connect, a person approves it, and only that run can collect the token.
//!
//! The bridge never sends its secret. It sends `keccak256(secret)`, Zeus shows a short code derived
//! from that commitment, and the user answers the window. The secret is revealed once, to collect the
//! token, and the collection is refused unless the hash of what was revealed is the commitment that
//! was approved. So a process that copies the code cannot collect anything, and a process with its own
//! secret shows a different code — which is the thing the person is actually asked to compare.
//!
//! Everything here is memory: a restart forgets every request and every approval, which is what makes
//! the session card worth nothing to a reader of the disk.

use std::collections::HashMap;
use std::time::{Duration, Instant};
use zeus_core::agent::AgentProfileId;
use zeus_eth::alloy_primitives::hex;

/// How many bytes of the commitment the readable code carries.
const CODE_BYTES: usize = 8;

/// How long a request may sit unanswered before the next ask starts it again.
pub const PENDING_LIFETIME: Duration = Duration::from_secs(120);

/// How long a refusal stands before the same commitment may ask again.
pub const DENIAL_COOLDOWN: Duration = Duration::from_secs(60);

/// How many requests may be waiting at once. Beyond this the oldest unanswered one is dropped, so a
/// caller cannot fill the book and leave a real request with no window.
const MAX_PENDING: usize = 8;

/// Where one pairing stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
   /// Waiting for the person to answer the window.
   Pending,
   /// The person said yes; the secret may now collect its token.
   Approved,
   /// The person said no.
   Denied,
   /// Nobody answered in time.
   Expired,
}

impl State {
   /// The word the bridge reads in the answer.
   pub const fn as_str(self) -> &'static str {
      match self {
         Self::Pending => "pending",
         Self::Approved => "approved",
         Self::Denied => "denied",
         Self::Expired => "expired",
      }
   }
}

/// The code a person compares between the harness and Zeus: eight bytes of the commitment, in fours.
pub fn code(commitment: &[u8; 32]) -> String {
   let raw = hex::encode(&commitment[..CODE_BYTES]).to_uppercase();
   let mut out = String::with_capacity(raw.len() + raw.len() / 4);

   for (index, digit) in raw.chars().enumerate() {
      if index > 0 && index % 4 == 0 {
         out.push('-');
      }

      out.push(digit);
   }

   out
}

/// What one ask found or started.
pub struct Ask {
   pub state: State,
   pub code: String,
   /// Whether this call opened the request, so the caller raises a window rather than repeating one
   /// somebody is already looking at.
   pub fresh: bool,
}

struct Entry {
   profile: AgentProfileId,
   state: State,
   asked_at: Instant,
   decided_at: Option<Instant>,
}

/// Every request and approval of this run, keyed by the commitment the bridge sent.
pub struct Book {
   entries: HashMap<[u8; 32], Entry>,
}

impl Book {
   pub fn new() -> Self {
      Self {
         entries: HashMap::new(),
      }
   }

   /// Note that a run wants to connect, starting a request when there is not one still standing.
   pub fn ask(&mut self, commitment: [u8; 32], profile: AgentProfileId, now: Instant) -> Ask {
      let code = code(&commitment);

      if let Some(entry) = self.entries.get_mut(&commitment) {
         let standing = match entry.state {
            State::Approved => Some(State::Approved),
            State::Pending if now.saturating_duration_since(entry.asked_at) < PENDING_LIFETIME => {
               Some(State::Pending)
            }
            State::Denied
               if entry
                  .decided_at
                  .is_some_and(|at| now.saturating_duration_since(at) < DENIAL_COOLDOWN) =>
            {
               Some(State::Denied)
            }
            _ => None,
         };

         if let Some(state) = standing {
            return Ask {
               state,
               code,
               fresh: false,
            };
         }

         entry.profile = profile;
         entry.state = State::Pending;
         entry.asked_at = now;
         entry.decided_at = None;

         return Ask {
            state: State::Pending,
            code,
            fresh: true,
         };
      }

      self.make_room();

      self.entries.insert(
         commitment,
         Entry {
            profile,
            state: State::Pending,
            asked_at: now,
            decided_at: None,
         },
      );

      Ask {
         state: State::Pending,
         code,
         fresh: true,
      }
   }

   /// Record the person's answer. A request that already expired is left alone: the window was stale,
   /// and a stale yes must not hand out a credential.
   pub fn decide(&mut self, commitment: &[u8; 32], approved: bool, now: Instant) {
      if let Some(entry) = self.entries.get_mut(commitment)
         && entry.state == State::Pending
         && now.saturating_duration_since(entry.asked_at) < PENDING_LIFETIME
      {
         entry.state = if approved {
            State::Approved
         } else {
            State::Denied
         };
         entry.decided_at = Some(now);
      }
   }

   /// Where a commitment stands, without changing anything but the expiry it reports.
   pub fn state(&self, commitment: &[u8; 32], now: Instant) -> Option<State> {
      let entry = self.entries.get(commitment)?;

      if entry.state == State::Pending
         && now.saturating_duration_since(entry.asked_at) >= PENDING_LIFETIME
      {
         return Some(State::Expired);
      }

      Some(entry.state)
   }

   /// Take the profile an approved commitment belongs to, once. A second collection finds nothing.
   pub fn take(&mut self, commitment: &[u8; 32], now: Instant) -> Option<AgentProfileId> {
      if self.state(commitment, now)? != State::Approved {
         return None;
      }

      self.entries.remove(commitment).map(|entry| entry.profile)
   }

   /// Forget every request and every approval, saying whether there was anything to forget.
   ///
   /// Used where the run stops trusting its own credentials: a window that was approved before the
   /// vault locked must not hand out a token after it. The answer lets a caller reconciled every frame
   /// log once instead of once per frame.
   pub fn clear(&mut self) -> bool {
      let had = !self.entries.is_empty();
      self.entries.clear();
      had
   }

   /// Drop the oldest unanswered request when the book is full, leaving approvals untouched.
   fn make_room(&mut self) {
      if self.entries.len() < MAX_PENDING {
         return;
      }

      let oldest = self
         .entries
         .iter()
         .filter(|(_, entry)| entry.state != State::Approved)
         .min_by_key(|(_, entry)| entry.asked_at)
         .map(|(commitment, _)| *commitment);

      if let Some(commitment) = oldest {
         self.entries.remove(&commitment);
      }
   }
}

impl Default for Book {
   fn default() -> Self {
      Self::new()
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   fn commitment(byte: u8) -> [u8; 32] {
      [byte; 32]
   }

   #[test]
   fn the_code_is_four_groups_of_four_uppercase_digits() {
      let code = code(&commitment(0xab));

      assert_eq!(code, "ABAB-ABAB-ABAB-ABAB");
      assert_eq!(code.len(), 19);
   }

   #[test]
   fn a_second_ask_while_pending_does_not_open_a_second_window() {
      let mut book = Book::new();
      let profile = AgentProfileId::generate();
      let now = Instant::now();

      let first = book.ask(commitment(1), profile.clone(), now);
      let second = book.ask(commitment(1), profile, now);

      assert!(first.fresh);
      assert!(!second.fresh);
      assert_eq!(second.state, State::Pending);
   }

   #[test]
   fn an_approval_is_taken_once_and_only_by_its_own_commitment() {
      let mut book = Book::new();
      let profile = AgentProfileId::generate();
      let now = Instant::now();

      book.ask(commitment(1), profile.clone(), now);
      book.decide(&commitment(1), true, now);

      assert_eq!(book.take(&commitment(2), now), None);
      assert_eq!(book.take(&commitment(1), now), Some(profile));
      assert_eq!(book.take(&commitment(1), now), None);
   }

   #[test]
   fn an_answer_after_the_request_expired_is_ignored() {
      let mut book = Book::new();
      let profile = AgentProfileId::generate();
      let now = Instant::now();

      book.ask(commitment(3), profile, now);
      book.decide(
         &commitment(3),
         true,
         now + PENDING_LIFETIME + Duration::from_secs(1),
      );

      assert_eq!(
         book.state(&commitment(3), now + PENDING_LIFETIME),
         Some(State::Expired)
      );
      assert_eq!(book.take(&commitment(3), now), None);
   }

   #[test]
   fn a_refusal_stands_for_its_cooldown_and_then_may_ask_again() {
      let mut book = Book::new();
      let profile = AgentProfileId::generate();
      let now = Instant::now();

      book.ask(commitment(4), profile.clone(), now);
      book.decide(&commitment(4), false, now);

      assert_eq!(
         book.ask(commitment(4), profile.clone(), now).state,
         State::Denied
      );
      assert!(book.ask(commitment(4), profile, now + DENIAL_COOLDOWN).fresh);
   }
}

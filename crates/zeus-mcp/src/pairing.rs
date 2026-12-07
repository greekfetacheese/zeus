//! Pairing: one run asks to connect, a person approves it, and only that run can collect the token.
//!
//! The bridge never sends its secret. It sends `keccak256(secret)`, Zeus shows a short identity derived
//! from that commitment, and the user answers the window. The secret is revealed once, to collect the
//! token, and the collection is refused unless the hash of what was revealed is the commitment that
//! was approved. So a process that copies the identity cannot collect anything, and a process with its
//! own secret shows a different identity — which is the thing the person is actually asked to compare.
//!
//! Everything here is memory: a restart forgets every request and every approval, which is what makes
//! the session card worth nothing to a reader of the disk.

use std::collections::HashMap;
use std::time::{Duration, Instant};
use zeus_core::agent::AgentProfileId;

mod words;

/// How many words the identity carries, and so how much of the commitment it compares.
///
/// A BIP39 word is eleven bits, so six words carry sixty-six — the whole of the commitment's eight
/// bytes (sixty-four) and two over. The identity replaced a hex code that was also sixty-four bits in
/// four groups; words are longer to type and far shorter to read, and a reader hears them back
/// exactly as they were said.
const IDENTITY_WORDS: usize = 6;

/// The bits one word carries.
const BITS_PER_WORD: u32 = 11;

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

/// The identity a person compares between the harness and Zeus: six BIP39 words, from the top of the
/// commitment.
///
/// The first sixty-six bits of the commitment, eleven at a time, each naming one word of the standard's
/// own list. The check is the one the hex code made, and it covers more of the commitment rather than
/// less: a commitment chosen to collide on these words has to match all sixty-six bits.
pub fn identity(commitment: &[u8; 32]) -> String {
   let mut out = String::new();

   for word in 0..IDENTITY_WORDS {
      let start = word as u32 * BITS_PER_WORD;
      let mut index = 0u16;

      for bit in start..start + BITS_PER_WORD {
         let set = (commitment[bit as usize / 8] >> (7 - bit % 8)) & 1;

         index = (index << 1) | u16::from(set);
      }

      if word > 0 {
         out.push('-');
      }

      out.push_str(words::at(index));
   }

   out
}

/// What one collection found: whose approval it is, and whether a person gave it just now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Taken {
   pub profile: AgentProfileId,
   /// Whether this collection is the one the window answered — as opposed to the book handing back an
   /// approval a person gave for an earlier collection of the same commitment.
   pub answered: bool,
}

/// What one ask found or started.
pub struct Ask {
   pub state: State,
   pub identity: String,
   /// Whether this call opened the request, so the caller raises a window rather than repeating one
   /// somebody is already looking at.
   pub fresh: bool,
}

struct Entry {
   profile: AgentProfileId,
   state: State,
   asked_at: Instant,
   decided_at: Option<Instant>,
   /// Whether this entry is the book handing back an approval a person already gave, rather than the
   /// request the window was drawn for.
   remembered: bool,
}

/// An approval a person gave, kept after the credential it paid for was collected.
///
/// The harness asks again as soon as its credential is refused — after a lock, a restart, or the end of a
/// run — and it asks with the same secret, so the same commitment. Without this the listener would draw
/// a second window for a comparison the person has already made, and the agent would follow the answer's
/// own instruction ("call this tool again") round a loop nobody can get out of: every confirm opens the
/// next window. It is not a credential — a commitment is the hash of a secret only that process holds —
/// and it lapses with the rest of the book.
struct Approval {
   profile: AgentProfileId,
   approved_at: Instant,
}

/// How long an approval made in this run may be presented again.
///
/// The listener's own session has the same ceiling, so an approval that outlives it would be the only
/// thing standing between a harness and a window it cannot draw.
const APPROVAL_LIFETIME: Duration = Duration::from_secs(12 * 60 * 60);

/// Every request and approval of this run, keyed by the commitment the bridge sent.
pub struct Book {
   entries: HashMap<[u8; 32], Entry>,
   /// The commitments a person approved, so the same harness is admitted without a second window.
   approvals: HashMap<[u8; 32], Approval>,
}

impl Book {
   pub fn new() -> Self {
      Self {
         entries: HashMap::new(),
         approvals: HashMap::new(),
      }
   }

   /// Note that a run wants to connect, starting a request when there is not one still standing.
   pub fn ask(&mut self, commitment: [u8; 32], profile: AgentProfileId, now: Instant) -> Ask {
      let identity = identity(&commitment);

      // The same harness, coming back for a credential the listener has already spent: the comparison was
      // made, so it is answered rather than asked again.
      if let Some(approval) = self.standing_approval(&commitment, now) {
         if self.state(&commitment, now) != Some(State::Approved) {
            self.renew(commitment, approval.profile.clone(), now);
         }

         return Ask {
            state: State::Approved,
            identity,
            fresh: false,
         };
      }

      // Read from the approval itself rather than from the entry: `renew` stamps the entry whenever the
      // harness asks again, so an entry's own clock would keep being reset and outlive the yes that
      // bought it. The approval map is the one record of when the person answered.
      let approved = self.approval_stands(&commitment, now);

      if let Some(entry) = self.entries.get_mut(&commitment) {
         let standing = match entry.state {
            State::Approved if approved => Some(State::Approved),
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
               identity,
               fresh: false,
            };
         }

         entry.profile = profile;
         entry.state = State::Pending;
         entry.asked_at = now;
         entry.decided_at = None;
         entry.remembered = false;

         return Ask {
            state: State::Pending,
            identity,
            fresh: true,
         };
      }

      // What has lapsed is dropped before room is made for what is new: an approval nobody collected is
      // the row `make_room` would otherwise never choose, because it only evicts requests.
      self.forget_lapsed(now);
      self.make_room();

      self.entries.insert(
         commitment,
         Entry {
            profile,
            state: State::Pending,
            asked_at: now,
            decided_at: None,
            remembered: false,
         },
      );

      Ask {
         state: State::Pending,
         identity,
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

         let profile = entry.profile.clone();

         if approved {
            // An approval is worth a credential, and worth being recognised when the harness comes back
            // with the same one. Refusals are not kept: a no is meant to stay a no until the cooldown.
            self.approvals.insert(
               *commitment,
               Approval {
                  profile,
                  approved_at: now,
               },
            );
         } else {
            self.approvals.remove(commitment);
         }
      }
   }

   /// The approval a person gave for this commitment, if it is still one.
   fn standing_approval(&mut self, commitment: &[u8; 32], now: Instant) -> Option<Approval> {
      self.approvals.retain(|_, approval| {
         now.saturating_duration_since(approval.approved_at) < APPROVAL_LIFETIME
      });

      self.approvals.get(commitment).map(|approval| Approval {
         profile: approval.profile.clone(),
         approved_at: approval.approved_at,
      })
   }

   /// Put an approval back into the state it buys, so the next `take` collects it again.
   fn renew(&mut self, commitment: [u8; 32], profile: AgentProfileId, now: Instant) {
      self.entries.insert(
         commitment,
         Entry {
            profile,
            state: State::Approved,
            asked_at: now,
            decided_at: Some(now),
            remembered: true,
         },
      );
   }

   /// Where a commitment stands, without changing anything but the expiry it reports.
   ///
   /// Both states age: a request nobody answered, and an approval whose yes has since lapsed. The second
   /// is the one that has to be read here as well as in [`Self::ask`], because `take` is what hands out
   /// the credential and it asks this function, not the book's own memory of the answer.
   pub fn state(&self, commitment: &[u8; 32], now: Instant) -> Option<State> {
      let entry = self.entries.get(commitment)?;

      if entry.state == State::Pending
         && now.saturating_duration_since(entry.asked_at) >= PENDING_LIFETIME
      {
         return Some(State::Expired);
      }

      if entry.state == State::Approved && !self.approval_stands(commitment, now) {
         return Some(State::Expired);
      }

      Some(entry.state)
   }

   /// Take the profile an approved commitment belongs to, once. A second collection finds nothing.
   ///
   /// The first collection of one commitment is the one a person answered — that is the approval the
   /// window collected. Any later collection of the same commitment in the same run comes from the
   /// approval the book remembers, and implies a window a person never saw.
   pub fn take(&mut self, commitment: &[u8; 32], now: Instant) -> Option<Taken> {
      if self.state(commitment, now)? != State::Approved {
         return None;
      }

      let entry = self.entries.remove(commitment)?;

      Some(Taken {
         profile: entry.profile,
         answered: !entry.remembered,
      })
   }

   /// Drop a request that was never allowed to become a window.
   ///
   /// A fresh ask is what raises the window, and the budget in front of that is checked after the book
   /// has created the entry (only the book knows whether this ask was fresh). A refused one is taken back
   /// out rather than left standing: an entry nobody was asked about would answer "pending" forever, and
   /// the harness would wait on a window that was never drawn.
   pub fn withdraw(&mut self, commitment: &[u8; 32]) {
      if let Some(entry) = self.entries.get(commitment)
         && entry.state == State::Pending
      {
         self.entries.remove(commitment);
      }
   }

   /// Forget every request and every approval, saying whether there was anything to forget.
   ///
   /// Used where the run stops trusting its own credentials: a window that was approved before the
   /// vault locked must not hand out a token after it. The answer lets a caller reconciled every frame
   /// log once instead of once per frame.
   pub fn clear(&mut self) -> bool {
      let had = !self.entries.is_empty() || !self.approvals.is_empty();
      self.entries.clear();
      self.approvals.clear();
      had
   }

   /// Drop everything that has lapsed, so the book does not carry rows nothing can use.
   ///
   /// A lapsed approval is not a refusal: the next ask starts a fresh request under the same commitment,
   /// which raises the window a person answers — the same answer, given again.
   fn forget_lapsed(&mut self, now: Instant) {
      let approvals = &self.approvals;

      self.entries.retain(|commitment, entry| match entry.state {
         State::Approved => approvals.get(commitment).is_some_and(|approval| {
            now.saturating_duration_since(approval.approved_at) < APPROVAL_LIFETIME
         }),
         State::Pending => now.saturating_duration_since(entry.asked_at) < PENDING_LIFETIME,
         State::Denied | State::Expired => true,
      });
   }

   /// Whether the yes a person gave for this commitment is still worth a credential.
   fn approval_stands(&self, commitment: &[u8; 32], now: Instant) -> bool {
      self.approvals.get(commitment).is_some_and(|approval| {
         now.saturating_duration_since(approval.approved_at) < APPROVAL_LIFETIME
      })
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

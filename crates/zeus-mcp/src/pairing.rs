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

   /// The same bytes always name the same words, and the two ends of the list are the two ends of
   /// a commitment that is all zeroes or all ones.
   #[test]
   fn the_identity_is_six_words_taken_from_the_top_of_the_commitment() {
      assert_eq!(
         identity(&commitment(0xab)),
         "produce-front-turtle-firm-rival-still"
      );
      assert_eq!(
         identity(&commitment(0x00)),
         "abandon-abandon-abandon-abandon-abandon-abandon"
      );
      assert_eq!(
         identity(&commitment(0xff)),
         "zoo-zoo-zoo-zoo-zoo-zoo"
      );
   }

   /// Two commitments that differ only in the bits past the sixty-six the identity carries are one
   /// identity, which is the bound the words have and the hex code did not go past either. A commitment
   /// that differs in the top byte is always a different one.
   #[test]
   fn the_identity_covers_the_first_sixty_six_bits_and_no_more() {
      let mut near = commitment(0x00);
      // Bit sixty-six onward: the low six bits of byte eight. The two above them are bit sixty-four and
      // bit sixty-five, which the last word does carry.
      near[8] = 0x3f;

      assert_eq!(identity(&near), identity(&commitment(0x00)));

      // The topmost bit is in the first word, so flipping it moves the identity.
      let mut flipped = commitment(0x00);
      flipped[0] = 0x80;

      assert_ne!(identity(&flipped), identity(&commitment(0x00)));
   }

   /// The list is BIP39's own, and its whole value is the property that no two words share their first
   /// four letters: a copy that lost a line would hand two different commitments one word.
   #[test]
   fn the_word_list_is_the_one_bip39_publishes() {
      let words = words::WORDS;

      assert_eq!(words.len(), 2048);
      assert_eq!(words[0], "abandon");
      assert_eq!(words[2047], "zoo");
      assert!(
         words.windows(2).all(|pair| pair[0] < pair[1]),
         "the list is sorted, and holds no repeats"
      );

      // A BIP39 word is three to eight letters, so the stem is its first four where it has four and
      // the whole word where it does not.
      let stems: std::collections::HashSet<&str> =
         words.iter().map(|word| &word[..word.len().min(4)]).collect();

      assert_eq!(
         stems.len(),
         2048,
         "no two words share their first four letters"
      );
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
      assert_eq!(
         book.take(&commitment(1), now).map(|taken| taken.profile),
         Some(profile)
      );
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

   /// A harness that comes back with the identity it was approved for is admitted without a second
   /// window.
   ///
   /// This is the loop the bridge cannot escape on its own: it loses its credential, the answer tells it
   /// to call again, and every call asks. An approval that survives its own collection is what makes the
   /// second ask a yes rather than another comparison nobody has been asked to make.
   #[test]
   fn an_approval_answers_the_same_commitment_after_its_credential_was_collected() {
      let mut book = Book::new();
      let profile = AgentProfileId::generate();
      let now = Instant::now();

      book.ask(commitment(7), profile.clone(), now);
      book.decide(&commitment(7), true, now);

      let first = book.take(&commitment(7), now).expect("the approval");

      assert_eq!(first.profile, profile);
      assert!(
         first.answered,
         "the window is what collected this one"
      );

      let again = book.ask(commitment(7), profile.clone(), now);

      assert!(!again.fresh, "the comparison was already made");
      assert_eq!(again.state, State::Approved);

      let second = book.take(&commitment(7), now).expect("the remembered approval");

      assert_eq!(second.profile, profile);
      assert!(
         !second.answered,
         "nobody was asked this time, so the answer has to say so"
      );
   }

   /// The approval is not an endless credential: it lapses, and a lapsed one asks again.
   #[test]
   fn an_approval_lapses_and_then_asks_again() {
      let mut book = Book::new();
      let profile = AgentProfileId::generate();
      let now = Instant::now();

      book.ask(commitment(8), profile.clone(), now);
      book.decide(&commitment(8), true, now);

      assert_eq!(
         book.take(&commitment(8), now).map(|taken| taken.profile),
         Some(profile.clone())
      );

      let late = now + APPROVAL_LIFETIME;

      assert!(
         book.ask(commitment(8), profile, late).fresh,
         "a lapsed approval asks again"
      );
   }

   /// A no is not an approval: the refused commitment still has to wait out its cooldown.
   #[test]
   fn a_refused_commitment_is_not_remembered_as_approved() {
      let mut book = Book::new();
      let profile = AgentProfileId::generate();
      let now = Instant::now();

      book.ask(commitment(9), profile.clone(), now);
      book.decide(&commitment(9), false, now);

      assert!(
         !book.ask(commitment(9), profile, now).fresh,
         "the refusal stands"
      );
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

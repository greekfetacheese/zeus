//! Who is calling: one bearer token, hashed and compared, then the profile's own switches.
//!
//! The only credential this module accepts is one a pairing minted, and it lives in the listener's memory
//! alone: a person approves the commitment to a secret only the harness holds, and the secret is traded
//! for a token. So neither the profile store nor the session card holds anything a disk reader could
//! replay, and a restart ends every credential.
//!
//! Verification is a scan of the session hashes with a constant-time comparison each: there is no map
//! from hash to profile, because a hash is not an index anyone else could use. The profile a session
//! names is read from the store on every request, so the kill switch and the expiry are the store's
//! answer rather than the session's. Binding to loopback is not an authentication boundary, so every
//! request is authenticated.

use std::fmt;
use zeus_core::agent::{AgentProfile, AgentProfileId, AgentProfileStore, verify_token};

/// How long one pairing's credential stands.
///
/// The bridge re-pairs on its own when a call is refused, so this is not a way to make people approve a
/// window every time: it is the ceiling on what a credential taken out of the listener's memory is worth.
/// Twelve hours is a working day — long enough that a harness is not interrupted, short enough that a
/// process holding a copy has it until the next morning rather than for the life of the wallet.
pub const SESSION_LIFETIME: u64 = 12 * 60 * 60;

/// One authenticated caller: the profile whose credential matched.
#[derive(Clone, Debug)]
pub struct Caller {
   pub profile: AgentProfile,
}

/// A credential minted by an approved pairing.
///
/// It has no disk form: the token is shown once, to the bridge that revealed the secret, and only its
/// hash is kept here beside the profile it was approved for. A restart forgets every one of them, which
/// is what makes a reader of the profile store and the session card unable to replay anything.
#[derive(Clone, Debug)]
pub struct SessionCredential {
   pub profile: AgentProfileId,
   pub token_hash: [u8; 32],
   pub label: String,
   pub approved_at: u64,
}

/// Why a request was not authenticated.
///
/// Deliberately one variant per fact the header can carry, because a 401 a user cannot act on is worse
/// than no answer: the body names which of them it was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthError {
   /// No `Authorization` header at all.
   Missing,
   /// A header that is not `Bearer <token>`.
   Malformed,
   /// A well-formed token that matches no profile.
   Unknown,
   /// The profile behind the token is switched off.
   Disabled,
   /// The credential is past its expiry.
   Expired,
}

impl AuthError {
   /// The stable code the answer carries.
   pub const fn code(self) -> &'static str {
      match self {
         Self::Missing | Self::Malformed => "AUTH_MISSING",
         Self::Unknown => "AUTH_UNKNOWN_TOKEN",
         Self::Disabled => "AUTH_PROFILE_DISABLED",
         Self::Expired => "AUTH_EXPIRED",
      }
   }

   /// One sentence naming what to do about it.
   pub const fn message(self) -> &'static str {
      match self {
         Self::Missing => "This endpoint needs an Authorization header carrying a bearer token",
         Self::Malformed => "The Authorization header must be: Bearer <token>",
         Self::Unknown => "That token is not one of this machine's agent credentials",
         Self::Disabled => "The profile behind that token is switched off in Zeus",
         Self::Expired => "That credential has expired",
      }
   }

   /// Where the credential comes from.
   pub const fn hint(self) -> &'static str {
      match self {
         Self::Missing | Self::Malformed | Self::Unknown => {
            "Pair the harness with Zeus again: approve the identity it shows in Settings → Agents → Connect."
         }
         Self::Disabled => "Turn the profile back on in Settings → Agents in Zeus.",
         Self::Expired => {
            "Pair the harness with Zeus again: a session lasts twelve hours, and a profile has its own \
             expiry in Settings → Agents."
         }
      }
   }
}

impl fmt::Display for AuthError {
   fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
      f.write_str(self.message())
   }
}

/// Resolve the `Authorization` header's token to the profile behind it.
///
/// The profile is read from the store on every request rather than cached: a switch turned off or an
/// expiry moved forward has to take effect on the next call, and there is no session that could hold a
/// stale copy of the grant.
pub(crate) fn authenticate(
   store: &AgentProfileStore,
   sessions: &[SessionCredential],
   header: Option<&str>,
   now: u64,
) -> Result<Caller, AuthError> {
   let token = bearer(header)?;

   // The session is the only credential there is. It names its profile, but the switches are read from
   // the store now: a profile disabled or expired while the session is alive is refused like any other
   // caller, and a deleted one is unknown.
   let session = sessions
      .iter()
      .find(|session| verify_token(&session.token_hash, token))
      .ok_or(AuthError::Unknown)?;

   // A credential is the listener's memory, and its life is bounded here rather than by the profile: a
   // process that lifted a copy of the token is holding something that stops working while it watches.
   if now.saturating_sub(session.approved_at) >= SESSION_LIFETIME {
      return Err(AuthError::Expired);
   }

   let profile = store.profile(&session.profile).ok_or(AuthError::Unknown)?;

   if !profile.enabled {
      return Err(AuthError::Disabled);
   }

   if profile.expires_at.is_some_and(|expires| expires <= now) {
      return Err(AuthError::Expired);
   }

   Ok(Caller { profile })
}

/// The token out of `Bearer <token>`.
fn bearer(header: Option<&str>) -> Result<&str, AuthError> {
   let header = header.ok_or(AuthError::Missing)?;

   let (scheme, token) = header.split_once(' ').ok_or(AuthError::Malformed)?;

   if !scheme.eq_ignore_ascii_case("bearer") {
      return Err(AuthError::Malformed);
   }

   let token = token.trim();

   if token.is_empty() {
      return Err(AuthError::Malformed);
   }

   Ok(token)
}

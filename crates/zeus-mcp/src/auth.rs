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

#[cfg(test)]
mod tests {
   use super::*;
   use zeus_core::agent::{AgentProfile, generate_token};

   fn store_with(profile: AgentProfile) -> (AgentProfileStore, AgentProfile) {
      let store = AgentProfileStore::default();
      store.insert(profile.clone());
      (store, profile)
   }

   /// A profile with nothing granted: these tests are about the credential, not the switches.
   fn profile() -> AgentProfile {
      AgentProfile::new("test", 0)
   }

   /// The session a pairing mints for one profile, and the token it hands the harness once.
   ///
   /// Approved now rather than at the epoch, so a session's twelve hours are the session's rather than
   /// the fixture's: every test that does not mean to outlive one sees a fresh credential.
   fn session_for(profile: &AgentProfile) -> (SessionCredential, String) {
      let (token, hash) = generate_token();

      (
         SessionCredential {
            profile: profile.id.clone(),
            token_hash: hash,
            label: "a harness".to_owned(),
            approved_at: crate::now_secs(),
         },
         token.as_str().to_owned(),
      )
   }

   #[test]
   fn the_scheme_is_case_insensitive_and_the_token_is_trimmed() {
      let profile = profile();
      let (store, _) = store_with(profile.clone());
      let (session, token) = session_for(&profile);

      assert!(
         authenticate(
            &store,
            &[session],
            Some(&format!("bearer {token} ")),
            10
         )
         .is_ok()
      );
   }

   #[test]
   fn a_wrong_token_is_unknown_and_a_missing_one_is_missing() {
      let (store, _) = store_with(profile());

      assert_eq!(
         authenticate(&store, &[], None, 10).err(),
         Some(AuthError::Missing)
      );
      assert_eq!(
         authenticate(&store, &[], Some("token"), 10).err(),
         Some(AuthError::Malformed)
      );
      assert_eq!(
         authenticate(
            &store,
            &[],
            Some(&format!("Bearer zk_{}", "0".repeat(64))),
            10
         )
         .err(),
         Some(AuthError::Unknown)
      );
   }

   #[test]
   fn a_pairing_session_finds_the_profile_it_was_minted_for() {
      let profile = profile();
      let (store, _) = store_with(profile.clone());
      let (session, token) = session_for(&profile);

      let caller = authenticate(
         &store,
         &[session],
         Some(&format!("Bearer {token}")),
         10,
      )
      .expect("the pairing session");
      assert_eq!(caller.profile.id, profile.id);
   }

   /// A credential is worth twelve hours and no more, whatever the profile says.
   ///
   /// The profile's own expiry is the owner's ceiling on a credential; this is the listener's on its own
   /// memory. A process holding a copy of a token is therefore holding something that stops working,
   /// which is the whole of what a ceiling buys when the copy cannot be prevented.
   #[test]
   fn a_pairing_session_ages_out_on_its_own() {
      let profile = profile();
      let (store, _) = store_with(profile.clone());
      let (session, token) = session_for(&profile);
      let approved_at = session.approved_at;
      let auth = Some(format!("Bearer {token}"));

      assert!(
         authenticate(
            &store,
            std::slice::from_ref(&session),
            auth.as_deref(),
            approved_at
         )
         .is_ok(),
         "the credential works the instant it is minted"
      );
      assert_eq!(
         authenticate(
            &store,
            &[session],
            auth.as_deref(),
            approved_at + SESSION_LIFETIME,
         )
         .err(),
         Some(AuthError::Expired),
         "and not one second past its twelve hours"
      );
   }

   #[test]
   fn a_pairing_session_does_not_revive_a_disabled_profile() {
      let mut profile = profile();
      profile.enabled = false;
      let (store, _) = store_with(profile.clone());
      let (session, token) = session_for(&profile);

      assert_eq!(
         authenticate(
            &store,
            &[session],
            Some(&format!("Bearer {token}")),
            10
         )
         .err(),
         Some(AuthError::Disabled)
      );
   }

   #[test]
   fn a_pairing_session_for_a_deleted_profile_is_unknown() {
      let profile = profile();
      let (store, _) = store_with(profile.clone());
      let (session, token) = session_for(&profile);
      store.remove(&profile.id);

      assert_eq!(
         authenticate(
            &store,
            &[session],
            Some(&format!("Bearer {token}")),
            10
         )
         .err(),
         Some(AuthError::Unknown)
      );
   }

   #[test]
   fn a_disabled_profile_and_an_expired_credential_are_told_apart() {
      let mut profile = profile();
      profile.enabled = false;
      let (store, _) = store_with(profile.clone());
      let (session, token) = session_for(&profile);

      assert_eq!(
         authenticate(
            &store,
            std::slice::from_ref(&session),
            Some(&format!("Bearer {token}")),
            10
         )
         .err(),
         Some(AuthError::Disabled)
      );

      profile.enabled = true;
      profile.expires_at = Some(5);
      let (store, _) = store_with(profile);

      assert_eq!(
         authenticate(
            &store,
            &[session],
            Some(&format!("Bearer {token}")),
            10
         )
         .err(),
         Some(AuthError::Expired)
      );
   }
}

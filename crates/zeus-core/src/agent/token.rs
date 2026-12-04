//! The session bearer token: minted by a pairing, shown once, stored only as a hash.
//!
//! 256 bits from the OS leaves nothing to brute-force, so there is no KDF here: the stored form is
//! `keccak256(token)` and verification is one constant-time comparison. That is the whole design. The
//! shape is the wallet connector's pairing token (`src/connector.rs:30-47`); what is new is that the
//! visible form is a named type, so a log line cannot print it by accident.
//!
//! Nothing long-lived lives here: a token is only ever the credential a pairing mints for one run, kept
//! in the listener's memory and hashed at rest.

use crate::wallet_state_key::ct_eq;
use rand::RngCore;
use std::fmt;
use zeus_eth::alloy_primitives::{hex, keccak256};

/// The prefix every token carries, so a credential pasted into the wrong place is recognisable.
pub const TOKEN_PREFIX: &str = "zk_";

/// 32 bytes: nothing to brute-force, and nothing a KDF would improve.
const TOKEN_BYTES: usize = 32;

/// A freshly minted session token, alive only long enough to be handed to the harness once.
///
/// There is no accessor that hands out the owned string and no `Display`: the only ways out are
/// [`VisibleToken::as_str`] (to put it in a clipboard or a text field) and redacted `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct VisibleToken(String);

impl VisibleToken {
   pub fn as_str(&self) -> &str {
      &self.0
   }
}

impl fmt::Debug for VisibleToken {
   fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
      f.write_str("VisibleToken([redacted])")
   }
}

/// Mint a session token and the hash the listener keeps in memory.
///
/// The caller hands the token to the harness once and drops it; the hash is the only thing that survives.
pub fn generate() -> (VisibleToken, [u8; 32]) {
   let mut bytes = [0u8; TOKEN_BYTES];
   rand::rngs::OsRng.fill_bytes(&mut bytes);
   let visible = format!("{TOKEN_PREFIX}{}", hex::encode(bytes));
   let hash = hash(&visible);
   (VisibleToken(visible), hash)
}

/// A random identifier a listener publishes beside its port.
///
/// It authenticates nothing: the listener hands it out in its own health answer, so it is never
/// hashed. Its job is to name one run, so a client holding a session card written by an earlier run
/// can tell that the port now belongs to a different process before it presents a credential.
pub fn generate_nonce() -> String {
   let mut bytes = [0u8; TOKEN_BYTES];
   rand::rngs::OsRng.fill_bytes(&mut bytes);
   hex::encode(bytes)
}

/// `keccak256` of the token exactly as a client sends it, prefix included.
pub fn hash(token: &str) -> [u8; 32] {
   keccak256(token.as_bytes()).0
}

/// Whether `token` is the credential behind `token_hash`.
///
/// Compared in constant time: a length check plus an XOR fold with no early exit.
pub fn verify(token_hash: &[u8; 32], token: &str) -> bool {
   ct_eq(token_hash, &hash(token))
}

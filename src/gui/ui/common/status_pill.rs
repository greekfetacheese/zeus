//! The top panel's status pill, spoken.
//!
//! The pill is an `Area` with nothing to land on, so a reader hears nothing while work runs.
//! Announcing it every frame would repeat the same sentence, so only its transitions are
//! spoken: the message when the pill appears, a different message when the work changes, and
//! that Zeus is ready when the pill goes.

/// What a reader hears when the pill disappears: the work it was reporting is over.
pub const READY: &str = "Zeus is ready.";

/// The sentence to announce for a pill whose message changed between two frames.
///
/// `None` when there is nothing to say: no pill before and none now, or the same message still
/// running. A pill that changes from one message straight to another announces the new one only,
/// which is the sentence it is showing.
pub fn announcement(previous: Option<&str>, current: Option<&str>) -> Option<String> {
   match (previous, current) {
      (None, None) => None,
      (Some(previous), Some(current)) if previous == current => None,
      (Some(_), None) => Some(READY.to_string()),
      (None, Some(current)) | (Some(_), Some(current)) => Some(current.to_string()),
   }
}

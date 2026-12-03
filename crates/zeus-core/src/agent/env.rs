//! Who a flow is running for.

use super::profile::AgentProfileId;
use crate::tx::PriorityTier;

/// Whose action a flow is performing: the user at the keyboard, or an agent acting under a grant.
///
/// Flows take this rather than the authority alone, so a later slice can carry more of a request's
/// provenance — the client it came from, the audit id it will be recorded under — without touching
/// every signature again. The default is the user, so a flow handed `AgentEnv::user()` behaves
/// exactly as it did before agents existed.
#[derive(Clone, Debug, Default)]
pub struct AgentEnv {
   /// The grant standing in for the click. `None` is the user.
   pub authority: Option<AgentAuthority>,
   /// The fee tier the request asked for. `None` is the user's own choice — the confirmation window asks
   /// them for it — and an agent's is the tier its call named.
   pub priority: Option<PriorityTier>,
}

impl AgentEnv {
   /// The user, at the keyboard.
   pub fn user() -> Self {
      Self::default()
   }

   /// An agent acting under `profile`'s grant.
   pub fn agent(profile: AgentProfileId) -> Self {
      Self {
         authority: Some(AgentAuthority {
            profile,
            capability: None,
         }),
         priority: None,
      }
   }

   /// The same environment, naming the switch the call was admitted under.
   ///
   /// The switch is written onto the authority rather than beside it: a flow passes the authority to the
   /// confirmation seam, so a flow cannot drop the capability it was admitted under on the way there.
   pub fn with_capability(mut self, capability: &'static str) -> Self {
      if let Some(authority) = &mut self.authority {
         authority.capability = Some(capability);
      }

      self
   }

   /// The same environment, asking for a fee tier the flow is to use.
   pub fn with_priority(mut self, priority: PriorityTier) -> Self {
      self.priority = Some(priority);

      self
   }
}

/// The grant an action runs under: the profile whose switches decide it.
///
/// The id rather than the profile itself. What may be done is read when the action runs, not when it
/// was asked for, so a switch turned off, a wallet revoked or the whole profile deleted between the
/// two takes effect instead of travelling along with the request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentAuthority {
   profile: AgentProfileId,
   /// The catalog string the call was admitted under. The confirmation seam reads the profile again and
   /// refuses when this switch is no longer held, so turning one off while a flow is building its
   /// transaction is a withdrawal like any other. `None` is a flow that carries no capability.
   capability: Option<&'static str>,
}

impl AgentAuthority {
   /// The profile that granted this action.
   pub fn profile(&self) -> &AgentProfileId {
      &self.profile
   }

   /// The switch the call was admitted under, when its flow carries one.
   pub fn capability(&self) -> Option<&'static str> {
      self.capability
   }
}

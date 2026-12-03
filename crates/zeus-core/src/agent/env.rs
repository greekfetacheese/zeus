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
   /// The capability the call was admitted under. `None` is a flow no capability decided (the user's own
   /// action, or a flow that carries none); `Some` is read again at the last gate, where the profile is.
   pub capability: Option<&'static str>,
}

impl AgentEnv {
   /// The user, at the keyboard.
   pub fn user() -> Self {
      Self::default()
   }

   /// An agent acting under `profile`'s grant.
   pub fn agent(profile: AgentProfileId) -> Self {
      Self {
         authority: Some(AgentAuthority { profile }),
         priority: None,
         capability: None,
      }
   }

   /// The same environment, naming the switch the call was admitted under.
   pub fn with_capability(mut self, capability: &'static str) -> Self {
      self.capability = Some(capability);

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
}

impl AgentAuthority {
   /// The profile that granted this action.
   pub fn profile(&self) -> &AgentProfileId {
      &self.profile
   }
}

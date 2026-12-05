//! The binary's half of the agent edge: the port the MCP crate calls, and the flows behind it.
//!
//! `zeus-mcp` cannot name anything here — the wallet flows are private functions of this crate — so it
//! asks through the `AgentOps` port that [`ops`] implements, and the rest of the folder is what stands
//! behind that implementation: the transaction flows, the swap and the bridge, the pool lookup, and the
//! three settings screens whose types live in the binary.
//!
//! Nothing in here decides *whether* an action may run. The capability, the risk tier and the audit stay
//! in `zeus_core::agent` and in the edge; these modules perform what the grant has already allowed.

pub mod bridge;
pub mod ops;
pub mod pools;
pub mod screens;
pub mod swap;
pub mod tx;

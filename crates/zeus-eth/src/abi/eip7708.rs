//! ABI for [EIP-7708](https://eips.ethereum.org/EIPS/eip-7708): every ETH transfer emits a log.
//!
//! The log is a `LOG3` from the system address whose topic0 is ERC-20's `Transfer` signature, with
//! the amount in wei as its data. The emitter is therefore the only thing that tells it apart from
//! a token transfer — an ERC-20 decoder accepts it as-is — which is why every decode path has to
//! ask [`is_eth_transfer_log`] before it reaches for a token.

use alloy_primitives::{Address, Log, LogData, U256};
use alloy_sol_types::{SolEvent, sol};

/// The address EIP-7708 emits ETH transfer logs from ([EIP-4788]'s `SYSTEM_ADDRESS`).
///
/// Re-exported from revm rather than written out here: revm is what the simulation emits from, so
/// the two cannot drift apart.
///
/// [EIP-4788]: https://eips.ethereum.org/EIPS/eip-4788
pub use revm::primitives::eip7708::ETH_TRANSFER_LOG_ADDRESS;

sol! {
    /// The log EIP-7708 issues for every value transfer that reaches a different account — the
    /// transaction's own transfer first, then each `CALL`/`CREATE`/`SELFDESTRUCT`. Zero-value
    /// transfers and reverts emit nothing.
    ///
    /// Its signature is deliberately ERC-20's `Transfer`, so existing indexers read it unchanged.
    contract EIP7708 {
        event Transfer(address indexed from, address indexed to, uint256 value);
    }
}

/// Whether `log` is an EIP-7708 ETH transfer log.
///
/// The emitter decides it, since `topics[0]` is shared with ERC-20.
pub fn is_eth_transfer_log(log: &Log) -> bool {
   log.address == ETH_TRANSFER_LOG_ADDRESS
}

/// Decode an EIP-7708 ETH transfer log into `(from, to, amount in wei)`.
pub fn decode_eth_transfer_log(log: &LogData) -> Result<(Address, Address, U256), anyhow::Error> {
   let transfer = EIP7708::Transfer::decode_raw_log(log.topics(), &log.data)?;
   Ok((transfer.from, transfer.to, transfer.value))
}

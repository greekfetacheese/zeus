//! ABI for the ERC1155 (multi-token) interfaces
//!
//! [`IERC1155`] is the core interface (balances, approvals, both transfer flavours and the
//! `TransferSingle` / `TransferBatch` / `ApprovalForAll` / `URI` events).
//! [`IERC1155Metadata`] holds `uri(uint256)`, which is a *separate* interface id
//! (`0x0e89341c`) and must be probed via `abi::erc165` — not every collection implements it.
//!
//! Two optional extensions live here too, because each *extends* ERC-1155 rather than
//! replacing it:
//!
//! - [`IERC5216`] — the allowance extension: per-`id` approvals by amount, the ERC-1155
//!   answer to ERC-20 `approve`. Its `Approval(address,address,uint256,uint256)` event has
//!   its **own** topic0, so unlike `ApprovalForAll` it is unambiguous from the log alone.
//! - [`IERC1155Permit`] — ERC-7604, the `permit` extension (draft, not live as of 2026-10).
//!   It emits the ERC-5216 `Approval` event, so a permit transaction is already fully
//!   observable through [`IERC5216`] — what the interface adds is only the ability to
//!   *create* an approval from a signature, which is a sending path.
//!
//! Three encoding traps worth knowing before decoding logs from an unknown address:
//!
//! 1. `ApprovalForAll(address,address,bool)` is **byte-for-byte identical** to ERC-721's
//!    `ApprovalForAll` — same topic0, same 2 indexed + `bool` layout. The log alone cannot
//!    tell you which standard emitted it; only the emitting contract's ERC-165 can.
//! 2. `URI(string,uint256)` indexes the id and puts the string in data, so the id is a topic
//!    while the URI needs full ABI string decoding.
//! 3. The ERC-5216 `Approval` does **not** index its `id`: the third topic slot that ERC-721
//!    `Approval(owner,approved,tokenId)` uses for the id is absent here, so these two are
//!    told apart by topic count (3 vs 4) *and* by topic0.

use alloy_contract::private::{Network, Provider};
use alloy_primitives::{Address, Bytes, LogData, U256};
use alloy_rpc_types::BlockId;
use alloy_sol_types::{SolCall, SolEvent, sol};

sol! {
    #[sol(rpc)]
    contract IERC1155 {
        event TransferSingle(
            address indexed operator,
            address indexed from,
            address indexed to,
            uint256 id,
            uint256 value
        );
        event TransferBatch(
            address indexed operator,
            address indexed from,
            address indexed to,
            uint256[] ids,
            uint256[] values
        );
        event ApprovalForAll(address indexed account, address indexed operator, bool approved);
        event URI(string value, uint256 indexed id);

        function balanceOf(address account, uint256 id) external view returns (uint256);
        function balanceOfBatch(
            address[] calldata accounts,
            uint256[] calldata ids
        ) external view returns (uint256[] memory);
        function setApprovalForAll(address operator, bool approved) external;
        function isApprovedForAll(address account, address operator) external view returns (bool);
        function safeTransferFrom(
            address from,
            address to,
            uint256 id,
            uint256 amount,
            bytes calldata data
        ) external;
        function safeBatchTransferFrom(
            address from,
            address to,
            uint256[] calldata ids,
            uint256[] calldata amounts,
            bytes calldata data
        ) external;
    }
}

sol! {
    #[sol(rpc)]
    contract IERC1155Metadata {
        function uri(uint256 id) external view returns (string memory);
    }
}

// ERC-5216, the ERC-1155 allowance extension.
//
// Declared standalone rather than `is IERC1155` (the `sol!` macro has no inheritance), which
// is all a decoder needs: the members below are the ones ERC-1155 does not already have.
//
// The interface id is `0x1be07d74` — the XOR of `approve(address,uint256,uint256)` and
// `allowance(address,address,uint256)`, which a test derives rather than trusting this note.
//
// (`//` rather than `///`: `sol!` expands to items, so a doc comment here attaches to nothing
// and the compiler warns.)
sol! {
    #[sol(rpc)]
    contract IERC5216 {
        // `id` is deliberately **not** indexed, unlike ERC-721's per-token `Approval`.
        event Approval(address indexed account, address indexed operator, uint256 id, uint256 amount);

        function approve(address operator, uint256 id, uint256 amount) external;
        function allowance(
            address account,
            address operator,
            uint256 id
        ) external view returns (uint256);
    }
}

// ERC-7604, the ERC-1155 `permit` extension (**draft** — not live as of 2026-10).
//
// Kept as a placeholder so the day it ships the shape is already here: the permit itself
// emits the ERC-5216 `Approval` event, so reading approvals needs nothing from this
// interface. Only *creating* an approval from a signature would call `permit`.
//
// `nonces` is keyed by `(owner, tokenId)` — per token id, not per owner, which is where this
// parts company with both ERC-2612 and ERC-4494.
sol! {
    #[sol(rpc)]
    contract IERC1155Permit {
        function permit(
            address owner,
            address operator,
            uint256 tokenId,
            uint256 value,
            uint256 deadline,
            bytes calldata sig
        ) external;
        function nonces(address owner, uint256 tokenId) external view returns (uint256);
        function DOMAIN_SEPARATOR() external view returns (bytes32);
    }
}

// ** ABI Query Functions

pub async fn balance_of<P, N>(
   token: Address,
   account: Address,
   id: U256,
   client: P,
   block: Option<BlockId>,
) -> Result<U256, anyhow::Error>
where
   P: Provider<N> + Clone + 'static,
   N: Network,
{
   let block = block.unwrap_or(BlockId::latest());
   let contract = IERC1155::new(token, client);
   let b = contract.balanceOf(account, id).block(block).call().await?;
   Ok(b)
}

pub async fn balance_of_batch<P, N>(
   token: Address,
   accounts: Vec<Address>,
   ids: Vec<U256>,
   client: P,
   block: Option<BlockId>,
) -> Result<Vec<U256>, anyhow::Error>
where
   P: Provider<N> + Clone + 'static,
   N: Network,
{
   let block = block.unwrap_or(BlockId::latest());
   let contract = IERC1155::new(token, client);
   let b = contract.balanceOfBatch(accounts, ids).block(block).call().await?;
   Ok(b)
}

pub async fn is_approved_for_all<P, N>(
   token: Address,
   account: Address,
   operator: Address,
   client: P,
) -> Result<bool, anyhow::Error>
where
   P: Provider<N> + Clone + 'static,
   N: Network,
{
   let contract = IERC1155::new(token, client);
   let a = contract.isApprovedForAll(account, operator).call().await?;
   Ok(a)
}

/// Only available on contracts advertising `IERC1155Metadata` (`0x0e89341c`) via ERC-165.
///
/// The returned string may contain the `{id}` placeholder, which the caller must substitute
/// with the id as lowercase hex padded to 64 characters (per the EIP-1155 metadata rules).
pub async fn uri<P, N>(token: Address, id: U256, client: P) -> Result<String, anyhow::Error>
where
   P: Provider<N> + Clone + 'static,
   N: Network,
{
   let contract = IERC1155Metadata::new(token, client);
   let u = contract.uri(id).call().await?;
   Ok(u)
}

/// ERC-5216 `allowance(address,address,uint256)` — how many units of `id` `operator` may move
/// for `account`.
///
/// A contract that does not implement ERC-5216 reverts or returns garbage here; gate on
/// [`crate::abi::erc165::Erc165Support::is_erc5216`] first.
pub async fn allowance<P, N>(
   token: Address,
   account: Address,
   operator: Address,
   id: U256,
   client: P,
) -> Result<U256, anyhow::Error>
where
   P: Provider<N> + Clone + 'static,
   N: Network,
{
   let contract = IERC5216::new(token, client);
   let a = contract.allowance(account, operator, id).call().await?;
   Ok(a)
}

/// ERC-7604 `nonces(address,uint256)` — the signed-permit counter for one token id.
pub async fn nonces<P, N>(
   token: Address,
   owner: Address,
   token_id: U256,
   client: P,
) -> Result<U256, anyhow::Error>
where
   P: Provider<N> + Clone + 'static,
   N: Network,
{
   let contract = IERC1155Permit::new(token, client);
   let n = contract.nonces(owner, token_id).call().await?;
   Ok(n)
}

/// ERC-7604 `DOMAIN_SEPARATOR()`.
pub async fn domain_separator<P, N>(
   token: Address,
   client: P,
) -> Result<alloy_primitives::B256, anyhow::Error>
where
   P: Provider<N> + Clone + 'static,
   N: Network,
{
   let contract = IERC1155Permit::new(token, client);
   let d = contract.DOMAIN_SEPARATOR().call().await?;
   Ok(d)
}

// ** ABI Encode Functions

pub fn encode_balance_of(account: Address, id: U256) -> Bytes {
   let c = IERC1155::balanceOfCall { account, id };
   Bytes::from(c.abi_encode())
}

pub fn encode_balance_of_batch(accounts: Vec<Address>, ids: Vec<U256>) -> Bytes {
   let c = IERC1155::balanceOfBatchCall { accounts, ids };
   Bytes::from(c.abi_encode())
}

pub fn encode_is_approved_for_all(account: Address, operator: Address) -> Bytes {
   let c = IERC1155::isApprovedForAllCall { account, operator };
   Bytes::from(c.abi_encode())
}

pub fn encode_set_approval_for_all(operator: Address, approved: bool) -> Bytes {
   let c = IERC1155::setApprovalForAllCall { operator, approved };
   Bytes::from(c.abi_encode())
}

pub fn encode_safe_transfer_from(
   from: Address,
   to: Address,
   id: U256,
   amount: U256,
   data: Bytes,
) -> Bytes {
   let c = IERC1155::safeTransferFromCall {
      from,
      to,
      id,
      amount,
      data,
   };
   Bytes::from(c.abi_encode())
}

pub fn encode_safe_batch_transfer_from(
   from: Address,
   to: Address,
   ids: Vec<U256>,
   amounts: Vec<U256>,
   data: Bytes,
) -> Bytes {
   let c = IERC1155::safeBatchTransferFromCall {
      from,
      to,
      ids,
      amounts,
      data,
   };
   Bytes::from(c.abi_encode())
}

pub fn encode_uri(id: U256) -> Bytes {
   let c = IERC1155Metadata::uriCall { id };
   Bytes::from(c.abi_encode())
}

/// ERC-5216 `approve(address,uint256,uint256)` — the per-`id` allowance grant. `amount == 0`
/// revokes.
pub fn encode_approve(operator: Address, id: U256, amount: U256) -> Bytes {
   let c = IERC5216::approveCall {
      operator,
      id,
      amount,
   };
   Bytes::from(c.abi_encode())
}

pub fn encode_allowance(account: Address, operator: Address, id: U256) -> Bytes {
   let c = IERC5216::allowanceCall {
      account,
      operator,
      id,
   };
   Bytes::from(c.abi_encode())
}

/// ERC-7604 `permit(...)`. Signature (`sig`) is the raw 65-byte `r||s||v` (or an EIP-2098
/// compact form) — this ERC takes a `bytes` array rather than splitting into `v,r,s`.
pub fn encode_permit(
   owner: Address,
   operator: Address,
   token_id: U256,
   value: U256,
   deadline: U256,
   sig: Bytes,
) -> Bytes {
   let c = IERC1155Permit::permitCall {
      owner,
      operator,
      tokenId: token_id,
      value,
      deadline,
      sig,
   };
   Bytes::from(c.abi_encode())
}

pub fn encode_nonces(owner: Address, token_id: U256) -> Bytes {
   let c = IERC1155Permit::noncesCall {
      owner,
      tokenId: token_id,
   };
   Bytes::from(c.abi_encode())
}

pub fn encode_domain_separator() -> Bytes {
   Bytes::from(IERC1155Permit::DOMAIN_SEPARATORCall {}.abi_encode())
}

// ** ABI Decode Functions

pub fn decode_transfer_single_log(
   log: &LogData,
) -> Result<IERC1155::TransferSingle, anyhow::Error> {
   let b = IERC1155::TransferSingle::decode_raw_log(log.topics(), &log.data)?;
   Ok(b)
}

pub fn decode_transfer_batch_log(log: &LogData) -> Result<IERC1155::TransferBatch, anyhow::Error> {
   let b = IERC1155::TransferBatch::decode_raw_log(log.topics(), &log.data)?;
   Ok(b)
}

pub fn decode_approval_for_all_log(
   log: &LogData,
) -> Result<IERC1155::ApprovalForAll, anyhow::Error> {
   let b = IERC1155::ApprovalForAll::decode_raw_log(log.topics(), &log.data)?;
   Ok(b)
}

pub fn decode_uri_log(log: &LogData) -> Result<IERC1155::URI, anyhow::Error> {
   let b = IERC1155::URI::decode_raw_log(log.topics(), &log.data)?;
   Ok(b)
}

pub fn decode_balance_of(bytes: &Bytes) -> Result<U256, anyhow::Error> {
   let b = IERC1155::balanceOfCall::abi_decode_returns(bytes)?;
   Ok(b)
}

pub fn decode_balance_of_batch(bytes: &Bytes) -> Result<Vec<U256>, anyhow::Error> {
   let b = IERC1155::balanceOfBatchCall::abi_decode_returns(bytes)?;
   Ok(b)
}

pub fn decode_is_approved_for_all(bytes: &Bytes) -> Result<bool, anyhow::Error> {
   let a = IERC1155::isApprovedForAllCall::abi_decode_returns(bytes)?;
   Ok(a)
}

pub fn decode_uri(bytes: &Bytes) -> Result<String, anyhow::Error> {
   let u = IERC1155Metadata::uriCall::abi_decode_returns(bytes)?;
   Ok(u)
}

/// ERC-5216 `Approval(address indexed account, address indexed operator, uint256 id, uint256 amount)`.
///
/// `id` is **not** indexed here (unlike ERC-721's per-token `Approval`), so it arrives in the
/// data as the first word with `amount` right after it.
pub fn decode_approval_log(log: &LogData) -> Result<IERC5216::Approval, anyhow::Error> {
   let b = IERC5216::Approval::decode_raw_log(log.topics(), &log.data)?;
   Ok(b)
}

pub fn decode_allowance(bytes: &Bytes) -> Result<U256, anyhow::Error> {
   let a = IERC5216::allowanceCall::abi_decode_returns(bytes)?;
   Ok(a)
}

/// Decode an ERC-5216 `approve(address, uint256, uint256)` **calldata** payload into
/// `(operator, id, amount)`. The three-argument `approve` is what separates it from an ERC-20 one.
pub fn decode_approve_call(bytes: &Bytes) -> Result<(Address, U256, U256), anyhow::Error> {
   let c = IERC5216::approveCall::abi_decode(bytes)?;
   Ok((c.operator, c.id, c.amount))
}

pub fn decode_nonces(bytes: &Bytes) -> Result<U256, anyhow::Error> {
   let n = IERC1155Permit::noncesCall::abi_decode_returns(bytes)?;
   Ok(n)
}

pub fn decode_domain_separator(bytes: &Bytes) -> Result<alloy_primitives::B256, anyhow::Error> {
   let d = IERC1155Permit::DOMAIN_SEPARATORCall::abi_decode_returns(bytes)?;
   Ok(d)
}

/// Decode a `safeTransferFrom` **calldata** payload into
/// `(from, to, id, amount, data)`.
pub fn decode_safe_transfer_from_call(
   bytes: &Bytes,
) -> Result<(Address, Address, U256, U256, Bytes), anyhow::Error> {
   let c = IERC1155::safeTransferFromCall::abi_decode(bytes)?;
   Ok((c.from, c.to, c.id, c.amount, c.data))
}

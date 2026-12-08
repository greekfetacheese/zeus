use super::{ExecutionResult, revert_msg};
use alloy_primitives::{Address, Bytes, TxKind, U256};

use super::Evm2;
use anyhow::anyhow;
use revm::{DatabaseCommit, ExecuteCommitEvm, ExecuteEvm, database::Database};

use crate::abi::{
   self,
   uniswap::nft_position::{INonfungiblePositionManager, encode_decrease_liquidity},
};

/// The output of a call that **had to succeed**, or the revert it actually produced.
///
/// Reading a revert as a value is the trap this closes. `ExecutionResult::output` returns `Some`
/// for a revert as well as a success, and the generated decoders are *non-validating*, so a
/// reverted call's payload is read as an answer: OpenZeppelin's `ERC721NonexistentToken(uint256)`
/// reverts with 36 bytes — a selector and one word — and `ownerOf` on a burned token therefore
/// came back as a plausible-looking owner address instead of an error.
///
/// A caller that only wants a measurement gets none, which is the honest answer; anything that
/// needs to tell "the token does not exist" from "the read failed" has to distinguish it at the
/// call site.
fn ok_output<'a>(result: &'a ExecutionResult, call: &str) -> Result<&'a Bytes, anyhow::Error> {
   let output = result.output().ok_or_else(|| anyhow!("{call} produced no output"))?;

   if !result.is_success() {
      return Err(anyhow!("{call} reverted: {}", revert_msg(output)));
   }

   Ok(output)
}

/// Why one of the NFT-**approval** probes returned no value, split by where the failure happened.
///
/// The two origins are not the same thing to a caller reading a diff. [`Self::NeverRan`] means the
/// fork could not serve the call at all — `evm.transact` failed inside the `Database` or the EVM,
/// which for a fork read is the RPC never answering — so nothing was measured. Everything from
/// `ok_output` on — a revert, a halt with no output, an undecodable return — is [`Self::Answered`]:
/// the contract was reached and answered, but unusably.
///
/// `erc721_owner_of` deliberately does **not** use this type and keeps collapsing the two: a reverted
/// `ownerOf` is the standard's own answer for a burned token, and the ownership arm reads any error
/// that way. This file therefore carries two error styles on purpose.
#[derive(Debug)]
#[non_exhaustive]
pub enum NftApprovalProbeError {
   /// The fork read never reached the contract: `evm.transact` itself failed.
   NeverRan(anyhow::Error),
   /// The contract was reached and answered unusably: a revert, no output, or an undecodable return.
   Answered(anyhow::Error),
}

impl std::fmt::Display for NftApprovalProbeError {
   fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
      match self {
         NftApprovalProbeError::NeverRan(err) => write!(f, "the fork read never ran: {err}"),
         NftApprovalProbeError::Answered(err) => {
            write!(f, "the contract answered unusably: {err}")
         }
      }
   }
}

// Neither variant had `#[from]` or `transparent`, so neither exposes a source.
impl std::error::Error for NftApprovalProbeError {}

/// Simulate ERC-721 `ownerOf(tokenId)` (does not commit).
///
/// The read half of a "did the transfer actually move it" check: called after
/// `simulate_transaction` the fork already reflects the transfer, called before it reports the
/// pre-state.
pub fn erc721_owner_of<DB>(
   evm: &mut Evm2<DB>,
   collection: Address,
   token_id: U256,
) -> Result<Address, anyhow::Error>
where
   DB: Database,
{
   let data = abi::erc721::encode_owner_of(token_id);

   evm.tx.chain_id = Some(evm.cfg.chain_id);
   evm.tx.data = data;
   evm.tx.value = U256::ZERO;
   evm.tx.kind = TxKind::Call(collection);

   let res = evm.transact(evm.tx.clone()).map_err(|e| anyhow!("{:?}", e))?;
   let output = ok_output(&res.result, "ownerOf")?;
   let owner = abi::erc721::decode_owner_of(output)?;
   Ok(owner)
}

/// Simulate ERC-721 `getApproved(tokenId)` (does not commit).
///
/// The per-token approval slot — and the *single* slot that approving, switching and revoking all
/// write, so a revoke reads back as the zero address rather than as a missing value.
pub fn erc721_get_approved<DB>(
   evm: &mut Evm2<DB>,
   collection: Address,
   token_id: U256,
) -> Result<Address, NftApprovalProbeError>
where
   DB: Database,
{
   let data = abi::erc721::encode_get_approved(token_id);

   evm.tx.chain_id = Some(evm.cfg.chain_id);
   evm.tx.data = data;
   evm.tx.value = U256::ZERO;
   evm.tx.kind = TxKind::Call(collection);

   let res = evm
      .transact(evm.tx.clone())
      .map_err(|e| NftApprovalProbeError::NeverRan(anyhow!("{:?}", e)))?;
   let output = ok_output(&res.result, "getApproved").map_err(NftApprovalProbeError::Answered)?;
   abi::erc721::decode_get_approved(output).map_err(NftApprovalProbeError::Answered)
}

/// Simulate `isApprovedForAll(owner, operator)` (does not commit).
///
/// One helper for both standards on purpose: the function and its answer are byte-identical between
/// ERC-721 and ERC-1155, so which one a collection is never enters into the read.
pub fn erc721_is_approved_for_all<DB>(
   evm: &mut Evm2<DB>,
   collection: Address,
   owner: Address,
   operator: Address,
) -> Result<bool, NftApprovalProbeError>
where
   DB: Database,
{
   let data = abi::erc721::encode_is_approved_for_all(owner, operator);

   evm.tx.chain_id = Some(evm.cfg.chain_id);
   evm.tx.data = data;
   evm.tx.value = U256::ZERO;
   evm.tx.kind = TxKind::Call(collection);

   let res = evm
      .transact(evm.tx.clone())
      .map_err(|e| NftApprovalProbeError::NeverRan(anyhow!("{:?}", e)))?;
   let output =
      ok_output(&res.result, "isApprovedForAll").map_err(NftApprovalProbeError::Answered)?;
   abi::erc721::decode_is_approved_for_all(output).map_err(NftApprovalProbeError::Answered)
}

/// Simulate the ERC-5216 `allowance(account, operator, id)` (does not commit).
///
/// ERC-5216's allowance, not ERC-1155's `balanceOf`: it is the per-id, per-operator approval an
/// ERC-1155 can grant, and it is the third of the three shapes an NFT approval takes.
pub fn erc1155_allowance<DB>(
   evm: &mut Evm2<DB>,
   collection: Address,
   account: Address,
   operator: Address,
   id: U256,
) -> Result<U256, NftApprovalProbeError>
where
   DB: Database,
{
   let data = abi::erc1155::encode_allowance(account, operator, id);

   evm.tx.chain_id = Some(evm.cfg.chain_id);
   evm.tx.data = data;
   evm.tx.value = U256::ZERO;
   evm.tx.kind = TxKind::Call(collection);

   let res = evm
      .transact(evm.tx.clone())
      .map_err(|e| NftApprovalProbeError::NeverRan(anyhow!("{:?}", e)))?;
   let output =
      ok_output(&res.result, "ERC-5216 allowance").map_err(NftApprovalProbeError::Answered)?;
   abi::erc1155::decode_allowance(output).map_err(NftApprovalProbeError::Answered)
}

/// Simulate ERC-1155 `balanceOf(account, id)` (does not commit).
pub fn erc1155_balance_of<DB>(
   evm: &mut Evm2<DB>,
   collection: Address,
   account: Address,
   id: U256,
) -> Result<U256, anyhow::Error>
where
   DB: Database,
{
   let data = abi::erc1155::encode_balance_of(account, id);

   evm.tx.chain_id = Some(evm.cfg.chain_id);
   evm.tx.data = data;
   evm.tx.value = U256::ZERO;
   evm.tx.kind = TxKind::Call(collection);

   let res = evm.transact(evm.tx.clone()).map_err(|e| anyhow!("{:?}", e))?;
   let output = ok_output(&res.result, "ERC-1155 balanceOf")?;
   let balance = abi::erc1155::decode_balance_of(output)?;
   Ok(balance)
}

/// Simulate the balance of function of the ERC20 contract
pub fn erc20_balance<DB>(
   evm: &mut Evm2<DB>,
   token: Address,
   owner: Address,
) -> Result<U256, anyhow::Error>
where
   DB: Database,
{
   let data = abi::erc20::encode_balance_of(owner);

   evm.tx.chain_id = Some(evm.cfg.chain_id);
   evm.tx.data = data;
   evm.tx.value = U256::ZERO;
   evm.tx.kind = TxKind::Call(token);

   let res = evm.transact(evm.tx.clone()).map_err(|e| anyhow!("{:?}", e))?;
   let output = ok_output(&res.result, "ERC-20 balanceOf")?;
   let balance = abi::erc20::decode_balance_of(output)?;
   Ok(balance)
}

/// Simulate ERC-20 `allowance(owner, spender)` (does not commit).
pub fn erc20_allowance<DB>(
   evm: &mut Evm2<DB>,
   token: Address,
   owner: Address,
   spender: Address,
) -> Result<U256, anyhow::Error>
where
   DB: Database,
{
   let data = abi::erc20::encode_allowance(owner, spender);

   evm.tx.chain_id = Some(evm.cfg.chain_id);
   evm.tx.data = data;
   evm.tx.value = U256::ZERO;
   evm.tx.kind = TxKind::Call(token);

   let res = evm.transact(evm.tx.clone()).map_err(|e| anyhow!("{:?}", e))?;
   let output = ok_output(&res.result, "ERC-20 allowance")?;
   abi::erc20::decode_allowance(output)
}

/// Simulate Permit2 `allowance(user, token, spender)` (does not commit).
///
/// Returns `(amount, expiration)`.
pub fn permit2_allowance<DB>(
   evm: &mut Evm2<DB>,
   permit2: Address,
   owner: Address,
   token: Address,
   spender: Address,
) -> Result<(U256, u64), anyhow::Error>
where
   DB: Database,
{
   let data = abi::permit::encode_allowance(owner, token, spender);

   evm.tx.chain_id = Some(evm.cfg.chain_id);
   evm.tx.data = data;
   evm.tx.value = U256::ZERO;
   evm.tx.kind = TxKind::Call(permit2);

   let res = evm.transact(evm.tx.clone()).map_err(|e| anyhow!("{:?}", e))?;
   let output = ok_output(&res.result, "Permit2 allowance")?;
   let (amount, expiration, _nonce) = abi::permit::decode_allowance(output)?;
   Ok((amount, expiration))
}

/// Simulate the transfer function in the ERC20 contract
pub fn transfer_token<DB>(
   evm: &mut Evm2<DB>,
   token: Address,
   from: Address,
   to: Address,
   amount: U256,
   commit: bool,
) -> Result<ExecutionResult, anyhow::Error>
where
   DB: Database + DatabaseCommit,
{
   let data = abi::erc20::encode_transfer(to, amount);

   evm.tx.chain_id = Some(evm.cfg.chain_id);
   evm.tx.caller = from;
   evm.tx.data = data;
   evm.tx.value = U256::ZERO;
   evm.tx.kind = TxKind::Call(token);

   let res = if commit {
      evm.transact_commit(evm.tx.clone()).map_err(|e| anyhow!("{:?}", e))?
   } else {
      evm.transact(evm.tx.clone()).map_err(|e| anyhow!("{:?}", e))?.result
   };

   let output = res.output().ok_or(anyhow!("Output not found"))?;

   if !res.is_success() {
      let err = revert_msg(output);
      return Err(anyhow!("Failed to transfer token: {}", err));
   }

   Ok(res)
}

/// Simulate the approve function in the ERC20 contract
pub fn approve_token<DB>(
   evm: &mut Evm2<DB>,
   token: Address,
   owner: Address,
   spender: Address,
   amount: U256,
) -> Result<ExecutionResult, anyhow::Error>
where
   DB: Database + DatabaseCommit,
{
   let data = abi::erc20::encode_approve(spender, amount);

   evm.tx.chain_id = Some(evm.cfg.chain_id);
   evm.tx.caller = owner;
   evm.tx.data = data;
   evm.tx.value = U256::ZERO;
   evm.tx.kind = TxKind::Call(token);

   let res = evm.transact_commit(evm.tx.clone()).map_err(|e| anyhow!("{:?}", e))?;
   let output = res.output().ok_or(anyhow!("Output not found"))?;

   if !res.is_success() {
      let err = revert_msg(output);
      return Err(anyhow!("Failed to approve token: {}", err));
   }

   Ok(res)
}

/// Simulate the mint function in the [INonfungiblePositionManager] contract
pub fn mint_position<DB>(
   evm: &mut Evm2<DB>,
   params: INonfungiblePositionManager::MintParams,
   caller: Address,
   contract: Address,
   commit: bool,
) -> Result<
   (
      ExecutionResult,
      INonfungiblePositionManager::mintReturn,
   ),
   anyhow::Error,
>
where
   DB: Database + DatabaseCommit,
{
   let data = abi::uniswap::nft_position::encode_mint(params);

   evm.tx.chain_id = Some(evm.cfg.chain_id);
   evm.tx.caller = caller;
   evm.tx.data = data;
   evm.tx.value = U256::ZERO;
   evm.tx.kind = TxKind::Call(contract);

   let res = if commit {
      evm.transact_commit(evm.tx.clone()).map_err(|e| anyhow!("{:?}", e))?
   } else {
      evm.transact(evm.tx.clone()).map_err(|e| anyhow!("{:?}", e))?.result
   };

   let output = res.output().ok_or(anyhow!("Output not found"))?;

   if !res.is_success() {
      let err = revert_msg(output);
      eprintln!(
         "Failed to mint position: {} Gas Used: {}",
         err,
         res.tx_gas_used()
      );
      return Err(anyhow!("Failed to mint position: {}", err));
   }

   let mint = abi::uniswap::nft_position::decode_mint_call(output)?;
   Ok((res, mint))
}

/// Simulate the increase liquidity function in the [INonfungiblePositionManager] contract
///
/// ## Returns
///
/// - The execution result
/// - The liquidity that was minted
/// - The amount0 that was minted
/// - The amount1 that was minted
pub fn increase_liquidity<DB>(
   evm: &mut Evm2<DB>,
   params: INonfungiblePositionManager::IncreaseLiquidityParams,
   caller: Address,
   contract: Address,
   commit: bool,
) -> Result<(ExecutionResult, u128, U256, U256), anyhow::Error>
where
   DB: Database + DatabaseCommit,
{
   let data = abi::uniswap::nft_position::encode_increase_liquidity(params);

   evm.tx.chain_id = Some(evm.cfg.chain_id);
   evm.tx.caller = caller;
   evm.tx.data = data;
   evm.tx.value = U256::ZERO;
   evm.tx.kind = TxKind::Call(contract);

   let res = if commit {
      evm.transact_commit(evm.tx.clone()).map_err(|e| anyhow!("{:?}", e))?
   } else {
      evm.transact(evm.tx.clone()).map_err(|e| anyhow!("{:?}", e))?.result
   };

   let output = res.output().ok_or(anyhow!("Output not found"))?;

   if !res.is_success() {
      let err = revert_msg(output);
      return Err(anyhow!("Call Reverted: {}", err));
   }

   let (liquidity, amount0, amount1) =
      abi::uniswap::nft_position::decode_increase_liquidity_call(output)?;
   Ok((res, liquidity, amount0, amount1))
}

/// Simulate the decrease liquidity function in the [INonfungiblePositionManager] contract
pub fn decrease_liquidity<DB>(
   evm: &mut Evm2<DB>,
   params: INonfungiblePositionManager::DecreaseLiquidityParams,
   caller: Address,
   contract: Address,
   commit: bool,
) -> Result<(ExecutionResult, U256, U256), anyhow::Error>
where
   DB: Database + DatabaseCommit,
{
   let data = encode_decrease_liquidity(params);

   evm.tx.chain_id = Some(evm.cfg.chain_id);
   evm.tx.caller = caller;
   evm.tx.data = data;
   evm.tx.value = U256::ZERO;
   evm.tx.kind = TxKind::Call(contract);

   let res = if commit {
      evm.transact_commit(evm.tx.clone()).map_err(|e| anyhow!("{:?}", e))?
   } else {
      evm.transact(evm.tx.clone()).map_err(|e| anyhow!("{:?}", e))?.result
   };

   let output = res.output().ok_or(anyhow!("Output not found"))?;

   if !res.is_success() {
      let err = revert_msg(output);
      return Err(anyhow!("Call Reverted: {}", err));
   }

   let (amount0, amount1) = abi::uniswap::nft_position::decode_decrease_liquidity_call(output)?;
   Ok((res, amount0, amount1))
}

/// Simulate the collect function in the [INonfungiblePositionManager] contract
///
/// Returns the amount0 and amount1 that were collected
pub fn collect_fees<DB>(
   evm: &mut Evm2<DB>,
   params: INonfungiblePositionManager::CollectParams,
   caller: Address,
   contract: Address,
   commit: bool,
) -> Result<(ExecutionResult, U256, U256), anyhow::Error>
where
   DB: Database + DatabaseCommit,
{
   let data = abi::uniswap::nft_position::encode_collect(params);

   evm.tx.chain_id = Some(evm.cfg.chain_id);
   evm.tx.caller = caller;
   evm.tx.data = data;
   evm.tx.value = U256::ZERO;
   evm.tx.kind = TxKind::Call(contract);

   let res = if commit {
      evm.transact_commit(evm.tx.clone()).map_err(|e| anyhow!("{:?}", e))?
   } else {
      evm.transact(evm.tx.clone()).map_err(|e| anyhow!("{:?}", e))?.result
   };

   let output = res.output().ok_or(anyhow!("Output not found"))?;

   if !res.is_success() {
      let err = revert_msg(output);
      return Err(anyhow!("Failed to collect fees: {}", err));
   }

   let (amount0, amount1) = abi::uniswap::nft_position::decode_collect(output)?;
   Ok((res, amount0, amount1))
}

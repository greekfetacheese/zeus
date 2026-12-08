pub mod descriptor;
pub mod display;
pub mod format;
pub mod pack;
pub mod path;
pub mod registry;
pub mod sourcify;

pub use display::{ClearDisplay, ClearSource, DisplayField, FormattedValue, Intent};
pub use format::FormatData;
pub use path::Container;

use crate::ZeusCtx;
use zeus_eth::{
   alloy_dyn_abi::TypedData,
   alloy_primitives::{Address, Bytes, U256, keccak256},
   currency::ERC20Token,
};

/// Try to clear-sign an EIP-712 payload. Returns `None` on any miss/failure
/// so the caller can fall back to pretty JSON.
///
/// Takes no chain: the descriptor is looked up by the domain's own `(chainId, verifyingContract,
/// typeHash)`, so the caller's chain is not an input to this and must not be assumed to be one.
/// The domain's chain is what the returned display describes, and it is what the prompt has to name.
pub async fn try_clear_sign_typed_data(ctx: ZeusCtx, typed: &TypedData) -> Option<ClearDisplay> {
   let verifying = typed.domain.verifying_contract?;
   let chain_id = typed.domain.chain_id.and_then(|id| u64::try_from(id).ok())?;
   let encode_type = typed.encode_type().ok()?;
   let type_hash = keccak256(encode_type.as_bytes());

   let allowed = ctx.read(|ctx| ctx.misc_config.fetch_contract_names());
   let mut resolved = registry::resolve_eip712_descriptor(chain_id, verifying, type_hash).await;

   if resolved.is_none()
      && allowed
      && let Some(impl_addr) = sourcify::implementation_address(chain_id, verifying).await
      && impl_addr != verifying
   {
      resolved = registry::resolve_eip712_descriptor(chain_id, impl_addr, type_hash).await;
   }

   let (path, descriptor) = resolved?;
   let spec = descriptor::bind_eip712(&descriptor, typed).ok()?;

   let signer = ctx.get_current_wallet().address();
   let container = Container {
      from: Some(signer),
      to: Some(verifying),
      chain_id,
      value: U256::ZERO,
   };

   let mut data = FormatData::default();
   let tokens = format::collect_token_addresses(
      spec,
      &typed.message,
      &descriptor.metadata,
      &container,
   );
   for (token_chain, addr) in tokens {
      if let Some(token) = resolve_token(ctx.clone(), token_chain, addr).await {
         data.tokens.insert((token_chain, addr), token);
      }
      if let Some(name) = ctx.get_address_name(token_chain, addr) {
         data.names.insert((token_chain, addr), name.to_string());
      }
   }

   Some(format::format_eip712(
      &descriptor,
      spec,
      &typed.message,
      &container,
      &data,
      path,
   ))
}

/// Try to clear-sign a contract call. Returns `None` on any miss/failure
/// so the caller can fall back to hex calldata.
pub async fn try_clear_sign_calldata(
   ctx: ZeusCtx,
   chain: u64,
   from: Address,
   to: Address,
   value: U256,
   calldata: &Bytes,
) -> Option<ClearDisplay> {
   if calldata.len() < 4 {
      return None;
   }
   let mut selector = [0u8; 4];
   selector.copy_from_slice(&calldata[..4]);

   let allowed = ctx.read(|ctx| ctx.misc_config.fetch_contract_names());
   let mut resolved = registry::resolve_calldata_descriptor(chain, to).await;

   if resolved.is_none()
      && allowed
      && let Some(impl_addr) = sourcify::implementation_address(chain, to).await
      && impl_addr != to
   {
      resolved = registry::resolve_calldata_descriptor(chain, impl_addr).await;
   }

   let (path, descriptor) = resolved?;
   let mut bound = descriptor::bind_calldata(&descriptor, chain, to, selector);
   if bound.is_err()
      && let Some(dep) = descriptor
         .context
         .contract
         .as_ref()
         .and_then(|c| c.deployments.iter().find(|d| d.chain_id == chain).map(|d| d.address))
   {
      bound = descriptor::bind_calldata(&descriptor, chain, dep, selector);
   }
   let (_key, spec) = bound.ok()?;

   let parsed = descriptor::parse_call_format(_key).ok()?;
   let args = format::decode_call_args(&parsed, &calldata[4..]).ok()?;

   let container = Container {
      from: Some(from),
      to: Some(to),
      chain_id: chain,
      value,
   };

   let mut data = FormatData::default();
   let tokens = format::collect_token_addresses(spec, &args, &descriptor.metadata, &container);
   for (token_chain, addr) in tokens {
      if let Some(token) = resolve_token(ctx.clone(), token_chain, addr).await {
         data.tokens.insert((token_chain, addr), token);
      }
      if let Some(name) = ctx.get_address_name(token_chain, addr) {
         data.names.insert((token_chain, addr), name.to_string());
      }
   }
   if let Some(name) = ctx.get_address_name(chain, to) {
      data.names.insert((chain, to), name.to_string());
   }
   if let Some(name) = ctx.get_address_name(chain, from) {
      data.names.insert((chain, from), name.to_string());
   }

   Some(format::format_eip712(
      &descriptor,
      spec,
      &args,
      &container,
      &data,
      path,
   ))
}

async fn resolve_token(ctx: ZeusCtx, chain: u64, address: Address) -> Option<ERC20Token> {
   let token_res = ctx.get_token(chain, address).await;

   match token_res {
      Ok(token) => Some(token),
      Err(e) => {
         tracing::error!("Failed to resolve token: {:?}", e);
         None
      }
   }
}

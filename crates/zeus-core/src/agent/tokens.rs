//! The token list Zeus keeps, and the two verbs that add a token to it.
//!
//! Two stores answer "does Zeus know this token": the app's `CurrencyDB`, which every picker reads, and one
//! wallet's portfolio, which is what that wallet's own page lists. Adding to a portfolio therefore writes
//! the list entry too — a portfolio row resolves its symbol and decimals through it — while a list entry
//! alone changes no wallet.
//!
//! Both verbs resolve the contract before anything is stored. The app's own `ERC20Token::new` is what
//! decides whether an address is an ERC-20 on that chain (an NFT shares the `name()`/`symbol()` selectors
//! and is refused there), and a node that never answered is not evidence that the address is not one — so
//! the two refusals stay apart.

use super::read;
use crate::ZeusCtx;
use crate::context::ClientKind;
use serde_json::{Value, json};
use std::fmt;
use zeus_eth::alloy_primitives::Address;
use zeus_eth::currency::{Currency, ERC20Token};
use zeus_eth::types::ChainId;

/// Why a token could not be added.
///
/// Three kinds of "no", because the sentence a model has to say aloud differs: the chain could not describe
/// the address as a token, no node answered at all, or the store could not seal the write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TokenError {
   /// The chain could not describe this address as an ERC-20, so nothing was stored.
   Refused(String),
   /// No node answered, so nothing was stored.
   Network(String),
   /// The write could not be sealed to disk.
   Store(String),
}

impl fmt::Display for TokenError {
   fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
      match self {
         Self::Refused(message) | Self::Network(message) => f.write_str(message),
         Self::Store(message) => write!(
            f,
            "the write could not be sealed to disk: {message}"
         ),
      }
   }
}

impl std::error::Error for TokenError {}

/// The token one address names on one chain, from the app's list when it is already there.
///
/// A listed token costs no node call: the list is what an earlier add stored, and its symbol and decimals
/// are the ones a portfolio row is already drawing.
pub async fn resolve(
   ctx: &ZeusCtx,
   chain: u64,
   address: Address,
) -> Result<ERC20Token, TokenError> {
   if ChainId::new(chain).is_err() {
      return Err(TokenError::Refused(format!(
         "chain {chain} is not one Zeus supports"
      )));
   }

   if let Some(token) = ctx.read(|ctx| ctx.currency_db.get_erc20_token(chain, address)) {
      return Ok(token);
   }

   ctx.get_token(chain, address).await.map_err(|error| {
      // `get_token` fails in two ways that must not be one answer: no endpoint was usable, or a node could
      // not describe the address. Only an endpoint that exists makes the second the address's own fault.
      if ctx.get_client_manager().get_best_rpc(chain).is_some() {
         TokenError::Refused(format!(
            "chain {chain} could not describe {address:#x} as an ERC-20 token: {error}"
         ))
      } else {
         TokenError::Network(format!(
            "chain {chain} has no usable endpoint, so nothing was read: {error}"
         ))
      }
   })
}

/// The token one address names on one chain, read from the chain **without** filing it in the app's list.
///
/// [`resolve`] answers a caller that may add a token: it hands the address to `ZeusCtx::get_token`, which
/// files every contract it reads in the list every wallet's picker draws. A read tool may describe a token,
/// but adding one is `settings.currencies.write`, so this is the same lookup with the filing step left out:
/// a token the list already carries is answered from it, and one it does not is read and returned, never
/// stored.
pub async fn resolve_for_read(
   ctx: &ZeusCtx,
   chain: u64,
   address: Address,
) -> Result<ERC20Token, TokenError> {
   if ChainId::new(chain).is_err() {
      return Err(TokenError::Refused(format!(
         "chain {chain} is not one Zeus supports"
      )));
   }

   if let Some(token) = ctx.read(|ctx| ctx.currency_db.get_erc20_token(chain, address)) {
      return Ok(token);
   }

   let manager = ctx.get_client_manager();

   let Some(rpc) = manager.get_best_rpc(chain) else {
      return Err(TokenError::Network(format!(
         "chain {chain} has no usable endpoint, so nothing was read"
      )));
   };

   let client = manager
      .client_for(&rpc, ClientKind::Short)
      .await
      .map_err(|error| TokenError::Network(error.to_string()))?;

   ERC20Token::new(client, address, chain).await.map_err(|error| {
      TokenError::Refused(format!(
         "chain {chain} could not describe {address:#x} as an ERC-20 token: {error}"
      ))
   })
}

/// Ask the chain for this one token's balance, so the answer is not what the last portfolio sync left.
///
/// The manager logs a batch that fails and keeps the balance it had, so this answers nothing either way:
/// "the chain says none" is told apart from "no node answered" by [`ZeusCtx::has_token_balance`], which is
/// where the answer's warning comes from.
pub async fn refresh_balance(ctx: &ZeusCtx, owner: Address, chain: u64, token: &ERC20Token) {
   // With no endpoint to ask, the manager's retries would sleep through their whole ladder before saying
   // what is already known here: the balance cannot be read. That is the warning's job, not a minute.
   if ctx.get_client_manager().get_best_rpc(chain).is_none() {
      return;
   }

   let manager = ctx.balance_manager();

   let updated = manager
      .update_tokens_balance(
         ctx.clone(),
         chain,
         owner,
         vec![token.clone()],
         false,
      )
      .await;

   if let Err(error) = updated {
      tracing::warn!(
         "Could not read the balance of {:#x} on chain {chain}: {error}",
         token.address
      );
   }
}

/// Add one token to the list Zeus keeps, and answer the row that now names it.
///
/// `Ok` only once the list is sealed: a caller told the write succeeded has to be able to read it back after
/// a restart.
pub async fn add_to_currency_db(
   ctx: &ZeusCtx,
   chain: u64,
   address: Address,
) -> Result<Value, TokenError> {
   let added = ctx.read(|ctx| ctx.currency_db.get_erc20_token(chain, address).is_none());
   let token = resolve(ctx, chain, address).await?;

   // `resolve` files what it reads as it reads it, which is what a second call answers from; the write is
   // repeated here so that filing a token is one named step rather than a side effect nobody points at.
   ctx.write(|ctx| ctx.currency_db.insert_token(chain, token.clone()));

   save(ctx)?;

   Ok(json!({
      "chain": chain,
      "token": read::token_row(&token),
      "added": added,
   }))
}

/// Add one token to one wallet's portfolio, with the list entry a portfolio row is read through.
///
/// The list entry is a no-op for a token it already carries; what this call really adds is the portfolio
/// row. The balance is refreshed first, so the answer is the row the wallet's page will draw, and the app's
/// own pool discovery is started afterwards: pricing needs a pool, and a scan is not something to hold a
/// tool's answer on.
pub async fn add_to_portfolio(
   ctx: &ZeusCtx,
   owner: Address,
   chain: u64,
   address: Address,
) -> Result<Value, TokenError> {
   let listed = ctx.read(|ctx| ctx.currency_db.get_erc20_token(chain, address).is_some());
   let token = resolve(ctx, chain, address).await?;

   refresh_balance(ctx, owner, chain, &token).await;

   if !listed {
      ctx.write(|ctx| ctx.currency_db.insert_token(chain, token.clone()));
   }

   let mut portfolio = ctx.get_portfolio(chain, owner);
   let added = !portfolio.has_token(&token);

   portfolio.add_token(token.clone());
   ctx.write_wallet_state(|state| state.portfolio_db.insert_portfolio(chain, owner, portfolio));
   ctx.update_public_data(chain, owner);

   save(ctx)?;
   ctx.save_wallet_state().map_err(|error| TokenError::Store(error.to_string()))?;

   price_in_background(ctx, owner, chain, token.clone());

   let mut row = ctx.read(|ctx| read::token_holding(ctx, owner, chain, &token));
   row["added"] = json!(added);

   Ok(row)
}

/// Seal the token list to disk, reporting a failure [`ZeusCtx::save_currency_db`] only logs.
fn save(ctx: &ZeusCtx) -> Result<(), TokenError> {
   let key = ctx
      .read_vault(|vault| vault.wallet_state_key())
      .map_err(|error| TokenError::Store(error.to_string()))?;

   let token_db = ctx.read(|ctx| ctx.currency_db.clone());

   token_db.save(&key).map_err(|error| TokenError::Store(error.to_string()))
}

/// Start the app's own pool discovery for a token that was just added.
///
/// The same three steps the GUI's add-token flow runs, in the same order, on a task of its own: a token
/// gains a dollar price only once a pool it trades in is tracked, and finding one costs several round trips
/// — none of which an agent's answer should wait on.
fn price_in_background(ctx: &ZeusCtx, owner: Address, chain: u64, token: ERC20Token) {
   let ctx = ctx.clone();

   ctx.rt().spawn(async move {
      let pool_manager = ctx.pool_manager();

      if let Err(error) = pool_manager
         .discover_pools_for_tokens(ctx.clone(), chain, vec![token.clone()])
         .await
      {
         tracing::warn!(
            "Could not discover pools for {:#x} on chain {chain}: {error}",
            token.address
         );
         return;
      }

      if let Err(error) = pool_manager
         .update_for_currencies(ctx.clone(), chain, vec![Currency::from(token)])
         .await
      {
         tracing::warn!(
            "Could not price the pools of the token just added on chain {chain}: {error}"
         );
         return;
      }

      ctx.update_public_data(chain, owner);

      if let Err(error) = ctx.save_wallet_state() {
         tracing::error!("Could not save the portfolio after pricing a new token: {error}");
      }
   });
}

#[cfg(test)]
mod tests {
   use super::*;
   use zeus_eth::alloy_primitives::U256;

   fn ctx() -> ZeusCtx {
      ZeusCtx::new(crate::platform::runtime::test_handle())
   }

   fn listed() -> ERC20Token {
      ERC20Token::from_components(
         1,
         Address::repeat_byte(0x5c),
         "USDC",
         "USD Coin",
         6,
         U256::from(1_000_000_000_000u64),
      )
   }

   /// A token the app already knows is answered from its own list: nothing is asked of a node to describe
   /// what it has described, which is also why this test needs no endpoint.
   #[tokio::test]
   async fn a_listed_token_resolves_without_a_node() {
      let ctx = ctx();
      ctx.write(|ctx| ctx.currency_db.insert_token(1, listed()));

      let token = resolve(&ctx, 1, listed().address).await.expect("the listed token");

      assert_eq!(token, listed());
   }

   /// An address the app has never seen needs a node, and a build with no usable endpoint has to say so
   /// rather than describe the address as something that is not a token.
   #[tokio::test]
   async fn an_unlisted_token_with_no_endpoint_is_a_network_refusal() {
      let ctx = ctx();
      let address = Address::repeat_byte(0xcd);

      let error = resolve(&ctx, 1, address).await.expect_err("nothing can describe it");

      assert!(
         matches!(error, TokenError::Network(_)),
         "{error:?}"
      );
      assert!(
         ctx.read(|ctx| ctx.currency_db.get_erc20_token(1, address)).is_none(),
         "a refusal stores nothing"
      );
   }

   /// A chain Zeus does not support is refused before a store or a node is involved.
   #[tokio::test]
   async fn an_unsupported_chain_is_refused_first() {
      let ctx = ctx();

      assert!(matches!(
         resolve(&ctx, 9_999, listed().address).await,
         Err(TokenError::Refused(_))
      ));
   }
}

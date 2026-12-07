//! One token contract: what a wallet holds of it, and the app's own record of it.
//!
//! A balance is the read an untracked token still answers: asking what a wallet holds of a token must not
//! require adding it first, which is why this tool exists at all. The adds go the other way — the app's
//! list, then one wallet — and they are two switches, because a list entry is every wallet's picker and a
//! portfolio is one wallet's page.
//!
//! Both adds answer the row they stored and leave the audit to the gate in front of the call, which knows
//! the wallet and the chain the arguments named. A balance nobody confirmed says so in a warning: a zero
//! the app never read is not a zero the chain reported.

use super::{
   Call, ToolFuture, ToolOutput, ToolSpec, Warning, chain_argument, gate_write, read_error,
   required_address, wallet_argument,
};
use crate::error::{ErrorCode, ToolError};
use crate::protocol::types::Annotations;
use serde_json::Value;
use zeus_core::agent::tokens::{self, TokenError};
use zeus_core::agent::{Intent, read};
use zeus_core::ui;

/// The switch reading a wallet's holdings needs: the portfolio's own read capability.
const BALANCE_CAPABILITY: &str = "wallet.read.portfolio";

/// The switch adding a token to the list every wallet's picker reads.
const ADD_CAPABILITY: &str = "settings.currencies.write";

pub const BALANCE: ToolSpec = ToolSpec {
   name: "token_balance",
   title: "One token's balance",
   description: "How much of one ERC-20 token a wallet holds on one chain, whether or not the wallet \
      tracks it: the balance is read from the chain, so a token nobody added still answers. The answer \
      says whether the portfolio and the app's own token list already carry the token, and an unpriced \
      token reports usd.known false rather than a zero.",
   schema: r#"{"type": "object", "properties": {"wallet": {"type": "string",
      "description": "The wallet's address, as wallet_list shows it."}, "chain": {"type": "integer",
      "description": "The chain the token lives on."}, "token": {"type": "string",
      "description": "The token contract's address, full and 0x-prefixed."}}, "required": ["wallet",
      "chain", "token"], "additionalProperties": false}"#,
   annotations: Annotations::READ,
   capability: Some(BALANCE_CAPABILITY),
   call: balance,
};

pub const ADD: ToolSpec = ToolSpec {
   name: "currency_add",
   title: "Add a token to Zeus",
   description: "Add one ERC-20 token to the list Zeus keeps for every wallet's pickers, on one chain. \
      Nothing is stored for an address the chain does not describe as a token, and the answer says \
      whether it was already there. This changes no wallet's portfolio: portfolio_add_token does that, \
      and it adds this list entry too.",
   schema: r#"{"type": "object", "properties": {"chain": {"type": "integer",
      "description": "The chain the token lives on."}, "token": {"type": "string",
      "description": "The token contract's address, full and 0x-prefixed."}},
      "required": ["chain", "token"], "additionalProperties": false}"#,
   annotations: Annotations {
      read_only: false,
      destructive: false,
      // Describing the contract reads a node, which is what this hint means.
      open_world: true,
   },
   capability: Some(ADD_CAPABILITY),
   call: add,
};

fn balance(call: &Call, arguments: Value) -> ToolFuture<'_> {
   Box::pin(async move {
      let wallet = wallet_argument(&arguments)?;
      let chain = chain_argument(&arguments)?.ok_or_else(|| {
         ToolError::validation("chain is required: a token's balance is one chain's")
      })?;
      let address = required_address(&arguments, "token")?;

      // A read may describe a token; adding one to the app's list is `settings.currencies.write`, so this
      // resolves without filing the contract the caller named.
      let token = tokens::resolve_for_read(&call.ctx, chain, address).await.map_err(token_error)?;

      tokens::refresh_balance(&call.ctx, wallet, chain, &token).await;

      let value = call
         .ctx
         .read(|ctx| read::token_balance(ctx, &call.profile, wallet, chain, &token))
         .map_err(read_error)?;

      let mut output = ToolOutput::new(value);

      if !call.ctx.read(|ctx| ctx.has_token_balance(chain, wallet, address)) {
         output.warnings.push(unread_balance());
      }

      Ok(output)
   })
}

fn add(call: &Call, arguments: Value) -> ToolFuture<'_> {
   Box::pin(async move {
      let chain = chain_argument(&arguments)?
         .ok_or_else(|| ToolError::validation("chain is required: a token lives on one chain"))?;
      let address = required_address(&arguments, "token")?;

      let detail = format!("Add {address:#x} on chain {chain} to the token list");

      gate_write(
         call,
         "currency_add",
         &intent(),
         &format!("Let the agent add a token on chain {chain} to Zeus's token list?"),
         &detail,
      )
      .await?;

      let value = tokens::add_to_currency_db(&call.ctx, chain, address)
         .await
         .map_err(token_error)?;

      // A token the list already carried was not a change, so nothing is said out loud for it.
      if value["added"].as_bool() == Some(true) {
         ui::announce(&format!(
            "Agent added a token on chain {chain} to the token list"
         ));
      }

      Ok(ToolOutput::new(value))
   })
}

/// The intent one call of the add is decided against.
fn intent() -> Intent {
   Intent::GlobalWrite {
      capability: ADD_CAPABILITY,
   }
}

/// What an answer says when no node answered for the balance it carries.
///
/// The balance manager keeps the balance it had when a batch fails, and a token it was never asked about
/// reads as zero, so the number alone cannot say which happened — this can.
pub(super) fn unread_balance() -> Warning {
   Warning {
      code: "BALANCE_UNAVAILABLE",
      message: "no node answered for this token's balance".to_owned(),
      effect: "a zero in balance is not a confirmed zero; everything else in this answer still holds",
   }
}

/// The refusal a failed token read becomes.
///
/// "The chain does not describe this address as a token" is the caller's to fix; "no node answered" says
/// nothing about the address, so the two must not be reported as one.
pub(super) fn token_error(error: TokenError) -> ToolError {
   match error {
      TokenError::Refused(message) => ToolError::new(ErrorCode::Unsupported, message)
         .with_hint("Nothing was stored. Check the address and the chain, then try again."),
      TokenError::Network(message) => ToolError::new(ErrorCode::Network, message)
         .with_hint("Nothing was stored. Retry once a node answers."),
      TokenError::Store(message) => ToolError::internal(message)
         .with_hint("The change is in this session but was not sealed to disk; report it."),
   }
}

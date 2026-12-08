use crate::ZeusCtx;
use alloy_sol_types::SolEvent;
use anyhow::anyhow;
use serde::{Deserialize, Serialize};
use zeus_eth::{
   alloy_primitives::{Address, Log, U256},
   currency::ERC20Token,
   nft::NftToken,
   utils::NumericValue,
};
use zeus_railgun::abi::railgun::TokenType;
use zeus_railgun::{
   abi::railgun::{RailgunSmartWallet, TokenData},
   caip::AssetId,
};

fn default_fee_token() -> Option<ERC20Token> {
   Some(ERC20Token::wrapped_native_token(1))
}

/// Decoded Railgun shield event
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShieldParams {
   pub chain: u64,
   pub recipient: Option<String>,
   pub asset: AssetId,
   pub amount_wei: U256,
   pub erc20: Option<ERC20Token>,
   /// The token itself, when the shielded asset is one. `None` for ERC-20s, and also for an ERC-721
   /// whose metadata could not be read — the `asset` still carries the collection and the token id.
   #[serde(default)]
   pub nft: Option<NftToken>,
   pub amount: Option<NumericValue>,
   pub amount_usd: Option<NumericValue>,
   pub fee: Option<NumericValue>,
   pub fee_usd: Option<NumericValue>,
}

impl ShieldParams {
   pub async fn from_log(ctx: ZeusCtx, chain: u64, log: &Log) -> Result<Vec<Self>, anyhow::Error> {
      if let Ok(decoded) = <RailgunSmartWallet::Shield as SolEvent>::decode_log(log) {
         let mut events = Vec::new();

         if decoded.fees.len() != decoded.commitments.len() {
            tracing::warn!(
               "Shield event fees/commitments length mismatch: fees={}, commitments={}",
               decoded.fees.len(),
               decoded.commitments.len()
            );
         }

         for (idx, commitment) in decoded.commitments.iter().enumerate() {
            let fee_wei = decoded.fees.get(idx).copied().unwrap_or_else(|| {
               tracing::warn!("No fee at index {} for Shield event", idx);
               U256::ZERO
            });

            let asset: AssetId = commitment.token.clone().into();
            let amount_wei: U256 = commitment.value.saturating_to();
            let mut erc20 = None;
            let mut nft = None;
            let mut amount_fmt_opt = None;
            let mut amount_usd_opt = None;
            let mut fee_fmt_opt = None;
            let mut fee_usd_opt = None;

            if asset.is_erc20() {
               let token_addr = asset.erc20_address().unwrap();
               let token = ctx.get_token(chain, token_addr).await?;

               let amount = NumericValue::format_wei(amount_wei, token.decimals);
               let amount_usd = ctx.get_token_value_for_amount(amount.f64(), &token);

               let fee = NumericValue::format_wei(fee_wei, token.decimals);
               let fee_usd = ctx.get_token_value_for_amount(fee.f64(), &token);

               amount_fmt_opt = Some(amount);
               amount_usd_opt = Some(amount_usd);
               fee_fmt_opt = Some(fee);
               fee_usd_opt = Some(fee_usd);
               erc20 = Some(token);
            }

            // An NFT shield, either standard: the asset already carries the collection and the token id,
            // and a failed lookup costs the name and the art, never the event.
            if let AssetId::Erc721(collection, token_id) | AssetId::Erc1155(collection, token_id) =
               &asset
            {
               match ctx.get_nft(chain, *collection, *token_id).await {
                  Ok(token) => nft = Some(token),
                  Err(e) => tracing::warn!("Could not resolve shielded NFT {}", e),
               }
            }

            // Shield fees are taken in the shielded asset, so what a fee means depends on the standard.
            // An ERC-721 is indivisible and cannot pay one — a non-zero fee would mean the event was
            // misread, not that a fee was charged. An ERC-1155 is a quantity of an id, divisible like an
            // ERC-20, so it does pay its own fee; both numbers are counted in whole units, and neither
            // has a pool price to value it by.
            match &asset {
               AssetId::Erc721(..) => {
                  if !fee_wei.is_zero() {
                     tracing::warn!("Non-zero fee {} on an ERC-721 shield", fee_wei);
                  }
               }
               AssetId::Erc1155(..) => {
                  amount_fmt_opt = Some(NumericValue::format_wei(amount_wei, 0));
                  fee_fmt_opt = Some(NumericValue::format_wei(fee_wei, 0));
               }
               AssetId::Erc20(_) => {}
            }

            let event = ShieldParams {
               chain,
               recipient: None,
               asset,
               amount_wei,
               erc20,
               nft,
               amount: amount_fmt_opt,
               amount_usd: amount_usd_opt,
               fee: fee_fmt_opt,
               fee_usd: fee_usd_opt,
            };

            events.push(event);
         }

         return Ok(events);
      }

      Err(anyhow!("Log decoding failed"))
   }
}

/// Railgun private (zk → zk) transfer, not decoded from a public ERC-20 log
/// built from the user intent
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrivateTransferParams {
   pub chain: u64,
   /// Recipient 0zk address
   pub recipient: String,
   pub asset: AssetId,
   pub erc20: Option<ERC20Token>,
   /// The token itself for an NFT transfer, resolved on the shield side's terms. `None` for an ERC-20.
   #[serde(default)]
   pub nft: Option<NftToken>,
   pub amount_wei: U256,
   pub amount: Option<NumericValue>,
   pub amount_usd: Option<NumericValue>,
}

/// Decoded unshield Railgun event
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnshieldParams {
   pub chain: u64,
   pub recipient: Address,
   pub token_data: TokenData,
   pub erc20: Option<ERC20Token>,
   /// The token itself for an ERC-721 unshield, resolved on the shield side's terms. `None` for an
   /// ERC-20, and for an ERC-721 whose metadata could not be read — `token_data` still names it.
   #[serde(default)]
   pub nft: Option<NftToken>,
   pub amount_wei: U256,
   pub amount: Option<NumericValue>,
   pub amount_usd: Option<NumericValue>,
   pub fee: Option<NumericValue>,
   pub fee_usd: Option<NumericValue>,
   pub is_self_broadcast: bool,
   #[serde(default = "default_fee_token")]
   pub fee_token: Option<ERC20Token>,
   pub broadcaster_fee: Option<NumericValue>,
   pub broadcaster_fee_usd: Option<NumericValue>,
}

impl UnshieldParams {
   pub async fn from_log(ctx: ZeusCtx, chain: u64, log: &Log) -> Result<Self, anyhow::Error> {
      if let Ok(decoded) = <RailgunSmartWallet::Unshield as SolEvent>::decode_log(log) {
         if decoded.token.tokenType == TokenType::ERC20 {
            let erc20 = ctx.get_token(chain, decoded.token.tokenAddress).await?;
            let amount = NumericValue::format_wei(decoded.amount, erc20.decimals);
            let amount_usd = ctx.get_token_value_for_amount(amount.f64(), &erc20);
            let fee = NumericValue::format_wei(decoded.fee, erc20.decimals);
            let fee_usd = ctx.get_token_value_for_amount(fee.f64(), &erc20);

            return Ok(Self {
               chain,
               recipient: decoded.to,
               token_data: decoded.token.clone(),
               amount_wei: decoded.amount,
               erc20: Some(erc20),
               nft: None,
               amount: Some(amount),
               amount_usd: Some(amount_usd),
               fee: Some(fee),
               fee_usd: Some(fee_usd),
               is_self_broadcast: false,
               fee_token: None,
               broadcaster_fee: None,
               broadcaster_fee_usd: None,
            });
         }

         // An NFT unshield, either standard: both take the same metadata path, where a failed lookup
         // costs the name and the art and never the event.
         if matches!(
            decoded.token.tokenType,
            TokenType::ERC721 | TokenType::ERC1155
         ) {
            let asset: AssetId = decoded.token.clone().into();
            let nft = match asset {
               AssetId::Erc721(collection, token_id) | AssetId::Erc1155(collection, token_id) => {
                  match ctx.get_nft(chain, collection, token_id).await {
                     Ok(token) => Some(token),
                     Err(e) => {
                        tracing::warn!("Could not resolve unshielded NFT {}", e);
                        None
                     }
                  }
               }
               _ => None,
            };

            // An ERC-1155 is a quantity of an id: its value is the amount and it pays its own fee, both
            // counted in whole units and neither with a pool price to value it by. An ERC-721 is
            // indivisible — one token, and it cannot pay a fee at all.
            let (amount, fee) = match asset {
               AssetId::Erc1155(..) => (
                  Some(NumericValue::format_wei(decoded.amount, 0)),
                  Some(NumericValue::format_wei(decoded.fee, 0)),
               ),
               _ => (None, None),
            };

            return Ok(Self {
               chain,
               recipient: decoded.to,
               token_data: decoded.token.clone(),
               amount_wei: decoded.amount,
               erc20: None,
               nft,
               amount,
               amount_usd: None,
               fee,
               fee_usd: None,
               is_self_broadcast: false,
               fee_token: None,
               broadcaster_fee: None,
               broadcaster_fee_usd: None,
            });
         }

         return Ok(Self {
            chain,
            recipient: decoded.to,
            token_data: decoded.token.clone(),
            amount_wei: decoded.amount,
            erc20: None,
            nft: None,
            amount: None,
            amount_usd: None,
            fee: None,
            fee_usd: None,
            is_self_broadcast: false,
            fee_token: None,
            broadcaster_fee: None,
            broadcaster_fee_usd: None,
         });
      } else {
         Err(anyhow!("Log decoding failed"))
      }
   }
}

use anyhow::anyhow;
use serde::{Deserialize, Serialize};
use zeus_eth::{
   abi::{erc721, erc1155},
   alloy_primitives::{Address, Log, U256},
   nft::NftStandard,
};

/// An NFT transfer, mint or burn, decoded from one log.
///
/// One params per moved token: an ERC-1155 `TransferBatch` is a single log carrying N transfers, and
/// the decode pipeline's `DecodeOutcome::Many` already carries what one log cannot.
///
/// Approvals are **not** here — see [`super::NftApproveParams`]. A transfer moves a token and an
/// approval grants an operator, so folding both into one struct meant every consumer had to ask
/// which of the two it was holding.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NftTransferParams {
   pub chain: u64,
   pub standard: NftStandard,
   /// The collection that emitted the log — for an NFT there is no other contract involved.
   pub collection: Address,
   /// The token this concerns.
   ///
   /// A transfer always names one, so this is always `Some` — the `Option` is kept because the
   /// struct is persisted inside `TransactionAnalysis`, and narrowing the field would change the
   /// serde shape and stop every already-stored event from loading.
   pub token_id: Option<U256>,
   /// How many units moved: `1` for every ERC-721 transfer (the id *is* the thing), the event's
   /// value for ERC-1155.
   pub amount: U256,
   pub from: Address,
   pub to: Address,
   pub is_mint: bool,
   pub is_burn: bool,
}

impl NftTransferParams {
   pub fn name(&self) -> String {
      match self {
         Self { is_mint: true, .. } => "NFT Mint".to_string(),
         Self { is_burn: true, .. } => "NFT Burn".to_string(),
         _ => "NFT Transfer".to_string(),
      }
   }

   /// Decode any NFT transfer log.
   ///
   /// The per-standard halves are separate and pure, so this needs nothing but the log: every
   /// transfer shape identifies its own standard, unlike `ApprovalForAll` which ERC-721 and
   /// ERC-1155 emit identically (that one is decoded by [`super::NftApproveParams`]).
   pub fn from_log(chain: u64, log: &Log) -> Result<Vec<Self>, anyhow::Error> {
      if let Some(params) = Self::from_erc721_transfer(chain, log) {
         return Ok(vec![params]);
      }

      if let Some(params) = Self::from_erc1155_transfer(chain, log) {
         return Ok(params);
      }

      Err(anyhow!("Not an NFT transfer log"))
   }

   /// ERC-721 `Transfer(address indexed from, address indexed to, uint256 indexed tokenId)`.
   ///
   /// Its topic0 is the same as the ERC-20 `Transfer`'s, and the two are told apart by **topic count**:
   /// ERC-721 indexes the token id (4 topics, empty data) while ERC-20 leaves the value in data (3
   /// topics). This is the *strict* decoder, which is why the ladder must try it **before** the
   /// fungible attempt (`decode/topic.rs`): `TransferParams::new` is not a fungible decoder — it
   /// accepts an ERC-721 `Transfer` as well and reports `is_erc20_transfer() == false` for it — so a
   /// fungible attempt ahead of this branch swallows every ERC-721 transfer and this arm is never
   /// reached at all.
   fn from_erc721_transfer(chain: u64, log: &Log) -> Option<Self> {
      let decoded = erc721::decode_transfer_log(log).ok()?;

      Some(Self {
         chain,
         standard: NftStandard::Erc721,
         collection: log.address,
         token_id: Some(decoded.tokenId),
         amount: U256::from(1),
         from: decoded.from,
         to: decoded.to,
         is_mint: decoded.from.is_zero(),
         is_burn: decoded.to.is_zero(),
      })
   }

   /// ERC-1155 `TransferSingle` and `TransferBatch` — their own topic0s, so nothing else in the ladder
   /// can be confused for them.
   fn from_erc1155_transfer(chain: u64, log: &Log) -> Option<Vec<Self>> {
      if let Ok(decoded) = erc1155::decode_transfer_single_log(log) {
         return Some(vec![Self::erc1155(
            chain,
            log.address,
            decoded.from,
            decoded.to,
            decoded.id,
            decoded.value,
         )]);
      }

      let batch = erc1155::decode_transfer_batch_log(log).ok()?;
      let (from, to) = (batch.from, batch.to);

      // One event per `(id, amount)` pair. `zip` stops at the shorter array, so a malformed batch
      // yields fewer events rather than inventing a token with a missing amount.
      let events = batch
         .ids
         .into_iter()
         .zip(batch.values)
         .map(|(id, amount)| Self::erc1155(chain, log.address, from, to, id, amount))
         .collect();

      Some(events)
   }

   fn erc1155(
      chain: u64,
      collection: Address,
      from: Address,
      to: Address,
      id: U256,
      amount: U256,
   ) -> Self {
      Self {
         chain,
         standard: NftStandard::Erc1155,
         collection,
         token_id: Some(id),
         amount,
         from,
         to,
         is_mint: from.is_zero(),
         is_burn: to.is_zero(),
      }
   }
}

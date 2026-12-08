use crate::ZeusCtx;
use anyhow::anyhow;
use serde::{Deserialize, Serialize};
use zeus_eth::{
   abi::{erc165, erc721, erc1155},
   alloy_primitives::{Address, Log, U256},
   nft::NftStandard,
};

/// An NFT approval, decoded from one log.
///
/// Three on-chain shapes carry every ERC-721 / ERC-1155 approval, and this struct holds all
/// three without pretending they are the same shape:
///
/// | Emitted by | `token_id` | `approved` | `amount` |
/// |---|---|---|---|
/// | ERC-721 `Approval` (also EIP-4494 `permit`) | `Some(id)` | `None` | `None` |
/// | ERC-5216 `Approval` | `Some(id)` | `None` | `Some(value)` |
/// | `ApprovalForAll` | `None` | `Some(flag)` | `None` |
///
/// The `Option`s are load-bearing: `ApprovalForAll` grants a *boolean* for a whole collection
/// and ERC-5216 grants an *amount* for one id, so a single field could only express both by
/// inventing a meaning for one of them — `approved: false` silently reading as "zero
/// allowance", or a zero amount reading as "revoked operator".
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NftApproveParams {
   pub chain: u64,
   /// Which standard emitted the log, when it could be read.
   ///
   /// `None` is an answer here, not a missing one: `ApprovalForAll` carries no standard, ERC-721 and
   /// ERC-1155 emit it byte-identically, and only the contract's own ERC-165 answer can tell them
   /// apart — so a probe that could not be made (no node for the chain, or a transport failure)
   /// leaves the standard **unobserved**. Naming one anyway would be a guess the event does not
   /// support, and once rendered it reads as something read off the chain.
   pub standard: Option<NftStandard>,
   /// The collection that emitted the log — an NFT has no other contract involved.
   pub collection: Address,
   /// `None` for a collection-wide `ApprovalForAll`, which has no id: a zero id would read as a
   /// real token in the UI and as a real key in the approval store.
   pub token_id: Option<U256>,
   /// Whose approval it is.
   pub owner: Address,
   /// The operator being approved.
   pub operator: Address,
   /// `ApprovalForAll`'s flag. `Some(false)` is a **revocation**, which is still an approval.
   pub approved: Option<bool>,
   /// ERC-5216's allowance for this id. `Some(0)` is a revocation.
   pub amount: Option<U256>,
   /// Set when this event clears a per-token ERC-721 approval.
   ///
   /// The one thing the three shapes cannot say through their `Option`s: `approve` writes the new
   /// operator into the log and a revoke writes the zero address, so for this shape the log cannot
   /// say *whose* rights it took — and the screens that show a revocation have to name them. A
   /// revoke therefore keeps `operator` as the address the grant is being taken from and says what
   /// it is here. The other two shapes need nothing: their own value is the answer
   /// (`approved: false`, `amount: 0`).
   ///
   /// Defaulted, because a vault written before this field has records without it — and those keep
   /// reading as revocations through the zero operator.
   #[serde(default)]
   pub revoked: bool,
}

impl NftApproveParams {
   /// Whether this approval grants nothing.
   ///
   /// Each shape says "no" its own way, and none of them is a missing value: `ApprovalForAll` sets
   /// the flag false, ERC-5216 sets the allowance to zero, and an ERC-721 per-token revoke writes
   /// the zero address into the field that would name the operator.
   ///
   /// That last one is why [`Self::revoked`] exists — the zero address says *what* happened but not
   /// whose rights went with it, so a revocation keeps the operator it is taking the grant from and
   /// says so there. The zero check stays for a revocation decoded from a log, where that is all the
   /// log carries, and for records written before the field existed.
   pub fn is_revoke(&self) -> bool {
      if let Some(approved) = self.approved {
         return !approved;
      }
      if let Some(amount) = &self.amount {
         return amount.is_zero();
      }
      self.revoked || self.operator.is_zero()
   }

   /// Whether this approval covers the whole collection rather than one token.
   pub fn is_collection_wide(&self) -> bool {
      self.token_id.is_none()
   }

   /// Whether this is the ERC-721 per-token shape, where a token has at most one operator at a time.
   ///
   /// `ApprovalForAll` is the only other ERC-721 approval and it has no token id, so an ERC-721
   /// approval that names a token *is* this shape.
   pub fn is_erc721_per_token(&self) -> bool {
      self.standard.is_some_and(|standard| standard.is_erc721()) && self.token_id.is_some()
   }

   pub fn name(&self) -> &str {
      if self.is_revoke() {
         "Revoke NFT Approval"
      } else {
         "NFT Approval"
      }
   }

   /// Decode any NFT approval log.
   ///
   /// The three pure halves are separate so they can be tested without a context. Only
   /// `ApprovalForAll` needs one: ERC-721 and ERC-1155 emit a **byte-identical** log for it, so
   /// the standard has to be asked of the contract itself.
   ///
   /// Order matters only in that the two single-token shapes must be tried before
   /// `ApprovalForAll`; they cannot shadow each other, since ERC-5216's `Approval` has its own
   /// topic0 and ERC-721's needs a fourth topic that ERC-5216 never sends. That mutual refusal
   /// is pinned in `zeus_eth::abi::erc1155`.
   pub async fn from_log(ctx: ZeusCtx, chain: u64, log: &Log) -> Result<Self, anyhow::Error> {
      if let Some(params) = Self::from_erc721_approval(chain, log) {
         return Ok(params);
      }

      if let Some(params) = Self::from_erc1155_approval(chain, log) {
         return Ok(params);
      }

      if let Some(mut params) = Self::from_approval_for_all(chain, log) {
         params.standard = Self::standard_of(ctx, chain, log.address).await;
         return Ok(params);
      }

      Err(anyhow!("Not an NFT approval log"))
   }

   /// ERC-721 `Approval(address indexed owner, address indexed approved, uint256 indexed tokenId)`.
   ///
   /// Its topic0 is the same as the ERC-20 `Approval`'s and the two are told apart by **topic
   /// count**: ERC-721 indexes the token id (4 topics, empty data) while ERC-20 leaves the value
   /// in data (3 topics). The decode fails on the other shape, which is what lets the ladder
   /// keep both without one shadowing the other.
   ///
   /// `approved` carries the operator, so the zero address here is a revocation rather than an
   /// absent value — which is why it lands in `operator` and `approved` stays `None`.
   pub fn from_erc721_approval(chain: u64, log: &Log) -> Option<Self> {
      let decoded = erc721::decode_approval_log(log).ok()?;

      Some(Self {
         chain,
         standard: Some(NftStandard::Erc721),
         collection: log.address,
         token_id: Some(decoded.tokenId),
         owner: decoded.owner,
         operator: decoded.approved,
         approved: None,
         amount: None,
         // The log writes the zero address to clear the approval, and that is all it carries — so a
         // revocation decoded here says so, and names the zero address because there is nobody else
         // it could name.
         revoked: decoded.approved.is_zero(),
      })
   }

   /// ERC-5216 `Approval(address indexed account, address indexed operator, uint256 id, uint256 amount)`.
   ///
   /// Its own topic0, and three topics: this `id` is **not** indexed, unlike ERC-721's.
   pub fn from_erc1155_approval(chain: u64, log: &Log) -> Option<Self> {
      let decoded = erc1155::decode_approval_log(log).ok()?;

      Some(Self {
         chain,
         standard: Some(NftStandard::Erc1155),
         collection: log.address,
         token_id: Some(decoded.id),
         owner: decoded.account,
         operator: decoded.operator,
         approved: None,
         amount: Some(decoded.amount),
         // The allowance says it: a zero allowance for this id is the revocation.
         revoked: false,
      })
   }

   /// `ApprovalForAll(address indexed owner, address indexed operator, bool approved)`.
   ///
   /// The struct is built with ERC-721 and corrected by the caller — the log carries no standard.
   pub fn from_approval_for_all(chain: u64, log: &Log) -> Option<Self> {
      let decoded = erc721::decode_approval_for_all_log(log).ok()?;

      Some(Self {
         chain,
         standard: Some(NftStandard::Erc721),
         collection: log.address,
         token_id: None,
         owner: decoded.owner,
         operator: decoded.operator,
         approved: Some(decoded.approved),
         amount: None,
         // The flag says it: an unset `ApprovalForAll` is the revocation.
         revoked: false,
      })
   }

   /// Which standard emitted an `ApprovalForAll`: the cached collection first (no call), then the
   /// contract's own ERC-165 answer.
   ///
   /// `None` when the contract could not be asked at all — no client for the chain, or a transport
   /// failure. The event is byte-identical for both standards, so an unanswered probe is *unobserved*
   /// rather than ERC-721: the row says so, and keeps the event either way.
   async fn standard_of(ctx: ZeusCtx, chain: u64, collection: Address) -> Option<NftStandard> {
      if let Some(collection) = ctx.read(|ctx| ctx.nft_db.get_collection(chain, collection)) {
         return Some(collection.standard);
      }

      let Ok(client) = ctx.get_client(chain).await else {
         return None;
      };

      match erc165::probe(client, collection).await {
         Ok(support) if support.is_erc1155() => Some(NftStandard::Erc1155),
         // The contract answered and it is not ERC-1155: for this event the candidates are ERC-721 and
         // ERC-1155, so this is an answer rather than a guess.
         Ok(_) => Some(NftStandard::Erc721),
         Err(_err) => {
            #[cfg(feature = "dev")]
            tracing::warn!("Could not read the standard of {collection}: {_err}");
            None
         }
      }
   }
}

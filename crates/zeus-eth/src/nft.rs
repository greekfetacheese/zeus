//! NFT (ERC-721 / ERC-1155) domain types.
//!
//! Deliberately separate from [`crate::currency`]: an NFT has no `decimals`, no fungible amount
//! and no pool price, so it must not enter the `Currency` enum — that enum stays fungible-only
//! and every existing match arm (price manager, AMM, swap, portfolio) is left alone.
//!
//! `name` / `symbol` and the standard live on [`NftCollection`] rather than on [`NftToken`]:
//! they are collection-level facts, so storing them per token would repeat the same strings for
//! every token a wallet holds.
//!
//! There is no `image` field here either — images are cached on disk and in
//! `assets::icons`, exactly like ERC-20 token icons. See the NFT icon store (task 4.2).

use crate::abi::erc165::Erc165Support;
use crate::abi::{erc165, erc721, erc1155};
use crate::utils::batch::{
   MULTICALL_CHUNK, NftRef, get_erc721_balances, get_erc721_owner_token_ids, get_erc721_owners,
   get_erc1155_balances,
};
use alloy_contract::private::{Network, Provider};
use alloy_primitives::{Address, Bytes, U256};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use tokio::sync::Semaphore;

/// Which NFT standard a collection implements.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NftStandard {
   Erc721,
   Erc1155,
}

impl NftStandard {
   pub fn is_erc721(&self) -> bool {
      matches!(self, Self::Erc721)
   }

   pub fn is_erc1155(&self) -> bool {
      matches!(self, Self::Erc1155)
   }
}

impl fmt::Display for NftStandard {
   fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
      f.write_str(match self {
         Self::Erc721 => "ERC-721",
         Self::Erc1155 => "ERC-1155",
      })
   }
}

/// An NFT collection (a contract) on one chain.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NftCollection {
   pub chain_id: u64,
   pub address: Address,
   pub standard: NftStandard,
   /// From `name()`. `None` when the contract does not implement it.
   pub name: Option<String>,
   /// From `symbol()`. `None` when the contract does not implement it.
   pub symbol: Option<String>,
}

impl NftCollection {
   /// Resolve a collection by address: standard via ERC-165, then `name()` / `symbol()`.
   ///
   /// Errors when the address is not an ERC-721 or ERC-1155 contract, so a pasted ERC-20 address
   /// is rejected here rather than producing a nonsense collection.
   ///
   /// `name()` / `symbol()` are attempted rather than gated on ERC-165: ERC-1155 does not
   /// standardize them at all, and plenty of contracts implement a call without advertising the
   /// interface (the same trap as `uri()`). A failure just yields `None`.
   pub async fn fetch<P, N>(
      client: P,
      chain_id: u64,
      address: Address,
   ) -> Result<Self, anyhow::Error>
   where
      P: Provider<N> + Clone + 'static,
      N: Network,
   {
      let support = erc165::probe(client.clone(), address).await?;
      Self::with_support(client, chain_id, address, support).await
   }

   /// The body of [`fetch`], taking an ERC-165 sweep the caller has already paid for.
   ///
   /// [`collections_of`] has to probe a contract to learn it is enumerable; without this it would
   /// sweep every discovered collection a second time.
   async fn with_support<P, N>(
      client: P,
      chain_id: u64,
      address: Address,
      support: Erc165Support,
   ) -> Result<Self, anyhow::Error>
   where
      P: Provider<N> + Clone + 'static,
      N: Network,
   {
      let standard = if support.is_erc721() {
         NftStandard::Erc721
      } else if support.is_erc1155() {
         NftStandard::Erc1155
      } else {
         anyhow::bail!("{address} is not an ERC-721 or ERC-1155 contract");
      };

      let name = erc721::collection_name(address, client.clone()).await.ok();
      let symbol = erc721::collection_symbol(address, client).await.ok();

      Ok(Self {
         chain_id,
         address,
         standard,
         name,
         symbol,
      })
   }

   pub fn is_erc721(&self) -> bool {
      self.standard.is_erc721()
   }

   pub fn is_erc1155(&self) -> bool {
      self.standard.is_erc1155()
   }
}

/// One concrete NFT: a collection plus a token id.
///
/// Identity is `(chain_id, collection, token_id)` — metadata is deliberately excluded so a token
/// whose metadata was refreshed or never fetched is still the same token.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NftToken {
   pub chain_id: u64,
   pub collection: Address,
   pub token_id: U256,
   pub standard: NftStandard,
   /// `tokenURI` (ERC-721) or `uri` (ERC-1155) for **this** token, with any `{id}` placeholder
   /// already expanded. `None` when the contract exposes no metadata.
   pub metadata_uri: Option<String>,
}

impl PartialEq for NftToken {
   fn eq(&self, other: &Self) -> bool {
      self.chain_id == other.chain_id
         && self.collection == other.collection
         && self.token_id == other.token_id
   }
}

impl Eq for NftToken {}

/// Consistent with [`NftToken::eq`] (unlike `ERC20Token`, whose `Ord` only compares the address
/// while `Eq` also compares the chain — keep these in sync here).
impl Ord for NftToken {
   fn cmp(&self, other: &Self) -> Ordering {
      (self.chain_id, self.collection, self.token_id).cmp(&(
         other.chain_id,
         other.collection,
         other.token_id,
      ))
   }
}

impl PartialOrd for NftToken {
   fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
      Some(self.cmp(other))
   }
}

impl Hash for NftToken {
   fn hash<H: Hasher>(&self, state: &mut H) {
      self.chain_id.hash(state);
      self.collection.hash(state);
      self.token_id.hash(state);
   }
}

impl NftToken {
   /// Resolve one token of an already-resolved [`NftCollection`].
   ///
   /// Takes the collection rather than a bare address because resolving the standard costs an
   /// ERC-165 sweep, and the standard cannot change per token.
   ///
   /// The metadata call is attempted and tolerated: contracts implement `tokenURI` / `uri`
   /// without advertising the ERC-165 metadata interface, so a gate would drop working metadata.
   pub async fn fetch<P, N>(
      client: P,
      collection: &NftCollection,
      token_id: U256,
   ) -> Result<Self, anyhow::Error>
   where
      P: Provider<N> + Clone + 'static,
      N: Network,
   {
      let metadata_uri = match collection.standard {
         NftStandard::Erc721 => erc721::token_uri(collection.address, token_id, client).await.ok(),
         NftStandard::Erc1155 => erc1155::uri(collection.address, token_id, client).await.ok(),
      }
      .filter(|uri| !uri.trim().is_empty())
      // A URI that cannot be expanded within the bound — or that carries no placeholder and is itself
      // past it — is no metadata URI at all: `None`, not the unexpanded `{id}` the icon fetcher would
      // otherwise request live.
      .and_then(|uri| expand_id_placeholder(&uri, token_id));

      Ok(Self {
         chain_id: collection.chain_id,
         collection: collection.address,
         token_id,
         standard: collection.standard,
         metadata_uri,
      })
   }

   pub fn is_erc721(&self) -> bool {
      self.standard.is_erc721()
   }

   pub fn is_erc1155(&self) -> bool {
      self.standard.is_erc1155()
   }

   /// `safeTransferFrom` calldata for this token.
   ///
   /// ERC-721 always moves exactly one token, so `amount` is ignored there; ERC-1155 requires it.
   pub fn encode_transfer(&self, from: Address, to: Address, amount: U256) -> Bytes {
      match self.standard {
         NftStandard::Erc721 => erc721::encode_safe_transfer_from(from, to, self.token_id),
         NftStandard::Erc1155 => {
            erc1155::encode_safe_transfer_from(from, to, self.token_id, amount, Bytes::new())
         }
      }
   }
}

/// The largest a metadata URI that *points* at its document may be.
///
/// This bounds the pointer, not the payload: it applies to the result of `{id}` expansion for a
/// template, and — with or without a placeholder — to the string as written. Each placeholder is four
/// bytes and each expansion is sixty-four, so a template of a few kilobytes can ask for hundreds of
/// megabytes: the string is contract-supplied, and it should not be able to size an allocation on the
/// user's machine. A real URI is well under a kilobyte, so anything past this is not art metadata.
///
/// A `data:` URI is the one exception, and deliberately so: its length *is* its payload (a 4 MiB inline
/// image is ~5.3 MiB of base64), so this pointer bound does not apply to it. Its raw string is bounded
/// here at admission instead, by [`MAX_URI_LEN`]. A `{id}` inside it is still expanded under this
/// bound, so a payload cannot be amplified past it. See [`expand_id_placeholder`].
pub const MAX_EXPANDED_URI_LEN: usize = 64 * 1024;

/// The largest the *raw string* of an inline `data:` metadata URI may be.
///
/// A `data:` URI carries its payload inline, so the pointer bound ([`MAX_EXPANDED_URI_LEN`]) cannot
/// apply to it: the string *is* the payload, and an inline image is sized by what it decodes to, not
/// by how long a pointer to it would be. It is still contract-supplied, though, and it is what that
/// payload is copied and decoded from — so it is bounded, here and not later, at four times the app's
/// 4 MiB transfer cap: a 4 MiB image is ~5.3 MiB of base64, which that leaves generous headroom for.
/// Every other scheme is bounded at the tighter pointer bound above.
pub const MAX_URI_LEN: usize = 16 * 1024 * 1024;

/// A `tokenURI` with its ERC-1155 `{id}` placeholders expanded.
///
/// The id is substituted as lowercase hex, zero-padded to 64 characters. Every spelling of the
/// placeholder is expanded, not only the two the EIP prints: it shows `{id}` and `{ID}`, clients are
/// expected to treat them case-insensitively, and "id" has exactly four spellings.
///
/// `None` means the URI is past its bound — [`MAX_EXPANDED_URI_LEN`] for a pointer (whether from
/// expansion or as written) or [`MAX_URI_LEN`] for an inline `data:` string — either because expanding
/// it would exceed the bound, or, when it carries no placeholder to expand, because it is already past
/// it. Every caller treats that as *no URI* — a miss that shows a placeholder. It is never a URI to
/// fetch: an unexpanded `https://…/{id}` still resolves as a URL, so handing the template on is a live
/// request with a literal `{id}` in the path, repeated on every list load because a miss caches
/// nothing. A miss is also better than the allocation the template was asking for.
///
/// A `data:` URI is exempt from the *pointer* bound on the raw string: its length is its own payload
/// rather than a pointer to one, so it is bounded by [`MAX_URI_LEN`] instead — still at admission, and
/// still contract-supplied. It is expanded as usual — a `data:` document can carry a `{id}` — and that
/// expansion meets the same bound as any other, so the payload cannot be amplified past it.
pub fn expand_id_placeholder(uri: &str, token_id: U256) -> Option<String> {
   // A `data:` URI carries its payload inline, so the length check below is not a *pointer* bound for
   // it: it may legitimately be megabytes long, and it is bounded by [`MAX_URI_LEN`] rather than the
   // tighter pointer bound. A `data:` document is also full of `{` (any JSON is), which must not be
   // read as a placeholder.
   let is_data = uri.get(..5).is_some_and(|head| head.eq_ignore_ascii_case("data:"));

   // A URI with no placeholder is not expanded, but it is still bounded — a pointer at the tight bound
   // and an inline `data:` string at [`MAX_URI_LEN`]. Without this a brace-less `https://…` would only
   // have to clear the transfer cap, and a contract could make the wallet hold — and fetch — a
   // multi-megabyte "URI" simply by omitting `{`. `None` here is the same miss the template path
   // produces.
   let raw_bound = if is_data {
      MAX_URI_LEN
   } else {
      MAX_EXPANDED_URI_LEN
   };
   if uri.len() > raw_bound {
      return None;
   }

   if !uri.contains('{') {
      return Some(uri.to_string());
   }

   let hex = format!("{token_id:064x}");
   let mut out = uri.to_string();
   for placeholder in ["{id}", "{ID}", "{Id}", "{iD}"] {
      if !out.contains(placeholder) {
         continue;
      }

      // The bound is on the *result*: the input is bounded by the caller, and every pass grows the
      // string it is given.
      let occurrences = out.matches(placeholder).count() as u64;
      let grown = out.len() as u64 + occurrences * (hex.len() as u64 - placeholder.len() as u64);
      if grown > MAX_EXPANDED_URI_LEN as u64 {
         return None;
      }

      out = out.replace(placeholder, &hex);
   }

   Some(out)
}

/// One collection the owner holds tokens in, as found by enumeration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CollectionHolding {
   pub collection: NftCollection,
   /// Owned token ids, from `tokenOfOwnerByIndex`.
   pub token_ids: Vec<U256>,
   /// Whether the owner holds more than [`MAX_ENUMERATED_TOKENS`] in this collection, so `token_ids`
   /// is as far as enumeration goes rather than all of it.
   ///
   /// The cap is deliberate; the flag is what keeps it from being *silent*, since a short list that
   /// does not say so reads as a complete one.
   #[serde(default)]
   pub truncated: bool,
}

/// Ceiling on how many ids we will enumerate for one collection.
///
/// A **wallet-side policy limit**, not a property of the collection. The scan asks about the owner's
/// own slots (`0..balanceOf(owner)`), so it only binds when one address holds more than this many
/// tokens of a single collection — a wallet holding one NFT pays one call whatever the supply.
///
/// Deliberately not derived from `totalSupply()`: that is the size of the whole collection, while
/// `tokenOfOwnerByIndex` is bounded by `balanceOf(owner)`, so a supply-sized loop would ask about
/// thousands of indices that revert.
///
/// `balanceOf` is contract-controlled: a hostile or buggy contract can answer with an enormous
/// number, and sizing an allocation from it would abort the process. Real wallets hold tens.
///
/// Public because it is reported: the caller shows the cap where the list stops short of it.
pub const MAX_ENUMERATED_TOKENS: u64 = 1_000;

/// How many ids to enumerate for a collection the owner holds `balance` of, and whether that is fewer
/// than it holds.
///
/// Pure so the cap — including the hostile contract answering `U256::MAX` — is a unit test rather
/// than a hope.
fn enumeration_plan(balance: U256) -> (usize, bool) {
   let cap = U256::from(MAX_ENUMERATED_TOKENS);
   (
      balance.min(cap).to::<u64>() as usize,
      balance > cap,
   )
}

/// Owner-indices `0..wanted`, in chunks of [`MULTICALL_CHUNK`] — one chunk is one aggregate.
///
/// Pure, so the shape the batched scan depends on (every index exactly once, in order, no chunk over
/// the aggregate size) is a unit test rather than an assumption.
fn enumeration_chunks(wanted: usize) -> Vec<Vec<U256>> {
   (0..wanted as u64)
      .map(U256::from)
      .collect::<Vec<_>>()
      .chunks(MULTICALL_CHUNK)
      .map(<[U256]>::to_vec)
      .collect()
}

/// Fold the batched chunks back into the id list, stopping at the first index the contract refused.
///
/// Enumeration over `0..balanceOf(owner)` should not revert; when it does — the collection mutated
/// under us, or a contract that answers a count it will not enumerate — the scan ends there rather
/// than the whole call failing. That is the `break` the sequential loop this replaced took, so the
/// result is the same ids in the same order, and no id after a refused index is part of the answer.
fn take_until_refused(chunks: Vec<Vec<Option<U256>>>) -> Vec<U256> {
   let mut ids = Vec::new();

   for chunk in chunks {
      for slot in chunk {
         match slot {
            Some(id) => ids.push(id),
            None => return ids,
         }
      }
   }

   ids
}

/// What `owner` holds in `candidates`, via the ERC-721 Enumerable path.
///
/// `candidates` is required because Zeus has no indexer: nothing on-chain answers "which
/// collections has this address ever touched". Only collections implementing ERC-721
/// **Enumerable** can turn an owner into a token list, so non-enumerable collections and all
/// ERC-1155s are skipped here — for those, ask about a specific token id with
/// [`verify_ownership`]. Collections the owner holds nothing in are omitted.
///
/// Two steps on purpose: one aggregated `balanceOf` sweep filters candidates the owner holds nothing
/// in (the common case) in a single round trip, and only a collection with a non-zero balance pays for
/// the ERC-165 sweep.
///
/// Enumeration itself is batched — one Multicall3 aggregate per [`MULTICALL_CHUNK`] owner-indices, at
/// most `concurrency` in flight — so a thousand-id scan is a handful of round trips rather than a
/// thousand. The caller picks `concurrency`: only it knows what the endpoint's rate budget can take.
pub async fn collections_of<P, N>(
   client: P,
   chain_id: u64,
   owner: Address,
   candidates: &[Address],
   concurrency: usize,
) -> Result<Vec<CollectionHolding>, anyhow::Error>
where
   P: Provider<N> + Clone + 'static,
   N: Network,
{
   let mut holdings = Vec::new();

   // The core ERC-721 selector, in one aggregate for every candidate rather than a call each. `None`
   // is the contract not answering it at all — an ERC-1155, or a contract without a fallback — so a
   // non-ERC-721 falls out for the price of its own slot instead of a full sweep. An aggregate that
   // fails is an error: "the node could not be asked" must never read as "you hold nothing here".
   let balances = get_erc721_balances(client.clone(), owner, candidates.to_vec(), None).await?;

   for (&candidate, (_, balance)) in candidates.iter().zip(balances) {
      let Some(balance) = balance else {
         continue;
      };

      if balance.is_zero() {
         continue;
      }

      // Without Enumerable there is no way to get from a count to ids. A collection the node could not
      // be asked about fails the call instead of being skipped: an outage must not read as "this one
      // has no enumerable tokens", or a whole tab of holdings would quietly empty itself.
      let support = erc165::probe(client.clone(), candidate).await?;
      if !support.is_erc721_enumerable() {
         continue;
      }

      let collection =
         NftCollection::with_support(client.clone(), chain_id, candidate, support).await?;

      let (wanted, truncated) = enumeration_plan(balance);
      let token_ids = owner_token_ids(
         client.clone(),
         candidate,
         owner,
         wanted,
         concurrency,
      )
      .await?;

      if !token_ids.is_empty() {
         holdings.push(CollectionHolding {
            collection,
            token_ids,
            truncated,
         });
      }
   }

   Ok(holdings)
}

/// The ids `owner` holds in `collection`, for owner-indices `0..wanted`.
///
/// One Multicall3 aggregate per [`MULTICALL_CHUNK`] indices, at most `concurrency` in flight: a full
/// scan is tens of aggregates rather than a thousand round trips, and a wallet holding one NFT pays a
/// single call whatever the collection's size.
///
/// A transport failure is an error — never an empty holding. A reverting index ends the list, which
/// [`take_until_refused`] folds back in.
async fn owner_token_ids<P, N>(
   client: P,
   collection: Address,
   owner: Address,
   wanted: usize,
   concurrency: usize,
) -> Result<Vec<U256>, anyhow::Error>
where
   P: Provider<N> + Clone + 'static,
   N: Network,
{
   // `max(1)`: a zero-permit semaphore would never hand out a permit and the scan would hang.
   let semaphore = Arc::new(Semaphore::new(concurrency.max(1)));
   let mut tasks = Vec::new();

   for indices in enumeration_chunks(wanted) {
      let refs: Vec<NftRef> = indices.into_iter().map(|index| (collection, index)).collect();
      let client = client.clone();
      let semaphore = Arc::clone(&semaphore);

      tasks.push(tokio::spawn(async move {
         // Held for the whole aggregate, so at most `concurrency` are in flight.
         let _permit =
            semaphore.acquire().await.expect("the enumeration semaphore is never closed");

         get_erc721_owner_token_ids(client, owner, refs, None).await
      }));
   }

   let mut chunks = Vec::with_capacity(tasks.len());
   for task in tasks {
      let rows = task.await.map_err(|err| anyhow::anyhow!("enumeration task failed: {err}"))??;

      chunks.push(rows.into_iter().map(|(_, _, id)| id).collect());
   }

   Ok(take_until_refused(chunks))
}

/// Whether `owner` currently holds `token_id`.
///
/// Works for both standards and needs no ERC-165 answer and no Enumerable support — this is the
/// path for an id the user pasted by hand. A **revert** reads as `false`: for ERC-721 the token
/// does not exist, for ERC-1155 the address is not that standard. A transport failure stays an
/// error, so an RPC outage can never be reported to the user as "you do not own this".
pub async fn verify_ownership<P, N>(
   client: P,
   collection: &NftCollection,
   token_id: U256,
   owner: Address,
) -> Result<bool, anyhow::Error>
where
   P: Provider<N> + Clone + 'static,
   N: Network,
{
   match collection.standard {
      NftStandard::Erc721 => {
         let contract = erc721::IERC721::new(collection.address, client);
         match contract.ownerOf(token_id).call().await {
            Ok(current) => Ok(current == owner),
            Err(err) if is_revert(&err) => Ok(false),
            Err(err) => Err(err.into()),
         }
      }
      NftStandard::Erc1155 => {
         let contract = erc1155::IERC1155::new(collection.address, client);
         match contract.balanceOf(owner, token_id).call().await {
            Ok(balance) => Ok(!balance.is_zero()),
            Err(err) if is_revert(&err) => Ok(false),
            Err(err) => Err(err.into()),
         }
      }
   }
}

/// Whether a contract call failed by *reverting* rather than by failing to reach the node.
///
/// A revert carries data; a transport failure does not. That is the whole distinction behind
/// [`verify_ownership`]'s "not owned" versus "cannot tell".
fn is_revert(err: &alloy_contract::Error) -> bool {
   err.as_revert_data().is_some()
}

/// What this wallet holds of each of `tokens`, as `(collection, id) -> amount`.
///
/// A `0` (or a missing entry) means the wallet does not hold that token; `None` means the chain
/// could not be asked at all. The two are deliberately different: callers list tokens the wallet may
/// or may not hold, and an RPC hiccup must not be rendered as "not owned".
///
/// One Multicall3 aggregate per standard, because a multicall decodes to a single type — `ownerOf`
/// for the ERC-721 ids and `balanceOf(owner, id)` for the ERC-1155 ones. This is what lets a row
/// show ownership without paying a chain call per row.
pub async fn verify_ownership_batch<P, N>(
   client: P,
   owner: Address,
   tokens: &[NftToken],
) -> Option<HashMap<(Address, U256), u64>>
where
   P: Provider<N> + Clone + 'static,
   N: Network,
{
   let refs = |standard: NftStandard| -> Vec<NftRef> {
      tokens
         .iter()
         .filter(|token| token.standard == standard)
         .map(|token| (token.collection, token.token_id))
         .collect()
   };

   let owners = match get_erc721_owners(client.clone(), refs(NftStandard::Erc721), None).await {
      Ok(owners) => owners,
      Err(e) => {
         tracing::error!("Failed to read ERC-721 owners: {e:?}");
         return None;
      }
   };

   let balances = match get_erc1155_balances(client, owner, refs(NftStandard::Erc1155), None).await
   {
      Ok(balances) => balances,
      Err(e) => {
         tracing::error!("Failed to read ERC-1155 balances: {e:?}");
         return None;
      }
   };

   Some(holdings_from(owners, balances, owner))
}

/// Fold the two multicall answers into one `(collection, id) -> amount` map.
///
/// A reverted `ownerOf` — a burned or never-minted id — is a real zero: the contract answered.
/// A reverted `balanceOf` is the same: for a genuine ERC-1155 it means the id is simply not held, so
/// its `None` lands as a zero too.
fn holdings_from(
   owners: Vec<(Address, U256, Option<Address>)>,
   balances: Vec<(Address, U256, Option<U256>)>,
   owner: Address,
) -> HashMap<(Address, U256), u64> {
   let mut holdings = HashMap::new();

   for (collection, token_id, current_owner) in owners {
      holdings.insert(
         (collection, token_id),
         u64::from(current_owner == Some(owner)),
      );
   }

   for (collection, token_id, amount) in balances {
      holdings.insert((collection, token_id), amount.map_or(0, to_u64));
   }

   holdings
}

/// `balanceOf` returns whatever `uint256` it likes, so clamp instead of wrapping — and say so, because a
/// clamped count is a wrong number rather than a rejection.
///
/// A truth above `u64::MAX` needs a supply of 1.8e19 of one id, which no real collection has. If one ever
/// answers with it, the warning is what tells us the displayed count is not the chain's.
fn to_u64(amount: U256) -> u64 {
   match u64::try_from(amount) {
      Ok(value) => value,
      Err(_) => {
         tracing::warn!(
            "ERC-1155 balance {amount} does not fit in u64, showing the maximum instead"
         );
         u64::MAX
      }
   }
}

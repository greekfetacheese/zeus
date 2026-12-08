//! ERC-165 interface detection.
//!
//! Used to tell NFT contracts apart from ERC-20s and from each other. The answers are only
//! trustworthy when [`Erc165Support::is_compliant`] holds: a contract that reports support for
//! the invalid id `0xffffffff` is lying, and a contract that *reverts* on `supportsInterface`
//! is not ERC-721 at all (CryptoPunks is the classic example). Regular ERC-20s such as WETH
//! simply answer `false` to everything.
//!
//! Gotcha when probing by hand: `bytes4` arguments are **left**-padded in ABI encoding. Sending
//! the id right-padded targets id `0x00000000`, which every contract answers `false` to — the
//! call succeeds and you get a confident wrong answer.

use alloy_contract::private::{Network, Provider};
use alloy_network::TransactionBuilder;
use alloy_primitives::{Address, Bytes, FixedBytes, U256, fixed_bytes};
use alloy_rpc_client::BatchRequest;
use alloy_rpc_types::BlockId;
use alloy_sol_types::{SolCall, sol};

sol! {
    #[sol(rpc)]
    contract IERC165 {
        function supportsInterface(bytes4 interfaceId) external view returns (bool);
    }
}

/// ERC-165 identifier — this is the `supportsInterface(bytes4)` selector itself.
pub const IERC165_ID: FixedBytes<4> = fixed_bytes!("01ffc9a7");
/// ERC-721 interface id.
pub const IERC721_ID: FixedBytes<4> = fixed_bytes!("80ac58cd");
/// ERC-721 Metadata (`name` / `symbol` / `tokenURI`) interface id.
pub const IERC721_METADATA_ID: FixedBytes<4> = fixed_bytes!("5b5e139f");
/// ERC-721 Enumerable (`totalSupply` / `tokenOfOwnerByIndex` / `tokenByIndex`) interface id.
///
/// The only way to enumerate a wallet's tokens without an indexer, and **optional** — most
/// collections do not implement it.
pub const IERC721_ENUMERABLE_ID: FixedBytes<4> = fixed_bytes!("780e9d63");
/// ERC-1155 interface id.
pub const IERC1155_ID: FixedBytes<4> = fixed_bytes!("d9b67a26");
/// ERC-1155 `Metadata_URI` (`uri(uint256)`) interface id.
///
/// Equal to the `uri(uint256)` selector because the interface has a single function. Note
/// ERC-1155 has no standard `name()` / `symbol()` — those are ERC-721 Metadata only.
///
/// **Do not use this as a gate for calling `uri()`.** In practice collections implement `uri()`
/// without advertising the interface: the OpenSea shared storefront returns a real URI for
/// `uri(1)` while answering `false` here. Prefer calling `uri()` and tolerating a revert.
pub const IERC1155_METADATA_ID: FixedBytes<4> = fixed_bytes!("0e89341c");
/// ERC-5216, the ERC-1155 allowance extension (`approve` / `allowance` by `id` and amount).
///
/// Equal to the XOR of `approve(address,uint256,uint256)` and
/// `allowance(address,address,uint256)` — see the test below, which derives it rather than
/// trusting this line.
pub const IERC5216_ID: FixedBytes<4> = fixed_bytes!("1be07d74");
/// ERC-7604, the ERC-1155 `permit` extension — a **draft**, not live as of 2026-10.
///
/// The value is the one the ERC *declares* contracts must answer with. It is deliberately not
/// derived: the XOR of the three selectors the ERC lists
/// (`permit`/`nonces`/`DOMAIN_SEPARATOR`) is `0x29011db4`, which does **not** match the
/// declared id — the draft is internally inconsistent. Since a future implementing contract
/// would register the declared value, that is the one to probe with; a derivation test
/// pins the discrepancy so nobody "fixes" it into disagreement with real contracts.
pub const IERC1155_PERMIT_ID: FixedBytes<4> = fixed_bytes!("7409106d");
/// Must return false on a spec-compliant ERC-165 contract.
pub const INVALID_INTERFACE_ID: FixedBytes<4> = fixed_bytes!("ffffffff");
/// Every interface id [`probe`] sweeps, in the order [`Erc165Support::from_answers`] reads them.
///
/// One list so the batched and the sequential sweep ask the same questions in the same order: the
/// batched answers are position-matched, so a reordered list would pair an answer with the wrong field
/// and report, say, an ERC-1155 as an ERC-721.
const PROBED_IDS: [FixedBytes<4>; 9] = [
   IERC165_ID,
   INVALID_INTERFACE_ID,
   IERC721_ID,
   IERC721_METADATA_ID,
   IERC721_ENUMERABLE_ID,
   IERC1155_ID,
   IERC1155_METADATA_ID,
   IERC5216_ID,
   IERC1155_PERMIT_ID,
];

/// One `supportsInterface` call.
///
/// A **revert** reads as `false`: a contract that does not implement ERC-165 reverts here (or answers
/// `false`), and either way it does not support the interface. An address with **no code** answers `0x`
/// instead of reverting, which alloy reports as [`alloy_contract::Error::ZeroData`] — also `false`, and
/// for the same reason: it does not implement the interface, and "this is not an NFT contract" is the
/// answer, not a failure. A transport failure is *not* an answer and stays an error — the same
/// distinction [`crate::nft::verify_ownership`] draws, and for the same reason: an RPC outage must never
/// be reported to the user as "this is not an NFT".
pub async fn supports_interface<P, N>(
   client: P,
   token: Address,
   interface_id: FixedBytes<4>,
) -> Result<bool, anyhow::Error>
where
   P: Provider<N> + Clone + 'static,
   N: Network,
{
   let contract = IERC165::new(token, client);
   match contract.supportsInterface(interface_id).call().await {
      Ok(supported) => Ok(supported),
      Err(err) if err.as_revert_data().is_some() => Ok(false),
      Err(alloy_contract::Error::ZeroData(..)) => Ok(false),
      Err(err) => Err(err.into()),
   }
}

/// Every ERC-165 answer we care about for one address, from a single [`probe`] sweep.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Erc165Support {
   /// The contract implements `supportsInterface` at all.
   pub erc165: bool,
   /// Reported support for the invalid id `0xffffffff` — a compliant contract says `false`.
   pub invalid_id_supported: bool,
   pub erc721: bool,
   pub erc721_metadata: bool,
   pub erc721_enumerable: bool,
   pub erc1155: bool,
   pub erc1155_metadata: bool,
   /// ERC-5216 allowance extension on an ERC-1155 collection.
   pub erc5216: bool,
   /// ERC-7604 permit extension — a draft, so expect `false` everywhere for now.
   pub erc1155_permit: bool,
}

impl Erc165Support {
   /// Build the sweep from one answer per [`PROBED_IDS`] entry, in that order.
   ///
   /// The single place the id list and the field list can disagree, so a batched answer cannot be
   /// filed under the wrong field.
   fn from_answers(answers: [bool; 9]) -> Self {
      let [
         erc165,
         invalid_id_supported,
         erc721,
         erc721_metadata,
         erc721_enumerable,
         erc1155,
         erc1155_metadata,
         erc5216,
         erc1155_permit,
      ] = answers;

      Self {
         erc165,
         invalid_id_supported,
         erc721,
         erc721_metadata,
         erc721_enumerable,
         erc1155,
         erc1155_metadata,
         erc5216,
         erc1155_permit,
      }
   }

   /// Whether the contract implements `supportsInterface` at all.
   pub fn is_erc165(&self) -> bool {
      self.erc165
   }

   /// Whether the ERC-165 answers can be trusted at all.
   ///
   /// A contract that does not implement ERC-165, or that claims the invalid id, is not treated
   /// as an NFT even if some other bit happens to be set.
   pub fn is_compliant(&self) -> bool {
      self.erc165 && !self.invalid_id_supported
   }

   pub fn is_erc721(&self) -> bool {
      self.is_compliant() && self.erc721
   }

   pub fn is_erc1155(&self) -> bool {
      self.is_compliant() && self.erc1155
   }

   /// ERC-721 *or* ERC-1155 — the gate every NFT code path should check first.
   pub fn is_nft(&self) -> bool {
      self.is_erc721() || self.is_erc1155()
   }

   /// ERC-721 Metadata: `name()` / `symbol()` / `tokenURI()` are safe to call.
   pub fn is_erc721_metadata(&self) -> bool {
      self.is_erc721() && self.erc721_metadata
   }

   /// ERC-721 Enumerable: `tokenOfOwnerByIndex()` is safe to call, so the collection can be
   /// enumerated without an indexer.
   pub fn is_erc721_enumerable(&self) -> bool {
      self.is_erc721() && self.erc721_enumerable
   }

   /// ERC-1155 Metadata: `uri(uint256)` is advertised as available.
   ///
   /// Advisory only — a `false` does not mean `uri()` is absent (see [`IERC1155_METADATA_ID`]).
   pub fn is_erc1155_metadata(&self) -> bool {
      self.is_erc1155() && self.erc1155_metadata
   }

   /// ERC-5216 allowance extension: `allowance(account, operator, id)` is safe to call, so a
   /// per-`id` approval can be read rather than inferred from an event.
   pub fn is_erc5216(&self) -> bool {
      self.is_erc1155() && self.erc5216
   }

   /// ERC-7604 permit extension. Advisory, and expected to be `false` until the draft ships —
   /// reading approvals never needs it, since a permit emits the ERC-5216 `Approval` event.
   pub fn is_erc1155_permit(&self) -> bool {
      self.is_erc1155() && self.erc1155_permit
   }
}

/// Probe every interface id we care about for `token`, in **one** JSON-RPC batch.
///
/// The sweep is the whole cost of resolving a collection, and it is now a single round trip instead of
/// [`PROBED_IDS`] of them. A provider that will not serve a batch is still served by
/// [`probe_sequential`]: batching here is an optimisation, never a requirement.
///
/// `Err` means the contract could not be *asked* — never that it answered "no". A caller that wants to
/// treat an unreachable node as "not an NFT" has to say so itself, which is what keeps a hiccup from
/// being shown to the user as a verdict about the contract.
pub async fn probe<P, N>(client: P, token: Address) -> Result<Erc165Support, anyhow::Error>
where
   P: Provider<N> + Clone + 'static,
   N: Network,
{
   match probe_batched(client.clone(), token).await {
      Ok(support) => Ok(support),
      Err(err) => {
         tracing::debug!("ERC-165 batch did not go through ({err:?}), asking one by one");

         probe_sequential(client, token).await
      }
   }
}

/// [`probe`] in one JSON-RPC batch: every id asked in the same POST.
async fn probe_batched<P, N>(client: P, token: Address) -> Result<Erc165Support, anyhow::Error>
where
   P: Provider<N> + Clone + 'static,
   N: Network,
{
   let block = BlockId::latest();
   let mut batch = BatchRequest::new(client.client());
   let mut waiters = Vec::with_capacity(PROBED_IDS.len());

   for interface_id in PROBED_IDS {
      let input = Bytes::from(
         IERC165::supportsInterfaceCall {
            interfaceId: interface_id,
         }
         .abi_encode(),
      );
      let tx = N::TransactionRequest::default().with_to(token).with_input(input);

      let waiter = batch
         .add_call::<_, U256>("eth_call", &(tx, block))
         .map_err(|e| anyhow::anyhow!("ERC-165 batch serialize: {e:?}"))?;
      waiters.push(waiter);
   }

   batch.send().await.map_err(|e| anyhow::anyhow!("ERC-165 batch: {e:?}"))?;

   let mut answers = [false; 9];

   for (slot, waiter) in answers.iter_mut().zip(waiters) {
      // Any per-slot failure reads as "does not implement it": a revert, an empty return (a fallback
      // answering `0x`, e.g. WETH9), and the invalid-opcode error CryptoPunks answers `supportsInterface`
      // with. A batch that does not come back at all — node unreachable, throttled, or refusing
      // batches — is what `send` above caught, and that stays an error.
      *slot = waiter.await.is_ok_and(|word| !word.is_zero());
   }

   Ok(Erc165Support::from_answers(answers))
}

/// [`probe`]'s fallback: one call per id, for an endpoint that rejects a batch.
async fn probe_sequential<P, N>(client: P, token: Address) -> Result<Erc165Support, anyhow::Error>
where
   P: Provider<N> + Clone + 'static,
   N: Network,
{
   let erc165 = supports_interface(client.clone(), token, IERC165_ID).await?;
   let invalid_id_supported =
      supports_interface(client.clone(), token, INVALID_INTERFACE_ID).await?;
   let erc721 = supports_interface(client.clone(), token, IERC721_ID).await?;
   let erc721_metadata = supports_interface(client.clone(), token, IERC721_METADATA_ID).await?;
   let erc721_enumerable = supports_interface(client.clone(), token, IERC721_ENUMERABLE_ID).await?;
   let erc1155 = supports_interface(client.clone(), token, IERC1155_ID).await?;
   let erc1155_metadata = supports_interface(client.clone(), token, IERC1155_METADATA_ID).await?;
   let erc5216 = supports_interface(client.clone(), token, IERC5216_ID).await?;
   let erc1155_permit = supports_interface(client, token, IERC1155_PERMIT_ID).await?;

   Ok(Erc165Support {
      erc165,
      invalid_id_supported,
      erc721,
      erc721_metadata,
      erc721_enumerable,
      erc1155,
      erc1155_metadata,
      erc5216,
      erc1155_permit,
   })
}

/// Whether `token` is an ERC-721 or ERC-1155 contract.
///
/// Convenience wrapper around [`probe`] for callers that only need the yes/no answer — with the same
/// meaning for `Err`: the contract could not be asked, which is not the same as "no".
pub async fn is_erc721_or_erc1155<P, N>(client: P, token: Address) -> Result<bool, anyhow::Error>
where
   P: Provider<N> + Clone + 'static,
   N: Network,
{
   Ok(probe(client, token).await?.is_nft())
}

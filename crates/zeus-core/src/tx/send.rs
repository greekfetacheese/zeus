use crate::agent::{AgentAuthority, AgentDenial, AgentEnv, Decision, Denial, authorise};
use crate::context::{self, get_base_fee};
use crate::platform::TimeStamp;
use crate::sim::eip7702_implementation;
use crate::types::EnsRecipientGuard;
use crate::{
   ClientKind, TransactionAnalysis, TransactionRich, ZeusCtx,
   client::CLIENT_TIMEOUT_FOR_SENDING_TX, context::client::ClientManager,
};
use alloy_eips::eip7702::{Authorization, SignedAuthorization};
use anyhow::anyhow;
use std::time::Duration;

use super::fees::PriorityTier;
use super::finalize::{MainEvent, MinedTx, RecordPolicy, build_tx_outcome, record_and_notify};
use crate::clear_signing::ClearDisplay;
use crate::sim::balance_diff::DiffWatch;
use crate::sim::diff::{diffs_from_receipt, simulate_and_diff};
use crate::tx::notification::NotificationType;
use crate::tx::promise::TxPromise;
use crate::tx::review::{SimReview, review_with};
use crate::ui::{self, LoadingId, PromptOpen, TxConfirmRequest};
use zeus_eth::{
   alloy_contract::private::Provider,
   alloy_network::{
      Ethereum, NetworkTransactionBuilder, TransactionBuilder, TransactionBuilder7702,
   },
   alloy_primitives::{Address, Bytes, U256},
   alloy_rpc_types::{BlockId, TransactionReceipt, TransactionRequest},
   alloy_signer::SignerSync,
   types::ChainId,
   utils::{
      NumericValue,
      client::RpcClient,
      safe::is_safe_singleton,
      smart_accounts::{
         ERC1967_IMPLEMENTATION_SLOT, eip1167_clone_target, is_known_eip1167_target,
         is_known_erc1967_implementation,
      },
   },
};
use zeus_wallet::SecureKey;

pub(crate) fn signed_7702_authorization(
   signer: &SecureKey,
   chain_id: u64,
   delegate_to: Address,
   auth_nonce: u64,
) -> Result<SignedAuthorization, anyhow::Error> {
   let auth = Authorization {
      chain_id: U256::from(chain_id),
      address: delegate_to,
      nonce: auth_nonce,
   };
   let signature = signer.to_signer().sign_hash_sync(&auth.signature_hash())?;
   Ok(auth.into_signed(signature))
}

/// A transaction that is ready to be signed and broadcast.
///
/// Built from a [`SendTxRequest`] once the confirmation window has produced the
/// user's fee and gas edits. Several of these fields share a type, so they are
/// set through named setters instead of one eleven-argument constructor.
#[derive(Clone)]
pub struct TxParams {
   pub signer: SecureKey,
   /// The address the signed call is made to.
   pub transact_to: Address,
   pub nonce: u64,
   pub value: U256,
   pub chain: ChainId,
   /// The miner tip the user picked.
   pub miner_tip: U256,
   /// The base fee of the next block.
   pub base_fee: u64,
   /// Headroom on `(tip + base fee)`, in basis points: see `PriorityTier::fee_ceiling_bps`.
   pub ceiling_bps: u32,
   pub call_data: Bytes,
   pub gas_limit: u64,
   pub authorization_list: Vec<SignedAuthorization>,
}

impl TxParams {
   /// `signer` pays and signs for `transact_to` on `chain`, spending `nonce` and
   /// moving `value` with `call_data`.
   ///
   /// Every argument has a distinct type, so the order cannot be got wrong by
   /// accident. The fee and gas inputs come from the confirmation window and are
   /// set separately — see [`Self::fees`] and [`Self::gas_limit`].
   pub fn new(
      signer: SecureKey,
      chain: ChainId,
      transact_to: Address,
      nonce: u64,
      value: U256,
      call_data: Bytes,
   ) -> Self {
      Self {
         signer,
         transact_to,
         nonce,
         value,
         chain,
         miner_tip: U256::ZERO,
         base_fee: 0,
         ceiling_bps: 11_000,
         call_data,
         gas_limit: 0,
         authorization_list: Vec::new(),
      }
   }

   /// The fee inputs. All three must agree, so they are set together and by name.
   #[must_use]
   pub fn fees(mut self, miner_tip: U256, base_fee: u64, ceiling_bps: u32) -> Self {
      self.miner_tip = miner_tip;
      self.base_fee = base_fee;
      self.ceiling_bps = ceiling_bps;
      self
   }

   /// The gas limit the user approved. Left at zero the RPC rejects the send.
   #[must_use]
   pub fn gas_limit(mut self, gas_limit: u64) -> Self {
      self.gas_limit = gas_limit;
      self
   }

   #[must_use]
   pub fn authorization_list(mut self, authorization_list: Vec<SignedAuthorization>) -> Self {
      self.authorization_list = authorization_list;
      self
   }

   pub fn max_fee_per_gas(&self) -> U256 {
      let fee = self.miner_tip + U256::from(self.base_fee);
      // The ceiling bounds what may be charged, not what is charged: the sender pays the base fee
      // plus the tip actually used. A margin narrower than a block's base-fee growth makes the tx
      // *invalid* instead of merely slow, so the window's tier decides it.
      fee * U256::from(self.ceiling_bps) / U256::from(10_000u32)
   }
}

/// What a flow asks Zeus to send: the transaction, plus the analysis the caller
/// already built for it.
///
/// These used to be nine positional arguments — two of them addresses, two of
/// them numbers — so a swapped pair still compiled. The fields a send cannot
/// invent are required by [`SendTxRequest::new`] and there is deliberately no
/// `Default` impl, so `from` and `interact_to` can never quietly become the zero
/// address.
///
/// ```ignore
/// let (receipt, tx_rich) = send_transaction(
///    ctx,
///    false,
///    SendTxRequest::new(chain, from, router).call_data(call_data).value(value),
///    SendTxOptions {
///       dapp: origin,
///       mev_protect: true,
///       ..Default::default()
///    },
/// )
/// .await?;
/// ```
#[derive(Clone)]
pub struct SendTxRequest {
   pub chain: ChainId,
   /// The wallet that signs and pays.
   pub from: Address,
   /// The address the call is made to.
   pub interact_to: Address,
   pub call_data: Bytes,
   pub value: U256,
   pub authorization_list: Vec<SignedAuthorization>,
   /// An analysis the caller already built. `None` makes the send simulate the
   /// call on a fork and analyze the result before opening the confirm window.
   pub analysis: Option<TransactionAnalysis>,
   /// Which contracts this send's simulation should diff.
   ///
   /// Only read when [`Self::analysis`] is `None` — a caller that simulated already measured what it
   /// chose to measure. The default is [`DiffWatch::Discovered`], the portfolio sweep every path has
   /// always done, so a request that does not set it changes nothing.
   pub watch: DiffWatch,
}

impl SendTxRequest {
   /// A call from `from` to `interact_to` on `chain`, carrying no calldata, no
   /// value, no authorization list and no analysis.
   pub fn new(chain: ChainId, from: Address, interact_to: Address) -> Self {
      Self {
         chain,
         from,
         interact_to,
         call_data: Bytes::default(),
         value: U256::ZERO,
         authorization_list: Vec::new(),
         analysis: None,
         watch: DiffWatch::default(),
      }
   }

   /// Diff exactly these contracts instead of sweeping the portfolio.
   ///
   /// For a flow that builds its own calldata to a protocol it names: the contracts it can move are known
   /// before the fork runs, so nothing else has to be read. A callee nobody vetted keeps the sweep.
   #[must_use]
   pub fn watch(mut self, watch: DiffWatch) -> Self {
      self.watch = watch;

      self
   }

   #[must_use]
   pub fn call_data(mut self, call_data: Bytes) -> Self {
      self.call_data = call_data;
      self
   }

   #[must_use]
   pub fn value(mut self, value: U256) -> Self {
      self.value = value;
      self
   }

   #[must_use]
   pub fn authorization_list(mut self, authorization_list: Vec<SignedAuthorization>) -> Self {
      self.authorization_list = authorization_list;
      self
   }

   /// Skip the pre-send simulation: the caller simulated this exact call and
   /// built the analysis itself. Callers whose analysis is optional (the approve
   /// helper) assign [`Self::analysis`] directly.
   #[must_use]
   pub fn analysis(mut self, analysis: TransactionAnalysis) -> Self {
      self.analysis = Some(analysis);
      self
   }
}

/// Options for [`send_transaction`].
#[derive(Default, Clone)]
pub struct SendTxOptions {
   pub mev_protect: bool,
   /// Present the transaction as sponsored in the confirm window.
   pub sponsored: bool,
   pub dapp: String,
   /// Record the analysis' own main event instead of inferring one from the receipt logs —
   /// Railgun Transact logs are not public ERC-20 transfers.
   pub keep_intent_event: bool,
   /// A named recipient whose ENS binding must still hold when the user approves. The recipient is
   /// picked long before the confirmation, and a `.eth` name past its registration can change hands
   /// in between, so [`confirm_tx`] re-tests this. `None` for a flow with no named recipient.
   pub ens_recipient: Option<EnsRecipientGuard>,
   /// The name the user picked for the recipient, with the address it was picked for: the
   /// confirmation repeats it on that recipient's row instead of a reverse-lookup name. `None`
   /// when the picker had no name. Display only — what is sent is the address, and the address is
   /// carried so the row cannot be labeled with a name picked for a different address.
   pub recipient_name: Option<(Address, String)>,
   /// Who asked for this send. `None` is the user, whose confirmation the window decides as it always
   /// has; `Some` is an agent whose grant stands in for that click.
   pub authority: Option<AgentAuthority>,
   /// The fee tier a granted caller asked for. Only the grant path reads it — a confirmation the user
   /// answers states the user's own choice — and `None` keeps the ceiling and tip that path used before a
   /// caller could name one.
   pub priority: Option<PriorityTier>,
   /// What this transaction promised to do, when the flow knows it.
   ///
   /// The analysis can say what moved; only the flow knows what was *asked* for — the quote a swap was
   /// priced against, the amount a transfer was meant to deliver. It is read against the simulation by
   /// [crate::tx::review::review], and `None` keeps today's decision exactly: a flow that states no promise
   /// is reviewed by nothing, which is every dapp request and the approval helpers.
   pub promise: Option<TxPromise>,
}

impl SendTxOptions {
   /// State what this transaction promised, so its simulation can be read against it.
   #[must_use]
   pub fn promise(mut self, promise: TxPromise) -> Self {
      self.promise = Some(promise);

      self
   }
}

/// What the user left in the transaction confirmation window.
#[derive(Debug)]
pub struct ConfirmedTx {
   pub priority_fee: NumericValue,
   pub gas_limit: u64,
   /// The max-fee ceiling the chosen tier carries, in basis points.
   pub fee_ceiling_bps: u32,
   pub clear_display: Option<ClearDisplay>,
   /// How the simulation read against the flow's promise.
   ///
   /// Computed where the promise and the analysis finally meet, and handed out so the record can carry it:
   /// the flow's own options are gone by the time the transaction is mined, and an autonomous action has no
   /// window anyone saw its numbers in.
   pub review: Option<SimReview>,
}

/// How long an agent's confirmation may wait for a human before the call is answered instead.
///
/// Only the agent path is bounded — a person at the window is not on a clock.
const AGENT_CONFIRM_WAIT: Duration = Duration::from_secs(300);

/// The gas limit the confirmation window prefills for a simulated transaction: what it used, plus half
/// again.
///
/// The margin absorbs what a fork cannot predict — a cold storage slot, a little more work in the mined
/// block — and it is deliberately one number: a confirmation the user never saw must ask the chain for
/// the same limit the window would have offered.
pub fn default_gas_limit(gas_used: u64) -> u64 {
   gas_used * 15 / 10
}

/// Clears the two windows a send opens for itself, on every exit path.
///
/// `send_transaction` opens a loading spinner and, once the user has confirmed, a pending notification
/// with no timer of its own. A send that then fails — a node refusal, an insufficient balance, a locked
/// vault — used to return through `?` and leave both on screen: the spinner said "Sending your
/// transaction…" over a transaction that was never sent, and the notification stayed pending forever
/// because only the mined one replaces it. A guard rather than a reset at each exit point, for the same
/// reason the confirmation claim is one: the paths that need it are exactly the ones that are easy to
/// miss, and a dropped future has to clear them too.
///
/// The spinner it clears is the *message* it raised, named by the token [`SendWindows::open`] was handed.
/// The loading window is one slot, so clearing it outright would also take away a message another
/// in-flight send raised after this one: a send that fails while a second is still working must leave
/// that second one's sentence where it is.
struct SendWindows {
   /// Set once the windows have become someone else's to close: the mined notification replaces the
   /// pending one, and the spinner is reset beside it.
   handed_over: bool,
   /// Set by the send that raised the pending notification, and by no other.
   ///
   /// The notification is one window shared by every send: it is opened once the user has confirmed, and
   /// the previous one has no timer of its own. A second send that is refused before it ever reaches its
   /// own confirmation would otherwise dismiss the notification of the send that is already broadcasting —
   /// taking "Transaction in progress" off the screen while the transaction is on its way.
   raised: bool,
   /// The spinner this send raised, so its cleanup removes that message and not whichever one is on
   /// screen.
   spinner: LoadingId,
}

impl SendWindows {
   /// Open the spinner a send starts with.
   fn open(message: &str) -> Self {
      let spinner = ui::host().open_loading(message);
      ui::host().request_repaint();

      Self {
         handed_over: false,
         raised: false,
         spinner,
      }
   }

   /// Say that what is on screen is now the mined notification, which closes itself.
   fn hand_over(&mut self) {
      self.handed_over = true;
   }

   /// Raise the pending notification, and take responsibility for closing it.
   ///
   /// A send that is refused before this point still owns the spinner it opened, and must leave a
   /// notification it never raised exactly where it is.
   fn raise_pending(&mut self, title: &str, kind: NotificationType) {
      ui::host().notify_pending(title, kind);
      self.raised = true;
   }

   /// Whether the spinner still belongs to this send when it ends.
   ///
   /// Kept apart from the host calls so it can be tested: a send that handed over to the mined
   /// notification must not clear it, and one that ended any other way must.
   fn owns_windows(&self) -> bool {
      !self.handed_over
   }

   /// Whether the pending notification still belongs to this send when it ends.
   fn owns_pending(&self) -> bool {
      self.owns_windows() && self.raised
   }
}

impl Drop for SendWindows {
   fn drop(&mut self) {
      if !self.owns_windows() {
         return;
      }

      if self.owns_pending() {
         ui::host().dismiss_pending();
      }

      ui::host().close_loading(self.spinner);
   }
}

/// Releases the confirmation window's claim when the flow holding it ends.
///
/// A drop guard rather than a call at each exit point: `confirm_tx` must hand the
/// window back on every path, including a future dropped mid-prompt.
struct ConfirmClaim;

impl Drop for ConfirmClaim {
   fn drop(&mut self) {
      ui::host().release_tx_confirm();
   }
}

/// The refusal shown when a funds send targets a contract. Hardcoded for now (a
/// settings option may come later); one place so the wording cannot drift.
pub const FUNDS_TO_CONTRACT_MSG: &str = "You are trying to send funds to a contract address, Zeus does not allow that. Sending directly to a contract address will lose you those funds forever";

/// What the chain says a funds recipient is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecipientAccount {
   /// No code: a plain EOA.
   Eoa,
   /// `0xef0100 || implementation`: an EOA that delegated to an implementation.
   DelegatedEoa,
   /// A Safe proxy: storage slot 0 holds a known Safe singleton.
   Safe,
   /// A registered smart account: an ERC-1967 proxy to a known implementation
   /// (Coinbase Smart Wallet, Alchemy accounts, SimpleAccount, Nexus) or an
   /// EIP-1167 clone of a known target (Ambire).
   SmartAccount,
   /// Any other account with code: a contract, and funds must not go there.
   Contract,
}

/// Classify a recipient. `singleton_at_slot0` is the recipient's storage slot 0,
/// read only when the code alone does not decide. Pure — everything it needs is
/// passed in.
fn classify_recipient(
   chain_id: u64,
   code: &Bytes,
   singleton_at_slot0: Option<Address>,
   implementation_at_erc1967_slot: Option<Address>,
) -> RecipientAccount {
   if code.is_empty() {
      return RecipientAccount::Eoa;
   }

   if eip7702_implementation(code).is_some() {
      return RecipientAccount::DelegatedEoa;
   }

   if let Some(target) = eip1167_clone_target(code)
      && is_known_eip1167_target(chain_id, target)
   {
      return RecipientAccount::SmartAccount;
   }

   if let Some(singleton) = singleton_at_slot0
      && is_safe_singleton(chain_id, singleton)
   {
      return RecipientAccount::Safe;
   }

   if let Some(implementation) = implementation_at_erc1967_slot
      && is_known_erc1967_implementation(chain_id, implementation)
   {
      return RecipientAccount::SmartAccount;
   }

   RecipientAccount::Contract
}

/// Read the code (and, only when the code alone does not decide, the storage slots the
/// Safe and smart-account checks need) and classify the recipient. A failed read is an
/// error too — the guard must never skip silently.
pub async fn read_recipient_account(
   client: &RpcClient,
   chain_id: u64,
   recipient: Address,
) -> Result<RecipientAccount, anyhow::Error> {
   let code = client.get_code_at(recipient).await.map_err(|e| anyhow!("{:?}", e))?;

   if code.is_empty() || eip7702_implementation(&code).is_some() {
      return Ok(classify_recipient(chain_id, &code, None, None));
   }

   // A registered 1167 clone is settled by its code alone — no storage reads.
   if let Some(target) = eip1167_clone_target(&code)
      && is_known_eip1167_target(chain_id, target)
   {
      return Ok(classify_recipient(chain_id, &code, None, None));
   }

   let slot0_fut = client.get_storage_at(recipient, U256::ZERO);
   let erc1967_fut = client.get_storage_at(
      recipient,
      U256::from_be_slice(&ERC1967_IMPLEMENTATION_SLOT),
   );
   let (slot0_word, erc1967_word) = tokio::join!(slot0_fut, erc1967_fut);

   let slot0_word = slot0_word.map_err(|e| anyhow!("{:?}", e))?;
   let erc1967_word = erc1967_word.map_err(|e| anyhow!("{:?}", e))?;

   let singleton = Address::from_slice(&slot0_word.to_be_bytes::<32>()[12..]);
   let implementation = Address::from_slice(&erc1967_word.to_be_bytes::<32>()[12..]);

   Ok(classify_recipient(
      chain_id,
      &code,
      Some(singleton),
      Some(implementation),
   ))
}

/// Shown when the funds screen cannot read the recipient's account state: Zeus refuses
/// the send rather than proceed unscreened.
const RECIPIENT_UNVERIFIABLE_MSG: &str = "Zeus could not check the recipient, so the transaction was not sent. Check that network's RPC in Settings and try again.";

/// Read the recipient's code first and refuse a funds send to a contract before any
/// simulation runs: the send can never proceed, so nothing expensive should start. A plain
/// EOA, an EIP-7702 delegated EOA, a Safe proxy, a registered smart-account proxy
/// (ERC-1967) or a registered clone (EIP-1167) all pass; only a plain contract is refused.
///
/// `chain` is the chain the funds land on (the destination chain for a bridge). A failed
/// read is an error too — the guard must never skip silently: it refuses with
/// [`RECIPIENT_UNVERIFIABLE_MSG`] and logs the underlying error.
pub async fn ensure_recipient_is_not_contract(
   ctx: ZeusCtx,
   chain: ChainId,
   recipient: Address,
) -> Result<(), anyhow::Error> {
   let client = ctx.get_client(chain.id()).await.map_err(|e| {
      tracing::error!(
         "Could not open a client for the recipient screen: {:?}",
         e
      );
      anyhow!(RECIPIENT_UNVERIFIABLE_MSG)
   })?;

   let account = read_recipient_account(&client, chain.id(), recipient).await.map_err(|e| {
      tracing::error!(
         "Failed to read the recipient for the funds screen: {:?}",
         e
      );
      anyhow!(RECIPIENT_UNVERIFIABLE_MSG)
   })?;

   refuse_contract_recipient(recipient, account)
}

/// The refusal decision: only a plain contract recipient is refused, with the fixed copy.
pub fn refuse_contract_recipient(
   _recipient: Address,
   account: RecipientAccount,
) -> Result<(), anyhow::Error> {
   if !matches!(account, RecipientAccount::Contract) {
      return Ok(());
   }

   #[cfg(feature = "dev")]
   tracing::warn!(
      "Refused a funds send to contract recipient {}",
      _recipient
   );
   Err(TxRefusal::ContractRecipient.into())
}

/// Why the pipeline itself refused, in a form an agent edge can branch on.
///
/// The pipeline has no typed error — a refusal is a sentence, and the dapp server has always matched one
/// of them by string — so the four an agent must tell apart carry this type inside the `anyhow`. Every
/// `Display` here is the sentence the flow returned before this type existed, which is what keeps the
/// window, the toast and the dapp server reading exactly as they did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxRefusal {
   /// Zeus is locked, or was never unlocked in this run: nothing may be signed.
   Locked,
   /// Another transaction is already waiting for confirmation.
   Busy,
   /// The profile wants to see every change and no window could ask.
   NoUi,
   /// The user declined the confirmation.
   Rejected,
   /// The recipient has code, so funds sent to it would be lost.
   ContractRecipient,
   /// The window was up and nobody answered it within the time an agent's call may wait.
   Unanswered,
}

impl TxRefusal {
   /// The stable code the refusal is reported under.
   pub const fn code(self) -> &'static str {
      match self {
         Self::Locked => "VAULT_LOCKED",
         Self::Busy => "BUSY",
         Self::NoUi => "NO_UI",
         Self::Rejected => "USER_REJECTED",
         Self::ContractRecipient => "RECIPIENT_IS_CONTRACT",
         Self::Unanswered => "USER_ACTION_REQUIRED",
      }
   }
}

impl std::fmt::Display for TxRefusal {
   fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
      match self {
         Self::Locked => f.write_str("Zeus is locked"),
         Self::Busy => f.write_str("Another transaction is already waiting for confirmation"),
         Self::NoUi => f.write_str(ui::NO_UI_MSG),
         // The dapp server matches this sentence (`src/server.rs`), so it is not a message to reword.
         Self::Rejected => f.write_str("Transaction rejected"),
         // The sentence the refusal carried before it had a type: the window, the toast and the dapp
         // server all read it, and the tests that pin it compare against this constant.
         Self::ContractRecipient => f.write_str(FUNDS_TO_CONTRACT_MSG),
         Self::Unanswered => f.write_str(
            "the confirmation was never answered, and an agent's call may not wait on a person \
             indefinitely",
         ),
      }
   }
}

impl std::error::Error for TxRefusal {}

/// Open the transaction confirmation window, wait for the user, and hand back
/// their edits.
///
/// Flows that do not broadcast with `send_tx` — the sponsored unshield submits to
/// a bundler instead — use this directly.
pub async fn confirm_tx(
   ctx: ZeusCtx,
   source_is_zeus: bool,
   chain: ChainId,
   analysis: &TransactionAnalysis,
   opts: &SendTxOptions,
) -> Result<ConfirmedTx, anyhow::Error> {
   // A locked wallet never confirms: refuse before opening the prompt.
   if ctx.ensure_unlocked().is_err() {
      return Err(TxRefusal::Locked.into());
   }

   // A recommendation is a snapshot: the 300 s loop can leave it minutes old, and a stale tip is
   // the thing this path exists to stop showing. Failure is not fatal — the window falls back to
   // the value already stored.
   context::ensure_priority_fee_fresh(ctx.clone(), chain.id()).await;

   let priority_fee = ctx.get_priority_fee(chain.id()).unwrap_or_default();
   let tiers = ctx.get_fee_tiers(chain.id());

   // The one reading of the simulation against the promise, made here because this is the only place both
   // are in hand. The gate refuses on it; the caller records it.
   let review = opts.promise.as_ref().map(|promise| review_with(&ctx, promise, analysis));

   // The recipient was locked in before this call, and whoever answers may sit on it: a name past its
   // registration can change hands in the meantime. Asked here rather than after the window because an
   // autonomous send answers the confirmation itself, and the guard's whole point — that a name still
   // identifies the address it was picked for — is exactly what a call with no window cannot notice.
   ensure_recipient_name_holds(opts.ens_recipient.as_ref())?;

   // An agent's grant stands in for the click, here, where every broadcasting flow converges. The
   // decision reads the simulated analysis — the only honest measure of what the transaction takes out
   // of the wallet — and `None` leaves the path below exactly as it was. The profile is looked up now
   // rather than carried in the request, so a grant withdrawn while the flow was building its
   // transaction is a withdrawal.
   if let Some(authority) = &opts.authority {
      let profile = ctx.agent_profiles().profile(authority.profile()).ok_or_else(|| {
         anyhow!("The agent profile that asked for this transaction is no longer present")
      })?;

      // The decision first, so a wallet with no grant at all is refused as that rather than as a
      // missing switch. Only a granted wallet can be missing the capability it was admitted under.
      match authorise(&ctx, &profile, analysis, opts.promise.as_ref()) {
         Decision::Allowed { prompt } => {
            // The switch the call entered under, read again with the profile: a shield into a note
            // somebody else owns needs `wallet.write.shield_to`, and unticking it while the flow was
            // building the transaction has to be a withdrawal rather than a grant that travelled with
            // the request. It travels on the authority, so a flow cannot hand this gate a grant
            // without it.
            if let Some(capability) = authority.capability()
               && !profile.allows(analysis.sender, capability)
            {
               return Err(
                  AgentDenial(Denial::NotGranted {
                     capability: capability.to_owned(),
                     wallet: Some(analysis.sender),
                  })
                  .into(),
               );
            }

            if !prompt {
               // The tier the grant asked for, when it asked for one. `None` keeps the tip and the
               // ceiling this path has always used, so a grant that names no tier sends exactly as it
               // did before the parameter existed.
               let (tip, ceiling) = match opts.priority {
                  Some(tier) => (
                     tiers
                        .map(|tiers| NumericValue::format_to_gwei(tiers.tip(tier)))
                        .unwrap_or(priority_fee),
                     tier.fee_ceiling_bps(),
                  ),
                  None => (priority_fee, PriorityTier::Fast.fee_ceiling_bps()),
               };

               return Ok(ConfirmedTx {
                  priority_fee: tip,
                  gas_limit: default_gas_limit(analysis.gas_used),
                  fee_ceiling_bps: ceiling,
                  clear_display: None,
                  review,
               });
            }
         }
         // Nothing authorise can answer needs a human, but a flow that ever sees this must stop
         // rather than decide for them.
         Decision::NeedsUser { reason } => return Err(anyhow!(reason)),
         Decision::Denied(denial) => return Err(AgentDenial(denial).into()),
      }
   }

   // One confirmation at a time, whatever raised it. Two sends racing here would share this
   // window — the second prompt replacing what the first displayed — and both would then act on
   // the one answer, broadcasting a transaction the user never reviewed. A pending sign or
   // connect prompt counts too: this must not be drawn over what the user is reading.
   // The claim and the open happen under one lock, so the race has no gap.
   match ui::host().open_tx_confirm(TxConfirmRequest {
      ctx: ctx.clone(),
      source_is_zeus,
      dapp: opts.dapp.clone(),
      chain,
      analysis: analysis.clone(),
      priority_fee: priority_fee.f64().to_string(),
      tiers,
      mev_protect: opts.mev_protect,
      sponsored: opts.sponsored,
      recipient_name: opts.recipient_name.clone(),
   }) {
      PromptOpen::Opened => {}
      PromptOpen::Busy => return Err(TxRefusal::Busy.into()),
      PromptOpen::Unavailable => return Err(TxRefusal::NoUi.into()),
   }

   // Held until this flow is done with the prompt, however it ends: the claim is
   // released on return, on error, and if the future is dropped, so a flow that
   // dies can never wedge the next confirmation.
   let _claim = ConfirmClaim;
   let waiting = std::time::Instant::now();

   // A human may take as long as they like over this window: it is theirs, and it is on their screen. An
   // agent has no screen to look at, so its wait is bounded — an autonomous caller that waited forever
   // would hold this wallet's action lock and its own request open with nothing to show for it. The
   // answer is USER_ACTION_REQUIRED, which says exactly that: someone has to finish this in Zeus.
   let agent_wait = opts.authority.is_some().then_some(AGENT_CONFIRM_WAIT);

   let answer = loop {
      tokio::time::sleep(Duration::from_millis(50)).await;

      if let Some(answer) = ui::host().take_tx_confirm() {
         break answer;
      }

      if let Some(limit) = agent_wait
         && waiting.elapsed() > limit
      {
         // The window was raised for this flow, and the flow is leaving: close it while the claim is
         // still held, or it stays on screen shutting the single-prompt gate for every later action,
         // with a Confirm that records an answer nobody is left to collect.
         ui::host().dismiss_tx_confirm();

         return Err(TxRefusal::Unanswered.into());
      }
   };

   if answer.is_rejected() {
      // A rejection that lands while the vault is locked is the auto-lock closing this window
      // (`GUI::cancel_pending_actions`), not a click: the user never said no, and an agent told "the
      // user declined" would report a decision nobody made.
      if ctx.ensure_unlocked().is_err() {
         return Err(TxRefusal::Locked.into());
      }

      return Err(TxRefusal::Rejected.into());
   }

   // The window is the wait: a name can lapse while a person sits on it, so the check before the
   // prompt is not the one that matters here. The autonomous path returned above, before any window,
   // which is why it still needed the early check.
   ensure_recipient_name_holds(opts.ens_recipient.as_ref())?;

   Ok(ConfirmedTx {
      priority_fee: answer.priority_fee,
      gas_limit: answer.gas_limit,
      fee_ceiling_bps: answer.fee_ceiling_bps,
      clear_display: answer.clear_display,
      review,
   })
}

/// Refuse a named recipient whose ENS binding no longer holds, or whose clock cannot be read.
///
/// The recipient is picked long before the confirmation, and a `.eth` name past its registration can
/// change hands in between — so what is checked is that the name still resolves to the address it was
/// picked for, not that it resolved when the form was filled. The guard refuses a lapsed name and an
/// unreadable clock alike; the sentence says which, because re-entering the recipient cannot fix a clock.
fn ensure_recipient_name_holds(recipient: Option<&EnsRecipientGuard>) -> Result<(), anyhow::Error> {
   let Some(recipient) = recipient else {
      return Ok(());
   };

   let now = TimeStamp::now_as_secs().ok().map(|now| now.timestamp());

   if recipient.is_trusted(now) {
      return Ok(());
   }

   Err(match now {
      Some(_) => anyhow!(
         "{} is past its registration, so it may no longer belong to the recipient. Re-enter \
          the recipient and try again.",
         recipient.name
      ),
      None => anyhow!(
         "The system clock could not be read, so {} cannot be shown to still belong to the \
          recipient. Fix the clock and try again.",
         recipient.name
      ),
   })
}

/// Simulate a call and build the analysis the pipeline is about to authorise.
///
/// The stage [`send_transaction`] runs for a request that carries no analysis, and the whole of a dry run:
/// a preview is this, plus [`price_analysis`] and the policy check, and nothing after it
/// (`agent::exec::preview`). Nothing here signs, opens a window or touches the wallet's key.
pub async fn analyse(
   ctx: ZeusCtx,
   chain: ChainId,
   from: Address,
   interact_to: Address,
   call_data: Bytes,
   value: U256,
   authorization_list: Vec<SignedAuthorization>,
   watch: &DiffWatch,
) -> Result<TransactionAnalysis, anyhow::Error> {
   let simulated = simulate_and_diff(
      ctx.clone(),
      chain,
      from,
      interact_to,
      call_data.clone(),
      value,
      authorization_list.clone(),
      watch,
   )
   .await?;

   let mut analysis = TransactionAnalysis::new(
      ctx,
      chain.id(),
      from,
      interact_to,
      Some(simulated.contract_interact),
      call_data,
      value,
      simulated.logs,
      simulated.sim_res.tx_gas_used(),
      simulated.balance_before,
      simulated.balance_after,
      authorization_list,
   )
   .await?;

   analysis.set_diffs(simulated.balance_diff, simulated.approval_diff);
   analysis.set_block_number(simulated.block_number);

   Ok(analysis)
}

/// Price what an analysis says moved, so its USD figures are the current ones.
///
/// Best effort, and deliberately shared with the preview: a price the app does not have stays zero, which
/// is why every amount an answer carries has `usd.known` beside it.
pub async fn price_analysis(ctx: &ZeusCtx, chain: ChainId, analysis: &mut TransactionAnalysis) {
   let tokens = analysis
      .involved_currencies()
      .iter()
      .map(|currency| currency.to_erc20().into_owned())
      .collect::<Vec<_>>();

   let time = std::time::Instant::now();

   if let Err(e) = ctx
      .price_manager()
      .calculate_prices(
         ctx.clone(),
         chain.id(),
         ctx.pool_manager(),
         tokens,
      )
      .await
   {
      tracing::error!("Error updating prices: {:?}", e);
   }

   tracing::info!(
      "Updated prices in {} ms",
      time.elapsed().as_millis()
   );

   analysis.refresh_usd(ctx);
}

/// The endpoint a send goes out through.
///
/// A private-mempool endpoint is preferred, never required, and asking for one this chain has none of
/// is not a question worth a prompt: an endpoint with no MEV protection relays through its own private
/// mempool anyway, and `ClientManager` already refuses to let one without it act as the MEV protect
/// client. So the lookup decides quietly and falls back to the chain's best endpoint. Its own wait is
/// bounded (three seconds), which is why it can run before a confirmation is raised.
async fn resolve_send_client(
   ctx: &ZeusCtx,
   chain: ChainId,
   client: &ClientManager,
   mev_protect: bool,
) -> Result<RpcClient, anyhow::Error> {
   if mev_protect && let Ok(mev_client) = ctx.get_mev_protect_client(chain.id()).await {
      return Ok(mev_client);
   }

   // Nothing is sent through an endpoint the manager has no best answer for: the same refusal the
   // send has always made, now decided before the confirmation rather than after it.
   let rpc = client.get_best_rpc(chain.id()).ok_or(anyhow!("No available RPC found"))?;

   client.client_for(&rpc, ClientKind::Send).await
}

/// Simulate the call unless the request already carries an analysis, ask the
/// user to confirm, broadcast, and record the result.
///
/// Every flow that broadcasts through a normal RPC goes through here. The
/// sponsored Railgun unshield submits to a bundler instead and confirms through
/// [`confirm_tx`].
pub async fn send_transaction(
   ctx: ZeusCtx,
   source_is_zeus: bool,
   req: SendTxRequest,
   opts: SendTxOptions,
) -> Result<(TransactionReceipt, TransactionRich), anyhow::Error> {
   ctx.ensure_unlocked()?;

   let SendTxRequest {
      chain,
      from,
      interact_to,
      call_data,
      value,
      authorization_list,
      analysis,
      watch,
   } = req;

   // Held for the whole call: the spinner and the pending notification this send raises are cleared by
   // the guard's drop, whichever way the call ends.
   let mut windows = SendWindows::open("Sending your transaction…");

   let client = ctx.get_client_manager();

   let base_fee_fut = get_base_fee(ctx.clone(), chain.id());
   let nonce_fut = client.request(chain.id(), |client| async move {
      client.get_transaction_count(from).await.map_err(|e| anyhow!("{:?}", e))
   });

   let mut tx_analysis = match analysis {
      Some(analysis) => analysis,
      None => {
         analyse(
            ctx.clone(),
            chain,
            from,
            interact_to,
            call_data.clone(),
            value,
            authorization_list.clone(),
            &watch,
         )
         .await?
      }
   };

   price_analysis(&ctx, chain, &mut tx_analysis).await;

   // The grant below is decided on this analysis, while the envelope is built from the request. A caller
   // that simulated one call and asked for another would broadcast what the grant never saw — and the
   // record would describe the benign one. Nothing else compares the two, so the one place that holds both
   // asserts they are the same call before a person is asked and long before anything is signed.
   if tx_analysis.chain != chain.id()
      || tx_analysis.sender != from
      || tx_analysis.interact_to != interact_to
      || tx_analysis.value != value
      || tx_analysis.call_data != call_data
   {
      return Err(anyhow!(
         "the simulated call does not match the transaction it would authorise"
      ));
   }

   // The endpoint this send goes out through is settled before the confirmation, not after it: a lookup
   // that runs afterwards is a lookup nobody is watching, and it must never sit between an approval and
   // its broadcast. It also cannot prompt any more, so there is nothing left for it to interrupt.
   let send_client = resolve_send_client(&ctx, chain, &client, opts.mev_protect).await?;

   let confirmed = confirm_tx(
      ctx.clone(),
      source_is_zeus,
      chain,
      &tx_analysis,
      &opts,
   )
   .await?;

   // The record keeps the reading: an autonomous action has no window anyone saw its numbers in, so this is
   // what its activity entry and its answer are made of. It is attached to the record's own analysis by
   // `build_tx_outcome`, because that one is rebuilt from the receipt rather than handed in.
   let main_event = tx_analysis.infer_main_event(ctx.clone(), chain.id());
   let main_event_name = if main_event.is_known() {
      main_event.name()
   } else {
      "Transaction in progress".to_string()
   };

   let notification = NotificationType::from_main_event(main_event);

   windows.raise_pending(&main_event_name, notification);

   let priority_fee = if confirmed.priority_fee.is_zero() {
      ctx.get_priority_fee(chain.id()).unwrap_or_default()
   } else {
      confirmed.priority_fee
   };

   let base_fee = base_fee_fut.await?;
   let nonce = nonce_fut.await?;
   let signer = ctx.get_wallet(from).ok_or(anyhow!("Wallet not found"))?.key;

   let tx_params = TxParams::new(
      signer,
      chain,
      interact_to,
      nonce,
      value,
      call_data.clone(),
   )
   .fees(
      priority_fee.wei(),
      base_fee.next,
      confirmed.fee_ceiling_bps,
   )
   .gas_limit(confirmed.gas_limit)
   .authorization_list(authorization_list.clone());

   // Last gate: the wallet may have locked while the confirmation was up. Never broadcast for a
   // locked wallet.
   ctx.ensure_unlocked()?;

   let receipt = send_tx(send_client, tx_params).await?;
   let tx_block = receipt.block_number.unwrap_or(0);
   let block_id = if tx_block > 0 {
      BlockId::number(tx_block)
   } else {
      BlockId::latest()
   };

   let logs: Vec<_> = receipt.logs().iter().cloned().map(|l| l.into_inner()).collect();

   let balance_after = client
      .request(chain.id(), |client| async move {
         client
            .get_balance(from)
            .block_id(block_id)
            .await
            .map_err(|e| anyhow!("{:?}", e))
      })
      .await?;

   // Prefer the diffs the receipt proves; fall back to the pre-send simulation
   // when the receipt read comes back empty.
   let diffs = match diffs_from_receipt(
      ctx.clone(),
      chain.id(),
      from,
      interact_to,
      &tx_analysis.call_data,
      &logs,
      tx_block,
      balance_after,
   )
   .await
   {
      Ok((balance, approval)) if !balance.is_empty() || !approval.is_empty() => {
         Some((balance, approval))
      }
      other => {
         if let Err(e) = other {
            tracing::warn!("receipt diffs failed: {:?}", e);
         }
         Some((
            tx_analysis.balance_diff.clone(),
            tx_analysis.approval_diff.clone(),
         ))
      }
   };

   let outcome = build_tx_outcome(
      ctx.clone(),
      chain,
      MinedTx {
         from,
         interact_to,
         call_data: tx_analysis.call_data.clone(),
         value: tx_analysis.value,
         logs,
         eth_balance_before: tx_analysis.eth_balance_before,
         eth_balance_after: balance_after,
         contract_interact: Some(tx_analysis.contract_interact),
         authorization_list,
         tx_type: receipt.transaction_type(),
         block: tx_block,
         gas_used: receipt.gas_used,
         hash: receipt.transaction_hash,
         success: receipt.status(),
      },
      // Flows that know what they asked for record that instead of a guess.
      if opts.keep_intent_event {
         MainEvent::intent_or_inferred(tx_analysis.main_event_opt().cloned())
      } else {
         MainEvent::Inferred
      },
      RecordPolicy {
         diffs,
         confirm_clear: confirmed.clear_display,
         clear_signing: true,
         // Zeus-originated swaps already have a SwapToken main-event override.
         // Connector / inferred swaps do not — those keep the log heuristic.
         onchain_swap_received: tx_analysis.main_event_opt().is_some_and(|e| e.is_swap()),
         priority_fee,
         authorised_by: opts.authority.as_ref().map(|authority| authority.profile().clone()),
         review: confirmed.review.clone(),
      },
   )
   .await?;

   record_and_notify(ctx.clone(), chain, from, &outcome)?;

   // Only now is the mined notification the thing on screen: it closes itself, so the guard must not
   // clear it. A `record_and_notify` that fails leaves this unset, and the guard clears both windows.
   windows.hand_over();

   Ok((receipt, outcome.tx_rich))
}

pub async fn delegate_to(
   ctx: ZeusCtx,
   env: AgentEnv,
   source_is_zeus: bool,
   chain: ChainId,
   from: Address,
   delegate_to: Address,
) -> Result<TransactionRich, anyhow::Error> {
   let wallet = ctx.get_wallet(from).ok_or(anyhow!("Wallet not found"))?.key;
   let client = ctx.get_client_manager();

   if !delegate_to.is_zero() {
      let code = client
         .request(chain.id(), |client| async move {
            client.get_code_at(delegate_to).await.map_err(|e| anyhow!("{:?}", e))
         })
         .await?;

      if code.is_empty() {
         return Err(anyhow!(
            "Code is empty, you can only delegate to a smart contract address"
         ));
      }
   }

   let address = wallet.address();

   let nonce = client
      .request(chain.id(), |client| async move {
         client.get_transaction_count(address).await.map_err(|e| anyhow!("{:?}", e))
      })
      .await?;

   let auth_nonce = nonce + 1;

   let signed_authorization =
      signed_7702_authorization(&wallet, chain.id(), delegate_to, auth_nonce)?;

   // A removal installs no code at the wallet, so the only contract the send names is the wallet
   // itself and an exact watch reads just that. Installing a delegation hands a contract control
   // of the account, so that path keeps the portfolio sweep.
   let watch = if delegate_to.is_zero() {
      DiffWatch::exact([])
   } else {
      DiffWatch::default()
   };

   let (_, rich) = send_transaction(
      ctx.clone(),
      source_is_zeus,
      SendTxRequest::new(chain, from, from)
         .watch(watch)
         .authorization_list(vec![signed_authorization]),
      SendTxOptions {
         priority: env.priority,
         authority: env.authority,
         ..Default::default()
      },
   )
   .await?;

   if delegate_to.is_zero() {
      ctx.write(|ctx| {
         ctx.delegated_wallets.remove(chain.id(), from);
      });
   } else {
      ctx.write(|ctx| {
         ctx.delegated_wallets.add(chain.id(), from, delegate_to);
      });
   }

   Ok(rich)
}

pub async fn send_tx<P>(client: P, params: TxParams) -> Result<TransactionReceipt, anyhow::Error>
where
   P: Provider<Ethereum> + Clone + 'static,
{
   let tx = make_tx_request(&params);
   let wallet = params.signer.to_wallet();
   let tx_envelope = tx.build(&wallet).await?;
   drop(wallet);

   let time = std::time::Instant::now();
   let receipt = client
      .send_tx_envelope(tx_envelope)
      .await?
      .with_timeout(Some(Duration::from_secs(
         CLIENT_TIMEOUT_FOR_SENDING_TX,
      )))
      .get_receipt()
      .await?;
   tracing::info!(
      "Time take to send tx: {:?}secs",
      time.elapsed().as_secs_f32()
   );

   Ok(receipt)
}

fn make_tx_request(params: &TxParams) -> TransactionRequest {
   if params.chain.supports_type_2_tx() {
      let mut tx = TransactionRequest::default()
         .with_from(params.signer.address())
         .with_to(params.transact_to)
         .with_chain_id(params.chain.id())
         .with_value(params.value)
         .with_nonce(params.nonce)
         .with_input(params.call_data.clone())
         .with_gas_limit(params.gas_limit)
         .with_max_priority_fee_per_gas(params.miner_tip.to::<u128>())
         .max_fee_per_gas(params.max_fee_per_gas().to::<u128>());

      if !params.authorization_list.is_empty() {
         tx.set_authorization_list(params.authorization_list.clone());
      }

      tx
   } else {
      TransactionRequest::default()
         .with_from(params.signer.address())
         .with_to(params.transact_to)
         .with_chain_id(params.chain.id())
         .with_value(params.value)
         .with_nonce(params.nonce)
         .with_input(params.call_data.clone())
         .with_gas_limit(params.gas_limit)
         .with_gas_price(params.base_fee.into())
   }
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::agent::{
      AgentEnv, AgentProfile, AgentProfileId, ProfileMode, TokenRef, TokenScope, WalletGrant,
   };
   use std::collections::BTreeSet;
   use zeus_eth::alloy_primitives::{address, hex};

   /// The bug: a send that failed after opening its windows left "Sending your transaction…" and a
   /// spinner notification on screen for good. Every early return skipped both resets, because the only
   /// thing that ever cleared them was the mined notification, which a failed send never reaches.
   #[test]
   fn a_send_owns_its_windows_until_it_hands_them_over() {
      // A send that ends any other way — refused, underfunded, a locked vault — still owns them, and the
      // guard's drop is what closes them.
      assert!(
         SendWindows::open("Sending your transaction…").owns_windows(),
         "a send that never handed over must clear its own windows"
      );

      // A send refused before its own confirmation reached the notification: it cleared a spinner it
      // opened, and must not clear a notification another send raised.
      assert!(
         !SendWindows::open("Sending your transaction…").owns_pending(),
         "a send that never raised the pending notification must leave it alone"
      );

      // A send that reached `record_and_notify` must not: the mined notification replaced the pending one
      // and closes itself, so clearing here would wipe it off the screen the frame it appeared.
      let mut finished = SendWindows::open("Sending your transaction…");
      finished.hand_over();

      assert!(
         !finished.owns_windows(),
         "the mined notification is the thing on screen once the send has recorded it"
      );
   }

   /// `send_transaction` fills in nothing but the dapp and the MEV flag, so its
   /// callers keep the plain behavior: no sponsorship, no intent override.
   #[test]
   fn default_send_options_are_plain() {
      let opts = SendTxOptions::default();
      assert!(!opts.mev_protect);
      assert!(!opts.sponsored);
      assert!(!opts.keep_intent_event);
      assert!(opts.dapp.is_empty());
      assert!(
         opts.authority.is_none(),
         "nothing carries an agent authority unless one is handed to it"
      );
   }

   /// The refusal decision: an EOA passes, a plain contract is refused with the fixed copy.
   #[test]
   fn a_contract_recipient_is_refused_with_the_approved_copy() {
      let recipient = Address::from([2u8; 20]);

      assert_eq!(
         classify_recipient(1, &Bytes::default(), None, None),
         RecipientAccount::Eoa
      );
      assert!(
         refuse_contract_recipient(
            recipient,
            classify_recipient(1, &Bytes::default(), None, None)
         )
         .is_ok(),
         "an EOA (no code) proceeds"
      );

      let code = Bytes::from(vec![0x60u8, 0x00]);
      let account = classify_recipient(1, &code, Some(Address::from([2u8; 20])), None);
      assert_eq!(account, RecipientAccount::Contract);

      let err = refuse_contract_recipient(recipient, account)
         .expect_err("a recipient with code is refused");
      assert_eq!(err.to_string(), FUNDS_TO_CONTRACT_MSG);
   }

   /// An EIP-7702 delegated EOA is not a contract: it passes. A 23-byte code that is not
   /// a delegation is still a contract.
   #[test]
   fn a_7702_delegated_eoa_is_allowed() {
      let recipient = Address::from([2u8; 20]);
      let delegated =
         Bytes::from(hex::decode("ef01005a7fc11397e9a8ad41bf10bf13f22b0a63f96f6d").unwrap());

      let account = classify_recipient(1, &delegated, None, None);
      assert_eq!(account, RecipientAccount::DelegatedEoa);
      assert!(refuse_contract_recipient(recipient, account).is_ok());

      let control = Bytes::from(vec![0x60u8; 23]);
      let account = classify_recipient(1, &control, None, None);
      assert_eq!(account, RecipientAccount::Contract);
      let err = refuse_contract_recipient(recipient, account).expect_err("a contract is refused");
      assert_eq!(err.to_string(), FUNDS_TO_CONTRACT_MSG);
   }

   /// A Safe proxy — slot 0 points at a known singleton — is allowed.
   #[test]
   fn a_safe_proxy_is_allowed() {
      let recipient = Address::from([2u8; 20]);
      let code = Bytes::from(vec![0x60u8, 0x80, 0x60, 0x40]);

      let v141 = address!("41675C099F32341bf84BFc5382aF534df5C7461a");
      let account = classify_recipient(1, &code, Some(v141), None);
      assert_eq!(account, RecipientAccount::Safe);
      assert!(refuse_contract_recipient(recipient, account).is_ok());

      let v130 = address!("d9Db270c1B5E3Bd161E8c8503c55cEABeE709552");
      let account = classify_recipient(4663, &code, Some(v130), None);
      assert_eq!(account, RecipientAccount::Safe);
      assert!(refuse_contract_recipient(recipient, account).is_ok());
   }

   /// The legacy singletons are known only on the chains where an instance is actually
   /// deployed: v1.1.1 is a Safe on Optimism but refused on BSC, which has no instance;
   /// v1.2.0 has no Optimism instance and stays refused there.
   #[test]
   fn legacy_safe_singletons_are_known_only_where_deployed() {
      let recipient = Address::from([2u8; 20]);
      let code = Bytes::from(vec![0x60u8, 0x80, 0x60, 0x40]);
      let v1_0_0 = address!("b6029EA3B2c51D09a50B53CA8012FeEB05bDa35A");
      let v1_1_1 = address!("34CfAC646f301356fAa8B21e94227e3583Fe3F5F");
      let v1_2_0 = address!("6851D6fDFAfD08c0295C392436245E5bc78B0185");

      let account = classify_recipient(10, &code, Some(v1_1_1), None);
      assert_eq!(account, RecipientAccount::Safe);
      assert!(refuse_contract_recipient(recipient, account).is_ok());

      let account = classify_recipient(10, &code, Some(v1_0_0), None);
      assert_eq!(account, RecipientAccount::Safe);

      // No v1.1.1 instance on BSC: still refused.
      let account = classify_recipient(56, &code, Some(v1_1_1), None);
      assert_eq!(account, RecipientAccount::Contract);
      let err = refuse_contract_recipient(recipient, account).expect_err("not on BSC: refused");
      assert_eq!(err.to_string(), FUNDS_TO_CONTRACT_MSG);

      // No v1.2.0 instance on Optimism: still refused.
      let account = classify_recipient(10, &code, Some(v1_2_0), None);
      assert_eq!(account, RecipientAccount::Contract);
   }

   /// A slot 0 that is not a known singleton does not make a Safe: still refused.
   #[test]
   fn an_unknown_singleton_is_still_refused() {
      let recipient = Address::from([2u8; 20]);
      let code = Bytes::from(vec![0x60u8, 0x80, 0x60, 0x40]);
      let unknown = address!("fcb19e6a322b27c06842a71e8c725399f049ae3a");

      let account = classify_recipient(1, &code, Some(unknown), None);
      assert_eq!(account, RecipientAccount::Contract);
      let err = refuse_contract_recipient(recipient, account).expect_err("a contract is refused");
      assert_eq!(err.to_string(), FUNDS_TO_CONTRACT_MSG);
   }

   /// A Coinbase Smart Wallet proxy — its ERC-1967 slot points at a registered
   /// implementation — is allowed on any chain the implementation is deployed on.
   #[test]
   fn a_coinbase_smart_wallet_is_allowed() {
      let recipient = Address::from([2u8; 20]);
      let code = Bytes::from(vec![0x60u8, 0x80, 0x60, 0x40]);
      let csw_v1_1 = address!("00000110dCdEdC9581cb5eCB8467282f2926534d");
      let csw_v1 = address!("000100abaad02f1cfC8Bbe32bD5a564817339E72");

      let account = classify_recipient(1, &code, None, Some(csw_v1_1));
      assert_eq!(account, RecipientAccount::SmartAccount);
      assert!(refuse_contract_recipient(recipient, account).is_ok());

      let account = classify_recipient(4663, &code, None, Some(csw_v1));
      assert_eq!(account, RecipientAccount::SmartAccount);
   }

   /// Registered ERC-1967 implementations across the families Zeus pins are allowed.
   #[test]
   fn registered_erc1967_smart_accounts_are_allowed_across_families() {
      let recipient = Address::from([2u8; 20]);
      let code = Bytes::from(vec![0x60u8, 0x80, 0x60, 0x40]);

      let light_v2 = address!("8E8e658E22B12ada97B402fF0b044D6A325013C7");
      let account = classify_recipient(8453, &code, None, Some(light_v2));
      assert_eq!(account, RecipientAccount::SmartAccount);
      assert!(refuse_contract_recipient(recipient, account).is_ok());

      let simple_v07 = address!("68641DE71cfEa5a5d0D29712449Ee254bb1400C2");
      let account = classify_recipient(10, &code, None, Some(simple_v07));
      assert_eq!(account, RecipientAccount::SmartAccount);
      assert!(refuse_contract_recipient(recipient, account).is_ok());

      let nexus = address!("000000004F43C49e93C970E84001853a70923B03");
      let account = classify_recipient(42161, &code, None, Some(nexus));
      assert_eq!(account, RecipientAccount::SmartAccount);
      assert!(refuse_contract_recipient(recipient, account).is_ok());

      let nexus_v133 = address!("0000B1c01cB3b5770D8806f0D214d50131a08a5B");
      let account = classify_recipient(4663, &code, None, Some(nexus_v133));
      assert_eq!(account, RecipientAccount::SmartAccount);
      assert!(refuse_contract_recipient(recipient, account).is_ok());

      let nexus_v131 = address!("54F220e4f0DEAb58Be26153df5a674668B9d7Fb2");
      let account = classify_recipient(56, &code, None, Some(nexus_v131));
      assert_eq!(account, RecipientAccount::Contract);
   }

   /// The legacy Alchemy LightAccount proxies were only deployed on Ethereum, Sepolia,
   /// Optimism, Base and Arbitrum One: allowed there, refused on BSC (56) and RobinHood (4663).
   #[test]
   fn alchemy_legacy_light_accounts_are_known_only_where_deployed() {
      let recipient = Address::from([2u8; 20]);
      let code = Bytes::from(vec![0x60u8, 0x80, 0x60, 0x40]);
      let legacy = address!("5467b1947F47d0646704EB801E075e72aeAe8113");

      let account = classify_recipient(1, &code, None, Some(legacy));
      assert_eq!(account, RecipientAccount::SmartAccount);
      assert!(refuse_contract_recipient(recipient, account).is_ok());

      let account = classify_recipient(56, &code, None, Some(legacy));
      assert_eq!(account, RecipientAccount::Contract);
      let err = refuse_contract_recipient(recipient, account).expect_err("not on BSC: refused");
      assert_eq!(err.to_string(), FUNDS_TO_CONTRACT_MSG);

      let account = classify_recipient(4663, &code, None, Some(legacy));
      assert_eq!(account, RecipientAccount::Contract);
      let err =
         refuse_contract_recipient(recipient, account).expect_err("not on RobinHood: refused");
      assert_eq!(err.to_string(), FUNDS_TO_CONTRACT_MSG);
   }

   /// An Ambire account is an EIP-1167 clone of the registered master: allowed on any
   /// chain. A clone of an unregistered target is still a contract.
   #[test]
   fn an_ambire_account_is_allowed() {
      let recipient = Address::from([2u8; 20]);
      let ambire = Bytes::from(
         hex::decode(
            "363d3d373d3d3d363d730f2aa7bcda3d9d210df69a394b6965cb2566c8285af43d82803e903d91602b57fd5bf3",
         )
         .unwrap(),
      );

      for chain in [1, 4663] {
         let account = classify_recipient(chain, &ambire, None, None);
         assert_eq!(account, RecipientAccount::SmartAccount);
         assert!(refuse_contract_recipient(recipient, account).is_ok());
      }

      // An old master (2023's 0x53a3…, live only on Optimism) is still a clone target —
      // but only on the chains where the master is deployed.
      let old_master = Bytes::from(
         hex::decode(
            "363d3d373d3d3d363d7353a31973ebcc225e219bb0d7c0c9324773f5b3e95af43d82803e903d91602b57fd5bf3",
         )
         .unwrap(),
      );
      let account = classify_recipient(10, &old_master, None, None);
      assert_eq!(account, RecipientAccount::SmartAccount);

      let account = classify_recipient(1, &old_master, None, None);
      assert_eq!(account, RecipientAccount::Contract);

      let usdc_clone = Bytes::from(
         hex::decode(
            "363d3d373d3d3d363d73a0b86991c6218b36c1d19d4a2e9eb0ce3606eb485af43d82803e903d91602b57fd5bf3",
         )
         .unwrap(),
      );
      let account = classify_recipient(1, &usdc_clone, None, None);
      assert_eq!(account, RecipientAccount::Contract);
      let err = refuse_contract_recipient(recipient, account)
         .expect_err("a clone of a non-target is refused");
      assert_eq!(err.to_string(), FUNDS_TO_CONTRACT_MSG);
   }

   /// An ERC-1967 proxy to an unregistered implementation is still a contract.
   #[test]
   fn an_unregistered_erc1967_smart_account_is_still_refused() {
      let recipient = Address::from([2u8; 20]);
      let code = Bytes::from(vec![0x60u8, 0x80, 0x60, 0x40]);
      let unknown = address!("36d3cbd83961868398d056efbf50f5ce15528c0d");

      let account = classify_recipient(8453, &code, None, Some(unknown));
      assert_eq!(account, RecipientAccount::Contract);
      let err =
         refuse_contract_recipient(recipient, account).expect_err("unidentified family: refused");
      assert_eq!(err.to_string(), FUNDS_TO_CONTRACT_MSG);
   }

   /// The max-fee ceiling follows the tier: the sender pays the base fee plus the tip actually
   /// used, but the ceiling has to outlast the base fee's +12.5%/block growth or the tx is
   /// invalid rather than merely slow.
   #[test]
   fn max_fee_per_gas_scales_with_the_ceiling() {
      let gwei = U256::from(1_000_000_000u64);
      let tip = gwei;
      let base_fee = 10 * 1_000_000_000u64;

      let params = TxParams::new(
         SecureKey::random(),
         ChainId::Ethereum,
         Address::from([2u8; 20]),
         0,
         U256::ZERO,
         Bytes::default(),
      );

      let mut previous = U256::ZERO;

      for bps in [11_000u32, 11_500, 13_000, 16_000, 20_000] {
         let max_fee = params.clone().fees(tip, base_fee, bps).max_fee_per_gas();

         assert_eq!(
            max_fee,
            (tip + U256::from(base_fee)) * U256::from(bps) / U256::from(10_000)
         );
         assert!(
            max_fee > previous,
            "the ceiling must grow with the tier"
         );
         previous = max_fee;
      }
   }

   fn alice() -> Address {
      Address::repeat_byte(0xa1)
   }

   fn bob() -> Address {
      Address::repeat_byte(0xb0)
   }

   /// The recommendation the tests put on hand: one the branch can quote without a chain.
   fn tip() -> NumericValue {
      NumericValue::format_to_gwei(U256::from(2_000_000_000u64))
   }

   /// An unlocked context with a recommendation on hand, so no confirmation reaches for the network.
   fn unlocked() -> ZeusCtx {
      let ctx = ZeusCtx::new(crate::platform::runtime::test_handle());
      ctx.write(|ctx| {
         ctx.vault_unlocked = true;
         ctx.locked = false;
      });
      ctx.update_priority_fee(1, tip());
      ctx
   }

   /// A profile granting one wallet the native send capability, in mode, over the one token.
   fn send_grant(wallet: Address, mode: ProfileMode, token: Address) -> AgentProfile {
      let mut profile = AgentProfile::new("Claude Code - laptop", 1_700_000_000);
      profile.mode = mode;

      let mut caps = BTreeSet::new();
      caps.insert("wallet.write.send".to_string());

      profile.wallets.insert(
         wallet,
         WalletGrant {
            enabled: true,
            caps,
            tokens: TokenScope::Allowlist {
               tokens: vec![TokenRef {
                  chain: 1,
                  address: token,
               }],
            },
            ..WalletGrant::default()
         },
      );

      profile
   }

   /// The analysis a native send of 0.001 ETH from a wallet leaves behind.
   fn native_send(wallet: Address, gas_used: u64) -> TransactionAnalysis {
      let mut analysis = TransactionAnalysis::default();
      analysis.chain = 1;
      analysis.sender = wallet;
      analysis.value = U256::from(1_000_000_000_000_000u64);
      analysis.gas_used = gas_used;
      analysis
   }

   fn on_behalf_of(profile: AgentProfileId, capability: &'static str) -> SendTxOptions {
      SendTxOptions {
         authority: AgentEnv::agent(profile).with_capability(capability).authority,
         ..Default::default()
      }
   }

   /// One number for both the window's prefill and a confirmation nobody saw.
   #[test]
   fn the_default_gas_limit_is_the_windows_prefill() {
      assert_eq!(default_gas_limit(21_000), 31_500);
      assert_eq!(default_gas_limit(100_000), 150_000);
      // Integer division: the limit is what the window offered, never a gas past it.
      assert_eq!(default_gas_limit(101), 151);
   }

   /// The normal path for a granted capability: no window, and the answer the window would have given.
   #[tokio::test]
   async fn a_granted_capability_confirms_without_a_window() {
      let ctx = unlocked();
      let wallet = alice();
      let profile = send_grant(wallet, ProfileMode::Authorized, Address::ZERO);
      let id = profile.id.clone();
      ctx.agent_profiles().insert(profile);

      let analysis = native_send(wallet, 21_000);
      let confirmed = confirm_tx(
         ctx,
         true,
         ChainId::from(1u64),
         &analysis,
         &on_behalf_of(id, "wallet.write.send"),
      )
      .await
      .expect("a granted send must not wait for a window");

      assert_eq!(
         confirmed.gas_limit,
         default_gas_limit(analysis.gas_used)
      );
      assert_eq!(
         confirmed.fee_ceiling_bps,
         PriorityTier::Fast.fee_ceiling_bps()
      );
      assert_eq!(confirmed.priority_fee, tip());
      assert!(
         confirmed.clear_display.is_none(),
         "clear signing is the window's own work, and there was no window"
      );
   }

   /// A wallet the grant does not cover is refused, and the refusal never reaches the prompt.
   #[tokio::test]
   async fn an_ungranted_wallet_is_refused_before_the_window() {
      let ctx = unlocked();
      let profile = send_grant(bob(), ProfileMode::Authorized, Address::ZERO);
      let id = profile.id.clone();
      ctx.agent_profiles().insert(profile);

      let err = confirm_tx(
         ctx,
         true,
         ChainId::from(1u64),
         &native_send(alice(), 21_000),
         &on_behalf_of(id, "wallet.write.send"),
      )
      .await
      .expect_err("a wallet with no grant is refused");

      assert!(err.to_string().contains("no grant on"), "{err}");
   }

   /// The envelope is the grant's, not the caller's: an asset outside the allowlist is refused here.
   #[tokio::test]
   async fn an_asset_outside_the_allowlist_is_refused() {
      let ctx = unlocked();
      let wallet = alice();
      let profile = send_grant(
         wallet,
         ProfileMode::Authorized,
         Address::repeat_byte(0x5c),
      );
      let id = profile.id.clone();
      ctx.agent_profiles().insert(profile);

      let err = confirm_tx(
         ctx,
         true,
         ChainId::from(1u64),
         &native_send(wallet, 21_000),
         &on_behalf_of(id, "wallet.write.send"),
      )
      .await
      .expect_err("the native token is not in this grant");

      assert!(
         err.to_string().contains("token allowlist"),
         "{err}"
      );
   }

   /// A switch withdrawn between admission and confirmation authorises nothing, even when the wallet
   /// grant and the asset allowlist still hold.
   #[tokio::test]
   async fn a_capability_that_is_gone_is_refused() {
      let ctx = unlocked();
      let wallet = alice();
      let profile = send_grant(wallet, ProfileMode::Authorized, Address::ZERO);
      let id = profile.id.clone();
      ctx.agent_profiles().insert(profile);

      let err = confirm_tx(
         ctx,
         true,
         ChainId::from(1u64),
         &native_send(wallet, 21_000),
         &on_behalf_of(id, "wallet.write.swap"),
      )
      .await
      .expect_err("the grant carries send, not swap");

      assert!(
         err.to_string().contains("wallet.write.swap"),
         "the refusal names the switch that withdrew: {err}"
      );
   }

   /// A cautious profile keeps today's prompt: the answer is the one only a human can give.
   #[tokio::test]
   async fn a_confirm_each_profile_still_opens_the_window() {
      let ctx = unlocked();
      let wallet = alice();
      let profile = send_grant(wallet, ProfileMode::ConfirmEach, Address::ZERO);
      let id = profile.id.clone();
      ctx.agent_profiles().insert(profile);

      let err = confirm_tx(
         ctx,
         true,
         ChainId::from(1u64),
         &native_send(wallet, 21_000),
         &on_behalf_of(id, "wallet.write.send"),
      )
      .await
      .expect_err("no UI is installed, so the prompt cannot open");

      assert_eq!(err.to_string(), ui::NO_UI_MSG);
   }

   /// The user's own send is untouched: no authority, and the prompt is what answers it.
   #[tokio::test]
   async fn a_user_send_takes_the_prompt_path() {
      let ctx = unlocked();

      let err = confirm_tx(
         ctx,
         true,
         ChainId::from(1u64),
         &native_send(alice(), 21_000),
         &SendTxOptions::default(),
      )
      .await
      .expect_err("no UI is installed, so today's prompt cannot open");

      assert_eq!(err.to_string(), ui::NO_UI_MSG);
   }

   /// A grant withdrawn between building the transaction and confirming it authorises nothing.
   #[tokio::test]
   async fn a_profile_that_is_gone_is_refused() {
      let ctx = unlocked();
      let opts = on_behalf_of(AgentProfileId::generate(), "wallet.write.send");

      let err = confirm_tx(
         ctx,
         true,
         ChainId::from(1u64),
         &native_send(alice(), 21_000),
         &opts,
      )
      .await
      .expect_err("the profile is not in the store");

      assert!(
         err.to_string().contains("no longer present"),
         "{err}"
      );
   }
}

//! The one doorway from `core` into a user interface.
//!
//! The transaction and signing pipelines raise prompts — a confirmation window, a
//! signing request, a yes/no question, a loading indicator, a notification. They
//! own when a prompt is raised and what it means, but not how it is drawn. This
//! module is the port that separates the two: `core` calls [`host`], the GUI
//! installs its implementation once from `main`, and a build with no interface
//! attached refuses the prompt instead of waiting for an answer nobody can give.
//!
//! The methods are deliberately composite. The GUI's busy-check, its `open` and its
//! `claim` all happen inside one lock, so at most one authorising prompt can ever be
//! up; a trait of primitive getters would reopen that race through the port.

use crate::ZeusCtx;
use crate::clear_signing::ClearDisplay;
use crate::signature::msg::SignMsgType;
use crate::tx::{FeeTiers, TransactionAnalysis, TransactionRich, notification::NotificationType};
use std::sync::OnceLock;
use zeus_eth::{alloy_primitives::Address, types::ChainId, utils::NumericValue};

/// The refusal used when a prompt is raised with no interface attached.
pub const NO_UI_MSG: &str = "No Zeus interface is attached to confirm this request";

/// What became of an attempt to raise a prompt.
pub enum PromptOpen {
   /// The prompt is up and claimed by this flow.
   Opened,
   /// Another authorising prompt is already up; the caller must refuse, not wait.
   Busy,
   /// There is no interface to answer the prompt.
   Unavailable,
}

/// Everything the transaction confirmation window needs to draw one prompt.
pub struct TxConfirmRequest {
   pub ctx: ZeusCtx,
   pub source_is_zeus: bool,
   pub dapp: String,
   pub chain: ChainId,
   pub analysis: TransactionAnalysis,
   pub priority_fee: String,
   /// The three-tier recommendation, mainnet only. `None` keeps the window on the single value.
   pub tiers: Option<FeeTiers>,
   pub mev_protect: bool,
   pub sponsored: bool,
   pub recipient_name: Option<(Address, String)>,
}

/// What the user left in the transaction confirmation window.
pub struct TxConfirmAnswer {
   /// Whether the user confirmed the prompt.
   ///
   /// This is the answer itself, not a proxy for it: a confirmed transaction is still a
   /// confirmation even if its gas limit resolves to zero.
   pub accepted: bool,
   pub priority_fee: NumericValue,
   pub gas_limit: u64,
   /// The max-fee ceiling that goes with `priority_fee`, in basis points.
   pub fee_ceiling_bps: u32,
   pub clear_display: Option<ClearDisplay>,
}

impl TxConfirmAnswer {
   /// The answer for a rejected prompt.
   pub fn rejected() -> Self {
      Self {
         accepted: false,
         priority_fee: NumericValue::default(),
         gas_limit: 0,
         fee_ceiling_bps: 11_000,
         clear_display: None,
      }
   }

   /// Whether the user rejected the prompt rather than confirming it.
   pub fn is_rejected(&self) -> bool {
      !self.accepted
   }
}

/// Everything the sign-message window needs to draw one prompt.
pub struct SignRequest {
   pub dapp: String,
   pub chain_id: u64,
   pub msg_type: SignMsgType,
   pub signer: Address,
}

/// A generic yes/no prompt: the MEV fallback, a dapp's network switch, an in-app delete.
pub struct ConfirmRequest {
   pub title: String,
   pub msg2: Option<String>,
   /// A value the answer turns on, drawn apart from the prose.
   ///
   /// Some prompts ask a person to compare something character by character — a pairing's six words,
   /// which are read back against a harness's own answer. In a sentence that is the one thing in the
   /// window that has to be read rather than skimmed, and at the sentence's weight it is skimmed. The
   /// window gives whatever arrives here its own line, monospaced and larger, and its own name in the
   /// accessibility tree, so a screen reader says the value instead of burying it in prose.
   pub subject: Option<ConfirmSubject>,
   pub from_dapp: bool,
}

/// A value a confirmation asks the person to compare, drawn as itself rather than as a sentence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfirmSubject {
   /// The value, exactly as it must be compared: never reflowed, never abbreviated.
   pub value: String,
}

/// What one loading message was opened under.
///
/// The spinner is a single slot shared by every flow, so "clear the spinner" is ambiguous the moment two
/// flows can hold one at the same time: the cleanup of a flow that ended used to wipe whichever message
/// was on screen, including one another in-flight flow had raised after it. The token [`UiHost::open_loading`]
/// returns names the message a flow raised, and [`UiHost::close_loading`] removes that one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoadingId(u64);

impl LoadingId {
   /// A token for the window's own numbering.
   pub const fn new(id: u64) -> Self {
      Self(id)
   }

   /// The number this token stands for, for the window that minted it.
   pub const fn get(self) -> u64 {
      self.0
   }
}

/// The prompt surface `core` drives.
///
/// Implemented once by the GUI (`GuiHost`) and once headlessly ([`NoUi`]). Every
/// method that draws a prompt also owns the window's claim, so a dropped flow can
/// release it through the matching `release_*` method and never wedge the next one.
pub trait UiHost: Send + Sync + 'static {
   fn request_repaint(&self);

   /// Raise the spinner with `msg`, and hand back the token that names it.
   fn open_loading(&self, msg: &str) -> LoadingId;

   fn reset_loading(&self);

   /// Remove the message `id` raised, revealing the one it displaced.
   ///
   /// [`Self::reset_loading`] clears the window outright, which is what a flow that owns the screen
   /// wants. A flow whose message another flow has since replaced closes its own token instead, so it
   /// cannot take that flow's message off the screen while that flow is still working.
   fn close_loading(&self, _id: LoadingId) {}

   fn open_tx_confirm(&self, req: TxConfirmRequest) -> PromptOpen;
   fn take_tx_confirm(&self) -> Option<TxConfirmAnswer>;
   fn release_tx_confirm(&self);

   /// Close a transaction confirmation whose caller has stopped waiting for it.
   ///
   /// An agent's confirmation is bounded (see `AGENT_CONFIRM_WAIT`), so the flow can return while the
   /// window it raised is still on screen. Releasing the claim is not enough: the prompt would keep the
   /// single-prompt gate shut for every later action, and a Confirm click on it would record an answer
   /// nobody is left to collect. Closing it is what makes the refusal the whole of what happened. The
   /// claim itself stays held: the flow is still unwinding and releases it on the way out.
   fn dismiss_tx_confirm(&self) {}
   fn open_sign(&self, req: SignRequest) -> PromptOpen;
   fn take_sign(&self) -> Option<bool>;
   fn release_sign(&self);
   fn open_confirm(&self, req: ConfirmRequest) -> PromptOpen;
   fn take_confirm(&self) -> Option<bool>;
   fn release_confirm(&self);

   /// Close a confirmation whose caller has stopped waiting for it.
   ///
   /// An agent's wait is bounded, so the flow can return while the window it raised is still on
   /// screen. Releasing the claim alone would leave it drawn, and an open window reads as busy
   /// (`ConfirmWindow::is_busy`), so every later prompt would be refused until the person dismissed
   /// one nobody was waiting on. Closing it is what makes the refusal the whole of what happened;
   /// the claim itself stays held until the flow releases it on the way out.
   fn dismiss_confirm(&self) {}
   fn notify_pending(&self, title: &str, kind: NotificationType);

   /// Close a notification that was opened as a spinner and never replaced.
   ///
   /// A pending notification has no timer of its own — it is replaced by the mined one, or dismissed by
   /// the user. A flow that fails between the two would otherwise leave a spinner on screen for good.
   fn dismiss_pending(&self);
   fn notify_mined(
      &self,
      title: &str,
      kind: NotificationType,
      tx: TransactionRich,
      now_ms: u64,
      finish_ms: u64,
   );
   /// Say one sentence out loud: the trace an action leaves when nothing asked the user first.
   ///
   /// It is a notice, not a prompt — there is nothing to answer — so a host with no reader attached
   /// drops it.
   fn announce(&self, _message: &str) {}

   /// Point the Shield/Unshield page at the bundler URL that was just stored.
   ///
   /// The page keeps its own copy of the field — that copy is what a send reads — so a write that only
   /// reached the sealed file would not take effect until the next launch.
   fn set_bundler_url(&self, _url: String) {}

   fn lockout_and_shutdown(&self, msg: &str);
}

static HOST: OnceLock<Box<dyn UiHost>> = OnceLock::new();
static NO_UI: NoUi = NoUi;

/// Install the process-wide host. The first install wins; a second logs a warning.
pub fn install(host: impl UiHost + 'static) {
   if HOST.set(Box::new(host)).is_err() {
      tracing::warn!("A Zeus UI host is already installed; keeping the first one");
   }
}

/// The installed host, or the headless default when nothing is attached.
pub fn host() -> &'static dyn UiHost {
   match HOST.get() {
      Some(host) => host.as_ref(),
      None => &NO_UI,
   }
}

/// Say one sentence out loud, through whatever host is attached.
///
/// A granted action runs without a prompt by design, so this is the part of its trace a user who is not
/// watching the screen can still receive.
pub fn announce(message: &str) {
   host().announce(message);
}

/// Point the page that sends unshields at the URL that was just stored.
pub fn set_bundler_url(url: String) {
   host().set_bundler_url(url);
}

/// The host used when `main` never installed one: no prompt can be answered, so
/// raising one reports [`PromptOpen::Unavailable`] instead of waiting forever.
struct NoUi;

impl UiHost for NoUi {
   fn request_repaint(&self) {}

   fn open_loading(&self, _msg: &str) -> LoadingId {
      LoadingId::new(0)
   }

   fn reset_loading(&self) {}

   fn open_tx_confirm(&self, _req: TxConfirmRequest) -> PromptOpen {
      PromptOpen::Unavailable
   }

   fn take_tx_confirm(&self) -> Option<TxConfirmAnswer> {
      None
   }

   fn release_tx_confirm(&self) {}

   fn open_sign(&self, _req: SignRequest) -> PromptOpen {
      PromptOpen::Unavailable
   }

   fn take_sign(&self) -> Option<bool> {
      None
   }

   fn release_sign(&self) {}

   fn open_confirm(&self, _req: ConfirmRequest) -> PromptOpen {
      PromptOpen::Unavailable
   }

   fn take_confirm(&self) -> Option<bool> {
      None
   }

   fn release_confirm(&self) {}

   fn notify_pending(&self, _title: &str, _kind: NotificationType) {}
   fn dismiss_pending(&self) {}

   fn notify_mined(
      &self,
      _title: &str,
      _kind: NotificationType,
      _tx: TransactionRich,
      _now_ms: u64,
      _finish_ms: u64,
   ) {
   }

   fn lockout_and_shutdown(&self, _msg: &str) {}
}

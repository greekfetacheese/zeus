pub mod ambient;
pub mod app;
pub mod appearance;
pub mod tray;
pub mod ui;
pub mod ui_host;

use crate::gui::ui::shortcuts::{CommandPalette, KeyBindings};
use egui::{Context, Ui};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use ui::settings;

use crate::assets::icons::Icons;
use crate::core::context::{ZeusContext, ZeusCtx};
use crate::gui::appearance::{AppearanceSettings, load_theme_kind};
use egui_elements::{Announcer, editor::ThemeEditor, theme::*};
use lazy_static::lazy_static;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub use crate::gui::ui::{
   AccountPanel, ApprovalsUi, ConfirmWindow, LoadingWindow, LockScreen, MsgWindow, Notification,
   PortfolioUi, RecipientSelectionWindow, RecoverHDWallet, SendCryptoUi, SettingsUi, ShortcutSheet,
   TokenSelectionWindow, TxConfirmationWindow, TxWindow, UnlockVault, UpdateWindow, WalletUi,
   common::dots_button,
   dapps::{
      across::AcrossBridge,
      connect::{ConnectDappWindow, DappAccountChoice, DappConnectResult},
      railgun::{MergeNotesWindow, ShieldUi},
      uniswap::UniswapUi,
   },
   panels::{central_panel::FPSMetrics, left_panel::ConnectedDappsUi},
   settings::SettingsPage,
   sign_msg_window::SignMsgWindow,
   tx::SpentNoteWindow,
   tx_history::TxHistory,
};

#[cfg(feature = "dev")]
pub use crate::gui::ui::dev::DevUi;

lazy_static! {
   pub static ref SHARED_GUI: SharedGUI = SharedGUI::default();
}

#[derive(Clone)]
pub struct SharedGUI(Arc<Mutex<GUI>>);

impl SharedGUI {
   /// Shared access to the [GUI]
   pub fn read<R>(&self, reader: impl FnOnce(&GUI) -> R) -> R {
      reader(&self.0.lock().expect("SharedGUI poisoned"))
   }

   /// Exclusive mutable access to the [GUI]
   pub fn write<R>(&self, writer: impl FnOnce(&mut GUI) -> R) -> R {
      writer(&mut self.0.lock().expect("SharedGUI poisoned"))
   }

   pub fn request_repaint(&self) {
      self.read(|gui| gui.request_repaint());
   }

   pub fn open_loading(&self, msg: impl Into<String>) {
      self.write(|gui| gui.loading_window.open(msg));
   }

   pub fn reset_loading(&self) {
      self.write(|gui| gui.loading_window.reset());
   }
}

impl Default for SharedGUI {
   fn default() -> Self {
      Self(Arc::new(Mutex::new(GUI::default())))
   }
}

/// The page the main window is showing.
///
/// One variant per nav entry. The names are the words the nav draws, so a heading built from
/// [`Page::name`] says exactly what the plate that opened it said. Shield and Unshield share
/// [`Page::Shield`]: privacy mode flips the nav word, not the page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
   Home,
   Send,
   Shield,
   Swap,
   Bridge,
   Wallets,
   Transactions,
   Approvals,
   Settings,
   ConnectedDapps,
   Dev,
}

impl Page {
   pub fn name(&self) -> &'static str {
      match self {
         Self::Home => "Home",
         Self::Send => "Send",
         Self::Shield => "Shield",
         Self::Swap => "Swap",
         Self::Bridge => "Bridge",
         Self::Wallets => "Wallets",
         Self::Transactions => "Transactions",
         Self::Approvals => "Approvals",
         Self::Settings => "Settings",
         Self::ConnectedDapps => "Connected Dapps",
         Self::Dev => "Dev UI",
      }
   }
}

/// A part of the main window a keyboard shortcut can move directly to.
///
/// F6 walks these in the order they are declared — the account card, the nav, the page and the
/// notification — and a region with nothing to focus is skipped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FocusRegion {
   /// The account card: the wallet selector and the address a reader copies from.
   Account,
   /// The nav plates.
   Navigation,
   /// The page the central panel is showing.
   Main,
   /// The open notification.
   Status,
}

pub struct GUI {
   pub egui_ctx: Context,
   /// Set by `bring_to_front` (a worker thread) and consumed once by `ZeusApp::logic`,
   /// which owns the hidden-in-tray bookkeeping.
   pub show_requested: AtomicBool,
   pub ctx: ZeusCtx,
   pub icons: Arc<Icons>,
   pub theme: Theme,
   pub appearance_settings: AppearanceSettings,
   pub editor: ThemeEditor,
   pub shield_ui: ShieldUi,
   pub uniswap: UniswapUi,
   pub across_bridge: AcrossBridge,
   pub approvals: ApprovalsUi,
   pub account_panel: AccountPanel,
   pub token_selection: TokenSelectionWindow,
   pub recipient_selection: RecipientSelectionWindow,
   pub wallet_ui: WalletUi,
   pub unlock_vault_ui: UnlockVault,
   pub recover_wallet_ui: RecoverHDWallet,
   pub lock_screen: LockScreen,
   pub portofolio: PortfolioUi,
   pub send_crypto: SendCryptoUi,
   pub msg_window: MsgWindow,
   pub loading_window: LoadingWindow,
   pub settings: SettingsUi,
   /// The agent endpoint while it runs. The handle owns the listener, so dropping it is the
   /// stop: the accept loop is aborted and `mcp.json` goes with it.
   pub agent_server: Option<zeus_mcp::ServerHandle>,
   /// Whether a listener is being bound on the blocking pool right now.
   ///
   /// Binding writes the card and opens a socket; the reconciliation runs every frame on the GUI
   /// thread, so the work is handed to a worker and this flag is what stops the next frame from
   /// starting a second one while the first is still binding.
   pub agent_server_starting: bool,
   /// When the running app last flushed the agent audit ring to disk, if it ever has.
   ///
   /// `None` is the first entry's answer: the ring is written on the next frame rather than a whole
   /// interval later, and later flushes are no closer together than that.
   pub last_agent_audit_flush: Option<Instant>,
   /// The last time the listener failed to bind, and what it said.
   ///
   /// The reconciliation runs every frame, so without this a failure that persists — no file descriptors,
   /// a socket the runtime will not register — would retry on every pass and announce itself each time,
   /// which is a repaint storm rather than a report. A failure waits [`AGENT_SERVER_RETRY`] before the next
   /// attempt, and the sentence is said once per distinct error.
   pub agent_server_failure: Option<(Instant, String)>,
   pub tx_history: TxHistory,
   pub data_inspection: bool,
   pub confirm_window: ConfirmWindow,
   pub connect_dapp_window: ConnectDappWindow,
   pub tx_confirmation_window: TxConfirmationWindow,
   pub tx_window: TxWindow,
   pub spent_note_window: SpentNoteWindow,
   pub sign_msg_window: SignMsgWindow,
   pub fps_metrics: FPSMetrics,
   pub connected_dapps: ConnectedDappsUi,
   pub notification: Notification,
   pub update_window: UpdateWindow,
   /// The `F1` sheet that lists every key the app answers.
   pub shortcut_sheet: ShortcutSheet,
   /// The chords the keyboard answers: every default, with whatever the user changed on top.
   pub keymap: KeyBindings,
   /// The command palette, which runs any action or page by name.
   pub palette: CommandPalette,
   /// Whether an assistive technology is attached.
   ///
   /// Sticky: once one has been seen the flag stays set, so prose stays reachable even
   /// across a frame in which the platform builds no tree.
   pub at_active: bool,
   /// Whether the attempt-cap notice is waiting for its OK before Zeus closes.
   ///
   /// Set only when [`Self::at_active`]: a sighted user gets today's immediate close, while a
   /// reader is owed the frame that lets the notice speak. [`Self::finish_lockout_notice`]
   /// shuts down once the window is gone.
   pub lockout_notice_held: bool,
   /// The page whose heading last took focus, if any.
   ///
   /// `None` means the next pass's heading takes focus, which is what unlocking asks for: the
   /// lock clears it, so the Home heading is focused when the page appears again.
   last_page: Option<Page>,
   /// A region a shortcut asked for this frame; the panel that owns it takes it as it draws.
   pending_region: Option<FocusRegion>,
   /// The region the last region shortcut landed in, so the next press moves on from there.
   ///
   /// It starts at the page, where the focus is on the first frame: the heading takes it when
   /// the window opens.
   focus_region: FocusRegion,
   /// The pending announcement; the last `announce` of a frame wins.
   announcement: String,
   /// What an agent did between two frames, waiting its turn to be said.
   announcements: Announcements,
   /// The label-focus model a shortcut took away for the pass it moved the focus in.
   ///
   /// A label is focusable only while egui's reader model is on, so `Ctrl+Tab` turns it off for
   /// the pass it hops in — which is what leaves the next tab stop a control — and the pass after
   /// puts it back. `None` means nothing was taken away.
   reader_model: Option<bool>,
   /// Keeps the live `Status` node in the tree between frames: a node created together
   /// with its message never speaks (`egui-elements/src/announce.rs`).
   announcer: Announcer,
   /// The status pill's message last frame, so its transitions are announced instead of the same
   /// sentence every frame while work runs.
   last_status_pill: Option<String>,
   #[cfg(feature = "dev")]
   pub dev: DevUi,
   pub merge_notes_window: MergeNotesWindow,
}

/// How many sentences the app holds for the reader before the oldest is dropped.
///
/// A harness retrying a refusal can produce them faster than they can be heard; a queue with no
/// ceiling would grow for as long as it kept trying, and a sentence thirty attempts back is not
/// news. The ring keeps all of them either way.
const ANNOUNCEMENT_QUEUE: usize = 32;

/// How fast a reader speaks, for the gap between two sentences: about three words a second.
const WORDS_PER_SECOND: f64 = 3.0;

/// The shortest time a sentence is given, so a two-word one is not cut off by the next.
const SHORTEST_SENTENCE: f64 = 0.8;

/// The longest time a sentence is given, so a long one cannot hold the queue for a paragraph's time.
const LONGEST_SENTENCE: f64 = 6.0;

/// How long a reader needs for a sentence, in seconds.
///
/// A live region read aloud is spoken by the reader at its own rate, which the app cannot measure
/// and must not override. This is the estimate that keeps two sentences from being said at once:
/// a sentence replacing another before it has been heard is one interruption, and the second one is
/// the one lost.
fn speaking_time(sentence: &str) -> f64 {
   let words = sentence.split_whitespace().count() as f64;

   (words / WORDS_PER_SECOND).clamp(SHORTEST_SENTENCE, LONGEST_SENTENCE)
}

/// The sentences an agent asked the app to say, and how long the last one is given.
///
/// The frame path keeps one sentence per frame, which is the right shape for a page: the news of the
/// frame is the last thing it raised. A tool call is not on that path — two actions can finish between
/// two frames — so their sentences wait here, one at a time, no closer together than it takes to hear
/// the one before.
#[derive(Default)]
pub struct Announcements {
   /// Oldest first.
   queued: VecDeque<String>,
   /// When the last sentence was said, and how long it needs before the next may replace it.
   said: Option<(f64, f64)>,
}

impl Announcements {
   /// Add a sentence to the end of the queue.
   ///
   /// The sentence already waiting is not added twice, because a harness retrying the same call is
   /// one thing to hear, not a burst of the same one. Answers whether the queue changed.
   pub fn queue(&mut self, sentence: impl Into<String>) -> bool {
      let sentence = sentence.into();

      if sentence.is_empty() || self.queued.back() == Some(&sentence) {
         return false;
      }

      if self.queued.len() >= ANNOUNCEMENT_QUEUE {
         self.queued.pop_front();
      }

      self.queued.push_back(sentence);

      true
   }

   /// The next sentence, once the last one has had the time a reader needs for it.
   pub fn next(&mut self, now: f64) -> Option<String> {
      if let Some((at, spoken_for)) = self.said
         && now - at < spoken_for
      {
         return None;
      }

      self.queued.pop_front()
   }

   /// Note that a sentence was said, whoever raised it: the queue waits its turn after that one.
   pub fn spoken(&mut self, sentence: &str, now: f64) {
      self.said = Some((now, speaking_time(sentence)));
   }

   /// When the next queued sentence may be said, if one is waiting.
   pub fn waiting(&self, now: f64) -> Option<f64> {
      self.queued.front()?;

      let (at, spoken_for) = self.said?;
      let until = at + spoken_for;

      (until > now).then_some(until)
   }
}

impl GUI {
   pub fn new(icons: Arc<Icons>, theme: Theme, egui_ctx: Context) -> Self {
      let ctx = ZeusCtx::new(crate::runtime::rt().clone());

      let mut appearance_settings = match AppearanceSettings::load_from_file() {
         Ok(config) => config,
         Err(e) => {
            tracing::error!("Failed to load appearance settings: {:?}", e);
            AppearanceSettings::default()
         }
      };

      let token_selection = ui::TokenSelectionWindow::new();
      let recipient_selection = ui::RecipientSelectionWindow::new();
      let send_crypto = ui::SendCryptoUi::new();
      let across_bridge = ui::dapps::across::AcrossBridge::new();
      let account_panel = AccountPanel::new();

      let msg_window = ui::MsgWindow::new();
      let loading_window = ui::LoadingWindow::new();
      let confirm_window = ui::common::ConfirmWindow::new();
      let connect_dapp_window = ConnectDappWindow::new();
      let tx_confirmation_window = TxConfirmationWindow::new();
      let tx_window = TxWindow::new();
      let spent_note_window = SpentNoteWindow::new();
      let wallet_ui = ui::WalletUi::new();
      let approvals = ApprovalsUi::new();

      let settings = settings::SettingsUi::new(&ctx, &mut appearance_settings);

      let tx_history = ui::tx_history::TxHistory::new();
      let sign_msg_window = SignMsgWindow::new();
      let connected_dapps = ConnectedDappsUi::new();
      let notification = Notification::new();
      let update_window = UpdateWindow::new();
      let shortcut_sheet = ShortcutSheet::new();

      // A hand-edited file that cannot be read leaves the defaults in place, like the appearance
      // settings: the keyboard always answers something.
      let keymap = match KeyBindings::load_from_file() {
         Ok(bindings) => bindings,
         Err(e) => {
            tracing::error!("Failed to load the keyboard shortcuts: {e:?}");
            KeyBindings::new()
         }
      };

      let palette = CommandPalette::new();
      let fps_metrics = FPSMetrics::new();
      let uniswap = UniswapUi::new();
      let shield_ui = ShieldUi::new();
      let merge_notes_window = MergeNotesWindow::new();
      let unlock_vault_ui = UnlockVault::new();
      let recover_wallet_ui = RecoverHDWallet::new();
      let lock_screen = LockScreen::new();

      Self {
         egui_ctx,
         show_requested: AtomicBool::new(false),
         ctx: ctx.clone(),
         theme,
         appearance_settings,
         editor: ThemeEditor::new(),
         icons,
         account_panel,
         token_selection,
         recipient_selection,
         wallet_ui,
         approvals,
         shield_ui,
         uniswap,
         across_bridge,
         unlock_vault_ui,
         recover_wallet_ui,
         lock_screen,
         portofolio: PortfolioUi::new(),
         send_crypto,
         msg_window,
         loading_window,
         settings,
         agent_server: None,
         agent_server_starting: false,
         last_agent_audit_flush: None,
         agent_server_failure: None,
         tx_history,
         data_inspection: false,
         confirm_window,
         connect_dapp_window,
         tx_confirmation_window,
         tx_window,
         spent_note_window,
         sign_msg_window,
         fps_metrics,
         connected_dapps,
         notification,
         update_window,
         shortcut_sheet,
         keymap,
         palette,
         at_active: false,
         lockout_notice_held: false,
         last_page: None,
         pending_region: None,
         focus_region: FocusRegion::Main,
         announcement: String::new(),
         announcements: Announcements::default(),
         reader_model: None,
         announcer: Announcer::new("zeus"),
         last_status_pill: None,
         #[cfg(feature = "dev")]
         dev: DevUi::new(),
         merge_notes_window,
      }
   }

   pub fn show_top_panel(&mut self, ctx: &mut ZeusContext, ui: &mut Ui) {
      ui::panels::top_panel::show(self, ctx, ui);
   }

   pub fn show_left_panel(&mut self, ctx: &mut ZeusContext, ui: &mut Ui) {
      ui::panels::left_panel::show(self, ctx, ui);
   }

   pub fn show_right_panel(&mut self, ui: &mut Ui) {
      ui::panels::right_panel::show(ui, self);
   }

   pub fn show_central_panel(&mut self, ctx: &mut ZeusContext, ui: &mut Ui) {
      ui::panels::central_panel::show(self, ctx, ui);
   }

   pub fn open_msg_window(&mut self, msg: impl Into<String>) {
      let msg = msg.into();
      // The dialog is drawn in the same pass the caller asked for it, and a reader is told what it says
      // even before it is reached.
      self.announce(msg.clone());
      self.msg_window.open(msg);
   }

   /// App-wide overlay dialogs.
   ///
   /// Areas bind to the *current* viewport, and the app has one: the central panel calls this,
   /// and the Settings window over it is drawn in the same pass.
   pub fn show_overlay_modals(&mut self, ui: &mut Ui) {
      let theme = &self.theme;
      self.msg_window.show(theme, ui);
      self.loading_window.show(theme, ui);
      self.confirm_window.show(theme, ui);
      self.connect_dapp_window.show(theme, ui);
      self.update_window.show(theme, ui);
      self.shortcut_sheet.show(&self.keymap, theme, ui);

      // The palette draws over the page and over the Settings window, like every other dialog. The
      // command it hands back waits for the shortcut layer, the one pass with a `ZeusContext`.
      let chosen = self.palette.show(&self.keymap, theme, ui);

      if let Some(text) = self.palette.take_notice() {
         self.announce(text);
      }

      if let Some(command) = chosen {
         self.palette.set_pending(Some(command));
      }

      // The connect prompt cannot announce from inside its own draw — the frame holds the only
      // channel — so its sentence comes back here and is said once, after the prompt has drawn.
      if let Some(text) = self.connect_dapp_window.take_notice() {
         self.announce(text);
      }

      // The loading window cannot announce from inside its own draw — the frame holds the only
      // channel — so its message comes back here and is said once, after the window has drawn.
      if let Some(text) = self.loading_window.take_notice() {
         self.announce(text);
      }
   }

   /// Hand every field the switch the vision-only controls follow.
   ///
   /// Re-applied on every pass rather than once at detection: `ExportKeyUi`, `DeleteWalletUi`,
   /// `ChangeCredentialsUi` and `ImportDataUi` rebuild their form in `reset()`, and a form that
   /// came back with the controls a reader cannot use would silently add the tab stops back.
   fn set_reader_field_controls(&mut self) {
      let shown = !self.at_active;
      self.lock_screen.set_field_controls(shown);
      self.unlock_vault_ui.set_field_controls(shown);
      self.recover_wallet_ui.set_field_controls(shown);
      self.wallet_ui.set_field_controls(shown);
      self.settings.set_field_controls(shown);
      self.account_panel.set_field_controls(shown);
      self.recipient_selection.set_field_controls(shown);
   }

   /// Notice an attached screen reader and give egui its focus model.
   ///
   /// Runs once per frame on the root viewport pass. Nothing native sets
   /// [`egui::Options::screen_reader`], so once an AT has been seen Zeus sets it itself:
   /// with it on, egui makes every `Label` focusable, which is what puts prose on the
   /// keyboard path.
   ///
   /// Two signals, either one enough: the tree is being built for this pass (the root
   /// node exists only then), and an AccessKit action request in the frame's input (only
   /// a reader can send one). The controls that exist only for sight — the show/hide
   /// toggle, the QR buttons and the on-screen keyboard — are dropped on every pass, so a
   /// reader is not made to Tab through tab stops that cannot help.
   pub fn track_assistive_tech(&mut self, ui: &Ui) {
      if !self.at_active {
         let tree_built =
            ui.ctx().accesskit_node_builder(egui::accesskit_root_id(), |_| ()).is_some();

         let at_interacted = ui.ctx().input(|i| {
            i.events.iter().any(|e| matches!(e, egui::Event::AccessKitActionRequest(_)))
         });

         if tree_built || at_interacted {
            self.at_active = true;
            ui.ctx().options_mut(|o| o.screen_reader = true);
            tracing::info!("Screen reader attached: prose is reachable with Tab from now on");
         }
      }

      self.set_reader_field_controls();

      // The surfaces that exist only for the eye follow the same flag: the pool table in Swap
      // and the Appearance page in Settings.
      let attached = self.at_active;
      self.uniswap.set_reader_attached(attached);
      self.settings.set_reader_attached(attached);
   }

   /// Take the prose out of this pass's tab order, so the next tab stop is a control.
   ///
   /// `Ctrl+Tab` asks for the next control, and egui makes a label focusable only while its reader
   /// model is on: with the option off for the pass the layer moves the focus in, the widget that
   /// takes the focus next is a control. Nothing else would put the model back — Zeus sets the
   /// option once, when the AT first appears, and `track_assistive_tech` never touches it again —
   /// so the pass after calls [`Self::restore_reader_model`].
   pub fn skip_prose_this_pass(&mut self, egui_ctx: &Context) {
      let reader_model = egui_ctx.options(|options| options.screen_reader);

      if reader_model {
         egui_ctx.options_mut(|options| options.screen_reader = false);
         self.reader_model = Some(reader_model);
      }
   }

   /// Put back the label-focus model the last [`Self::skip_prose_this_pass`] took away.
   pub fn restore_reader_model(&mut self, egui_ctx: &Context) {
      if let Some(reader_model) = self.reader_model.take() {
         egui_ctx.options_mut(|options| options.screen_reader = reader_model);
      }
   }

   /// Queue `text` for the screen reader.
   ///
   /// One channel for the whole app, and the last call of a frame wins. It is spoken once,
   /// when the text changes, so pass a transition ("Transaction confirmed") rather than a
   /// state, and never a secret: any AT client can read the announcement node.
   pub fn announce(&mut self, text: impl Into<String>) {
      self.announcement = text.into();
   }

   /// Queue `text` for the screen reader from off the frame path: a tool call, a flow, a refusal.
   ///
   /// A page speaks in the frame that drew it; an agent's action does not, and two can finish
   /// between two frames. They wait in [`Announcements`] rather than overwrite each other, and this
   /// wakes the window when one arrives — an idle app draws no frame to say it in.
   pub fn announce_from_host(&mut self, text: impl Into<String>) {
      if self.announcements.queue(text) {
         self.request_repaint();
      }
   }

   /// Put this frame's announcement in the tree, once per viewport pass, after the panels.
   ///
   /// The text is set on every pass so the node that carries it outlives it — a live
   /// region created together with its message never speaks — and cleared once drawn, so
   /// the same words twice are two announcements.
   ///
   /// A sentence a page raised this frame is the news of the frame and is said at once; one an
   /// agent raised steps in only when the frame has none, and only once the last sentence has been
   /// given the time a reader needs for it.
   pub fn show_announcer(&mut self, ui: &Ui) {
      let now = ui.input(|input| input.time);

      if self.announcement.is_empty()
         && let Some(text) = self.announcements.next(now)
      {
         self.announcement = text;
      }

      let said = std::mem::take(&mut self.announcement);

      self.announcer.announce(ui, said.as_str());

      if !said.is_empty() {
         self.announcements.spoken(&said, now);
      }

      // The queue asks for its own next frame: an idle window would otherwise sit on the sentence.
      if let Some(until) = self.announcements.waiting(now) {
         ui.ctx().request_repaint_after(Duration::from_secs_f64((until - now).max(0.0)));
      }
   }

   /// Close Zeus once the held attempt-cap notice has been acknowledged.
   ///
   /// Runs once per frame on the root pass, after the panels that draw the notice. The cap
   /// asks for a shutdown; holding it until the window is closed is what gives the notice a
   /// frame in which a reader can speak it.
   pub fn finish_lockout_notice(&mut self) {
      if !self.lockout_notice_held || self.msg_window.is_open() {
         return;
      }

      self.lockout_notice_held = false;
      self.shutdown();
   }

   /// Cancel every prompt that authorizes something, answering its awaiting
   /// flow with a rejection.
   ///
   /// Called while auto-locked: a prompt that was open when the lock fired must
   /// not be approvable, and must not resurface after unlock. The flow waiting
   /// on it (`sign_message`, `confirm_tx`, the connect server loop) then errors
   /// out instead of hanging.
   ///
   /// `is_busy` rather than `is_open`: a flow that claimed a window but has not
   /// drawn its prompt yet is waiting just the same, and rejecting only the drawn
   /// ones would leave it hanging for the whole locked period.
   pub fn cancel_pending_actions(&mut self) {
      if self.sign_msg_window.is_busy() {
         self.sign_msg_window.reject();
      }
      if self.tx_confirmation_window.is_busy() {
         self.tx_confirmation_window.reject();
      }
      if self.confirm_window.is_busy() {
         self.confirm_window.reject();
      }
      if self.connect_dapp_window.is_busy() {
         self.connect_dapp_window.reject();
      }
   }

   pub fn request_repaint(&self) {
      self.egui_ctx.request_repaint();
   }

   /// Close Zeus through the normal shutdown path (`ZeusApp::on_shutdown`),
   /// which saves the vault and erases in-memory secrets before the window
   /// closes. Used to refuse further credential tries after too many failures.
   pub fn shutdown(&self) {
      self.egui_ctx.send_viewport_cmd_to(
         egui::ViewportId::ROOT,
         egui::ViewportCommand::Close,
      );
   }

   /// Raise the main window so a dapp prompt is not hidden behind the browser.
   ///
   /// Also undoes a minimize-to-tray hide: the window is hidden with
   /// `ViewportCommand::Visible(false)` (see [`crate::gui::tray::hide_window`]), so
   /// without a `Visible(true)` here every other command is a no-op and the prompt
   /// never surfaces. `ViewportCommand::Focus` works on Windows, macOS, and X11 but is
   /// a no-op on Wayland, so taskbar/dock attention (flash / bounce) is asked for too.
   ///
   /// Called from a worker thread (the local server), so the app's hidden-in-tray flag
   /// is not touched here: [`Self::take_show_request`] is drained by
   /// [`ZeusApp::logic`](crate::gui::app::ZeusApp::logic), which also runs while the
   /// window is hidden.
   pub fn bring_to_front(&self) {
      let ctx = &self.egui_ctx;

      crate::gui::tray::show_window(ctx);
      ctx.send_viewport_cmd_to(
         egui::ViewportId::ROOT,
         egui::ViewportCommand::RequestUserAttention(egui::UserAttentionType::Critical),
      );

      self.show_requested.store(true, Ordering::SeqCst);
      self.request_repaint();
   }

   /// Whether a [`Self::bring_to_front`] asked to raise the window since the last call.
   ///
   /// The frame path consumes it in
   /// [`ZeusApp::logic`](crate::gui::app::ZeusApp::logic) to clear the hidden-in-tray
   /// flag, so the next tray click hides the window again instead of no-oping on a
   /// window a dapp prompt already brought up.
   pub fn take_show_request(&self) -> bool {
      self.show_requested.swap(false, Ordering::SeqCst)
   }

   /// The page the central panel is showing.
   ///
   /// Pages are checked in the order the central panel draws them — the first open one is the one
   /// whose body a reader lands in — and a wallet with no page open is on Home. Settings is a page
   /// like the others now, but drawn as a window over the main window rather than by the central
   /// panel, so it is only named when no page at all is open; otherwise the heading keeps naming
   /// the page the main window still shows.
   pub fn current_page(&self) -> Page {
      if self.across_bridge.is_open() {
         return Page::Bridge;
      }
      if self.send_crypto.is_open() {
         return Page::Send;
      }
      if self.portofolio.is_open() {
         return Page::Home;
      }
      if self.uniswap.is_open() {
         return Page::Swap;
      }
      if self.shield_ui.is_open() {
         return Page::Shield;
      }
      if self.connected_dapps.is_open() {
         return Page::ConnectedDapps;
      }
      if self.wallet_ui.is_open() {
         return Page::Wallets;
      }
      if self.tx_history.is_open() {
         return Page::Transactions;
      }
      if self.approvals.is_open() {
         return Page::Approvals;
      }
      if self.settings.is_open() {
         return Page::Settings;
      }
      #[cfg(feature = "dev")]
      if self.dev.is_open() {
         return Page::Dev;
      }
      Page::Home
   }

   /// Ask the panel that owns `region` to move the focus onto its first control this frame.
   pub fn request_region_focus(&mut self, region: FocusRegion) {
      self.pending_region = Some(region);
      self.focus_region = region;
   }

   /// Take this frame's request for `region`, if that is the one a shortcut asked for.
   pub fn take_region_focus(&mut self, region: FocusRegion) -> bool {
      if self.pending_region != Some(region) {
         return false;
      }

      self.pending_region = None;
      true
   }

   /// Drop a request that no panel took this frame.
   pub fn clear_region_focus(&mut self) {
      self.pending_region = None;
   }

   /// The region the last region shortcut landed in.
   pub fn last_focus_region(&self) -> FocusRegion {
      self.focus_region
   }

   pub fn should_show_right_panel(&self) -> bool {
      self.uniswap.is_open()
   }
}

impl Default for GUI {
   fn default() -> Self {
      let icons = Arc::new(Icons::default());

      let theme_kind = if let Ok(kind) = load_theme_kind() {
         kind
      } else {
         ThemeKind::TokyoNight
      };

      let theme = Theme::new(theme_kind);

      GUI::new(icons, theme, Context::default())
   }
}

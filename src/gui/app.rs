use egui::*;
use zeus_eth::types::SUPPORTED_CHAINS;

use crate::assets::INTER_BOLD_18;
use crate::assets::icons::Icons;
use crate::core::{WalletInfo, ZeusCtx};
use crate::gui::SHARED_GUI;
use crate::gui::ambient::Ambient;
use crate::gui::tray::{self, Tray, TrayAction};
use crate::gui::ui::{GRACE_NOTICE, LockNotices, effective_idle_secs, record_input_activity};
use crate::server::run_server;
use crate::utils::TimeStamp;
use crate::utils::state::on_startup;
use eframe::{
   CreationContext,
   egui::{self, Frame},
};
use egui_elements::{ChipRole, Toast};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub struct ZeusApp {
   pub style_has_been_set: bool,
   pub ctx: ZeusCtx,
   /// Once true, the next close request is allowed to proceed (after delayed cleanup).
   allow_close: Arc<AtomicBool>,
   /// Prevents spawning multiple shutdown tasks while cleanup is in flight.
   ///
   /// Shared, because the tray's Quit item starts the same shutdown from its own
   /// thread, with no egui frame in between to observe a plain flag.
   shutdown_started: Arc<AtomicBool>,
   /// The tray icon and its action queue.
   ///
   /// `None` when the tray could not be created (no StatusNotifier host, for
   /// instance). Minimize-to-tray then stays unavailable rather than hiding a
   /// window that nothing could bring back.
   tray: Option<Tray>,
   /// True while the root window is hidden in the tray.
   hidden_to_tray: bool,
}

/// How often the running app flushes the agent audit ring to disk.
///
/// The ring used to reach the file only on a graceful shutdown, so a crash during the runaway loop it
/// exists to expose took every entry with it, denials included. A save writes only the rows the file
/// lacks, so a periodic flush costs the new entries rather than the whole log.
const AGENT_AUDIT_FLUSH: Duration = Duration::from_secs(30);

/// How long a failed listener start waits before it is tried again.
///
/// The reconciliation runs once a frame, so a bind that keeps failing would otherwise be retried — and
/// announced — a hundred times a second. A few seconds is long enough that a condition which clears on
/// its own (a descriptor freed, a socket released) is picked up promptly, and short enough that a person
/// who fixes the cause does not sit looking at a page that says nothing happened.
const AGENT_SERVER_RETRY: Duration = Duration::from_secs(5);

impl ZeusApp {
   pub fn new(cc: &CreationContext) -> Self {
      let time = std::time::Instant::now();
      let egui_ctx = cc.egui_ctx.clone();

      // setup_fonts(&egui_ctx);

      // Lazy load the icons
      let egui_ctx2 = cc.egui_ctx.clone();
      crate::runtime::rt().spawn_blocking(move || {
         SHARED_GUI.write(|shared_gui| {
            shared_gui.egui_ctx = egui_ctx2.clone();
         });

         let icons = match Icons::new(&egui_ctx2) {
            Ok(icons) => icons,
            Err(e) => {
               let title = "Fatal Error";
               let err = format!("Failed to load icons: {e}");
               Toast::new(title)
                  .description(err)
                  .tone(ChipRole::Error)
                  .persistent()
                  .show(&egui_ctx2);
               tracing::error!("Failed to load icons: {e}");
               return;
            }
         };

         let icons = Arc::new(icons);

         SHARED_GUI.write(|shared_gui| {
            shared_gui.icons = icons;
         });
      });

      let mut theme = SHARED_GUI.read(|shared_gui| shared_gui.theme.clone());
      let ctx = SHARED_GUI.read(|shared_gui| shared_gui.ctx.clone());

      theme.install(&egui_ctx);
      SHARED_GUI.write(|shared_gui| shared_gui.theme = theme.clone());

      tracing::info!(
         "ZeusApp loaded in {}ms",
         time.elapsed().as_millis()
      );

      let now = TimeStamp::now_as_millis().unwrap_or_default().timestamp();
      ctx.write(|ctx| {
         for chain in SUPPORTED_CHAINS {
            ctx.check_for_available_rpcs(now, chain, 0);
         }
      });

      let ctx_clone = ctx.clone();
      crate::runtime::rt().spawn(async move {
         loop {
            if ctx_clone.vault_unlocked() {
               tracing::info!("Vault unlocked, starting syncing");
               on_startup(ctx_clone).await;
               break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
         }
      });

      let ctx_clone = ctx.clone();
      crate::runtime::rt().spawn(async move {
         let _r = run_server(ctx_clone).await;
      });

      let ctx_autolock = ctx.clone();
      crate::runtime::rt().spawn(async move {
         autolock_watcher(ctx_autolock).await;
      });

      // Linux only, and best effort: the file manager's icon for this binary (`gio` + GVFS
      // metadata), which re-checks itself every launch so a moved folder heals, and the
      // application-menu entry, which is opt-in and therefore only re-applied when the user
      // has asked for it. See `utils::desktop_integration`.
      crate::runtime::rt().spawn_blocking(crate::utils::desktop_integration::install_file_icon);

      if ctx.read(|ctx| ctx.misc_config.desktop_integration()) {
         crate::runtime::rt()
            .spawn_blocking(crate::utils::desktop_integration::install_desktop_entry);
      }

      // Built here rather than in `main` so the icon can drive the root viewport;
      // eframe calls this from `resumed`, i.e. with the event loop already running.
      let tray = match Tray::build(cc.egui_ctx.clone()) {
         Ok(tray) => Some(tray),
         Err(e) => {
            tracing::warn!("System tray unavailable, minimize-to-tray is disabled: {e}");
            None
         }
      };

      Self {
         style_has_been_set: false,
         ctx,
         allow_close: Arc::new(AtomicBool::new(false)),
         shutdown_started: Arc::new(AtomicBool::new(false)),
         tray,
         hidden_to_tray: false,
      }
   }

   /// The `App::logic` hook: tray actions and the minimize-to-tray transition.
   ///
   /// eframe runs this once before every [`Self::ui`], and — crucially — also while the
   /// root window is hidden, provided something requested a repaint (the tray handlers
   /// always do). It must not paint.
   fn handle_tray(&mut self, egui_ctx: &egui::Context) {
      // Collect first: the borrow of `self.tray` must end before the actions below,
      // which need `&mut self`.
      let Some(actions) = self.tray.as_ref().map(Tray::drain) else {
         return;
      };

      for action in actions {
         match action {
            TrayAction::Toggle => self.toggle_window(egui_ctx),
            TrayAction::Lock => self.lock_wallet(egui_ctx),
            TrayAction::Quit => {
               begin_shutdown(
                  egui_ctx.clone(),
                  self.allow_close.clone(),
                  self.shutdown_started.clone(),
               );
               return;
            }
         }
      }

      // The OS minimize button hides the window to the tray. It cannot be
      // intercepted: winit 0.30 has no `minimizable`, and `EnableButtons` is
      // unimplemented on X11 (`ViewportCommand::EnableButtons` would only help on
      // Windows/macOS). So the window is minimized for the frame or two it takes
      // us to notice, then hidden.
      let minimized = egui_ctx.input(|i| i.viewport().minimized).unwrap_or(false);
      if minimized && !self.hidden_to_tray && self.minimize_to_tray_enabled() {
         // Hiding leaves the tray icon as the only way back, so it needs an icon the
         // desktop is actually drawing — one that built is not the same thing (see
         // `tray::host_available`). While that cannot be confirmed the minimize simply
         // stands, and the answer is refreshed for the next one: a session can start
         // Zeus before its tray host does.
         if tray::host_available() {
            self.hidden_to_tray = true;
            tray::hide_window(egui_ctx);
            tray::notify_hidden();
         } else {
            tray::refresh_host_availability();
         }
      }
   }

   /// Run the endpoint whenever the app runs and there is an agent for it to authenticate.
   ///
   /// The listener is not a switch and has no control: it opens as soon as one profile exists — an
   /// endpoint with nothing to authenticate accepts no one — and closes when the last one is
   /// deleted. A request that carries no valid token is refused either way.
   fn reconcile_agent_server(&mut self) {
      let has_profile = self.ctx.read(|ctx| !ctx.agent_profiles.profiles().is_empty());

      // A locked vault has no agent connections. The listener is left alone — it answers nobody
      // without a credential — but every credential it minted is dropped here, so a harness that
      // keeps calling is refused and the next call asks the owner for a new approval. Reconciled from
      // the frame because every path that locks (the tray, the idle timer, the Lock Now button, a
      // closing window) ends in this same state, and none of them has a handle to the listener.
      let locked = self.ctx.read(|ctx| ctx.locked || !ctx.vault_unlocked);

      if locked {
         SHARED_GUI.read(|gui| {
            if let Some(server) = gui.agent_server.as_ref() {
               server.end_agent_sessions();
            }
         });
      }

      let running = SHARED_GUI.read(|gui| gui.agent_server.is_some());

      // Claim the start under the guard, then do it on a worker: `logic` is the GUI thread, and
      // binding a listener writes the rendezvous card and opens a socket. The flag is what stops the
      // next frame from starting a second one while the first is still binding.
      // A failure is waited out rather than retried on the next pass: the reconciliation runs every
      // frame, and a bind that keeps failing would otherwise spawn a worker and say the same sentence
      // a hundred times a second for as long as the cause lasts.
      let start_now = has_profile
         && !running
         && SHARED_GUI.write(|gui| {
            if gui.agent_server.is_some() || gui.agent_server_starting {
               return false;
            }

            if let Some((at, _)) = &gui.agent_server_failure
               && at.elapsed() < AGENT_SERVER_RETRY
            {
               return false;
            }

            gui.agent_server_starting = true;
            true
         });

      if start_now {
         let ctx = self.ctx.clone();

         crate::runtime::rt().spawn_blocking(move || {
            let (mut candidate, mut failure) =
               match crate::gui::ui::settings::agents::server::start(&ctx) {
                  Ok(handle) => (Some(handle), None),
                  Err(error) => (None, Some(error)),
               };

            // A profile may have been deleted while the listener was being bound: an endpoint with
            // nobody to authenticate is what this bracket exists to avoid.
            let still_wanted = ctx.read(|ctx| !ctx.agent_profiles.profiles().is_empty());

            let orphaned = SHARED_GUI.write(|gui| {
               gui.agent_server_starting = false;
               gui.request_repaint();

               match (candidate.take(), failure.take()) {
                  (Some(handle), _) if still_wanted => {
                     let port = handle.port();
                     gui.agent_server = Some(handle);
                     gui.agent_server_failure = None;
                     gui.announce(format!("Agent server listening on port {port}."));
                     None
                  }
                  (Some(handle), _) => Some(handle),
                  (None, Some(error)) => {
                     let sentence = format!("Could not start the agent server: {error}");

                     // Said once per distinct failure: a retry that fails the same way is the same news,
                     // and a spoken sentence per attempt is the storm this latch exists to stop.
                     let unheard =
                        gui.agent_server_failure.as_ref().is_none_or(|(_, said)| *said != error);

                     gui.agent_server_failure = Some((Instant::now(), error));

                     if unheard {
                        gui.announce(sentence);
                     }

                     None
                  }
                  (None, None) => None,
               }
            });

            // Stopped out here, still on the worker: dropping the handle unlinks the card.
            drop(orphaned);
         });
      } else if !has_profile && running {
         let stopped = SHARED_GUI.write(|gui| {
            gui.announce("Agent server stopped.".to_owned());
            gui.request_repaint();

            gui.agent_server.take()
         });

         // The handle's drop aborts the accept loop and removes the card; a worker takes that off the
         // frame for the same reason the bind happens there.
         if let Some(stopped) = stopped {
            crate::runtime::rt().spawn_blocking(move || drop(stopped));
         }
      }
   }

   /// Persist the agent audit ring, at most once every [`AGENT_AUDIT_FLUSH`], when it has something new.
   ///
   /// An autonomous action's only trace is that ring, and it reached disk only on a graceful shutdown: a
   /// crash during the very loop it exists to expose left nothing behind. The flush is skipped while the
   /// vault is locked, and a failed write waits for the next interval rather than retrying tighter.
   ///
   /// The write itself runs on a blocking worker: it is a redb commit behind a process-wide save lock, and
   /// the same lock an agent's own save holds — on this thread it would stall the frame, and land exactly
   /// while an agent is busy. The claim on the interval is taken here, before the write is handed off, so a
   /// save that outlives its interval starts one more rather than one per frame.
   fn flush_agent_audit(&self) {
      if !self.ctx.vault_unlocked() || self.ctx.ensure_unlocked().is_err() {
         return;
      }

      let audit = self.ctx.agent_audit();
      if !audit.dirty() {
         return;
      }

      let due = SHARED_GUI.read(|gui| {
         gui.last_agent_audit_flush
            .is_none_or(|last| last.elapsed() >= AGENT_AUDIT_FLUSH)
      });

      if !due {
         return;
      }

      // Measured from the attempt, not the success: a store that refused once must not be retried on
      // every frame until the next interval.
      SHARED_GUI.write(|gui| gui.last_agent_audit_flush = Some(Instant::now()));

      let ctx = self.ctx.clone();

      crate::runtime::rt().spawn_blocking(move || {
         if let Err(e) = ctx.save_agent_audit() {
            tracing::error!("Failed to save the agent audit log: {:?}", e);
         }
      });
   }

   fn toggle_window(&mut self, egui_ctx: &egui::Context) {
      if self.hidden_to_tray {
         self.hidden_to_tray = false;
         tray::show_window(egui_ctx);
      } else {
         self.hidden_to_tray = true;
         tray::hide_window(egui_ctx);
         tray::notify_hidden();
      }
   }

   fn lock_wallet(&mut self, egui_ctx: &egui::Context) {
      let locked = SHARED_GUI.write(|gui| {
         let zeus_ctx = gui.ctx.clone();
         let locked = zeus_ctx.write(|ctx| {
            let lock = ctx.vault_unlocked && !ctx.locked;
            if lock {
               ctx.locked = true;
               tracing::info!("Wallet locked from the system tray");
            }
            lock
         });
         gui.request_repaint();
         locked
      });

      // Only when this call is what locked it: a wallet that was already locked gets
      // no second notification.
      if locked {
         tray::notify_locked();
      }

      egui_ctx.request_repaint();
   }

   /// The persisted "Minimize to Tray" preference.
   ///
   /// Read through the shared context rather than an app field because the setting
   /// can change on the settings page between two calls to this hook.
   fn minimize_to_tray_enabled(&self) -> bool {
      SHARED_GUI.read(|gui| {
         let configured = gui.ctx.read(|ctx| ctx.misc_config.minimize_to_tray());

         tray::minimize_hides_window(configured, gui.at_active)
      })
   }

   fn on_shutdown(&mut self, ctx: &egui::Context) {
      if !ctx.input(|i| i.viewport().close_requested()) {
         return;
      }

      // Final close after cleanup finished, do not cancel.
      if self.allow_close.load(Ordering::SeqCst) {
         return;
      }

      ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);

      begin_shutdown(
         ctx.clone(),
         self.allow_close.clone(),
         self.shutdown_started.clone(),
      );
   }
}

/// Save everything, erase the in-memory vault material, then let the close request through.
///
/// Shared by the title-bar close button and the tray's Quit item — the tray reaches it from
/// its own thread, possibly with the window hidden and no egui frame running, so it takes
/// the egui context instead of `&mut ZeusApp`.
fn begin_shutdown(
   egui_ctx: egui::Context,
   allow_close: Arc<AtomicBool>,
   shutdown_started: Arc<AtomicBool>,
) {
   if shutdown_started.swap(true, Ordering::SeqCst) {
      return;
   }

   crate::runtime::rt().spawn(async move {
      // Before anything is sealed: the Agents page holds its grant edits in a draft until the window
      // closes, and quitting with Settings open is a close nobody asked the page for. Every other store is
      // written below, so the one drawer whose writes wait for a close is flushed here, while the vault and
      // the profile key it needs are still open. The store write is in memory; the sealed file behind it
      // is saved on a blocking worker, so this holds the frame for the length of an insert.
      SHARED_GUI.write(|gui| gui.settings.flush_agents_at_shutdown());

      let zeus_ctx = SHARED_GUI.write(|gui| {
         gui.loading_window.open("Saving the vault...");
         gui.request_repaint();
         gui.ctx.clone()
      });

      let unlocked = zeus_ctx.read(|z| z.vault_unlocked);
      if unlocked {
         let ctx = zeus_ctx.clone();
         let _ = crate::runtime::rt()
            .spawn_blocking(move || {
               if let Err(e) = ctx.encrypt_and_save_vault(None, None) {
                  tracing::error!("Failed to save vault: {:?}", e);
               }

               ctx.balance_manager().remove_zero_balances();

               if let Err(e) = ctx.save_wallet_state() {
                  tracing::error!("Failed to save wallet state: {:?}", e);
               }

               ctx.save_client_manager();
               ctx.save_pool_manager();

               if let Err(e) = ctx.pool_manager().compact() {
                  tracing::error!("Failed to compact pool db: {:?}", e);
               }

               ctx.save_nft_db();
               ctx.save_currency_db();
               ctx.save_address_book();
               ctx.save_price_manager();

               if let Err(e) = ctx.save_agent_audit() {
                  tracing::error!("Failed to save the agent audit log: {:?}", e);
               }
            })
            .await;

         SHARED_GUI.write(|gui| {
            gui.loading_window.open("Compacting the Railgun database...");
            gui.request_repaint();
         });

         let dev_build = cfg!(feature = "dev");

         if !dev_build {
            for chain in SUPPORTED_CHAINS {
               let provider_res = zeus_ctx.get_railgun_provider(chain, false).await;
               if let Ok(provider) = provider_res {
                  if provider.is_syncing().await {
                     continue;
                  }

                  match provider.compact().await {
                     Ok(compacted) => match compacted {
                        true => tracing::info!("Compacted Railgun DB for chain {}", chain),
                        false => tracing::info!(
                           "Railgun DB for chain {} does not need compact",
                           chain
                        ),
                     },
                     Err(e) => tracing::error!(
                        "Error compacting Railgun DB for chain {}: {:?}",
                        chain,
                        e
                     ),
                  }

                  match provider.compact_events_snapshot().await {
                     Ok(true) => tracing::info!(
                        "Compacted Railgun events snapshot for chain {}",
                        chain
                     ),
                     Ok(false) => tracing::info!(
                        "Railgun events snapshot for chain {} does not need compact",
                        chain
                     ),
                     Err(e) => tracing::error!(
                        "Error compacting Railgun events snapshot for chain {}: {:?}",
                        chain,
                        e
                     ),
                  }
               }
            }
         }
      }

      SHARED_GUI.write(|gui| {
         gui.ctx.write_vault(|vault| vault.erase());
         gui.ctx.write(|ctx| {
            ctx.vault_unlocked = false;
            ctx.wallet_info_cache.clear();
            ctx.current_wallet = WalletInfo::default();
         });

         gui.account_panel.erase();
         gui.wallet_ui.erase(&egui_ctx);
         gui.unlock_vault_ui.erase();
         gui.recover_wallet_ui.erase();
         gui.lock_screen.erase();
         gui.settings.erase();

         gui.loading_window.reset();
         gui.request_repaint();
      });

      // Allow the next close_requested through, then re-request close.
      allow_close.store(true, Ordering::SeqCst);
      egui_ctx.send_viewport_cmd(egui::ViewportCommand::Close);
      egui_ctx.request_repaint();
      tracing::info!("Shutdown command sent");
   });
}

impl eframe::App for ZeusApp {
   fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
      egui::Rgba::TRANSPARENT.to_array()
   }

   /// Runs before every `ui`, and also while the root window is hidden — the state
   /// minimize-to-tray leaves it in. No painting is allowed here.
   fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
      self.handle_tray(ctx);
      self.reconcile_agent_server();
      self.flush_agent_audit();

      // A dapp prompt raised the window from a worker thread (`GUI::bring_to_front`).
      // It already queued the viewport commands; here we only clear the hidden-in-tray
      // flag, so the next tray click hides the window again rather than no-oping on a
      // window that is already visible. Runs after `handle_tray` on purpose: that keeps
      // the flag set for this frame's minimize check, so the raise is not mistaken for
      // a fresh minimize.
      if SHARED_GUI.read(|gui| gui.take_show_request()) {
         self.hidden_to_tray = false;
      }
   }

   fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
      #[cfg(feature = "dev")]
      let time = std::time::Instant::now();

      SHARED_GUI.write(|gui| {
         let zeus_ctx = gui.ctx.clone();

         // Before anything draws: the tree, if one is being built, exists for this pass
         // already, and every label below is focusable once the flag flips.
         gui.track_assistive_tech(ui);

         zeus_ctx.write(|ctx| {
            self.on_shutdown(ui.ctx());

            // Reset the auto-lock idle timer on real user input.
            if ctx.vault_unlocked && !ctx.locked {
               record_input_activity(ui.ctx(), ctx);
            }

            // Before a panel reacts to the same key, one layer owns the shortcuts: a page it
            // opens is the page this frame draws, and a region it asks for takes the focus from
            // the panel that owns it.
            crate::gui::ui::shortcuts::handle(gui, ctx, ui.ctx());

            #[cfg(feature = "dev")]
            gui.theme.install(ui.ctx());

            // This is needed for Windows
            if !self.style_has_been_set {
               let style = gui.theme.style();
               ui.set_global_style(style);
               self.style_has_been_set = true;
            }

            let bg = gui.theme.colors.bg;
            let main_frame = Frame::new().fill(bg);

            let left_frame_bg = match ctx.vault_unlocked {
               true => gui.theme.frame1.fill,
               false => bg,
            };

            let left_frame = Frame::new().fill(left_frame_bg);

            // Left panel first so it owns the full window height. Account panel + nav
            // then sit at the top-left; the top panel is only the message bar.
            egui::Panel::left("left_panel")
               .min_size(260.0)
               .max_size(260.0)
               .resizable(false)
               .frame(left_frame)
               .show_separator_line(false)
               .show(ui, |ui| {
                  if ctx.vault_unlocked && !ctx.locked {
                     gui.show_left_panel(ctx, ui);
                  }
               });

            // The Railgun form gets the empty reserve back: see `top_panel::reserve`.
            egui::Panel::top("top_panel")
               .min_size(crate::gui::ui::panels::top_panel::RESERVE)
               .resizable(false)
               .show_separator_line(false)
               .frame(main_frame)
               .show(ui, |ui| {
                  if ctx.vault_unlocked && !ctx.locked {
                     gui.show_top_panel(ctx, ui);
                  }
               });

            // Paint the Ui that belongs to the central panel
            egui::CentralPanel::default().frame(main_frame).show(ui, |ui| {
               gui.show_central_panel(ctx, ui);
            });

            // App-wide ambient particles, after the panels. They paint on a layer above every
            // window, so the Settings window drawn below them is covered like every other surface.
            Ambient::show(ui, &gui.appearance_settings);

            let icons = gui.icons.clone();
            let theme = &gui.theme;
            gui.settings.show(
               ctx,
               icons,
               theme,
               &mut gui.appearance_settings,
               &mut gui.keymap,
               &mut gui.agent_server,
               ui,
            );

            // A page's save or reset raises its words here; the announcer below draws them in
            // the same frame, and no page can reach the channel itself while the frame holds
            // `SHARED_GUI`.
            if let Some(text) = gui.settings.take_notice() {
               gui.announce(text);
            }

            // The General page's button asks for the shortcut sheet, which the next pass draws over
            // the window it was opened from.
            if gui.settings.take_shortcuts_request() {
               gui.shortcut_sheet.open();
            }

            // The Activity view's link asks for the history page. The window is drawn over the pages
            // and cannot move them, so the frame closes it and opens what it linked to; the pass
            // after this one draws it.
            if let Some(page) = gui.settings.take_page() {
               gui.settings.close(ctx);
               crate::gui::ui::panels::left_panel::open_page(gui, ctx, page);
            }

            // The app's single announcement channel, after every panel has had its
            // chance to change state this frame.
            gui.show_announcer(ui);

            // A held attempt-cap notice closes Zeus here, after the panels drew its window:
            // the OK that closes it has already run in this pass.
            gui.finish_lockout_notice();

            #[cfg(feature = "dev")]
            gui.fps_metrics.update(time.elapsed().as_secs_f64() * 1000.0);
         });
      });
   }
}

/// Auto-lock watcher: a slow tick that locks the UI once the idle time
/// exceeds the configured timeout.
///
/// Lives off the frame path because egui
/// only repaints on demand, so an idle window would otherwise never check.
/// While an assistive technology is attached the timeout is longer, and the
/// approach of the lock is announced: a window that nothing draws produces no
/// frame either, so the warning queued here also wakes the pass that speaks it.
async fn autolock_watcher(ctx: ZeusCtx) {
   let mut notices = LockNotices::default();
   let mut extended_notice_given = false;

   loop {
      tokio::time::sleep(Duration::from_secs(1)).await;

      // Read before the context is taken. The frame path holds `SHARED_GUI` and takes `ctx`
      // inside it, so waiting for `SHARED_GUI` while holding `ctx` would deadlock, and the
      // two guards are never nested here.
      let at_active = SHARED_GUI.read(|gui| gui.at_active);

      let mut locked_now = false;
      let mut announcement = None;

      ctx.write(|ctx| {
         if !ctx.vault_unlocked || ctx.locked {
            return;
         }

         let configured_secs = ctx.security.autolock.idle_secs();
         let Some(effective_secs) = effective_idle_secs(configured_secs, at_active) else {
            return;
         };

         let now = TimeStamp::now_as_millis().unwrap_or_default().timestamp();
         let idle_ms = now.saturating_sub(ctx.last_activity_ms);

         if idle_ms >= effective_secs * 1000 {
            ctx.locked = true;
            locked_now = true;
            return;
         }

         let extended =
            !extended_notice_given && configured_secs.is_some_and(|secs| effective_secs > secs);
         if extended {
            extended_notice_given = true;
         }

         let remaining_secs = (effective_secs * 1000 - idle_ms) / 1000;
         let warning = notices.next_notice(remaining_secs, effective_secs);

         announcement = match (extended, warning) {
            (true, Some(warning)) => Some(format!("{GRACE_NOTICE} {warning}")),
            (true, None) => Some(GRACE_NOTICE.to_string()),
            (false, warning) => warning.map(String::from),
         };
      });

      if locked_now {
         tracing::info!("Auto-lock: idle timeout reached, locking the UI");
      }

      if locked_now || announcement.is_some() {
         SHARED_GUI.write(|gui| {
            if let Some(announcement) = announcement {
               gui.announce(announcement);
            }
            gui.request_repaint();
         });
      }
   }
}

pub fn setup_fonts(ctx: &egui::Context) {
   let mut fonts = FontDefinitions::default();

   let inter_bold = FontData::from_static(INTER_BOLD_18);
   fonts.font_data.insert("inter_bold".to_owned(), Arc::new(inter_bold));

   let mut newfam = std::collections::BTreeMap::new();
   newfam.insert(
      FontFamily::Name("inter_bold".into()),
      vec!["inter_bold".to_owned()],
   );
   fonts.families.append(&mut newfam);

   ctx.set_fonts(fonts);
}

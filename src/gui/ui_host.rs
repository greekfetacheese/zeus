//! The GUI's implementation of [`crate::core::ui::UiHost`].
//!
//! Every method is one `SHARED_GUI` write around the same window calls the
//! pipelines used to make themselves. The composite shape is deliberate: the
//! busy-check, the `open` and the `claim` cannot be split without reopening the
//! race that lets a second prompt replace the one the user is reading.

use crate::core::tx::TransactionRich;
use crate::core::tx::notification::NotificationType;
use crate::core::ui::{
   ConfirmRequest, LoadingId, PromptOpen, SignRequest, TxConfirmAnswer, TxConfirmRequest, UiHost,
};
use crate::gui::SHARED_GUI;
use crate::gui::ui::common::windows::authorising_prompt_busy;

pub struct GuiHost;

impl UiHost for GuiHost {
   fn request_repaint(&self) {
      SHARED_GUI.request_repaint();
   }

   fn open_loading(&self, msg: &str) -> LoadingId {
      SHARED_GUI.write(|gui| LoadingId::new(gui.loading_window.open(msg)))
   }

   fn reset_loading(&self) {
      SHARED_GUI.write(|gui| gui.loading_window.reset());
   }

   fn close_loading(&self, id: LoadingId) {
      SHARED_GUI.write(|gui| {
         gui.loading_window.close(id.get());
         // The message that shows in its place is a change the frame has not drawn yet, and the flow
         // that got here may be the last thing to wake the app. The reset this replaces never asked
         // for a repaint because nothing new appeared when it cleared the window; revealing does.
         gui.request_repaint();
      });
   }

   fn open_tx_confirm(&self, req: TxConfirmRequest) -> PromptOpen {
      SHARED_GUI.write(|gui| {
         if authorising_prompt_busy(gui) {
            return PromptOpen::Busy;
         }

         gui.tx_confirmation_window.open(
            req.ctx,
            req.source_is_zeus,
            req.dapp,
            req.chain,
            req.analysis,
            req.priority_fee,
            req.tiers,
            req.mev_protect,
            req.sponsored,
            req.recipient_name,
         );

         // `open` refuses a window that is already busy, so the claim lands after it.
         // Both happen under this one lock, so the window reads busy to another flow
         // the moment this returns: a second send cannot slip in before the prompt is drawn.
         gui.tx_confirmation_window.claim();

         // The loading window deliberately outlives this call. `open` above only spawns the
         // task that prepares the clear-signed display — a lookup that can go out to Sourcify —
         // and the window becomes visible from that task, so dismissing the spinner here would
         // leave the screen empty for as long as that request takes. `TxConfirmationWindow`
         // dismisses it in the same write that sets `open`.
         gui.bring_to_front();
         PromptOpen::Opened
      })
   }

   fn take_tx_confirm(&self) -> Option<TxConfirmAnswer> {
      SHARED_GUI.write(|gui| gui.tx_confirmation_window.take_answer())
   }

   fn release_tx_confirm(&self) {
      SHARED_GUI.write(|gui| gui.tx_confirmation_window.release());
   }

   fn dismiss_tx_confirm(&self) {
      SHARED_GUI.write(|gui| {
         gui.tx_confirmation_window.dismiss();
         gui.request_repaint();
      });
   }

   fn open_sign(&self, req: SignRequest) -> PromptOpen {
      SHARED_GUI.write(|gui| {
         if authorising_prompt_busy(gui) {
            return PromptOpen::Busy;
         }

         gui.loading_window.reset();
         gui.sign_msg_window.open(req.dapp, req.chain_id, req.msg_type, req.signer);
         gui.sign_msg_window.claim();
         gui.bring_to_front();
         PromptOpen::Opened
      })
   }

   fn take_sign(&self) -> Option<bool> {
      SHARED_GUI.write(|gui| gui.sign_msg_window.take_answer())
   }

   fn release_sign(&self) {
      SHARED_GUI.write(|gui| gui.sign_msg_window.release());
   }

   fn open_confirm(&self, req: ConfirmRequest) -> PromptOpen {
      SHARED_GUI.write(|gui| {
         if authorising_prompt_busy(gui) {
            return PromptOpen::Busy;
         }

         let opened = if req.from_dapp {
            gui.confirm_window.open_from_dapp(req.title)
         } else {
            gui.confirm_window.open(req.title)
         };

         if !opened {
            return PromptOpen::Busy;
         }

         if let Some(subject) = req.subject {
            gui.confirm_window.set_subject(subject.value);
         }

         if let Some(msg2) = req.msg2 {
            gui.confirm_window.set_msg2(msg2);
         }

         // Raised from a worker, so the window can be behind the harness the person is typing in — and
         // hidden in the tray besides. The other two authorising prompts raise the window for the same
         // reason; this one used to be the only one that could appear without it.
         gui.bring_to_front();
         PromptOpen::Opened
      })
   }

   fn take_confirm(&self) -> Option<bool> {
      SHARED_GUI.write(|gui| gui.confirm_window.take_answer())
   }

   fn release_confirm(&self) {
      SHARED_GUI.write(|gui| gui.confirm_window.release());
   }

   fn dismiss_confirm(&self) {
      SHARED_GUI.write(|gui| {
         gui.confirm_window.close();
         gui.request_repaint();
      });
   }

   fn notify_pending(&self, title: &str, kind: NotificationType) {
      SHARED_GUI.write(|gui| {
         gui.notification.open_with_spinner(title.to_string(), kind);
         gui.request_repaint();
      });
   }

   fn dismiss_pending(&self) {
      SHARED_GUI.write(|gui| {
         gui.notification.reset();
         gui.request_repaint();
      });
   }

   fn notify_mined(
      &self,
      title: &str,
      kind: NotificationType,
      tx: TransactionRich,
      now_ms: u64,
      finish_ms: u64,
   ) {
      SHARED_GUI.write(|gui| {
         gui.notification.open_with_progress_bar(
            now_ms,
            finish_ms,
            title.to_string(),
            kind,
            Some(tx),
         );
         gui.request_repaint();
      });
   }

   fn announce(&self, message: &str) {
      // Queued, not written to the frame's slot: this is called from an agent's own task, and two
      // actions can finish between two frames. The queue wakes the window for each sentence it adds.
      SHARED_GUI.write(|gui| gui.announce_from_host(message));
   }

   fn set_bundler_url(&self, url: String) {
      SHARED_GUI.write(|gui| {
         gui.shield_ui.set_bundler_url(url);
         gui.request_repaint();
      });
   }

   fn lockout_and_shutdown(&self, msg: &str) {
      SHARED_GUI.write(|gui| {
         gui.open_msg_window(msg);
         gui.announce(msg);

         // Closing the viewport in this same frame is what leaves a reader nothing to speak:
         // the tree that carries the message is built after the frame that opens the window,
         // so the notice is never shown while it could be heard. A sighted user has always had
         // the immediate close and keeps it; an attached assistive technology holds the notice
         // until its OK closes it, and the frame path (`GUI::finish_lockout_notice`) shuts
         // down then.
         if gui.at_active {
            gui.lockout_notice_held = true;
            gui.request_repaint();
         } else {
            gui.shutdown();
         }
      });
   }
}

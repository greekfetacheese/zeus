//! Settings → Agents: the endpoint, the profiles that may reach it, and what each of them may do.
//!
//! The page is a list of agents, not a dump of switches. One line per credential says the two things a
//! user needs before anything else — whether it may connect, and how much of the wallet it holds — and
//! one control opens that agent into four tabs: what it is, what it may do on each wallet, what it may
//! do to the app's settings, and what it has done.
//!
//! The wallet grants are the one place a table is the right shape: a user compares wallets against each
//! other, so they are the rows of one grid rather than a stack of cards, and the switches for one wallet
//! are a dialog rather than a section that grows the page.

mod activity;
mod connect;
mod grants;
mod profile_editor;
pub mod server;
mod wallet_grants;

use crate::core::agent::{AgentProfile, AgentProfileId, generate_token};
use crate::core::{ZeusContext, ZeusCtx};
use crate::gui::Page;
use crate::gui::ui::common::{q_mark, section_heading};
use crate::utils::TimeStamp;
use activity::Activity;
use egui::{Align, FontId, Id, Order, RichText, Sense, Ui, vec2};
use egui_elements::layout::CrossAlign;
use egui_elements::{
   Button, Checkbox, Flex, Indicator, IndicatorState, Item, Label, Modal, SecureTextEdit, Slider,
   Tabs, Theme,
};
use profile_editor::ProfileEditor;
use wallet_grants::WalletGrants;
use zeus_mcp::ServerHandle;

/// The height of a button on this page.
///
/// One number, so every button agrees about how tall it is: the page is a column of rows a user reads
/// down, and a row whose controls disagree about their height reads as a layout accident rather than as
/// a set. The fields and the tab bar are taller on purpose, and say so where they are drawn.
const CONTROL: f32 = 30.0;

/// The height of a text field: a button's height, less the inset the field's own frame adds.
///
/// A field drawn at `CONTROL` sits its text on the same line as a button's label and still stands
/// taller, so a row holding both reads top-heavy — the Rename button riding low beside the name it is
/// renaming.
const FIELD: f32 = CONTROL + 8.0;

/// The height of the agent's bar of screens: one step up from a button, because a tab is a plate.
const TAB: f32 = CONTROL + 10.0;

/// The height of one row of agents: the button it holds, plus the air the frame paints around it.
///
/// The rows used to size themselves, so each was as tall as its own words happened to be and the list
/// read as a stack of cards rather than as one column.
const ROW: f32 = CONTROL + 14.0;

/// The delete dialog's width: wide enough for the sentence that says what a delete costs to stay on
/// one line, and no wider.
const DELETE_DIALOG_WIDTH: f32 = 460.0;

/// The rail's own width: wide enough that a percentage can be aimed at, and the same on both rows.
const RAIL_WIDTH: f32 = 220.0;

/// The width of the name cell beside a rail, so both rails start at the same x.
const RAIL_LABEL_WIDTH: f32 = 160.0;

const AGENT_FRAME_WIDTH: f32 = 600.0;

/// Which of an agent's four screens is in front.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Tab {
   /// What the agent is: its name, the stable bridge command, and the legacy HTTP token after a
   /// rotation.
   #[default]
   Profile,
   /// What it may do on each wallet.
   Wallets,
   /// What it may read or write in the app's own settings.
   Settings,
   /// What it has done.
   Activity,
}

impl Tab {
   /// Every screen, in the order the tab bar offers them.
   const ALL: [Self; 4] = [Self::Profile, Self::Wallets, Self::Settings, Self::Activity];

   /// The name on the tab and the heading of the screen behind it, so the two cannot disagree.
   fn name(self) -> &'static str {
      match self {
         Self::Profile => "Profile",
         Self::Wallets => "Wallets",
         Self::Settings => "Settings",
         Self::Activity => "Activity",
      }
   }

   /// The index the strip holds, which is the order [`Self::ALL`] names.
   fn index(self) -> usize {
      Self::ALL.iter().position(|tab| *tab == self).unwrap_or_default()
   }

   /// The screen at `index`, or the first one for an index that outlived its strip.
   fn at(index: usize) -> Self {
      Self::ALL.get(index).copied().unwrap_or_default()
   }
}

/// The Agents page.
#[derive(Default)]
pub struct AgentsUi {
   /// The agent whose screens are open, if any.
   selected: Option<AgentProfileId>,
   /// The screen of the open agent that is in front.
   tab: Tab,
   /// The open agent as this page has it.
   ///
   /// Every switch writes here rather than straight to the store, so dragging a rail is one edit and
   /// not one store write — and one sealed-file save — per frame. The store is written once, by
   /// [`Self::store`], when the window closes.
   draft: Option<AgentProfile>,
   /// Whether `draft` holds an edit the store has not seen.
   edited: bool,
   /// The one visible token a rotation minted, with the profile it belongs to. It is never stored:
   /// the profile holds its hash, and this field is the only copy that exists. The bridge does not use
   /// it; it is shown only for a harness that still speaks the legacy HTTP transport.
   token: Option<(AgentProfileId, String)>,
   /// The profile whose bridge credentials this page has already refreshed into the session card.
   bridge_refreshed: Option<AgentProfileId>,
   /// What the Rename field holds, and whose name it is editing.
   rename: String,
   rename_for: Option<AgentProfileId>,
   /// The profile a delete is waiting on a second press for.
   confirm_delete: Option<AgentProfileId>,
   editor: ProfileEditor,
   grants: WalletGrants,
   activity: Activity,
   /// The page a row of the Activity view asked for, drained by the app that can move pages.
   page: Option<Page>,
   /// The words this page asked the app to say.
   notice: Option<String>,
}

impl AgentsUi {
   pub fn new() -> Self {
      Self::default()
   }

   /// The words this page raised, drained by the window after it has drawn.
   pub fn take_notice(&mut self) -> Option<String> {
      self.notice.take()
   }

   /// The page an Activity row asked for, drained by the app that can move pages.
   pub fn take_page(&mut self) -> Option<Page> {
      self.page.take()
   }

   /// Called when the window closes: the open agent's edits are written once, and a credential that
   /// was shown once is not kept on screen.
   pub fn close(&mut self, ctx: &mut ZeusContext, handle: &ZeusCtx) {
      self.flush(ctx, handle);

      self.token = None;
      self.bridge_refreshed = None;
      self.confirm_delete = None;
      self.editor.reset();
      self.grants.close();
      self.page = None;
      self.notice = None;
   }

   /// Draw the page: the endpoint's light, the list of agents, and the one agent that is open.
   pub fn show(
      &mut self,
      ctx: &mut ZeusContext,
      handle: &ZeusCtx,
      server: &mut Option<ServerHandle>,
      theme: &Theme,
      ui: &mut Ui,
   ) {
      ui.spacing_mut().item_spacing = vec2(theme.spacing.xs, theme.spacing.sm);
      ui.add_space(10.0);

      self.status(ctx, handle, server, theme, ui);

      ui.add_space(theme.spacing.md);

      self.agents(ctx, handle, theme, ui);

      // The delete question is the page's overlay, drawn over the list it was asked from and not
      // between its rows. It is beside the agent's own screens rather than inside one, so a dialog
      // stays up when the agent it names is the one whose screens are open behind it.
      self.delete_dialog(ctx, handle, theme, ui);

      let Some(id) = self.selected.clone() else {
         return;
      };

      // The page edits its own copy of the profile, re-seeded whenever the open agent changes.
      if self.draft.as_ref().is_none_or(|draft| draft.id != id) {
         self.draft = ctx.agent_profiles.profile(&id);
         self.edited = false;
      }

      let Some(mut profile) = self.draft.take() else {
         // The profile went away under the selection (a delete, an import): the page drops it.
         self.selected = None;
         return;
      };

      ui.add_space(theme.spacing.md);
      ui.separator();
      ui.add_space(theme.spacing.md);

      // The agent's own screens open here, under the name of the agent they belong to.
      self.tabs(&profile, theme, ui);

      // Under the tabs rather than inside one screen: an edit made on any of the four is pending until
      // the window closes, so the sentence belongs to the agent rather than to the tab it was typed on.
      self.unsaved(theme, ui);

      ui.add_space(theme.spacing.md);

      let edited = match self.tab {
         Tab::Profile => self.profile_tab(ctx, handle, &mut profile, server, theme, ui),
         Tab::Wallets => self.wallets_tab(ctx, &mut profile, theme, ui),
         Tab::Settings => self.settings_tab(&mut profile, theme, ui),
         Tab::Activity => {
            self.activity_tab(ctx, &profile, theme, ui);
            false
         }
      };

      self.edited |= edited;

      // A delete takes the profile away under this pass; anything else hands the edits to the close.
      if self.selected.as_ref() == Some(&profile.id) {
         self.draft = Some(profile);
      }
   }

   /// The endpoint's state as one light, and the one brake the page offers.
   ///
   /// There is no Start/Stop control: the listener is up while Zeus runs and there is an agent to
   /// authenticate, so its state is something to read. What can still be done is take every credential
   /// away at once, which is the same guarantee in one press.
   fn status(
      &mut self,
      ctx: &mut ZeusContext,
      handle: &ZeusCtx,
      server: &Option<ServerHandle>,
      theme: &Theme,
      ui: &mut Ui,
   ) {
      // One row: the light, the sentence that says in words what the light says in colour, and the
      // brake pushed to the far edge. The row is a flex row so the three sit on one centre line —
      // the light is 12 points, the sentence's line is taller, and a plain horizontal row would line
      // their tops up instead.
      Flex::row(ui.auto_id_with("agent_server_status"))
         .gap(theme.spacing.sm)
         .align_items(CrossAlign::Center)
         .show(ui, |flex| {
            let (state, sentence) = match server::running(server) {
               Some(port) => (
                  IndicatorState::On,
                  format!("Listening on 127.0.0.1:{port}/mcp"),
               ),
               None => (
                  IndicatorState::Off,
                  "Starts by itself as soon as one agent exists".to_owned(),
               ),
            };

            flex.item(Item::new(), |ui| {
               // The light carries the state; the sentence beside it says the same thing in words,
               // because a colour alone is nothing to a reader and not much to anyone else either.
               ui.add(Indicator::new(state).size(12.0).label(format!("Agent server: {sentence}")));
            });

            let text = RichText::new(sentence).size(theme.typography.normal);
            let label = Label::text(text).wrap();

            flex.item(
               Item::grow(1.0).align_content(CrossAlign::Start),
               |ui| {
                  ui.add(label);
               },
            );

            if ctx.agent_profiles.enabled_profiles().is_empty() {
               return;
            }

            flex.item(Item::new(), |ui| {
               let stop =
                  Button::new(RichText::new("Stop all agents").size(theme.typography.normal))
                     .min_size(vec2(170.0, CONTROL))
                     .label_align(Align::Center);

               if ui.add(stop).clicked() {
                  self.notice = Some(server::disconnect_all(ctx, handle));
               }
            });
         });
   }

   /// Every credential as one line, and the one control that opens it.
   fn agents(&mut self, ctx: &mut ZeusContext, handle: &ZeusCtx, theme: &Theme, ui: &mut Ui) {
      section_heading(ui, theme.typography.large, "Agents");

      let profiles = ctx.agent_profiles.profiles();

      if profiles.is_empty() {
         let text = "No agent may connect yet. Create one, grant it something, then paste its token \
            into the harness that will use it.";
         let label = Label::text(RichText::new(text).size(theme.typography.normal)).wrap();
         ui.add(label);
      }

      for profile in &profiles {
         // The row says what the page under it holds: while an agent is open, that is its draft.
         let (label, summary) = match &self.draft {
            Some(draft) if draft.id == profile.id => (draft.label.clone(), grants::summary(draft)),
            _ => (profile.label.clone(), grants::summary(profile)),
         };

         let frame = theme.frame1;
         let row_width = AGENT_FRAME_WIDTH - frame.inner_margin.sum().x;

         // One row per agent, all of one height and all laid out the same way: the switch that says
         // whether the agent may connect, the sentence that says how much it holds, and the one control
         // that opens it — on one centre line, with the control against the far edge.
         frame.show(ui, |ui| {
            ui.set_width(row_width);
            // One height for every row: a list whose rows are as tall as their own words reads as a
            // stack of cards, and the control on the right sits at a different y on each of them.
            ui.set_min_height(ROW);

            Flex::row(ui.auto_id_with(("agent_row", &profile.id)))
               .gap(theme.spacing.sm)
               .align_items(CrossAlign::Center)
               .show(ui, |flex| {
                  let mut enabled = profile.enabled;

                  // The name rides on the switch, so the row's first control says which agent it is
                  // for. It keeps its own width rather than growing: a switch that spans the row puts
                  // its box in the middle of the frame and its name nowhere near the others'.
                  flex.item(Item::new(), |ui| {
                     let toggle = ui.add(Checkbox::new(
                        &mut enabled,
                        RichText::new(&label).size(theme.typography.normal),
                     ));

                     let off =
                        "Off means every request that carries this agent's token is refused.";

                     ui.ctx().accesskit_node_builder(toggle.id, |node| {
                        node.set_label(format!("{label} may connect"));
                        node.set_description(off);
                     });

                     if toggle.changed() {
                        // The kill switch is not a grant: it takes effect now, so the server refuses
                        // the next request. Whatever the page still holds is written first, so the two
                        // cannot disagree.
                        self.flush(ctx, handle);
                        ctx.agent_profiles.set_enabled(&profile.id, enabled);
                        // A profile switched back on needs a bridge token in the card before its
                        // Connect panel is copied; the next profile draw refreshes it.
                        self.bridge_refreshed = None;
                        // The kill switch is the credential's own flag rather than a draft, so it is
                        // written now, the way a rotation is: a switch that only lives in memory is
                        // released by the next launch.
                        persist_profiles(handle);

                        self.notice = Some(match enabled {
                           true => format!("{label} may connect again."),
                           false => format!("{label} may no longer connect."),
                        });
                     }
                  });

                  // What the agent holds is the second column of every row, so a reader scanning the
                  // list compares the same thing on each line instead of hunting for it.
                  let text = RichText::new(&summary).size(theme.typography.small);
                  let label = Label::text(text).wrap();

                  flex.item(
                     Item::grow(1.0).align_content(CrossAlign::Start),
                     |ui| {
                        ui.add(label);
                     },
                  );

                  flex.item(Item::new(), |ui| {
                     let selected = self.selected == Some(profile.id.clone());
                     let name = if selected { "Close" } else { "Open" };

                     let open = Button::new(RichText::new(name).size(theme.typography.normal))
                        .min_size(vec2(96.0, CONTROL))
                        .label_align(Align::Center);

                     if ui.add(open).clicked() {
                        self.select(ctx, handle, profile, selected);
                     }
                  });
               });
         });
      }

      ui.add_space(theme.spacing.xs);

      let create = Button::new(RichText::new("New agent").size(theme.typography.normal))
         .min_size(vec2(160.0, CONTROL))
         .label_align(Align::Center);

      if ui.add(create).clicked() {
         self.create(ctx, handle);
      }
   }

   /// The sentence that explains why a switch here has not taken effect yet.
   ///
   /// Every control on these four screens writes this page's draft, and the draft reaches the store —
   /// and the sealed file behind it — once, when the window closes. A user who grants something and then
   /// calls the agent from their harness would otherwise be told it may not act, with nothing on screen
   /// saying why; so the page says it, for as long as there is something to apply.
   fn unsaved(&self, theme: &Theme, ui: &mut Ui) {
      if !self.edited {
         return;
      }

      let text = "Close this window to apply these changes.";

      Flex::row(ui.auto_id_with("agent_unsaved"))
         .gap(theme.spacing.sm)
         .align_items(CrossAlign::Center)
         .show(ui, |flex| {
            flex.item(Item::new(), |ui| {
               // The light is the warning one: nothing is wrong, but nothing here is in force either.
               ui.add(
                  Indicator::new(IndicatorState::Connecting).size(12.0).label("Unsaved changes"),
               );
            });

            flex.item(
               Item::grow(1.0).align_content(CrossAlign::Start),
               |ui| {
                  let label = Label::text(RichText::new(text).size(theme.typography.normal)).wrap();

                  ui.add(label);
               },
            );
         });

      ui.add_space(theme.spacing.xs);
   }

   /// The agent's four screens as one segmented bar, under the agent's own name.
   fn tabs(&mut self, profile: &AgentProfile, theme: &Theme, ui: &mut Ui) {
      section_heading(ui, theme.typography.large, profile.label.clone());

      let mut index = self.tab.index();

      // Fixed widths rather than content-sized plates: the four words have four different lengths,
      // and a bar that resizes itself as the selection moves is a bar that jumps under the pointer.
      Tabs::new(
         ("agent_screens", &profile.id),
         &mut index,
         Tab::ALL.map(Tab::name),
      )
      .fill_width(false)
      .text_size(theme.typography.normal)
      .height(TAB)
      .gap(theme.spacing.xs)
      .show(ui);

      self.tab = Tab::at(index);
   }
   /// What the agent is: its name, the stable bridge command, and — after a rotation — the legacy
   /// HTTP token.
   fn profile_tab(
      &mut self,
      ctx: &mut ZeusContext,
      handle: &ZeusCtx,
      profile: &mut AgentProfile,
      server: &mut Option<ServerHandle>,
      theme: &Theme,
      ui: &mut Ui,
   ) -> bool {
      let renamed = self.identity(profile, theme, ui);

      ui.add_space(theme.spacing.md);

      // The bridge command is stable and carries no secret, so the panel is available for every
      // selected profile, not only in the frame after a token was minted. Refreshing once per profile
      // visit adds a new profile's per-run token to the card and keeps existing ones unchanged.
      if self.bridge_refreshed.as_ref() != Some(&profile.id) {
         if let Some(server) = server.as_ref() {
            // The page holds the context write lock, so the refresh goes to a blocking thread: card
            // writing is disk I/O and must never run on the frame. The task gets only the profiles and
            // a context-free handle; a failure is announced from the worker.
            let profiles = ctx.agent_profiles.profiles();
            let sessions = server.bridge_sessions();

            crate::runtime::rt().spawn_blocking(move || {
               if let Err(error) = sessions.refresh(&profiles) {
                  tracing::warn!("Could not prepare the bridge session: {error}");
                  crate::core::ui::announce(&format!(
                     "Could not prepare the bridge session: {error}"
                  ));
               }
            });
         }

         self.bridge_refreshed = Some(profile.id.clone());
      }

      let running = server::running(server).is_some();
      let outcome = connect::show(ui, theme, profile.id.as_str(), running);

      if let Some(sentence) = outcome.notice {
         self.notice = Some(sentence);
      }

      ui.add_space(theme.spacing.sm);
      self.token_actions(ctx, handle, profile, theme, ui);

      // The bridge does not use this token. It is drawn only after a rotation, for a harness that
      // still speaks the legacy HTTP transport, and Done dismisses the one copy.
      if let Some((token_for, token)) = self.token.clone()
         && token_for == profile.id
      {
         ui.add_space(theme.spacing.md);

         let text = "Legacy HTTP token (only for a harness that still uses the HTTP URL). The bridge \
                     command above does not need it.";
         ui.add(Label::text(RichText::new(text).size(theme.typography.normal)).wrap());
         ui.add_space(theme.spacing.xs);
         ui.add(Label::text(RichText::new(token).monospace().size(theme.typography.normal)).wrap());
         ui.add_space(theme.spacing.xs);

         let done = Button::new(RichText::new("Done").size(theme.typography.normal))
            .min_size(vec2(90.0, CONTROL))
            .label_align(Align::Center);

         if ui.add(done).clicked() {
            self.token = None;
         }
      }

      renamed
   }

   /// The Wallets screen: the order the agent acts in, then one row per wallet.
   fn wallets_tab(
      &mut self,
      ctx: &ZeusContext,
      profile: &mut AgentProfile,
      theme: &Theme,
      ui: &mut Ui,
   ) -> bool {
      let mut changed = self.editor.mode_and_limits(profile, theme, ui).changed;

      ui.add_space(theme.spacing.md);

      let wallets = ctx.wallet_info_cache.ordered_vec.clone();

      let edited = self.grants.show(profile, &wallets, theme, ui);

      changed |= edited.changed;

      if let Some(sentence) = edited.notice {
         self.notice = Some(sentence);
      }

      changed
   }

   /// The Settings screen: one switch per screen and verb, grouped by screen.
   fn settings_tab(&mut self, profile: &mut AgentProfile, theme: &Theme, ui: &mut Ui) -> bool {
      let edited = self.editor.screens(profile, theme, ui);

      if let Some(sentence) = edited.notice {
         self.notice = Some(sentence);
      }

      edited.changed
   }

   fn activity_tab(
      &mut self,
      ctx: &ZeusContext,
      profile: &AgentProfile,
      theme: &Theme,
      ui: &mut Ui,
   ) {
      if let Some(page) = self.activity.show(ctx, profile, theme, ui) {
         self.page = Some(page);
      }
   }

   /// Open or close one agent, and drop what belonged to the one that was open.
   ///
   /// What the agent that was open changed is written before another one takes its place: a screen
   /// that is closed is a session that is over.
   fn select(
      &mut self,
      ctx: &mut ZeusContext,
      handle: &ZeusCtx,
      profile: &AgentProfile,
      selected: bool,
   ) {
      self.flush(ctx, handle);

      self.selected = match selected {
         true => None,
         false => Some(profile.id.clone()),
      };

      // A screen is the same four words for every agent, so the one in front resets rather than
      // carrying the previous agent's place into the next one.
      self.tab = Tab::Profile;
      self.rename_for = None;
      self.editor.reset();
      self.grants.close();
      self.confirm_delete = None;

      if self.token.as_ref().is_some_and(|(id, _)| id != &profile.id) {
         self.token = None;
      }
   }

   /// The name field, which is the one thing about a profile that is not a permission.
   ///
   /// Returns whether the name changed: it is written with the rest of the draft, not on its own.
   fn identity(&mut self, profile: &mut AgentProfile, theme: &Theme, ui: &mut Ui) -> bool {
      if self.rename_for != Some(profile.id.clone()) {
         self.rename = profile.label.clone();
         self.rename_for = Some(profile.id.clone());
      }

      let mut renamed = false;

      // A field is taller than a button — its own frame insets the text — so the row is cross-aligned
      // rather than left at the top, which is what left the Rename button riding low beside the name.
      Flex::row(ui.auto_id_with(("agent_name", &profile.id)))
         .gap(theme.spacing.sm)
         .align_items(CrossAlign::Center)
         .show(ui, |flex| {
            flex.item(Item::new(), |ui| {
               let label = ui.label(RichText::new("Name").size(theme.typography.normal));
               ui.ctx().accesskit_node_builder(label.id, |node| node.set_hidden());
            });

            flex.item(Item::new(), |ui| {
               ui.add(
                  SecureTextEdit::singleline(&mut self.rename)
                     .accessible_name("Profile name")
                     .hint_text("Profile name")
                     .desired_width(280.0)
                     .min_size(vec2(280.0, FIELD))
                     .font(FontId::proportional(theme.typography.normal)),
               );
            });

            flex.item(Item::new(), |ui| {
               let rename = Button::new(RichText::new("Rename").size(theme.typography.normal))
                  .min_size(vec2(100.0, CONTROL))
                  .label_align(Align::Center);

               if !ui.add(rename).clicked() {
                  return;
               }

               let name = self.rename.trim().to_owned();

               if name.is_empty() || name == profile.label {
                  self.notice = Some("The name is unchanged.".to_owned());

                  return;
               }

               profile.label = name;
               renamed = true;
               self.notice = Some("Profile renamed.".to_owned());
            });
         });

      renamed
   }

   /// Rotate or delete, which are the two things a credential can have done to it.
   fn token_actions(
      &mut self,
      ctx: &mut ZeusContext,
      handle: &ZeusCtx,
      profile: &mut AgentProfile,
      theme: &Theme,
      ui: &mut Ui,
   ) {
      ui.horizontal(|ui| {
         ui.spacing_mut().item_spacing.x = theme.spacing.sm;

         let rotate = Button::new(RichText::new("Rotate HTTP token").size(theme.typography.normal))
            .min_size(vec2(160.0, CONTROL))
            .label_align(Align::Center);

         if ui.add(rotate).clicked() {
            self.rotate(ctx, handle, profile);
         }

         let delete = Button::new(RichText::new("Delete").size(theme.typography.normal))
            .min_size(vec2(90.0, CONTROL))
            .label_align(Align::Center);

         if ui.add(delete).clicked() {
            self.confirm_delete = Some(profile.id.clone());
         }
      });
   }

   /// The dialog a delete asks in, drawn by the window after its page.
   ///
   /// The question used to be drawn into the list itself, between two rows and under them, so asking
   /// it pushed the page down by the height of a paragraph and a pair of buttons and shoved every row
   /// below the one being deleted out of place. A question about one row belongs over the page, not in
   /// it.
   fn delete_dialog(
      &mut self,
      ctx: &mut ZeusContext,
      handle: &ZeusCtx,
      theme: &Theme,
      ui: &mut Ui,
   ) {
      let Some(id) = self.confirm_delete.clone() else {
         return;
      };

      let Some(profile) = ctx.agent_profiles.profile(&id) else {
         // The profile went away under the question — a delete from another pass, an import.
         self.confirm_delete = None;

         return;
      };

      let mut open = true;
      let mut deleted = false;

      let heading = RichText::new("Delete this agent?").size(theme.typography.heading);
      let subtitle = RichText::new(&profile.label).size(theme.typography.normal);
      let frame = theme.window_frame.fill(theme.frame1.fill);

      Modal::new(Id::unique("agent_delete_confirm"), &mut open)
         .backdrop_order(Order::Middle)
         .content_order(Order::Foreground)
         .heading(heading)
         .subtitle(subtitle)
         .accessible_name(format!("Delete {}", profile.label))
         .header_separator(false)
         .center_header(true)
         .closable(false)
         .close_on_backdrop(false)
         .close_on_escape(true)
         .max_width(DELETE_DIALOG_WIDTH)
         .frame(frame)
         .show(ui.ctx(), |ui| {
            ui.set_width(DELETE_DIALOG_WIDTH - theme.frame1.inner_margin.sum().x);

            ui.horizontal(|ui| {
               ui.spacing_mut().item_spacing.x = theme.spacing.sm;

               let consequence = RichText::new(
                  "Its token stops working immediately, and everything it was granted is removed.",
               )
               .size(theme.typography.normal)
               .color(theme.colors.warning);

               let text = ui.add(Label::text(consequence).wrap());

               ui.ctx().accesskit_node_builder(text.id, |node| node.set_hidden());
            });

            ui.add_space(theme.spacing.md);

            let size = vec2(
               (ui.available_width() - theme.spacing.md) * 0.5,
               CONTROL + 4.0,
            );

            // The two answers are one row, so they read as a pair rather than as a list of two. The
            // safe one is added first — it is the left of the pair, and the one Tab reaches first —
            // and both keep the theme's own button, because a colour is not what makes a delete
            // deliberate: the question above it is.
            Flex::row(ui.auto_id_with("agent_delete_answers"))
               .gap(theme.spacing.md)
               .align_items(CrossAlign::Center)
               .show(ui, |flex| {
                  flex.item(Item::new(), |ui| {
                     let keep =
                        Button::new(RichText::new("Keep agent").size(theme.typography.normal))
                           .min_size(size)
                           .label_align(Align::Center);

                     if ui.add(keep).clicked() {
                        self.confirm_delete = None;
                     }
                  });

                  flex.item(Item::new(), |ui| {
                     let delete =
                        Button::new(RichText::new("Delete agent").size(theme.typography.normal))
                           .min_size(size)
                           .label_align(Align::Center);

                     if ui.add(delete).clicked() {
                        deleted = true;
                     }
                  });
               });
         });

      if deleted {
         ctx.agent_profiles.remove(&profile.id);
         // A credential deleted to revoke it has to leave the sealed file too, or the next launch
         // loads it back with every grant it held.
         persist_profiles(handle);

         // The profile is gone, so its draft has nothing left to write.
         if self.draft.as_ref().is_some_and(|draft| draft.id == profile.id) {
            self.draft = None;
            self.edited = false;
         }

         if self.selected == Some(profile.id.clone()) {
            self.selected = None;
         }

         self.notice = Some(format!("{} was deleted.", profile.label));
      }

      if !open {
         self.confirm_delete = None;
      }
   }

   /// Mint a credential with nothing granted, and show its token once.
   fn create(&mut self, ctx: &mut ZeusContext, handle: &ZeusCtx) {
      // The edits belong to the agent that is open, not to the one about to be created.
      self.flush(ctx, handle);

      let (_, hash) = generate_token();
      let created_at = TimeStamp::now_as_secs().unwrap_or_default().timestamp();
      let profile = AgentProfile::new("New agent", hash, created_at);

      self.store(ctx, handle, profile.clone());

      self.selected = Some(profile.id.clone());
      self.tab = Tab::Profile;
      self.token = None;
      self.bridge_refreshed = None;
      self.rename_for = None;
      self.notice = Some(
         "Profile created with nothing granted. Copy the Connect command below, then grant what it \
          may do."
            .to_owned(),
      );
   }

   fn rotate(&mut self, ctx: &mut ZeusContext, handle: &ZeusCtx, profile: &mut AgentProfile) {
      let (token, hash) = generate_token();

      if ctx.agent_profiles.rotate_token(&profile.id, hash) {
         // The rotation is written now, so the draft must carry it: the write on close would
         // otherwise put the token the server has already refused back into the file.
         profile.token_hash = hash;

         persist_profiles(handle);

         self.selected = Some(profile.id.clone());
         self.token = Some((profile.id.clone(), token.as_str().to_owned()));
         self.tab = Tab::Profile;
         self.notice = Some(format!(
            "New HTTP token for {}. The old one no longer works; copy this one now. The bridge \
             command is unchanged.",
            profile.label
         ));
      }
   }

   /// Write the open agent, once, if this session changed it.
   ///
   /// Every switch on the page lands in [`Self::draft`]; this is where that draft reaches the store,
   /// and with it the sealed file. Called when the window closes, when another agent takes its place,
   /// and before an action that writes the store itself.
   fn flush(&mut self, ctx: &mut ZeusContext, handle: &ZeusCtx) {
      let Some(profile) = self.draft.take() else {
         return;
      };

      if std::mem::take(&mut self.edited) {
         self.store(ctx, handle, profile);
      }
   }

   /// Write one profile into the store, and ask for the sealed file behind it.
   fn store(&self, ctx: &mut ZeusContext, handle: &ZeusCtx, profile: AgentProfile) {
      ctx.agent_profiles.insert(profile);
      persist_profiles(handle);
   }
}

/// A cell of exactly `size`, plotted for its content.
///
/// `Ui::allocate_ui` shrinks to what it draws, so a "column" built with it is only ever as wide as its
/// longest label and every row after it starts somewhere else. This reserves the width the caller
/// asked for, which is what makes two rows' controls line up — a rail under a name, a switch under a
/// switch.
pub(super) fn cell<R>(ui: &mut Ui, size: egui::Vec2, add: impl FnOnce(&mut Ui) -> R) -> R {
   let (rect, _) = ui.allocate_exact_size(size, Sense::hover());

   let mut child = ui.new_child(
      egui::UiBuilder::new()
         .max_rect(rect)
         .layout(egui::Layout::left_to_right(Align::Center)),
   );

   add(&mut child)
}

/// A percentage setting on the crate's own rail, with the number beside it.
///
/// One rail and one number, so the two ceilings read as the same kind of thing — a bound a user moves —
/// rather than as two hand-rolled number fields, which is what they were.
pub(super) fn percent_slider(
   ui: &mut Ui,
   theme: &Theme,
   label: &str,
   says: &'static str,
   stored: &mut u16,
   ceiling_bps: u16,
) -> bool {
   let mut percent = f64::from(*stored) / 100.0;
   let mut changed = false;

   ui.horizontal(|ui| {
      ui.spacing_mut().item_spacing.x = theme.spacing.sm;

      // The name is a cell of its own, so the two ceilings' rails start at the same x. Left to size
      // itself, "Max price impact" and "Max transfer/fee tax" are different widths and the second
      // rail starts a few points right of the first — a bound that "looks almost aligned" is worse
      // than one that obviously is not, because the eye cannot say which of the two is wrong.
      let text = cell(ui, vec2(RAIL_LABEL_WIDTH, CONTROL), |ui| {
         ui.add(
            Label::text(RichText::new(label).size(theme.typography.normal))
               .wrap_mode(egui::TextWrapMode::Truncate),
         )
      });

      ui.ctx().accesskit_node_builder(text.id, |node| node.set_hidden());

      let slider = ui.add(
         Slider::new(&mut percent, 0.0..=f64::from(ceiling_bps) / 100.0)
            .step_by(0.05)
            .width(RAIL_WIDTH)
            .fixed_decimals(2),
      );

      // The rail carries the setting; the chip beside it is where a reader hears what it bounds.
      ui.ctx().accesskit_node_builder(slider.id, |node| {
         node.set_label(label);
         node.set_description(says);
      });

      q_mark(ui, theme, says);

      changed = slider.changed();
   });

   if changed {
      *stored = (percent * 100.0).round().clamp(0.0, f64::from(u16::MAX)) as u16;
   }

   changed
}

/// Save the profile store off the frame path.
///
/// The save waits for the frame's own write guard, so it must not run on this thread: a blocking
/// task lands after the pass that asked for it, which is exactly once per user action.
pub(super) fn persist_profiles(handle: &ZeusCtx) {
   let handle = handle.clone();

   crate::runtime::rt().spawn_blocking(move || {
      if let Err(e) = handle.save_agent_profiles() {
         tracing::error!("Could not save the agent profiles: {e:?}");
      }
   });
}

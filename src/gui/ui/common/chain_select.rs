//! A ComboBox to select a chain

use crate::assets::icons::Icons;
use crate::core::ZeusContext;
use eframe::egui::{RichText, Sense, Ui, Vec2};
use std::sync::Arc;

use super::{name_picker, usable_chain};

use zeus_eth::types::ChainId;

use egui_elements::{ComboBox, Label, Theme};

/// A ComboBox to select a chain
pub struct ChainSelect {
   pub id: &'static str,
   pub chain: ChainId,
   pub size: Vec2,
   pub show_icon: bool,
   pub caption: Option<&'static str>,
   pub show_disabled_chains: bool,
   pub expansion: Option<f32>,
}

impl ChainSelect {
   pub fn new(id: &'static str, default_chain: u64) -> Self {
      Self {
         id,
         chain: usable_chain(default_chain).expect("ChainSelect::new needs a chain Zeus supports"),
         size: (200.0, 25.0).into(),
         show_icon: true,
         caption: None,
         show_disabled_chains: false,
         expansion: Some(4.0),
      }
   }

   pub fn size(mut self, size: impl Into<Vec2>) -> Self {
      self.size = size.into();
      self
   }

   pub fn show_icon(mut self, show: bool) -> Self {
      self.show_icon = show;
      self
   }

   /// The chain name a reader hears, as in "From chain: Ethereum", while the face on screen
   /// keeps the chain alone.
   pub fn caption(mut self, caption: &'static str) -> Self {
      self.caption = Some(caption);
      self
   }

   /// Show the ComboBox
   ///
   /// Returns true if the chain was changed
   pub fn show(
      &mut self,
      ctx: &mut ZeusContext,
      ignore_chains: &[u64],
      theme: &Theme,
      icons: Arc<Icons>,
      ui: &mut Ui,
   ) -> bool {
      let current_chain = self.chain;
      let mut clicked = false;
      let supported_chains = ChainId::supported_chains();
      let expansion = self.expansion;

      let text_size = theme.typography.normal;
      let combo_visuals = theme.combo_box_visuals();
      let label_visuals = theme.label_visuals();
      let tint = theme.image_tint_recommended;
      let icon = icons.chain_icon(current_chain.id(), tint);

      let current_chain_label = Label::new(
         RichText::new(current_chain.name()).size(text_size),
         Some(icon),
      )
      .image_on_left()
      .interactive(true)
      .sense(Sense::click())
      .visuals(label_visuals);

      // The trigger's node is the next widget this ui allocates. The crate keys the animation and
      // popup by its own button id rather than by that response, so the response id has to be taken
      // here, before the button exists, instead of being derived from the picker's id.
      let trigger_id = ui.next_auto_id();

      ComboBox::new(self.id, current_chain_label)
         .visuals(combo_visuals)
         .width(self.size.x)
         .show_ui(ui, |ui| {
            ui.spacing_mut().item_spacing.y = theme.spacing.sm;

            for chain in supported_chains {
               if ignore_chains.contains(&chain.id()) {
                  continue;
               }

               if ctx.is_chain_disabled(chain.id()) && !self.show_disabled_chains {
                  continue;
               }

               let text = RichText::new(chain.name()).size(text_size);
               let icon = icons.chain_icon(chain.id(), tint);

               let is_selected = chain == current_chain;
               let chain_label = Label::new(text.clone(), Some(icon))
                  .image_on_left()
                  .expand(expansion)
                  .fill_width(true)
                  .interactive(true)
                  .selected(is_selected)
                  .visuals(label_visuals)
                  .sense(Sense::click());

               if ui.add(chain_label).clicked() {
                  self.chain = chain;
                  clicked = true;
               }
            }
         });

      // The trigger's node is named from its closed face, which is the chain alone, so two pickers
      // on one form both read as plain chain names. Name the node this picker owns instead, and read
      // the chain after the popup has run so a chain picked this frame is the one named.
      if let Some(caption) = self.caption {
         name_picker(ui, trigger_id, caption, self.chain.name());
      }

      clicked
   }
}

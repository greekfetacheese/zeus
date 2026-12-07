//! The `general` screen: the flags that change what Zeus fetches and how it behaves, all of them
//! persisted in `misc_config.json`.
//!
//! The agent endpoint is deliberately not writable here, because it has no switch: it listens for as
//! long as Zeus runs and there is an agent to authenticate. It is named in `CLOSED` with the reason, so
//! a caller is told why rather than left to infer it from a field the schema marks read-only.
//!
//! `desktop_integration` is the other shape: a flag here, and an entry installed outside Zeus's data
//! folder. `settings_set` validates the patch through `check` first and reaches the installer through
//! the port after that, so a write this screen would refuse never touches the application menu — and
//! the entry is in place before the flag is stored, so the file never says "on" with no menu entry
//! beside it while an agent, rather than the page, is the one that asked.

use super::{Applied, Closed, SettingsError, SettingsScreen, deserialize, refuse_closed};
use crate::ZeusCtx;
use serde::Deserialize;
use serde_json::{Value, json};

/// One patch of the general screen. Every field is optional: a patch sets what it names and leaves the
/// rest exactly as it was.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Patch {
   fetch_asset_images: Option<bool>,
   fetch_contract_names: Option<bool>,
   check_for_updates: Option<bool>,
   minimize_to_tray: Option<bool>,
   desktop_integration: Option<bool>,
}

/// What this screen never lets an agent write.
///
/// The agent endpoint has no switch at all: it listens for as long as Zeus runs, so there is nothing
/// here to start or stop — and nothing an agent could use to take the endpoint away from its owner.
const CLOSED: &[Closed] = &[Closed {
   field: "agent_server",
   runtime: false,
   why: "the agent endpoint has no switch: it listens for as long as Zeus runs, so there is nothing to start or stop",
}];

pub const SCREEN: SettingsScreen = SettingsScreen {
   name: "general",
   capability: "settings.general.write",
   schema,
   closed: CLOSED,
   write,
};

fn schema() -> Value {
   json!({
       "type": "object",
       "additionalProperties": false,
       "properties": {
           "fetch_asset_images": {
               "type": "boolean",
               "persisted": true,
               "description": "Allow downloading unknown token icons and NFT images from the network.",
           },
           "fetch_contract_names": {
               "type": "boolean",
               "persisted": true,
               "description": "Allow looking unknown contract names up in Sourcify.",
           },
           "check_for_updates": {
               "type": "boolean",
               "persisted": true,
               "description": "Allow asking GitHub whether a newer Zeus exists.",
           },
           "minimize_to_tray": {
               "type": "boolean",
               "persisted": true,
               "description": "Hide to the system tray instead of the taskbar when the window is minimized.",
           },
           "desktop_integration": {
               "type": "boolean",
               "persisted": true,
               "description": "Add Zeus to the application menu. The entry is installed when this is \
                  written, so turning it on with no application menu (anything but Linux) is refused.",
           },
           "agent_server": {
               "type": "boolean",
               "readOnly": true,
               "description": "The agent endpoint is not a setting: it listens for as long as Zeus \
                  runs and there is an agent to authenticate. Listed so a caller can see it refused.",
           },
       },
   })
}

fn write(ctx: &ZeusCtx, value: &Value) -> Result<Applied, SettingsError> {
   let patch = check(value)?;
   let applied = apply(ctx, patch)?;

   if applied.changed.is_empty() {
      return Ok(applied);
   }

   ctx.save_misc_config()
      .map_err(|error| SettingsError::refused(error.to_string()))?;

   Ok(applied)
}

pub(super) fn check(value: &Value) -> Result<Patch, SettingsError> {
   refuse_closed(value, CLOSED)?;
   deserialize(value, "general")
}

pub(super) fn apply(ctx: &ZeusCtx, patch: Patch) -> Result<Applied, SettingsError> {
   let mut changed: Vec<&'static str> = Vec::new();

   // Each flag is compared before it is set: a patch that names the value the file already holds
   // changed nothing, and `settings_set` reports and announces a write only when this list is not empty.
   ctx.write(|ctx| {
      let config = &mut ctx.misc_config;

      if let Some(allow) = patch.fetch_asset_images
         && config.fetch_asset_images() != allow
      {
         config.set_fetch_asset_images(allow);
         changed.push("fetch_asset_images");
      }

      if let Some(allow) = patch.fetch_contract_names
         && config.fetch_contract_names() != allow
      {
         config.set_fetch_contract_names(allow);
         changed.push("fetch_contract_names");
      }

      if let Some(allow) = patch.check_for_updates
         && config.check_for_updates() != allow
      {
         config.set_check_for_updates(allow);
         changed.push("check_for_updates");
      }

      if let Some(enabled) = patch.minimize_to_tray
         && config.minimize_to_tray() != enabled
      {
         config.set_minimize_to_tray(enabled);
         changed.push("minimize_to_tray");
      }

      if let Some(enabled) = patch.desktop_integration
         && config.desktop_integration() != enabled
      {
         config.set_desktop_integration(enabled);
         changed.push("desktop_integration");
      }
   });

   Ok(Applied { changed })
}

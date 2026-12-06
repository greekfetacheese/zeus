//! The three settings screens whose types live in the binary, as the agent port's answer.
//!
//! `keyboard`, `appearance` and `bridge` are typed in the GUI's own modules, which the edge crate cannot
//! name. Their patch structs, schemas, values and writers are therefore here, beside the types they
//! write, and the edge reaches them through `AgentOps`. Nothing about *who may* write them is decided
//! here: the capability, the tier, the audit and the announcement stay in core and in the edge.
//!
//! Every `apply` follows the three steps the core screens do: deserialise a patch that denies unknown
//! fields, mutate a **copy** through the same setters and clamps the page uses, and only then commit and
//! save — so a patch refused halfway leaves the app, and the file, exactly as they were.

use crate::core::agent::settings::{Applied, Closed, SettingsError};
use crate::core::platform;
use crate::gui::SHARED_GUI;
use crate::gui::appearance::{AmbientKind, AppearanceSettings};
use crate::gui::ui::dapps::across::AcrossBridge;
use crate::gui::ui::shortcuts::{Action, Binding, KeyBindings};
use egui_elements::{HoldSettings, LightSettings, LightningSettings, SnowSettings};
use serde::Deserialize;
use serde_json::{Value, json};
use zeus_mcp::BinScreen;

/// The three screens, in the order `settings_list` lists them, with their values read now.
pub fn screens() -> Vec<BinScreen> {
   SHARED_GUI.read(|gui| {
      vec![
         appearance(&gui.appearance_settings),
         bridge(&gui.across_bridge),
         keyboard(&gui.keymap),
      ]
   })
}

/// Apply one patch to one of them.
///
/// The copy-then-commit shape is what keeps a refused entry from leaving half a patch applied, and it is
/// what lets the file be written *outside* the frame lock: `SHARED_GUI` is held for the whole of a frame,
/// so a save taken inside this guard would park the UI behind a disk write rather than behind the
/// frame-length section a patch is worth. The sequence is therefore check, release, write, commit — and
/// the commit installs exactly what was written, so the page and the file can never disagree.
///
/// What is given up for that is atomicity: a frame can run between the write and the commit, so a value
/// the user moves inside that window is replaced by the one that was sealed. The window is one file
/// write, and the alternative is the whole frame waiting behind it.
pub fn apply(name: &str, patch: &Value) -> Result<Applied, SettingsError> {
   let pending = stage(name, patch)?;

   let Some(pending) = pending else {
      // A patch that names what the screen already holds changed nothing: there is nothing to write and
      // nothing to say.
      return Ok(Applied::none());
   };

   pending.save()?;

   commit(pending)
}

/// A patch that has been validated and not yet written.
///
/// Every variant is a copy: the screen itself is untouched until its file has been written, so a refused
/// or failed write leaves the app and the file agreeing that nothing happened.
enum Pending {
   /// The settings document, already clamped by the page's own setters, and the fields the patch set.
   Appearance {
      settings: AppearanceSettings,
      changed: Vec<&'static str>,
   },
   /// The two fields the bridge screen may set, as the patch named them.
   Bridge {
      api_url: Option<String>,
      use_api: Option<bool>,
   },
   /// The keymap, copied the same way, and the fields the patch set.
   Keyboard {
      bindings: KeyBindings,
      changed: Vec<&'static str>,
   },
}

impl Pending {
   /// Write this copy's file, before anything is committed to the app.
   fn save(&self) -> Result<(), SettingsError> {
      let written = match self {
         Self::Appearance { settings, .. } => settings.save(),
         Self::Bridge { api_url, use_api } => {
            AcrossBridge::save_agent_settings(api_url.clone(), *use_api)
         }
         Self::Keyboard { bindings, .. } => bindings.save(),
      };

      written.map_err(|error| SettingsError::refused(error.to_string()))
   }
}

/// Read the patch against one screen, and copy what it would change.
///
/// The frame is held only for this: a patch is a few hundred bytes of JSON and a handful of comparisons,
/// which is what a frame-length guard is for. Nothing is written from here.
fn stage(name: &str, patch: &Value) -> Result<Option<Pending>, SettingsError> {
   SHARED_GUI.read(|gui| match name {
      "appearance" => stage_appearance(&gui.appearance_settings, patch),
      "bridge" => stage_bridge(&gui.across_bridge, patch),
      "keyboard" => stage_keyboard(&gui.keymap, patch),
      other => Err(SettingsError::refused(format!(
         "the {other} screen is not written by the binary"
      ))),
   })
}

/// Put a written copy into the screen it belongs to.
///
/// The repaint is what makes a write an agent made show up in the window the user is looking at.
fn commit(pending: Pending) -> Result<Applied, SettingsError> {
   SHARED_GUI.write(|gui| {
      let applied = match pending {
         Pending::Appearance { settings, changed } => {
            gui.appearance_settings = settings;

            Applied { changed }
         }
         Pending::Bridge { api_url, use_api } => {
            gui.across_bridge.commit_agent_settings(api_url, use_api)
         }
         Pending::Keyboard { bindings, changed } => {
            gui.keymap = bindings;

            Applied { changed }
         }
      };

      if !applied.changed.is_empty() {
         gui.request_repaint();
      }

      Ok(applied)
   })
}

// --- appearance ---------------------------------------------------------------------------------

/// Nothing on this screen is out of reach: the persist it writes is a preference, and every value
/// passes the clamp the page's own sliders use.
const APPEARANCE_CLOSED: &[Closed] = &[];

fn appearance(settings: &AppearanceSettings) -> BinScreen {
   BinScreen {
      name: "appearance",
      read: "settings.appearance.read",
      write: "settings.appearance.write",
      values: appearance_values(settings),
      schema: appearance_schema(),
      closed: APPEARANCE_CLOSED.to_vec(),
   }
}

/// The file's own fields: the transient window flags a page drags around are not part of it.
fn appearance_values(settings: &AppearanceSettings) -> Value {
   let settings = settings.persisted();

   json!({
       "hold_to_confirm": settings.hold_to_confirm,
       "shift_second_colour": settings.shift_second_colour,
       "second_colour": settings.second_colour,
       "hold": settings.hold,
       "ambient_enabled": settings.ambient_enabled,
       "ambient_kind": settings.ambient_kind,
       "snow": settings.snow,
       "light": settings.light,
       "lightning": settings.lightning,
   })
}

fn appearance_schema() -> Value {
   json!({
       "type": "object",
       "additionalProperties": false,
       "properties": {
           "hold_to_confirm": {
               "type": "boolean",
               "persisted": true,
               "description": "Require a hold on Confirm and Sign. Off by default.",
           },
           "shift_second_colour": {
               "type": "boolean",
               "persisted": true,
               "description": "Shift the hold's sweep to a second colour as it completes.",
           },
           "second_colour": {
               "persisted": true,
               "description": "Four bytes (red, green, blue, alpha) for the second colour, or null \
                  to fall back to the theme accent at 80 alpha.",
               "anyOf": [
                   {
                       "type": "array",
                       "items": {"type": "integer", "minimum": 0, "maximum": 255},
                       "minItems": 4,
                       "maxItems": 4,
                   },
                   {"type": "null"},
               ],
           },
           "hold": {
               "type": "object",
               "persisted": true,
               "additionalProperties": true,
               "description": "The hold sweep and the completion burst, in the crate's own settings \
                  shape. Every value is clamped to the range the page's slider offers, so an \
                  out-of-range number is corrected rather than refused.",
           },
           "ambient_enabled": {
               "type": "boolean",
               "persisted": true,
               "description": "Paint the app-wide ambient particles.",
           },
           "ambient_kind": {
               "type": "string",
               "enum": ["Snow", "Glow", "Lightning"],
               "persisted": true,
               "description": "Which ambient effect is painted. Exactly one kind is active at a time, \
                  and only that kind's knobs are used.",
           },
           "snow": {
               "type": "object",
               "persisted": true,
               "additionalProperties": true,
               "description": "The crate's snow knobs. Clamped, like every other value on this screen.",
           },
           "light": {
               "type": "object",
               "persisted": true,
               "additionalProperties": true,
               "description": "The crate's glow knobs. Clamped, like every other value on this screen.",
           },
           "lightning": {
               "type": "object",
               "persisted": true,
               "additionalProperties": true,
               "description": "The crate's lightning knobs. Clamped, like every other value on this \
                  screen.",
           },
       },
   })
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AppearancePatch {
   hold_to_confirm: Option<bool>,
   shift_second_colour: Option<bool>,
   /// Named as a value rather than a colour, so `null` can mean "back to the theme accent" instead of
   /// "not mentioned" — which needs `present` below: serde's own `Option` reads a `null` as absent.
   #[serde(default, deserialize_with = "present")]
   second_colour: Option<Value>,
   hold: Option<HoldSettings>,
   ambient_enabled: Option<bool>,
   ambient_kind: Option<AmbientKind>,
   snow: Option<SnowSettings>,
   light: Option<LightSettings>,
   lightning: Option<LightningSettings>,
}

/// A field that was carried, even when its value is `null`.
///
/// serde deserialises a `null` into `None` for an `Option`, which cannot be told apart from a field
/// the patch never mentioned. `second_colour` needs the two apart: `null` is a real instruction — go
/// back to the theme accent — so it has to survive as `Some(Value::Null)`.
fn present<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
   D: serde::Deserializer<'de>,
{
   Value::deserialize(deserializer).map(Some)
}

fn stage_appearance(
   settings: &AppearanceSettings,
   value: &Value,
) -> Result<Option<Pending>, SettingsError> {
   let patch: AppearancePatch = serde_json::from_value(value.clone()).map_err(|error| {
      SettingsError::invalid(format!(
         "the patch is not one the appearance screen takes: {error}"
      ))
   })?;

   let mut next = settings.clone();
   let mut changed: Vec<&'static str> = Vec::new();

   // Every field is compared before it is set: a patch that names the value the screen already holds
   // changed nothing, and `settings_set` announces and records only what actually moved.
   if let Some(enabled) = patch.hold_to_confirm
      && next.hold_to_confirm != enabled
   {
      next.hold_to_confirm = enabled;
      note(&mut changed, "hold_to_confirm");
   }

   if let Some(enabled) = patch.shift_second_colour
      && next.shift_second_colour != enabled
   {
      next.shift_second_colour = enabled;
      note(&mut changed, "shift_second_colour");
   }

   if let Some(colour) = patch.second_colour {
      let colour = match colour {
         Value::Null => None,
         colour => Some(serde_json::from_value(colour).map_err(|error| {
            SettingsError::invalid(format!("second_colour is not a colour: {error}"))
         })?),
      };

      if next.second_colour != colour {
         next.second_colour = colour;
         note(&mut changed, "second_colour");
      }
   }

   if let Some(hold) = patch.hold
      && next.hold != hold
   {
      next.hold = hold;
      note(&mut changed, "hold");
   }

   if let Some(enabled) = patch.ambient_enabled
      && next.ambient_enabled != enabled
   {
      next.ambient_enabled = enabled;
      note(&mut changed, "ambient_enabled");
   }

   if let Some(kind) = patch.ambient_kind
      && next.ambient_kind != kind
   {
      next.ambient_kind = kind;
      note(&mut changed, "ambient_kind");
   }

   if let Some(snow) = patch.snow
      && next.snow != snow
   {
      next.snow = snow;
      note(&mut changed, "snow");
   }

   if let Some(light) = patch.light
      && next.light != light
   {
      next.light = light;
      note(&mut changed, "light");
   }

   if let Some(lightning) = patch.lightning
      && next.lightning != lightning
   {
      next.lightning = lightning;
      note(&mut changed, "lightning");
   }

   if changed.is_empty() {
      return Ok(None);
   }

   // The same clamp the page runs on a slider, on load and before a save. It runs before the write, so
   // the value the answer names is the value the file now holds.
   next.clamp();

   Ok(Some(Pending::Appearance {
      settings: next,
      changed,
   }))
}

// --- bridge -------------------------------------------------------------------------------------

/// The two fields an agent may not write are the two that spend money or speak for the user.
const BRIDGE_CLOSED: &[Closed] = &[
   Closed {
      field: "fee_to_pay",
      runtime: false,
      why: "it is the share of a bridge the relayer keeps, set on the page's own slider: a write that              could raise it spends more of the user's money without changing what they see",
   },
   Closed {
      field: "api_notice_shown",
      runtime: false,
      why: "it records that the user has read the API notice, and an agent cannot read it for them",
   },
];

fn bridge(page: &AcrossBridge) -> BinScreen {
   let url = page.agent_api_url();

   BinScreen {
      name: "bridge",
      read: "settings.bridge.read",
      write: "settings.bridge.write",
      values: json!({
          "api": {
              "host": platform::url_host(url),
              "default": url == AcrossBridge::agent_default_api_url(),
              "use_api": page.agent_use_api(),
          },
      }),
      schema: bridge_schema(),
      closed: BRIDGE_CLOSED.to_vec(),
   }
}

fn bridge_schema() -> Value {
   json!({
       "type": "object",
       "additionalProperties": false,
       "properties": {
           "api_url": {
               "type": "string",
               "persisted": true,
               "description": "The Across API endpoint, e.g. https://across.to/api. The full URL may \
                  carry a key, so only its host is ever read back.",
           },
           "use_api": {
               "type": "boolean",
               "persisted": true,
               "description": "Ask the API for a suggested fee. Turned off, Zeus pays the fee the \
                  page's slider holds, which this screen does not let an agent set.",
           },
       },
   })
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BridgePatch {
   api_url: Option<String>,
   use_api: Option<bool>,
}

fn stage_bridge(page: &AcrossBridge, value: &Value) -> Result<Option<Pending>, SettingsError> {
   let patch: BridgePatch = serde_json::from_value(value.clone()).map_err(|error| {
      SettingsError::invalid(format!(
         "the patch is not one the bridge screen takes: {error}"
      ))
   })?;

   let api_url = match patch.api_url {
      Some(url) => {
         let url = url.trim();
         platform::check_url("api_url", url).map_err(SettingsError::invalid)?;

         Some(url.to_owned())
      }
      None => None,
   };

   // A patch that names a value the page already holds changed nothing, and saying otherwise would
   // announce a write that never happened.
   let api_url = api_url.filter(|url| *url != page.agent_api_url());

   let use_api = patch.use_api.filter(|use_api| *use_api != page.agent_use_api());

   if api_url.is_none() && use_api.is_none() {
      return Ok(None);
   }

   Ok(Some(Pending::Bridge { api_url, use_api }))
}

// --- keyboard -----------------------------------------------------------------------------------

/// Every action the app answers is a row of this screen, and every row is writable: what an agent may
/// not do is take a key the app needs, and the bindings refuse that themselves.
const KEYBOARD_CLOSED: &[Closed] = &[];

fn keyboard(bindings: &KeyBindings) -> BinScreen {
   let rows: Vec<Value> = Action::ALL
      .iter()
      .map(|action| {
         let binding = bindings.binding(*action);

         json!({
             "action": action.name(),
             "label": action.label(),
             "description": action.description(),
             "binding": binding.label(),
             "key": binding.key.name(),
             "chord": binding.chord.name(),
             "default": bindings.is_default(*action),
         })
      })
      .collect();

   BinScreen {
      name: "keyboard",
      read: "settings.keyboard.read",
      write: "settings.keyboard.write",
      values: json!({"bindings": rows}),
      schema: keyboard_schema(),
      closed: KEYBOARD_CLOSED.to_vec(),
   }
}

fn keyboard_schema() -> Value {
   json!({
       "type": "object",
       "additionalProperties": false,
       "properties": {
           "bindings": {
               "type": "array",
               "persisted": true,
               "description": "Chords to give an action. Each names the action exactly as \
                  settings_get shows it, the key by the name the saved file uses (K, F6, Tab) and the \
                  chord by its own name (plain, shift, alt, ctrl, ctrl_shift, command, command_shift). \
                  A bare or shifted letter is refused: it would be typed instead of running the action.",
               "items": {
                   "type": "object",
                   "additionalProperties": false,
                   "properties": {
                       "action": {"type": "string"},
                       "key": {"type": "string"},
                       "chord": {"type": "string"},
                   },
                   "required": ["action", "key", "chord"],
               },
           },
           "reset": {
               "type": "array",
               "persisted": true,
               "description": "Actions to put back on the chord they shipped with.",
               "items": {"type": "string"},
           },
       },
   })
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyboardPatch {
   bindings: Option<Vec<KeyboardBinding>>,
   reset: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyboardBinding {
   action: String,
   key: String,
   chord: String,
}

fn stage_keyboard(bindings: &KeyBindings, value: &Value) -> Result<Option<Pending>, SettingsError> {
   let patch: KeyboardPatch = serde_json::from_value(value.clone()).map_err(|error| {
      SettingsError::invalid(format!(
         "the patch is not one the keyboard screen takes: {error}"
      ))
   })?;

   let mut next = bindings.clone();
   let mut changed: Vec<&'static str> = Vec::new();
   let mut named: Vec<Action> = Vec::new();

   for entry in patch.bindings.unwrap_or_default() {
      let action = Action::from_name(&entry.action).ok_or_else(|| {
         SettingsError::invalid(format!(
            "no shortcut action is called {}",
            entry.action
         ))
      })?;

      if named.contains(&action) {
         return Err(SettingsError::invalid(format!(
            "{} is named twice, so the patch does not say which binding wins",
            action.name()
         )));
      }
      named.push(action);

      let binding = Binding::from_parts(&entry.key, &entry.chord).ok_or_else(|| {
         SettingsError::invalid(format!(
            "{} with {} is not a chord this build can hold: pass a key name the saved file uses (K,              F6, Tab) and a chord name (plain, shift, alt, ctrl, ctrl_shift, command, command_shift)",
            entry.key, entry.chord
         ))
      })?;

      if next.binding(action) == binding {
         continue;
      }

      next
         .set(action, binding)
         .map_err(|refusal| SettingsError::invalid(refusal.words(binding)))?;
      note(&mut changed, "bindings");
   }

   for name in patch.reset.unwrap_or_default() {
      let action = Action::from_name(&name)
         .ok_or_else(|| SettingsError::invalid(format!("no shortcut action is called {name}")))?;

      if bindings.is_default(action) {
         continue;
      }

      next.reset(action);
      note(&mut changed, "reset");
   }

   if changed.is_empty() {
      return Ok(None);
   }

   Ok(Some(Pending::Keyboard {
      bindings: next,
      changed,
   }))
}

/// Name a field once, however many entries of it the patch carried.
fn note(changed: &mut Vec<&'static str>, field: &'static str) {
   if !changed.contains(&field) {
      changed.push(field);
   }
}

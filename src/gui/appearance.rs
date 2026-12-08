//! Appearance settings: hold-to-confirm, its completion burst, and the app-wide
//! ambient particles.

use crate::core::context::{appearance_settings_dir, theme_kind_dir};
use crate::core::persisted::ensure_data_dir;
use crate::core::types::{
   AMBIENT_LIGHTNING_INTERVAL_SECS, DEFAULT_HOLD_SECONDS, MAX_AMBIENT_BOLTS,
   MAX_AMBIENT_BRANCH_DEPTH, MAX_AMBIENT_DURATION_MS, MAX_AMBIENT_FLASH_INTENSITY,
   MAX_AMBIENT_INTERVAL_SECS, MAX_AMBIENT_JITTER, MAX_AMBIENT_LIGHT_DENSITY,
   MAX_AMBIENT_LIGHT_FLICKER, MAX_AMBIENT_LIGHT_INTENSITY, MAX_AMBIENT_LIGHT_LIFETIME,
   MAX_AMBIENT_LIGHT_RADIUS, MAX_AMBIENT_SNOW_DENSITY, MAX_AMBIENT_SNOW_SIZE,
   MAX_AMBIENT_SNOW_SPEED, MAX_AMBIENT_THICKNESS, MAX_AMBIENT_WIND_X, MAX_AMBIENT_WIND_Y,
   MAX_BRANCH_DEPTH, MAX_BURST_BOLTS, MAX_BURST_INTENSITY, MAX_BURST_MS, MAX_GLOW_FROM,
   MAX_GLOW_SOFTNESS, MAX_GLOW_TO, MAX_HOLD_SECONDS, MAX_JITTER, MAX_THICKNESS, MIN_AMBIENT_BOLTS,
   MIN_AMBIENT_BRANCH_DEPTH, MIN_AMBIENT_DURATION_MS, MIN_AMBIENT_FLASH_INTENSITY,
   MIN_AMBIENT_INTERVAL_SECS, MIN_AMBIENT_JITTER, MIN_AMBIENT_LIGHT_DENSITY,
   MIN_AMBIENT_LIGHT_FLICKER, MIN_AMBIENT_LIGHT_INTENSITY, MIN_AMBIENT_LIGHT_LIFETIME,
   MIN_AMBIENT_LIGHT_RADIUS, MIN_AMBIENT_SNOW_DENSITY, MIN_AMBIENT_SNOW_SIZE,
   MIN_AMBIENT_SNOW_SPEED, MIN_AMBIENT_THICKNESS, MIN_AMBIENT_WIND_X, MIN_AMBIENT_WIND_Y,
   MIN_BRANCH_DEPTH, MIN_BURST_BOLTS, MIN_BURST_INTENSITY, MIN_BURST_MS, MIN_GLOW_FROM,
   MIN_GLOW_SOFTNESS, MIN_GLOW_TO, MIN_HOLD_SECONDS, MIN_JITTER, MIN_THICKNESS, default_true,
};
use crate::utils::write_private;
use egui::Color32;
use egui_elements::theme::ThemeKind;
use egui_elements::{
   HoldBurst, HoldSettings, LightSettings, LightningSettings, ParticleLayer, SnowSettings,
};
use serde::{Deserialize, Serialize};

/// Alpha of the second fill colour when the user has not picked one: the theme
/// accent at 80, so the sweep fades to roughly 31 % opacity instead of jumping
/// to a solid colour.
pub const SECOND_COLOUR_ALPHA: u8 = 80;

/// The one ambient particle effect Zeus paints.
///
/// The crate has three independent `active` flags; Zeus replaces them with this
/// single choice and derives the flags in [`AppearanceSettings::clamp`], so
/// "only one ambient particle" is an invariant of the loaded file too, not just
/// of the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum AmbientKind {
   #[default]
   Snow,
   Glow,
   Lightning,
}

impl AmbientKind {
   /// Choices in the Appearance page's combo order.
   pub const ALL: [Self; 3] = [Self::Snow, Self::Glow, Self::Lightning];

   pub fn label(self) -> &'static str {
      match self {
         Self::Snow => "Snow",
         Self::Glow => "Glow",
         Self::Lightning => "Lightning",
      }
   }
}

/// Appearance settings: hold-to-confirm, its completion burst, and the app-wide
/// ambient particles.
///
/// Persisted as the unencrypted `appearance_settings.json`. Because the file is
/// not sealed, every value is bounded: [`Self::clamp`] runs on load, when the
/// settings page opens, and on every save — so a hand-edited file can never
/// drive a slider or a particle effect out of its supported range.
/// [`Self::button_settings`] re-clamps only the hold knobs, because the sign and
/// confirm windows resolve it on every frame.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppearanceSettings {
   /// When true, the affirmative button in the tx and sign windows requires a
   /// hold. Off by default: the feature is opt-in.
   #[serde(default)]
   pub hold_to_confirm: bool,
   /// Whether the sweep shifts to [`Self::second_colour`] as the hold fills.
   ///
   /// On by default, and the reason this is a separate switch: the default
   /// second colour is the theme accent at [`SECOND_COLOUR_ALPHA`], which is not
   /// known when the file loads.
   #[serde(default = "default_true")]
   pub shift_second_colour: bool,
   /// Colour the sweep shifts to, or `None` for the accent at
   /// [`SECOND_COLOUR_ALPHA`].
   #[serde(default)]
   pub second_colour: Option<Color32>,
   /// The crate's knobs for the hold sweep and the completion burst.
   #[serde(default)]
   pub hold: HoldSettings,
   /// Master switch for the app-wide ambient particles. Off by default.
   #[serde(default)]
   pub ambient_enabled: bool,
   /// Which ambient particle effect is drawn. [`Self::clamp`] derives the
   /// crate's three `active` flags from this.
   #[serde(default)]
   pub ambient_kind: AmbientKind,
   /// Snow knobs for the app-wide ambient pass.
   #[serde(default)]
   pub snow: SnowSettings,
   /// Glow (light) knobs for the app-wide ambient pass.
   #[serde(default)]
   pub light: LightSettings,
   /// Lightning knobs for the app-wide ambient pass.
   #[serde(default)]
   pub lightning: LightningSettings,
}

impl AppearanceSettings {
   /// Zeus's appearance defaults.
   ///
   /// The burst values differ deliberately from the crate's: the crate defaults
   /// to a soft [`HoldBurst::Glow`], while Zeus ships a lightning-first profile
   /// (1500 ms, two bolts, no branches, a thin 1.5 px core and a light 0.1
   /// jitter). Every value is inside the clamps in [`Self::clamp`], and
   /// `burst_intensity` stays `1.0` with `burst_color = None` so the burst keeps
   /// the fill's colour.
   ///
   /// The ambient kinds keep the crate's knobs (including `color`), with four
   /// choices stated explicitly so a reader can see them, and why each exists,
   /// in one place:
   ///
   /// 1. `open` starts `false` (the crate's default too — its example is what
   ///    opens the window): Zeus opens each kind's "More…" window only on
   ///    demand, never at startup.
   /// 2. `layer` is [`ParticleLayer::Foreground`] (the crate's current
   ///    default), pinned because Zeus's panels paint opaque backgrounds that
   ///    would hide a `Background` effect.
   /// 3. Lightning's `ambient_interval_secs` is
   ///    [`AMBIENT_LIGHTNING_INTERVAL_SECS`] — the one value that differs from
   ///    the crate's default: `0.0` schedules no ambient strikes, so without it
   ///    the ambient's lightning would be `active` and never fire while snow
   ///    and glow do. Six seconds is a deliberate "ambient, not a light show"
   ///    choice, and the page exposes it.
   /// 4. Only [`Self::ambient_kind`]'s effect is `active` (snow, by default)
   ///    and the other two start off, whereas the crate defaults all three to
   ///    `active`. This is the fourth deliberate deviation: Zeus paints one
   ///    ambient particle, Snow is the calmest first impression, and
   ///    [`Self::clamp`] derives the flags so a hand-edited file cannot switch
   ///    two on at once.
   ///
   /// Every other ambient knob is the crate's default.
   pub fn new() -> Self {
      let mut settings = Self {
         hold_to_confirm: false,
         shift_second_colour: true,
         second_colour: None,
         hold: HoldSettings {
            open: false,
            seconds: DEFAULT_HOLD_SECONDS,
            burst: HoldBurst::Lightning,
            burst_ms: 1500.0,
            burst_bolts: 2,
            burst_branch_depth: 0,
            burst_thickness: 1.5,
            burst_jitter: 0.1,
            ..HoldSettings::default()
         },
         ambient_enabled: false,
         ambient_kind: AmbientKind::Snow,
         snow: SnowSettings {
            open: false,
            layer: ParticleLayer::Foreground,
            ..SnowSettings::default()
         },
         light: LightSettings {
            open: false,
            layer: ParticleLayer::Foreground,
            ..LightSettings::default()
         },
         lightning: LightningSettings {
            open: false,
            layer: ParticleLayer::Foreground,
            ambient_interval_secs: AMBIENT_LIGHTNING_INTERVAL_SECS,
            ..LightningSettings::default()
         },
      };
      settings.apply_ambient_kind();
      settings
   }

   /// Pull every numeric knob back into its supported range.
   ///
   /// The crate's `open` flags are deliberately left alone here: they are
   /// transient window state, and `save()` runs on every slider change, so
   /// clearing them in `clamp` would close a "More…" window mid-edit. Loading
   /// and saving clear them instead — see [`Self::close_settings_windows`].
   /// Also keeps each min/max pair ordered, as the crate's own body UIs do, and
   /// the glow end radius at or above the start radius. Finally it derives the
   /// crate's three `active` flags from [`Self::ambient_kind`], so exactly one
   /// ambient effect is active in the loaded file. The hold knobs are clamped by
   /// `clamp_hold`, which [`Self::resolved_hold`] shares.
   pub fn clamp(&mut self) {
      clamp_hold(&mut self.hold);

      self.snow.density =
         self.snow.density.clamp(MIN_AMBIENT_SNOW_DENSITY, MAX_AMBIENT_SNOW_DENSITY);
      self.snow.size_min = self.snow.size_min.clamp(MIN_AMBIENT_SNOW_SIZE, MAX_AMBIENT_SNOW_SIZE);
      self.snow.size_max = self.snow.size_max.clamp(MIN_AMBIENT_SNOW_SIZE, MAX_AMBIENT_SNOW_SIZE);
      if self.snow.size_min > self.snow.size_max {
         self.snow.size_min = self.snow.size_max;
      }
      self.snow.speed_min =
         self.snow.speed_min.clamp(MIN_AMBIENT_SNOW_SPEED, MAX_AMBIENT_SNOW_SPEED);
      self.snow.speed_max =
         self.snow.speed_max.clamp(MIN_AMBIENT_SNOW_SPEED, MAX_AMBIENT_SNOW_SPEED);
      if self.snow.speed_min > self.snow.speed_max {
         self.snow.speed_min = self.snow.speed_max;
      }
      self.snow.wind.x = self.snow.wind.x.clamp(MIN_AMBIENT_WIND_X, MAX_AMBIENT_WIND_X);
      self.snow.wind.y = self.snow.wind.y.clamp(MIN_AMBIENT_WIND_Y, MAX_AMBIENT_WIND_Y);

      self.light.density = self.light.density.clamp(
         MIN_AMBIENT_LIGHT_DENSITY,
         MAX_AMBIENT_LIGHT_DENSITY,
      );
      self.light.radius_min =
         self.light.radius_min.clamp(MIN_AMBIENT_LIGHT_RADIUS, MAX_AMBIENT_LIGHT_RADIUS);
      self.light.radius_max =
         self.light.radius_max.clamp(MIN_AMBIENT_LIGHT_RADIUS, MAX_AMBIENT_LIGHT_RADIUS);
      if self.light.radius_min > self.light.radius_max {
         self.light.radius_min = self.light.radius_max;
      }
      self.light.intensity = self.light.intensity.clamp(
         MIN_AMBIENT_LIGHT_INTENSITY,
         MAX_AMBIENT_LIGHT_INTENSITY,
      );
      self.light.flicker = self.light.flicker.clamp(
         MIN_AMBIENT_LIGHT_FLICKER,
         MAX_AMBIENT_LIGHT_FLICKER,
      );
      self.light.wind.x = self.light.wind.x.clamp(MIN_AMBIENT_WIND_X, MAX_AMBIENT_WIND_X);
      self.light.wind.y = self.light.wind.y.clamp(MIN_AMBIENT_WIND_Y, MAX_AMBIENT_WIND_Y);
      self.light.lifetime_min = self.light.lifetime_min.clamp(
         MIN_AMBIENT_LIGHT_LIFETIME,
         MAX_AMBIENT_LIGHT_LIFETIME,
      );
      self.light.lifetime_max = self.light.lifetime_max.clamp(
         MIN_AMBIENT_LIGHT_LIFETIME,
         MAX_AMBIENT_LIGHT_LIFETIME,
      );
      if self.light.lifetime_min > self.light.lifetime_max {
         self.light.lifetime_min = self.light.lifetime_max;
      }

      self.lightning.bolt_count =
         self.lightning.bolt_count.clamp(MIN_AMBIENT_BOLTS, MAX_AMBIENT_BOLTS);
      self.lightning.branch_depth = self
         .lightning
         .branch_depth
         .clamp(MIN_AMBIENT_BRANCH_DEPTH, MAX_AMBIENT_BRANCH_DEPTH);
      self.lightning.thickness =
         self.lightning.thickness.clamp(MIN_AMBIENT_THICKNESS, MAX_AMBIENT_THICKNESS);
      self.lightning.jitter = self.lightning.jitter.clamp(MIN_AMBIENT_JITTER, MAX_AMBIENT_JITTER);
      self.lightning.flash_intensity = self.lightning.flash_intensity.clamp(
         MIN_AMBIENT_FLASH_INTENSITY,
         MAX_AMBIENT_FLASH_INTENSITY,
      );
      self.lightning.duration_ms = self
         .lightning
         .duration_ms
         .clamp(MIN_AMBIENT_DURATION_MS, MAX_AMBIENT_DURATION_MS);
      self.lightning.ambient_interval_secs = self.lightning.ambient_interval_secs.clamp(
         MIN_AMBIENT_INTERVAL_SECS,
         MAX_AMBIENT_INTERVAL_SECS,
      );

      self.apply_ambient_kind();
   }

   /// Derive the crate's three `active` flags from [`Self::ambient_kind`].
   ///
   /// One ambient effect at a time is a property of the loaded file, not just of
   /// the page: a hand-edited document with all three flags true normalises to
   /// the selected kind here.
   fn apply_ambient_kind(&mut self) {
      self.snow.active = self.ambient_kind == AmbientKind::Snow;
      self.light.active = self.ambient_kind == AmbientKind::Glow;
      self.lightning.active = self.ambient_kind == AmbientKind::Lightning;
   }

   /// Clear the crate's transient settings-window flags.
   ///
   /// `open` must never come back from disk: the crate's `show_window` treats it
   /// as "the user has this window up", so a persisted `true` would reopen a
   /// floating window at startup. [`Self::clamp`] deliberately leaves it alone
   /// so a save from a slider drag cannot close the window the user is editing.
   fn close_settings_windows(&mut self) {
      self.hold.open = false;
      self.snow.open = false;
      self.light.open = false;
      self.lightning.open = false;
   }

   /// The copy [`Self::save`] writes: clamped, with every transient settings
   /// window closed.
   pub(crate) fn persisted(&self) -> Self {
      let mut settings = self.clone();
      settings.clamp();
      settings.close_settings_windows();
      settings
   }

   /// Parse a settings document, clamp it, and close transient windows.
   ///
   /// Tests use this instead of [`Self::load_from_file`] so they never touch the
   /// real `data/` directory, which is resolved from the process cwd.
   pub(crate) fn from_json(data: &str) -> Result<Self, serde_json::Error> {
      let mut settings: Self = serde_json::from_str(data)?;
      settings.clamp();
      settings.close_settings_windows();
      Ok(settings)
   }

   pub(crate) fn to_json(&self) -> Result<String, serde_json::Error> {
      serde_json::to_string(self)
   }

   pub fn load_from_file() -> Result<Self, anyhow::Error> {
      let path = appearance_settings_dir()?;
      let data = std::fs::read_to_string(path)?;
      Ok(Self::from_json(&data)?)
   }

   pub fn save(&self) -> Result<(), anyhow::Error> {
      // Every write is clamped: the file is unencrypted and may be replaced by
      // hand, so no caller can land an out-of-range value on disk. The
      // transient `open` flags are cleared in the copy, never in `self`.
      let settings = self.persisted();
      ensure_data_dir()?;
      let path = appearance_settings_dir()?;
      let data = settings.to_json()?;
      write_private(&path, data.as_bytes())?;
      Ok(())
   }

   pub fn hold_to_confirm(&self) -> bool {
      self.hold_to_confirm
   }

   pub fn set_hold_to_confirm(&mut self, enabled: bool) {
      self.hold_to_confirm = enabled;
   }

   pub fn hold_seconds(&self) -> f32 {
      self.hold.seconds
   }

   /// Set the hold duration, clamped to [`MIN_HOLD_SECONDS`]`..=`[`MAX_HOLD_SECONDS`].
   pub fn set_hold_seconds(&mut self, secs: f32) {
      self.hold.seconds = secs.clamp(MIN_HOLD_SECONDS, MAX_HOLD_SECONDS);
   }

   /// The settings a hold-to-confirm button should use, or `None` when the
   /// feature is off so the caller leaves the button untouched.
   ///
   /// The returned copy is clamped, has [`HoldSettings::open`] cleared, and has
   /// [`HoldSettings::fill_to`] resolved from [`Self::shift_second_colour`] and
   /// [`Self::second_colour`]. `accent` is the installed theme's accent, which
   /// is why this cannot be a stored colour: `None` means "the accent at
   /// [`SECOND_COLOUR_ALPHA`]" and has to be resolved at paint time.
   pub fn button_settings(&self, accent: Color32) -> Option<HoldSettings> {
      if !self.hold_to_confirm {
         return None;
      }

      Some(self.resolved_hold(accent))
   }

   /// The hold settings without the feature gate, used by the settings preview so
   /// it can demonstrate the hold while the feature is off.
   ///
   /// Only `clamp_hold` runs here, not the ambient sweep in [`Self::clamp`]: the
   /// sign and confirm windows resolve this on every frame, and the ambient knobs
   /// cannot reach a hold button. The hold knobs are still re-clamped because the
   /// fields are all `pub` and a caller that writes one directly would otherwise
   /// hand the crate's widget an out-of-range value.
   ///
   /// This is the one place the crate's [`HoldSettings::fill_to`] is built: the
   /// switch picks a second colour or the crate's solid fill (`None`).
   pub(crate) fn resolved_hold(&self, accent: Color32) -> HoldSettings {
      let mut hold = self.hold;
      clamp_hold(&mut hold);
      hold.open = false;
      hold.fill_to = if self.shift_second_colour {
         Some(self.second_colour.unwrap_or_else(|| accent_at(accent, SECOND_COLOUR_ALPHA)))
      } else {
         None
      };
      hold
   }
}

/// Pull the hold knobs back into their supported ranges.
///
/// Split out of [`AppearanceSettings::clamp`]: it is the only part of that sweep
/// [`AppearanceSettings::resolved_hold`] needs, and the sign and confirm windows
/// ask for their hold settings on every frame.
fn clamp_hold(hold: &mut HoldSettings) {
   hold.seconds = hold.seconds.clamp(MIN_HOLD_SECONDS, MAX_HOLD_SECONDS);
   hold.burst_ms = hold.burst_ms.clamp(MIN_BURST_MS, MAX_BURST_MS);
   hold.burst_intensity = hold.burst_intensity.clamp(MIN_BURST_INTENSITY, MAX_BURST_INTENSITY);
   hold.burst_bolts = hold.burst_bolts.clamp(MIN_BURST_BOLTS, MAX_BURST_BOLTS);
   hold.burst_branch_depth = hold.burst_branch_depth.clamp(MIN_BRANCH_DEPTH, MAX_BRANCH_DEPTH);
   hold.burst_thickness = hold.burst_thickness.clamp(MIN_THICKNESS, MAX_THICKNESS);
   hold.burst_jitter = hold.burst_jitter.clamp(MIN_JITTER, MAX_JITTER);
   hold.burst_glow_from = hold.burst_glow_from.clamp(MIN_GLOW_FROM, MAX_GLOW_FROM);
   hold.burst_glow_to =
      hold.burst_glow_to.clamp(MIN_GLOW_TO, MAX_GLOW_TO).max(hold.burst_glow_from);
   hold.burst_glow_softness = hold.burst_glow_softness.clamp(MIN_GLOW_SOFTNESS, MAX_GLOW_SOFTNESS);
}

/// `accent` at `alpha`, in unmultiplied sRGBA.
///
/// Deliberately not `gamma_multiply_u8`: that scales the premultiplied channels
/// and leaves alpha at 255, so the sweep would reach a dim opaque colour instead
/// of fading out.
pub(crate) fn accent_at(accent: Color32, alpha: u8) -> Color32 {
   let [r, g, b, _] = accent.to_srgba_unmultiplied();
   Color32::from_rgba_unmultiplied(r, g, b, alpha)
}

impl Default for AppearanceSettings {
   fn default() -> Self {
      Self::new()
   }
}

/// Read the persisted theme kind.
pub fn load_theme_kind() -> Result<ThemeKind, anyhow::Error> {
   let dir = theme_kind_dir()?;
   let theme_kind_str = std::fs::read_to_string(dir)?;
   let theme_kind = serde_json::from_str(&theme_kind_str)?;
   Ok(theme_kind)
}

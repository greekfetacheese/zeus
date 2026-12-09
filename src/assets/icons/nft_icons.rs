use super::NftKey;
use super::disk;
use super::load_image;
use eframe::egui::Context;
use eframe::egui::TextureHandle;
use eframe::egui::epaint::textures::TextureOptions;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::RwLock;
use zeus_eth::alloy_primitives::Address;
use zeus_eth::alloy_primitives::U256;

/// Stored art for one NFT: the two raster renderings a view asks for.
///
/// One shape for every kind of art. A grid and a detail view ask for different sizes, so the
/// renderings are produced once at ingest — art is never kept as source, because a renderer handed
/// source resolves `href` against the filesystem, which turns a collection's `tokenURI` into a
/// local file read. See [`crate::utils::nft_icon`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NftIconData {
   /// The list thumbnail.
   pub x64: Vec<u8>,
   /// The copy kept for inspecting a single NFT.
   pub x250: Vec<u8>,
   /// The metadata URI this art was read from, when it is known.
   ///
   /// The cache key is `(collection, token id)`, so this is the only way to notice that the URI behind
   /// the art changed — a reveal, an upgrade. See [`NftIcons::reconcile_art`].
   pub source_uri: Option<String>,
}

impl NftIconData {
   /// Whether this holds anything worth showing — a half-written directory holds nothing.
   pub fn is_empty(&self) -> bool {
      self.x64.is_empty() && self.x250.is_empty()
   }
}

/// The bytes held by an in-memory art map: both renderings per entry, plus the metadata URI each art
/// was read from.
fn art_bytes(cache: &HashMap<NftKey, NftIconData>) -> usize {
   cache
      .values()
      .map(|data| {
         data.x64.len() + data.x250.len() + data.source_uri.as_ref().map_or(0, String::len)
      })
      .sum()
}

/// How many tokens' art is held in memory.
///
/// The in-memory copy is the hot one and the disk copy is the durable one
/// ([`disk::MAX_DISK_BYTES`]), so these two bounds are backstops against pathological growth rather
/// than a working-set limit: past them art is dropped from memory and read back from disk when it is
/// next asked for, which is never a re-download.
const MAX_ART_ENTRIES: usize = 512;

/// The byte budget for that in-memory copy, counted over everything an entry holds ([`art_bytes`]): the
/// two renderings **and** the `source_uri` metadata document they came from.
///
/// Counting the URI is what makes this bound the whole map. A URI is contract-controlled, and its
/// length is not bounded here — a `data:` URI *is* its payload, so it is bounded only by the transfer
/// cap, `nft_icon::MAX_URI_LEN` (16 MiB). Leaving it out of the count put the real resident ceiling at
/// this budget *plus* up to [`MAX_ART_ENTRIES`] × that cap; counting it holds the map to this budget,
/// whatever shape the URIs take. A URI that only *points* at a document is bounded far tighter where
/// it is read, at `zeus_eth::nft::MAX_EXPANDED_URI_LEN` (64 KiB).
const MAX_ART_BYTES: usize = 64 * 1024 * 1024;

/// Downloaded NFT images.
///
/// Keyed by collection **and** token id, because one collection holds many tokens — an address
/// alone would give every token in a collection the first token's picture. Unlike token icons there
/// is no baked-in set: every NFT image comes from the chain or not at all.
pub struct NftIcons {
   icons_x64: RwLock<HashMap<NftKey, TextureHandle>>,
   icons_x250: RwLock<HashMap<NftKey, TextureHandle>>,
   /// Raw PNG bytes. Kept so textures are decompressed and uploaded only when a view asks.
   icon_data: RwLock<HashMap<NftKey, NftIconData>>,
   /// The same keys, oldest touched first, so [`NftIcons::evict_art`] knows what to drop.
   ///
   /// Touched on insert rather than on every read: art is fetched in the order it is looked at, so the
   /// two orders agree without taking a write lock on the frame path.
   art_order: RwLock<VecDeque<NftKey>>,
   /// In-flight downloads, so two views asking at once do not fetch twice.
   in_flight: RwLock<HashSet<NftKey>>,
   /// Tokens whose image was missing this session — don't retry until restart.
   failed: RwLock<HashSet<NftKey>>,
   egui_ctx: Context,
   /// Shown when a token has no image, or its download has not finished yet.
   pub placeholder: TextureHandle,
}

impl Default for NftIcons {
   /// An empty store, for a `Context` that is not the one the app draws with.
   ///
   /// This is the placeholder `Icons::default` holds until `ZeusApp::new` swaps the real store in.
   /// It must not read disk: that read is what `new` is for, and doing it here as well loaded every
   /// downloaded image twice on every launch — once into this store, which was then dropped.
   fn default() -> Self {
      let egui_ctx = Context::default();

      Self {
         icons_x64: RwLock::new(HashMap::new()),
         icons_x250: RwLock::new(HashMap::new()),
         icon_data: RwLock::new(HashMap::new()),
         art_order: RwLock::new(VecDeque::new()),
         in_flight: RwLock::new(HashSet::new()),
         failed: RwLock::new(HashSet::new()),
         placeholder: Self::placeholder_texture(&egui_ctx),
         egui_ctx,
      }
   }
}

impl NftIcons {
   pub fn new(ctx: &Context) -> Result<Self, anyhow::Error> {
      // Images downloaded in previous sessions — the newest [`MAX_ART_ENTRIES`] of them; the rest stay
      // on disk and are read back when a view asks.
      let loaded = disk::load_downloaded_nft_icons(MAX_ART_ENTRIES);
      let mut art_order: VecDeque<NftKey> = VecDeque::with_capacity(loaded.len());
      let mut icon_data: HashMap<NftKey, NftIconData> = HashMap::with_capacity(loaded.len());
      for (key, data) in loaded {
         art_order.push_back(key);
         icon_data.insert(key, data);
      }

      let icons = Self {
         icons_x64: RwLock::new(HashMap::new()),
         icons_x250: RwLock::new(HashMap::new()),
         icon_data: RwLock::new(icon_data),
         art_order: RwLock::new(art_order),
         in_flight: RwLock::new(HashSet::new()),
         failed: RwLock::new(HashSet::new()),
         placeholder: Self::placeholder_texture(ctx),
         egui_ctx: ctx.clone(),
      };

      // A startup load is capped by entries, never by bytes — and disk can hold what a build from before
      // the byte bound was added wrote. Enforcing it here is what keeps the in-memory copy inside it.
      icons.evict_art();

      Ok(icons)
   }

   /// The picture shown while a token has no art, uploaded into `ctx`.
   fn placeholder_texture(ctx: &Context) -> TextureHandle {
      let placeholder = load_image(include_bytes!("nft/placeholder.png"))
         .expect("the bundled NFT placeholder decodes");

      ctx.load_texture(
         "nft_placeholder",
         placeholder,
         TextureOptions::default(),
      )
   }

   /// The raster texture for one rendering, if the stored art is raster.
   ///
   /// Falls back to the other rendering rather than to the placeholder: a 250px copy shown in a
   /// 64px row is still the right picture.
   pub(super) fn raster_texture(&self, key: &NftKey, large: bool) -> Option<TextureHandle> {
      let cache = if large {
         &self.icons_x250
      } else {
         &self.icons_x64
      };

      if let Some(handle) = cache.read().unwrap().get(key) {
         return Some(handle.clone());
      }

      // The `None` for "no art for this key" is decided here, outside the lock.
      let preferred = self.icon_data.read().unwrap().get(key).map(|data| {
         let (preferred, other) = if large {
            (&data.x250, &data.x64)
         } else {
            (&data.x64, &data.x250)
         };
         if preferred.is_empty() {
            other.clone()
         } else {
            preferred.clone()
         }
      });

      let preferred = preferred?;

      if preferred.is_empty() {
         return None;
      }

      match load_image(&preferred) {
         Ok(image) => {
            let size = if large { 250 } else { 64 };
            let name = format!("nft{}_{}_{}_{}", size, key.0, key.1, key.2);
            let handle = self.egui_ctx.load_texture(name, image, TextureOptions::default());
            cache.write().unwrap().insert(*key, handle.clone());
            Some(handle)
         }
         Err(_e) => {
            #[cfg(feature = "dev")]
            tracing::warn!("Failed to decode NFT image for {}: {}", key.0, _e);
            None
         }
      }
   }

   pub fn has_icon(&self, key: &NftKey) -> bool {
      self.icon_data.read().unwrap().get(key).is_some_and(|data| !data.is_empty())
   }

   /// A token id of `collection` that has art cached, if any. Lowest id wins, so the choice is stable
   /// across frames rather than whatever the map happens to iterate first.
   ///
   /// For rows that are about a collection rather than one token — an approval log carries no token id —
   /// where asking for a fixed id (0, say) can land on a token whose art was never fetched.
   pub(super) fn cached_id_for_collection(
      &self,
      chain_id: u64,
      collection: Address,
   ) -> Option<U256> {
      self
         .icon_data
         .read()
         .unwrap()
         .iter()
         .filter(|(key, data)| key.0 == collection && key.1 == chain_id && !data.is_empty())
         .map(|(key, _)| key.2)
         .min()
   }

   /// Whether this token still needs a download attempt.
   ///
   /// Not quite read-only: art that is on disk but was evicted from the bounded in-memory copy is read
   /// back here, so a caller counting the fetches it starts does not spend a slot on one that has
   /// nothing left to do. Both callers are off the frame path.
   pub fn needs_fetch(&self, key: &NftKey) -> bool {
      !self.hydrate(key)
         && !self.in_flight.read().unwrap().contains(key)
         && !self.failed.read().unwrap().contains(key)
   }

   pub fn insert_icon(&self, key: NftKey, data: NftIconData) {
      self.icon_data.write().unwrap().insert(key, data);
      self.touch(&key);
      self.evict_art();
   }

   /// Record `key` as the most recently touched, without duplicating it in the order list.
   fn touch(&self, key: &NftKey) {
      let mut order = self.art_order.write().unwrap();
      if let Some(at) = order.iter().position(|existing| existing == key) {
         order.remove(at);
      }
      order.push_back(*key);
   }

   /// Keep the in-memory copy inside its budget, dropping the least recently touched art first.
   ///
   /// Only the memory copy: the disk copy is the durable one, and [`NftIcons::hydrate`] reads it back, so
   /// an eviction costs a file read rather than a download. A stale purge or a failed fetch may already
   /// have removed a key from the map, in which case its place in the order list is simply skipped.
   fn evict_art(&self) {
      let mut order = self.art_order.write().unwrap();
      let mut cache = self.icon_data.write().unwrap();
      while cache.len() > MAX_ART_ENTRIES || art_bytes(&cache) > MAX_ART_BYTES {
         let Some(oldest) = order.pop_front() else {
            break;
         };
         if cache.remove(&oldest).is_some() {
            self.icons_x64.write().unwrap().remove(&oldest);
            self.icons_x250.write().unwrap().remove(&oldest);
         }
      }
   }

   /// Bring art that is on disk but not in memory back into memory. `true` when there is art now.
   fn hydrate(&self, key: &NftKey) -> bool {
      if self.has_icon(key) {
         return true;
      }

      let Some(data) = disk::load_nft_icon(key.1, key.0, key.2) else {
         return false;
      };

      self.insert_icon(*key, data);
      true
   }

   /// Bring the cache's record of `key`'s art in line with the URI the token reports now.
   ///
   /// The cache is keyed by `(collection, token id)`, so without this a collection that changes its
   /// `tokenURI` — a reveal, an upgrade — would keep showing the old picture for good. Three cases:
   ///
   /// - Both URIs are known and differ: the art is dropped, from memory and from disk, so the next fetch
   ///   reads the new one.
   /// - The stored URI is unknown — art cached by a version that recorded none: the current URI becomes
   ///   the baseline. Its bytes cannot be checked retroactively, and re-downloading every user's art on
   ///   upgrade to buy nothing would be worse than starting to compare from here.
   /// - The current URI is unknown (the contract exposes no metadata, or the token has no art cached):
   ///   nothing to compare, so nothing happens. Art for a token whose metadata went away is still that
   ///   token's art.
   pub fn reconcile_art(&self, key: &NftKey, current: Option<&str>) {
      let Some(current) = current else {
         return;
      };

      let stored = self.icon_data.read().unwrap().get(key).map(|data| data.source_uri.clone());
      let Some(stored) = stored else {
         return;
      };

      match stored {
         Some(stored) if stored == current => {}
         Some(_) => {
            #[cfg(feature = "dev")]
            tracing::debug!(
               "NFT art for {} is from an older metadata URI, refetching",
               key.0
            );
            self.remove_icon(key);
            if let Err(_e) = disk::delete_nft_icon(key.1, key.0, key.2) {
               #[cfg(feature = "dev")]
               tracing::warn!("Failed to drop stale NFT art for {}: {_e}", key.0);
            }
            // The re-fetch is a real download, so it starts from a clean slate rather than the session's
            // "already tried and missing" set.
            self.failed.write().unwrap().remove(key);
         }
         None => {
            if let Err(_e) = disk::save_nft_icon_source(key.1, key.0, key.2, current) {
               #[cfg(feature = "dev")]
               tracing::debug!(
                  "Failed to record the source URI for {}: {_e}",
                  key.0
               );
               return;
            }
            if let Some(data) = self.icon_data.write().unwrap().get_mut(key) {
               data.source_uri = Some(current.to_string());
            }
         }
      }
   }

   pub fn remove_icon(&self, key: &NftKey) {
      self.icon_data.write().unwrap().remove(key);
      self.icons_x64.write().unwrap().remove(key);
      self.icons_x250.write().unwrap().remove(key);
   }

   /// Mark a download as started. Returns false when we already have the image, one is in flight, or it
   /// came back missing this session.
   ///
   /// "Already have" includes art that is on disk but was evicted from memory: that is read back rather
   /// than downloaded again.
   pub fn try_begin_fetch(&self, key: &NftKey) -> bool {
      if self.hydrate(key) {
         return false;
      }
      if self.failed.read().unwrap().contains(key) {
         return false;
      }
      self.in_flight.write().unwrap().insert(*key)
   }

   pub fn finish_fetch(&self, key: &NftKey, not_found: bool) {
      self.in_flight.write().unwrap().remove(key);
      if not_found {
         self.failed.write().unwrap().insert(*key);
      }
   }
}

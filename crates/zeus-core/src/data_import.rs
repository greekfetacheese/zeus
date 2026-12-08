//! Import a Zeus data zip produced by [`super::data_export`].
//!
//! Safety:
//! 1. Every zip path is checked against the same persisted-name whitelist used
//!    on export (no zip-slip, no unknown files), and entries that normalise to
//!    the same `data/`-relative path are treated as one — the first wins.
//! 2. `data/vault.data` must be long enough to be a sealed store and unlock with
//!    the credentials the user entered.
//! 3. `data/wallet_state.data` must decrypt with the vault-held key.
//! 4. Only then is the archive staged off to the side and, once every entry has
//!    landed, swapped into the destination `data/` directory — nothing live is
//!    deleted or overwritten before that.

use super::data_export::{archive_rel_parts, is_allowed_archive_parts};
use super::persisted::{PersistedFile, PersistedTree, data_dir, ensure_data_dir, railgun_db_files};
use super::wallet_state_key::WalletStateKey;
use super::{Vault, WalletState};
use crate::platform::fs::{restrict_dir_to_owner, write_private_from_reader};
use anyhow::anyhow;
use ncrypt_me::Credentials;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use zip::ZipArchive;

/// Prefix of the staging directory an import writes into before it installs anything.
const STAGING_DIR_PREFIX: &str = ".import-staging-";

/// The shortest a sealed Zeus store can be on disk.
///
/// `ncrypt-me`'s container is an 8-byte magic header, then the encrypted-info length as a 4-byte
/// little-endian `u32`, then the encrypted info and the ciphertext. Its `decrypt_data` indexes the
/// header (`&data[0..8]`) before any length check, so a shorter blob panics inside the dependency —
/// and [`Vault::decrypt_bytes`] hands the archive's bytes straight to it. Refusing anything below
/// header + length field (8 + 4) keeps a crafted short blob out of the decryptor.
const MIN_SEALED_BLOB_BYTES: usize = 8 + 4;

/// Files written plus the already-unlocked imported vault.
pub struct ImportedData {
   pub files_written: usize,
   pub vault: Vault,
   /// Sealed stores removed from the destination because the archive did not carry them.
   ///
   /// Each name is the store's `data/`-relative path (a root file, or `railgun/{chain}.db`). Empty
   /// unless the archive brought a different vault key — see [`remove_stores_the_archive_omits`].
   /// Reported to the user: those stores' contents are gone with the key that sealed them.
   pub removed: Vec<String>,
}

/// Verify the archive, stage it, then swap it over matching files under `dest_data_dir`.
///
/// Returns the unlocked vault. Nothing in `dest_data_dir` is deleted or overwritten until every
/// archive entry has been written successfully into a staging directory beside it, so a failure
/// mid-copy leaves the profile exactly as it was.
///
/// `previous_key` is the key held by the vault this import replaces, when it could be read. It is
/// only used to decide whether the destination's sealed stores survive — see
/// [`remove_stores_the_archive_omits`], which runs *after* the swap.
pub fn import_data_from_zip(
   zip_path: &Path,
   dest_data_dir: &Path,
   credentials: Credentials,
   previous_key: Option<&WalletStateKey>,
) -> Result<ImportedData, anyhow::Error> {
   let file = File::open(zip_path).map_err(|e| {
      anyhow!(
         "Failed to open archive {}: {e}",
         zip_path.display()
      )
   })?;
   let mut archive = ZipArchive::new(file).map_err(|e| anyhow!("Invalid zip archive: {e}"))?;

   let entries = list_allowed_entries(&mut archive)?;
   let (vault, imported_key) = verify_imported_vault(&mut archive, &entries, credentials)?;

   // `data_dir()` is a pure resolver now: when the archive targets the live
   // profile, create and tighten that root here. A destination elsewhere
   // (tests, a restored profile) keeps the generic create below.
   if data_dir().is_ok_and(|live| live.as_path() == dest_data_dir) {
      ensure_data_dir()?;
   }

   std::fs::create_dir_all(dest_data_dir)?;
   if let Err(e) = restrict_dir_to_owner(dest_data_dir) {
      tracing::warn!("Failed to restrict imported data dir: {e}");
   }

   let mut ordered = entries;
   ordered.sort_by_key(|(_, parts)| write_priority(parts));

   // Stage every entry first. The `TempDir` is removed when it drops, so a read/write failure in
   // this loop — a corrupt entry, a full disk — cleans up after itself and never touches the live
   // profile.
   let staging = tempfile::Builder::new()
      .prefix(STAGING_DIR_PREFIX)
      .tempdir_in(dest_data_dir)
      .map_err(|e| anyhow!("Failed to create import staging dir: {e}"))?;
   if let Err(e) = restrict_dir_to_owner(staging.path()) {
      tracing::warn!("Failed to restrict import staging dir: {e}");
   }

   for (index, parts) in &ordered {
      let mut zip_file = archive.by_index(*index)?;
      let staged = join_parts(staging.path(), parts);
      write_private_from_reader(&staged, &mut zip_file)?;
      restrict_parents(staging.path(), parts);
   }

   // Confirm every entry actually landed before the first install. The staging loop is the only
   // writer, so a missing staged file means one entry could not be materialised — installing the
   // others would leave a half-swapped profile: the archive's vault beside the previous state, or
   // the reverse.
   for (_, parts) in &ordered {
      let staged = join_parts(staging.path(), parts);
      if !staged.is_file() {
         return Err(anyhow!(
            "Import staging is incomplete: data/{} was not written",
            parts.join("/")
         ));
      }
   }

   // Every entry landed. Swap them into place. The order is `write_priority` ascending, so the
   // vault is moved last: until that final rename the vault on disk is still the old one.
   for (_, parts) in &ordered {
      let staged = join_parts(staging.path(), parts);
      let dest = join_parts(dest_data_dir, parts);
      if let Some(parent) = dest.parent()
         && !parent.as_os_str().is_empty()
      {
         std::fs::create_dir_all(parent)?;
      }
      move_into_place(&staged, &dest)?;
      restrict_parents(dest_data_dir, parts);
   }

   // Only now, with the archive fully in place, remove the sealed stores it does not carry: a store
   // removed before the swap would be unrecoverable if the import then failed.
   let removed = remove_stores_the_archive_omits(
      dest_data_dir,
      &ordered,
      &imported_key,
      previous_key,
   );

   Ok(ImportedData {
      files_written: ordered.len(),
      vault,
      removed,
   })
}

/// Move a staged file over its destination.
///
/// Unix `rename` replaces an existing file atomically, so the swap is a no-op copy. Windows refuses
/// to rename over an existing path; there we fall back to the owner-only `tmp` + rename write the
/// rest of `data/` uses. Either way the destination is never removed before a replacement exists.
fn move_into_place(staged: &Path, dest: &Path) -> Result<(), anyhow::Error> {
   match std::fs::rename(staged, dest) {
      Ok(()) => Ok(()),
      Err(_) => {
         let file = File::open(staged)?;
         write_private_from_reader(dest, file)
      }
   }
}

/// Remove the destination's sealed stores that this archive does not carry.
///
/// A sealed store opens only with the key in `vault.data`, and an import replaces that file. When
/// the archive brings a *different* key, every sealed store it does not carry is sealed under a key
/// that no longer exists anywhere: nothing can read it again. Leaving it in place is what makes the
/// store silently revert to its defaults — and, for tx history, what leaves `tx_history.db` failing
/// to open on every later start while new transactions stop being written at all, since the open
/// failure falls back to a handle that does not persist.
///
/// The *same* key means the stores on disk still open, so they stay: an archive re-imported on the
/// install it was taken from — a selective export, or a restore — keeps them. That is also why an
/// unknown previous key removes nothing: it is not evidence that a store is unreadable.
///
/// The per-chain Railgun databases (`data/railgun/railgun:{chain}.db`) are sealed with a vault-held
/// key too, but they are not [`PersistedFile`]s, so the catalog walk above never sees them. They are
/// enumerated from disk and put through the same decision.
///
/// Returns the `data/`-relative paths removed, so the caller can tell the user what went with the
/// old vault.
fn remove_stores_the_archive_omits(
   dest_data_dir: &Path,
   entries: &[(usize, Vec<String>)],
   imported_key: &WalletStateKey,
   previous_key: Option<&WalletStateKey>,
) -> Vec<String> {
   let Some(previous_key) = previous_key else {
      return Vec::new();
   };
   if previous_key.matches(imported_key) {
      return Vec::new();
   }

   let mut removed = Vec::new();

   for file in PersistedFile::ALL.iter().copied().filter(|f| f.is_sealed()) {
      let carried = entries.iter().any(|(_, parts)| parts.as_slice() == [file.name()]);

      if carried {
         continue;
      }

      let path = dest_data_dir.join(file.name());
      if !path.is_file() {
         continue;
      }

      match std::fs::remove_file(&path) {
         Ok(()) => {
            tracing::warn!(
               "Removed {}: sealed with the replaced vault's key and not in the archive",
               file.name()
            );
            removed.push(file.name().to_string());
         }
         Err(e) => tracing::error!("Failed to remove {}: {e}", path.display()),
      }
   }

   // `railgun:{chain}.db` is sealed with a vault-held key, but is not a `PersistedFile`: enumerate
   // what is actually on disk and match it against the archive's `["railgun", name]` entries.
   let railgun_dir = PersistedTree::Railgun.dir_name();
   for name in railgun_db_files(dest_data_dir) {
      let carried = entries
         .iter()
         .any(|(_, parts)| parts.as_slice() == [railgun_dir, name.as_str()]);

      if carried {
         continue;
      }

      let path = dest_data_dir.join(railgun_dir).join(&name);
      match std::fs::remove_file(&path) {
         Ok(()) => {
            tracing::warn!(
               "Removed {railgun_dir}/{name}: sealed with the replaced vault's key and not in the archive"
            );
            removed.push(format!("{railgun_dir}/{name}"));
         }
         Err(e) => tracing::error!("Failed to remove {}: {e}", path.display()),
      }
   }

   removed
}

fn list_allowed_entries(
   archive: &mut ZipArchive<File>,
) -> Result<Vec<(usize, Vec<String>)>, anyhow::Error> {
   let mut entries = Vec::new();
   let mut has_vault = false;
   let mut has_wallet_state = false;

   for i in 0..archive.len() {
      let file = archive.by_index(i)?;
      if file.is_dir() {
         continue;
      }
      if file.is_symlink() {
         return Err(anyhow!(
            "Refusing symlink in archive: {}",
            file.name()?
         ));
      }

      let Some(enclosed) = file.enclosed_name() else {
         return Err(anyhow!("Unsafe zip path: {}", file.name()?));
      };
      let Some(parts) = archive_rel_parts(&enclosed) else {
         return Err(anyhow!(
            "Archive path must be under data/: {}",
            file.name()?
         ));
      };
      // The clear-signing descriptor cache is gone: descriptors now come only from the embedded,
      // pin-verified pack. An archive written by an older Zeus still carries it, and refusing that
      // entry would make every pre-refactor backup unimportable on first run — skip it, don't stage.
      if parts.first() == Some(&"clear_signing".to_string()) {
         tracing::warn!(
            "Skipping legacy clear-signing entry in archive: {}",
            file.name()?
         );
         continue;
      }
      if !is_allowed_archive_parts(&parts) {
         return Err(anyhow!(
            "Refusing unknown file in archive: {}",
            file.name()?
         ));
      }

      // Two spellings of one path — `data/x` and `data/./x` are distinct zip entries, because the
      // central directory keys on the raw name — normalise to the same `parts`. Keep the first:
      // both the staged file and the destination are derived from `parts`, so a later duplicate
      // would stage over the first, and the swap would then rename that one staged file twice. The
      // second `move_into_place` fails on the consumed source and aborts the swap, leaving the
      // archive's `wallet_state.data` beside the previous install's `vault.data`. `index_of` reads
      // the first occurrence during verification, so the first is the one that gets installed.
      if entries.iter().any(|(_, existing)| existing == &parts) {
         tracing::warn!(
            "Ignoring duplicate archive entry {} (already present as data/{})",
            file.name()?,
            parts.join("/")
         );
         continue;
      }

      if parts.as_slice() == [PersistedFile::Vault.name()] {
         has_vault = true;
      }
      if parts.as_slice() == [PersistedFile::WalletState.name()] {
         has_wallet_state = true;
      }

      entries.push((i, parts));
   }

   if !has_vault {
      return Err(anyhow!("Archive is missing data/vault.data"));
   }
   if !has_wallet_state {
      return Err(anyhow!(
         "Archive is missing data/wallet_state.data"
      ));
   }

   Ok(entries)
}

fn verify_imported_vault(
   archive: &mut ZipArchive<File>,
   entries: &[(usize, Vec<String>)],
   credentials: Credentials,
) -> Result<(Vault, WalletStateKey), anyhow::Error> {
   let vault_idx = index_of(entries, PersistedFile::Vault)
      .ok_or_else(|| anyhow!("Archive is missing data/vault.data"))?;
   let state_idx = index_of(entries, PersistedFile::WalletState)
      .ok_or_else(|| anyhow!("Archive is missing data/wallet_state.data"))?;

   let vault_bytes = read_entry(archive, vault_idx)?;
   let state_bytes = read_entry(archive, state_idx)?;

   // Refuse an implausibly short blob before any decryptor sees it: `decrypt_data` indexes the
   // ncrypt-me header without a length check, so a blob under 12 bytes panics inside the
   // dependency. `data/wallet_state.data` fails cleanly on its own, but the guard names it too so
   // both archive reads are refused the same way.
   ensure_sealed_blob_long_enough(PersistedFile::Vault.name(), &vault_bytes)?;
   ensure_sealed_blob_long_enough(PersistedFile::WalletState.name(), &state_bytes)?;

   let mut vault = Vault::default();
   vault.set_credentials(credentials);

   let decrypted = match vault.decrypt_bytes(vault_bytes) {
      Ok(data) => data,
      Err(e) => {
         vault.erase();
         return Err(e);
      }
   };

   if let Err(e) = vault.load(decrypted) {
      vault.erase();
      return Err(anyhow!("Imported vault is corrupted: {e}"));
   }

   let key = match vault.wallet_state_key() {
      Ok(key) => key,
      Err(e) => {
         vault.erase();
         return Err(e);
      }
   };

   if let Err(e) = WalletState::decrypt_from_bytes(&key, &state_bytes) {
      vault.erase();
      return Err(e);
   }

   Ok((vault, key))
}

fn read_entry(archive: &mut ZipArchive<File>, index: usize) -> Result<Vec<u8>, anyhow::Error> {
   let mut file = archive.by_index(index)?;
   let mut buf = Vec::new();
   file.read_to_end(&mut buf)?;
   Ok(buf)
}

/// Refuse a sealed blob too short to carry `ncrypt-me`'s header.
///
/// `file` is the `data/`-relative name, named in the error alongside the length so the refusal
/// identifies the entry without the caller having to map it back.
fn ensure_sealed_blob_long_enough(file: &str, bytes: &[u8]) -> Result<(), anyhow::Error> {
   if bytes.len() >= MIN_SEALED_BLOB_BYTES {
      return Ok(());
   }
   Err(anyhow!(
      "data/{file} is {} bytes, shorter than the {MIN_SEALED_BLOB_BYTES}-byte minimum for a sealed store",
      bytes.len()
   ))
}

fn index_of(entries: &[(usize, Vec<String>)], file: PersistedFile) -> Option<usize> {
   entries
      .iter()
      .find(|(_, parts)| parts.as_slice() == [file.name()])
      .map(|(i, _)| *i)
}

fn write_priority(parts: &[String]) -> u8 {
   match parts {
      [name] if name == PersistedFile::Vault.name() => 2,
      [name] if name == PersistedFile::WalletState.name() => 1,
      _ => 0,
   }
}

fn join_parts(root: &Path, parts: &[String]) -> PathBuf {
   parts.iter().fold(root.to_path_buf(), |p, s| p.join(s))
}

fn restrict_parents(root: &Path, parts: &[String]) {
   let mut dir = root.to_path_buf();
   for part in parts.iter().take(parts.len().saturating_sub(1)) {
      dir.push(part);
      if let Err(e) = restrict_dir_to_owner(&dir) {
         tracing::warn!("Failed to restrict {}: {e}", dir.display());
      }
   }
}

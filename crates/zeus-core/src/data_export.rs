//! Export Zeus `data/` into a zip that mirrors the on-disk layout.
//!
//! Only known persisted names are packed — never a blind directory walk of
//! `data/`. Optional trees (`railgun`, `token_icons`, `nft_icons`) are
//! included only when requested, and each file name is checked before it
//! enters the archive. The zip is not password-protected; at-rest data is
//! already encrypted.
//!
//! Archive layout (so a later import can drop the zip on `data/`):
//!
//! ```text
//! data/
//!   vault.data
//!   wallet_state.data
//!   ...
//!   railgun/            (optional)
//!   token_icons/        (optional)
//!   nft_icons/          (optional)
//! ```

use crate::persisted::{
   DATA_DIR_NAME, ExportPolicy, PersistedFile, PersistedTree, normal_components,
};
use crate::platform::fs::restrict_file_to_owner;
use anyhow::anyhow;
use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

pub use crate::persisted::{
   ExportOptions, is_allowed_railgun_file, is_allowed_rel_parts as is_allowed_archive_parts,
   is_allowed_token_icon_rel,
};

/// One file that passed the name check, ready to pack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportEntry {
   pub abs_path: PathBuf,
   /// Always `data/...` with `/` separators.
   pub zip_path: String,
}

/// Known core persisted names at the `data/` root.
pub fn persisted_file_names() -> impl Iterator<Item = &'static str> {
   PersistedFile::ALL
      .iter()
      .copied()
      .filter(|f| f.export_policy() == ExportPolicy::Core)
      .map(PersistedFile::name)
}

/// Collect files under `data_dir` that are allowed for `options`.
///
/// Missing files are skipped. Unknown names are never returned.
pub fn collect_export_entries(
   data_dir: &Path,
   options: ExportOptions,
) -> Result<Vec<ExportEntry>, anyhow::Error> {
   let mut entries = Vec::new();

   for file in PersistedFile::ALL {
      if file.export_policy() != ExportPolicy::Core {
         continue;
      }
      let abs = data_dir.join(file.name());
      if !is_regular_file(&abs) {
         continue;
      }
      entries.push(entry_for(abs, Path::new(file.name()))?);
   }

   for tree in PersistedTree::ALL {
      match tree.export_policy() {
         ExportPolicy::Never => continue,
         ExportPolicy::Optional if !options.include_tree(*tree) => continue,
         ExportPolicy::Optional | ExportPolicy::Core => {
            collect_tree(data_dir, *tree, &mut entries)?;
         }
      }
   }

   Ok(entries)
}

/// Pack `data_dir` into `dest` zip. Returns the number of files written.
pub fn export_data_to_zip(
   data_dir: &Path,
   dest: &Path,
   options: ExportOptions,
) -> Result<usize, anyhow::Error> {
   let entries = collect_export_entries(data_dir, options)?;
   if entries.is_empty() {
      return Err(anyhow!("No persisted files found to export"));
   }

   if let Some(parent) = dest.parent()
      && !parent.as_os_str().is_empty()
   {
      std::fs::create_dir_all(parent)?;
   }

   let file = File::create(dest)?;
   let mut zip = ZipWriter::new(BufWriter::new(file));
   let zip_options = SimpleFileOptions::default()
      .compression_method(zip::CompressionMethod::Deflated)
      .unix_permissions(0o600)
      .large_file(true);

   for entry in &entries {
      let mut src = File::open(&entry.abs_path)?;
      zip.start_file(&entry.zip_path, zip_options)?;
      std::io::copy(&mut src, &mut zip)?;
   }

   let writer = zip.finish()?;
   drop(writer);

   if let Err(e) = restrict_file_to_owner(dest) {
      tracing::warn!("Failed to restrict export zip permissions: {e}");
   }

   Ok(entries.len())
}

/// Relative path inside the zip after a leading `data/` component.
pub fn archive_rel_parts(enclosed: &Path) -> Option<Vec<String>> {
   let parts = normal_components(enclosed)?;
   if parts.first().map(|s| s.as_str()) != Some(DATA_DIR_NAME) || parts.len() < 2 {
      return None;
   }
   Some(parts[1..].to_vec())
}

fn collect_tree(
   data_dir: &Path,
   tree: PersistedTree,
   out: &mut Vec<ExportEntry>,
) -> Result<(), anyhow::Error> {
   let root = data_dir.join(tree.dir_name());
   if !root.is_dir() {
      return Ok(());
   }

   let mut files = Vec::new();
   walk_regular_files(&root, &mut files);

   for abs in files {
      let Some(rel) = abs.strip_prefix(data_dir).ok().map(|p| p.to_path_buf()) else {
         continue;
      };
      let Ok(under) = rel.strip_prefix(tree.dir_name()) else {
         continue;
      };
      if !tree.allows_rel(under) {
         tracing::warn!(
            "Skipping unknown file in data/{}: {}",
            tree.dir_name(),
            rel.display()
         );
         continue;
      }
      out.push(entry_for(abs, &rel)?);
   }

   Ok(())
}

fn walk_regular_files(dir: &Path, out: &mut Vec<PathBuf>) {
   let Ok(read) = std::fs::read_dir(dir) else {
      return;
   };
   for entry in read.flatten() {
      let path = entry.path();
      let Ok(meta) = path.symlink_metadata() else {
         continue;
      };
      if meta.file_type().is_symlink() {
         continue;
      }
      if meta.is_dir() {
         walk_regular_files(&path, out);
      } else if meta.is_file() {
         out.push(path);
      }
   }
}

fn entry_for(abs_path: PathBuf, rel: &Path) -> Result<ExportEntry, anyhow::Error> {
   let zip_path =
      zip_path_for(rel).ok_or_else(|| anyhow!("Invalid export path: {}", rel.display()))?;
   Ok(ExportEntry { abs_path, zip_path })
}

fn zip_path_for(rel: &Path) -> Option<String> {
   let parts = normal_components(rel)?;
   if parts.is_empty() {
      return None;
   }
   Some(format!("{}/{}", DATA_DIR_NAME, parts.join("/")))
}

fn is_regular_file(path: &Path) -> bool {
   path.symlink_metadata().map(|m| m.file_type().is_file()).unwrap_or(false)
}

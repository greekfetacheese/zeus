//! Owner-only file writes (Unix `0600` / Windows owner DACL).
//!
//! Use this for anything under `data/` that should not be world-readable:
//! vault ciphertext, wallet state, RPC endpoints, pairing tokens, etc.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Write `contents` to `path`, readable/writable only by the current owner.
///
/// Creates parent directories. On Unix the file is created with mode `0o600`
/// (existing files are chmod'd back to `0o600`). On Windows the DACL is
/// replaced with a protected owner-only ACE. Other platforms fall back to
/// [`std::fs::write`].
pub fn write_private(path: &Path, contents: &[u8]) -> Result<(), anyhow::Error> {
   if let Some(parent) = path.parent()
      && !parent.as_os_str().is_empty()
   {
      std::fs::create_dir_all(parent)?;
   }

   #[cfg(unix)]
   {
      use std::io::Write;
      use std::os::unix::fs::OpenOptionsExt;

      let mut file = std::fs::OpenOptions::new()
         .write(true)
         .create(true)
         .truncate(true)
         .mode(0o600)
         .open(path)?;
      file.write_all(contents)?;
      file.sync_all()?;
      drop(file);

      // `OpenOptions::mode` only applies to newly created files. Tighten an
      // existing world-readable vault / wallet_state on overwrite.
      restrict_file_to_owner(path)?;
   }

   #[cfg(windows)]
   {
      std::fs::write(path, contents)?;
      restrict_file_to_owner(path)?;
   }

   #[cfg(not(any(unix, windows)))]
   {
      std::fs::write(path, contents)?;
   }

   Ok(())
}

/// Same as [`write_private`], but replace `path` via a sibling `*.tmp` + rename.
///
/// A crash mid-write leaves the previous file intact (and at worst a leftover
/// tmp). Used for `vault.data` / `wallet_state.data`.
pub fn write_private_atomic(path: &Path, contents: &[u8]) -> Result<(), anyhow::Error> {
   let tmp = tmp_path(path);
   match write_private(&tmp, contents) {
      Ok(()) => {}
      Err(e) => {
         let _ = std::fs::remove_file(&tmp);
         return Err(e);
      }
   }

   match replace_file(&tmp, path) {
      Ok(()) => Ok(()),
      Err(e) => {
         let _ = std::fs::remove_file(&tmp);
         Err(e)
      }
   }
}

/// Stream `reader` into `path` via a sibling `*.tmp` + rename (owner-only).
///
/// Prefer this over buffering a large Railgun DB / snapshot in memory.
pub fn write_private_from_reader(path: &Path, mut reader: impl Read) -> Result<(), anyhow::Error> {
   if let Some(parent) = path.parent()
      && !parent.as_os_str().is_empty()
   {
      std::fs::create_dir_all(parent)?;
   }

   let tmp = tmp_path(path);
   let mut write_tmp = || -> Result<(), anyhow::Error> {
      #[cfg(unix)]
      {
         use std::os::unix::fs::OpenOptionsExt;

         let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
         std::io::copy(&mut reader, &mut file)?;
         file.sync_all()?;
         drop(file);
         restrict_file_to_owner(&tmp)?;
      }

      #[cfg(not(unix))]
      {
         let mut file = std::fs::File::create(&tmp)?;
         std::io::copy(&mut reader, &mut file)?;
         file.sync_all()?;
         drop(file);
         restrict_file_to_owner(&tmp)?;
      }

      Ok(())
   };

   match write_tmp() {
      Ok(()) => {}
      Err(e) => {
         let _ = std::fs::remove_file(&tmp);
         return Err(e);
      }
   }

   match replace_file(&tmp, path) {
      Ok(()) => Ok(()),
      Err(e) => {
         let _ = std::fs::remove_file(&tmp);
         Err(e)
      }
   }
}

/// A temporary name unique to this write.
///
/// Two writers replacing the same path must not share a temporary: one rename would take the other's
/// file, and the loser would fail with "no such file". The sequence is process-local and only has to
/// make the name distinct among this process's writers.
fn tmp_path(path: &Path) -> PathBuf {
   static NEXT: AtomicU64 = AtomicU64::new(0);

   let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
   let mut tmp = path.as_os_str().to_os_string();
   tmp.push(format!(
      ".{}.{}.tmp",
      std::process::id(),
      sequence
   ));
   PathBuf::from(tmp)
}

fn replace_file(tmp: &Path, dest: &Path) -> Result<(), anyhow::Error> {
   #[cfg(windows)]
   {
      // `rename` fails if `dest` already exists.
      if dest.exists() {
         std::fs::remove_file(dest)?;
      }
      std::fs::rename(tmp, dest)?;
   }

   #[cfg(not(windows))]
   {
      std::fs::rename(tmp, dest)?;
   }

   Ok(())
}

/// Restrict a directory to the current owner (Unix `0700`).
///
/// Other users can otherwise list `data/` even when the files inside are `0600`.
pub fn restrict_dir_to_owner(path: &Path) -> Result<(), anyhow::Error> {
   #[cfg(unix)]
   {
      use std::os::unix::fs::PermissionsExt;
      let mut perms = std::fs::metadata(path)?.permissions();
      perms.set_mode(0o700);
      std::fs::set_permissions(path, perms)?;
      Ok(())
   }

   #[cfg(not(unix))]
   {
      let _ = path;
      Ok(())
   }
}

/// Restrict `path` to the current owner (Unix `0600` / Windows protected owner DACL).
pub fn restrict_file_to_owner(path: &Path) -> Result<(), anyhow::Error> {
   #[cfg(unix)]
   {
      use std::os::unix::fs::PermissionsExt;
      let mut perms = std::fs::metadata(path)?.permissions();
      perms.set_mode(0o600);
      std::fs::set_permissions(path, perms)?;
      Ok(())
   }

   #[cfg(windows)]
   {
      restrict_file_to_owner_windows(path)
   }

   #[cfg(not(any(unix, windows)))]
   {
      let _ = path;
      Ok(())
   }
}

/// Protected DACL, current owner full access. No Users/Everyone/inherited ACEs.
//
// `std` exposes no safe API for a file DACL (only read-only inspection of metadata), so this has
// to call Win32 directly. Lifetime contract: conversion success hands back an owned security
// descriptor in `sd`, which is non-null exactly then and is released exactly once with
// `LocalFree` before either later return; the conversion-failure return happens while `sd` is
// null and owns nothing. `wide` and `sddl` outlive every call below.
#[cfg(windows)]
fn restrict_file_to_owner_windows(path: &Path) -> Result<(), anyhow::Error> {
   use anyhow::anyhow;
   use std::os::windows::ffi::OsStrExt;
   use std::ptr;

   #[link(name = "advapi32")]
   // SAFETY: both declarations match the Windows SDK signatures. `ConvertStringSecurity
   // DescriptorToSecurityDescriptorW` takes a NUL-terminated UTF-16 SDDL string, a `DWORD`
   // revision, an out `PSECURITY_DESCRIPTOR*` and an optional out `DWORD*`, and returns `BOOL`
   // (`i32`); `SetFileSecurityW` takes a NUL-terminated UTF-16 path, a `SECURITY_INFORMATION`
   // `DWORD` and a `PSECURITY_DESCRIPTOR`, returning `BOOL`. All pointers are raw and no Rust
   // type crosses by value, and `extern "system"` selects the Win32 ABI.
   unsafe extern "system" {
      fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
         string_sd: *const u16,
         revision: u32,
         sd: *mut *mut std::ffi::c_void,
         sd_size: *mut u32,
      ) -> i32;
      fn SetFileSecurityW(
         file_name: *const u16,
         security_information: u32,
         security_descriptor: *mut std::ffi::c_void,
      ) -> i32;
   }

   #[link(name = "kernel32")]
   // SAFETY: `LocalFree` takes and returns an `HLOCAL`/`LocalAlloc` pointer-sized handle and is
   // declared here exactly as the Windows SDK does; no Rust-owned type crosses the boundary and
   // `extern "system"` selects the Win32 ABI.
   unsafe extern "system" {
      fn LocalFree(h: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
   }

   const SDDL_REVISION_1: u32 = 1;
   const DACL_SECURITY_INFORMATION: u32 = 0x0004;
   const PROTECTED_DACL_SECURITY_INFORMATION: u32 = 0x8000_0000;

   let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
   // D:P = protected (no inheritance). OW = current owner. FA = FILE_ALL_ACCESS.
   let sddl: Vec<u16> = "D:P(A;;FA;;;OW)".encode_utf16().chain(std::iter::once(0)).collect();

   let mut sd: *mut std::ffi::c_void = ptr::null_mut();
   // SAFETY: `sddl` is a live, NUL-terminated UTF-16 buffer and `&mut sd` is a valid out-pointer
   // for the descriptor; a null size out-pointer is explicitly allowed by the API. The callee
   // only writes through the pointers for the duration of the call.
   let converted = unsafe {
      ConvertStringSecurityDescriptorToSecurityDescriptorW(
         sddl.as_ptr(),
         SDDL_REVISION_1,
         &mut sd,
         ptr::null_mut(),
      )
   };

   if converted == 0 || sd.is_null() {
      return Err(anyhow!(
         "owner-only ACL: {}",
         std::io::Error::last_os_error()
      ));
   }

   // SAFETY: the preceding check guarantees `sd` is non-null and points to a security descriptor
   // allocated by the conversion call; `wide` is a live, NUL-terminated UTF-16 path. The API
   // reads both for the duration of the call and takes ownership of neither.
   let set = unsafe {
      SetFileSecurityW(
         wide.as_ptr(),
         DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
         sd,
      )
   };

   // SAFETY: `sd` is the descriptor owned by this function, allocated by the conversion call,
   // which is the allocation `LocalFree` expects. It is freed exactly once here, before either
   // return below, and is not read afterwards.
   unsafe {
      LocalFree(sd);
   }

   if set == 0 {
      return Err(anyhow!(
         "owner-only ACL: {}",
         std::io::Error::last_os_error()
      ));
   }

   Ok(())
}

#[cfg(test)]
mod tests {
   use super::*;
   use std::fs;

   #[test]
   fn write_private_creates_owner_only_file() {
      let dir = tempfile::tempdir().unwrap();
      let path = dir.path().join("vault.data");
      write_private(&path, b"ciphertext").unwrap();
      assert_eq!(fs::read(&path).unwrap(), b"ciphertext");

      #[cfg(unix)]
      {
         use std::os::unix::fs::PermissionsExt;
         let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
         assert_eq!(mode, 0o600);
      }
   }

   #[test]
   fn write_private_tightens_existing_world_readable_file() {
      let dir = tempfile::tempdir().unwrap();
      let path = dir.path().join("wallet_state.data");
      fs::write(&path, b"old").unwrap();

      #[cfg(unix)]
      {
         use std::os::unix::fs::PermissionsExt;
         let mut perms = fs::metadata(&path).unwrap().permissions();
         perms.set_mode(0o644);
         fs::set_permissions(&path, perms).unwrap();
         let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
         assert_eq!(mode, 0o644);
      }

      write_private(&path, b"new").unwrap();
      assert_eq!(fs::read(&path).unwrap(), b"new");

      #[cfg(unix)]
      {
         use std::os::unix::fs::PermissionsExt;
         let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
         assert_eq!(mode, 0o600);
      }
   }

   #[test]
   fn write_private_creates_parent_dirs() {
      let dir = tempfile::tempdir().unwrap();
      let path = dir.path().join("nested").join("providers.json");
      write_private(&path, b"{}").unwrap();
      assert_eq!(fs::read(&path).unwrap(), b"{}");
   }

   #[test]
   fn restrict_dir_to_owner_is_owner_only() {
      let dir = tempfile::tempdir().unwrap();
      let path = dir.path().join("data");
      fs::create_dir(&path).unwrap();

      #[cfg(unix)]
      {
         use std::os::unix::fs::PermissionsExt;
         let mut perms = fs::metadata(&path).unwrap().permissions();
         perms.set_mode(0o755);
         fs::set_permissions(&path, perms).unwrap();
      }

      restrict_dir_to_owner(&path).unwrap();

      #[cfg(unix)]
      {
         use std::os::unix::fs::PermissionsExt;
         let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
         assert_eq!(mode, 0o700);
      }
   }

   #[test]
   fn concurrent_atomic_writes_do_not_share_a_temporary() {
      let dir = tempfile::tempdir().unwrap();
      let path = dir.path().join("wallet_state.data");
      let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
      let mut threads = Vec::new();

      for byte in 0..8u8 {
         let path = path.clone();
         let barrier = barrier.clone();

         threads.push(std::thread::spawn(move || {
            barrier.wait();

            write_private_atomic(&path, &[byte; 4096])
         }));
      }

      for thread in threads {
         thread.join().unwrap().expect("a concurrent write");
      }

      assert_eq!(fs::read(&path).unwrap().len(), 4096);

      for entry in fs::read_dir(dir.path()).unwrap() {
         let name = entry.unwrap().file_name().to_string_lossy().into_owned();

         assert!(
            !name.ends_with(".tmp"),
            "a temporary was left behind: {name}"
         );
      }
   }

   #[test]
   fn write_private_atomic_replaces_without_leaving_tmp() {
      let dir = tempfile::tempdir().unwrap();
      let path = dir.path().join("vault.data");
      fs::write(&path, b"old").unwrap();

      write_private_atomic(&path, b"new").unwrap();
      assert_eq!(fs::read(&path).unwrap(), b"new");
      assert!(!dir.path().join("vault.data.tmp").exists());

      #[cfg(unix)]
      {
         use std::os::unix::fs::PermissionsExt;
         let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
         assert_eq!(mode, 0o600);
      }

      // Case: write_private_atomic_creates_missing_file
      let dir = tempfile::tempdir().unwrap();
      let path = dir.path().join("wallet_state.data");
      write_private_atomic(&path, b"sealed").unwrap();
      assert_eq!(fs::read(&path).unwrap(), b"sealed");
      assert!(!dir.path().join("wallet_state.data.tmp").exists());
   }
}

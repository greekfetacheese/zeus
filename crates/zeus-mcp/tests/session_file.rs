//! The rendezvous file, in a test binary of its own.
//!
//! Every server writes the same `data/mcp.json` and a stop removes it, so a test that asserts on the
//! file cannot share a process with tests that start and stop servers of their own — one of them would
//! delete the file out from under it. One binary, one server, one file.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use zeus_core::ZeusCtx;
use zeus_core::agent::{AgentProfile, generate_token};
use zeus_mcp::{NoOps, ServerConfig, ServerHandle, ServerStatus};

/// A working directory of this binary's own, so `data/` is never the repository's.
fn workspace() -> PathBuf {
   let dir = std::env::temp_dir().join(format!(
      "zeus-mcp-session-file-{}",
      std::process::id()
   ));
   std::fs::create_dir_all(&dir).expect("a temporary working directory");
   std::env::set_current_dir(&dir).expect("move into the temporary working directory");
   dir
}

#[tokio::test]
async fn the_session_file_is_owner_only_and_gone_after_a_stop() {
   workspace();

   let ctx = ZeusCtx::new(tokio::runtime::Handle::current());
   let (_, hash) = generate_token();
   let profile = AgentProfile::new("Bridge test", hash, 0);

   ctx.agent_profiles().insert(profile.clone());

   let check = ctx.clone();
   let mut config = ServerConfig::new(
      ctx,
      Arc::new(NoOps),
      tokio::runtime::Handle::current(),
   );
   config.preferred_port = 0;

   let server = ServerHandle::start(config).expect("the endpoint binds");

   let path = zeus_core::persisted::file_path(zeus_core::persisted::PersistedFile::Mcp)
      .expect("the rendezvous path");

   let card = read_card(&path);

   assert_eq!(
      card.get("port").and_then(serde_json::Value::as_u64),
      Some(u64::from(server.port()))
   );

   assert_eq!(
      card.get("pid").and_then(serde_json::Value::as_u64),
      Some(u64::from(std::process::id()))
   );

   let first = card
      .pointer(&format!("/tokens/{}", profile.id))
      .and_then(serde_json::Value::as_str)
      .expect("a bridge token for the enabled profile")
      .to_owned();

   #[cfg(unix)]
   {
      use std::os::unix::fs::PermissionsExt;

      let mode = std::fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;

      assert_eq!(mode, 0o600, "the session file must be owner-only");
   }

   // Switching the profile off removes its bridge token; switching it back on mints a fresh one,
   // never the token that was already on disk.
   assert!(check.agent_profiles().set_enabled(&profile.id, false));

   // The Agents page refreshes the card while the GUI holds the context write lock. The refresh must
   // take the profiles it is handed, not re-enter that lock, or the frame deadlocks.
   let profiles = check.agent_profiles().profiles();

   check
      .write(|_| server.refresh_bridge_tokens(&profiles))
      .expect("the card is rewritten");

   assert!(
      read_card(&path)
         .get("tokens")
         .and_then(serde_json::Value::as_object)
         .is_some_and(|tokens| tokens.is_empty()),
      "a disabled profile has no bridge credential"
   );

   assert!(check.agent_profiles().set_enabled(&profile.id, true));

   let profiles = check.agent_profiles().profiles();

   check
      .write(|_| server.refresh_bridge_tokens(&profiles))
      .expect("the card is rewritten");

   let second = read_card(&path)
      .pointer(&format!("/tokens/{}", profile.id))
      .and_then(serde_json::Value::as_str)
      .expect("a fresh bridge token")
      .to_owned();

   assert_ne!(
      first, second,
      "a re-enabled profile gets a new per-run token"
   );

   server.stop();

   assert_eq!(server.status(), ServerStatus::Stopped);
   assert!(
      !path.exists(),
      "the session file must be gone after a stop"
   );
}

fn read_card(path: &Path) -> serde_json::Value {
   serde_json::from_slice(&std::fs::read(path).expect("a written session file"))
      .expect("a JSON session file")
}

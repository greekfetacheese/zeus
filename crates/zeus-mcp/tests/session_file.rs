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
   let config = ServerConfig::new(
      ctx,
      Arc::new(NoOps),
      tokio::runtime::Handle::current(),
   );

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

   let nonce = card
      .get("nonce")
      .and_then(serde_json::Value::as_str)
      .expect("the run's nonce")
      .to_owned();

   assert_eq!(
      nonce.len(),
      64,
      "the nonce is 32 random bytes, hex encoded"
   );

   assert_eq!(
      health(server.port()).await.get("nonce").and_then(serde_json::Value::as_str),
      Some(nonce.as_str()),
      "the listener answers with the nonce its own card carries"
   );

   // The card is a rendezvous, not a credential: a reader of the disk learns where the listener is
   // and which run it is, and nothing that authenticates a call.
   assert!(
      card.get("tokens").is_none(),
      "the session card must carry no credential"
   );

   #[cfg(unix)]
   {
      use std::os::unix::fs::PermissionsExt;

      let mode = std::fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;

      assert_eq!(mode, 0o600, "the session file must be owner-only");
   }

   // The kill switch lives in the store and is read on every request, so switching the profile off
   // needs nothing written to the card.
   assert!(check.agent_profiles().set_enabled(&profile.id, false));
   assert!(!check.agent_profiles().profile(&profile.id).expect("the profile").enabled);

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

/// One `GET /health`, as the bridge performs it before it pairs.
///
/// Async on purpose: the listener is served by this same runtime, so a blocking read here would wait
/// on itself.
async fn health(port: u16) -> serde_json::Value {
   use tokio::io::{AsyncReadExt, AsyncWriteExt};

   let mut stream =
      tokio::net::TcpStream::connect(("127.0.0.1", port)).await.expect("a connection");

   stream
      .write_all(
         format!("GET /health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n")
            .as_bytes(),
      )
      .await
      .expect("a request");

   let mut raw = String::new();
   stream.read_to_string(&mut raw).await.expect("an answer");

   let (_, body) = raw.split_once("\r\n\r\n").expect("a body");

   serde_json::from_str(body).expect("a JSON answer")
}

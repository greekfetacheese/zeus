//! The endpoint from the outside: real HTTP over loopback, one request at a time.
//!
//! Every test drives the same public surface a harness does — bind, advertise, authenticate, answer —
//! with a hand-rolled client rather than a client library, so the assertions are about the bytes on the
//! wire: the status code, the headers, and the JSON body. Nothing here reaches into the crate's
//! internals, which is the point: this is the contract a harness sees.

use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use zeus_core::agent::exec::{
   BridgeRequest, DelegateRequest, ExecError, MergeNotesRequest, NftSendRequest, QuoteFuture,
   QuoteRequest, RevokeRequest, RevokeTarget, SendRequest, ShieldRequest, SwapQuote, SwapRequest,
   TxFlows, TxFuture, UnshieldRequest, WalletLock,
};
use zeus_core::agent::settings::{Applied, Closed, SettingsError};
use zeus_core::agent::{
   AgentProfile, AgentProfileId, AgentProfileStore, AuditDecision, AuditEntry, ProfileMode,
   ScreenGrant, TokenRef, TokenScope, WalletGrant,
};
use zeus_core::context::PoolError;
use zeus_core::{AgentEnv, TimeStamp, TransactionRich, WalletInfo, ZeusCtx};
use zeus_eth::alloy_primitives::{Address, TxHash, U256, hex, keccak256};
use zeus_eth::currency::ERC20Token;
use zeus_eth::types::ChainId;
use zeus_eth::utils::NumericValue;
use zeus_mcp::protocol::{LEGACY_VERSION, MODERN_VERSION, meta};
use zeus_mcp::{
   AgentOps, AppInfo, BinScreen, Handback, NoOps, OpsFuture, PairDecision, PoolRequest,
   PoolVersion, ServerConfig, ServerHandle, ServerStatus,
};

/// The one working directory this test binary uses.
///
/// The endpoint writes its rendezvous file into `data/` beside the process's working directory, as the
/// app does, so the suite moves into a temporary one once. Every test calls this before it touches the
/// filesystem, which is what makes the single move safe even though the tests share a process.
fn workspace() -> &'static PathBuf {
   static DIR: OnceLock<PathBuf> = OnceLock::new();

   DIR.get_or_init(|| {
      let dir = std::env::temp_dir().join(format!("zeus-mcp-tests-{}", std::process::id()));
      std::fs::create_dir_all(&dir).expect("a temporary working directory");
      std::env::set_current_dir(&dir).expect("move into the temporary working directory");
      dir
   })
}

/// One test's running endpoint and the credential that reaches it.
struct Fixture {
   ctx: ZeusCtx,
   server: ServerHandle,
   port: u16,
   token: String,
   profile: AgentProfileId,
}

impl Fixture {
   /// A server on an ephemeral port, with one credential that may or may not read the wallet list.
   async fn start(read_granted: bool) -> Self {
      if read_granted {
         Self::with(&[], &["settings.wallets.read"]).await
      } else {
         Self::with(&[], &[]).await
      }
   }

   /// A server whose one profile holds exactly `caps` on its wallet and `screens` on the app.
   async fn with(caps: &[&str], screens: &[&str]) -> Self {
      Self::with_writes(caps, screens, &[]).await
   }

   /// A server whose profile also holds these screen writes.
   ///
   /// A screen named in both lists is read and written; one named only in `writes` is written and not
   /// read, which is the grant a write-only profile holds.
   async fn with_writes(caps: &[&str], screens: &[&str], writes: &[&str]) -> Self {
      Self::with_port(caps, screens, writes, Arc::new(PairingOps)).await
   }

   /// A server over the port it is given, so the binary's own screens can be tested.
   ///
   /// The real three are typed in the binary crate, which this one cannot name; the port is the seam, and
   /// the double below is the other side of it.
   async fn with_port(
      caps: &[&str],
      screens: &[&str],
      writes: &[&str],
      ops: Arc<dyn AgentOps>,
   ) -> Self {
      workspace();

      let ctx = ZeusCtx::new(tokio::runtime::Handle::current());

      // The policy reads exactly these two flags for "the wallet is open", and an unlocked vault is what
      // a harness only ever meets in a running app.
      ctx.write(|ctx| ctx.vault_unlocked = true);

      let address = "0x1111111111111111111111111111111111111111".parse().expect("an address");
      let mut info = WalletInfo::default();
      info.address = address;

      ctx.write(|ctx| {
         ctx.wallet_info_cache.map.insert(address, info.clone());
         ctx.wallet_info_cache.ordered_vec.push(info);
      });

      // The double is a harness that runs on its grant, which is what most of these tests are about.
      // A new credential is cautious now, and the prompt that would raise has no window to open in a
      // test; the mode's own behaviour is exercised in `zeus_core`'s agent tests.
      let mut profile = AgentProfile::new("test harness", 0);
      profile.mode = ProfileMode::Authorized;

      for screen in screens {
         profile.screens.insert(
            (*screen).to_owned(),
            ScreenGrant {
               read: true,
               write: false,
            },
         );
      }

      for screen in writes {
         profile.screens.entry((*screen).to_owned()).or_default().write = true;
      }

      let mut grant = WalletGrant {
         enabled: true,
         ..Default::default()
      };

      for capability in caps {
         grant.caps.insert((*capability).to_owned());
      }

      profile.wallets.insert(address, grant);

      let id = profile.id.clone();
      ctx.agent_profiles().insert(profile);

      let config = ServerConfig::new(
         ctx.clone(),
         ops,
         tokio::runtime::Handle::current(),
      );

      let server = ServerHandle::start(config).expect("the endpoint binds");
      let port = server.port();

      // A profile is a grant, not a secret, so the fixture pairs for the credential a harness would
      // present. A double with no window never approves, and the test that uses one asserts the refusal.
      let token = pair(port, &id).await.unwrap_or_default();

      Self {
         ctx,
         server,
         port,
         token,
         profile: id,
      }
   }

   fn store(&self) -> AgentProfileStore {
      self.ctx.agent_profiles()
   }

   /// Give the context the key a sealed store is written with.
   ///
   /// The real app has one from the first unlock; a test that writes a sealed file has to make one, or the
   /// save is refused for a reason that has nothing to do with what the test is about.
   fn with_wallet_state_key(&self) {
      self
         .ctx
         .write_vault(|vault| vault.ensure_wallet_state_key())
         .expect("a wallet state key");
   }

   /// Name the folder an export writes to, the way a grant made in the GUI does.
   fn with_export_dir(&self, dir: &std::path::Path) {
      let mut profile = self.store().profile(&self.profile).expect("the fixture's profile");

      profile.export_dir = Some(dir.to_path_buf());
      self.store().insert(profile);
   }

   /// Put the profile in the cautious mode, where every state change is asked about.
   fn ask_before_every_change(&self) {
      let mut profile = self.store().profile(&self.profile).expect("the fixture's profile");

      profile.mode = ProfileMode::ConfirmEach;
      self.store().insert(profile);
   }
}

impl Drop for Fixture {
   fn drop(&mut self) {
      self.server.stop();
   }
}

/// The binary's own port, as a double: it answers a pairing window the way the app does.
///
/// Everything else is [`NoOps`], deliberately: a flow this crate cannot run keeps refusing exactly as it
/// does there, or a test that relies on one would pass for the wrong reason.
struct PairingOps;

/// The money flows refuse through [`TxFlows`]'s own defaults, as [`NoOps`] does: there is none to run.
impl TxFlows for PairingOps {}

impl AgentOps for PairingOps {
   fn app_info(&self) -> AppInfo {
      AppInfo {
         version: "0.0.0-test".to_owned(),
      }
   }

   fn confirm_pairing(
      &self,
      _profile: &str,
      _client: &str,
      _identity: &str,
   ) -> OpsFuture<'_, PairDecision> {
      Box::pin(async { PairDecision::Approved })
   }
}

/// The harness half of a pairing: a fresh secret, and the commitment Zeus is asked to approve.
fn pairing_secret() -> (String, [u8; 32]) {
   let secret = zeus_core::agent::generate_nonce();
   let commitment = keccak256(hex::decode(&secret).expect("hex")).0;

   (secret, commitment)
}

/// Pair a harness with a listener the way `zeus mcp-bridge` does, and collect its token.
///
/// Best effort on purpose: a double with no window refuses, and the one test that uses it asserts the
/// refusal rather than the credential.
async fn pair(port: u16, profile: &AgentProfileId) -> Option<String> {
   let (secret, commitment) = pairing_secret();
   let commitment = hex::encode(commitment);

   let pairing = json!({
      "profile": profile.to_string(),
      "label": "tests",
      "commitment": commitment,
   })
   .to_string();

   let asked = request(port, "POST", "/pair", &[], &pairing, None).await;

   if asked.body.get("state").and_then(Value::as_str) != Some("pending") {
      return None;
   }

   // The window is answered off the request, so this is the poll the bridge performs while it waits.
   let mut state = None;

   for _ in 0..100 {
      let reply = request(port, "POST", "/pair", &[], &pairing, None).await;

      state = reply.body.get("state").and_then(Value::as_str).map(str::to_owned);

      if state.as_deref() != Some("pending") {
         break;
      }

      tokio::time::sleep(std::time::Duration::from_millis(10)).await;
   }

   if state.as_deref() != Some("approved") {
      return None;
   }

   let claim = json!({"commitment": commitment, "secret": secret}).to_string();
   let claimed = request(port, "POST", "/pair/claim", &[], &claim, None).await;

   claimed.body.get("token").and_then(Value::as_str).map(str::to_owned)
}

/// One answer, as the wire carried it.
struct Reply {
   status: u16,
   headers: Vec<(String, String)>,
   body: Value,
}

impl Reply {
   fn header(&self, name: &str) -> Option<&str> {
      self
         .headers
         .iter()
         .find(|(have, _)| have == name)
         .map(|(_, value)| value.as_str())
   }

   fn error_code(&self) -> Option<i64> {
      self.body.pointer("/error/code").and_then(Value::as_i64)
   }
}

/// One request, written by hand so the headers under test are the ones on the wire.
async fn request(
   port: u16,
   method: &str,
   path: &str,
   headers: &[(&str, &str)],
   body: &str,
   declared_length: Option<u64>,
) -> Reply {
   let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
      .await
      .expect("the endpoint accepts a connection");

   let length = declared_length.unwrap_or(body.len() as u64);

   let custom_host = headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("host"));

   let mut head = format!(
      "{method} {path} HTTP/1.1\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {length}\r\n"
   );

   if !custom_host {
      head.push_str(&format!("Host: 127.0.0.1:{port}\r\n"));
   }

   for (name, value) in headers {
      head.push_str(&format!("{name}: {value}\r\n"));
   }

   head.push_str("\r\n");

   let _ = stream.write_all(head.as_bytes()).await;
   let _ = stream.write_all(body.as_bytes()).await;

   let mut raw = Vec::new();
   let _ = stream.read_to_end(&mut raw).await;

   parse(&raw)
}

fn parse(raw: &[u8]) -> Reply {
   let text = String::from_utf8_lossy(raw);
   let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));

   let mut lines = head.split("\r\n");
   let status = lines
      .next()
      .and_then(|line| line.split_whitespace().nth(1))
      .and_then(|code| code.parse().ok())
      .unwrap_or(0);

   let headers = lines
      .filter_map(|line| line.split_once(':'))
      .map(|(name, value)| {
         (
            name.trim().to_ascii_lowercase(),
            value.trim().to_owned(),
         )
      })
      .collect();

   Reply {
      status,
      headers,
      body: serde_json::from_str(body).unwrap_or(Value::Null),
   }
}

/// A JSON-RPC request body.
fn call(id: u64, method: &str, params: Value) -> String {
   json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string()
}

/// The `_meta` the stateless revision requires on every request.
fn modern_meta() -> Value {
   json!({
      meta::PROTOCOL_VERSION: MODERN_VERSION,
      meta::CLIENT_CAPABILITIES: {},
      meta::CLIENT_INFO: {"name": "tests", "version": "0.1"},
   })
}

#[tokio::test]
async fn a_request_without_a_credential_is_unauthorized() {
   let fixture = Fixture::start(true).await;

   let reply = request(
      fixture.port,
      "POST",
      "/mcp",
      &[("Authorization", "")],
      &call(1, "tools/list", json!({})),
      None,
   )
   .await;

   assert_eq!(reply.status, 401);
   assert!(reply.header("www-authenticate").is_some_and(|value| value.contains("Bearer")));
   assert_eq!(
      reply.body.pointer("/error/code").and_then(Value::as_str),
      Some("AUTH_MISSING")
   );
}

#[tokio::test]
async fn a_wrong_token_is_unauthorized() {
   let fixture = Fixture::start(true).await;

   let reply = request(
      fixture.port,
      "POST",
      "/mcp",
      &[("Authorization", "Bearer zk_0000")],
      &call(1, "tools/list", json!({})),
      None,
   )
   .await;

   assert_eq!(reply.status, 401);
   assert_eq!(
      reply.body.pointer("/error/code").and_then(Value::as_str),
      Some("AUTH_UNKNOWN_TOKEN")
   );
}

#[tokio::test]
async fn a_browser_origin_is_forbidden() {
   let fixture = Fixture::start(true).await;

   let reply = request(
      fixture.port,
      "POST",
      "/mcp",
      &[
         (
            "Authorization",
            &format!("Bearer {}", fixture.token),
         ),
         ("Origin", "https://evil.example"),
      ],
      &call(1, "tools/list", json!({})),
      None,
   )
   .await;

   assert_eq!(reply.status, 403);
   assert_eq!(
      reply.body.pointer("/error/code").and_then(Value::as_str),
      Some("BROWSER_REQUEST")
   );
}

#[tokio::test]
async fn a_rebound_host_is_forbidden() {
   let fixture = Fixture::start(true).await;

   let reply = request(
      fixture.port,
      "POST",
      "/mcp",
      &[
         (
            "Authorization",
            &format!("Bearer {}", fixture.token),
         ),
         ("Host", "zeus.example:65502"),
      ],
      &call(1, "tools/list", json!({})),
      None,
   )
   .await;

   assert_eq!(reply.status, 403);
   assert_eq!(
      reply.body.pointer("/error/code").and_then(Value::as_str),
      Some("UNEXPECTED_HOST")
   );
}

#[tokio::test]
async fn a_body_over_the_ceiling_is_refused_before_it_is_read() {
   let fixture = Fixture::start(true).await;

   let reply = request(
      fixture.port,
      "POST",
      "/mcp",
      &[(
         "Authorization",
         &format!("Bearer {}", fixture.token),
      )],
      "{}",
      Some(2 * 1024 * 1024),
   )
   .await;

   assert_eq!(reply.status, 413);
   assert_eq!(reply.error_code(), Some(-32600));
}

#[tokio::test]
async fn an_unknown_path_is_a_json_rpc_404() {
   let fixture = Fixture::start(true).await;

   let reply = request(
      fixture.port,
      "POST",
      "/api",
      &[(
         "Authorization",
         &format!("Bearer {}", fixture.token),
      )],
      &call(1, "tools/list", json!({})),
      None,
   )
   .await;

   assert_eq!(reply.status, 404);
   assert_eq!(reply.error_code(), Some(-32600));
   assert_eq!(
      reply.body.pointer("/id").and_then(Value::as_i64),
      None
   );
}

#[tokio::test]
async fn a_get_on_the_endpoint_is_method_not_allowed() {
   let fixture = Fixture::start(true).await;

   let reply = request(fixture.port, "GET", "/mcp", &[], "", None).await;

   assert_eq!(reply.status, 405);
   assert_eq!(reply.header("allow"), Some("POST"));
}

#[tokio::test]
async fn the_handshake_echoes_the_revision_the_client_asked_for() {
   let fixture = Fixture::start(true).await;
   let auth = format!("Bearer {}", fixture.token);

   // Every revision this build speaks is answered with itself: they are supersets of one another, so
   // answering the newest would tell a client to assume fields its revision never had.
   for (id, version) in [(1u64, "2025-06-18"), (2, "2025-03-26"), (3, "2024-11-05")] {
      let reply = request(
         fixture.port,
         "POST",
         "/mcp",
         &[("Authorization", &auth)],
         &call(
            id,
            "initialize",
            json!({"protocolVersion": version, "capabilities": {}, "clientInfo": {"name": "tests"}}),
         ),
         None,
      )
      .await;

      assert_eq!(
         reply.body.pointer("/result/protocolVersion").and_then(Value::as_str),
         Some(version)
      );
   }

   // A revision this build does not know falls back to the newest one it does speak.
   let unknown = request(
      fixture.port,
      "POST",
      "/mcp",
      &[("Authorization", &auth)],
      &call(
         9,
         "initialize",
         json!({"protocolVersion": "1999-01-01", "capabilities": {}, "clientInfo": {"name": "tests"}}),
      ),
      None,
   )
   .await;

   assert_eq!(
      unknown.body.pointer("/result/protocolVersion").and_then(Value::as_str),
      Some(LEGACY_VERSION)
   );
}

#[tokio::test]
async fn the_legacy_handshake_then_a_tool_call_reads_the_wallets() {
   // The wallet list is a screen grant and one wallet's own row is per wallet, so a profile that reads
   // both holds the two capabilities that surface needs.
   let fixture = Fixture::with(&["wallet.read.names"], &["settings.wallets.read"]).await;
   let auth = format!("Bearer {}", fixture.token);

   let initialize = request(
      fixture.port,
      "POST",
      "/mcp",
      &[("Authorization", &auth)],
      &call(1, "initialize", json!({"protocolVersion": LEGACY_VERSION, "capabilities": {}, "clientInfo": {"name": "tests"}})),
      None,
   )
   .await;

   assert_eq!(initialize.status, 200);
   assert_eq!(
      initialize.body.pointer("/result/protocolVersion").and_then(Value::as_str),
      Some(LEGACY_VERSION)
   );
   // A handshake-era client is not sent the fields its revision never had.
   assert!(initialize.body.pointer("/result/resultType").is_none());

   // The one thing a client cannot infer is how this server expects to be paired, and it is read from
   // the answer to the handshake the client actually opened with. A client that found nothing here was
   // never told to show the person the identity, and approved a window nobody could compare.
   let instructions = initialize
      .body
      .pointer("/result/instructions")
      .and_then(Value::as_str)
      .expect("the handshake carries the server's instructions");

   assert!(
      instructions.contains("STOP and show the user this identity"),
      "the pairing paragraph is in the handshake: {instructions}"
   );

   let list = request(
      fixture.port,
      "POST",
      "/mcp",
      &[("Authorization", &auth)],
      &call(2, "tools/list", json!({})),
      None,
   )
   .await;

   let tools = list
      .body
      .pointer("/result/tools")
      .and_then(Value::as_array)
      .expect("a tool list");
   let names: Vec<&str> = tools.iter().filter_map(|tool| tool["name"].as_str()).collect();
   assert_eq!(
      names,
      [
         "agent_activity",
         "delegate_status",
         "settings_describe",
         "settings_get",
         "settings_list",
         "settings_set",
         "wallet_get",
         "wallet_list",
         "zeus_help",
         "zeus_status"
      ]
   );

   let status = request(
      fixture.port,
      "POST",
      "/mcp",
      &[("Authorization", &auth)],
      &call(
         3,
         "tools/call",
         json!({"name": "zeus_status", "arguments": {}}),
      ),
      None,
   )
   .await;

   assert_eq!(status.status, 200);
   assert_eq!(
      status.body.pointer("/result/isError").and_then(Value::as_bool),
      None
   );
   assert_eq!(
      status
         .body
         .pointer("/result/structuredContent/data/server/era")
         .and_then(Value::as_str),
      Some("legacy")
   );
   assert_eq!(
      status
         .body
         .pointer("/result/structuredContent/data/vault/unlocked")
         .and_then(Value::as_bool),
      Some(true)
   );

   let wallets = request(
      fixture.port,
      "POST",
      "/mcp",
      &[("Authorization", &auth)],
      &call(
         4,
         "tools/call",
         json!({"name": "wallet_list", "arguments": {}}),
      ),
      None,
   )
   .await;

   let rows = wallets
      .body
      .pointer("/result/structuredContent/data/wallets")
      .and_then(Value::as_array)
      .expect("a wallet list");

   assert_eq!(rows.len(), 1);
   assert_eq!(
      rows[0].get("address").and_then(Value::as_str),
      Some("0x1111111111111111111111111111111111111111")
   );
}

#[tokio::test]
async fn the_modern_era_discovers_and_calls_with_per_request_metadata() {
   let fixture = Fixture::start(true).await;
   let auth = format!("Bearer {}", fixture.token);

   let discover = request(
      fixture.port,
      "POST",
      "/mcp",
      &[
         ("Authorization", &auth),
         ("MCP-Protocol-Version", MODERN_VERSION),
         ("Mcp-Method", "server/discover"),
      ],
      &call(
         1,
         "server/discover",
         json!({"_meta": modern_meta()}),
      ),
      None,
   )
   .await;

   assert_eq!(discover.status, 200);
   assert_eq!(
      discover.body.pointer("/result/supportedVersions/0").and_then(Value::as_str),
      Some(MODERN_VERSION)
   );
   assert_eq!(
      discover.body.pointer("/result/resultType").and_then(Value::as_str),
      Some("complete")
   );
   assert!(
      discover
         .body
         .pointer("/result/_meta")
         .and_then(|meta| meta.get("io.modelcontextprotocol/serverInfo"))
         .is_some()
   );

   let status = request(
      fixture.port,
      "POST",
      "/mcp",
      &[
         ("Authorization", &auth),
         ("MCP-Protocol-Version", MODERN_VERSION),
         ("Mcp-Method", "tools/call"),
         ("Mcp-Name", "zeus_status"),
      ],
      &call(
         2,
         "tools/call",
         json!({"name": "zeus_status", "arguments": {}, "_meta": modern_meta()}),
      ),
      None,
   )
   .await;

   assert_eq!(status.status, 200);
   assert_eq!(
      status
         .body
         .pointer("/result/structuredContent/data/server/era")
         .and_then(Value::as_str),
      Some("modern")
   );
   assert_eq!(
      status.body.pointer("/result/resultType").and_then(Value::as_str),
      Some("complete")
   );
}

#[tokio::test]
async fn an_unknown_revision_is_a_400_that_names_what_is_supported() {
   let fixture = Fixture::start(true).await;

   let reply = request(
      fixture.port,
      "POST",
      "/mcp",
      &[
         (
            "Authorization",
            &format!("Bearer {}", fixture.token),
         ),
         ("MCP-Protocol-Version", "2020-01-01"),
         ("Mcp-Method", "tools/list"),
      ],
      &call(
         1,
         "tools/list",
         json!({"_meta": {meta::PROTOCOL_VERSION: "2020-01-01", meta::CLIENT_CAPABILITIES: {}}}),
      ),
      None,
   )
   .await;

   assert_eq!(reply.status, 400);
   assert_eq!(reply.error_code(), Some(-32022));
   assert_eq!(
      reply.body.pointer("/error/data/requested").and_then(Value::as_str),
      Some("2020-01-01")
   );
}

#[tokio::test]
async fn a_header_that_disagrees_with_the_body_is_a_400() {
   let fixture = Fixture::start(true).await;

   let reply = request(
      fixture.port,
      "POST",
      "/mcp",
      &[
         (
            "Authorization",
            &format!("Bearer {}", fixture.token),
         ),
         ("MCP-Protocol-Version", MODERN_VERSION),
         ("Mcp-Method", "tools/list"),
      ],
      &call(
         1,
         "tools/call",
         json!({"name": "zeus_status", "arguments": {}, "_meta": modern_meta()}),
      ),
      None,
   )
   .await;

   assert_eq!(reply.status, 400);
   assert_eq!(reply.error_code(), Some(-32020));
}

#[tokio::test]
async fn a_disabled_profile_is_refused_on_the_next_request() {
   let fixture = Fixture::start(true).await;
   let auth = format!("Bearer {}", fixture.token);

   let before = request(
      fixture.port,
      "POST",
      "/mcp",
      &[("Authorization", &auth)],
      &call(1, "tools/list", json!({})),
      None,
   )
   .await;

   assert_eq!(before.status, 200);

   assert!(fixture.store().set_enabled(&fixture.profile, false));

   let after = request(
      fixture.port,
      "POST",
      "/mcp",
      &[("Authorization", &auth)],
      &call(2, "tools/list", json!({})),
      None,
   )
   .await;

   assert_eq!(after.status, 401);
   assert_eq!(
      after.body.pointer("/error/code").and_then(Value::as_str),
      Some("AUTH_PROFILE_DISABLED")
   );
}

#[tokio::test]
async fn the_grant_decides_which_tools_exist_and_which_calls_run() {
   let fixture = Fixture::start(false).await;
   let auth = format!("Bearer {}", fixture.token);

   let list = request(
      fixture.port,
      "POST",
      "/mcp",
      &[("Authorization", &auth)],
      &call(1, "tools/list", json!({})),
      None,
   )
   .await;

   let tools = list
      .body
      .pointer("/result/tools")
      .and_then(Value::as_array)
      .expect("a tool list");
   let names: Vec<&str> = tools.iter().filter_map(|tool| tool["name"].as_str()).collect();
   assert_eq!(
      names,
      [
         "agent_activity",
         "settings_describe",
         "settings_get",
         "settings_list",
         "settings_set",
         "zeus_help",
         "zeus_status"
      ]
   );

   let refused = request(
      fixture.port,
      "POST",
      "/mcp",
      &[("Authorization", &auth)],
      &call(
         2,
         "tools/call",
         json!({"name": "wallet_list", "arguments": {}}),
      ),
      None,
   )
   .await;

   assert_eq!(refused.status, 200);
   assert_eq!(
      refused.body.pointer("/result/isError").and_then(Value::as_bool),
      Some(true)
   );
   assert_eq!(
      refused
         .body
         .pointer("/result/structuredContent/error/code")
         .and_then(Value::as_str),
      Some("NOT_GRANTED")
   );
   assert!(
      refused
         .body
         .pointer("/result/structuredContent/error/hint")
         .and_then(Value::as_str)
         .is_some_and(|hint| hint.contains("Settings"))
   );

   // The refusal is the line a user needs to see, so it is in the ring.
   let entries = fixture.ctx.agent_audit().tail(10);
   let entry = entries.last().expect("a recorded refusal");

   assert_eq!(entry.tool, "wallet_list");
   assert_eq!(entry.capability, "settings.wallets.read");
   assert_eq!(entry.denial.as_deref(), Some("NOT_GRANTED"));
}

/// A shield's two destinations are two switches, and neither one opens the other.
#[tokio::test]
async fn shielding_into_another_zk_address_is_its_own_switch() {
   let fixture = Fixture::with(&["wallet.write.shield"], &[]).await;
   let auth = format!("Bearer {}", fixture.token);

   let list = request(
      fixture.port,
      "POST",
      "/mcp",
      &[("Authorization", &auth)],
      &call(1, "tools/list", json!({})),
      None,
   )
   .await;
   let names = tool_names(&list);

   assert!(
      names.contains(&"railgun_shield".to_owned()),
      "{names:?}"
   );
   assert!(
      !names.contains(&"railgun_shield_to".to_owned()),
      "the switch for another owner's note is not implied: {names:?}"
   );

   // The narrow tool takes no recipient at all: the wallet answers it. This fixture's wallet has no zk
   // address, so the refusal says that — the call never fell back to an address the caller chose.
   let own = call_tool(
      &fixture,
      "railgun_shield",
      json!({"wallet": WALLET, "chain": 1, "token": WALLET, "amount": "1", "decimals": 18}),
   )
   .await;

   assert_eq!(
      own.body.pointer("/result/isError").and_then(Value::as_bool),
      Some(true)
   );

   let message = own
      .body
      .pointer("/result/structuredContent/error/message")
      .and_then(Value::as_str)
      .unwrap_or_default();

   assert!(message.contains("zk address"), "{message}");

   // The wide switch alone: the tool it covers appears, and the narrow one does not.
   let mut profile = fixture.store().profile(&fixture.profile).expect("the profile");
   let grant = profile.wallets.values_mut().next().expect("the fixture's one wallet");

   grant.caps.clear();
   grant.caps.insert("wallet.write.shield_to".to_owned());
   fixture.store().insert(profile);

   let list = request(
      fixture.port,
      "POST",
      "/mcp",
      &[("Authorization", &auth)],
      &call(2, "tools/list", json!({})),
      None,
   )
   .await;
   let names = tool_names(&list);

   assert!(
      names.contains(&"railgun_shield_to".to_owned()),
      "{names:?}"
   );
   assert!(
      !names.contains(&"railgun_shield".to_owned()),
      "{names:?}"
   );

   // And the narrow tool is refused under the wide switch rather than run.
   let refused = call_tool(
      &fixture,
      "railgun_shield",
      json!({"wallet": WALLET, "chain": 1}),
   )
   .await;

   assert_eq!(error_code(&refused), Some("NOT_GRANTED"));
}

#[tokio::test]
async fn an_unknown_tool_is_a_protocol_error_rather_than_a_tool_error() {
   let fixture = Fixture::start(true).await;

   let reply = request(
      fixture.port,
      "POST",
      "/mcp",
      &[(
         "Authorization",
         &format!("Bearer {}", fixture.token),
      )],
      &call(
         1,
         "tools/call",
         // A name no build has: `tx_send` stood here until the money tools existed, and a name that
         // becomes real turns this into a test of the gate instead.
         json!({"name": "wallet_drain", "arguments": {}}),
      ),
      None,
   )
   .await;

   assert_eq!(reply.status, 200);
   assert!(reply.body.pointer("/result").is_none());
   assert_eq!(reply.error_code(), Some(-32602));
}

#[tokio::test]
async fn a_notification_is_accepted_without_an_answer() {
   let fixture = Fixture::start(true).await;

   let reply = request(
      fixture.port,
      "POST",
      "/mcp",
      &[(
         "Authorization",
         &format!("Bearer {}", fixture.token),
      )],
      &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string(),
      None,
   )
   .await;

   assert_eq!(reply.status, 202);
   assert_eq!(reply.body, Value::Null);
}

#[tokio::test]
async fn the_resources_follow_the_grant() {
   let fixture = Fixture::start(true).await;
   let auth = format!("Bearer {}", fixture.token);

   let list = request(
      fixture.port,
      "POST",
      "/mcp",
      &[("Authorization", &auth)],
      &call(1, "resources/list", json!({})),
      None,
   )
   .await;

   let uris: Vec<&str> = list
      .body
      .pointer("/result/resources")
      .and_then(Value::as_array)
      .expect("a resource list")
      .iter()
      .filter_map(|resource| resource["uri"].as_str())
      .collect();

   assert_eq!(
      uris,
      ["zeus://profile", "zeus://permissions", "zeus://wallets"]
   );

   let wallets = request(
      fixture.port,
      "POST",
      "/mcp",
      &[("Authorization", &auth)],
      &call(
         2,
         "resources/read",
         json!({"uri": "zeus://wallets"}),
      ),
      None,
   )
   .await;

   assert!(
      wallets
         .body
         .pointer("/result/contents/0/text")
         .and_then(Value::as_str)
         .is_some_and(|text| text.contains("0x1111111111111111111111111111111111111111"))
   );

   let unknown = request(
      fixture.port,
      "POST",
      "/mcp",
      &[("Authorization", &auth)],
      &call(
         3,
         "resources/read",
         json!({"uri": "zeus://secrets"}),
      ),
      None,
   )
   .await;

   assert_eq!(unknown.error_code(), Some(-32602));
}

#[tokio::test]
async fn a_legacy_ping_answers_and_a_modern_one_does_not() {
   let fixture = Fixture::start(true).await;
   let auth = format!("Bearer {}", fixture.token);

   let legacy = request(
      fixture.port,
      "POST",
      "/mcp",
      &[("Authorization", &auth)],
      &call(1, "ping", json!({})),
      None,
   )
   .await;

   assert_eq!(legacy.status, 200);
   assert_eq!(legacy.body.pointer("/result"), Some(&json!({})));

   let modern = request(
      fixture.port,
      "POST",
      "/mcp",
      &[
         ("Authorization", &auth),
         ("MCP-Protocol-Version", MODERN_VERSION),
         ("Mcp-Method", "ping"),
      ],
      &call(2, "ping", json!({"_meta": modern_meta()})),
      None,
   )
   .await;

   assert_eq!(modern.error_code(), Some(-32601));
}

#[tokio::test]
async fn a_stopped_server_refuses_on_a_connection_it_already_had() {
   let fixture = Fixture::start(true).await;
   let auth = format!("Bearer {}", fixture.token);

   // A harness that keeps its connection alive is the one case a stop cannot answer by closing the
   // listener, so it is the case worth pinning: the first request proves the connection works, the
   // second proves the switch reaches it.
   let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", fixture.port))
      .await
      .expect("a connection");

   let first = exchange(
      &mut stream,
      fixture.port,
      &auth,
      &call(1, "tools/list", json!({})),
   )
   .await;

   assert_eq!(first.status, 200);

   fixture.server.stop();

   let second = exchange(
      &mut stream,
      fixture.port,
      &auth,
      &call(2, "tools/list", json!({})),
   )
   .await;

   assert_eq!(second.status, 503);
   assert_eq!(
      second.body.pointer("/error/code").and_then(Value::as_str),
      Some("AGENT_SERVER_STOPPED")
   );
}

/// One request on a connection that stays open, and exactly one answer read back.
async fn exchange(
   stream: &mut tokio::net::TcpStream,
   port: u16,
   authorization: &str,
   body: &str,
) -> Reply {
   let head = format!(
      "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: {authorization}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
      body.len()
   );

   let _ = stream.write_all(head.as_bytes()).await;
   let _ = stream.write_all(body.as_bytes()).await;

   read_one(stream).await
}

async fn read_one(stream: &mut tokio::net::TcpStream) -> Reply {
   let mut buffer = Vec::new();
   let mut chunk = [0u8; 4096];

   loop {
      if let Some(end) = head_end(&buffer) {
         let head = String::from_utf8_lossy(&buffer[..end]).to_string();

         let length = head
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
            .and_then(|(_, value)| value.trim().parse::<usize>().ok())
            .unwrap_or(0);

         if buffer.len() >= end + 4 + length {
            return parse(&buffer[..end + 4 + length]);
         }
      }

      match stream.read(&mut chunk).await {
         Ok(0) | Err(_) => return parse(&buffer),
         Ok(read) => buffer.extend_from_slice(&chunk[..read]),
      }
   }
}

fn head_end(buffer: &[u8]) -> Option<usize> {
   buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

#[tokio::test]
async fn a_malformed_body_is_a_parse_error() {
   let fixture = Fixture::start(true).await;

   let reply = request(
      fixture.port,
      "POST",
      "/mcp",
      &[(
         "Authorization",
         &format!("Bearer {}", fixture.token),
      )],
      "{not json",
      None,
   )
   .await;

   assert_eq!(reply.status, 400);
   assert_eq!(reply.error_code(), Some(-32700));
}

#[tokio::test]
async fn the_rate_limit_answers_with_a_wait() {
   let fixture = Fixture::start(true).await;
   let auth = format!("Bearer {}", fixture.token);

   let mut refused = None;

   for id in 0..(zeus_mcp::limit::CALLS_PER_WINDOW + 5) {
      let reply = request(
         fixture.port,
         "POST",
         "/mcp",
         &[("Authorization", &auth)],
         &call(u64::from(id), "tools/list", json!({})),
         None,
      )
      .await;

      if reply.status == 429 {
         refused = Some(reply);
         break;
      }
   }

   let refused = refused.expect("the budget runs out");
   assert_eq!(refused.header("retry-after"), Some("1"));
   assert!(refused.body.pointer("/error/retry_after_ms").and_then(Value::as_u64).is_some());

   // The budget is per credential, so a second harness that pairs still has its own.
   let other = AgentProfile::new("second harness", 0);
   fixture.store().insert(other.clone());
   let token = pair(fixture.port, &other.id).await.expect("the second harness pairs");

   let reply = request(
      fixture.port,
      "POST",
      "/mcp",
      &[("Authorization", &format!("Bearer {token}"))],
      &call(1, "tools/list", json!({})),
      None,
   )
   .await;

   assert_eq!(reply.status, 200);
}

#[tokio::test]
async fn two_servers_hold_ports_of_their_own_and_a_stop_releases_one() {
   workspace();

   let first = Fixture::start(true).await;
   let second = Fixture::start(true).await;
   let port = second.port;

   assert_eq!(
      first.server.status(),
      ServerStatus::Running { port: first.port }
   );
   assert_ne!(
      first.port, port,
      "two listeners cannot share a port"
   );

   second.server.stop();
   assert_eq!(second.server.status(), ServerStatus::Stopped);

   // Closing the listener is the aborted task's last act, and an abort lands on the runtime's next
   // pass, so the socket can take a tick to come back — but nothing else may hold it.
   let mut released = None;

   for _ in 0..50 {
      match std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)) {
         Ok(listener) => {
            released = Some(listener);
            break;
         }
         Err(_) => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
      }
   }

   let _released = released.expect("the stopped listener releases its port");
}

/// The read capabilities the fixture's one wallet can hold.
const READ_CAPS: &[&str] = &[
   "wallet.read.portfolio",
   "wallet.read.names",
   "wallet.read.history",
   "wallet.read.approvals",
   "wallet.read.private",
];

/// The global screens the read surface answers for.
const READ_SCREENS: &[&str] = &[
   "settings.wallets.read",
   "settings.general.read",
   "settings.security.read",
   "settings.networks.read",
   "settings.contacts.read",
   "settings.railgun.read",
   "settings.unshield.read",
   "settings.pools.read",
   "settings.dapps.read",
];

/// The fixture's wallet, as every request names it.
const WALLET: &str = "0x1111111111111111111111111111111111111111";

/// A tool call, as a harness writes it.
async fn call_tool(fixture: &Fixture, name: &str, arguments: Value) -> Reply {
   request(
      fixture.port,
      "POST",
      "/mcp",
      &[(
         "Authorization",
         &format!("Bearer {}", fixture.token),
      )],
      &call(
         1,
         "tools/call",
         json!({"name": name, "arguments": arguments}),
      ),
      None,
   )
   .await
}

/// The tool names one list answer carries.
fn tool_names(reply: &Reply) -> Vec<String> {
   reply
      .body
      .pointer("/result/tools")
      .and_then(Value::as_array)
      .map(|tools| {
         tools
            .iter()
            .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
            .collect()
      })
      .unwrap_or_default()
}

/// The data of a successful tool answer.
fn data(reply: &Reply) -> &Value {
   reply
      .body
      .pointer("/result/structuredContent/data")
      .expect("a successful tool answer carries data")
}

/// The error code of a refused tool answer.
fn error_code(reply: &Reply) -> Option<&str> {
   reply
      .body
      .pointer("/result/structuredContent/error/code")
      .and_then(Value::as_str)
}

#[tokio::test]
async fn the_read_surface_is_scoped_to_the_grant() {
   // A profile with nothing granted sees the two meta tools and the four settings tools — no wallet
   // tool, because the wallet read is itself a grant. The settings surface is listed anyway: which
   // screen a call names is the argument's answer, so it cannot be scoped by a static capability.
   let bare = Fixture::with(&[], &[]).await;
   let list = request(
      bare.port,
      "POST",
      "/mcp",
      &[("Authorization", &format!("Bearer {}", bare.token))],
      &call(1, "tools/list", json!({})),
      None,
   )
   .await;

   assert_eq!(
      tool_names(&list),
      [
         "agent_activity",
         "settings_describe",
         "settings_get",
         "settings_list",
         "settings_set",
         "zeus_help",
         "zeus_status"
      ]
   );

   // Granted everything the read surface needs, it is the whole surface. `settings_set` is in it
   // because a settings call names its screen as an argument, and it still refuses per screen.
   let fixture = Fixture::with(READ_CAPS, READ_SCREENS).await;
   let list = request(
      fixture.port,
      "POST",
      "/mcp",
      &[(
         "Authorization",
         &format!("Bearer {}", fixture.token),
      )],
      &call(1, "tools/list", json!({})),
      None,
   )
   .await;

   assert_eq!(
      tool_names(&list),
      [
         "agent_activity",
         "approvals_list",
         "contacts_list",
         "dapps_list",
         "delegate_status",
         "networks_list",
         "pools_list",
         "portfolio_get",
         "quote_swap",
         "railgun_status",
         "settings_describe",
         "settings_get",
         "settings_list",
         "settings_set",
         "token_balance",
         "tx_get",
         "tx_history",
         "wallet_get",
         "wallet_list",
         "zeus_help",
         "zeus_status"
      ]
   );
}

#[tokio::test]
async fn every_read_tool_answers_for_a_granted_profile() {
   let fixture = Fixture::with(READ_CAPS, READ_SCREENS).await;
   let address: Address = WALLET.parse().expect("the fixture's address");

   // One recorded transaction, so the history tools answer a row rather than an empty shape.
   let transaction = TransactionRich {
      chain: 1,
      block: 42,
      hash: TxHash::repeat_byte(9),
      timestamp: TimeStamp::Seconds(1_700_000_000),
      value_sent: NumericValue::parse_to_wei("1.5", 6),
      ..Default::default()
   };
   fixture
      .ctx
      .tx_db()
      .add_tx(1, address, transaction)
      .expect("the history records the transaction");

   // No node answers in this fixture, so the delegation check is told it ran a moment ago.
   fixture.ctx.write(|ctx| {
      ctx.delegated_wallets.last_check.insert((1, address), u64::MAX);
   });

   // A token the list already carries, so the balance read needs no node: this fixture has none.
   let token = ERC20Token::from_components(
      1,
      Address::repeat_byte(0x5c),
      "USDC",
      "USD Coin",
      6,
      U256::from(1_000_000_000_000u64),
   );

   fixture.ctx.write(|ctx| ctx.currency_db.insert_token(1, token.clone()));

   let hash = format!("{:#x}", TxHash::repeat_byte(9));

   let calls: Vec<(&str, Value)> = vec![
      ("wallet_list", json!({})),
      ("wallet_get", json!({"wallet": WALLET})),
      ("portfolio_get", json!({"wallet": WALLET})),
      (
         "token_balance",
         json!({"wallet": WALLET, "chain": 1, "token": format!("{:#x}", token.address)}),
      ),
      (
         "tx_history",
         json!({"wallet": WALLET, "chain": 1}),
      ),
      ("tx_get", json!({"wallet": WALLET, "hash": hash})),
      ("approvals_list", json!({"wallet": WALLET})),
      ("railgun_status", json!({"wallet": WALLET})),
      (
         "delegate_status",
         json!({"wallet": WALLET, "chain": 1}),
      ),
      ("contacts_list", json!({})),
      ("networks_list", json!({})),
      ("pools_list", json!({})),
      ("dapps_list", json!({})),
      ("settings_list", json!({})),
      ("settings_get", json!({"screen": "general"})),
      ("settings_get", json!({"screen": "security"})),
      ("settings_get", json!({"screen": "networks"})),
      ("settings_get", json!({"screen": "railgun"})),
      ("settings_get", json!({"screen": "contacts"})),
      ("settings_get", json!({"screen": "pools"})),
      ("settings_get", json!({"screen": "dapps"})),
      ("settings_get", json!({"screen": "wallets"})),
      ("agent_activity", json!({})),
   ];

   for (name, arguments) in calls {
      let reply = call_tool(&fixture, name, arguments).await;

      assert_eq!(reply.status, 200, "{name}");
      assert_eq!(
         reply.body.pointer("/result/isError"),
         None,
         "{name} refused: {}",
         reply.body
      );
      assert!(
         data(&reply).is_object(),
         "{name} did not answer an object"
      );
   }

   // The row the history tools answer names the recorded block and carries an exact amount: the raw
   // integer as a string, the readable form beside it, and the token's own decimals.
   let history = call_tool(
      &fixture,
      "tx_history",
      json!({"wallet": WALLET, "chain": 1}),
   )
   .await;
   let rows = data(&history)["transactions"].as_array().expect("a transaction list");

   assert_eq!(rows.len(), 1);
   assert_eq!(rows[0]["block"], 42);
   assert_eq!(rows[0]["value"]["raw"], "1500000");
   assert!(rows[0]["value"]["amount"].is_string());
   assert_eq!(
      rows[0]["value"]["decimals"], 18,
      "a row whose event names no token falls back to the native decimals"
   );
   assert!(rows[0]["value"]["usd"]["known"].is_boolean());
   assert_eq!(rows[0]["fee"]["decimals"], 18);
   assert!(
      rows[0]["timestamp"].as_u64().is_some(),
      "a row carries the instant it landed"
   );
}

#[tokio::test]
async fn the_activity_tool_answers_its_own_credential_and_nobody_else_s() {
   let fixture = Fixture::with(&[], &[]).await;

   // One refusal this credential caused, and one entry another credential recorded.
   let refused = call_tool(&fixture, "wallet_list", json!({})).await;
   assert_eq!(error_code(&refused), Some("NOT_GRANTED"));

   let other = AgentProfile::new("another harness", 0);
   fixture.ctx.agent_audit().record(AuditEntry::new(
      &other,
      "tx_send",
      "wallet.write.send",
      1,
   ));

   let reply = call_tool(&fixture, "agent_activity", json!({"limit": 5})).await;

   assert_eq!(
      reply.body.pointer("/result/isError"),
      None,
      "{}",
      reply.body
   );

   let answer = data(&reply);

   assert_eq!(answer["count"], 1, "{answer}");
   assert_eq!(answer["matching"], 1);
   assert_eq!(answer["entries"][0]["tool"], "wallet_list");
   assert_eq!(answer["entries"][0]["decision"], "denied");
   assert_eq!(answer["entries"][0]["denial"], "NOT_GRANTED");
   assert!(
      !answer.to_string().contains("another harness"),
      "a second credential's work is never this one's answer: {answer}"
   );

   // The window is theirs: a limit above the ceiling is the model's to fix, not a silent clamp.
   let refused = call_tool(&fixture, "agent_activity", json!({"limit": 500})).await;
   assert_eq!(error_code(&refused), Some("VALIDATION"));
}

#[tokio::test]
async fn a_read_tool_without_its_capability_names_the_switch() {
   let fixture = Fixture::with(&[], &["settings.wallets.read"]).await;

   let reply = call_tool(
      &fixture,
      "portfolio_get",
      json!({"wallet": WALLET}),
   )
   .await;

   assert_eq!(
      reply.body.pointer("/result/isError").and_then(Value::as_bool),
      Some(true)
   );
   assert_eq!(error_code(&reply), Some("NOT_GRANTED"));

   let message = reply
      .body
      .pointer("/result/structuredContent/error/message")
      .and_then(Value::as_str)
      .unwrap_or_default();

   assert!(
      message.contains("wallet.read.portfolio"),
      "{message}"
   );
}

#[tokio::test]
async fn a_token_no_portfolio_tracks_still_answers_its_balance() {
   let fixture = Fixture::with(READ_CAPS, READ_SCREENS).await;
   let owner: Address = WALLET.parse().expect("the fixture's address");

   let token = ERC20Token::from_components(
      1,
      Address::repeat_byte(0x5c),
      "USDC",
      "USD Coin",
      6,
      U256::from(1_500_000u64),
   );

   // The list carries the token, so describing it costs no node; the portfolio does not carry it, and the
   // balance is already known — which is exactly the case this tool exists for.
   fixture.ctx.write(|ctx| ctx.currency_db.insert_token(1, token.clone()));

   fixture
      .ctx
      .balance_manager()
      .insert_token_balance(1, owner, U256::from(1_500_000u64), &token);

   let reply = call_tool(
      &fixture,
      "token_balance",
      json!({"wallet": WALLET, "chain": 1, "token": format!("{:#x}", token.address)}),
   )
   .await;

   assert_eq!(
      reply.body.pointer("/result/isError"),
      None,
      "{}",
      reply.body
   );

   let answer = data(&reply);

   assert_eq!(answer["balance"]["raw"], "1500000");
   assert_eq!(answer["balance"]["amount"], "1.5");
   assert_eq!(answer["balance"]["decimals"], 6);
   assert_eq!(
      answer["token"]["address"],
      format!("{:#x}", token.address)
   );
   assert_eq!(
      answer["tracked"]["in_portfolio"], false,
      "{answer}"
   );
   assert_eq!(answer["tracked"]["in_currency_db"], true);
   assert_eq!(
      answer["balance"]["usd"]["known"], false,
      "no pool prices this token, and zero is not a price"
   );

   assert_eq!(
      reply.body.pointer("/result/structuredContent/warnings"),
      Some(&json!([])),
      "the balance was known, so nothing has to be warned about"
   );

   // An address no node can describe is refused rather than answered as a zero balance.
   let refused = call_tool(
      &fixture,
      "token_balance",
      json!({"wallet": WALLET, "chain": 1, "token": "0x00000000000000000000000000000000000000cc"}),
   )
   .await;

   assert_eq!(
      error_code(&refused),
      Some("NETWORK"),
      "{}",
      refused.body
   );
}

#[tokio::test]
async fn a_token_is_added_to_a_portfolio_and_to_the_list_it_is_read_through() {
   let fixture = Fixture::with(&["wallet.write.portfolio"], &[]).await;
   fixture.with_wallet_state_key();

   let owner: Address = WALLET.parse().expect("the fixture's address");

   let token = ERC20Token::from_components(
      1,
      Address::repeat_byte(0x5c),
      "USDC",
      "USD Coin",
      6,
      U256::from(1_000_000_000_000u64),
   );

   // The list already carries the token, so the add needs no node; the portfolio does not.
   fixture.ctx.write(|ctx| ctx.currency_db.insert_token(1, token.clone()));

   let reply = call_tool(
      &fixture,
      "portfolio_add_token",
      json!({"wallet": WALLET, "chain": 1, "token": format!("{:#x}", token.address)}),
   )
   .await;

   assert_eq!(
      reply.body.pointer("/result/isError"),
      None,
      "{}",
      reply.body
   );

   let answer = data(&reply);

   assert_eq!(answer["added"], true);
   assert_eq!(answer["tracked"]["in_portfolio"], true);
   assert_eq!(answer["tracked"]["in_currency_db"], true);
   assert!(
      fixture.ctx.get_portfolio(1, owner).has_token(&token),
      "the portfolio the app reads back carries the token"
   );

   // A second call is not a second row, and it says so rather than pretending it added anything.
   let again = call_tool(
      &fixture,
      "portfolio_add_token",
      json!({"wallet": WALLET, "chain": 1, "token": format!("{:#x}", token.address)}),
   )
   .await;

   assert_eq!(data(&again)["added"], false, "{}", again.body);
   assert_eq!(
      fixture.ctx.get_portfolio(1, owner).tokens().len(),
      1
   );

   // A chain that cannot describe the address stores nothing, in either list.
   let refused = call_tool(
      &fixture,
      "portfolio_add_token",
      json!({"wallet": WALLET, "chain": 1, "token": "0x00000000000000000000000000000000000000cc"}),
   )
   .await;

   assert_eq!(
      error_code(&refused),
      Some("NETWORK"),
      "{}",
      refused.body
   );
   assert_eq!(
      fixture.ctx.get_portfolio(1, owner).tokens().len(),
      1
   );
}

#[tokio::test]
async fn a_token_is_added_to_the_list_without_touching_a_wallet() {
   let fixture = Fixture::with_writes(&[], &[], &["settings.currencies.write"]).await;
   fixture.with_wallet_state_key();

   let owner: Address = WALLET.parse().expect("the fixture's address");

   let token = ERC20Token::from_components(
      1,
      Address::repeat_byte(0x5c),
      "USDC",
      "USD Coin",
      6,
      U256::from(1_000_000_000_000u64),
   );

   fixture.ctx.write(|ctx| ctx.currency_db.insert_token(1, token.clone()));

   let reply = call_tool(
      &fixture,
      "currency_add",
      json!({"chain": 1, "token": format!("{:#x}", token.address)}),
   )
   .await;

   assert_eq!(
      reply.body.pointer("/result/isError"),
      None,
      "{}",
      reply.body
   );

   let answer = data(&reply);

   assert_eq!(
      answer["token"]["address"],
      format!("{:#x}", token.address)
   );
   assert_eq!(
      answer["added"], false,
      "the list already carried it, so the answer says nothing was added"
   );
   assert!(
      !fixture.ctx.get_portfolio(1, owner).has_token(&token),
      "the list is not a portfolio: no wallet gained the token"
   );

   let unknown: Address = "0x00000000000000000000000000000000000000cc".parse().expect("an address");

   let refused = call_tool(
      &fixture,
      "currency_add",
      json!({"chain": 1, "token": format!("{unknown:#x}")}),
   )
   .await;

   assert_eq!(
      error_code(&refused),
      Some("NETWORK"),
      "{}",
      refused.body
   );
   assert!(
      fixture.ctx.read(|ctx| ctx.currency_db.get_erc20_token(1, unknown)).is_none(),
      "a refusal stores nothing"
   );
}

#[tokio::test]
async fn the_token_tools_are_refused_without_their_own_switch() {
   let fixture = Fixture::with(&[], &[]).await;
   let token = "0x00000000000000000000000000000000000000a1";

   for (name, arguments) in [
      (
         "currency_add",
         json!({"chain": 1, "token": token}),
      ),
      (
         "portfolio_add_token",
         json!({"wallet": WALLET, "chain": 1, "token": token}),
      ),
      (
         "token_balance",
         json!({"wallet": WALLET, "chain": 1, "token": token}),
      ),
   ] {
      let reply = call_tool(&fixture, name, arguments).await;

      assert_eq!(
         reply.body.pointer("/result/isError").and_then(Value::as_bool),
         Some(true),
         "{name} answered without its switch: {}",
         reply.body
      );
      assert_eq!(error_code(&reply), Some("NOT_GRANTED"), "{name}");
   }
}

#[tokio::test]
async fn an_ungranted_wallet_is_not_found_on_the_global_tools() {
   let fixture = Fixture::with(&[], &["settings.wallets.read"]).await;

   let reply = call_tool(
      &fixture,
      "delegate_status",
      json!({"wallet": "0x2222222222222222222222222222222222222222"}),
   )
   .await;

   assert_eq!(error_code(&reply), Some("NOT_FOUND"));

   let message = reply
      .body
      .pointer("/result/structuredContent/error/message")
      .and_then(Value::as_str)
      .unwrap_or_default();

   assert!(message.contains("0x2222"), "{message}");
}

#[tokio::test]
async fn a_locked_vault_refuses_every_tool_but_status() {
   let fixture = Fixture::with(READ_CAPS, READ_SCREENS).await;

   // The auto-lock timer fired: the server is still up, and every read and every write is refused.
   fixture.ctx.write(|ctx| ctx.locked = true);

   let calls: Vec<(&str, Value)> = vec![
      ("wallet_list", json!({})),
      ("wallet_get", json!({"wallet": WALLET})),
      ("portfolio_get", json!({"wallet": WALLET})),
      ("tx_history", json!({"wallet": WALLET})),
      (
         "tx_get",
         json!({"wallet": WALLET, "hash": format!("{:#x}", TxHash::repeat_byte(1))}),
      ),
      ("approvals_list", json!({"wallet": WALLET})),
      ("railgun_status", json!({"wallet": WALLET})),
      ("delegate_status", json!({"wallet": WALLET})),
      ("contacts_list", json!({})),
      ("networks_list", json!({})),
      ("pools_list", json!({})),
      ("dapps_list", json!({})),
      ("settings_list", json!({})),
      ("settings_get", json!({"screen": "general"})),
      ("settings_describe", json!({"screen": "general"})),
      (
         "settings_set",
         json!({"screen": "general", "patch": {"check_for_updates": true}}),
      ),
      (
         "networks_set_rpc",
         json!({"chain": 1, "url": "https://example.invalid", "action": "add"}),
      ),
   ];

   for (name, arguments) in calls {
      let reply = call_tool(&fixture, name, arguments).await;
      assert_eq!(error_code(&reply), Some("VAULT_LOCKED"), "{name}");
   }

   // Status is the one answer that still works: it is how a harness learns *why* everything else fails.
   let status = call_tool(&fixture, "zeus_status", json!({})).await;

   assert_eq!(status.body.pointer("/result/isError"), None);
   assert_eq!(
      data(&status)["vault"]["unlocked"],
      false,
      "status is still answered while locked, and says the wallet is not open"
   );
}

#[tokio::test]
async fn a_settings_screen_needs_its_own_switch() {
   let fixture = Fixture::with(&[], &["settings.wallets.read"]).await;

   let refused = call_tool(
      &fixture,
      "settings_get",
      json!({"screen": "general"}),
   )
   .await;
   assert_eq!(error_code(&refused), Some("NOT_GRANTED"));

   // An unknown screen is not a grant refusal at all: this build has no values for it, so it is not
   // found.
   let missing = call_tool(
      &fixture,
      "settings_get",
      json!({"screen": "nowhere"}),
   )
   .await;
   assert_eq!(error_code(&missing), Some("NOT_FOUND"));
}

#[tokio::test]
async fn a_settings_write_lands_and_is_audited() {
   let fixture = Fixture::with_writes(
      &[],
      &["settings.general.read"],
      &["settings.general.write"],
   )
   .await;

   let reply = call_tool(
      &fixture,
      "settings_set",
      json!({"screen": "general", "patch": {"check_for_updates": true}}),
   )
   .await;

   assert_eq!(
      reply.body.pointer("/result/isError"),
      None,
      "{}",
      reply.body
   );
   assert_eq!(data(&reply)["screen"], "general");
   assert_eq!(
      data(&reply)["changed"],
      json!(["check_for_updates"])
   );
   assert_eq!(
      data(&reply)["values"]["check_for_updates"],
      true,
      "the answer carries the screen as it stands now"
   );

   // An allowed write is on the ring, not only a refused one.
   let tail = fixture.ctx.agent_audit().tail(10);
   let entry = tail.last().expect("an audit entry");

   assert_eq!(entry.tool, "settings_set");
   assert_eq!(entry.capability, "settings.general.write");
   assert_eq!(
      entry.decision,
      zeus_core::agent::AuditDecision::Allowed
   );
   // The row says which field moved: a capability alone cannot tell a ceiling from a chain switched off.
   assert_eq!(
      entry.detail.as_deref(),
      Some("changed check_for_updates"),
      "the ring carries what the answer carried"
   );
}

#[tokio::test]
async fn a_settings_write_that_changes_nothing_says_so() {
   let fixture = Fixture::with_writes(
      &[],
      &["settings.general.read"],
      &["settings.general.write"],
   )
   .await;

   // The store behind this screen is the workspace's own file, so the test reads what is there and writes
   // the other value: which one it starts on depends on the order the suite runs in.
   let stored = call_tool(
      &fixture,
      "settings_get",
      json!({"screen": "general"}),
   )
   .await;
   let held = data(&stored)["values"]["minimize_to_tray"]
      .as_bool()
      .expect("the flag the screen answers");
   let wanted = !held;

   let first = call_tool(
      &fixture,
      "settings_set",
      json!({"screen": "general", "patch": {"minimize_to_tray": wanted}}),
   )
   .await;

   assert_eq!(
      data(&first)["changed"],
      json!(["minimize_to_tray"]),
      "a value the file does not hold yet is a write"
   );

   let rows = fixture.ctx.agent_audit().tail(10).len();

   // The same value again is not a write: nothing changed, so nothing is announced or recorded.
   let second = call_tool(
      &fixture,
      "settings_set",
      json!({"screen": "general", "patch": {"minimize_to_tray": wanted}}),
   )
   .await;

   assert_eq!(
      second.body.pointer("/result/isError"),
      None,
      "{}",
      second.body
   );
   assert_eq!(
      data(&second)["changed"],
      json!([]),
      "a patch that names the value already stored changed nothing"
   );
   assert_eq!(
      fixture.ctx.agent_audit().tail(10).len(),
      rows,
      "a write that changed nothing leaves no row"
   );

   // Put the file back, so the rest of the suite sees what it saw before this test ran.
   call_tool(
      &fixture,
      "settings_set",
      json!({"screen": "general", "patch": {"minimize_to_tray": held}}),
   )
   .await;
}

#[tokio::test]
async fn a_settings_write_needs_its_own_switch() {
   let fixture = Fixture::with(&[], &["settings.general.read"]).await;

   let reply = call_tool(
      &fixture,
      "settings_set",
      json!({"screen": "general", "patch": {"check_for_updates": true}}),
   )
   .await;

   assert_eq!(error_code(&reply), Some("NOT_GRANTED"));

   let message = reply
      .body
      .pointer("/result/structuredContent/error/message")
      .and_then(Value::as_str)
      .unwrap_or_default();

   assert!(
      message.contains("settings.general.write"),
      "{message}"
   );
}

#[tokio::test]
async fn a_patch_field_the_screen_does_not_have_is_a_validation_error() {
   let fixture = Fixture::with_writes(
      &[],
      &["settings.general.read"],
      &["settings.general.write"],
   )
   .await;

   let reply = call_tool(
      &fixture,
      "settings_set",
      json!({"screen": "general", "patch": {"fetch_prices": true}}),
   )
   .await;

   assert_eq!(error_code(&reply), Some("VALIDATION"));

   let message = reply
      .body
      .pointer("/result/structuredContent/error/message")
      .and_then(Value::as_str)
      .unwrap_or_default();

   assert!(message.contains("fetch_prices"), "{message}");
}

#[tokio::test]
async fn a_runtime_field_names_the_call_it_belongs_to() {
   let fixture = Fixture::with_writes(
      &[],
      &["settings.security.read"],
      &["settings.security.write"],
   )
   .await;

   let reply = call_tool(
      &fixture,
      "settings_set",
      json!({"screen": "security", "patch": {"privacy_mode": true}}),
   )
   .await;

   assert_eq!(error_code(&reply), Some("VALIDATION"));

   let message = reply
      .body
      .pointer("/result/structuredContent/error/message")
      .and_then(Value::as_str)
      .unwrap_or_default();

   assert!(message.contains("per call"), "{message}");
}

#[tokio::test]
async fn a_screen_with_no_writer_is_refused_as_read_only() {
   let fixture = Fixture::with_writes(
      &[],
      &["settings.pools.read"],
      &["settings.pools.write"],
   )
   .await;

   let reply = call_tool(
      &fixture,
      "settings_set",
      json!({"screen": "pools", "patch": {}}),
   )
   .await;

   // A screen that exists and has no writer is not a wrong identifier: NOT_FOUND's hint sends the caller
   // looking for a name it typed correctly, so the refusal is UNSUPPORTED with a hint that says the
   // arguments are fine and this build has no writer for that screen.
   assert_eq!(error_code(&reply), Some("UNSUPPORTED"));

   let message = reply
      .body
      .pointer("/result/structuredContent/error/message")
      .and_then(Value::as_str)
      .unwrap_or_default();

   assert!(message.contains("read-only"), "{message}");

   let hint = reply
      .body
      .pointer("/result/structuredContent/error/hint")
      .and_then(Value::as_str)
      .unwrap_or_default();

   assert!(
      hint.contains("no writer"),
      "the hint must not send the caller looking for a wrong name: {hint}"
   );
}

#[tokio::test]
async fn a_settings_description_names_the_fields_an_agent_may_not_write() {
   let fixture = Fixture::with(&[], &["settings.general.read"]).await;

   let reply = call_tool(
      &fixture,
      "settings_describe",
      json!({"screen": "general"}),
   )
   .await;

   assert_eq!(
      reply.body.pointer("/result/isError"),
      None,
      "{}",
      reply.body
   );

   let described = data(&reply);

   assert_eq!(described["writable"], true);
   assert_eq!(
      described["schema"]["properties"]["fetch_asset_images"]["type"],
      "boolean"
   );
   // The endpoint has no switch to write, and the field is marked read-only so a model does not
   // read it as one more flag it may try.
   assert_eq!(
      described["schema"]["properties"]["agent_server"]["readOnly"], true,
      "the server's own switch is not a field of the patch"
   );
   assert!(
      described["closed"]
         .as_array()
         .expect("a closed list")
         .iter()
         .any(|entry| entry["field"] == "agent_server")
   );
}

#[tokio::test]
async fn settings_list_says_which_screens_this_build_can_write() {
   let fixture = Fixture::with(&[], &["settings.general.read"]).await;

   let reply = call_tool(&fixture, "settings_list", json!({})).await;
   let screens = data(&reply)["screens"].as_array().expect("a screen list");

   let row = |name: &str| {
      screens
         .iter()
         .find(|screen| screen["screen"] == name)
         .cloned()
         .unwrap_or_else(|| panic!("{name} is missing from the list"))
   };

   let general = row("general");
   assert_eq!(
      general["writable"], true,
      "this build writes general"
   );
   assert_eq!(general["write"], false, "the grant does not");

   for name in ["railgun", "unshield"] {
      assert_eq!(
         row(name)["writable"],
         true,
         "this build writes {name}"
      );
   }

   let pools = row("pools");
   assert_eq!(
      pools["writable"], false,
      "no writer for pools: adding one is an action, not a patch"
   );
   assert_eq!(
      pools["read"], false,
      "and its read switch is not granted either"
   );
}

#[tokio::test]
async fn a_confirm_each_profile_is_asked_before_a_settings_write() {
   let fixture = Fixture::with_writes(
      &[],
      &["settings.general.read"],
      &["settings.general.write"],
   )
   .await;
   fixture.ask_before_every_change();

   let reply = call_tool(
      &fixture,
      "settings_set",
      json!({"screen": "general", "patch": {"check_for_updates": true}}),
   )
   .await;

   // No window is attached in this test, so the prompt cannot be drawn. The write must not happen on an
   // assumed answer: the profile asked to be asked, and nothing answered.
   assert_eq!(error_code(&reply), Some("USER_ACTION_REQUIRED"));
   assert!(!fixture.ctx.read(|ctx| ctx.misc_config.check_for_updates()));

   let tail = fixture.ctx.agent_audit().tail(10);
   let entry = tail.last().expect("an audit entry");

   assert_eq!(entry.denial.as_deref(), Some("NO_UI"));
}

#[tokio::test]
async fn a_networks_patch_saves_through_the_client_settings() {
   let fixture = Fixture::with_writes(
      &[],
      &["settings.networks.read"],
      &["settings.networks.write"],
   )
   .await;

   let reply = call_tool(
      &fixture,
      "settings_set",
      json!({"screen": "networks", "patch": {"concurrency": 5}}),
   )
   .await;

   assert_eq!(
      reply.body.pointer("/result/isError"),
      None,
      "{}",
      reply.body
   );
   assert_eq!(data(&reply)["changed"], json!(["concurrency"]));
   assert_eq!(fixture.ctx.get_client_manager().concurrency(), 5);
}

#[tokio::test]
async fn a_resource_follows_the_grant_and_the_templates_are_published() {
   let uri = format!("zeus://wallet/{WALLET}/portfolio");

   let bare = Fixture::with(&[], &[]).await;
   let refused = request(
      bare.port,
      "POST",
      "/mcp",
      &[("Authorization", &format!("Bearer {}", bare.token))],
      &call(1, "resources/read", json!({"uri": uri})),
      None,
   )
   .await;

   assert_eq!(refused.error_code(), Some(-32602));

   let templates = request(
      bare.port,
      "POST",
      "/mcp",
      &[("Authorization", &format!("Bearer {}", bare.token))],
      &call(2, "resources/templates/list", json!({})),
      None,
   )
   .await;

   let templates = templates
      .body
      .pointer("/result/resourceTemplates")
      .and_then(Value::as_array)
      .expect("a template list");

   // A template is a promise that a URI of that shape answers, so a profile with nothing granted is not
   // handed one it could only ever be refused from.
   assert_eq!(templates.len(), 0, "{templates:?}");

   // Granted, the same URI answers the same document portfolio_get would.
   let fixture = Fixture::with(READ_CAPS, READ_SCREENS).await;
   let granted = request(
      fixture.port,
      "POST",
      "/mcp",
      &[(
         "Authorization",
         &format!("Bearer {}", fixture.token),
      )],
      &call(1, "resources/read", json!({"uri": uri})),
      None,
   )
   .await;

   assert_eq!(granted.status, 200);

   let text = granted
      .body
      .pointer("/result/contents/0/text")
      .and_then(Value::as_str)
      .expect("the document as text");

   let document: Value = serde_json::from_str(text).expect("the document is JSON");
   assert_eq!(document["wallet"], WALLET);

   let screen = request(
      fixture.port,
      "POST",
      "/mcp",
      &[(
         "Authorization",
         &format!("Bearer {}", fixture.token),
      )],
      &call(
         2,
         "resources/read",
         json!({"uri": "zeus://settings/general"}),
      ),
      None,
   )
   .await;

   assert_eq!(screen.status, 200);

   // And with the caps in hand, every family is published again: four of the four this build serves.
   let published = request(
      fixture.port,
      "POST",
      "/mcp",
      &[(
         "Authorization",
         &format!("Bearer {}", fixture.token),
      )],
      &call(3, "resources/templates/list", json!({})),
      None,
   )
   .await;

   let published = published
      .body
      .pointer("/result/resourceTemplates")
      .and_then(Value::as_array)
      .expect("a template list");

   assert_eq!(published.len(), 4);
}

#[tokio::test]
async fn a_railgun_patch_is_saved_for_the_next_launch() {
   let fixture = Fixture::with_writes(
      &[],
      &["settings.railgun.read"],
      &["settings.railgun.write"],
   )
   .await;
   fixture.with_wallet_state_key();

   let reply = call_tool(
      &fixture,
      "settings_set",
      json!({"screen": "railgun", "patch": {"syncer_concurrency": 3}}),
   )
   .await;

   assert_eq!(
      reply.body.pointer("/result/isError"),
      None,
      "{}",
      reply.body
   );
   assert_eq!(
      data(&reply)["changed"],
      json!(["syncer_concurrency"])
   );
   assert_eq!(
      data(&reply)["values"]["syncer_concurrency"],
      3,
      "the answer carries the screen as it stands now"
   );
   assert_eq!(
      fixture.ctx.read(|ctx| ctx.railgun_config.rpc_syncer_concurrency()),
      3
   );

   // The file a restart reads, not only the copy in memory.
   let saved = std::fs::read_to_string(workspace().join("data").join("railgun_config.json"))
      .expect("the saved config");

   assert!(
      saved.contains("\"rpc_syncer_concurrency\":3"),
      "{saved}"
   );
}

#[tokio::test]
async fn an_unshield_bundler_url_is_saved_and_answered_as_a_host() {
   let fixture = Fixture::with_writes(
      &[],
      &["settings.unshield.read"],
      &["settings.unshield.write"],
   )
   .await;
   fixture.with_wallet_state_key();

   let url = "https://bundler.example/v1/1/rpc?apikey=secret";

   let reply = call_tool(
      &fixture,
      "settings_set",
      json!({"screen": "unshield", "patch": {"bundler_url": url}}),
   )
   .await;

   assert_eq!(
      reply.body.pointer("/result/isError"),
      None,
      "{}",
      reply.body
   );
   assert_eq!(data(&reply)["changed"], json!(["bundler_url"]));
   assert_eq!(
      data(&reply)["values"]["bundler"]["host"],
      "bundler.example",
      "the answer names the host, which is the part without the key"
   );

   let answer = data(&reply).to_string();
   assert!(!answer.contains("apikey"), "{answer}");

   assert_eq!(fixture.ctx.bundler_url().url, url);
   assert!(workspace().join("data").join("bundler_url.data").exists());
}

#[tokio::test]
async fn an_endpoint_can_be_disabled_mev_protected_and_removed() {
   let fixture = Fixture::with_writes(
      &[],
      &["settings.networks.read"],
      &["settings.networks.write"],
   )
   .await;
   fixture.with_wallet_state_key();

   // Zeus ships endpoints for Ethereum; acting on one of them keeps this test off the network.
   let url = fixture
      .ctx
      .get_client_manager()
      .get_rpcs(1)
      .keys()
      .next()
      .expect("a built-in endpoint")
      .to_string();

   let reply = call_tool(
      &fixture,
      "networks_set_rpc",
      json!({"chain": 1, "url": url, "action": "disable"}),
   )
   .await;

   assert_eq!(
      reply.body.pointer("/result/isError"),
      None,
      "{}",
      reply.body
   );
   assert_eq!(data(&reply)["endpoint"]["enabled"], false);

   let reply = call_tool(
      &fixture,
      "networks_set_rpc",
      json!({"chain": 1, "url": url, "action": "mev_protect", "value": true}),
   )
   .await;

   assert_eq!(data(&reply)["endpoint"]["mev_protect"], true);

   let reply = call_tool(
      &fixture,
      "networks_set_rpc",
      json!({"chain": 1, "url": url, "action": "remove"}),
   )
   .await;

   assert_eq!(
      reply.body.pointer("/result/isError"),
      None,
      "{}",
      reply.body
   );
   assert!(
      !fixture.ctx.get_client_manager().get_rpcs(1).contains_key(url.as_str()),
      "the endpoint is gone from the live set"
   );

   // A write that landed is on the ring, whatever it changed.
   let entry = fixture.ctx.agent_audit().tail(10).last().cloned().expect("an audit entry");

   assert_eq!(entry.tool, "networks_set_rpc");
   assert_eq!(entry.capability, "settings.networks.write");
   assert_eq!(
      entry.decision,
      zeus_core::agent::AuditDecision::Allowed
   );
}

#[tokio::test]
async fn an_endpoint_change_needs_the_networks_write_switch() {
   let fixture = Fixture::with(&[], &["settings.networks.read"]).await;

   let reply = call_tool(
      &fixture,
      "networks_set_rpc",
      json!({"chain": 1, "url": "https://example.invalid", "action": "add"}),
   )
   .await;

   assert_eq!(error_code(&reply), Some("NOT_GRANTED"));

   let message = reply
      .body
      .pointer("/result/structuredContent/error/message")
      .and_then(Value::as_str)
      .unwrap_or_default();

   assert!(
      message.contains("settings.networks.write"),
      "{message}"
   );
}

#[tokio::test]
async fn adding_an_endpoint_that_is_already_listed_is_refused_first() {
   let fixture = Fixture::with_writes(&[], &[], &["settings.networks.write"]).await;

   let url = fixture
      .ctx
      .get_client_manager()
      .get_rpcs(1)
      .keys()
      .next()
      .expect("a built-in endpoint")
      .to_string();

   let before = fixture.ctx.get_client_manager().get_rpcs(1).len();

   let reply = call_tool(
      &fixture,
      "networks_set_rpc",
      json!({"chain": 1, "url": url, "action": "add"}),
   )
   .await;

   // Refused before a connection is attempted: re-adding would replace a record the user set up,
   // health readings included.
   assert_eq!(error_code(&reply), Some("VALIDATION"));
   assert_eq!(
      fixture.ctx.get_client_manager().get_rpcs(1).len(),
      before
   );
}

// --- the binary's own screens, through the port --------------------------------------------------

/// The three screens whose types live in the binary, as a double.
///
/// The real implementation is `crate::agent::screens`, which this crate cannot name. This double answers
/// the same records and keeps the keyboard screen's values in memory, so a test can watch a patch go
/// through the port and read the screen back afterwards.
#[derive(Clone)]
struct FakeOps {
   state: Arc<Mutex<FakeState>>,
}

#[derive(Default)]
struct FakeState {
   keyboard: Value,
   /// Every patch the port was asked to apply, in order.
   applied: Vec<(String, Value)>,
   /// Every application-menu change the port was asked for, in order.
   desktop: Vec<bool>,
   /// When set, the installer has nothing to install, so a test can prove the flag is not stored anyway.
   desktop_fails: bool,
   /// Every pool the port was asked to add, in order.
   pools: Vec<PoolRequest>,
   /// The answer the port gives a pool request, when a test sets one.
   pool_refusal: Option<PoolError>,
   /// Every window the port was asked to open, in order.
   windows: Vec<Handback>,
   /// How many pairing windows the port was asked to draw.
   pairing_windows: usize,
   /// When set, no window can be opened.
   windows_fail: bool,
   /// Every send the port was asked for, in order.
   sends: Vec<SendRequest>,
   /// Every NFT send the port was asked for, in order.
   nft_sends: Vec<NftSendRequest>,
   /// Every revoke the port was asked for, in order.
   revokes: Vec<RevokeRequest>,
   /// The refusal the port gives a send, when a test sets one.
   send_refusal: Option<ExecError>,
   /// Every delegation the port was asked for, in order.
   delegations: Vec<DelegateRequest>,
   /// Every swap the port was asked for, in order.
   swaps: Vec<SwapRequest>,
   /// Every bridge the port was asked for, in order.
   bridges: Vec<BridgeRequest>,
   /// Every shield the port was asked for, in order.
   shields: Vec<ShieldRequest>,
   /// Every unshield the port was asked for, in order.
   unshields: Vec<UnshieldRequest>,
   /// Every note merge the port was asked for, in order.
   merges: Vec<MergeNotesRequest>,
   /// Every quote the port was asked for, in order.
   quotes: Vec<QuoteRequest>,
   /// Every address the port was asked to screen, in order.
   screened: Vec<(u64, Address)>,
   /// When set, the screen refuses, which is what a chain that cannot be read looks like.
   screen_fails: bool,
   /// The bundler URL the double says the app has stored.
   bundler: Option<String>,
}

impl FakeOps {
   fn new() -> Self {
      let state = FakeState {
         keyboard: json!({
             "bindings": [
                 {"action": "next_region", "binding": "F6", "key": "F6", "chord": "plain", "default": true},
             ],
         }),
         ..Default::default()
      };

      Self {
         state: Arc::new(Mutex::new(state)),
      }
   }

   fn applied(&self) -> Vec<(String, Value)> {
      self.state.lock().expect("the double").applied.clone()
   }

   fn desktop_calls(&self) -> Vec<bool> {
      self.state.lock().expect("the double").desktop.clone()
   }

   fn refuse_desktop(&self) {
      self.state.lock().expect("the double").desktop_fails = true;
   }

   fn pools(&self) -> Vec<PoolRequest> {
      self.state.lock().expect("the double").pools.clone()
   }

   fn refuse_pool(&self, error: PoolError) {
      self.state.lock().expect("the double").pool_refusal = Some(error);
   }

   fn windows(&self) -> Vec<Handback> {
      self.state.lock().expect("the double").windows.clone()
   }

   fn pairing_windows(&self) -> usize {
      self.state.lock().expect("the double").pairing_windows
   }

   fn fail_windows(&self) {
      self.state.lock().expect("the double").windows_fail = true;
   }

   fn sends(&self) -> Vec<SendRequest> {
      self.state.lock().expect("the double").sends.clone()
   }

   fn nft_sends(&self) -> Vec<NftSendRequest> {
      self.state.lock().expect("the double").nft_sends.clone()
   }

   fn revokes(&self) -> Vec<RevokeRequest> {
      self.state.lock().expect("the double").revokes.clone()
   }

   fn refuse_send(&self, error: ExecError) {
      self.state.lock().expect("the double").send_refusal = Some(error);
   }

   fn delegations(&self) -> Vec<DelegateRequest> {
      self.state.lock().expect("the double").delegations.clone()
   }

   fn swaps(&self) -> Vec<SwapRequest> {
      self.state.lock().expect("the double").swaps.clone()
   }

   fn bridges(&self) -> Vec<BridgeRequest> {
      self.state.lock().expect("the double").bridges.clone()
   }

   fn unshields(&self) -> Vec<UnshieldRequest> {
      self.state.lock().expect("the double").unshields.clone()
   }

   fn merges(&self) -> Vec<MergeNotesRequest> {
      self.state.lock().expect("the double").merges.clone()
   }

   fn quotes(&self) -> Vec<QuoteRequest> {
      self.state.lock().expect("the double").quotes.clone()
   }

   fn screened(&self) -> Vec<(u64, Address)> {
      self.state.lock().expect("the double").screened.clone()
   }

   /// A destination chain nobody can read, which is what the bridge must refuse.
   fn unreadable_destination(&self) {
      self.state.lock().expect("the double").screen_fails = true;
   }

   fn store_bundler(&self, url: &str) {
      self.state.lock().expect("the double").bundler = Some(url.to_owned());
   }
}

impl AgentOps for FakeOps {
   fn app_info(&self) -> AppInfo {
      AppInfo {
         version: "0.0.0-fake".to_owned(),
      }
   }

   fn confirm_pairing(
      &self,
      _profile: &str,
      _client: &str,
      _identity: &str,
   ) -> OpsFuture<'_, PairDecision> {
      // The binary's stand-in always approves: the window it would draw is the app's, so a double that
      // answered "no" would make the approval path untestable rather than convenient. It counts them,
      // because "does a second ask draw a second window" is the question a stuck agent answers.
      self.state.lock().expect("the double").pairing_windows += 1;

      Box::pin(async { PairDecision::Approved })
   }

   fn bin_screens(&self) -> Vec<BinScreen> {
      let state = self.state.lock().expect("the double");

      vec![
         BinScreen {
            name: "appearance",
            read: "settings.appearance.read",
            write: "settings.appearance.write",
            values: json!({"hold_to_confirm": false}),
            schema: json!({"type": "object", "additionalProperties": false}),
            closed: Vec::new(),
         },
         BinScreen {
            name: "bridge",
            read: "settings.bridge.read",
            write: "settings.bridge.write",
            // The URL never leaves the process: an answer carries its host.
            values: json!({"api": {"host": "across.to", "default": true, "use_api": true}}),
            schema: json!({"type": "object", "additionalProperties": false}),
            closed: Vec::new(),
         },
         BinScreen {
            name: "keyboard",
            read: "settings.keyboard.read",
            write: "settings.keyboard.write",
            values: state.keyboard.clone(),
            schema: json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {"bindings": {"type": "array"}},
            }),
            closed: vec![Closed {
               field: "capture",
               runtime: true,
               why: "the page hands the keyboard over while it records one, so a write names the chord \
                     it wants instead",
            }],
         },
      ]
   }

   fn apply_bin_screen(&self, name: &str, patch: &Value) -> Result<Applied, SettingsError> {
      if name != "keyboard" {
         return Err(SettingsError::refused(format!(
            "the {name} screen is not written by this double"
         )));
      }

      let bindings = patch.get("bindings").and_then(Value::as_array).ok_or_else(|| {
         SettingsError::invalid(
            "the patch is not one the keyboard screen takes: bindings is required",
         )
      })?;

      if bindings.iter().any(|entry| entry.get("key").is_none()) {
         return Err(SettingsError::invalid("a binding needs a key"));
      }

      // An empty patch changes nothing, and the real screen says so too.
      if bindings.is_empty() {
         return Ok(Applied::none());
      }

      let mut state = self.state.lock().expect("the double");
      state.keyboard = json!({"bindings": bindings});
      state.applied.push((name.to_owned(), patch.clone()));

      Ok(Applied {
         changed: vec!["bindings"],
      })
   }

   fn set_desktop_integration(&self, on: bool) -> Result<(), String> {
      let mut state = self.state.lock().expect("the double");
      state.desktop.push(on);

      if state.desktop_fails {
         return Err("the double cannot install a menu entry".to_owned());
      }

      Ok(())
   }

   fn add_pool(&self, request: PoolRequest) -> OpsFuture<'_, Result<Value, PoolError>> {
      let refusal = {
         let mut state = self.state.lock().expect("the double");
         state.pools.push(request);
         state.pool_refusal.clone()
      };

      Box::pin(async move {
         if let Some(error) = refusal {
            return Err(error);
         }

         // The row the pool list would build for this pool: the tests below read it back.
         Ok(json!({
             "chain": request.chain,
             "id": "0x00000000000000000000000000000000000000000000000000000000000000aa",
             "address": "0x0000000000000000000000000000000000000001",
             "dex": match request.version {
                 PoolVersion::V2 => "uniswap_v2",
                 PoolVersion::V3 => "uniswap_v3",
                 PoolVersion::V4 => "uniswap_v4",
             },
             "fee": request.fee,
             "token0": {"address": format!("{:#x}", request.token_a)},
             "token1": {"address": format!("{:#x}", request.token_b)},
         }))
      })
   }

   fn open_handback(&self, handback: Handback) -> Result<(), String> {
      let mut state = self.state.lock().expect("the double");
      state.windows.push(handback);

      if state.windows_fail {
         return Err("the double has no window to open".to_owned());
      }

      Ok(())
   }
}

#[tokio::test]
async fn a_binary_screen_is_listed_described_and_read_through_the_port() {
   let fixture = Fixture::with_port(
      &[],
      &["settings.keyboard.read"],
      &[],
      Arc::new(FakeOps::new()),
   )
   .await;

   let list = call_tool(&fixture, "settings_list", json!({})).await;
   let rows = data(&list)["screens"].as_array().cloned().expect("the list");

   let keyboard = rows
      .iter()
      .find(|row| row["screen"] == "keyboard")
      .expect("the port's keyboard screen is listed beside the core ones");

   assert_eq!(keyboard["read"], true);
   assert_eq!(keyboard["write"], false);
   assert_eq!(
      keyboard["writable"], true,
      "the port said it writes this screen, so the list says so too"
   );

   // A screen the grant does not read is still listed: its values are simply not reachable.
   let bridge = rows
      .iter()
      .find(|row| row["screen"] == "bridge")
      .expect("the port's bridge screen");

   assert_eq!(bridge["read"], false);
   assert_eq!(bridge["writable"], true);

   let get = call_tool(
      &fixture,
      "settings_get",
      json!({"screen": "keyboard"}),
   )
   .await;
   assert_eq!(data(&get)["screen"], "keyboard");
   assert_eq!(
      data(&get)["values"]["bindings"][0]["binding"],
      "F6"
   );

   let describe = call_tool(
      &fixture,
      "settings_describe",
      json!({"screen": "keyboard"}),
   )
   .await;

   assert_eq!(data(&describe)["writable"], true);
   assert_eq!(
      data(&describe)["capability"],
      "settings.keyboard.write"
   );
   assert_eq!(data(&describe)["closed"][0]["field"], "capture");
   assert_eq!(data(&describe)["closed"][0]["runtime"], true);

   // A read the grant does not hold names the switch, the same way a core screen does.
   let refused = call_tool(
      &fixture,
      "settings_get",
      json!({"screen": "bridge"}),
   )
   .await;
   assert_eq!(error_code(&refused), Some("NOT_GRANTED"));
}

#[tokio::test]
async fn the_settings_resource_answers_a_binary_screen() {
   let ops = Arc::new(FakeOps::new());

   let fixture = Fixture::with_port(&[], &["settings.keyboard.read"], &[], ops).await;

   // The template promises "the values settings_get answers for one screen", so a screen the port serves
   // is a document of this family too — not an unknown resource.
   let reply = request(
      fixture.port,
      "POST",
      "/mcp",
      &[(
         "Authorization",
         &format!("Bearer {}", fixture.token),
      )],
      &call(
         1,
         "resources/read",
         json!({"uri": "zeus://settings/keyboard"}),
      ),
      None,
   )
   .await;

   assert_eq!(reply.status, 200, "{}", reply.body);

   let text = reply
      .body
      .pointer("/result/contents/0/text")
      .and_then(Value::as_str)
      .expect("the document as text");

   let document: Value = serde_json::from_str(text).expect("the document is JSON");

   assert_eq!(document["screen"], "keyboard");
   assert_eq!(document["values"]["bindings"][0]["key"], "F6");
}

#[tokio::test]
async fn a_binary_screen_is_written_through_the_port_and_audited() {
   let ops = Arc::new(FakeOps::new());

   let fixture = Fixture::with_port(
      &[],
      &["settings.keyboard.read"],
      &["settings.keyboard.write"],
      ops.clone(),
   )
   .await;

   let reply = call_tool(
      &fixture,
      "settings_set",
      json!({
          "screen": "keyboard",
          "patch": {"bindings": [{"action": "next_region", "key": "F7", "chord": "plain"}]},
      }),
   )
   .await;

   assert_eq!(
      reply.body.pointer("/result/isError"),
      None,
      "{}",
      reply.body
   );
   assert_eq!(data(&reply)["changed"], json!(["bindings"]));
   assert_eq!(
      data(&reply)["values"]["bindings"][0]["key"],
      "F7",
      "the answer carries the screen as the port reads it now"
   );

   let applied = ops.applied();
   assert_eq!(applied.len(), 1, "one call, one write");
   assert_eq!(applied[0].0, "keyboard");

   let tail = fixture.ctx.agent_audit().tail(10);
   let entry = tail.last().expect("an audit entry");

   assert_eq!(entry.tool, "settings_set");
   assert_eq!(entry.capability, "settings.keyboard.write");
   assert_eq!(
      entry.decision,
      zeus_core::agent::AuditDecision::Allowed
   );
}

#[tokio::test]
async fn a_binary_screen_write_needs_its_own_switch() {
   let ops = Arc::new(FakeOps::new());

   let fixture = Fixture::with_port(&[], &["settings.keyboard.read"], &[], ops.clone()).await;

   let reply = call_tool(
      &fixture,
      "settings_set",
      json!({"screen": "keyboard", "patch": {"bindings": []}}),
   )
   .await;

   assert_eq!(error_code(&reply), Some("NOT_GRANTED"));
   assert!(
      ops.applied().is_empty(),
      "nothing reached the port"
   );
}

#[tokio::test]
async fn a_binary_screen_refusal_is_the_ports_own_sentence() {
   let fixture = Fixture::with_port(
      &[],
      &["settings.keyboard.read"],
      &["settings.keyboard.write"],
      Arc::new(FakeOps::new()),
   )
   .await;

   let reply = call_tool(
      &fixture,
      "settings_set",
      json!({"screen": "keyboard", "patch": {"bindings": [{"action": "next_region"}]}}),
   )
   .await;

   assert_eq!(error_code(&reply), Some("VALIDATION"));

   let message = reply
      .body
      .pointer("/result/structuredContent/error/message")
      .and_then(Value::as_str)
      .unwrap_or_default();

   assert!(
      message.contains("a binding needs a key"),
      "{message}"
   );
}

#[tokio::test]
async fn a_binary_screen_write_is_asked_about_when_every_change_is() {
   let ops = Arc::new(FakeOps::new());

   let fixture = Fixture::with_port(
      &[],
      &["settings.keyboard.read"],
      &["settings.keyboard.write"],
      ops.clone(),
   )
   .await;

   fixture.ask_before_every_change();

   let reply = call_tool(
      &fixture,
      "settings_set",
      json!({"screen": "keyboard", "patch": {"bindings": []}}),
   )
   .await;

   assert_eq!(error_code(&reply), Some("USER_ACTION_REQUIRED"));
   assert!(
      ops.applied().is_empty(),
      "a prompt nobody can answer does not write"
   );
}

#[tokio::test]
async fn the_desktop_entry_is_installed_before_the_flag_is_stored() {
   let ops = Arc::new(FakeOps::new());

   let fixture = Fixture::with_port(
      &[],
      &["settings.general.read"],
      &["settings.general.write"],
      ops.clone(),
   )
   .await;

   let reply = call_tool(
      &fixture,
      "settings_set",
      json!({"screen": "general", "patch": {"desktop_integration": true}}),
   )
   .await;

   assert_eq!(
      reply.body.pointer("/result/isError"),
      None,
      "{}",
      reply.body
   );
   assert_eq!(ops.desktop_calls(), vec![true]);
   assert_eq!(
      data(&reply)["values"]["desktop_integration"],
      true
   );

   // A host that cannot install refuses the write, and the file keeps saying what it said before.
   ops.refuse_desktop();

   let refused = call_tool(
      &fixture,
      "settings_set",
      json!({"screen": "general", "patch": {"desktop_integration": false}}),
   )
   .await;

   assert_eq!(error_code(&refused), Some("INTERNAL"));

   let values = call_tool(
      &fixture,
      "settings_get",
      json!({"screen": "general"}),
   )
   .await;

   assert_eq!(
      data(&values)["values"]["desktop_integration"],
      true,
      "the flag the earlier write stored is untouched"
   );
}

// --- the verb tools: one call each, over the same gate and the same port ---------------------------

#[tokio::test]
async fn a_pool_is_added_through_the_port_and_audited() {
   let ops = Arc::new(FakeOps::new());
   let fixture = Fixture::with_port(&[], &[], &["settings.pools.write"], ops.clone()).await;

   let reply = call_tool(
      &fixture,
      "pools_add",
      json!({
          "chain": 1,
          "version": "v3",
          "token_a": "0x4200000000000000000000000000000000000006",
          "token_b": "0x0000000000000000000000000000000000000000",
          "fee": 3000,
      }),
   )
   .await;

   assert_eq!(
      reply.body.pointer("/result/isError"),
      None,
      "{}",
      reply.body
   );
   assert_eq!(data(&reply)["pool"]["fee"], 3000);

   let asked = ops.pools();
   assert_eq!(asked.len(), 1, "one call, one lookup");
   assert_eq!(asked[0].chain, 1);
   assert_eq!(asked[0].version, PoolVersion::V3);
   assert_eq!(asked[0].fee, 3000);

   let tail = fixture.ctx.agent_audit().tail(10);
   let entry = tail.last().expect("an audit entry");

   assert_eq!(entry.tool, "pools_add");
   assert_eq!(entry.capability, "settings.pools.write");
   assert_eq!(entry.decision, AuditDecision::Allowed);
}

#[tokio::test]
async fn adding_a_pool_needs_its_own_switch() {
   let ops = Arc::new(FakeOps::new());
   let fixture = Fixture::with_port(&[], &[], &[], ops.clone()).await;

   let reply = call_tool(
      &fixture,
      "pools_add",
      json!({
          "chain": 1,
          "version": "v2",
          "token_a": "0x4200000000000000000000000000000000000006",
          "token_b": "0x0000000000000000000000000000000000000000",
      }),
   )
   .await;

   assert_eq!(error_code(&reply), Some("NOT_GRANTED"));
   assert!(
      ops.pools().is_empty(),
      "nothing reaches the lookup"
   );
}

#[tokio::test]
async fn a_pool_the_chain_has_not_got_is_unsupported_and_an_unreachable_node_is_network() {
   for (error, expected) in [
      (
         PoolError::Refused("No V2 pool exists for this pair".to_owned()),
         "UNSUPPORTED",
      ),
      (
         PoolError::Network("the node closed the connection".to_owned()),
         "NETWORK",
      ),
   ] {
      let ops = Arc::new(FakeOps::new());
      ops.refuse_pool(error);

      let fixture = Fixture::with_port(&[], &[], &["settings.pools.write"], ops.clone()).await;

      let reply = call_tool(
         &fixture,
         "pools_add",
         json!({
             "chain": 1,
             "version": "v2",
             "token_a": "0x4200000000000000000000000000000000000006",
             "token_b": "0x0000000000000000000000000000000000000000",
         }),
      )
      .await;

      assert_eq!(
         error_code(&reply),
         Some(expected),
         "{}",
         reply.body
      );
   }
}

#[tokio::test]
async fn the_wallet_import_form_is_opened_and_the_call_hands_back() {
   let ops = Arc::new(FakeOps::new());
   let fixture = Fixture::with_port(
      &[],
      &[],
      &["settings.wallets.import"],
      ops.clone(),
   )
   .await;

   let reply = call_tool(
      &fixture,
      "wallets_import",
      json!({"kind": "mnemonic"}),
   )
   .await;

   assert_eq!(error_code(&reply), Some("USER_ACTION_REQUIRED"));
   assert_eq!(
      ops.windows(),
      vec![Handback::WalletImport { mnemonic: true }],
      "the phrase form, on the tab the caller asked for"
   );

   let tail = fixture.ctx.agent_audit().tail(10);
   let entry = tail.last().expect("an audit entry");

   assert_eq!(entry.capability, "settings.wallets.import");
   assert_eq!(entry.decision, AuditDecision::NeedsUser);
}

#[tokio::test]
async fn the_data_page_is_opened_for_an_import() {
   let ops = Arc::new(FakeOps::new());
   let fixture = Fixture::with_port(&[], &[], &["settings.data.write"], ops.clone()).await;

   let reply = call_tool(&fixture, "data_import", json!({})).await;

   assert_eq!(error_code(&reply), Some("USER_ACTION_REQUIRED"));
   assert_eq!(ops.windows(), vec![Handback::DataImport]);

   // A host with no window refuses instead of pretending the page is up.
   ops.fail_windows();

   let refused = call_tool(&fixture, "data_import", json!({})).await;
   assert_eq!(error_code(&refused), Some("INTERNAL"));
}

#[tokio::test]
async fn an_export_writes_a_zip_into_the_grants_folder() {
   let fixture = Fixture::with_writes(&[], &[], &["settings.data.write"]).await;

   // One catalogued file, so the archive is not empty.
   let dir = workspace();
   std::fs::create_dir_all(dir.join("data")).expect("the data directory");
   std::fs::write(dir.join("data").join("theme.json"), b"{}").expect("a catalogued file");

   let folder = std::env::temp_dir().join(format!("zeus-export-{}", std::process::id()));
   fixture.with_export_dir(&folder);

   let reply = call_tool(&fixture, "data_export", json!({})).await;

   assert_eq!(
      reply.body.pointer("/result/isError"),
      None,
      "{}",
      reply.body
   );

   let path = data(&reply)["path"].as_str().expect("the archive's path");
   assert!(
      std::path::Path::new(path).exists(),
      "{path} was written where the grant points"
   );
   assert!(data(&reply)["files"].as_u64().unwrap_or(0) >= 1);

   let tail = fixture.ctx.agent_audit().tail(10);
   assert_eq!(
      tail.last().expect("an audit entry").tool,
      "data_export"
   );
}

#[tokio::test]
async fn an_export_without_a_folder_hands_back() {
   let fixture = Fixture::with_writes(&[], &[], &["settings.data.write"]).await;

   let reply = call_tool(&fixture, "data_export", json!({})).await;

   assert_eq!(error_code(&reply), Some("USER_ACTION_REQUIRED"));
   assert!(
      reply.body.pointer("/result/structuredContent/error/hint").is_some(),
      "the answer says what to do about it"
   );
}

#[tokio::test]
async fn the_data_screen_lists_what_a_backup_would_carry() {
   let fixture = Fixture::with(&[], &["settings.data.read"]).await;

   let reply = call_tool(
      &fixture,
      "settings_get",
      json!({"screen": "data"}),
   )
   .await;

   assert_eq!(
      reply.body.pointer("/result/isError"),
      None,
      "{}",
      reply.body
   );
   assert_eq!(data(&reply)["screen"], "data");

   let values = &data(&reply)["values"];

   assert!(
      values["files"].is_array(),
      "the catalogue is answered"
   );
   assert!(
      values["trees"]
         .as_array()
         .is_some_and(|trees| trees.iter().any(|tree| tree["tree"] == "railgun")),
      "the optional trees are reported"
   );
}

#[tokio::test]
async fn a_contact_added_through_the_verb_leaves_one_row() {
   let fixture = Fixture::with_writes(&[], &[], &["settings.contacts.write"]).await;
   fixture.with_wallet_state_key();

   let added = call_tool(
      &fixture,
      "contacts_add",
      json!({"name": "Bob", "address": "0x00000000000000000000000000000000000000b2"}),
   )
   .await;

   assert_eq!(
      added.body.pointer("/result/isError"),
      None,
      "{}",
      added.body
   );

   // The handler records the write itself, so the gate in front of the call must not add a second row:
   // one call is one row, as it is for settings_set.
   let tail = fixture.ctx.agent_audit().tail(10);

   let rows: Vec<&str> = tail
      .iter()
      .filter(|entry| entry.tool == "contacts_add")
      .map(|entry| entry.capability.as_str())
      .collect();

   assert_eq!(
      rows,
      vec!["settings.contacts.write"],
      "one call, one row"
   );
}

#[tokio::test]
async fn a_contact_is_added_renamed_and_removed() {
   let fixture = Fixture::with_writes(&[], &[], &["settings.contacts.write"]).await;
   fixture.with_wallet_state_key();

   let address = "0x00000000000000000000000000000000000000a1";

   let added = call_tool(
      &fixture,
      "contacts_add",
      json!({"name": "Alice", "address": address}),
   )
   .await;

   assert_eq!(
      added.body.pointer("/result/isError"),
      None,
      "{}",
      added.body
   );
   assert_eq!(data(&added)["changed"], json!(["add"]));

   let renamed = call_tool(
      &fixture,
      "contacts_add",
      json!({"name": "Alicia", "address": address}),
   )
   .await;

   assert_eq!(
      data(&renamed)["changed"],
      json!(["rename"]),
      "an address already in the book is renamed"
   );

   let contacts = fixture.ctx.contacts();
   assert_eq!(contacts.len(), 1);
   assert_eq!(contacts[0].name, "Alicia");

   // A rename cannot rewrite the zk address: only the label moves.
   let refused = call_tool(
      &fixture,
      "contacts_add",
      json!({"name": "X", "address": address, "zk_address": "zk1"}),
   )
   .await;

   assert_eq!(error_code(&refused), Some("VALIDATION"));

   let removed = call_tool(
      &fixture,
      "contacts_remove",
      json!({"address": address}),
   )
   .await;

   assert_eq!(data(&removed)["changed"], json!(["remove"]));
   assert!(fixture.ctx.contacts().is_empty());

   let tail = fixture.ctx.agent_audit().tail(10);
   assert!(
      tail
         .iter()
         .any(|entry| entry.tool == "contacts_remove" && entry.decision == AuditDecision::Allowed),
      "the removal is on the ring"
   );
}

#[tokio::test]
async fn a_connected_site_is_disconnected() {
   let fixture = Fixture::with_writes(&[], &[], &["settings.dapps.write"]).await;

   fixture.ctx.connect_dapp("app.example".to_owned());

   let reply = call_tool(
      &fixture,
      "dapps_disconnect",
      json!({"origin": "app.example"}),
   )
   .await;

   assert_eq!(
      reply.body.pointer("/result/isError"),
      None,
      "{}",
      reply.body
   );
   assert_eq!(data(&reply)["connected"], false);
   assert!(!fixture.ctx.is_dapp_connected("app.example"));

   // An origin that is not connected is not a write: there is nothing to forget.
   let missing = call_tool(
      &fixture,
      "dapps_disconnect",
      json!({"origin": "evil.example"}),
   )
   .await;

   assert_eq!(error_code(&missing), Some("NOT_FOUND"));
}

#[tokio::test]
async fn deriving_a_wallet_refuses_a_count_outside_the_bound() {
   let fixture = Fixture::with_writes(&[], &[], &["settings.wallets.derive"]).await;

   let too_many = call_tool(&fixture, "wallets_derive", json!({"count": 6})).await;
   assert_eq!(error_code(&too_many), Some("VALIDATION"));

   let named = call_tool(
      &fixture,
      "wallets_derive",
      json!({"count": 2, "name": "Savings"}),
   )
   .await;
   assert_eq!(error_code(&named), Some("VALIDATION"));
}

#[tokio::test]
async fn a_wallet_that_cannot_be_sealed_is_refused_rather_than_added() {
   // There is no vault file in this working directory and no unlock behind it, so the seal has nothing
   // to write. The derivation itself is the app's own code; what this proves is the answer: a store that
   // refuses is reported, and the wallet the vault refused is not in the app's list afterwards.
   let fixture = Fixture::with_writes(&[], &[], &["settings.wallets.derive"]).await;

   let reply = call_tool(
      &fixture,
      "wallets_derive",
      json!({"count": 1, "name": "Savings"}),
   )
   .await;

   assert_eq!(error_code(&reply), Some("INTERNAL"));

   assert!(
      fixture
         .ctx
         .get_all_wallets_info()
         .iter()
         .all(|wallet| wallet.name() != "Savings"),
      "a derivation that could not be sealed adds nothing"
   );
}

/// One transaction, as the double's flows answer them: a hash, a chain and an outcome.
fn answered() -> TransactionRich {
   TransactionRich {
      hash: TxHash::repeat_byte(0x77),
      chain: 1,
      success: true,
      ..Default::default()
   }
}

impl TxFlows for FakeOps {
   fn swap(
      &self,
      _env: AgentEnv,
      request: SwapRequest,
   ) -> TxFuture<'_, Result<TransactionRich, ExecError>> {
      self.state.lock().expect("the double").swaps.push(request);

      Box::pin(async { Ok(answered()) })
   }

   fn bridge(
      &self,
      _env: AgentEnv,
      request: BridgeRequest,
   ) -> TxFuture<'_, Result<TransactionRich, ExecError>> {
      self.state.lock().expect("the double").bridges.push(request);

      Box::pin(async { Ok(answered()) })
   }

   fn shield(
      &self,
      _env: AgentEnv,
      request: ShieldRequest,
   ) -> TxFuture<'_, Result<TransactionRich, ExecError>> {
      self.state.lock().expect("the double").shields.push(request);

      Box::pin(async { Ok(answered()) })
   }

   fn unshield(
      &self,
      _env: AgentEnv,
      request: UnshieldRequest,
   ) -> TxFuture<'_, Result<TransactionRich, ExecError>> {
      self.state.lock().expect("the double").unshields.push(request);

      Box::pin(async { Ok(answered()) })
   }

   fn merge_notes(
      &self,
      _env: AgentEnv,
      request: MergeNotesRequest,
   ) -> TxFuture<'_, Result<TransactionRich, ExecError>> {
      self.state.lock().expect("the double").merges.push(request);

      Box::pin(async { Ok(answered()) })
   }

   fn quote(&self, request: QuoteRequest) -> QuoteFuture<'_> {
      self.state.lock().expect("the double").quotes.push(request);

      Box::pin(async {
         Ok(SwapQuote {
            amount_out: U256::from(2_000_000u64),
            decimals_out: 6,
            wrapped: false,
            steps: Vec::new(),
         })
      })
   }

   fn screen(&self, chain: ChainId, recipient: Address) -> TxFuture<'_, Result<(), ExecError>> {
      let refusal = {
         let mut state = self.state.lock().expect("the double");
         state.screened.push((chain.id(), recipient));
         state.screen_fails
      };

      Box::pin(async move {
         match refusal {
            true => Err(ExecError::Invalid(
               "Zeus could not check the recipient on the destination chain".to_owned(),
            )),
            false => Ok(()),
         }
      })
   }

   fn stored_bundler_url(&self) -> Option<String> {
      self.state.lock().expect("the double").bundler.clone()
   }

   fn send(
      &self,
      _env: AgentEnv,
      request: SendRequest,
   ) -> TxFuture<'_, Result<TransactionRich, ExecError>> {
      let refusal = {
         let mut state = self.state.lock().expect("the double");
         state.sends.push(request);
         state.send_refusal.clone()
      };

      Box::pin(async move {
         match refusal {
            Some(error) => Err(error),
            None => Ok(answered()),
         }
      })
   }

   fn send_nft(
      &self,
      _env: AgentEnv,
      request: NftSendRequest,
   ) -> TxFuture<'_, Result<TransactionRich, ExecError>> {
      self.state.lock().expect("the double").nft_sends.push(request);

      Box::pin(async { Ok(answered()) })
   }

   fn revoke(
      &self,
      _env: AgentEnv,
      request: RevokeRequest,
   ) -> TxFuture<'_, Result<TransactionRich, ExecError>> {
      self.state.lock().expect("the double").revokes.push(request);

      Box::pin(async { Ok(answered()) })
   }

   fn delegate(
      &self,
      _env: AgentEnv,
      request: DelegateRequest,
   ) -> TxFuture<'_, Result<TransactionRich, ExecError>> {
      self.state.lock().expect("the double").delegations.push(request);

      Box::pin(async { Ok(answered()) })
   }
}

// --- the money tools: the guard order, the port, and one action per call --------------------------

/// The fixture's one wallet, and two addresses the fixtures use.
const MONEY_WALLET: &str = "0x1111111111111111111111111111111111111111";
const MONEY_RECIPIENT: &str = "0xb0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0";
const MONEY_TOKEN: &str = "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48";

/// Let the profile's wallet spend the chain's own coin.
///
/// The allowlist is the envelope and it starts empty, so a granted send needs both halves: the capability
/// says the tool may run, the allowlist says what it may move.
fn allow_native(fixture: &Fixture) {
   let mut profile = fixture
      .ctx
      .agent_profiles()
      .profile(&fixture.profile)
      .expect("the fixture's profile");
   let wallet = profile.wallets.keys().next().copied().expect("a granted wallet");

   profile.wallets.get_mut(&wallet).expect("the grant").tokens = TokenScope::Allowlist {
      tokens: vec![TokenRef {
         chain: 1,
         address: Address::ZERO,
      }],
   };

   fixture.ctx.agent_profiles().insert(profile);
}

#[tokio::test]
async fn a_send_runs_through_the_port_and_is_recorded() {
   let ops = Arc::new(FakeOps::new());
   let fixture = Fixture::with_port(&["wallet.write.send"], &[], &[], ops.clone()).await;
   allow_native(&fixture);

   let reply = call_tool(
      &fixture,
      "tx_send",
      json!({"wallet": MONEY_WALLET, "chain": 1, "to": MONEY_RECIPIENT, "amount": "0.5"}),
   )
   .await;

   assert_eq!(
      reply.body.pointer("/result/isError"),
      None,
      "{}",
      reply.body
   );

   let asked = ops.sends();
   assert_eq!(asked.len(), 1, "one call, one send");
   assert_eq!(asked[0].chain, 1);
   assert_eq!(
      asked[0].token, None,
      "no token is the chain's own coin"
   );
   assert_eq!(asked[0].decimals, 18);
   assert_eq!(
      asked[0].amount,
      U256::from(500_000_000_000_000_000u64)
   );
   assert_eq!(format!("{:#x}", asked[0].to), MONEY_RECIPIENT);

   let answer = data(&reply);
   assert_eq!(
      answer["tx"]["hash"],
      format!("{:#x}", TxHash::repeat_byte(0x77))
   );
   assert_eq!(
      answer["policy"]["capability"],
      "wallet.write.send"
   );
   assert_eq!(answer["policy"]["decision"], "allowed");

   let tail = fixture.ctx.agent_audit().tail(10);
   let entry = tail.last().expect("a record of what was sent");

   assert_eq!(entry.tool, "tx_send");
   assert_eq!(entry.capability, "wallet.write.send");
   assert_eq!(entry.decision, AuditDecision::Allowed);
   assert_eq!(entry.tx_hash, Some(TxHash::repeat_byte(0x77)));
   assert_eq!(entry.chain, Some(1));
}

#[tokio::test]
async fn a_send_needs_its_own_switch() {
   let ops = Arc::new(FakeOps::new());
   let fixture = Fixture::with_port(&[], &[], &[], ops.clone()).await;
   allow_native(&fixture);

   let reply = call_tool(
      &fixture,
      "tx_send",
      json!({"wallet": MONEY_WALLET, "chain": 1, "to": MONEY_RECIPIENT, "amount": "0.5"}),
   )
   .await;

   assert_eq!(error_code(&reply), Some("NOT_GRANTED"));
   assert!(
      ops.sends().is_empty(),
      "nothing is built without the grant"
   );
}

#[tokio::test]
async fn a_token_outside_the_allowlist_never_reaches_the_port() {
   let ops = Arc::new(FakeOps::new());
   let fixture = Fixture::with_port(&["wallet.write.send"], &[], &[], ops.clone()).await;
   allow_native(&fixture);

   let reply = call_tool(
      &fixture,
      "tx_send",
      json!({
          "wallet": MONEY_WALLET,
          "chain": 1,
          "to": MONEY_RECIPIENT,
          "token": MONEY_TOKEN,
          "decimals": 6,
          "amount": "12",
      }),
   )
   .await;

   assert_eq!(error_code(&reply), Some("TOKEN_NOT_ALLOWED"));
   assert!(
      ops.sends().is_empty(),
      "the allowlist is checked before anything is simulated"
   );
}

#[tokio::test]
async fn an_nft_outside_the_allowlist_never_reaches_the_port() {
   let ops = Arc::new(FakeOps::new());
   let fixture = Fixture::with_port(&["wallet.write.nft_send"], &[], &[], ops.clone()).await;

   let reply = call_tool(
      &fixture,
      "tx_send_nft",
      json!({
          "wallet": MONEY_WALLET,
          "chain": 1,
          "to": MONEY_RECIPIENT,
          "collection": MONEY_TOKEN,
          "token_id": "7",
          "standard": "erc721",
      }),
   )
   .await;

   assert_eq!(error_code(&reply), Some("NFT_NOT_ALLOWED"));
   assert!(ops.nft_sends().is_empty());
}

#[tokio::test]
async fn the_nft_recipient_is_screened_before_the_flow_runs() {
   let ops = Arc::new(FakeOps::new());
   let fixture = Fixture::with_port(&["wallet.write.nft_send"], &[], &[], ops.clone()).await;

   // The allowlist admits the id, so the action gets as far as the screen — which cannot read a chain with
   // no endpoint configured. That is the proof the NFT path has a screen at all: without one this would
   // reach the port.
   let mut profile = fixture
      .ctx
      .agent_profiles()
      .profile(&fixture.profile)
      .expect("the fixture's profile");
   let wallet = profile.wallets.keys().next().copied().expect("a wallet");
   profile.wallets.get_mut(&wallet).expect("the grant").nfts = zeus_core::agent::NftScope::All;
   fixture.ctx.agent_profiles().insert(profile);

   let reply = call_tool(
      &fixture,
      "tx_send_nft",
      json!({
          "wallet": MONEY_WALLET,
          "chain": 1,
          "to": MONEY_RECIPIENT,
          "collection": MONEY_TOKEN,
          "token_id": "7",
          "standard": "erc721",
      }),
   )
   .await;

   assert_eq!(
      error_code(&reply),
      Some("VALIDATION"),
      "{}",
      reply.body
   );
   assert!(
      ops.nft_sends().is_empty(),
      "the screen runs before the flow, not inside it"
   );
}

#[tokio::test]
async fn a_second_action_on_the_same_wallet_is_busy() {
   let ops = Arc::new(FakeOps::new());
   let fixture = Fixture::with_port(&["wallet.write.send"], &[], &[], ops.clone()).await;
   allow_native(&fixture);

   let wallet: Address = MONEY_WALLET.parse().expect("an address");

   // A chain of its own: the lock is keyed by (chain, wallet) and this suite runs its tests in parallel, so
   // holding chain 1 here would make every other send test in this file answer BUSY.
   let held = WalletLock::take(8453, wallet).await.expect("this test holds the wallet");

   let reply = call_tool(
      &fixture,
      "tx_send",
      json!({"wallet": MONEY_WALLET, "chain": 8453, "to": MONEY_RECIPIENT, "amount": "0.5"}),
   )
   .await;

   assert_eq!(error_code(&reply), Some("BUSY"));
   assert!(
      ops.sends().is_empty(),
      "two actions must never build the same nonce"
   );

   drop(held);
}

#[tokio::test]
async fn a_repeated_action_id_replays_instead_of_sending_twice() {
   let ops = Arc::new(FakeOps::new());
   let fixture = Fixture::with_port(&["wallet.write.send"], &[], &[], ops.clone()).await;
   allow_native(&fixture);

   let arguments = json!({
       "wallet": MONEY_WALLET,
       "chain": 1,
       "to": MONEY_RECIPIENT,
       "amount": "0.5",
       "action_id": "send-once",
   });

   let first = call_tool(&fixture, "tx_send", arguments.clone()).await;
   let second = call_tool(&fixture, "tx_send", arguments.clone()).await;

   assert_eq!(
      first.body.pointer("/result/isError"),
      None,
      "{}",
      first.body
   );
   assert_eq!(
      second.body.pointer("/result/isError"),
      None,
      "{}",
      second.body
   );
   assert_eq!(data(&second)["action"]["replayed"], true);
   assert_eq!(
      ops.sends().len(),
      1,
      "the retry reads the first answer instead of sending again"
   );

   // The same id with other arguments is not a retry: it cannot be one, and guessing would send twice.
   let mut changed = arguments.clone();
   changed["amount"] = json!("0.25");

   let third = call_tool(&fixture, "tx_send", changed).await;

   assert_eq!(error_code(&third), Some("VALIDATION"));
   assert_eq!(ops.sends().len(), 1);
}

#[tokio::test]
async fn a_dry_run_never_reaches_the_port() {
   let ops = Arc::new(FakeOps::new());
   let fixture = Fixture::with_port(&["wallet.write.send"], &[], &[], ops.clone()).await;
   allow_native(&fixture);

   let reply = call_tool(
      &fixture,
      "tx_send",
      json!({
          "wallet": MONEY_WALLET,
          "chain": 1,
          "to": MONEY_RECIPIENT,
          "amount": "0.5",
          "dry_run": true,
      }),
   )
   .await;

   // The screen is the first act of a preview and cannot read a chain with no endpoint, which is why this
   // answers a refusal: what the test is about is that no flow ran and nothing was recorded as sent.
   assert_eq!(
      error_code(&reply),
      Some("VALIDATION"),
      "{}",
      reply.body
   );
   assert!(ops.sends().is_empty(), "a preview is not a send");
   assert!(
      fixture.ctx.agent_audit().tail(10).is_empty(),
      "a dry run moves nothing, so it is not in the record of what moved"
   );
}

#[tokio::test]
async fn an_nft_approval_revoke_runs_through_the_port() {
   let ops = Arc::new(FakeOps::new());
   let fixture = Fixture::with_port(
      &["wallet.write.approvals_revoke"],
      &[],
      &[],
      ops.clone(),
   )
   .await;

   let reply = call_tool(
      &fixture,
      "approvals_revoke",
      json!({
          "wallet": MONEY_WALLET,
          "chain": 1,
          "kind": "nft",
          "collection": MONEY_TOKEN,
          "operator": MONEY_RECIPIENT,
      }),
   )
   .await;

   assert_eq!(
      reply.body.pointer("/result/isError"),
      None,
      "{}",
      reply.body
   );

   let asked = ops.revokes();
   assert_eq!(asked.len(), 1);
   assert!(
      matches!(
         asked[0].target,
         RevokeTarget::Nft {
            token_id: None,
            standard: None,
            ..
         }
      ),
      "no id is the collection-wide flag, and that needs no standard"
   );
}

#[tokio::test]
async fn a_permit2_approval_cannot_be_revoked_by_an_agent() {
   let ops = Arc::new(FakeOps::new());
   let fixture = Fixture::with_port(
      &["wallet.write.approvals_revoke"],
      &[],
      &[],
      ops.clone(),
   )
   .await;

   let reply = call_tool(
      &fixture,
      "approvals_revoke",
      json!({
          "wallet": MONEY_WALLET,
          "chain": 1,
          "kind": "permit",
          "token": MONEY_TOKEN,
          "spender": MONEY_RECIPIENT,
      }),
   )
   .await;

   assert_eq!(error_code(&reply), Some("UNSUPPORTED"));
   assert!(ops.revokes().is_empty());
}

#[tokio::test]
async fn a_flow_that_refuses_says_which_kind_of_no_it_was() {
   for (refusal, expected) in [
      (ExecError::Rejected, "USER_REJECTED"),
      (ExecError::Locked, "VAULT_LOCKED"),
      (ExecError::Busy, "BUSY"),
      (
         ExecError::Invalid("the node has no such token".to_owned()),
         "VALIDATION",
      ),
   ] {
      let ops = Arc::new(FakeOps::new());
      ops.refuse_send(refusal);

      let fixture = Fixture::with_port(&["wallet.write.send"], &[], &[], ops.clone()).await;
      allow_native(&fixture);

      let reply = call_tool(
         &fixture,
         "tx_send",
         json!({"wallet": MONEY_WALLET, "chain": 1, "to": MONEY_RECIPIENT, "amount": "0.5"}),
      )
      .await;

      assert_eq!(
         error_code(&reply),
         Some(expected),
         "{}",
         reply.body
      );

      let tail = fixture.ctx.agent_audit().tail(10);
      assert_eq!(
         tail.last().and_then(|entry| entry.denial.as_deref()),
         Some(expected),
         "a refusal is recorded with the code it carried"
      );
   }
}

#[tokio::test]
async fn a_delegation_is_removed_through_the_port_and_is_recorded() {
   let ops = Arc::new(FakeOps::new());
   let fixture = Fixture::with_port(&["wallet.write.delegate"], &[], &[], ops.clone()).await;

   let reply = call_tool(
      &fixture,
      "delegate_set",
      json!({
          "wallet": MONEY_WALLET,
          "chain": 1,
          "delegate_to": Address::ZERO,
      }),
   )
   .await;

   assert_eq!(
      reply.body.pointer("/result/isError"),
      None,
      "{}",
      reply.body
   );

   let asked = ops.delegations();
   assert_eq!(asked.len(), 1);
   assert_eq!(asked[0].chain, 1);
   assert!(
      asked[0].delegate_to.is_zero(),
      "handing the account back to its own key is the one delegation change an agent may make"
   );

   let tail = fixture.ctx.agent_audit().tail(10);
   let entry = tail.last().expect("a record of the delegation");

   assert_eq!(entry.tool, "delegate_set");
   assert_eq!(entry.capability, "wallet.write.delegate");
   assert_eq!(entry.decision, AuditDecision::Allowed);
   assert!(
      entry
         .detail
         .as_deref()
         .is_some_and(|detail| detail.ends_with("removed its wallet's delegation")),
      "the record says what happened: {:?}",
      entry.detail
   );
}

/// A delegation the agent would *create* hands a contract the wallet's account, so it stays the owner's own
/// action: the tool refuses it before the pipeline, and nothing is asked, built or recorded.
#[tokio::test]
async fn a_delegation_an_agent_would_create_is_refused_before_the_flow() {
   let ops = Arc::new(FakeOps::new());
   let fixture = Fixture::with_port(&["wallet.write.delegate"], &[], &[], ops.clone()).await;

   let reply = call_tool(
      &fixture,
      "delegate_set",
      json!({
          "wallet": MONEY_WALLET,
          "chain": 1,
          "delegate_to": MONEY_TOKEN,
      }),
   )
   .await;

   assert_eq!(
      error_code(&reply),
      Some("VALIDATION"),
      "{}",
      reply.body
   );

   let message = reply
      .body
      .pointer("/result/structuredContent/error/message")
      .and_then(Value::as_str)
      .unwrap_or_default();

   assert!(message.contains("zero address"), "{message}");
   assert!(
      ops.delegations().is_empty(),
      "the port is never reached for a delegation the grant does not buy"
   );
}

#[tokio::test]
async fn a_delegation_cannot_be_previewed() {
   let ops = Arc::new(FakeOps::new());
   let fixture = Fixture::with_port(&["wallet.write.delegate"], &[], &[], ops.clone()).await;

   let reply = call_tool(
      &fixture,
      "delegate_set",
      json!({
          "wallet": MONEY_WALLET,
          "chain": 1,
          // The removal is the only shape that reaches the preview at all: a delegate the agent would
          // create is refused as a validation error first, which is not what this test is about.
          "delegate_to": Address::ZERO,
          "dry_run": true,
      }),
   )
   .await;

   assert_eq!(
      error_code(&reply),
      Some("VALIDATION"),
      "{}",
      reply.body
   );
   assert!(
      ops.delegations().is_empty(),
      "a dry run must never become a real delegation"
   );
}

/// Let the profile's wallet move one token, instead of the allowance `allow_native` gave it.
fn allow_token(fixture: &Fixture, address: Address, chain: u64) {
   let mut profile = fixture
      .ctx
      .agent_profiles()
      .profile(&fixture.profile)
      .expect("the fixture's profile");
   let wallet = profile.wallets.keys().next().copied().expect("a granted wallet");

   profile.wallets.get_mut(&wallet).expect("the grant").tokens = TokenScope::Allowlist {
      tokens: vec![TokenRef { chain, address }],
   };

   fixture.ctx.agent_profiles().insert(profile);
}

/// Cap the profile's slippage, the way the grant editor does.
fn cap_slippage(fixture: &Fixture, bps: u16) {
   let mut profile = fixture
      .ctx
      .agent_profiles()
      .profile(&fixture.profile)
      .expect("the fixture's profile");

   profile.max_slippage_bps = bps;

   fixture.ctx.agent_profiles().insert(profile);
}

#[tokio::test]
async fn a_swap_runs_through_the_port_and_is_recorded() {
   let ops = Arc::new(FakeOps::new());
   let fixture = Fixture::with_port(&["wallet.write.swap"], &[], &[], ops.clone()).await;
   allow_native(&fixture);

   let reply = call_tool(
      &fixture,
      "tx_swap",
      json!({
          "wallet": MONEY_WALLET,
          "chain": 1,
          "token_out": MONEY_TOKEN,
          "amount": "0.5",
          "slippage_bps": 50,
      }),
   )
   .await;

   assert_eq!(
      reply.body.pointer("/result/isError"),
      None,
      "{}",
      reply.body
   );

   let asked = ops.swaps();
   assert_eq!(asked.len(), 1, "one call, one swap");
   assert_eq!(asked[0].chain, 1);
   assert_eq!(
      asked[0].currency_in,
      Address::ZERO,
      "no token in is the chain's coin"
   );
   assert_eq!(asked[0].slippage_bps, 50);
   assert_eq!(
      asked[0].amount_in,
      U256::from(500_000_000_000_000_000u64)
   );

   let answer = data(&reply);
   assert_eq!(
      answer["policy"]["capability"],
      "wallet.write.swap"
   );
   assert_eq!(answer["policy"]["decision"], "allowed");

   let tail = fixture.ctx.agent_audit().tail(10);
   let entry = tail.last().expect("a record of what was swapped");

   assert_eq!(entry.tool, "tx_swap");
   assert_eq!(entry.tx_hash, Some(TxHash::repeat_byte(0x77)));
}

#[tokio::test]
async fn a_swap_over_the_grant_s_cap_never_reaches_the_port() {
   let ops = Arc::new(FakeOps::new());
   let fixture = Fixture::with_port(&["wallet.write.swap"], &[], &[], ops.clone()).await;
   allow_native(&fixture);
   cap_slippage(&fixture, 50);

   let reply = call_tool(
      &fixture,
      "tx_swap",
      json!({
          "wallet": MONEY_WALLET,
          "chain": 1,
          "token_out": MONEY_TOKEN,
          "amount": "0.5",
          "slippage_bps": 5_000,
      }),
   )
   .await;

   assert_eq!(error_code(&reply), Some("VALIDATION"));
   assert!(
      ops.swaps().is_empty(),
      "the cap is checked before the route is priced"
   );
}

#[tokio::test]
async fn a_swap_whose_input_is_not_allowlisted_never_reaches_the_port() {
   let ops = Arc::new(FakeOps::new());
   let fixture = Fixture::with_port(&["wallet.write.swap"], &[], &[], ops.clone()).await;
   allow_token(&fixture, ERC20Token::weth().address, 1);

   // The wrapped coin is allowlisted; this one is not.
   let reply = call_tool(
      &fixture,
      "tx_swap",
      json!({
          "wallet": MONEY_WALLET,
          "chain": 1,
          "token_in": MONEY_TOKEN,
          "decimals": 6,
          "token_out": ERC20Token::weth().address.to_string(),
          "amount": "12",
      }),
   )
   .await;

   assert_eq!(error_code(&reply), Some("TOKEN_NOT_ALLOWED"));
   assert!(ops.swaps().is_empty());
}

#[tokio::test]
async fn a_quote_answers_what_the_port_priced() {
   let ops = Arc::new(FakeOps::new());
   let fixture = Fixture::with_port(&["wallet.read.portfolio"], &[], &[], ops.clone()).await;

   let reply = call_tool(
      &fixture,
      "quote_swap",
      json!({
          "wallet": MONEY_WALLET,
          "chain": 1,
          "token_out": MONEY_TOKEN,
          "amount": "1",
          "slippage_bps": 100,
      }),
   )
   .await;

   assert_eq!(
      reply.body.pointer("/result/isError"),
      None,
      "{}",
      reply.body
   );

   let answer = data(&reply);

   assert_eq!(answer["amount_out"]["raw"], "2000000");
   assert_eq!(answer["amount_out"]["decimals"], 6);
   assert_eq!(
      answer["min_received"]["raw"], "1980000",
      "a percent of slippage leaves a floor below the quote"
   );
   assert_eq!(answer["slippage_bps"], 100);
   assert_eq!(
      ops.quotes().len(),
      1,
      "a quote is one port call and no flow"
   );
   assert!(ops.swaps().is_empty());
}

#[tokio::test]
async fn a_bridge_screens_the_destination_chain() {
   let ops = Arc::new(FakeOps::new());
   let fixture = Fixture::with_port(&["wallet.write.bridge"], &[], &[], ops.clone()).await;
   allow_token(
      &fixture,
      ERC20Token::wrapped_native_token(1).address,
      1,
   );

   let reply = call_tool(
      &fixture,
      "tx_bridge",
      json!({
          "wallet": MONEY_WALLET,
          "chain": 1,
          "to_chain": 10,
          "to": MONEY_RECIPIENT,
          "amount": "0.25",
      }),
   )
   .await;

   assert_eq!(
      reply.body.pointer("/result/isError"),
      None,
      "{}",
      reply.body
   );

   let screened = ops.screened();
   assert_eq!(screened.len(), 1);
   assert_eq!(
      screened[0].0, 10,
      "the recipient is screened where it lives, not where the deposit happens"
   );

   let asked = ops.bridges();
   assert_eq!(asked.len(), 1);
   assert_eq!(asked[0].dest_chain, 10);
   assert_eq!(
      asked[0].token,
      ERC20Token::wrapped_native_token(1).address,
      "the deposit is made in the chain's wrapped native token"
   );
}

#[tokio::test]
async fn a_bridge_whose_recipient_cannot_be_screened_is_refused() {
   let ops = Arc::new(FakeOps::new());
   let fixture = Fixture::with_port(&["wallet.write.bridge"], &[], &[], ops.clone()).await;
   allow_token(
      &fixture,
      ERC20Token::wrapped_native_token(1).address,
      1,
   );
   ops.unreadable_destination();

   let reply = call_tool(
      &fixture,
      "tx_bridge",
      json!({
          "wallet": MONEY_WALLET,
          "chain": 1,
          "to_chain": 10,
          "to": MONEY_RECIPIENT,
          "amount": "0.25",
      }),
   )
   .await;

   assert_eq!(error_code(&reply), Some("VALIDATION"));
   assert!(
      ops.bridges().is_empty(),
      "a recipient the destination chain cannot be read for is refused, not sent unscreened"
   );
}

#[tokio::test]
async fn an_unshield_that_changes_the_bundler_needs_the_setting_s_own_grant() {
   let ops = Arc::new(FakeOps::new());
   let fixture = Fixture::with_port(&["wallet.write.unshield"], &[], &[], ops.clone()).await;
   allow_native(&fixture);
   ops.store_bundler("https://stored.example/rpc");

   let reply = call_tool(
      &fixture,
      "railgun_unshield",
      json!({
          "wallet": MONEY_WALLET,
          "chain": 1,
          "token": MONEY_TOKEN,
          "decimals": 6,
          "amount": "1",
          "to": MONEY_RECIPIENT,
          "bundler_url": "https://mine.example/rpc",
      }),
   )
   .await;

   assert_eq!(error_code(&reply), Some("NOT_GRANTED"));
   assert!(
      ops.unshields().is_empty(),
      "where the userOp goes is a stored setting, and changing it is its own grant"
   );
}

#[tokio::test]
async fn an_unshield_that_names_the_stored_bundler_is_not_an_override() {
   let ops = Arc::new(FakeOps::new());
   let fixture = Fixture::with_port(&["wallet.write.unshield"], &[], &[], ops.clone()).await;
   allow_token(
      &fixture,
      MONEY_TOKEN.parse().expect("an address"),
      1,
   );
   ops.store_bundler("https://stored.example/rpc");

   let reply = call_tool(
      &fixture,
      "railgun_unshield",
      json!({
          "wallet": MONEY_WALLET,
          "chain": 1,
          "token": MONEY_TOKEN,
          "decimals": 6,
          "amount": "1",
          "to": MONEY_RECIPIENT,
          "bundler_url": "https://stored.example/rpc",
      }),
   )
   .await;

   assert_eq!(
      error_code(&reply),
      None,
      "saying what the app already says asks for nothing: {}",
      reply.body
   );
   assert_eq!(ops.unshields().len(), 1);
   assert!(
      ops.screened().is_empty(),
      "the unshield's own flow screens its recipient before it proves anything, so the pipeline does not"
   );
}

#[tokio::test]
async fn a_refused_unshield_leaves_the_stored_bundler_alone() {
   let ops = Arc::new(FakeOps::new());
   let fixture = Fixture::with_port(
      &["wallet.write.unshield"],
      &[],
      &["settings.unshield.write"],
      ops.clone(),
   )
   .await;
   ops.store_bundler("https://stored.example/rpc");

   let stored = fixture.ctx.bundler_url().url;

   let reply = call_tool(
      &fixture,
      "railgun_unshield",
      json!({
          "wallet": MONEY_WALLET,
          "chain": 1,
          "token": MONEY_TOKEN,
          "decimals": 6,
          "amount": "1",
          "to": MONEY_RECIPIENT,
          "bundler_url": "https://mine.example/rpc",
      }),
   )
   .await;

   assert_eq!(
      error_code(&reply),
      Some("TOKEN_NOT_ALLOWED"),
      "the empty allowlist refuses the unshield: {}",
      reply.body
   );
   assert!(
      ops.unshields().is_empty(),
      "the allowlist refused the call before any flow ran"
   );
   assert_eq!(
      fixture.ctx.bundler_url().url,
      stored,
      "a refused unshield may not change where the next one goes"
   );
}

#[tokio::test]
async fn a_merge_runs_without_a_prompt_and_is_recorded() {
   let ops = Arc::new(FakeOps::new());
   let fixture = Fixture::with_port(
      &["wallet.write.notes_merge"],
      &[],
      &[],
      ops.clone(),
   )
   .await;

   let reply = call_tool(
      &fixture,
      "railgun_merge_notes",
      json!({
          "wallet": MONEY_WALLET,
          "chain": 1,
          "token": MONEY_TOKEN,
          "decimals": 6,
          "amount": "4",
      }),
   )
   .await;

   assert_eq!(
      reply.body.pointer("/result/isError"),
      None,
      "{}",
      reply.body
   );

   let answer = data(&reply);
   assert_eq!(
      answer["policy"]["capability"],
      "wallet.write.notes_merge"
   );
   assert_eq!(answer["policy"]["decision"], "allowed");

   assert_eq!(ops.merges().len(), 1);
   assert!(
      ops.screened().is_empty(),
      "nothing leaves the wallet, so there is no recipient to screen"
   );

   let tail = fixture.ctx.agent_audit().tail(10);
   let entry = tail.last().expect("a record of the merge");

   assert_eq!(entry.decision, AuditDecision::Allowed);
}

#[tokio::test]
async fn a_dry_run_of_a_flow_built_transaction_says_why_it_cannot() {
   let ops = Arc::new(FakeOps::new());
   let fixture = Fixture::with_port(&["wallet.write.swap"], &[], &[], ops.clone()).await;
   allow_native(&fixture);

   let reply = call_tool(
      &fixture,
      "tx_swap",
      json!({
          "wallet": MONEY_WALLET,
          "chain": 1,
          "token_out": MONEY_TOKEN,
          "amount": "0.5",
          "dry_run": true,
      }),
   )
   .await;

   assert_eq!(error_code(&reply), Some("VALIDATION"));
   assert!(
      reply.body.to_string().contains("cannot be previewed"),
      "the refusal says what is missing rather than that something failed: {}",
      reply.body
   );
   assert!(ops.swaps().is_empty());
}

#[tokio::test]
async fn the_profile_resource_states_the_grant_and_no_credential() {
   let fixture = Fixture::start(true).await;
   let auth = format!("Bearer {}", fixture.token);

   let reply = request(
      fixture.port,
      "POST",
      "/mcp",
      &[("Authorization", &auth)],
      &call(
         1,
         "resources/read",
         json!({"uri": "zeus://profile"}),
      ),
      None,
   )
   .await;

   let document = reply
      .body
      .pointer("/result/contents/0/text")
      .and_then(Value::as_str)
      .expect("the grant document");

   let parsed: Value = serde_json::from_str(document).expect("the grant document is JSON");

   // A profile is a grant, not a secret: the document is what the policy enforces, with no verifier
   // beside it and nothing the caller could replay.
   assert!(
      parsed.get("token_hash").is_none(),
      "a profile must carry no credential verifier: {document}"
   );
   assert!(
      parsed["wallets"].is_object(),
      "the grant is there in full: {document}"
   );
   assert!(parsed["max_slippage_bps"].is_number());
}

#[tokio::test]
async fn a_read_that_ran_is_in_the_ring() {
   let fixture = Fixture::with(&["wallet.read.names"], &[]).await;

   let read = call_tool(&fixture, "wallet_get", json!({"wallet": WALLET})).await;
   assert_eq!(
      read.body.pointer("/result/isError"),
      None,
      "{}",
      read.body
   );

   let activity = call_tool(&fixture, "agent_activity", json!({"limit": 20})).await;
   let answer = data(&activity);

   // A granted read changes nothing, but it is still what the agent did with the wallet, so the ring says
   // it happened rather than only that refusals happened.
   assert_eq!(answer["count"], 1, "{answer}");
   assert_eq!(answer["entries"][0]["tool"], "wallet_get");
   assert_eq!(answer["entries"][0]["decision"], "allowed");
   assert_eq!(
      answer["entries"][0]["capability"],
      "wallet.read.names"
   );
   assert_eq!(answer["entries"][0]["wallet"]["address"], WALLET);

   // The row carries what the call took, which a refusal never could.
   assert!(
      answer["entries"][0]["latency_ms"].is_u64(),
      "the row records how long it took: {answer}"
   );
}

#[tokio::test]
async fn wallet_get_asks_for_the_names_capability() {
   // The wallet list is one global read over every granted address; one wallet's own row is the per-wallet
   // read the names capability describes. A profile holding only the screen grant cannot read it.
   let screen_only = Fixture::with(&["settings.wallets.read"], &[]).await;
   let denied = call_tool(
      &screen_only,
      "wallet_get",
      json!({"wallet": WALLET}),
   )
   .await;

   assert_eq!(error_code(&denied), Some("NOT_GRANTED"));

   let named = Fixture::with(&["wallet.read.names"], &[]).await;
   let allowed = call_tool(&named, "wallet_get", json!({"wallet": WALLET})).await;

   assert_eq!(
      allowed.body.pointer("/result/isError"),
      None,
      "{}",
      allowed.body
   );
   assert!(
      data(&allowed).to_string().contains(WALLET),
      "the answer is the wallet it named: {}",
      allowed.body
   );
   assert!(data(&allowed)["capabilities"].is_array());
}

#[tokio::test]
async fn the_status_says_what_may_leave_each_wallet() {
   let fixture = Fixture::with(&["wallet.write.send"], &[]).await;
   allow_native(&fixture);

   let status = call_tool(&fixture, "zeus_status", json!({})).await;
   let wallet = status
      .body
      .pointer("/result/structuredContent/data/grant/wallets/0")
      .expect("the granted wallet");

   // The allowlist is the bound a granted send actually runs under, so it is in the summary a model reads
   // first rather than only in a document it would have to know to fetch.
   assert_eq!(wallet["tokens"]["kind"], "allowlist", "{wallet}");
   assert_eq!(
      wallet["tokens"]["tokens"][0]["chain"], 1,
      "{wallet}"
   );
   assert_eq!(wallet["nfts"]["kind"], "none", "{wallet}");
}

#[tokio::test]
async fn the_health_route_identifies_the_run_without_a_credential() {
   let fixture = Fixture::start(true).await;

   let reply = request(fixture.port, "GET", "/health", &[], "", Some(0)).await;

   assert_eq!(reply.status, 200);

   let nonce = reply.body.get("nonce").and_then(Value::as_str).expect("the run's nonce");

   assert_eq!(
      nonce.len(),
      64,
      "the nonce is 32 random bytes, hex encoded"
   );
   assert!(nonce.chars().all(|digit| digit.is_ascii_hexdigit()));

   // It is not a way in: a page still gets nothing, even for the one route that asks for no token.
   let browser = request(
      fixture.port,
      "GET",
      "/health",
      &[("Origin", "https://evil.example")],
      "",
      Some(0),
   )
   .await;

   assert_eq!(browser.status, 403);
   assert_eq!(
      browser.body.pointer("/error/code").and_then(Value::as_str),
      Some("BROWSER_REQUEST")
   );
}

/// A locked Zeus says so at once, instead of letting the bridge wait out its approval budget.
#[tokio::test]
async fn a_locked_vault_refuses_the_pairing_request_immediately() {
   let fixture = Fixture::start(true).await;

   fixture.ctx.write(|ctx| ctx.locked = true);

   let secret = "55".repeat(32);
   let commitment = hex::encode(keccak256(hex::decode(&secret).expect("hex")));
   let pairing = json!({
      "profile": fixture.profile.to_string(),
      "label": "tests",
      "commitment": commitment,
   })
   .to_string();

   let reply = request(fixture.port, "POST", "/pair", &[], &pairing, None).await;

   assert_eq!(reply.status, 503);
   assert_eq!(
      reply.body.pointer("/error/code").and_then(Value::as_str),
      Some("AUTH_LOCKED")
   );
   assert!(
      reply
         .body
         .pointer("/error/message")
         .and_then(Value::as_str)
         .is_some_and(|message| message.contains("unlock")),
      "{}",
      reply.body
   );
}

/// A lock ends every connection, and the listener keeps answering — with nobody.
#[tokio::test]
async fn a_lock_ends_the_sessions_and_the_listener_stays_up() {
   let fixture = Fixture::start(true).await;

   // A lock that fires on every reconciled frame must be idempotent and must not take the socket down.
   fixture.server.end_agent_sessions();
   fixture.server.end_agent_sessions();

   assert_eq!(
      fixture.server.status(),
      ServerStatus::Running { port: fixture.port },
      "the listener stays up, with nobody to authenticate"
   );

   let refused = request(
      fixture.port,
      "POST",
      "/mcp",
      &[(
         "Authorization",
         &format!("Bearer {}", fixture.token),
      )],
      &call(1, "tools/list", json!({})),
      None,
   )
   .await;

   // The lock ended the one credential this run had, so the next request authenticates against nothing
   // even though the socket is still up: a profile no longer carries a token a lock could spare.
   assert_eq!(refused.status, 401, "{}", refused.body);
   assert_eq!(
      refused.body.pointer("/error/code").and_then(Value::as_str),
      Some("AUTH_UNKNOWN_TOKEN")
   );
}

/// The handshake is answered without a credential, and it carries the pairing instructions.
///
/// A harness opens with `initialize` before it holds a token, and it builds its system prompt from the
/// answer. This endpoint used to demand the credential it is about to mint here, so the client got 401
/// where the instructions belong — and a model that was never told to show the identity confirmed a
/// window nobody could compare.
#[tokio::test]
async fn the_handshake_is_answered_without_a_credential_and_carries_the_instructions() {
   let fixture = Fixture::with(&[], &[]).await;

   // A client that names a revision this build speaks is answered with its own, and every one of them
   // is told how to pair.
   for version in ["2025-11-25", "2024-11-05"] {
      let body = json!({
          "protocolVersion": version,
          "capabilities": {},
          "clientInfo": {"name": "tests"},
      });
      let reply = request(
         fixture.port,
         "POST",
         "/mcp",
         &[],
         &call(1, "initialize", body),
         None,
      )
      .await;

      assert_eq!(
         reply.status, 200,
         "no token, and the handshake still answers"
      );
      assert_eq!(
         reply.body.pointer("/result/protocolVersion").and_then(Value::as_str),
         Some(version)
      );
      assert!(
         reply
            .body
            .pointer("/result/instructions")
            .and_then(Value::as_str)
            .is_some_and(|text| text.contains("STOP and show the user this identity")),
         "the pairing paragraph is what a client builds its prompt from: {}",
         reply.body
      );
   }

   // A listing is not an action: a client has to see what it may call before a person approves
   // anything, and the profile the bridge was started for is what the listing describes.
   let listed = request(
      fixture.port,
      "POST",
      "/mcp",
      &[("x-zeus-profile", fixture.profile.as_str())],
      &call(2, "tools/list", json!({})),
      None,
   )
   .await;

   assert_eq!(listed.status, 200, "{}", listed.body);
   assert!(
      listed.body.pointer("/result/tools").is_some_and(Value::is_array),
      "the grant's tools, not a refusal: {}",
      listed.body
   );

   let resources = request(
      fixture.port,
      "POST",
      "/mcp",
      &[("x-zeus-profile", fixture.profile.as_str())],
      &call(3, "resources/list", json!({})),
      None,
   )
   .await;

   assert_eq!(resources.status, 200, "{}", resources.body);
   assert!(
      resources.body.pointer("/result/resources").is_some_and(Value::is_array),
      "the grant's documents, not a refusal: {}",
      resources.body
   );

   // A listing with no profile describes no grant, so there is nothing to answer.
   let anonymous = request(
      fixture.port,
      "POST",
      "/mcp",
      &[],
      &call(4, "tools/list", json!({})),
      None,
   )
   .await;

   assert_eq!(anonymous.status, 401, "{}", anonymous.body);
   assert_eq!(
      anonymous.body.pointer("/error/code").and_then(Value::as_str),
      Some("AUTH_MISSING")
   );

   // And a listing is not a call: an action still authenticates first.
   let called = request(
      fixture.port,
      "POST",
      "/mcp",
      &[("x-zeus-profile", fixture.profile.as_str())],
      &call(
         5,
         "tools/call",
         json!({"name": "zeus_status", "arguments": {}}),
      ),
      None,
   )
   .await;

   assert_eq!(called.status, 401, "{}", called.body);
   assert_eq!(
      called.body.pointer("/error/code").and_then(Value::as_str),
      Some("AUTH_MISSING")
   );
}

/// A profile nobody created is named in the refusal, because the person who pasted the snippet is the
/// only one who can compare the id with the one in Zeus — and an agent reading "no profile has that id"
/// has nothing to say about it.
#[tokio::test]
async fn an_unknown_profile_is_named_in_the_pairing_refusal() {
   let fixture = Fixture::with_port(&[], &[], &[], Arc::new(FakeOps::new())).await;

   let unknown = "bbdb599c8dc0f9728083868c56b763ad";
   let (_, commitment) = pairing_secret();

   let reply = request(
      fixture.port,
      "POST",
      "/pair",
      &[],
      &json!({
         "profile": unknown,
         "label": "tests",
         "commitment": hex::encode(commitment),
      })
      .to_string(),
      None,
   )
   .await;

   assert_eq!(reply.status, 404);
   assert_eq!(
      reply.body.pointer("/error/code").and_then(Value::as_str),
      Some("PAIRING_UNKNOWN_PROFILE")
   );

   let message = reply.body.pointer("/error/message").and_then(Value::as_str).expect("a message");

   assert!(
      message.contains(unknown),
      "the refusal names the id the harness was started with: {message}"
   );
   assert!(
      message.contains("Connect panel"),
      "and says where the real id is: {message}"
   );
}

/// A harness that lost its credential asks again with the secret it already holds, and the listener
/// answers "approved" at once rather than drawing a second window for a comparison already made.
///
/// This is the loop the bridge cannot get out of by itself: a refused call tells the agent to call again,
/// and every call that opens a window opens the next one. The window is counted through the double, so a
/// second ask that draws one fails here instead of in somebody's session.
#[tokio::test]
async fn a_commitment_that_was_already_approved_pairs_again_without_a_second_window() {
   let ops = Arc::new(FakeOps::new());
   let fixture = Fixture::with_port(&[], &[], &[], ops.clone()).await;

   let (secret, commitment) = pairing_secret();
   let pairing = json!({
      "profile": fixture.profile.to_string(),
      "label": "tests",
      "commitment": hex::encode(commitment),
   })
   .to_string();

   // The fixture paired its own credential when it started, so every count here is a delta.
   let drawn = ops.pairing_windows();

   assert_eq!(
      request(fixture.port, "POST", "/pair", &[], &pairing, None)
         .await
         .body
         .get("state")
         .and_then(Value::as_str),
      Some("pending"),
      "the first ask opens the window"
   );
   assert_eq!(
      ops.pairing_windows() - drawn,
      1,
      "the first ask drew one"
   );

   let mut approved = false;

   for _ in 0..100 {
      let reply = request(fixture.port, "POST", "/pair", &[], &pairing, None).await;

      if reply.body.get("state").and_then(Value::as_str) == Some("approved") {
         approved = true;
         break;
      }

      tokio::time::sleep(std::time::Duration::from_millis(10)).await;
   }

   assert!(approved, "the double's window answers yes");

   let claim = json!({"commitment": hex::encode(commitment), "secret": secret}).to_string();
   let first = request(
      fixture.port,
      "POST",
      "/pair/claim",
      &[],
      &claim,
      None,
   )
   .await;
   assert_eq!(first.status, 200, "{}", first.body);
   assert_eq!(
      first.body.get("answered").and_then(Value::as_bool),
      Some(true),
      "this credential came from a window a person answered: {}",
      first.body
   );
   assert_eq!(
      ops.pairing_windows() - drawn,
      1,
      "one window before the re-pair"
   );

   // The credential is spent. The harness asks again with the secret it kept — and is answered, not
   // asked again.
   let again = request(fixture.port, "POST", "/pair", &[], &pairing, None).await;

   assert_eq!(
      again.body.get("state").and_then(Value::as_str),
      Some("approved"),
      "a known identity is admitted rather than compared again: {}",
      again.body
   );

   let second = request(
      fixture.port,
      "POST",
      "/pair/claim",
      &[],
      &claim,
      None,
   )
   .await;

   assert_eq!(
      second.status, 200,
      "the claim collects a fresh credential: {}",
      second.body
   );

   // Nobody was asked the second time, and the answer has to say so: the bridge tells the agent which
   // identity this run connected under, and only the first one had words on somebody's screen.
   assert_eq!(
      second.body.get("answered").and_then(Value::as_bool),
      Some(false),
      "the re-pair collected an approval a person had already given: {}",
      second.body
   );

   assert_eq!(
      ops.pairing_windows() - drawn,
      1,
      "exactly one window was drawn, however many times the harness asked"
   );
}

#[tokio::test]
async fn a_pairing_request_no_window_answers_is_refused_before_a_claim() {
   // NoOps has no window to draw, which is the build this test is about: a request nobody can approve.
   let fixture = Fixture::with_port(&[], &[], &[], Arc::new(NoOps)).await;

   let secret = "22".repeat(32);
   let commitment = hex::encode(keccak256(hex::decode(&secret).expect("hex")));

   let pairing = json!({
      "profile": fixture.profile.to_string(),
      "label": "tests",
      "commitment": commitment,
   })
   .to_string();

   let asked = request(fixture.port, "POST", "/pair", &[], &pairing, None).await;

   assert_eq!(asked.status, 200);
   assert_eq!(
      asked.body.get("state").and_then(Value::as_str),
      Some("pending")
   );
   // Six words of the BIP39 list, joined by hyphens: the words a person reads back to themselves
   // rather than a code they have to spell.
   let identity = asked
      .body
      .get("identity")
      .and_then(Value::as_str)
      .expect("the identity the window shows");

   assert_eq!(
      identity.split('-').count(),
      6,
      "the identity is six words: {identity}"
   );
   assert!(
      identity
         .split('-')
         .all(|word| word.chars().all(|letter| letter.is_ascii_lowercase())),
      "every word is a lower-case BIP39 word: {identity}"
   );

   // NoOps has no window, so the answer is "no": the claim that follows is refused.
   tokio::time::sleep(std::time::Duration::from_millis(100)).await;

   let again = request(fixture.port, "POST", "/pair", &[], &pairing, None).await;
   assert_eq!(
      again.body.get("state").and_then(Value::as_str),
      Some("denied")
   );

   let claim = json!({"commitment": commitment, "secret": secret}).to_string();
   let refused = request(
      fixture.port,
      "POST",
      "/pair/claim",
      &[],
      &claim,
      None,
   )
   .await;

   assert_eq!(refused.status, 409);
   assert_eq!(
      refused.body.pointer("/error/code").and_then(Value::as_str),
      Some("PAIRING_NOT_APPROVED")
   );

   // A secret that does not hash to the commitment is refused before the approval is consulted.
   let wrong = json!({"commitment": commitment, "secret": "33".repeat(32)}).to_string();
   let bad = request(
      fixture.port,
      "POST",
      "/pair/claim",
      &[],
      &wrong,
      None,
   )
   .await;

   assert_eq!(bad.status, 401);
   assert_eq!(
      bad.body.pointer("/error/code").and_then(Value::as_str),
      Some("PAIRING_BAD_SECRET")
   );

   // The pairing routes are not a way round the origin rule either.
   let browser = request(
      fixture.port,
      "POST",
      "/pair",
      &[("Origin", "https://evil.example")],
      &pairing,
      None,
   )
   .await;

   assert_eq!(browser.status, 403);
}

/// The path a real approval takes: the window says yes, the secret collects one token, and that token
/// is a credential the endpoint accepts.
#[tokio::test]
async fn an_approved_pairing_trades_its_secret_for_a_working_token_once() {
   let ops = Arc::new(FakeOps::new());

   let fixture = Fixture::with_port(&[], &[], &[], ops).await;

   let secret = "44".repeat(32);
   let commitment = hex::encode(keccak256(hex::decode(&secret).expect("hex")));
   let pairing = json!({
      "profile": fixture.profile.to_string(),
      "label": "tests",
      "commitment": commitment,
   })
   .to_string();

   let asked = request(fixture.port, "POST", "/pair", &[], &pairing, None).await;

   assert_eq!(asked.status, 200);
   assert_eq!(
      asked.body.get("state").and_then(Value::as_str),
      Some("pending")
   );
   assert_eq!(
      asked
         .body
         .get("identity")
         .and_then(Value::as_str)
         .map(|identity| identity.split('-').count()),
      Some(6),
      "the person compares six words"
   );

   // The window is answered off the request, so this is the poll the bridge performs while it waits.
   let mut state = Value::Null;

   for _ in 0..100 {
      let reply = request(fixture.port, "POST", "/pair", &[], &pairing, None).await;

      state = reply.body.get("state").cloned().unwrap_or(Value::Null);

      if state.as_str() == Some("approved") {
         break;
      }

      tokio::time::sleep(std::time::Duration::from_millis(10)).await;
   }

   assert_eq!(
      state.as_str(),
      Some("approved"),
      "the window was answered yes"
   );

   let claim = json!({"commitment": commitment, "secret": secret}).to_string();
   let claimed = request(
      fixture.port,
      "POST",
      "/pair/claim",
      &[],
      &claim,
      None,
   )
   .await;

   assert_eq!(claimed.status, 200, "{}", claimed.body);

   let token = claimed
      .body
      .get("token")
      .and_then(Value::as_str)
      .expect("the collected token")
      .to_owned();

   // It is a credential, not decoration.
   let answered = request(
      fixture.port,
      "POST",
      "/mcp",
      &[("Authorization", &format!("Bearer {token}"))],
      &call(1, "tools/list", json!({})),
      None,
   )
   .await;

   assert_eq!(answered.status, 200, "{}", answered.body);
   assert!(
      answered.body.get("result").is_some(),
      "{}",
      answered.body
   );

   // One collection: the approval is spent, so a replay finds nothing.
   let again = request(
      fixture.port,
      "POST",
      "/pair/claim",
      &[],
      &claim,
      None,
   )
   .await;

   assert_eq!(again.status, 409);
   assert_eq!(
      again.body.pointer("/error/code").and_then(Value::as_str),
      Some("PAIRING_NOT_APPROVED")
   );
}

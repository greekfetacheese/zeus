//! The stdio bridge a harness runs instead of a static HTTP endpoint.
//!
//! A harness is configured with a command, not a URL and a token:
//!
//! ```text
//! zeus mcp-bridge --profile <profile-id>
//! ```
//!
//! The bridge reads the owner-only session card `data/mcp.json`, which carries the listener's current
//! port and one per-run token per enabled profile, and forwards the harness's newline-delimited MCP
//! JSON to `POST /mcp`. It is the same model the wallet connector's extension uses: the client
//! discovers `{port, token}` as a pair, follows the port when the listener moves, and reloads the
//! card on a connection failure or a 401. A stale card can at worst present the previous run's token,
//! which the new listener no longer accepts.
//!
//! Nothing is printed to stdout except the MCP responses; diagnostics go to stderr.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use zeus_core::persisted::{PersistedFile, file_path};
use zeus_mcp::BridgeSession;

/// How long to wait for the session card when the harness starts before Zeus does.
const SESSION_WAIT: Duration = Duration::from_secs(10);

/// How often to look for the card while waiting.
const SESSION_POLL: Duration = Duration::from_millis(200);

/// The longest one tool call may take. A granted action can wait in the app's own confirmation window
/// for five minutes, so the bridge's own HTTP wait must outlast that.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(600);

/// The arguments one bridge process was started with.
struct BridgeOptions {
   profile: String,
   /// The session card's path. The Connect panel fills it in so the bridge does not depend on the
   /// harness's working directory; without it the bridge falls back to `data/mcp.json` beside itself.
   session: Option<PathBuf>,
}

/// Whether this process was started as the bridge.
pub fn is_invocation() -> bool {
   std::env::args().nth(1).as_deref() == Some("mcp-bridge")
}

/// Run the bridge until stdin closes.
pub fn run() -> Result<(), String> {
   let options = parse_args(std::env::args().skip(2))?;

   let runtime = tokio::runtime::Builder::new_current_thread()
      .enable_all()
      .build()
      .map_err(|error| format!("could not build the bridge runtime: {error}"))?;

   let client = runtime
      .block_on(async { reqwest::Client::builder().timeout(REQUEST_TIMEOUT).build() })
      .map_err(|error| format!("could not build the bridge client: {error}"))?;

   let stdin = std::io::stdin();
   let lines = BufReader::new(stdin.lock()).lines();
   let mut stdout = std::io::stdout().lock();

   for line in lines {
      let line = line.map_err(|error| format!("could not read stdin: {error}"))?;
      let line = line.trim();

      if line.is_empty() {
         continue;
      }

      let body: Value = serde_json::from_str(line).unwrap_or(Value::Null);
      let id = body.get("id").filter(|id| !id.is_null()).cloned();
      let notification = id.is_none();

      match forward(
         &runtime,
         &client,
         &options.profile,
         options.session.as_deref(),
         line,
         &body,
      ) {
         Ok(Some(response)) => {
            stdout
               .write_all(response.as_bytes())
               .and_then(|()| stdout.write_all(b"\n"))
               .and_then(|()| stdout.flush())
               .map_err(|error| format!("could not write stdout: {error}"))?;
         }
         Ok(None) => {
            stdout.flush().map_err(|error| format!("could not write stdout: {error}"))?;
         }
         Err(message) => {
            if notification {
               eprintln!("zeus mcp bridge: {message}");
            } else {
               let reply = error_reply(id.as_ref(), &message);

               stdout
                  .write_all(reply.as_bytes())
                  .and_then(|()| stdout.write_all(b"\n"))
                  .and_then(|()| stdout.flush())
                  .map_err(|error| format!("could not write stdout: {error}"))?;
            }
         }
      }
   }

   Ok(())
}

/// The `--profile <id>` and optional `--session <path>` arguments.
fn parse_args(args: impl Iterator<Item = String>) -> Result<BridgeOptions, String> {
   let args: Vec<String> = args.collect();
   let mut profile = None;
   let mut session = None;
   let mut index = 0;

   while index < args.len() {
      let arg = &args[index];

      if let Some(value) = arg.strip_prefix("--profile=") {
         profile = Some(value.to_owned());
         index += 1;
         continue;
      }

      if let Some(value) = arg.strip_prefix("--session=") {
         session = Some(PathBuf::from(value));
         index += 1;
         continue;
      }

      if arg == "--profile" {
         let value =
            args.get(index + 1).ok_or_else(|| "--profile needs a profile id".to_owned())?;
         profile = Some(value.clone());
         index += 2;
         continue;
      }

      if arg == "--session" {
         let value = args.get(index + 1).ok_or_else(|| "--session needs a path".to_owned())?;
         session = Some(PathBuf::from(value));
         index += 2;
         continue;
      }

      return Err(format!(
         "unknown bridge argument {arg}; the bridge takes --profile <id> and an optional --session <path>"
      ));
   }

   let profile = profile.ok_or_else(|| "the bridge needs --profile <id>".to_owned())?;

   if profile.trim().is_empty() {
      return Err("--profile cannot be empty".to_owned());
   }

   Ok(BridgeOptions { profile, session })
}

/// Forward one message, retrying once when the listener may have moved or the card was refreshed.
fn forward(
   runtime: &tokio::runtime::Runtime,
   client: &reqwest::Client,
   profile: &str,
   session: Option<&Path>,
   line: &str,
   body: &Value,
) -> Result<Option<String>, String> {
   let (mut port, mut token) = read_session_wait(profile, session)?;

   for attempt in 0..2 {
      match post(runtime, client, port, &token, line, body) {
         Ok((status, bytes)) => {
            if status == reqwest::StatusCode::UNAUTHORIZED && attempt == 0 {
               let next = read_session(profile, session)?;

               if next == (port, token) {
                  return Err(
                     "the bridge credential is no longer valid; open Settings → Agents → Connect and copy the command again"
                        .to_owned(),
                  );
               }

               (port, token) = next;
               continue;
            }

            return response_body(status, bytes);
         }
         Err(_) if attempt == 0 => {
            let next = read_session(profile, session)?;

            if next == (port, token) {
               return Err(
                  "Zeus is not running, or its agent endpoint is not reachable; start Zeus and retry"
                     .to_owned(),
               );
            }

            (port, token) = next;
         }
         Err(error) => {
            return Err(format!(
               "the agent endpoint did not answer: {error}"
            ));
         }
      }
   }

   Err("the agent endpoint did not answer".to_owned())
}

/// One POST, with the modern era's headers synthesized from the stdio request.
fn post(
   runtime: &tokio::runtime::Runtime,
   client: &reqwest::Client,
   port: u16,
   token: &str,
   line: &str,
   body: &Value,
) -> Result<(reqwest::StatusCode, Vec<u8>), String> {
   let url = format!("http://127.0.0.1:{port}/mcp");
   let mut request = client
      .post(url)
      .header(reqwest::header::CONTENT_TYPE, "application/json")
      .header(
         reqwest::header::AUTHORIZATION,
         format!("Bearer {token}"),
      );

   if let Some((version, method, name)) = modern_headers(body) {
      request = set_era_header(request, "MCP-Protocol-Version", &version);
      request = set_era_header(request, "Mcp-Method", &method);

      if let Some(name) = name {
         request = set_era_header(request, "Mcp-Name", &name);
      }
   }

   let (status, bytes) = runtime
      .block_on(async {
         let response = request.body(line.to_owned()).send().await?;
         let status = response.status();
         let bytes = response.bytes().await?;

         Ok::<_, reqwest::Error>((status, bytes))
      })
      .map_err(|error| error.to_string())?;

   Ok((status, bytes.to_vec()))
}

/// Set one era header, skipping a value HTTP cannot carry.
///
/// The server then answers the missing or mismatched header it already knows how to refuse, where a
/// header builder that panicked would take the bridge process down with it.
fn set_era_header(
   request: reqwest::RequestBuilder,
   name: &'static str,
   value: &str,
) -> reqwest::RequestBuilder {
   match reqwest::header::HeaderValue::from_str(value) {
      Ok(value) => request.header(name, value),
      Err(_) => request,
   }
}

/// The era headers a modern request needs, taken from the body the stdio transport carries.
fn modern_headers(body: &Value) -> Option<(String, String, Option<String>)> {
   let method = body.get("method")?.as_str()?.to_owned();

   // The handshake is the legacy era's, even when a modern client includes `_meta` beside it.
   if method == "initialize" {
      return None;
   }

   let params = body.get("params")?;
   let meta = params.get("_meta")?;
   let version = meta.get("protocolVersion")?.as_str()?.to_owned();

   let name = if matches!(
      method.as_str(),
      "tools/call" | "resources/read" | "prompts/get"
   ) {
      let field = if method == "resources/read" {
         "uri"
      } else {
         "name"
      };

      params.get(field).and_then(Value::as_str).map(str::to_owned)
   } else {
      None
   };

   Some((version, method, name))
}

/// The body the harness gets when the bridge itself could not answer.
fn error_reply(id: Option<&Value>, message: &str) -> String {
   json!({
       "jsonrpc": "2.0",
       "id": id.cloned().unwrap_or(Value::Null),
       "error": {"code": -32000, "message": message},
   })
   .to_string()
}

/// A successful HTTP answer as a stdio message, or nothing for a notification.
fn response_body(status: reqwest::StatusCode, bytes: Vec<u8>) -> Result<Option<String>, String> {
   if status == reqwest::StatusCode::ACCEPTED || bytes.is_empty() {
      return Ok(None);
   }

   let text =
      String::from_utf8(bytes).map_err(|error| format!("the answer was not UTF-8: {error}"))?;

   if status.is_success() {
      return Ok(Some(text));
   }

   // The endpoint's protocol errors are already JSON-RPC bodies; the transport refusals are not, so
   // pass the former through and turn the latter into a sentence the model can read.
   if serde_json::from_str::<Value>(&text)
      .ok()
      .is_some_and(|value| value.get("jsonrpc").is_some())
   {
      return Ok(Some(text));
   }

   Err(format!(
      "the agent endpoint refused the call ({status})"
   ))
}

/// Read the card once; the profile must have a bridge token in it.
fn read_session(profile: &str, session: Option<&Path>) -> Result<(u16, String), String> {
   let path = match session {
      Some(path) => path.to_path_buf(),
      None => file_path(PersistedFile::Mcp).map_err(|error| error.to_string())?,
   };
   let bytes = std::fs::read(&path).map_err(|_| {
      "Zeus is not running (its agent session file is missing); start Zeus and retry".to_owned()
   })?;
   let session: BridgeSession = serde_json::from_slice(&bytes)
      .map_err(|error| format!("the agent session file is not readable: {error}"))?;
   let token = session.tokens.get(profile).cloned().ok_or_else(|| {
      format!(
         "this profile has no bridge credential; open Settings → Agents → Connect for {profile}"
      )
   })?;

   Ok((session.port, token))
}

/// Read the card, waiting briefly for Zeus to come up when the harness started first.
fn read_session_wait(profile: &str, session: Option<&Path>) -> Result<(u16, String), String> {
   let deadline = Instant::now() + SESSION_WAIT;

   loop {
      match read_session(profile, session) {
         Ok(session) => return Ok(session),
         Err(error) if Instant::now() < deadline && error.contains("session file is missing") => {
            std::thread::sleep(SESSION_POLL);
         }
         Err(error) => return Err(error),
      }
   }
}

#[cfg(test)]
mod tests {
   use super::*;
   use std::io::{Read, Write};

   fn args(values: &[&str]) -> impl Iterator<Item = String> {
      values.iter().map(|value| (*value).to_owned()).collect::<Vec<_>>().into_iter()
   }

   #[test]
   fn the_profile_argument_is_required_and_both_spellings_work() {
      assert_eq!(
         parse_args(args(&["--profile", "abc"])).expect("a profile").profile,
         "abc"
      );
      assert_eq!(
         parse_args(args(&["--profile=abc"])).expect("a profile").profile,
         "abc"
      );
      assert!(parse_args(args(&[])).is_err());
      assert!(parse_args(args(&["--profile"])).is_err());
      assert!(parse_args(args(&["--profile", "abc", "extra"])).is_err());
   }

   #[test]
   fn the_session_path_is_optional_and_both_spellings_work() {
      let options = parse_args(args(&[
         "--profile",
         "abc",
         "--session",
         "/tmp/zeus/data/mcp.json",
      ]))
      .expect("a session");

      assert_eq!(
         options.session.as_deref(),
         Some(Path::new("/tmp/zeus/data/mcp.json"))
      );

      let options = parse_args(args(&[
         "--profile",
         "abc",
         "--session=/tmp/mcp.json",
      ]))
      .expect("a session");
      assert_eq!(
         options.session.as_deref(),
         Some(Path::new("/tmp/mcp.json"))
      );

      assert!(parse_args(args(&["--profile", "abc", "--session"])).is_err());
   }

   #[test]
   fn a_modern_request_carries_the_era_headers_its_body_names() {
      let body = json!({
          "jsonrpc": "2.0",
          "id": 1,
          "method": "tools/call",
          "params": {
              "name": "wallet_list",
              "_meta": {"protocolVersion": "2025-11-25", "clientCapabilities": {}}
          }
      });

      let (version, method, name) = modern_headers(&body).expect("a modern request");

      assert_eq!(version, "2025-11-25");
      assert_eq!(method, "tools/call");
      assert_eq!(name.as_deref(), Some("wallet_list"));
   }

   #[test]
   fn a_legacy_request_carries_no_era_headers() {
      let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
      assert_eq!(modern_headers(&body), None);
   }

   #[test]
   fn a_resource_read_repeats_its_uri_and_not_its_name() {
      let body = json!({
          "jsonrpc": "2.0",
          "id": 1,
          "method": "resources/read",
          "params": {
              "uri": "zeus://profile",
              "_meta": {"protocolVersion": "2025-11-25", "clientCapabilities": {}}
          }
      });

      let (_, _, name) = modern_headers(&body).expect("a modern request");
      assert_eq!(name.as_deref(), Some("zeus://profile"));
   }

   #[test]
   fn an_error_answer_carries_the_request_id_and_a_sentence() {
      let id = json!("call-1");
      let reply: Value =
         serde_json::from_str(&error_reply(Some(&id), "Zeus is not running")).expect("JSON");

      assert_eq!(reply["id"], id);
      assert_eq!(reply["error"]["message"], "Zeus is not running");
      assert_eq!(reply["error"]["code"], -32000);
   }

   #[test]
   fn a_notification_error_carries_a_null_id() {
      assert!(error_reply(None, "ignored").contains("\"id\":null"));
   }

   #[test]
   fn a_forwarded_call_carries_the_card_token_and_the_era_headers() {
      let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a listener");
      let port = listener.local_addr().expect("an address").port();
      let (captured_tx, captured_rx) = std::sync::mpsc::channel();

      let server = std::thread::spawn(move || {
         let (mut stream, _) = listener.accept().expect("a connection");
         let mut request = Vec::new();
         let mut buffer = [0u8; 1024];

         loop {
            let read = stream.read(&mut buffer).expect("a request");

            if read == 0 {
               break;
            }

            request.extend_from_slice(&buffer[..read]);

            if let Some(end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
               let headers = String::from_utf8_lossy(&request[..end]).to_lowercase();
               let length = headers
                  .lines()
                  .find_map(|line| line.strip_prefix("content-length: "))
                  .and_then(|value| value.trim().parse::<usize>().ok())
                  .unwrap_or(0);

               if request.len() >= end + 4 + length {
                  break;
               }
            }
         }

         captured_tx.send(request.clone()).expect("captured");

         let body = r#"{"jsonrpc":"2.0","id":1,"result":{}}"#;
         write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
         )
         .expect("a response");
      });

      let dir = std::env::temp_dir().join(format!("zeus-mcp-bridge-{}", std::process::id()));
      std::fs::create_dir_all(&dir).expect("a directory");
      let session = dir.join("mcp.json");
      let card = json!({"port": port, "tokens": {"p": "zk_test"}});

      std::fs::write(
         &session,
         serde_json::to_vec(&card).expect("the card is JSON"),
      )
      .expect("a card");

      let runtime = tokio::runtime::Builder::new_current_thread()
         .enable_all()
         .build()
         .expect("a runtime");
      let client = runtime
         .block_on(async { reqwest::Client::builder().timeout(Duration::from_secs(5)).build() })
         .expect("a client");
      let body = json!({
          "jsonrpc": "2.0",
          "id": 1,
          "method": "tools/call",
          "params": {
              "name": "wallet_list",
              "_meta": {"protocolVersion": "2025-11-25", "clientCapabilities": {}}
          }
      });
      let line = body.to_string();

      let answer = forward(
         &runtime,
         &client,
         "p",
         Some(&session),
         &line,
         &body,
      )
      .expect("a forwarded call");
      assert_eq!(
         answer.as_deref(),
         Some(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#)
      );

      let request =
         String::from_utf8_lossy(&captured_rx.recv().expect("a captured request")).to_lowercase();

      assert!(
         request.contains("authorization: bearer zk_test"),
         "{request}"
      );
      assert!(
         request.contains("mcp-method: tools/call"),
         "{request}"
      );
      assert!(
         request.contains("mcp-name: wallet_list"),
         "{request}"
      );

      server.join().expect("the fake server");
      let _ = std::fs::remove_dir_all(&dir);
   }
}

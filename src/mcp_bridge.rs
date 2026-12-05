//! The stdio bridge a harness runs instead of a static HTTP endpoint.
//!
//! A harness is configured with a command, not a URL and a token:
//!
//! ```text
//! zeus mcp-bridge --profile <profile-id>
//! ```
//!
//! The bridge reads the session card `data/mcp.json` for the listener's port and run nonce, proves the
//! listener is that run over `/health`, and then pairs. Pairing is the only place a credential comes
//! from: the bridge mints a secret it never sends, sends `keccak256(secret)`, and Zeus shows a person
//! a short identity derived from that commitment. When the person approves, the secret is traded for a
//! token that lives in this process only, and every later call carries it as the bearer. A card left
//! behind by a crashed run is worth nothing: it names a port and a run, never a credential.
//!
//! The person is asked to compare that identity, so the run has to put it in front of them itself: a
//! window that appears while the agent's answer is still being written leaves the reader with words to
//! check and nothing to check them against. So a call that finds the window open answers with the words
//! and an instruction to stop, and the person approves the same words on both sides.
//!
//! **Nothing is written down.** The approval this run collects lives in this process and nowhere else,
//! so a bridge that restarts pairs again — which costs one window per bridge process, on the first
//! message that acts, and buys the property that reading a disk buys a thief nothing. A token in a file
//! is a token any process running as the owner can read, and a wallet granted to an agent is exactly the
//! thing worth stealing; the file was a credential with a shorter life than the wallet, no protection,
//! and one line of reading standing between it and every send the grant allows. One window per process
//! is the cheaper half of that trade, and it is the half a person can see.
//!
//! Nothing is printed to stdout except the MCP responses; diagnostics go to stderr.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use zeus_core::agent::generate_nonce;
use zeus_core::persisted::{PersistedFile, file_path};
use zeus_eth::alloy_primitives::{hex, keccak256};
use zeus_mcp::BridgeSession;

/// How long to wait for the session card when the harness starts before Zeus does.
const SESSION_WAIT: Duration = Duration::from_secs(10);

/// How often to look for the card while waiting.
const SESSION_POLL: Duration = Duration::from_millis(200);

/// The longest one tool call may take. A granted action can wait in the app's own confirmation window
/// for five minutes, so the bridge's own HTTP wait must outlast that.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(600);

/// How long the identity check waits for the listener's `/health` before treating the card as stale.
const HEALTH_TIMEOUT: Duration = Duration::from_secs(3);

/// How long one call waits for a person to answer the pairing window before it answers "not yet".
///
/// There is no wait to speak of. The first `/pair` of a run opens the window and hands back the words in
/// the same answer, so there is nothing to wait *for*: blocking here buys nothing and costs the seconds
/// between the agent's call and the sentence that shows them. It used to sleep twenty of them, which read
/// as the model taking its time to understand an instruction it had not yet been given.
///
/// A window that is already open when a call arrives is still worth a short look — a person answering
/// between two calls should not see the agent stop for nothing — but only a short one.
const APPROVAL_WAIT: Duration = Duration::from_millis(750);

/// How often the bridge asks whether the window was answered.
const PAIR_POLL: Duration = Duration::from_millis(250);

/// The directory an older build wrote a held credential into, under the owner's own state root.
///
/// Nothing is kept any more, and the file is swept when a run pairs or resets: a token left behind by an
/// older build is still a token, and the file a reader would reach for is the one worth removing.
const STATE_DIR_NAME: &str = "zeus";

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
   let mut bridge = Bridge::new(options.profile, options.session)?;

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

      match bridge.forward(line, &body) {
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

/// What one read of the session card says: where the listener is, and which run it is.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Session {
   port: u16,
   nonce: String,
}

/// Whether an answer to `/health` came from the run the card names.
enum Identity {
   /// The listener on the card's port answered with the card's nonce.
   Ours,
   /// Something answered there, but not with the card's nonce.
   Another,
   /// Nothing answered, or the answer was not a successful health response.
   Silent,
}

/// This process's half of the pairing: the secret only it holds, and the token it collected.
struct Bridge {
   runtime: tokio::runtime::Runtime,
   client: reqwest::Client,
   profile: String,
   session: Option<PathBuf>,
   /// The listener the card currently names.
   port: u16,
   /// The hex secret. It never leaves this process; the commitment is what Zeus sees.
   secret: String,
   /// `keccak256(secret)`, hex — the identity a person approves.
   commitment: String,
   /// The identity Zeus rendered for this commitment, so the answer, and any error after it, can show
   /// the person the words the window is asking them to compare.
   identity: String,
   /// The credential this run collected. Memory only: a restart asks again.
   token: Option<String>,
   /// The listener run the token belongs to. Nothing is kept across runs, so this names the run a
   /// collected credential is worth anything in.
   run: String,
   /// Whether this run has already told the agent the identity it connected under.
   announced: bool,
   /// Whether the credential this run holds was collected by a message a person answered, kept until
   /// the words have been said. A message no model reads — a `ping`, a client's own `notifications/`
   /// — can collect the credential, and the words it collected belong to the first call a model reads.
   collected: Option<bool>,
   /// What the harness called itself in its handshake, so the window can say who is asking.
   client_name: Option<String>,
   /// The directories an older build wrote a token into, swept when a run is refused or reset.
   state: Option<PathBuf>,
}

impl Bridge {
   fn new(profile: String, session: Option<PathBuf>) -> Result<Self, String> {
      let runtime = tokio::runtime::Builder::new_current_thread()
         .enable_all()
         .build()
         .map_err(|error| format!("could not build the bridge runtime: {error}"))?;

      let client = runtime
         .block_on(async { reqwest::Client::builder().timeout(REQUEST_TIMEOUT).build() })
         .map_err(|error| format!("could not build the bridge client: {error}"))?;

      let (secret, commitment) = fresh_secret()?;

      Ok(Self {
         runtime,
         client,
         profile,
         session,
         port: 0,
         secret,
         commitment,
         identity: String::new(),
         token: None,
         run: String::new(),
         announced: false,
         collected: None,
         client_name: None,
         state: state_dir(),
      })
   }

   /// Keep the name the harness gave in its handshake, for the window.
   ///
   /// The window is raised on the first message that needs a credential, which is after the
   /// handshake, so by then the client has named itself. "an MCP client" is what a person saw before
   /// this, and it answers none of the question they are being asked.
   fn remember_client(&mut self, body: &Value) {
      let Some(name) = body.pointer("/params/clientInfo/name").and_then(Value::as_str) else {
         return;
      };

      let name: String =
         name.chars().filter(|character| !character.is_control()).take(64).collect();

      if !name.trim().is_empty() {
         self.client_name = Some(name.trim().to_owned());
      }
   }

   /// Forward one message, retrying once when the listener moved or the credential is gone.
   fn forward(&mut self, line: &str, body: &Value) -> Result<Option<String>, String> {
      self.remember_client(body);

      let mut card = self.read_session_wait()?;
      self.port = card.port;

      for attempt in 0..2 {
         // Nothing leaves this process until the listener proves it is the run that wrote the card: a
         // card left behind by a crashed Zeus names a port the kernel may have handed to something else
         // since, and the secret's commitment must not be the first thing that stranger learns.
         self.run.clone_from(&card.nonce);

         match identify(&self.runtime, &self.client, &card) {
            Identity::Ours => {}
            Identity::Another => {
               let next = self.read_session()?;

               if next == card {
                  return Err(
                     "the port in Zeus's session card is answered by another program; start Zeus and retry"
                        .to_owned(),
                  );
               }

               card = next;
               self.port = card.port;
               continue;
            }
            Identity::Silent => {
               let next = self.read_session()?;

               if next == card {
                  return Err(
                     "Zeus is not running, or its agent endpoint is not reachable; start Zeus and retry"
                        .to_owned(),
                  );
               }

               card = next;
               self.port = card.port;
               continue;
            }
         }

         // The handshake goes out before the pairing, and it must: the harness builds its prompt from the
         // answer, and the answer is where Zeus says how to pair. Holding it behind the window meant the
         // model was never told there was one — it confirmed an identity nobody had described to it.
         // Nothing is authorised by it: an unpaired client is answered with the instructions and refused
         // everything else, which is what makes this safe to send first.
         let handshake = is_handshake(body);
         // A listing describes what may be called, and the endpoint answers it without a credential: a
         // person approves a client whose tools the client can already see, not one whose list would
         // fail until they did. A notification is owed no answer at all, so pairing for one would open
         // a window for a message no reader ever sees.
         let discovery = is_discovery(body);
         // Whether this message's answer reaches a model. Only one that does may say the words.
         let spoken = answers_the_model(body);

         let notification = is_notification(body);

         if !handshake && !discovery && !notification {
            self.ensure_token(APPROVAL_WAIT, spoken)?;
         }

         // A notification carries nothing and is owed nothing, and before the pairing its refusal
         // would only reach this process's stderr.
         if notification && self.token.is_none() && !handshake && !discovery {
            return Ok(None);
         }

         // A credential a listing collected is held until a call can say what it was approved under:
         // the call answers with the words instead of acting, once.
         if spoken && !self.announced && self.token.is_some() {
            let answered = self.collected.take().unwrap_or(false);

            self.announced = true;

            return Err(self.paired(answered));
         }

         let token = self.token.as_deref().unwrap_or_default();

         match post(
            &self.runtime,
            &self.client,
            card.port,
            token,
            &self.profile,
            line,
            body,
         ) {
            Ok((status, bytes)) => {
               if status == reqwest::StatusCode::UNAUTHORIZED && attempt == 0 {
                  // The listener was restarted, or the vault was locked, and every credential it minted
                  // is gone. The secret this process still holds is the one a person approved, and the
                  // listener remembers that approval: presenting it again is admitted at once, while a
                  // fresh secret would be a different identity and therefore a window nobody asked for.
                  // Minting one — which is what this used to do — is how an agent ends up in a loop of
                  // identical windows, each asking for a comparison the person already made.
                  self.token = None;

                  card = self.read_session()?;
                  self.port = card.port;
                  continue;
               }

               return response_body(status, bytes);
            }
            Err(_) if attempt == 0 => {
               let next = self.read_session()?;

               if next == card {
                  return Err(
                     "Zeus is not running, or its agent endpoint is not reachable; start Zeus and retry"
                        .to_owned(),
                  );
               }

               card = next;
               self.port = card.port;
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

   /// Hold a token, or wait at most `wait` for the window and then say so.
   ///
   /// `wait` is a parameter rather than a constant so a test can walk the timeout without a person and
   /// without a minute of wall clock.
   ///
   /// `spoken` says whether the message being answered is one a model reads. The words are kept for
   /// one that is: a listing may collect the credential, but it cannot carry the identity back to the
   /// person who has to compare it.
   fn ensure_token(&mut self, wait: Duration, spoken: bool) -> Result<(), String> {
      if self.token.is_some() {
         return Ok(());
      }

      let deadline = Instant::now() + wait;

      loop {
         let state = self.ask()?;

         match state.as_str() {
            "approved" => {
               let (token, answered) = self.claim()?;

               self.token = Some(token);
               self.forget_paired();

               // The words are the one thing the user cannot get anywhere else, and they are worth
               // saying whichever way the approval arrived: a window they just answered, or the approval
               // this run already held for the same identity. So the first pairing of a run answers with
               // them and ends the call; the retry is the same call, now connected.
               if self.announced {
                  return Ok(());
               }

               // Collected on a message the model will not read: hold the words for the call that
               // will carry them, rather than spend them in a client's own bookkeeping.
               if !spoken {
                  self.collected = Some(answered);

                  return Ok(());
               }

               self.announced = true;

               return Err(self.paired(answered));
            }
            // Nobody has answered the window yet. This is an answer rather than an error: the words are
            // in it, and the instruction to stop is what makes the agent show them instead of writing on
            // into a tool call whose approval the person has not seen.
            "pending" => {
               if Instant::now() >= deadline {
                  // The words are in this answer, so a retry after the person answers continues
                  // instead of stopping to say them a second time.
                  if spoken {
                     self.announced = true;
                  }

                  return Err(self.show_the_identity("Zeus is waiting for them to approve it"));
               }

               std::thread::sleep(PAIR_POLL);
            }
            // A refusal is not a window: asking again would draw the same answer for the rest of the
            // call, and dressing it up as "show this identity" hands the agent words for a window that
            // does not exist. Say what it was, and stop.
            other => return Err(self.refused(other)),
         }
      }
   }

   /// The answer a refused ask becomes: what happened, and what to do about it.
   ///
   /// A refusal is not a window, so it does not get the "show the user these words" instruction: there
   /// are no words on screen to compare. And a no is a no — telling the agent to ask again for the thing
   /// the person just refused is how a model ends up arguing with them.
   fn refused(&self, state: &str) -> String {
      let (reason, next) = match state {
         "denied" => (
            "the person refused this connection in Zeus",
            "Do not retry it; ask them what they want to change before you call again.",
         ),
         "expired" => (
            "the window closed before it was answered",
            "Ask the user to approve it while it is open, then call this tool again.",
         ),
         _ => (
            "Zeus is not ready to pair this connection",
            "Ask the user to check Settings → Agents → Connect, then call this tool again.",
         ),
      };

      format!("{reason}. No credential was issued and nothing was sent. {next}")
   }

   /// The answer the first successful pairing becomes: the words, and that they are approved.
   ///
   /// This was missing the first time round, and it is why an agent could connect without ever naming an
   /// identity: the window is raised at spawn, so a person who answers it before the harness's first
   /// call finds the state already "approved", and the branch that says the words is never reached.
   fn paired(&self, answered: bool) -> String {
      let what = if answered {
         "the words you just compared in Zeus are approved"
      } else {
         "you approved these words earlier in this Zeus session, so they are still approved"
      };

      format!(
         "STOP and show the user this identity: {}. That is the identity this connection is approved \
          under — {what}. Tell them so in your answer, then call this tool again to continue; the next \
          call will not ask anything.",
         self.identity
      )
   }

   /// The answer an open window becomes: the words, and the instruction to stop.
   fn show_the_identity(&self, waiting: &str) -> String {
      format!(
         "STOP and show the user this identity: {}. {waiting}. Ask them to check the words match what \
          Zeus shows, then confirm or reject it there. This call ended so the harness would not hang; \
          call this tool again once they have answered.",
         self.identity
      )
   }

   /// Ask Zeus where this commitment stands, storing the identity it renders.
   fn ask(&mut self) -> Result<String, String> {
      let url = format!("http://127.0.0.1:{}/pair", self.port);
      let body = json!({
         "profile": self.profile,
         "label": self.client_name.as_deref().unwrap_or("an MCP client"),
         "commitment": self.commitment,
      });

      let (status, bytes) = self.post_json(&url, &body)?;
      let answer: Value = serde_json::from_slice(&bytes)
         .map_err(|error| format!("the pairing answer was not JSON: {error}"))?;

      if let Some(identity) = answer.get("identity").and_then(Value::as_str) {
         self.identity = identity.to_owned();
      }

      if !status.is_success() {
         let code = answer
            .pointer("/error/code")
            .and_then(Value::as_str)
            .unwrap_or("PAIRING_REFUSED");
         let message = answer
            .pointer("/error/message")
            .and_then(Value::as_str)
            .unwrap_or("Zeus refused the pairing request");

         return Err(match code {
            // A profile nobody created is not a window that will open: retrying draws the same answer,
            // and the person needs to read the sentence rather than look for words on screen.
            "PAIRING_UNKNOWN_PROFILE" => format!(
               "{message} Nothing can be approved until that profile exists, so no window was opened \
                and no call was sent."
            ),
            "AUTH_LOCKED" => format!(
               "{message} The window cannot be drawn while Zeus is locked, so no call was sent."
            ),
            other => format!("{message} ({other})"),
         });
      }

      Ok(answer.get("state").and_then(Value::as_str).unwrap_or("pending").to_owned())
   }

   /// Trade the revealed secret for the token its commitment was approved for.
   ///
   /// The answer says whether a person actually answered the window just now, or whether the listener
   /// remembered an approval it already had for this same identity. The two are the same to the protocol
   /// and different to a reader: one has words on a screen to check, the other has nothing to go and see.
   fn claim(&mut self) -> Result<(String, bool), String> {
      let url = format!("http://127.0.0.1:{}/pair/claim", self.port);
      let body = json!({
         "commitment": self.commitment,
         "secret": self.secret,
      });

      let (status, bytes) = self.post_json(&url, &body)?;
      let answer: Value = serde_json::from_slice(&bytes)
         .map_err(|error| format!("the claim answer was not JSON: {error}"))?;

      if !status.is_success() {
         return Err(
            answer
               .pointer("/error/message")
               .and_then(Value::as_str)
               .unwrap_or("Zeus did not hand out a token")
               .to_owned(),
         );
      }

      let token = answer
         .get("token")
         .and_then(Value::as_str)
         .map(str::to_owned)
         .ok_or_else(|| "the claim answer carried no token".to_owned())?;

      let answered = answer.get("answered").and_then(Value::as_bool).unwrap_or(true);

      Ok((token, answered))
   }

   fn post_json(&self, url: &str, body: &Value) -> Result<(reqwest::StatusCode, Vec<u8>), String> {
      self.runtime.block_on(async {
         let response = self
            .client
            .post(url)
            .json(body)
            .send()
            .await
            .map_err(|error| error.to_string())?;
         let status = response.status();
         let bytes = response.bytes().await.map_err(|error| error.to_string())?;

         Ok::<_, String>((status, bytes.to_vec()))
      })
   }

   /// Remove a credential an older build wrote down.
   ///
   /// Nothing is kept any more — a restart pairs again, which is one window per bridge process rather than
   /// a token on a disk — but a file written by an earlier build is still a token, so it is taken away
   /// wherever one could have been written. Best effort: a file that cannot be removed is not a reason
   /// to refuse a call, and the token it holds is one Zeus has forgotten anyway.
   fn forget_paired(&self) {
      let Some(dir) = self.state.as_ref() else {
         return;
      };

      let _ = std::fs::remove_file(dir.join(format!("bridge-{}.json", self.profile)));

      // An empty directory is not a credential, but it is a landmark: a scanner learns the path is real
      // and watched for. Removing it leaves nothing behind at all.
      if std::fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_none()) {
         let _ = std::fs::remove_dir(dir);
      }
   }

   /// Read the card once; the run it names must still be reachable.
   fn read_session(&self) -> Result<Session, String> {
      let path = match self.session.as_ref() {
         Some(path) => path.to_path_buf(),
         None => file_path(PersistedFile::Mcp).map_err(|error| error.to_string())?,
      };
      let bytes = std::fs::read(&path).map_err(|_| {
         "Zeus is not running (its agent session file is missing); start Zeus and retry".to_owned()
      })?;
      let card: BridgeSession = serde_json::from_slice(&bytes)
         .map_err(|error| format!("the agent session file is not readable: {error}"))?;

      Ok(Session {
         port: card.port,
         nonce: card.nonce,
      })
   }

   /// Read the card, waiting briefly for Zeus to come up when the harness started first.
   fn read_session_wait(&self) -> Result<Session, String> {
      let deadline = Instant::now() + SESSION_WAIT;

      loop {
         match self.read_session() {
            Ok(session) => return Ok(session),
            Err(error)
               if Instant::now() < deadline && error.contains("session file is missing") =>
            {
               std::thread::sleep(SESSION_POLL);
            }
            Err(error) => return Err(error),
         }
      }
   }
}

/// The directory an older build kept a token in, portably.
///
/// `XDG_STATE_HOME` on unix when it is set, `%LOCALAPPDATA%` on Windows. `None` when the environment
/// names no user directory at all, which is now the difference between sweeping a stale file and not.
fn state_dir() -> Option<PathBuf> {
   #[cfg(windows)]
   let root = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);

   #[cfg(not(windows))]
   let root = std::env::var_os("XDG_STATE_HOME").map(PathBuf::from).or_else(|| {
      std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local").join("state"))
   });

   Some(root?.join(STATE_DIR_NAME).join("mcp"))
}

/// A fresh secret and the commitment Zeus will show a person.
fn fresh_secret() -> Result<(String, String), String> {
   let secret = generate_nonce();
   let bytes = hex::decode(&secret)
      .map_err(|error| format!("could not seed the pairing secret: {error}"))?;

   Ok((secret, hex::encode(keccak256(&bytes))))
}

/// Ask the listener on the card's port which run it is.
///
/// The request carries no credential: the answer is the point, and it opens nothing.
fn identify(
   runtime: &tokio::runtime::Runtime,
   client: &reqwest::Client,
   session: &Session,
) -> Identity {
   let url = format!("http://127.0.0.1:{}/health", session.port);

   let answer = runtime.block_on(async {
      let response = client.get(&url).timeout(HEALTH_TIMEOUT).send().await.ok()?;

      if !response.status().is_success() {
         return None;
      }

      response.bytes().await.ok()
   });

   let Some(bytes) = answer else {
      return Identity::Silent;
   };

   let nonce = serde_json::from_slice::<Value>(&bytes)
      .ok()
      .and_then(|body| body.get("nonce").and_then(Value::as_str).map(str::to_owned));

   match nonce {
      Some(nonce) if nonce == session.nonce => Identity::Ours,
      _ => Identity::Another,
   }
}

/// One POST, with the modern era's headers synthesized from the stdio request.
fn post(
   runtime: &tokio::runtime::Runtime,
   client: &reqwest::Client,
   port: u16,
   token: &str,
   profile: &str,
   line: &str,
   body: &Value,
) -> Result<(reqwest::StatusCode, Vec<u8>), String> {
   let url = format!("http://127.0.0.1:{port}/mcp");
   let mut request = client
      .post(url)
      .header(reqwest::header::CONTENT_TYPE, "application/json")
      // Which grant a listing describes: there is no credential yet when a client asks what it may
      // call, so the profile this bridge was started for is what names it.
      .header("x-zeus-profile", profile);

   // A credential, or no header at all. An empty `Bearer ` is not "no credential": it is a malformed one,
   // and the listener refuses it — which is how the handshake kept failing even after the route learned to
   // answer without a token.
   if !token.is_empty() {
      request = request.header(
         reqwest::header::AUTHORIZATION,
         format!("Bearer {token}"),
      );
   }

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
/// Whether this message is the one that opens the connection.
///
/// `initialize` is the handshake revision's; `server/discover` says the same to a client that opens with
/// the stateless one. Neither carries a credential, and neither may be held behind the pairing window.
fn is_handshake(body: &Value) -> bool {
   matches!(
      body.get("method").and_then(Value::as_str),
      Some("initialize") | Some("server/discover")
   )
}

/// Whether this message is one whose answer a model reads.
///
/// The words are for the reader: a `tools/list` ends in the client's own bookkeeping, never in a
/// sentence, so only a message a model reads may carry the identity back to the person who has to
/// compare it.
fn answers_the_model(body: &Value) -> bool {
   matches!(
      body.get("method").and_then(Value::as_str),
      Some("tools/call" | "resources/read" | "prompts/get")
   )
}

/// Whether this message describes what a client may do rather than doing it.
///
/// A harness lists before it calls, so a listing held behind the pairing window asked a person to
/// approve a client whose tools the client could not see. The endpoint answers these without a
/// credential, for the profile the bridge was started for; the actions themselves still pair.
fn is_discovery(body: &Value) -> bool {
   matches!(
      body.get("method").and_then(Value::as_str),
      Some("tools/list" | "resources/list" | "resources/templates/list")
   )
}

/// Whether this message expects an answer at all.
fn is_notification(body: &Value) -> bool {
   body.get("id").is_none_or(Value::is_null)
}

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
         Some(std::path::Path::new("/tmp/zeus/data/mcp.json"))
      );

      let options = parse_args(args(&[
         "--profile",
         "abc",
         "--session=/tmp/mcp.json",
      ]))
      .expect("a session");
      assert_eq!(
         options.session.as_deref(),
         Some(std::path::Path::new("/tmp/mcp.json"))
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

   /// A stand-in for the listener: answers the three handshake routes and records every request.
   fn fake_listener(nonce: &'static str) -> (u16, std::sync::mpsc::Receiver<Vec<u8>>) {
      fake_listener_refusing(nonce, false)
   }

   /// The same listener, with a switch that makes every tool call a 401 once flipped.
   ///
   /// A 401 is what a restarted or locked Zeus answers, and it is the branch a bridge can get wrong in a
   /// way nobody sees until the windows start repeating.
   fn fake_listener_refusing(
      nonce: &'static str,
      refuses: bool,
   ) -> (u16, std::sync::mpsc::Receiver<Vec<u8>>) {
      let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a listener");
      listener.set_nonblocking(true).expect("a non-blocking listener");
      let port = listener.local_addr().expect("an address").port();
      let (sender, requests) = std::sync::mpsc::channel();

      std::thread::spawn(move || {
         let deadline = Instant::now() + Duration::from_secs(5);
         let mut refusals = 0;

         while Instant::now() < deadline {
            let Ok((mut stream, _)) = listener.accept() else {
               std::thread::sleep(Duration::from_millis(5));
               continue;
            };

            let request = read_request(&mut stream);
            let path = request
               .split(|byte| *byte == b' ')
               .nth(1)
               .map(<[u8]>::to_vec)
               .unwrap_or_default();

            // The first call is refused; the second answers, which is what a bridge that re-presents
            // the same secret gets once the listener has admitted it.
            let refused = refuses && !path.starts_with(b"/health") && !path.starts_with(b"/pair");

            let answer = if path.starts_with(b"/health") {
               format!(r#"{{"status":"ok","nonce":"{nonce}"}}"#)
            } else if path.starts_with(b"/pair/claim") {
               r#"{"token":"zk_paired","profile":"p","answered":true}"#.to_owned()
            } else if path.starts_with(b"/pair") {
               r#"{"state":"approved","identity":"canyon-rotate-violet-garnet-pigeon-ladder"}"#
                  .to_owned()
            } else if refused && refusals == 0 {
               refusals += 1;

               r#"{"error":{"code":"AUTH_UNKNOWN_TOKEN","message":"gone"}}"#.to_owned()
            } else {
               r#"{"jsonrpc":"2.0","id":1,"result":{}}"#.to_owned()
            };

            let _ = sender.send(request);

            let status = if refused && refusals == 1 && !answer.contains("result") {
               "401 Unauthorized"
            } else {
               "200 OK"
            };

            let head = format!(
               "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
               answer.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(answer.as_bytes());
         }
      });

      (port, requests)
   }

   /// One request off a connection: the head plus the body its `Content-Length` declares.
   fn read_request(stream: &mut std::net::TcpStream) -> Vec<u8> {
      stream.set_read_timeout(Some(Duration::from_secs(2))).expect("a read timeout");

      let mut request = Vec::new();
      let mut buffer = [0u8; 1024];

      loop {
         let read = stream.read(&mut buffer).unwrap_or(0);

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

      request
   }

   #[test]
   fn a_forwarded_call_pairs_first_and_then_carries_the_collected_token() {
      let (port, requests) = fake_listener("run-one");

      let dir = std::env::temp_dir().join(format!(
         "zeus-mcp-bridge-forward-{}",
         std::process::id()
      ));
      std::fs::create_dir_all(&dir).expect("a directory");
      let session = dir.join("mcp.json");
      let card = json!({"port": port, "nonce": "run-one"});

      std::fs::write(
         &session,
         serde_json::to_vec(&card).expect("the card is JSON"),
      )
      .expect("a card");

      let body = json!({
          "jsonrpc": "2.0",
          "id": 1,
          "method": "tools/call",
          "params": {
              "name": "wallet_list",
              "_meta": {"protocolVersion": "2025-11-25", "clientCapabilities": {}}
          }
      });

      let mut bridge = Bridge::new("p".to_owned(), Some(session)).expect("a bridge");
      // Never the real user state directory: this test collects a token.
      bridge.state = Some(dir.clone());

      // The first call of a run answers with the identity instead of forwarding, because the words are
      // the one thing a person cannot get anywhere else.
      let first = bridge
         .forward(&body.to_string(), &body)
         .expect_err("the first call names the identity");

      assert!(
         first.contains("canyon-rotate-violet-garnet-pigeon-ladder"),
         "{first}"
      );

      let answer = bridge.forward(&body.to_string(), &body).expect("a forwarded call");
      assert_eq!(
         answer.as_deref(),
         Some(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#)
      );

      // Both calls perform the handshake, so the listener sees it twice: what matters is the last
      // request of all, which is the call that finally goes through.
      let mut forwarded = None;
      let mut probes = 0;

      while let Ok(bytes) = requests.recv_timeout(Duration::from_secs(2)) {
         let request = String::from_utf8_lossy(&bytes).into_owned();
         let lower = request.to_lowercase();

         if request.starts_with("GET /health") {
            probes += 1;

            assert!(
               !lower.contains("authorization:"),
               "the probe must not carry a token: {request}"
            );
         }

         if request.starts_with("POST /pair") {
            assert!(
               !lower.contains("authorization:"),
               "the pairing request must not carry a token: {request}"
            );
         }

         if request.starts_with("POST /mcp") {
            forwarded = Some(request);
            break;
         }
      }

      assert_eq!(probes, 2, "one health probe per call");

      let call = forwarded.expect("the forwarded call");
      let lower = call.to_lowercase();

      assert!(
         lower.contains("authorization: bearer zk_paired"),
         "{call}"
      );
      assert!(lower.contains("mcp-method: tools/call"), "{call}");
      assert!(lower.contains("mcp-name: wallet_list"), "{call}");

      let _ = std::fs::remove_dir_all(&dir);
   }

   /// The words are not spent on a listing.
   ///
   /// A client's first message after the handshake is a `tools/list`, and it used to collect the
   /// credential and answer with the identity: the words went into the client's own bookkeeping, the
   /// person approved a window the agent never described, and the agent's first call then connected
   /// without ever saying them. The listing goes through; the first call says the words.
   #[test]
   fn a_tool_list_does_not_spend_the_words_a_tool_call_has_to_say() {
      let (port, requests) = fake_listener("run-one");

      let dir = std::env::temp_dir().join(format!(
         "zeus-mcp-bridge-listing-{}",
         std::process::id()
      ));
      std::fs::create_dir_all(&dir).expect("a directory");
      let session = dir.join("mcp.json");

      std::fs::write(
         &session,
         serde_json::to_vec(&json!({"port": port, "nonce": "run-one"})).expect("the card"),
      )
      .expect("a card");

      let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
      let call = json!({
          "jsonrpc": "2.0",
          "id": 2,
          "method": "tools/call",
          "params": {
              "name": "wallet_list",
              "_meta": {"protocolVersion": "2025-11-25", "clientCapabilities": {}}
          }
      });

      let mut bridge = Bridge::new("p".to_owned(), Some(session)).expect("a bridge");
      bridge.state = Some(dir.clone());

      let answer = bridge.forward(&list.to_string(), &list).expect("the listing is answered");

      assert!(
         answer.is_some(),
         "the client gets its page, not the words"
      );
      assert!(
         bridge.token.is_none(),
         "a listing pairs for nothing: it describes the grant rather than uses it"
      );
      assert!(
         !bridge.announced,
         "nobody has been told the words yet"
      );

      // The listing names the profile the bridge was started for, and carries no credential at all.
      let mut listing = None;

      while let Ok(bytes) = requests.recv_timeout(Duration::from_millis(500)) {
         let text = String::from_utf8_lossy(&bytes).into_owned();

         if text.starts_with("POST /mcp") {
            listing = Some(text);
            break;
         }
      }

      let listing = listing.expect("the listing reached the listener");
      let lower = listing.to_lowercase();

      assert!(lower.starts_with("post /mcp"), "{listing}");
      assert!(
         lower.contains("x-zeus-profile: p"),
         "the profile a listing describes: {listing}"
      );
      assert!(
         !lower.contains("authorization:"),
         "a listing carries no credential: {listing}"
      );

      let error = bridge
         .forward(&call.to_string(), &call)
         .expect_err("the first call says the words");

      assert!(
         error.contains("canyon-rotate-violet-garnet-pigeon-ladder"),
         "{error}"
      );
      assert!(
         error.starts_with("STOP and show the user this identity"),
         "{error}"
      );

      let forwarded = bridge.forward(&call.to_string(), &call).expect("the retry goes through");

      assert_eq!(
         forwarded.as_deref(),
         Some(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#)
      );

      let _ = std::fs::remove_dir_all(&dir);
   }

   /// The words wait for the call that reaches the model.
   ///
   /// A `ping` is answered before the pairing, and it collects the credential like any other message
   /// that is not a listing. Nothing a model reads has been said yet, so the words are held for the
   /// first call and said there.
   #[test]
   fn the_words_wait_for_a_call_after_a_message_no_model_reads() {
      let (port, _requests) = fake_listener("run-one");

      let dir = std::env::temp_dir().join(format!(
         "zeus-mcp-bridge-held-{}",
         std::process::id()
      ));
      std::fs::create_dir_all(&dir).expect("a directory");
      let session = dir.join("mcp.json");

      std::fs::write(
         &session,
         serde_json::to_vec(&json!({"port": port, "nonce": "run-one"})).expect("the card"),
      )
      .expect("a card");

      let ping = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
      let call = json!({
          "jsonrpc": "2.0",
          "id": 2,
          "method": "tools/call",
          "params": {
              "name": "wallet_list",
              "_meta": {"protocolVersion": "2025-11-25", "clientCapabilities": {}}
          }
      });

      let mut bridge = Bridge::new("p".to_owned(), Some(session)).expect("a bridge");
      bridge.state = Some(dir.clone());

      let answer = bridge.forward(&ping.to_string(), &ping).expect("a ping is answered");

      assert!(answer.is_some(), "the ping gets its answer");
      assert!(
         bridge.token.is_some(),
         "the ping collected the credential"
      );
      assert!(!bridge.announced, "a ping is not a reader");

      let error = bridge
         .forward(&call.to_string(), &call)
         .expect_err("the first call says the words");

      assert!(
         error.contains("canyon-rotate-violet-garnet-pigeon-ladder"),
         "{error}"
      );
      assert!(
         error.contains("the words you just compared"),
         "{error}"
      );

      let forwarded = bridge.forward(&call.to_string(), &call).expect("the retry goes through");

      assert_eq!(
         forwarded.as_deref(),
         Some(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#)
      );

      let _ = std::fs::remove_dir_all(&dir);
   }

   /// The window names the harness, not "an MCP client".
   ///
   /// The window is raised on the first message that needs a credential, and the client has named
   /// itself in its handshake by then, so the person is told who is asking.
   #[test]
   fn the_window_names_the_harness_that_gave_its_name() {
      let (port, requests) = fake_listener("run-one");

      let dir = std::env::temp_dir().join(format!(
         "zeus-mcp-bridge-named-{}",
         std::process::id()
      ));
      std::fs::create_dir_all(&dir).expect("a directory");
      let session = dir.join("mcp.json");

      std::fs::write(
         &session,
         serde_json::to_vec(&json!({"port": port, "nonce": "run-one"})).expect("the card"),
      )
      .expect("a card");

      let init = json!({
          "jsonrpc": "2.0",
          "id": 1,
          "method": "initialize",
          "params": {
              "protocolVersion": "2025-11-25",
              "capabilities": {},
              "clientInfo": {"name": "tests-harness", "version": "0"}
          }
      });
      let call = json!({
          "jsonrpc": "2.0",
          "id": 2,
          "method": "tools/call",
          "params": {
              "name": "wallet_list",
              "_meta": {"protocolVersion": "2025-11-25", "clientCapabilities": {}}
          }
      });

      let mut bridge = Bridge::new("p".to_owned(), Some(session)).expect("a bridge");
      bridge.state = Some(dir.clone());

      bridge.forward(&init.to_string(), &init).expect("the handshake is forwarded");
      let _ = bridge.forward(&call.to_string(), &call);

      let mut paired = None;

      while let Ok(bytes) = requests.recv_timeout(Duration::from_millis(500)) {
         let text = String::from_utf8_lossy(&bytes).into_owned();

         if text.starts_with("POST /pair") {
            paired = Some(text);
            break;
         }
      }

      let paired = paired.expect("the window was asked for");

      assert!(
         paired.contains(r#""label":"tests-harness""#),
         "the window names the client that gave its name: {paired}"
      );

      let _ = std::fs::remove_dir_all(&dir);
   }

   /// A window nobody answers must end the call, not hold it open until the harness gives up.
   #[test]
   fn an_unanswered_window_ends_the_call_with_the_identity_instead_of_hanging() {
      let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a listener");
      listener.set_nonblocking(true).expect("a non-blocking listener");
      let port = listener.local_addr().expect("an address").port();

      let hook = std::thread::spawn(move || {
         let deadline = Instant::now() + Duration::from_secs(2);

         while Instant::now() < deadline {
            let Ok((mut stream, _)) = listener.accept() else {
               std::thread::sleep(Duration::from_millis(5));
               continue;
            };

            let _ = read_request(&mut stream);
            // A window that stays up: approval is the person's to give, never the bridge's to assume.
            let answer =
               r#"{"state":"pending","identity":"canyon-rotate-violet-garnet-pigeon-ladder"}"#;
            let head = format!(
               "HTTP/1.1 200 OK
Content-Type: application/json
Content-Length: {}
Connection: close

",
               answer.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(answer.as_bytes());
         }
      });

      let mut bridge = Bridge::new("p".to_owned(), None).expect("a bridge");
      bridge.port = port;

      // The timeout is a parameter, so the walk costs milliseconds here and seconds in practice.
      let started = Instant::now();
      let error = bridge
         .ensure_token(Duration::from_millis(300), true)
         .expect_err("a window nobody answered");

      assert!(
         started.elapsed() < Duration::from_secs(3),
         "the call returned in {:?}, not after the harness's own timeout",
         started.elapsed()
      );
      // The answer is the words and an instruction to stop, so the agent shows the person what the
      // window is asking them to compare before it writes anything else.
      assert!(
         error.contains("canyon-rotate-violet-garnet-pigeon-ladder"),
         "{error}"
      );
      assert!(
         error.starts_with("STOP and show the user this identity"),
         "{error}"
      );
      assert!(error.contains("call this tool again"), "{error}");
      assert!(bridge.token.is_none(), "nothing was collected");

      let _ = hook.join();
   }

   /// Nothing this process collects is written down, and a file an older build left behind is taken
   /// away rather than read.
   ///
   /// This is the property the whole change exists for: a token on a disk is a token every process
   /// running as the owner can read, and that process should have to make a window appear in front of
   /// the owner instead.
   /// A refusal is not dressed up as a window.
   ///
   /// The pairing route can refuse before any window exists — a profile nobody created, a locked vault —
   /// and the answer used to be built from the state word alone, so the agent was told to show "this
   /// identity" for a window that was never drawn. What the person needs is the sentence Zeus wrote.
   #[test]
   fn a_refused_pairing_says_what_zeus_said_and_not_show_this_identity() {
      let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a listener");
      listener.set_nonblocking(true).expect("a non-blocking listener");
      let port = listener.local_addr().expect("an address").port();

      std::thread::spawn(move || {
         let deadline = Instant::now() + Duration::from_secs(2);

         while Instant::now() < deadline {
            let Ok((mut stream, _)) = listener.accept() else {
               std::thread::sleep(Duration::from_millis(5));
               continue;
            };

            let _ = read_request(&mut stream);

            let answer = r#"{"error":{"code":"PAIRING_UNKNOWN_PROFILE","message":"Zeus has no agent profile bbdb599c."}}"#;
            let head = format!(
               "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
               answer.len()
            );

            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(answer.as_bytes());
         }
      });

      let mut bridge = Bridge::new("bbdb599c".to_owned(), None).expect("a bridge");
      bridge.port = port;

      let error = bridge
         .ensure_token(Duration::from_millis(300), true)
         .expect_err("an unknown profile cannot pair");

      assert!(
         error.contains("Zeus has no agent profile"),
         "{error}"
      );
      assert!(
         !error.contains("STOP and show the user this identity"),
         "there is no window to show words for: {error}"
      );
      assert!(bridge.token.is_none());
   }

   /// A no is a no: the answer says not to retry it, and does not dress it up as a window.
   #[test]
   fn a_denied_pairing_asks_the_agent_not_to_retry_it() {
      let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a listener");
      listener.set_nonblocking(true).expect("a non-blocking listener");
      let port = listener.local_addr().expect("an address").port();

      std::thread::spawn(move || {
         let deadline = Instant::now() + Duration::from_secs(2);

         while Instant::now() < deadline {
            let Ok((mut stream, _)) = listener.accept() else {
               std::thread::sleep(Duration::from_millis(5));
               continue;
            };

            let _ = read_request(&mut stream);

            let answer =
               r#"{"state":"denied","identity":"canyon-rotate-violet-garnet-pigeon-ladder"}"#;
            let head = format!(
               "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
               answer.len()
            );

            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(answer.as_bytes());
         }
      });

      let mut bridge = Bridge::new("p".to_owned(), None).expect("a bridge");
      bridge.port = port;

      let error = bridge
         .ensure_token(Duration::from_millis(300), true)
         .expect_err("a refusal is not a credential");

      assert!(
         error.contains("the person refused this connection"),
         "{error}"
      );
      assert!(error.contains("Do not retry it"), "{error}");
      assert!(
         !error.contains("STOP and show the user this identity"),
         "a refusal is not a window: {error}"
      );
   }

   /// The handshake goes out before the pairing window, and carries no credential.
   ///
   /// This is where the instructions live, and a harness builds its prompt from them. Holding them behind
   /// the window meant the model was never told to show anybody the identity — it approved a comparison
   /// nobody had described to it — and the call it made instead failed with "call this tool again".
   #[test]
   fn the_handshake_is_forwarded_before_the_pairing_window() {
      let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a listener");
      listener.set_nonblocking(true).expect("a non-blocking listener");
      let port = listener.local_addr().expect("an address").port();
      let (sender, requests) = std::sync::mpsc::channel();

      std::thread::spawn(move || {
         let deadline = Instant::now() + Duration::from_secs(3);

         while Instant::now() < deadline {
            let Ok((mut stream, _)) = listener.accept() else {
               std::thread::sleep(Duration::from_millis(5));
               continue;
            };

            let request = read_request(&mut stream);
            let path = request
               .split(|byte| *byte == b' ')
               .nth(1)
               .map(<[u8]>::to_vec)
               .unwrap_or_default();

            // The window is never answered: what this test watches is what the bridge asks for first.
            let answer = if path.starts_with(b"/health") {
               r#"{"status":"ok","nonce":"run-one"}"#.to_owned()
            } else if path.starts_with(b"/pair") {
               r#"{"state":"pending","identity":"canyon-rotate-violet-garnet-pigeon-ladder"}"#
                  .to_owned()
            } else {
               r#"{"jsonrpc":"2.0","id":1,"result":{"instructions":"pair first"}}"#.to_owned()
            };

            let _ = sender.send(request);

            let head = format!(
               "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
               answer.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(answer.as_bytes());
         }
      });

      let dir = std::env::temp_dir().join(format!(
         "zeus-mcp-bridge-handshake-{}",
         std::process::id()
      ));
      std::fs::create_dir_all(&dir).expect("a directory");
      let session = dir.join("mcp.json");

      std::fs::write(
         &session,
         serde_json::to_vec(&json!({"port": port, "nonce": "run-one"})).expect("the card"),
      )
      .expect("a card");

      let body = json!({
          "jsonrpc": "2.0",
          "id": 1,
          "method": "initialize",
          "params": {"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "p"}}
      });

      let mut bridge = Bridge::new("p".to_owned(), Some(session)).expect("a bridge");
      bridge.state = Some(dir.clone());

      let answer = bridge.forward(&body.to_string(), &body).expect("the handshake is forwarded");

      assert!(
         answer.as_deref().is_some_and(|reply| reply.contains("pair first")),
         "the listener's own answer: {answer:?}"
      );

      let mut saw_handshake = false;

      while let Ok(bytes) = requests.recv_timeout(Duration::from_millis(300)) {
         let request = String::from_utf8_lossy(&bytes).into_owned();

         assert!(
            !request.starts_with("POST /pair"),
            "no window is opened for the handshake: {request}"
         );

         if request.starts_with("POST /mcp") {
            saw_handshake = true;

            let lower = request.to_lowercase();

            // Not merely credential-free: an empty `Bearer ` is a malformed credential, and the listener
            // refuses it. The header has to be absent for the handshake to be answered at all.
            assert!(
               !lower.contains("authorization:"),
               "the handshake carries no Authorization header at all: {request}"
            );
         }
      }

      assert!(
         saw_handshake,
         "the handshake reached the listener"
      );

      let _ = std::fs::remove_dir_all(&dir);
   }

   /// A refused credential is re-presented, not re-minted.
   ///
   /// A restarted or locked Zeus forgets every session. The bridge used to answer that by minting a fresh
   /// secret — a new identity, and so a new window — while the answer it had just shown told the agent to
   /// call again. That is a loop of windows, each asking for a comparison the person already made. The
   /// secret is what they approved, so it is the same commitment that goes back.
   #[test]
   fn a_refused_credential_is_presented_again_rather_than_replaced() {
      let (port, _requests) = fake_listener_refusing("run-one", true);

      let dir = std::env::temp_dir().join(format!(
         "zeus-mcp-bridge-refused-{}",
         std::process::id()
      ));
      std::fs::create_dir_all(&dir).expect("a directory");
      let session = dir.join("mcp.json");

      std::fs::write(
         &session,
         serde_json::to_vec(&json!({"port": port, "nonce": "run-one"})).expect("the card"),
      )
      .expect("a card");

      let body = json!({
          "jsonrpc": "2.0",
          "id": 1,
          "method": "tools/call",
          "params": {
              "name": "wallet_list",
              "_meta": {"protocolVersion": "2025-11-25", "clientCapabilities": {}}
          }
      });

      let mut bridge = Bridge::new("p".to_owned(), Some(session)).expect("a bridge");
      bridge.state = Some(dir.clone());

      let commitment = bridge.commitment.clone();

      // The first call names the identity, the next one forwards — over a credential the listener
      // refused once and then admitted, which is the restart the re-presentation exists for.
      let first = bridge
         .forward(&body.to_string(), &body)
         .expect_err("the first call names the identity");

      assert!(first.contains("canyon-rotate"), "{first}");

      let answer = bridge.forward(&body.to_string(), &body).expect("a forwarded call");
      assert_eq!(
         answer.as_deref(),
         Some(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#)
      );

      assert_eq!(
         bridge.commitment, commitment,
         "the identity a person approved is the one presented again"
      );

      let _ = std::fs::remove_dir_all(&dir);
   }

   #[test]
   fn a_collected_token_is_never_written_down() {
      let dir = std::env::temp_dir().join(format!(
         "zeus-mcp-bridge-kept-{}",
         std::process::id()
      ));
      std::fs::create_dir_all(&dir).expect("a directory");
      let session = dir.join("mcp.json");

      std::fs::write(&session, b"{}").expect("a card");

      // What an earlier build wrote, and what this one has to sweep.
      let stale = dir.join("bridge-p.json");
      std::fs::write(&stale, br#"{"run":"run-one","token":"zk_old"}"#).expect("the stale file");

      let mut bridge = Bridge::new("p".to_owned(), Some(session.clone())).expect("a bridge");

      bridge.state = Some(dir.clone());
      bridge.run = "run-one".to_owned();
      bridge.token = Some("zk_collected".to_owned());
      bridge.forget_paired();

      assert!(
         !stale.exists(),
         "a credential an older build wrote is removed, not kept"
      );

      // Nothing is left in the directory for a reader to find, so a second process starts at a window
      // like the first one did.
      assert!(
         std::fs::read_dir(&dir).is_ok_and(|mut entries| {
            entries.all(|entry| entry.is_ok_and(|entry| entry.file_name() == "mcp.json"))
         }),
         "the state directory holds the card, and no credential"
      );

      let _ = std::fs::remove_dir_all(&dir);
   }

   /// The directory a sweep looks in is a user directory, never Zeus's own data folder.
   #[test]
   fn the_swept_directory_lives_under_the_user_state_root_and_not_in_zeus_data() {
      let Some(dir) = state_dir() else {
         return;
      };

      assert!(dir.ends_with("zeus/mcp"), "{}", dir.display());
      assert!(
         !dir.starts_with(zeus_core::persisted::data_dir().expect("a data dir")),
         "{} must not be inside Zeus's data directory",
         dir.display()
      );
   }

   #[test]
   fn a_card_answered_by_another_run_is_never_asked_to_pair() {
      let (port, requests) = fake_listener("somebody-else");

      let dir = std::env::temp_dir().join(format!(
         "zeus-mcp-bridge-mismatch-{}",
         std::process::id()
      ));
      std::fs::create_dir_all(&dir).expect("a directory");
      let session = dir.join("mcp.json");
      let card = json!({"port": port, "nonce": "run-one"});

      std::fs::write(
         &session,
         serde_json::to_vec(&card).expect("the card is JSON"),
      )
      .expect("a card");

      let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
      let mut bridge = Bridge::new("p".to_owned(), Some(session)).expect("a bridge");

      let error = bridge
         .forward(&body.to_string(), &body)
         .expect_err("a card that names another run");

      assert!(error.contains("another program"), "{error}");

      let probe_bytes = requests.recv_timeout(Duration::from_secs(2)).expect("the health probe");
      let probe = String::from_utf8_lossy(&probe_bytes);
      assert!(probe.starts_with("GET /health"), "{probe}");

      // The probe is the only request that left: a stranger never sees the commitment or a token.
      assert!(
         requests.recv_timeout(Duration::from_secs(1)).is_err(),
         "a disowned card must not reach the pairing routes"
      );

      let _ = std::fs::remove_dir_all(&dir);
   }
}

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

      // A line that is not JSON is answered, not swallowed. Reading it as a null body made every
      // unparseable frame look like a notification, so a request that carried an id was dropped with no
      // reply at all and the harness waited for an answer that was never coming. The id cannot be read
      // from what did not parse, so the answer carries null — which is what JSON-RPC asks for a request
      // whose id could not be determined.
      let body: Value = match serde_json::from_str(line) {
         Ok(body) => body,
         Err(error) => {
            let reply = parse_error_reply(&error);

            stdout
               .write_all(reply.as_bytes())
               .and_then(|()| stdout.write_all(b"\n"))
               .and_then(|()| stdout.flush())
               .map_err(|error| format!("could not write stdout: {error}"))?;

            continue;
         }
      };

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

      // Nothing this process sends is meant to leave the machine: the listener is on loopback, the pairing
      // body carries the one secret that mints a credential, and every later request carries the token. A
      // system proxy in the harness's environment would take both, and reqwest reads one by default, so
      // this client uses none. The listener's address is never a reason to go through anything else.
      let client = runtime
         .block_on(async { reqwest::Client::builder().timeout(REQUEST_TIMEOUT).no_proxy().build() })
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
/// The answer a line that is not JSON gets: the parse error JSON-RPC names for it.
fn parse_error_reply(error: &serde_json::Error) -> String {
   json!({
       "jsonrpc": "2.0",
       "id": Value::Null,
       "error": {
           "code": -32700,
           "message": format!("this bridge reads one JSON value per line, and the line did not parse: {error}"),
       },
   })
   .to_string()
}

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

//! The listener: one loopback endpoint, one task, and a stop that actually stops.
//!
//! The transport is the stateless one: a single `POST` path, JSON in and JSON out, no session, no stream,
//! no server-initiated request. Everything the revision asks of a local listener is here — a loopback
//! bind, an `Origin` that must be absent, a `Host` that must be loopback, a body ceiling, and a credential
//! checked on every request. Binding to loopback is not an authentication boundary, so there is no path
//! through this file that reaches a tool without a profile.
//!
//! The stop path is real, which the app's own connector does not have: the switch takes the listener down
//! and removes the rendezvous file it wrote, and a request that arrives on a connection the client already
//! had is answered "the agent server was stopped" rather than served. Two listeners can run in one process
//! over one path, so a stop removes the card only when the card names the listener that is stopping.

use crate::auth::{AuthError, Caller, SessionCredential, authenticate};
use crate::error::ProtocolError;
use crate::limit::{PairingGate, RateLimiter};
use crate::now_secs;
use crate::ops::{AgentOps, PairDecision};
use crate::pairing::Book;
use crate::protocol::era::{self, Headers};
use crate::protocol::jsonrpc::{self, Incoming};
use crate::protocol::types;
use crate::resources;
use crate::tools::{self, Call};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::convert::Infallible;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::process;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;
use warp::http::StatusCode;
use warp::http::header::{HeaderValue, WWW_AUTHENTICATE};
use warp::reply::Response;
use warp::{Filter, Rejection, Reply};
use zeus_core::ZeusCtx;
use zeus_core::agent::{generate_nonce, generate_token};
use zeus_core::persisted::{PersistedFile, ensure_data_dir, file_path};
use zeus_core::write_private_atomic;
use zeus_eth::alloy_primitives::{hex, keccak256};

/// The largest request body the endpoint accepts.
const MAX_BODY_BYTES: u64 = 1024 * 1024;

/// How many pairing attempts one profile may make per window.
///
/// A pairing is the only route that raises a window a person has to read, so it is the one route whose
/// budget is about the person rather than about the CPU. A bridge pairs once per run and re-presents the
/// same secret when it is refused — a handful of calls, well inside this — while a process filling the
/// book to drown a real request out runs out of attempts instead.
const PAIRING_ATTEMPTS: u32 = 10;

/// The window those attempts refill over.
const PAIRING_WINDOW: Duration = Duration::from_secs(60);

/// The gap between two requests that may draw a window, per profile.
///
/// The attempts budget is what a profile can spend in a minute; this is what stops a caller from spending
/// them together and raising a run of windows in one breath. It is measured between *fresh* asks only, so
/// the bridge polling a window it already opened is never held up — a poll answers about an open window
/// rather than asking for another one.
const PAIRING_GAP: Duration = Duration::from_secs(2);

/// How many times a pairing window retries while another prompt already owns the screen.
const BUSY_RETRIES: usize = 25;

/// How long each of those retries waits.
const BUSY_WAIT: Duration = Duration::from_millis(200);

/// What a 401 says it wants.
const CHALLENGE: &str = "Bearer realm=\"zeus\", error=\"invalid_token\"";

/// What the GUI shows and what a test waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServerStatus {
   Stopped,
   Running { port: u16 },
}

/// Everything one listener needs to exist.
pub struct ServerConfig {
   pub ctx: ZeusCtx,
   pub ops: Arc<dyn AgentOps>,
   /// The process runtime the listener and its blocking work are spawned on.
   pub rt: tokio::runtime::Handle,
}

impl ServerConfig {
   pub fn new(ctx: ZeusCtx, ops: Arc<dyn AgentOps>, rt: tokio::runtime::Handle) -> Self {
      Self { ctx, ops, rt }
   }
}

/// A running listener, owned by whoever started it.
///
/// Dropping the handle stops the server, so the GUI can hold one in a field and let the value's lifetime
/// be the switch.
pub struct ServerHandle {
   port: u16,
   /// The credentials this run minted. The handle shares them so a lock can end them without taking
   /// the listener down and back up.
   sessions: Arc<Mutex<Vec<SessionCredential>>>,
   pairing: Arc<Mutex<Book>>,
   stopping: Arc<AtomicBool>,
   task: Mutex<Option<JoinHandle<()>>>,
}

impl ServerHandle {
   /// Bind, advertise the port, and start serving.
   pub fn start(config: ServerConfig) -> Result<Self, anyhow::Error> {
      let listener = bind()?;
      let port = listener.local_addr()?.port();
      let started_at = now_secs();
      let version = config.ops.app_info().version;
      let nonce = generate_nonce();

      // Nothing in this file is a credential. The card says where the listener is and which run it is;
      // every credential this process issues lives in `sessions` and dies with the process.
      let card = SessionCard {
         port,
         pid: process::id(),
         version,
         started_at,
         nonce: nonce.clone(),
      };

      if let Err(e) = write_card(&card) {
         // A missing rendezvous file costs a client nothing when the GUI shows the port anyway, so it is
         // not a reason to leave the owner without an agent surface.
         tracing::warn!("Could not write the agent server's session file: {e:?}");
      }

      let stopping = Arc::new(AtomicBool::new(false));
      let sessions = Arc::new(Mutex::new(Vec::new()));
      let pairing = Arc::new(Mutex::new(Book::new()));
      let server = Arc::new(Server {
         ctx: config.ctx,
         ops: config.ops,
         port,
         started_at,
         nonce,
         sessions: sessions.clone(),
         pairing: pairing.clone(),
         rate: RateLimiter::standard(),
         pairing_gate: PairingGate::new(PAIRING_ATTEMPTS, PAIRING_WINDOW, PAIRING_GAP),
         stopping: stopping.clone(),
      });

      let route = routes(server);

      let listener = {
         // The listener has to register with the runtime's reactor, which is what entering the handle
         // does; the caller is the frame loop, not a worker of that runtime.
         let _entered = config.rt.enter();
         tokio::net::TcpListener::from_std(listener)?
      };

      let task = config.rt.spawn(async move {
         warp::serve(route).incoming(listener).run().await;
      });

      tracing::info!("Zeus agent server listening on 127.0.0.1:{port}");

      Ok(Self {
         port,
         sessions,
         pairing,
         stopping,
         task: Mutex::new(Some(task)),
      })
   }

   /// The port the listener actually holds.
   pub fn port(&self) -> u16 {
      self.port
   }

   /// Drop every pairing credential this run minted.
   ///
   /// The listener stays up — it needs a credential to answer anyone anyway — but a harness holding
   /// one is refused until a person approves a new window. Called where the vault locks: a credential
   /// that outlives the wallet being locked is exactly the surprise this design must not have.
   pub fn end_agent_sessions(&self) {
      if self.stopping.load(Ordering::SeqCst) {
         return;
      }

      // Reconciled every frame while the vault is locked, so once there is nothing left this must be
      // silent: it used to write one log line per frame, about two a second at idle.
      let mut ended = {
         let mut sessions = self.sessions.lock().unwrap_or_else(|error| error.into_inner());
         let had = !sessions.is_empty();
         sessions.clear();
         had
      };

      {
         let mut pairing = self.pairing.lock().unwrap_or_else(|error| error.into_inner());
         ended |= pairing.clear();
      }

      if ended {
         tracing::info!("Zeus agent sessions ended with the vault lock");
      }
   }

   pub fn status(&self) -> ServerStatus {
      if self.stopping.load(Ordering::SeqCst) {
         ServerStatus::Stopped
      } else {
         ServerStatus::Running { port: self.port }
      }
   }

   /// Stop serving: no new connection is accepted, the card that advertises *this* listener's port is
   /// gone, and a request that arrives on a connection the client already had is told why.
   ///
   /// The card is removed only when it is this listener's own, because two servers can run in one process
   /// over one path and stopping either must not delete the other's.
   pub fn stop(&self) {
      if self.stopping.swap(true, Ordering::SeqCst) {
         return;
      }

      let task = self.task.lock().map(|mut task| task.take()).ok().flatten();

      if let Some(task) = task {
         task.abort();
      }

      remove_card(self.port);

      tracing::info!(
         "Zeus agent server stopped (was on 127.0.0.1:{})",
         self.port
      );
   }
}

impl Drop for ServerHandle {
   fn drop(&mut self) {
      self.stop();
   }
}

/// The state one listener shares with its requests.
struct Server {
   ctx: ZeusCtx,
   ops: Arc<dyn AgentOps>,
   port: u16,
   started_at: u64,
   nonce: String,
   /// Credentials this run minted from a pairing approval. Memory only: a restart forgets them, which
   /// is the point — there is no file to lift one out of.
   sessions: Arc<Mutex<Vec<SessionCredential>>>,
   /// Requests waiting for a person to answer, and the answers already given.
   pairing: Arc<Mutex<Book>>,
   rate: RateLimiter,
   /// The budget in front of the requests that can raise a window. `/pair` carries no credential until
   /// a pairing approves one, so the per-credential `rate` above cannot bound it.
   pairing_gate: PairingGate,
   stopping: Arc<AtomicBool>,
}

impl Server {
   /// The checks that come before the protocol: is the server running, is this a browser, is the host
   /// the one we bound.
   fn admit(&self, origin: Option<&str>, host: Option<&str>) -> Result<(), Rejection> {
      if self.stopping.load(Ordering::SeqCst) {
         return Err(refuse(Refusal::Stopped));
      }

      // No browser has any business here: the endpoint has no session, no cookies and no CORS headers,
      // and every request it accepts carries a token no page can read. A request that states an origin
      // is a page, and the answer is no.
      if origin.is_some() {
         return Err(refuse(Refusal::Browser));
      }

      match host {
         Some(host) if loopback_host(host, self.port) => Ok(()),
         _ => Err(refuse(Refusal::Host)),
      }
   }

   /// The credential a request carried, when it carried one at all.
   ///
   /// `None` is not a failure here: the route behind this answers the handshake without one, and refuses
   /// everything else itself. A header that is present but wrong is still a refusal.
   fn credential(&self, header: Option<&str>) -> Result<Option<Caller>, Rejection> {
      match header {
         None => Ok(None),
         Some(header) => self.welcome(Some(header)).map(Some),
      }
   }

   /// Authenticate one request, spend its rate budget and remember that the profile was used.
   fn welcome(&self, header: Option<&str>) -> Result<Caller, Rejection> {
      let now = now_secs();

      let store = self.ctx.agent_profiles();
      let sessions = self.sessions.lock().unwrap_or_else(|error| error.into_inner());

      let caller = authenticate(&store, &sessions, header, now)
         .map_err(|error| refuse(Refusal::Anonymous(error)))?;
      drop(sessions);

      self
         .rate
         .check(&caller.profile.id, Instant::now())
         .map_err(|retry| refuse(Refusal::TooFast(retry.as_millis() as u64)))?;

      self.touch(&caller, now);

      Ok(caller)
   }

   /// Record the use in memory, and only in memory.
   ///
   /// The stamp feeds a column on the agents page. Writing the sealed profile store behind a request
   /// would let a request flood become a disk flood, and a flood is exactly what a rate-limited
   /// endpoint should expect; the store is written where it is written for everything else — when the
   /// owner changes it.
   fn touch(&self, caller: &Caller, now: u64) {
      self.ctx.agent_profiles().mark_used(&caller.profile.id, now);
   }

   /// Answer what a client asks before it holds a credential: the handshake, and the listings.
   ///
   /// A client opens with `initialize` before it holds a token, and it builds its system prompt from the
   /// answer — including the instructions. An endpoint that demanded the credential it is about to mint
   /// here answered 401 to the handshake, so the client never got them, never learned it was supposed to
   /// show anybody an identity, and the window it approved was the only thing either side ever said about
   /// it.
   ///
   /// The listings are open for the same reason, from the other end: a harness lists before it calls, so a
   /// listing held behind the window made the window the only thing a person could approve — a client
   /// whose tools the client could not see. A listing describes one grant, so it is answered for the
   /// profile the bridge names in `X-Zeus-Profile`; it describes the grant and does not use it, because
   /// `tools/call` and `resources/read` still authenticate.
   async fn serve_handshake(
      &self,
      headers: Headers,
      profile: Option<String>,
      body: Value,
   ) -> Response {
      let incoming = match Incoming::parse(body) {
         Ok(incoming) => incoming,
         Err(error) => return error_reply(None, &error),
      };

      let listed = matches!(
         incoming.method.as_str(),
         "tools/list" | "resources/list" | "resources/templates/list"
      );

      if !matches!(
         incoming.method.as_str(),
         "initialize" | "server/discover"
      ) && !listed
      {
         // The answer a credential-less request for anything else has always had: the handshake is the
         // one thing an unpaired client may ask for, and the transport says so in its own words.
         return refusal_reply(&Refusal::Anonymous(AuthError::Missing));
      }

      // A notification is owed no answer at all.
      let Some(id) = incoming.id.clone() else {
         return empty_reply(StatusCode::ACCEPTED);
      };

      // The era rules apply here too: the handshake is open, the protocol is not.
      let era = match era::detect(&incoming.method, incoming.params.as_ref()) {
         Ok(era) => era,
         Err(error) => return error_reply(Some(&id), &error),
      };

      if let Err(error) = era::check_headers(
         &era,
         &headers,
         &incoming.method,
         object_name(&incoming).as_deref(),
      ) {
         return error_reply(Some(&id), &error);
      }

      let requested = incoming
         .params
         .as_ref()
         .and_then(|params| params.get("protocolVersion"))
         .and_then(Value::as_str);

      if !listed {
         let answer = if incoming.method == "initialize" {
            types::initialize_no_ops(requested)
         } else {
            types::discover_without_ops()
         };

         return json_reply(StatusCode::OK, &jsonrpc::result(id, answer));
      }

      // A listing with no profile, or for one that is gone or switched off, is still an anonymous
      // request: there is no grant to describe.
      let Some(profile) = profile
         .and_then(|raw| profile_id(&raw))
         .and_then(|id| self.ctx.agent_profiles().profile(&id))
      else {
         return refusal_reply(&Refusal::Anonymous(AuthError::Missing));
      };

      if !profile.enabled {
         return refusal_reply(&Refusal::Anonymous(AuthError::Disabled));
      }

      let modern = era.is_modern();
      let result = match incoming.method.as_str() {
         "tools/list" => tools::list(&profile, modern),
         "resources/list" => resources::list(
            &Call {
               ctx: self.ctx.clone(),
               profile: profile.clone(),
               ops: self.ops.clone(),
               era,
               port: self.port,
               started_at: self.started_at,
            },
            modern,
         ),
         _ => resources::templates(&profile, modern),
      };

      json_reply(StatusCode::OK, &jsonrpc::result(id, result))
   }

   /// Answer one message, from authentication to the body on the wire.
   async fn serve(&self, caller: Caller, headers: Headers, body: Value) -> Response {
      let incoming = match Incoming::parse(body) {
         Ok(incoming) => incoming,
         Err(error) => return error_reply(None, &error),
      };

      // A notification is owed no answer at all, and the only one either era sends is the handshake's
      // `initialized`. An unknown one is accepted too: a client that sent it believed it mattered, and
      // there is nothing useful to say about a message that expects no reply.
      let Some(id) = incoming.id.clone() else {
         return empty_reply(StatusCode::ACCEPTED);
      };

      let era = match era::detect(&incoming.method, incoming.params.as_ref()) {
         Ok(era) => era,
         Err(error) => return error_reply(Some(&id), &error),
      };

      if let Err(error) = era::check_headers(
         &era,
         &headers,
         &incoming.method,
         object_name(&incoming).as_deref(),
      ) {
         return error_reply(Some(&id), &error);
      }

      let modern = era.is_modern();

      let call = Call {
         ctx: self.ctx.clone(),
         profile: caller.profile,
         ops: self.ops.clone(),
         era,
         port: self.port,
         started_at: self.started_at,
      };

      let outcome = match incoming.method.as_str() {
         "initialize" => Ok(types::initialize(
            self.ops.as_ref(),
            incoming
               .params
               .as_ref()
               .and_then(|params| params.get("protocolVersion"))
               .and_then(Value::as_str),
         )),
         "server/discover" => Ok(types::discover(self.ops.as_ref())),
         // The handshake era's keep-alive. The stateless revision removed it outright, so a modern
         // client asking for it is asking for a method this server does not have.
         "ping" if !modern => Ok(json!({})),
         "tools/list" => Ok(tools::list(&call.profile, modern)),
         "tools/call" => tools::call_request(&call, incoming.params.as_ref(), modern).await,
         "resources/list" => Ok(resources::list(&call, modern)),
         "resources/templates/list" => Ok(resources::templates(&call.profile, modern)),
         "resources/read" => read_resource(&call, incoming.params.as_ref(), modern),
         other => Err(ProtocolError::unknown_method(other)),
      };

      match outcome {
         Ok(result) => json_reply(StatusCode::OK, &jsonrpc::result(id, result)),
         Err(error) => error_reply(Some(&id), &error),
      }
   }
}

/// A request the transport answered before the protocol saw it.
#[derive(Debug)]
enum Refusal {
   /// The switch was turned off between the connection and the request.
   Stopped,
   /// A request that carries an `Origin`: a browser.
   Browser,
   /// A `Host` that is not this loopback endpoint.
   Host,
   /// No credential, or one that does not resolve.
   Anonymous(AuthError),
   /// The profile's budget is spent; the value is the wait in milliseconds.
   TooFast(u64),
}

impl warp::reject::Reject for Refusal {}

fn refuse(refusal: Refusal) -> Rejection {
   warp::reject::custom(refusal)
}

fn routes(server: Arc<Server>) -> impl Filter<Extract = (Response,), Error = Infallible> + Clone {
   // The handshake is answered before any credential exists, and it has to be: a harness builds its
   // system prompt from the answer, including the server's own `instructions`, and a client that is told
   // "no token" here never learns how to pair at all. So the route carries the header rather than
   // requiring it, and `handle` decides from the method the body names — `initialize` and
   // `server/discover` are open, everything else authenticates before it is parsed further.
   let mcp = warp::path("mcp")
      .and(warp::path::end())
      .and(warp::post())
      .and(with_admission(server.clone()))
      .and(with_credential(server.clone()))
      .and(warp::header::optional::<String>(
         "mcp-protocol-version",
      ))
      .and(warp::header::optional::<String>("mcp-method"))
      .and(warp::header::optional::<String>("mcp-name"))
      .and(warp::header::optional::<String>("x-zeus-profile"))
      .and(warp::body::content_length_limit(MAX_BODY_BYTES))
      .and(warp::body::json::<Value>())
      .and(with_server(server.clone()))
      .and_then(handle);

   // The three unauthenticated requests. A bridge cannot carry a credential before it has one, so
   // these are the handshake that mints it: `/health` says which run holds the port, `/pair` asks a
   // person to approve a secret's commitment, and `/pair/claim` exchanges the revealed secret for the
   // token. None of them reaches a tool.
   let health = warp::path("health")
      .and(warp::path::end())
      .and(warp::get())
      .and(with_admission(server.clone()))
      .and(with_server(server.clone()))
      .map(|server: Arc<Server>| health_reply(&server));

   let pair = warp::path("pair")
      .and(warp::path::end())
      .and(warp::post())
      .and(with_admission(server.clone()))
      .and(warp::body::content_length_limit(MAX_BODY_BYTES))
      .and(warp::body::json::<Value>())
      .and(with_server(server.clone()))
      .and_then(pair);

   let claim = warp::path("pair")
      .and(warp::path("claim"))
      .and(warp::path::end())
      .and(warp::post())
      .and(with_admission(server.clone()))
      .and(warp::body::content_length_limit(MAX_BODY_BYTES))
      .and(warp::body::json::<Value>())
      .and(with_server(server.clone()))
      .and_then(claim);

   mcp.or(health)
      .or(pair)
      .or(claim)
      .with(warp::trace::request())
      .recover(handle_rejection)
      .map(normalise)
}

/// The answer a health probe gets: which run this is, and nothing else.
fn health_reply(server: &Server) -> Response {
   json_reply(
      StatusCode::OK,
      &json!({"status": "ok", "nonce": server.nonce}),
   )
}

/// A pairing request: the profile it wants, the client's name for itself, and the commitment to the
/// secret only that client holds.
struct PairRequest {
   profile: String,
   label: String,
   commitment: [u8; 32],
}

impl PairRequest {
   fn parse(body: &Value) -> Option<Self> {
      let profile = body.get("profile")?.as_str()?.to_owned();
      let label: String = body
         .get("label")
         .and_then(Value::as_str)
         .unwrap_or("an MCP client")
         .chars()
         .take(64)
         .collect();
      let commitment: [u8; 32] =
         hex::decode(body.get("commitment")?.as_str()?).ok()?.try_into().ok()?;

      Some(Self {
         profile,
         label,
         commitment,
      })
   }
}

/// The store's key for the profile id a bridge was started with.
fn profile_id(raw: &str) -> Option<zeus_core::agent::AgentProfileId> {
   serde_json::from_value(Value::String(raw.to_owned())).ok()
}

/// Ask a person whether a run may connect, retrying while another prompt holds the screen.
///
/// The window is opened off the request: the handler has already answered the bridge by the time this
/// starts, so a person taking their time never holds the socket.
async fn confirm_pairing(
   ops: &dyn AgentOps,
   profile: &str,
   client: &str,
   identity: &str,
) -> PairDecision {
   for _ in 0..BUSY_RETRIES {
      let decision = ops.confirm_pairing(profile, client, identity).await;

      if decision != PairDecision::Busy {
         return decision;
      }

      tokio::time::sleep(BUSY_WAIT).await;
   }

   PairDecision::Busy
}

/// `POST /pair`: start, or report, the request a commitment stands for.
async fn pair(body: Value, server: Arc<Server>) -> Result<Response, Rejection> {
   // A locked Zeus has no window to raise and nobody to answer it, so it says so at once. Answering
   // "pending" and letting the bridge wait out its budget is what turned a lock into a 20-second
   // stall per call with a message telling the harness to go and approve a window that does not exist.
   let ctx = &server.ctx;

   if !ctx.read(|ctx| ctx.vault_unlocked) || ctx.read(|ctx| ctx.locked) {
      return Ok(pair_refusal(
         StatusCode::SERVICE_UNAVAILABLE,
         "AUTH_LOCKED",
         "Zeus is locked; unlock it, then call this tool again to approve this connection",
      ));
   }

   let Some(request) = PairRequest::parse(&body) else {
      return Ok(pair_refusal(
         StatusCode::BAD_REQUEST,
         "PAIRING_MALFORMED",
         "a pairing request needs a profile id and a 32-byte commitment in hex",
      ));
   };

   let Some(profile) =
      profile_id(&request.profile).and_then(|id| server.ctx.agent_profiles().profile(&id))
   else {
      // The id in the message, because the only caller who sees this is the person who pasted the
      // snippet: an agent told "no profile has that id" has nothing to compare it with or to say.
      return Ok(pair_refusal(
         StatusCode::NOT_FOUND,
         "PAIRING_UNKNOWN_PROFILE",
         &format!(
            "Zeus has no agent profile {}. Creating one in {} makes an id of its own — copy the id \
             from the Connect panel, not the one in an older config.",
            request.profile,
            crate::protocol::GRANT_LOCATION
         ),
      ));
   };

   if !profile.enabled {
      return Ok(pair_refusal(
         StatusCode::FORBIDDEN,
         "AUTH_PROFILE_DISABLED",
         "that profile is switched off in Zeus",
      ));
   }

   let ask = {
      let mut book = server.pairing.lock().unwrap_or_else(|error| error.into_inner());
      book.ask(
         request.commitment,
         profile.id.clone(),
         Instant::now(),
      )
   };

   if ask.fresh {
      // Only a fresh ask raises a window, so only a fresh ask spends the budget: a harness polling a
      // window that is already open is asking about an answer, not asking for another one. This route
      // carries no credential to spend the per-profile budget above against, so the profile it names is
      // what it is counted on — checked to be real just above, so a made-up id buys nothing.
      if let Err(wait) = server.pairing_gate.check(&profile.id, Instant::now()) {
         // Taken back out of the book: the entry the ask just created would otherwise answer "pending"
         // forever, and the harness would wait on a window that was never drawn.
         {
            let mut book = server.pairing.lock().unwrap_or_else(|error| error.into_inner());
            book.withdraw(&request.commitment);
         }

         return Ok(pair_refusal(
            StatusCode::TOO_MANY_REQUESTS,
            "PAIRING_TOO_FAST",
            &format!(
               "too many pairing requests for this profile; retry in {} ms",
               wait.as_millis()
            ),
         ));
      }

      let ops = server.ops.clone();
      let task = server.clone();
      let commitment = request.commitment;
      let client = request.label;
      let identity = ask.identity.clone();
      let profile_label = profile.label;

      tokio::spawn(async move {
         let decision = confirm_pairing(ops.as_ref(), &profile_label, &client, &identity).await;
         let mut book = task.pairing.lock().unwrap_or_else(|error| error.into_inner());
         book.decide(
            &commitment,
            decision == PairDecision::Approved,
            Instant::now(),
         );
      });
   }

   Ok(json_reply(
      StatusCode::OK,
      &json!({"state": ask.state.as_str(), "identity": ask.identity}),
   ))
}

/// `POST /pair/claim`: trade the revealed secret for the token its commitment was approved for.
async fn claim(body: Value, server: Arc<Server>) -> Result<Response, Rejection> {
   let Some(commitment): Option<[u8; 32]> = body
      .get("commitment")
      .and_then(Value::as_str)
      .and_then(|raw| hex::decode(raw).ok())
      .and_then(|bytes| bytes.try_into().ok())
   else {
      return Ok(pair_refusal(
         StatusCode::BAD_REQUEST,
         "PAIRING_MALFORMED",
         "a claim needs the 32-byte commitment in hex",
      ));
   };

   let Some(secret) =
      body.get("secret").and_then(Value::as_str).and_then(|raw| hex::decode(raw).ok())
   else {
      return Ok(pair_refusal(
         StatusCode::BAD_REQUEST,
         "PAIRING_MALFORMED",
         "a claim needs the secret in hex",
      ));
   };

   if keccak256(&secret).0 != commitment {
      return Ok(pair_refusal(
         StatusCode::UNAUTHORIZED,
         "PAIRING_BAD_SECRET",
         "the secret does not hash to the commitment that was approved",
      ));
   }

   // Deliberately ungated: a claim is a guess at a 32-byte secret whose hash is a commitment somebody
   // already approved, it draws no window and spawns nothing, so the attempts it can waste are a keccak
   // each. The gate sits on `/pair`, which is the route that can raise a window a person has to read.
   let taken = {
      let mut book = server.pairing.lock().unwrap_or_else(|error| error.into_inner());
      book.take(&commitment, Instant::now())
   };

   let Some(taken) = taken else {
      return Ok(pair_refusal(
         StatusCode::CONFLICT,
         "PAIRING_NOT_APPROVED",
         "this commitment has not been approved, or has already been collected",
      ));
   };

   let profile = taken.profile;

   let Some(record) = server.ctx.agent_profiles().profile(&profile) else {
      return Ok(pair_refusal(
         StatusCode::NOT_FOUND,
         "PAIRING_UNKNOWN_PROFILE",
         &format!(
            "the profile {profile} approved for this connection was deleted in Zeus before the \
             credential was collected; pair again with a profile that exists"
         ),
      ));
   };

   if !record.enabled {
      return Ok(pair_refusal(
         StatusCode::FORBIDDEN,
         "AUTH_PROFILE_DISABLED",
         "that profile is switched off in Zeus",
      ));
   }

   let (token, hash) = generate_token();
   let approved_at = now_secs();

   {
      let mut sessions = server.sessions.lock().unwrap_or_else(|error| error.into_inner());
      sessions.push(SessionCredential {
         profile: profile.clone(),
         token_hash: hash,
         label: record.label,
         approved_at,
      });
   }

   Ok(json_reply(
      StatusCode::OK,
      &json!({
         "token": token.as_str(),
         "profile": profile.to_string(),
         // Whether this credential came from a window a person answered just now, or from the approval
         // this run already holds for the same identity. A harness that keeps nothing pairs again after
         // every Zeus restart, and nothing in that path draws a window: an agent told only "approved"
         // cannot tell whether to point the user at a confirmation they can see.
         "answered": taken.answered,
      }),
   ))
}

/// A pairing answer in the same shape the transport's other refusals use.
fn pair_refusal(status: StatusCode, code: &str, message: &str) -> Response {
   json_reply(
      status,
      &json!({"error": {"code": code, "message": message}}),
   )
}

/// Collapse the two shapes a reply can take in this module — what the routes produced, and what
/// recovery produced for a refusal — into the one type the caller hands to `serve`.
fn normalise<T: Reply>(reply: T) -> Response {
   reply.into_response()
}

fn with_admission(server: Arc<Server>) -> impl Filter<Extract = (), Error = Rejection> + Clone {
   warp::header::optional::<String>("origin")
      .and(warp::header::optional::<String>("host"))
      .and_then(
         move |origin: Option<String>, host: Option<String>| {
            let server = server.clone();
            async move { server.admit(origin.as_deref(), host.as_deref()) }
         },
      )
      .untuple_one()
}

/// The credential, when the request carries one. A route that requires it refuses here; the handshake
/// entry point does not, and says so by asking for this instead.
fn with_credential(
   server: Arc<Server>,
) -> impl Filter<Extract = (Option<Caller>,), Error = Rejection> + Clone {
   warp::header::optional::<String>("authorization").and_then(move |header: Option<String>| {
      let server = server.clone();
      async move { server.credential(header.as_deref()) }
   })
}

fn with_server(
   server: Arc<Server>,
) -> impl Filter<Extract = (Arc<Server>,), Error = Infallible> + Clone {
   warp::any().map(move || server.clone())
}

async fn handle(
   caller: Option<Caller>,
   protocol_version: Option<String>,
   method: Option<String>,
   name: Option<String>,
   profile: Option<String>,
   body: Value,
   server: Arc<Server>,
) -> Result<Response, Rejection> {
   let headers = Headers {
      protocol_version,
      method,
      name,
   };

   match caller {
      Some(caller) => Ok(server.serve(caller, headers, body).await),
      None => Ok(server.serve_handshake(headers, profile, body).await),
   }
}

/// The one resource a request can name, read by the URI in its params.
fn read_resource(
   call: &Call,
   params: Option<&Value>,
   modern: bool,
) -> Result<Value, ProtocolError> {
   let uri = params
      .and_then(|params| params.get("uri"))
      .and_then(Value::as_str)
      .ok_or_else(|| ProtocolError::invalid_params("resources/read needs a uri"))?;

   resources::read(call, uri, modern)
}

/// The object a request names, for the header the modern era repeats it in.
fn object_name(incoming: &Incoming) -> Option<String> {
   if !era::names_an_object(&incoming.method) {
      return None;
   }

   let field = if incoming.method == "resources/read" {
      "uri"
   } else {
      "name"
   };

   incoming.params.as_ref()?.get(field)?.as_str().map(str::to_owned)
}

async fn handle_rejection(error: Rejection) -> Result<Response, Infallible> {
   if let Some(refusal) = error.find::<Refusal>() {
      return Ok(refusal_reply(refusal));
   }

   // A refusal from this module's own filters is the most specific thing that can be said about a
   // request, so it wins over the generic method and path rejections warp collects beside it.
   let refused = error.find::<Refusal>().is_some();

   if !refused && error.find::<warp::reject::MethodNotAllowed>().is_some() {
      return Ok(method_not_allowed());
   }

   if !refused && error.is_not_found() {
      return Ok(no_such_endpoint());
   }

   // `content_length_limit` rejects a request that declares no length at all before it compares one, and
   // an honest harness that framed its body differently is not a Zeus bug: it is told which header it
   // owes, in the status HTTP has for exactly this.
   if error.find::<warp::reject::LengthRequired>().is_some() {
      let error = ProtocolError::new(
         ProtocolError::INVALID_REQUEST,
         "the request must declare a Content-Length header",
      );

      return Ok(json_reply(
         StatusCode::LENGTH_REQUIRED,
         &jsonrpc::error(None, &error),
      ));
   }

   if error.find::<warp::reject::PayloadTooLarge>().is_some() {
      let error = ProtocolError::new(
         ProtocolError::INVALID_REQUEST,
         format!("the request body is larger than {MAX_BODY_BYTES} bytes"),
      );

      return Ok(json_reply(
         StatusCode::PAYLOAD_TOO_LARGE,
         &jsonrpc::error(None, &error),
      ));
   }

   if error.find::<warp::reject::UnsupportedMediaType>().is_some() {
      let error = ProtocolError::new(
         ProtocolError::INVALID_REQUEST,
         "the request body must be application/json",
      );

      return Ok(json_reply(
         StatusCode::UNSUPPORTED_MEDIA_TYPE,
         &jsonrpc::error(None, &error),
      ));
   }

   if error.find::<warp::filters::body::BodyDeserializeError>().is_some() {
      let error = ProtocolError::new(
         ProtocolError::PARSE_ERROR,
         "the request body is not valid JSON",
      );

      return Ok(json_reply(
         StatusCode::BAD_REQUEST,
         &jsonrpc::error(None, &error),
      ));
   }

   tracing::warn!("Unhandled rejection on the agent endpoint: {error:?}");

   let error = ProtocolError::internal("the agent server could not handle this request");

   Ok(json_reply(
      StatusCode::INTERNAL_SERVER_ERROR,
      &jsonrpc::error(None, &error),
   ))
}

/// The answer a transport-level refusal gets.
fn refusal_reply(refusal: &Refusal) -> Response {
   match refusal {
      Refusal::Stopped => transport(
         StatusCode::SERVICE_UNAVAILABLE,
         "AGENT_SERVER_STOPPED",
         "The agent server was stopped in Zeus",
         "Start it again in Zeus, then retry.",
      ),
      Refusal::Browser => transport(
         StatusCode::FORBIDDEN,
         "BROWSER_REQUEST",
         "This endpoint does not serve browser requests",
         "Call it from the harness, not from a page.",
      ),
      Refusal::Host => transport(
         StatusCode::FORBIDDEN,
         "UNEXPECTED_HOST",
         "The Host header is not this loopback endpoint",
         "Call it as http://127.0.0.1:<port>/mcp.",
      ),
      Refusal::Anonymous(error) => {
         let mut reply = transport(
            StatusCode::UNAUTHORIZED,
            error.code(),
            error.message(),
            error.hint(),
         );

         reply.headers_mut().insert(
            WWW_AUTHENTICATE,
            HeaderValue::from_static(CHALLENGE),
         );

         reply
      }
      // The wait is in both the header HTTP defines for it and the body, because a harness that only
      // reads JSON would otherwise have no idea how long to wait.
      Refusal::TooFast(wait) => json_reply(
         StatusCode::TOO_MANY_REQUESTS,
         &json!({"error": {
            "code": "RATE_LIMITED",
            "message": "This credential has used its 120-call burst and its 120 calls a minute",
            "hint": "Wait the time in retry_after_ms, then retry.",
            "retry_after_ms": wait,
         }}),
      )
      .with_retry_after(*wait),
   }
}

/// The 405 a request with the wrong method gets, with the one method the endpoint answers.
fn method_not_allowed() -> Response {
   let mut reply = transport(
      StatusCode::METHOD_NOT_ALLOWED,
      "METHOD_NOT_ALLOWED",
      "This endpoint answers POST only",
      "Send the request as POST /mcp.",
   );

   reply.headers_mut().insert(
      warp::http::header::ALLOW,
      HeaderValue::from_static("POST"),
   );

   reply
}

/// The 404 an unknown path gets: a JSON-RPC body, so a client that reads the body learns what the
/// status said.
fn no_such_endpoint() -> Response {
   json_reply(
      StatusCode::NOT_FOUND,
      &jsonrpc::error(
         None,
         &ProtocolError::invalid_request("no such endpoint: POST /mcp is the only one"),
      ),
   )
}

/// A JSON body for a transport-level refusal, in the shape every other error uses.
fn transport(status: StatusCode, code: &str, message: &str, hint: &str) -> Response {
   json_reply(
      status,
      &json!({"error": {"code": code, "message": message, "hint": hint}}),
   )
}

/// The reply an error in the protocol itself gets: `400` for the cases the protocol names, `200`
/// otherwise, because a JSON-RPC error is a successful exchange.
fn error_reply(id: Option<&jsonrpc::Id>, error: &ProtocolError) -> Response {
   let status = if error.rejected {
      StatusCode::BAD_REQUEST
   } else {
      StatusCode::OK
   };

   json_reply(status, &jsonrpc::error(id, error))
}

fn json_reply(status: StatusCode, body: &Value) -> Response {
   warp::reply::with_status(warp::reply::json(body), status).into_response()
}

fn empty_reply(status: StatusCode) -> Response {
   warp::reply::with_status(warp::reply::reply(), status).into_response()
}

/// A retry hint on a 429, in the header HTTP already defines for it.
trait RetryAfter {
   fn with_retry_after(self, milliseconds: u64) -> Self;
}

impl RetryAfter for Response {
   fn with_retry_after(mut self, milliseconds: u64) -> Self {
      let seconds = milliseconds.div_ceil(1000).max(1);

      if let Ok(value) = HeaderValue::from_str(&seconds.to_string()) {
         self.headers_mut().insert(warp::http::header::RETRY_AFTER, value);
      }

      self
   }
}

/// Whether a `Host` header names this loopback endpoint.
///
/// The transport asks for this: without it a name that resolves to loopback reaches the listener, and the
/// only thing standing between that name and the wallet would be the token.
fn loopback_host(host: &str, port: u16) -> bool {
   let (name, declared) = match host.rsplit_once(':') {
      Some((name, declared)) => (name, Some(declared)),
      None => (host, None),
   };

   let name = name.trim_start_matches('[').trim_end_matches(']');

   let named = name.eq_ignore_ascii_case("localhost") || name == "127.0.0.1" || name == "::1";
   let ported = declared.is_none_or(|declared| declared.parse::<u16>().ok() == Some(port));

   named && ported
}

/// Bind the listener on a loopback port the OS hands out.
///
/// The kernel reserves the port in the same call that binds it, so there is no candidate for another
/// process to take first and no walk to get wrong: a start either has a port or fails for a reason
/// that is not a collision. The card is what tells a client where it landed.
fn bind() -> Result<std::net::TcpListener, anyhow::Error> {
   let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
      .map_err(|e| anyhow::anyhow!("cannot listen on 127.0.0.1: {e}"))?;

   listener.set_nonblocking(true)?;

   Ok(listener)
}

/// What the rendezvous file holds.
///
/// The pid and the port are what make a card owned: `remove_card` reads them back and removes the file
/// only when they name the listener that is stopping.
#[derive(Serialize, Deserialize)]
struct SessionCard {
   port: u16,
   pid: u32,
   version: String,
   started_at: u64,
   /// The random name this run gives itself. The bridge asks `/health` for it before it presents a
   /// token, so a card left behind by a crashed run cannot hand that token to whatever now holds the
   /// port.
   #[serde(default)]
   nonce: String,
}

/// The part of the session card the stdio bridge reads.
///
/// The rest of the card identifies the listener that wrote it; a bridge needs only where to connect
/// and the per-run credential for the profile it was started for.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BridgeSession {
   pub port: u16,
   /// The name the listener publishes on `/health`; the bridge compares it before it pairs.
   #[serde(default)]
   pub nonce: String,
}

fn card_path() -> Result<PathBuf, anyhow::Error> {
   file_path(PersistedFile::Mcp)
}

fn write_card(card: &SessionCard) -> Result<(), anyhow::Error> {
   ensure_data_dir()?;
   let bytes = serde_json::to_vec_pretty(card)?;
   write_private_atomic(&card_path()?, &bytes)
}

/// Remove the card, if it is this listener's.
///
/// A missing file is what a stop wants to leave behind, so it is not a failure. A file that names another
/// listener, or that cannot be read back as a card at all, is left where it is: this listener did not write
/// it, and nothing here can say it is stale.
fn remove_card(port: u16) {
   let Ok(path) = card_path() else {
      return;
   };

   let ours = match std::fs::read(&path) {
      Ok(bytes) => serde_json::from_slice::<SessionCard>(&bytes)
         .is_ok_and(|card| card.pid == process::id() && card.port == port),
      Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
      Err(e) => {
         tracing::warn!("Could not read {}: {e}", path.display());
         return;
      }
   };

   if !ours {
      return;
   }

   if let Err(e) = std::fs::remove_file(&path)
      && e.kind() != std::io::ErrorKind::NotFound
   {
      tracing::warn!("Could not remove {}: {e}", path.display());
   }
}

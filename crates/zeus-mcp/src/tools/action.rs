//! One tool call, one action: durable enough to replay, never a second send.
//!
//! An agent that loses its connection mid-send cannot know whether the transaction was broadcast, so it
//! retries — and a retry that sends again is the worst failure this surface can have. A caller therefore
//! names its action with `action_id`: the same id with the same arguments replays the first answer, the same
//! id with other arguments is refused, and no id runs the call and says it is not idempotent.
//!
//! The action runs on its own task. The HTTP request only reads the result, so a client that gives up does
//! not cancel a transaction in flight — and does not drop the confirmation the user is looking at either,
//! which would leave a modal nobody listens to.
//!
//! Only a completed action is kept. A refusal is dropped as soon as it is answered: nothing was sent, so a
//! retry may legitimately succeed — and after a broadcast whose receipt timed out the honest answer is
//! "check the history", never "it failed".

use super::{Call, ToolOutput, Warning};
use crate::error::ToolError;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::future::Future;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// How long a finished action can be replayed for.
const KEEP: Duration = Duration::from_secs(600);

/// What one action came to.
type Outcome = Result<ToolOutput, ToolError>;

/// One action this server has run, or is running.
struct Entry {
   /// What the request asked for, so the same id with another payload cannot be mistaken for a retry.
   fingerprint: String,
   started: Instant,
   outcome: watch::Receiver<Option<Outcome>>,
}

/// What a call with an `action_id` found under the lock: an action already running, or its own claim on a
/// new one. The claim inserts the entry, so it has to be made in the scope that looked for one.
enum Claim {
   /// The action is already registered; this caller waits for the answer it is still producing.
   Replay(watch::Receiver<Option<Outcome>>),
   /// This caller registered the action: it starts the body, and the answer goes to every waiter.
   First(
      watch::Sender<Option<Outcome>>,
      watch::Receiver<Option<Outcome>>,
   ),
}

/// The actions this server has run, keyed by the credential, the tool and the id.
///
/// The tool is part of the key because an id belongs to the action it names: a harness that numbers its
/// own actions per tool uses "1" for a send and "1" for a swap, and a key of (credential, id) alone would
/// refuse the second as a reused id. The fingerprint still decides whether a repeat is a retry.
static ACTIONS: LazyLock<Mutex<HashMap<(String, String, String), Entry>>> =
   LazyLock::new(Default::default);

/// Run one action, once, and answer what it came to.
///
/// `tool` is the name the call reached the table under, and it is half the key: see [`ACTIONS`]. `body`
/// is built by the caller with everything it needs moved into it: it outlives the request that started it.
pub async fn run<F>(
   call: &Call,
   tool: &str,
   arguments: &Value,
   body: F,
) -> Result<ToolOutput, ToolError>
where
   F: Future<Output = Outcome> + Send + 'static,
{
   let Some(id) = arguments.get("action_id").and_then(Value::as_str) else {
      // Without an id there is nothing to recognise a retry by, and guessing one would be worse than
      // saying so: the call runs once, and the answer says a second call is a second action. It still
      // runs on its own task, because idempotency is not what keeps a transaction in flight: a request
      // that gives up — a timeout, a restarted harness — drops this future, and a body awaited on it
      // would be cancelled after the confirmation was answered and before the broadcast.
      let (sender, receiver) = watch::channel(None);

      tokio::spawn(async move {
         // No receiver is not a failure: the request that asked may already have gone.
         let _ = sender.send(Some(body.await));
      });

      let output = wait(receiver).await??;

      return Ok(output.stamped(json!({"id": null, "replayed": false, "idempotent": false})));
   };

   let key = (
      call.profile.id.to_string(),
      tool.to_owned(),
      id.to_owned(),
   );
   let wanted = fingerprint(arguments);

   // One lock scope decides and claims. The entry has to read "running" before the guard is released, or
   // two callers that arrive together both find nothing and both start the action — the one duplicate
   // send this file exists to prevent, and a window the previous re-acquire left open.
   let claim = {
      let mut actions = ACTIONS.lock().unwrap();
      // Age may retire an answer, never a running action. Evicting one still in flight would let the
      // next retry of its id start a second action; that one is refused BUSY by the wallet lock, and
      // the refusal removes the entry, so a later retry would find nothing and run it again.
      actions.retain(|_, entry| {
         let answered = entry.outcome.borrow().is_some();
         let abandoned = entry.outcome.has_changed().is_err();

         entry.started.elapsed() < KEEP || !(answered || abandoned)
      });

      let stored = actions
         .get(&key)
         .map(|entry| (entry.fingerprint.clone(), entry.outcome.clone()));

      match stored {
         Some((fingerprint, _)) if fingerprint != wanted => {
            return Err(ToolError::validation(format!(
               "action_id {id} was already used for a different request"
            ))
            .with_hint(
               "Use a new id for a new action, or repeat the arguments of the one it was used for.",
            ));
         }
         Some((_, outcome)) => Claim::Replay(outcome),
         None => {
            let (sender, receiver) = watch::channel(None);

            actions.insert(
               key.clone(),
               Entry {
                  fingerprint: wanted,
                  started: Instant::now(),
                  outcome: receiver.clone(),
               },
            );

            Claim::First(sender, receiver)
         }
      }
   };

   let replayed = matches!(&claim, Claim::Replay(_));

   let outcome = match claim {
      Claim::Replay(outcome) => wait(outcome).await?,
      Claim::First(sender, receiver) => {
         // Detached on purpose: the request reads the answer, it does not drive the action.
         tokio::spawn(async move {
            let outcome = body.await;

            // A refusal is not an outcome to replay — see the module docs.
            if outcome.is_err() {
               ACTIONS.lock().unwrap().remove(&key);
            }

            let _ = sender.send(Some(outcome));
         });

         wait(receiver).await?
      }
   };

   outcome.map(|output| output.stamped(json!({"id": id, "replayed": replayed, "idempotent": true})))
}

/// Stamp a preview's answer: the id it carried, and the fact that a preview never consumed it.
///
/// A dry run answers before run is reached, and it must not register its id: registering one would make
/// the real send that repeats it replay the preview and never send at all. The answer says so rather than
/// leaving the caller to notice that its id went nowhere.
pub fn preview(data: Value, arguments: &Value) -> ToolOutput {
   let id = arguments.get("action_id").and_then(Value::as_str).map(str::to_owned);

   let mut output = ToolOutput::new(data)
      .stamped(json!({"id": id, "replayed": false, "idempotent": false, "preview": true}));

   // A preview runs no flow, so it has no promise to read and decides on the envelope alone. Saying so is
   // the difference between "this will be allowed" and "the envelope allows it": a transfer tax or a bad
   // route is only visible when the promise and the simulation are compared, and that happens at broadcast.
   output.warnings.push(Warning {
      code: "PREVIEW_SKIPS_REVIEW",
      message: PREVIEW_SKIPS_REVIEW.to_owned(),
      effect: "an allowed preview is not a promise the broadcast will be allowed",
   });

   output
}

/// What a preview does not do: the review needs a promise, and only a flow builds one.
const PREVIEW_SKIPS_REVIEW: &str = "This preview decides on the envelope alone: the price-impact and shortfall review runs at broadcast.";

/// Wait for an action's answer, whether this call started it or is replaying one still in flight.
async fn wait(mut receiver: watch::Receiver<Option<Outcome>>) -> Result<Outcome, ToolError> {
   loop {
      if let Some(outcome) = receiver.borrow().clone() {
         return Ok(outcome);
      }

      if receiver.changed().await.is_err() {
         return Err(ToolError::internal(
            "the action ended before it answered anything",
         ));
      }
   }
}

/// The request's own bytes, minus the id, so two calls can be compared without trusting key order.
fn fingerprint(arguments: &Value) -> String {
   let mut arguments = arguments.clone();

   if let Value::Object(map) = &mut arguments {
      map.remove("action_id");
   }

   arguments.to_string()
}

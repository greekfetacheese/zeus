# The agent endpoint

Zeus can listen for a model harness — Claude Code and anything else that speaks MCP — on
`127.0.0.1`, and answer it with a grant the user wrote. This page is the user's guide: how to turn it
on, how to connect a harness, what an agent can do, and what the app does about it.

The endpoint is **the user's, in both directions**: no tool starts, stops or reconfigures it. It is not
a switch at all — Zeus opens the listener while it runs and there is at least one credential for it to
authenticate, and closes it when the last one is deleted. The Agents page reports that state; the brake it
offers is the credentials, not the socket.

## 1. Turning it on

Settings → Agents.

1. **New agent** mints a profile with nothing granted, and its **Connect** panel shows the stable
   bridge snippet. A profile is a grant, not a secret: nothing long-lived is minted beside it.
2. **Grant** what that credential may do. The grant has two halves:
   - the **wallets** it may act for, each with the capabilities it holds and the tokens and NFTs that
     may leave it — the allowlist is the bound, and an empty one allows nothing;
   - the **screens** it may read or write in Settings.
3. **Nothing to start.** The listener opens by itself as soon as one credential exists — an endpoint with
   nothing to authenticate accepts no one — and the status row at the top of the Agents page says which
   port it is on.

Nothing is granted by default. A fresh credential may ask `zeus_status`, `zeus_help` and
`agent_activity`, and it can see the four `settings_*` tools — but those refuse every screen until the
grant names it, and the refusal says which switch to turn on. No wallet is visible, and no write exists.

## 2. Connecting a harness

The **bridge** is the connection. The Agents page's **Connect** panel offers one JSON snippet that runs
`zeus mcp-bridge --profile <profile-id>`; it carries **no port and no token**, so it does not go stale
when the listener moves or the harness pairs again.

At launch the bridge reads the session card `data/mcp.json`, which holds the listener's current port
and the random nonce of the run that wrote it. It asks `GET /health` for that nonce before it sends
anything, so a card left behind by a crashed Zeus cannot make it hand a secret to whatever now holds the
port. It then **pairs**: the bridge mints a secret it never sends, sends `keccak256(secret)`, and Zeus
shows you an **identity** derived from that commitment — six words, e.g.
`canyon-rotate-violet-garnet-pigeon-ladder`. A six-word BIP39 identity carries sixty-six bits, so it
covers the whole commitment and it is easier to read back than a hex code. The harness is told, in the
server's own instructions, to show you that identity and stop; when a call answers "STOP and show the
user this identity", the agent puts the words in front of you. **Approve the window only if the words
there and the words it showed you are the same** — that is what ties the window you are looking at to
the harness you just started. A yes is traded, once, for a token the listener keeps in memory.

**Nothing is written to disk.** The bridge keeps that token in its own process and nowhere else, so a
restart pairs again — one window per bridge process, which is what buys the property that reading a disk
buys a thief nothing. It used to keep the token under `$XDG_STATE_HOME/zeus/mcp/` (`%LOCALAPPDATA%\zeus\mcp`
on Windows), owner-only; a file like that is readable by any process running as you, and a credential
that outlives the wallet it can spend is the wrong thing to leave lying around. A stale one from an
older build is removed on the next pairing. Zeus forgets every session on restart, locking the vault
ends them at once, and even without either a session is worth **twelve hours** and no more. The bridge
presents the same secret again when a credential is refused, so that costs no window at all. The card
itself is a rendezvous — a port and a run name — and carries no credential. The profile id in the
command is not a secret.

**The window comes on the first tool call, not at start.** The bridge asks for nothing until your
harness sends something, so a harness that is mounted but never used never draws a window. The tool
list, and the list of documents, are answered without a credential: they say what the profile's grant
allows, and nothing in them can move money. Everything that acts still pairs first.

| Harness | Transport | What to paste |
|---|---|---|
| Claude Code | stdio | `claude mcp add --transport stdio zeus -- "<path-to-zeus>" mcp-bridge --profile <profile-id> --session "<path-to-data>/mcp.json"` |
| Any harness with a JSON config | stdio | `{"mcpServers": {"zeus": {"command": "<path-to-zeus>", "args": ["mcp-bridge", "--profile", "<profile-id>", "--session", "<path-to-data>/mcp.json"]}}}` |

The profile id in the command is the one in Zeus's own Connect panel. A snippet copied from an older
build, or a profile deleted and created again, carries an id Zeus no longer has: the first call then
refuses with **PAIRING_UNKNOWN_PROFILE** and names that id, so you can compare it with the panel and
paste the current snippet. Nothing is approved and no window opens until the id matches.

Any harness that speaks MCP over stdio uses the same bridge. The Connect panel copies the JSON shape,
because that is the one harnesses write into their own config files; Claude Code's add line is the same
command typed by hand.

The listener still serves this over loopback HTTP, and the only credential it accepts is one a pairing
minted: a harness that speaks HTTP directly pairs the same way the bridge does, which is why the bridge
is a stdio wrapper rather than a token in a config. Nothing long-lived is stored, so there is no token
to paste, rotate or leak — and switching a profile off or deleting it ends every session it holds on the
next request.

## 3. What an agent can do

Every tool is either a **read** or a **write**, and every write needs a capability the grant holds.
`zeus_help` is the authoritative list for the build in front of you — the names, the capability each
needs, and the meaning of every refusal code; `zeus_status` says what the calling credential holds.

- **Reads**: the wallet list, one wallet, its portfolio, private balances, transaction history,
  approvals, delegation, contacts, networks, pools, connected dapps, the settings screens, a swap
  quote, the balance of any token — tracked or not — and `agent_activity`, which answers what this
  credential has done lately.
- **Writes**: sending a coin or token, sending an NFT, revoking an approval, removing a wallet's
  delegation (never creating one: delegating is the owner's own action), swapping, bridging,
  shielding into the wallet's own private balance, shielding into another zk address (its own switch),
  unshielding, merging private notes, adding a pool,
  adding a token to a portfolio (which files the app's own list entry too) or to the token list
  alone, adding or removing a contact, disconnecting a dapp, changing an endpoint, writing a
  settings screen, exporting data, deriving or importing a wallet.

A **write that moves money** runs the app's own screens:
the grant's allowlist, the recipient screen, the wallet lock, the app's confirmation window when the
profile asks for every change, and the app's record. A granted write with no prompt is announced out
loud and written to the activity ring.

**A new agent asks before every action**, and that is the mode to keep on. The window is the last thing
between a granted agent and the money, and the reason it matters is the one the disk does not show: a
process running as you can ask Zeus for its own pairing, so the grant is what bounds an agent and the
window is what makes each action yours. Turn it off — **Ask before every action** on the agent's Wallets
screen — only for a harness you trust with the whole of what it was granted; a granted write then runs
on its own authority, announced and recorded, with no press in between. Neither the ceilings below nor
any other check changes with the mode.

Two ceilings bound every agent action, in either mode, both read from the grant and both measured
against what the tool was promised rather than against a price:

- **Max price impact** (5% by default) — a swap whose simulated output is worth this much less than its
  quote is refused with `PRICE_IMPACT`, and so is a swap whose signed calldata would accept a price
  that far below the quote (the floor the slippage setting produces), with `EXECUTION_SLIPPAGE`.
- **Max shortfall** (1% by default) — an action that delivers this much less than the amount it promised
  is refused with `OUTPUT_SHORTFALL`. This is the one that catches a transfer tax: the simulation
  measures what the recipient actually receives, not what the calldata asked for.

A token Zeus has no dollar price for cannot have its impact measured, and an action whose output is
unpriced is refused with `PRICE_UNAVAILABLE` rather than guessed at. A bridge's own fee is not part of
the price-impact comparison: it is the bargain rather than a loss, so it comes off the quote before the
two are measured. It is still a cost the grant bounds, so a fee past the shortfall ceiling is refused
with `BRIDGE_FEE`. All of these refusals travel as `SIMULATION_REFUSED` over MCP, and the message
carries the numbers: "the trade loses 5.01% to price impact where this grant allows 5.00%". Both ceilings live in
the grant editor, and they hold whatever the profile's mode is: the window a person answers shows the
simulation, not these ceilings, and it is answered by someone who may click through — so a mode does not
lift them. A profile that asks before every change still asks; the ceilings decide what it is allowed to
put in front of that person at all.

Every money answer carries the reading beside the diffs, whether it was allowed or refused:

    "review": {
      "price_impact_bps": 29,      // what the trade lost against its quote
      "shortfall_bps": 0,          // what arrived short of what was promised
      "fee_bps": null,             // a bridge's own cut, excluded from price impact but bounded
      "usd_in": 1700.0, "usd_out": 1695.0,
      "unpriced": [],              // currencies nobody could price
      "measured": true, "complete": true
    }

A flow that states no promise — a dapp request, an approval — reports `null` rather than a row of
zeroes: "nothing was measured" and "nothing was lost" are different answers. The activity entry keeps
the same reading in its `detail`, because an autonomous action has no window anyone saw it in.

Amounts are decimal strings with the token's own decimals (`"1.25"`, `decimals: 6`), never JSON
numbers. Addresses are full and lowercased; a name never replaces one in a field an action consumes.
`action_id` makes a call idempotent: the same id with the same arguments replays the first answer
instead of sending twice.

## 4. What it says, and what it records

An autonomous action leaves two traces, because a user may not be watching the screen:

- **The announcement.** One sentence through the accessibility channel — "Agent sent 12 USDC to
  0x1234…abcd" — and, when something is refused, "Agent was denied: …". Sentences from tools wait their
  turn, so two actions finishing together are two announcements rather than one.
- **The activity ring.** Every call that ran and every refusal, with the tool, the wallet, the
  decision, the refusal's code, the transaction hash and the estimated value. A *read* is recorded too:
  being shown only the refusals made a read that ran look like a call that never happened. The cost is
  that a portfolio poll every thirty seconds is a row every thirty seconds, and the ring keeps the newest
  five thousand — a chatty harness spends history, never correctness, and a call is recorded once, so a
  write the pipeline broadcast is one row and not two. The Agents page shows it under **Activity**, newest
  first, and the `agent_activity` tool reads the same rows back to the agent that made them — never
  another credential's.

A row that produced a transaction links to the transaction history, where the outcome is.

## 5. Stopping it

There is one brake, and it takes the credentials rather than the socket.

- **Stop all agents** (the Agents page, beside the status light): every credential is turned off, so the
  next request authenticates against nothing. **Nothing is revoked** — the grants and the profiles are
  still there, and turning one back on is what resumes it. This is the one to press when something looks
  wrong, and it is announced.
- To close the socket itself, delete the last credential, or quit Zeus. The listener never answers an
  unauthenticated request while it is up, which is why the credential is the brake that matters.

A call that had already passed the grant when the switch was thrown finishes: stopping is about the next
request, not about cancelling one in flight.

## 6. What this is not

- It is **not** a way to let someone else spend your money. The allowlist and the grant are the bound,
  and an agent cannot widen them.
- It is **not** protection from a process running as you. A local program that can run as this user
  can read the same files Zeus can; the endpoint raises the *cost* of misuse and leaves a trace, and
  says so plainly rather than pretending otherwise.
- It is **not** an approval surface. An agent can never approve a new dapp connection, type a
  password, or import a key: those are handed back to the user's own window, and the agent is told to
  wait for it.

What that means in practice: the endpoint is worth turning on because it bounds what a model can do
and says what it did, and it is not worth turning on for a wallet you would not leave unlocked on a
shared machine.

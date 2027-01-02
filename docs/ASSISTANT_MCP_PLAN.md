# Assistant and MCP plan

Status: **partly built.** Written 2026-09-13, updated 2026-12-30.

| Part | State |
|---|---|
| Tool registry with 14 read-only tools | Built, `src/service/assistant/` |
| MCP server at `/mcp` | Built, off by default (`[mcp]`) |
| Chat endpoint, its loop, streaming and grounding checks | Not built |
| Image policy for chat models | Not built. `/mcp` has the switch `send_pictures`, off by default |
| Write tools and approvals | Not built |

What a user needs to know is in the guide, `book/src/guide/assistants.md`. This
file is for whoever works on the code.

One tool registry has two ways in:

- `/mcp`: a Model Context Protocol server (the `rmcp` crate) for assistants that
  bring their own model, such as Claude, IDEs and Home Assistant.
- `POST /api/v3/chat/completion`, to be built: a server-side agent loop against an
  OpenAI-compatible chat model, streamed as NDJSON.

Both call the same tool code, which calls service functions directly (not HTTP)
and enforces the same JWT, RBAC and per-monitor ACL as the REST API. Tools are
read-only. Write tools, if they come, exist only when config turns them on, only
for admins, and only after an explicit approval.

## What we're copying and what we aren't

**Frigate 0.18** (`frigate/api/chat.py`, `frigate/genai/prompts.py`, tag
`v0.18.0`):

- Keep: OpenAI function-calling tool definitions; a server-side loop capped by
  `max_tool_iterations` (default 5, client may ask for 1–10); NDJSON streaming
  with typed lines; the client replays the returned `messages` chain next turn
  (keeps the prompt prefix stable for caching); images never go in tool
  messages but are re-injected as a user message with `image_url` parts, and
  only when the model supports vision; per-camera access checks inside each
  tool.
- Don't copy: Frigate has no approval step. `set_camera_state` just checks the
  `remote-role` header and tells the model "admin required". It also sends
  images to any vision-capable provider, cloud included, with no policy switch.
  Both are fixed below.

**zmNinjaNg** (`app/src/lib/assistant/`):

- Keep: read-only enforced by structure (the tool type can't express a
  mutation) plus a refusal for known action names; the two code-decidable
  grounding checks in `grounding.ts` (answer denies data the tools found; answer
  echoes raw tool JSON) with one corrective retry, then a fallback to the tool's
  own summary; history bounded by message count, characters and turns.
- Different here: zmNinjaNg's loop runs on the client and calls REST endpoints,
  and it never sends images to a model. zm-api runs the loop server-side, where
  the tools can use service functions, the stream socket and the VLM directly.
  zmNinjaNg can keep its client loop and call the MCP endpoint or the same REST
  API; nothing here forces it to switch.

## Tool registry (built)

`src/service/assistant/`:

| File | What is in it |
|---|---|
| `mod.rs` | `Tool`, `tools_for` (what this caller is offered), `call` (the one way to run a tool), the instructions for the assistant |
| `args.rs` | Arguments, time windows, the row limit, and `clean` for text from cameras |
| `tools/` | The tools, in the constant list `TOOLS` |
| `src/repo/assistant.rs` | The queries, and every count |

A tool is a constant, not a trait object: name, description, the permission it
needs, whether this server can offer it, its JSON Schema and an async function.
There is nothing to build at startup.

`call` does the same for every tool:

1. Checks the caller's permission, the same `Feature` and `Level` as the REST
   route with that data.
2. Takes a slot: 4 calls at a time for one user, 16 in all.
3. Gives the call a database connection of its own, on which the database stops
   every query after `call_timeout_seconds`. That covers the queries of the
   search index and of SeaORM too, and a slow question can't use up the
   connections the REST API needs.
4. Resolves `MonitorScope` afresh, so a permission change applies to the next
   call.
5. Answers after `call_timeout_seconds` (10 by default) at the latest. The slot is
   free when the last query has ended.
6. Logs the user, the tool, the outcome and the time it took, without the
   arguments, which can hold a name or a plate.

The caller of `call` writes the audit log (`McpServer::record`), because only it
knows the client's address.

Never drop the future of a query on that connection (`tokio::time::timeout`,
`select!`). The database works on, and sqlx 0.9 then can't always close the
connection. `ToolCtx::in_time` gives one part of an answer a shorter limit, in the
database.

Rules for a new tool:

- A monitor or event the caller may not see gets the same answer as one that
  doesn't exist. `no_tool_shows_a_hidden_monitor` in `tests/it_mcp.rs` runs every
  tool in `TOOLS` as a restricted user, and fails for a tool it has no arguments
  for. `a_hidden_monitor_changes_no_number` compares every answer with and
  without the rows of the hidden monitor.
- An error the caller sees is in the tool's own words. The text of an `AppError`
  goes to the log only: it can hold a server's address or what a model said.
- Counts take the events that began in the window (`Take::Began`), lists those
  with any part in it (`Take::Overlap`, the rule of `GET /events`).
- Whether an event is still being recorded has one rule, `tools::recording`.
- A number comes from SQL (`total`, `total_events`), never from the length of a
  list. A list has at most 50 rows and one call covers at most 31 days. When
  something was cut off, `caveats` says so.
- Text from cameras, models and users goes through `args::clean` into a field of
  its own. It never goes into an error, a caveat or a description.
- Say in the description which questions the tool is for. Model tests showed that
  a small model fills in optional arguments it was not asked about, so `null`, an
  empty string and `false` must mean the same as leaving the argument out.

### The tools

| Tool | Backed by | Needs View on |
|---|---|---|
| `list_monitors`, `get_monitor` | `repo::assistant::monitors`, the status row and the open events | Monitors, or for `get_monitor` the monitor itself |
| `describe_live_view` | `service::zmnext::ondemand::describe`; only with zm-next | Stream |
| `recap` | totals per monitor and object, plates, people, ratings, and the events with the most motion | Events |
| `count_events` | `repo::assistant::event_totals`, by monitor, day or hour | Events |
| `search_events` | `SearchService::search` when there is a query and event search is on, else SQL | Events |
| `get_event` | the event row, tags and `zmnext_*` results | Events |
| `get_event_picture` | the picture `GET /api/v3/events/{id}/thumbnail` serves; only with `send_pictures` | Events |
| `find_similar` | `SearchService::similar`; only with event search | Events |
| `find_plates`, `list_speeds`, `list_faces`, `list_reviews` | the `zmnext_*` tables, through the filters of `/plates` and the others | Events |
| `disk_space` | `repo::storage`, and the disks themselves on a thread that may wait | System |

`recap` stays deterministic on purpose. The model summarises rows it was given;
it never gets to pick which rows exist. Time words ("last night") can go into
`when` as they are, and `service::search::understand` reads them. The result
states the window it covers, so the answer can say it.

Objects come from the search index when event search is on, and from the words in
notes and tags when it is off. The result says which.

### Write tools (not built, off by default)

Candidates: `set_monitor_function` (Monitor/Record/None), `trigger_alarm`,
`set_event_archived`, `tag_event`. They're listed so the gate gets designed
first.

A write tool is registered only when **all** of these hold:

1. `[assistant].write_tools = true` (config, default false);
2. the tool's own entry in `[assistant].enabled_write_tools`;
3. the caller has the tool's `Feature` at `Edit` **and** `System:Edit`.

Otherwise it's absent from the tool list sent to the model. If a model names it
anyway, the dispatcher returns the fixed refusal (zmNinjaNg's
`WITHHELD_TOOL_REFUSAL` idea).

## Chat endpoint (not built)

`POST /api/v3/chat/completion`, JWT, `Feature::Events` at View to reach it at
all. Individual tools check their own features.

Request:

```json
{
  "messages": [{"role": "user", "content": "Was anyone at the front door last night?"}],
  "stream": true,
  "max_tool_iterations": 5,
  "approvals": [{"tool_call_id": "call_abc", "approval_token": "..."}]
}
```

Loop (in `src/service/assistant/loop.rs`):

1. Truncate history (last 3 turns, 40 messages, 12 000 characters, as in
   zmNinjaNg) and prepend the system prompt, which states the current time and
   the caller's timezone, the monitors they can see (names only), and the
   grounding rules.
2. Call the model with the caller's allowed tools.
3. If it returns tool calls: run read tools concurrently (each with a timeout:
   `call` sets it); append `role: tool` messages carrying `json` only.
   Handle images as below. Go round again.
4. If a call is a write tool with no matching approval, stop the loop and emit
   `approval_required` (below). The client asks the user and re-POSTs the same
   `messages` plus `approvals`.
5. With no tool calls: run the grounding checks, retry once with a correction
   if they fail, otherwise fall back to the concatenated tool summaries. Emit
   the answer.
6. At the iteration cap, emit a fixed "stopped after N tool rounds" message with
   `finish_reason: "length"`.

The model client extends `service::search::provider` (already OpenAI-compatible
over `reqwest`) with tool calling and streaming. Config:

```toml
[assistant]
enabled = false
chat_url = "http://127.0.0.1:8080/v1/chat/completions"
model = ""
api_key = ""                 # optional; sent as Bearer
vision = "auto"              # auto | on | off
image_policy = "local_only"  # local_only | allow_remote | never
max_tool_iterations = 5
write_tools = false
enabled_write_tools = []
```

### Streaming format

`Content-Type: application/x-ndjson`, one JSON object per line. Same shapes as
Frigate where they overlap, so a client can target both:

```text
{"type":"messages","messages":[...]}                  full chain; first line and after each tool round
{"type":"tool_call","id":"call_1","name":"search_events","arguments":{...}}
{"type":"tool_result","id":"call_1","summary":"3 events on Front Door","images":["/api/v3/events/812/thumbnail"]}
{"type":"content","delta":"Yes, twice: "}
{"type":"reasoning","delta":"..."}                     only for models that stream reasoning
{"type":"approval_required","id":"call_2","name":"set_monitor_function","arguments":{...},"approval_token":"...","expires_at":"..."}
{"type":"error","error":"..."}
{"type":"done","finish_reason":"stop","tool_iterations":2}
```

`tool_result` gives the UI a summary and zm-api image URLs (which the client
fetches with its own token). It never carries tool JSON or image bytes.
`stream:false` returns one JSON body with `message`, `finish_reason`,
`tool_iterations`, `tool_calls` and `messages`.

### Approval gate

Stateless, so it survives a restart and needs no session table:

- `approval_token` = HMAC-SHA256 over `(uid, tool_call_id, tool name, canonical
  JSON of arguments, expiry)`, keyed with the JWT signing secret, 5-minute
  expiry.
- On the follow-up POST the server recomputes the HMAC over the tool call it
  finds in `messages`. If the client (or a prompt-injected model on replay)
  changed the arguments, the token doesn't match and the call is refused.
- Approval covers that single call. A second write in the same turn needs its
  own approval.
- Every executed write tool gets its own entry in the audit log, not one now and
  then as the read-only tools do.

## MCP server (built)

`src/handlers/mcp.rs` and `src/routes/mcp.rs`: `/mcp`, Streamable HTTP, `rmcp` 3.

- **Protocol:** 2026-07-28, which is stateless, and the earlier versions that
  begin with `initialize` (2025-03-26 to 2025-11-25). Most clients still use an
  earlier one. There are no sessions, so every request carries its token, and a
  restart of zm-api breaks no client.
- **Auth:** `Authorization: Bearer <zm-api access token>`, with revocation, and
  never a token in the URL. A browser's `Origin` must be in
  `server.allowed_origins`. There is no OAuth server.
- **The bridge:** access tokens last 10 minutes and most clients can only keep a
  fixed one. `scripts/zm-mcp-bridge.py` runs beside the client as a stdio server,
  logs in and renews the token.
- **Results:** one text block holding JSON, and a picture as `ImageContent` when
  it is allowed. No `structuredContent`: it is optional, and clients that pass
  both to the model would pay for every result twice.
- **Pictures:** `[mcp] send_pictures`, off by default. zm-api can't see where the
  client's model runs, so it treats every client as a cloud one. Pictures are at
  most 1024 px and re-encoded, which drops EXIF and GPS data.

Not built:

- **Resources:** `zm://monitors/{id}/snapshot` and `zm://events/{id}`, if hosts
  find them useful.
- **Writes over MCP:** MCP hosts show their own confirmation for tool calls, but
  zm-api can't verify that happened. So the server-side conditions still apply
  (config, per-tool enable, admin), and a switch of its own must also be on. The
  HMAC approval flow doesn't apply to MCP.
- **Several servers:** `get_event_picture`, the live picture and
  `describe_live_view` work only for what this server stores or captures. For the
  rest the tool says that there is no picture. REST sends the client on to the
  other server; a tool would have to fetch it.
- **OAuth:** Claude's own connectors and Home Assistant without a proxy need it.

## Images and cloud models (not built)

This is for the chat endpoint. This is where privacy is decided, so the rules are explicit:

1. **Tool messages carry text only.** An image a tool produced is held aside
   and, when allowed, attached to a following `user` message as an `image_url`
   data URI, as Frigate does. That's what OpenAI-compatible APIs accept.
2. **`vision`:** `off` never attaches images. `auto` attaches only when the
   model reports image input (llama.cpp and vLLM `/v1/models` metadata) or the
   config says `on`.
3. **`image_policy`**, checked against the host in `chat_url`:
   - `local_only` (default): attach only when `chat_url` resolves to loopback,
     RFC 1918, or link-local. For a remote model, use the zm-next VLM instead:
     `describe_live_view` returns the description as text, and `get_event` the
     event's stored description. The
     frame never leaves the site; the cloud model gets words.
   - `allow_remote`: attach for any host. The operator has opted in; the
     response carries a `"remote_images": true` flag so a UI can show it.
   - `never`: text only, everywhere.
4. **Before attaching:** downscale to at most 1024 px on the long side,
   re-encode JPEG (which drops EXIF/GPS), attach at most 4 images per turn, and
   log each attachment (event or monitor id, never the bytes).

## Grounding checks (not built)

Server-side, adapted from zmNinjaNg's `grounding.ts`:

- **Denies the data:** the answer says nothing was found while a tool this turn
  returned matches.
- **Echoes tool output:** the answer is raw tool JSON instead of prose.
- **Invented ids** (new): every event id in the answer must appear in some
  tool's `cited_event_ids` this turn. Unknown ids are removed from the answer
  and the removal is logged.

On failure: one corrective retry, then the fallback of joined tool summaries.

## What is left, in order

1. Chat loop, non-streaming first, against a scripted fake OpenAI server in
   tests (tool call, result, answer; iteration cap; grounding retry), then
   NDJSON streaming. The tools may need a one-line summary for the UI and a list
   of the event ids they gave, for the grounding checks.
2. Image policy and vision handling, with tests for each policy and host type.
3. Write tools and approval tokens, behind the config switches.

## Open questions

- Which local model the docs should name for tool calling. Qwen3 8B (Apache-2.0,
  Q4_K_M, about 7 GB of video memory with a 16k context) answered 26 of 27
  questions about made-up events as SQL did. For the other one it sent broken
  arguments until it ran out of turns. No other model has been tried.
- Rate limiting per user for `describe_live_view`, since each call costs a VLM
  inference. The 4 calls at a time are the only limit now.

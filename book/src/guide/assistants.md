# Assistants

Claude, an IDE or Home Assistant can ask about your cameras: "what happened last
night", "how many cars came by today", "is the garage camera working". zm-api
answers them at `/mcp`, in the
[Model Context Protocol](https://modelcontextprotocol.io) (MCP).

The assistant can only read. No tool changes a setting, moves a camera or
deletes an event.

## Before you turn it on

**Everything a tool returns goes to the assistant.** If the assistant runs in the
cloud, as Claude does, then the names of your cameras, the times of events,
number plates, the names of the people you enrolled and the descriptions of
events go there too. Connect a model on your own machine if they must stay at
home.

Pictures stay here unless you also set `send_pictures = true`.

## Turning it on

```toml
[mcp]
enabled = true
```

Or set `APP_MCP__ENABLED=true`. Restart zm-api. There is no new port: `/mcp` is on
the one zm-api already uses. If a reverse proxy only passes on `/api/`, add
`/mcp`:

```nginx
location = /mcp {
    proxy_pass http://127.0.0.1:8080;
    proxy_set_header Host            $host;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
}
```

Then make a ZoneMinder user for the assistant. Give it `View` on `Events` and
`Monitors`, and nothing else. It sees what this user sees: a monitor you hide
from the user looks to the assistant like one that doesn't exist.

Use HTTPS unless the assistant runs on the same machine. The user's password
goes over this connection.

## Connecting

zm-api has no page where an assistant could ask you to log in (OAuth), and its
access tokens last 10 minutes. So most assistants connect through
[`scripts/zm-mcp-bridge.py`](https://github.com/ZoneMinder/zm-api/blob/master/scripts/zm-mcp-bridge.py).
It logs in as the user, passes the questions on and renews the token. Copy it to
the machine the assistant runs on. It needs Python 3.8 or later and nothing
else.

| Setting | |
| --- | --- |
| `ZM_URL` | Where zm-api is, such as `https://zm.example.com` |
| `ZM_USER`, `ZM_PASSWORD` | The user you made for the assistant |
| `ZM_TIMEOUT` | Seconds to wait for an answer, 90 if you leave it out |

The assistant keeps the password in its own settings file, which is one more
reason to use a separate user.

### Claude Code

```bash
claude mcp add zoneminder \
  -e ZM_URL=https://zm.example.com -e ZM_USER=assistant -e ZM_PASSWORD=... \
  -- python3 /path/to/zm-mcp-bridge.py
```

`claude mcp list` then shows `zoneminder` as connected.

### Claude Desktop

Open Settings, Developer, Edit Config, and add this to
`claude_desktop_config.json`. Then restart Claude Desktop.

```json
{
  "mcpServers": {
    "zoneminder": {
      "command": "python3",
      "args": ["/path/to/zm-mcp-bridge.py"],
      "env": {
        "ZM_URL": "https://zm.example.com",
        "ZM_USER": "assistant",
        "ZM_PASSWORD": "..."
      }
    }
  }
}
```

### Home Assistant

Home Assistant's *Model Context Protocol* integration takes a URL and can't send
a password or token, so it needs a program in between that keeps the login.
[mcp-proxy](https://github.com/sparfenyuk/mcp-proxy) can run the bridge and give
it a URL:

```bash
export ZM_URL=https://zm.example.com ZM_USER=assistant ZM_PASSWORD=...
mcp-proxy --host 127.0.0.1 --port 8096 --pass-environment \
  -- python3 /path/to/zm-mcp-bridge.py
```

Add the integration with the URL `http://127.0.0.1:8096/mcp`, and choose
`zoneminder` in the settings of your conversation agent. Anyone who can reach
that port can ask about your cameras without a login, so run mcp-proxy where
Home Assistant runs and keep it on `127.0.0.1`.

### Your own client

Send an access token from [`/api/v3/auth/login`](authentication.md) as
`Authorization: Bearer ...` with every request to `/mcp`. The server speaks the
Streamable HTTP transport, protocol 2026-07-28 and the ones before it back to
2025-03-26, and keeps no sessions. A web page can connect only from an origin in
`server.allowed_origins`.

### What was tested

| Client | Tested |
| --- | --- |
| Claude Code 2.1.356 | Connects through the bridge, and directly with a token |
| Home Assistant 2026.12 development version (31 October) | Connects through mcp-proxy, lists the tools and runs one |
| MCP Inspector 2.21 | Lists the tools and runs one, directly with a token |
| The official Python SDK 1.30 and 2.4, and the Rust SDK 3.17 | Lists the tools and runs some, directly. The Python SDK also through the bridge |
| Claude Desktop | Not tested. It starts the bridge the same way Claude Code does |

## The tools

| Tool | For | Needs `View` on |
| --- | --- | --- |
| `list_monitors` | Which cameras there are, are connected, are recording | `Monitors` |
| `get_monitor` | One camera now, and its latest event | the monitor |
| `describe_live_view` | What a [zm-next](configuration.md#zm-next-workers) camera sees now, in words | `Stream` |
| `recap` | What happened in a period | `Events` |
| `count_events` | How many events, in all or by camera, day or hour | `Events` |
| `search_events` | Events by time, camera, object or words | `Events` |
| `get_event` | All about one event | `Events` |
| `get_event_picture` | The picture of an event | `Events` |
| `find_similar` | Events like this one | `Events` |
| `find_plates`, `list_speeds`, `list_faces`, `list_reviews` | [Plates, speeds, faces and reviews](analysis-results.md) | `Events` |
| `disk_space` | How full the disks are | `System` |

An assistant is offered only the tools its user may use and that can work on your
server. `find_similar` needs [event search](search.md), `describe_live_view`
needs zm-next, and `get_event_picture` needs `send_pictures`.

`disk_space` needs `System`, which also lets a user read the logs and settings
over the API. Leave it out unless you want the assistant to answer that question.

Without event search, an object such as "person" is found by the words in the
event's notes and tags. An event nothing was written about is missed, and the
result says so.

### How events are counted

- **An event is counted where it began.** One that runs over midnight is in the
  count of the first day. The result names an event that was already running when
  the time you asked about began.
- **A list also has the events that were already running**, as the list over the
  API does. Its total can therefore be higher than the count for the same time.
  An event that began more than two days earlier is not looked for, and a search
  by description goes by when an event began.
- **An event that is still being recorded** says `still_recording`. After a crash
  an event can stay open. It says `end_unknown`, because nobody can tell when it
  ended. An event counts as being recorded if it is the newest of its monitor,
  began in the last 24 hours, and the monitor is connected.
- **When the clocks go back**, an hour comes twice, and ZoneMinder does not note
  which one an event is from. A result about that time has the events of both and
  says so.

## Limits

- One call covers at most 31 days and returns at most 50 rows. A result that was
  cut off says so and still gives the total, which the database counted.
- A call stops after `call_timeout_seconds`, 10 by default. `describe_live_view`
  gets longer, because the model on the camera's pipeline needs it. The database
  stops the call's query too.
- `recap` leaves out the parts there is no time for, and says which. With a
  million events in the period that is usually the count by object.
- One user can run 4 calls at a time, and all users together 16. Each has a
  database connection of its own while it runs.

## Text you didn't write

A plate, a sign in front of a camera, a visitor's T-shirt: words in the picture
can end up in what a vision model writes, and someone could put instructions to
your assistant there. Tools return such text as data, in fields of their own, and
tell the assistant not to follow it. That lowers the risk and doesn't remove it.
Keep the assistant's user on `View`, and be careful with an assistant that can
also act, such as one that opens doors through Home Assistant.

## Who asked what

The log has a line for each call with the user, the tool, the outcome and the
time it took. It leaves out what was asked for, since that can be a name or a
plate.

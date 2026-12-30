# Audit log

zm-api records who did what, when, from which address, and how it ended. For a
change, it also records which fields changed, with their old and new values.

It is on by default and keeps entries for a year:

```toml
[audit_log]
enabled = true
record_viewing = false
retention_days = 365
```

This has nothing to do with `[maintenance.audit]`, which replaces `zmaudit.pl`
and tidies events.

## What is recorded

- Signing in, failing to sign in, signing out and changing a password
- Every request that adds, changes or deletes something: users and their
  permissions, monitors, zones, groups, storage, servers, settings, filters and
  the rest
- Starting, stopping and restarting daemons, and applying a run state. This
  includes commands that arrive on `zmdc.sock`, as from `zmdc.pl` and the
  classic web interface in takeover mode
- PTZ moves and presets. The stop that ends a move is left out
- Deleting, archiving, exporting and redacting events, and downloading their video
- Making a link that opens a camera or a recording without an account
- Tools an [assistant](assistants.md) used for a user, without what it asked. The
  same tool adds at most one entry every ten minutes
- Events that [recording retention](retention.md) deleted, as one entry for each
  storage and pass

Refused and failed attempts are recorded too.

Watching is not recorded, because every viewer adds entries. Set
`record_viewing = true` to record it. A player makes many requests, so one
person watching one camera or event adds at most one entry every ten minutes.
Downloads are counted the same way, because a browser can fetch one file in
parts.

These are not recorded:

- Requests that only read, apart from exports and downloads
- Refreshing a session, and asking for a media token
- Requests with no valid token, and requests over the rate limit. Anyone who can
  reach the port could fill the table with those
- What classic ZoneMinder does itself. Its own audit entries are in its log. Read
  them at `GET /api/v3/logs?level=-5`

## Reading it

Both endpoints need `System` at `Edit`.

`GET /api/v3/audit` returns a page, newest first:

```bash
curl -H "Authorization: Bearer $TOKEN" \
  "localhost:8080/api/v3/audit?object_kind=monitor&object_id=4&start_time=2026-12-01T00:00:00Z"
```

`GET /api/v3/audit/export` takes the same filters and downloads every match as
CSV. The download is recorded.

| Filter | Keeps entries |
| --- | --- |
| `user_id` | by this user |
| `user` | under this exact name |
| `action` | with this action (`monitor.update`), or all that start with it (`monitor`) |
| `object_kind`, `object_id` | about this kind of object, or about one of them |
| `result` | with this result |
| `client_ip` | from this address |
| `server_id` | written by this server |
| `start_time`, `end_time` | in this period (RFC 3339) |

The list also takes `page`, `page_size` (50, at most 1000) and `sort` (`desc` or
`asc`).

## An entry

```json
{
  "id": 214,
  "time": "2026-12-30T06:12:48Z",
  "actor": "user",
  "user_id": 3,
  "user_name": "sam",
  "credential": "session",
  "client_ip": "192.168.1.50",
  "action": "monitor.update",
  "object_kind": "monitor",
  "object_id": "4",
  "object_name": "Driveway",
  "result": "success",
  "status": 200,
  "changes": [
    { "field": "recording", "old": "OnMotion", "new": "Always", "masked": false },
    { "field": "path", "old": "rtsp://***@192.168.1.20:554/***", "new": "rtsp://***@192.168.1.21:554/***", "masked": true },
    { "field": "pass", "old": null, "new": null, "masked": true }
  ],
  "details": {},
  "server_id": 1
}
```

- `actor` is `user`, `service` (a part of zm-api, or a program on the server) or
  `unknown`.
- `user_name` and `object_name` are the names at the time. Renaming or deleting
  the user or the object later doesn't change them.
- `credential` says what the user showed: `password` for a sign-in, `session`,
  `media_token`, or `link` for a shared link. An entry for a link names the user
  who made it.
- `result` is `success`, `denied` (not allowed), `failed`, `partial` (some of the
  servers did it) or `unknown` (the client left before the answer).
- `changes` is empty for a request that changed nothing or didn't succeed.
- `details` holds what else is known, such as the event ids of an export or the
  direction of a PTZ move.

## What is left out

Only fields zm-api knows to be harmless are stored with their values. Any other
field is stored by name, with `masked` set to `true`. Passwords, tokens, keys,
email addresses, commands and free text notes are all left out this way.

An address keeps its scheme, host and port: `rtsp://***@192.168.1.20:554/***`.
The login and the path are always left out, because cameras take passwords in
both. An address that can't be split with certainty is left out whole.

A failed sign-in stores the name that was typed only if there is such a user.
People sometimes type their password in the name box. When there is no such
user, the entry has `"no_such_user": true` in `details`.

## The client's address

Behind a proxy, zm-api takes the client's address from `X-Forwarded-For` or
`X-Real-IP`, but only when the proxy is listed in
`server.middleware.trusted_proxies` and `trust_proxy_headers` is `true`. The
packaged configuration trusts a proxy on the same host. If your proxy runs
elsewhere, add its address, or every entry shows the proxy.

## Keeping and removing entries

Entries older than `retention_days` go once a day. `0` keeps them for ever. The
removal adds an entry of its own, `audit_log.expire`, with the number removed.

No endpoint changes or removes an entry. Someone with access to the database
still can, so for stronger evidence export the log on a schedule and keep it on
another machine.

## If an entry can't be stored

A request never waits for its entry, and never fails because of it. Entries wait
in memory and are written in batches. If the database is away, zm-api tries
again for about a minute. When it has to give up on an entry, it logs an error
with the text `audit entry lost`:

```bash
journalctl -u zm-api | grep "audit entry lost"
```

The line says who, when, what and which fields, without their values. A crash or
a loss of power can still take the entries of the last moment with it.

For a change, zm-api reads the row before and after the request. Each read gets
half a second. If one takes longer, the entry is stored without `changes` and
has `"changes_unknown": true` in `details`. If two people change one object at
the same moment, both entries can show the changes of both.

## Several servers

All servers write to the same table, and `server_id` says which one did. When one
server relays a request, only the server that carried it out writes the entry. It
sees the relaying server's address, so on every server set
`trust_proxy_headers = true` and list the other servers in `trusted_proxies`.

Run the same zm-api version on every server. An older one doesn't write entries.

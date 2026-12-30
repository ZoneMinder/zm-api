# Authentication

zm-api uses bearer JWTs. **No cookies are involved anywhere.**

## Getting tokens

```http
POST /api/v3/auth/login
Content-Type: application/json

{ "username": "admin", "password": "…" }
```

```json
{
  "token_type": "Bearer",
  "access_token": "eyJ…",
  "refresh_token": "eyJ…",
  "expire_in": 600
}
```

Send the access token on every other request:

```
Authorization: Bearer eyJ…
```

## Lifetimes and refresh

Access tokens last **10 minutes**, refresh tokens **1 hour**. They are signed
with *separate* RSA key pairs, deliberately — a leaked access key cannot mint
refresh tokens. Tokens also carry a `typ` claim, so a refresh token cannot be
presented as an access token or vice versa.

```http
POST /api/v3/auth/refresh
Content-Type: application/json

{ "token": "<refresh_token>" }
```

Each refresh returns a new pair, so a client that keeps refreshing stays signed
in, for up to **30 days** after the login. After that a refresh gets a 401 and
the user signs in again. `server.session_max_days` changes the limit, and `0`
removes it.

## The default password

ZoneMinder is installed with the login `admin` / `admin`. Until that password is
changed, zm-api accepts it only from the server itself and answers 403 to anyone
else. `server.allow_stock_password = true` turns the check off.

zm-api tells a proxied request from a local one by the headers proxies add.
Apache adds `X-Forwarded-For` by itself. nginx doesn't, so if nginx runs on the
same host, set it:

```nginx
proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
```

## Knowing when a token expires

Don't decode the JWT client-side. `GET /api/v3/me` returns the user plus
`issued_at`, `expires_at`, and `token_type`:

```json
{
  "user": { "username": "operator", "system": "None", "monitors": "Edit", … },
  "token_type": "access",
  "issued_at": 1755820000,
  "expires_at": 1755820600
}
```

## Logging out

```http
GET /api/v3/auth/logout
Authorization: Bearer <access_token>
```

This is a real server-side revocation, not a client-side token discard: it
raises the user's `TokenMinExpiry` floor, so **every** outstanding token for
that account stops working immediately, including ones issued to other devices.

Disabling or deleting an account, or clearing its `APIEnabled`, does the same.
When the change is made in ZoneMinder or straight in the database, zm-api picks
it up within 10 seconds.

## Media URLs

`<img>` and `<video>` elements, and players such as FFmpeg, VLC and Home
Assistant, cannot set headers, so media routes accept a credential in the URL
too. There are three kinds.

**Media token, for a web page.** One short-lived token covers every image, video
and live stream on a page. Mint it with a header token and add it to each media
URL as `st=`:

```
POST /api/v3/auth/media-token     {}
# {"token":"1.u.3.…","expires_at":1760000900}

<img src="/api/v3/events/42/thumbnail?st=1.u.3.…">
```

It lasts 15 minutes by default (`ttl_seconds`, 60 to 3600), so mint another
before `expires_at`. It works on `<img>`, `<video>` and `<audio>` URLs,
`EventSource`, the WebRTC WebSocket and downloads of generated videos and redacted copies. It can
only read, and JSON routes such as `/monitors` refuse it. Every request is
checked against what the user may see at that moment, and logging out ends it.

A `<video>` keeps asking for more of the file as it plays, so a recording
longer than the token needs a signed link instead. Event exports are a `POST`,
so they still need the header.

**Signed links, for one camera or recording.** A signed link opens one monitor's live media or
one event's recording, read-only, and nothing else. Mint one with a header
token:

```
POST /api/v3/live/{monitor_id}/hls/link     {"ttl_seconds": 2592000}
POST /api/v3/events/{id}/stream/link        {}
```

The response's `playlist_url` is ready for a player. The playlist then signs
every URI it lists with a signature that lasts minutes, renewed each time a
live playlist is refetched, so a segment URL that leaks into a log is soon
useless. Links last 30 days by default, up to 365. See
[Live streaming](streaming.md#players-that-cannot-send-a-header).

Nothing is stored for a link, so a single link cannot be revoked on its own.
Every link a user minted stops working when that user is logged out
everywhere, changes password or is disabled. Give each integration its own
user, with `Stream: View` (or `Events: View`) on the monitors it needs, so
revoking one integration leaves the others alone.

**The access token (`?token=<JWT>`).** Still accepted on media routes for
existing clients, on `GET` and `HEAD` requests only. It is the full access token, able to do anything the user
can, and it puts that in a URL where it can land in proxy logs and browser
history. Prefer the header wherever the client controls the request, and a
media token or signed link where it doesn't. A playlist fetched this way lists signed URIs,
not the token.

Responses to signed requests are sent `Cache-Control: private` and
`Referrer-Policy: no-referrer`.

## Rate limiting

The authentication endpoints have their own limiter, on by default at roughly
one request per two seconds with a burst of 10. A login retry loop will start
getting 429s. The `prod` profile additionally enables a global per-IP limiter
that is off in `base.toml`, so a client that fans out many parallel requests on
page load can behave differently in production than in development.

Behind a reverse proxy, set `APP_SERVER__MIDDLEWARE__TRUST_PROXY_HEADERS=true`
or every client shares the proxy's single bucket. Leave it `false` anywhere
zm-api is reachable directly — the headers are attacker-controlled there.

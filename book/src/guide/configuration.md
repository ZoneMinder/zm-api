# Configuration

Sources apply in order, each overriding the previous:

1. **ZoneMinder's `/etc/zm/zm.conf`** and `/etc/zm/conf.d/*.conf` — database
   settings only. This is what lets a packaged install work against an existing
   ZoneMinder without being told anything.
2. **`/etc/zm-api/base.toml`** — the packaged defaults layer. Replaced on
   upgrade; don't edit it.
3. **`/etc/zm-api/prod.toml`** — your configuration.
4. **`APP_*` environment variables**, from `/etc/zm-api/zm-api.env`.

The environment file wins over everything. That makes it the right place for
host-specific settings, and a trap: a stale value there silently overrides a
corrected default shipped in a later package upgrade.

## Naming

`APP_`, then the TOML path in upper case with `__` between levels:

| TOML | Environment |
| --- | --- |
| `db.host` | `APP_DB__HOST` |
| `server.allowed_origins` | `APP_SERVER__ALLOWED_ORIGINS` |
| `server.middleware.body_limit_bytes` | `APP_SERVER__MIDDLEWARE__BODY_LIMIT_BYTES` |

List values are indexed: `APP_SERVER__ACME__DOMAINS__0=api.example.com`.

Restart the service after editing.

## The settings you are most likely to need

| Variable | Notes |
| --- | --- |
| `APP_SERVER__ALLOWED_ORIGINS` | CORS. Required for a cross-origin dashboard — see [Serving a dashboard](dashboard.md) |
| `APP_DB__HOST` etc. | Only if the database isn't where `zm.conf` says |
| `APP_DAEMON__ENABLED` | `false` = passive (install default), `true` = zm-api supervises the daemons. Prefer `zm-api-takeover` over setting this by hand |
| `APP_SERVER__PORT` | Default 8080 |
| `APP_SERVER__SESSION_MAX_DAYS` | Default 30. Days after a login that its tokens can be refreshed |
| `APP_SERVER__ALLOW_STOCK_PASSWORD` | Default `false`: `admin` / `admin` works only from the server itself. See [Authentication](authentication.md#the-default-password) |
| `APP_AUDIT_LOG__RETENTION_DAYS` | Default 365. Days that audit entries are kept. See [Audit log](audit-log.md) |
| `RUST_LOG` | `info`, or per-module: `info,zm-api::streaming=debug` |
| `APP_SERVER__MIDDLEWARE__TRUST_PROXY_HEADERS` | `true` only behind a trusted proxy |

`man 5 zm-api.env` documents every variable.

## Daemon control

The `[daemon]` table configures the supervisor that replaces `zmdc.pl` and
`zmwatch.pl`. The whole table is inert while `enabled = false` — in passive mode
no manager is constructed, so none of these values are read. See
[Passive and takeover mode](takeover.md).

| Key | Default | Notes |
| --- | --- | --- |
| `enabled` | `false` | Passive vs. takeover. Prefer `zm-api-takeover` over setting it by hand |
| `socket_path` | `ZM_PATH_SOCKS` from `zm.conf`, else `/run/zm` | Directory holding the legacy IPC socket |
| `socket_name` | `zmdc.sock` | Speaks the `zmdc.pl` wire protocol |
| `enable_socket_ipc` | `true` | Bind that socket at all |
| `enable_rest_api` | `true` | Expose `/api/v3/daemons*` and `/api/v3/system/*` |
| `bin_path` | `ZM_PATH_BIN` from `zm.conf`, else `/usr/bin` | Where `zmc` and `zma` live |
| `script_path` | `/usr/bin` | Where the Perl daemons live |
| `min_backoff_seconds` | `5` | First restart delay after a crash |
| `max_backoff_seconds` | `900` | Backoff ceiling, and the stability threshold |
| `shutdown_timeout_seconds` | `30` | SIGTERM, then SIGKILL after this |
| `stats_update_interval_seconds` | `60` | How often process stats are written to the database |

`socket_path` and `bin_path` follow `zm.conf` while they are left at `/run/zm`
and `/usr/bin`, because that is where ZoneMinder's own daemons read them from
and the Red Hat family keeps its sockets in `/var/lib/zoneminder/sock`. The
same goes for `streaming.zoneminder.socks_path`. Any other value you set is
kept.

`bin_path` and `script_path` are hints, not requirements. If the command is not
found where you point, the standard per-distribution locations are searched:
`/usr/bin`, `/usr/share/zoneminder/scripts` (Fedora, openSUSE, RHEL) and
`/usr/local/bin` for Perl scripts; `/usr/bin` and `/usr/local/bin` for `zmc` and
`zma`. Set them only when ZoneMinder is installed somewhere unusual.

Restart backoff is `min_backoff_seconds × 2^attempt`, capped at
`max_backoff_seconds` — the first retry waits 10s, then 20s, 40s, up to 15
minutes by default. A daemon
that stays up longer than the cap is considered stable and its counter resets,
which is what stops a camera that was briefly unreachable from being stuck at a
15-minute retry forever.

### Watchdog

Three further keys have no entry in `base.toml` and exist only as built-in
defaults, so you will not find them by reading the shipped config. Add them to
your own TOML to change them:

| Key | Default | Notes |
| --- | --- | --- |
| `enable_watchdog` | `true` | Health-check loop; this is the part that replaces `zmwatch.pl` |
| `watch_check_interval_seconds` | `10` | Matches ZoneMinder's `ZM_WATCH_CHECK_INTERVAL` |
| `watch_max_delay_seconds` | `30` | Seconds without activity before a restart of `zmc` or `zm-core`. For `zmc` that is the capture heartbeat in its shared memory (read from `ZM_PATH_MAP`, as `zmwatch.pl` does), for `zm-core` unchanged CPU time. Other daemons sleep between jobs, so only an exit restarts them. ZoneMinder's `ZM_WATCH_MAX_DELAY` default is 45 |

Separately from the watchdog, a reconciliation loop runs every 60 seconds (after
a 45-second startup delay) and brings running daemons back in line with the
`Monitors` table. Neither interval is configurable.

### Maintenance jobs

The `[maintenance.*]` tables are a different thing: native replacements for
ZoneMinder's Perl *maintenance* daemons, which run inside zm-api rather than as
supervised processes, and are independently switchable from `[daemon]`. They are
documented in [Replacing the Perl maintenance daemons](maintenance.md).

### zm-next workers

A monitor switched to zm-next (`POST /api/v3/monitors/{id}/zmnext`) captures
through a zm-next worker (`zm-core`) instead of `zmc`. The switch is kept in
zm-api's own `zmnext_monitor` table, so ZoneMinder's schema needs no change. zm-api doesn't assume zm-next is installed:

| Key | Default | What it does |
| --- | --- | --- |
| `zmnext.enabled` | `"auto"` | `"auto"` turns zm-next on when the worker binary is installed; `true` or `false` overrides that |
| `zmnext.worker.binary` | `zm-core` | The worker executable: an absolute path, or a name looked up like the other daemons. Its directory must contain the `plugins/` it loads |
| `zmnext.pipeline.model_path` | `/var/lib/zm-api/models/yolo26n.onnx` | The object detection model used where a monitor's pipeline names none |
| `zmnext.pipeline.models_dir` | the directory `model_path` is in | Where the models a pipeline may name have to be. A registered model outside it isn't loaded |
| `zmnext.share_inference.enabled` | `"auto"` | Whether workers share one detection model, held by `zm-infer`, instead of each loading its own. `"auto"` does so when `zm-infer` is installed and zm-api can open the NVIDIA GPU, and gives a worker its own model if `zm-infer` fails it for two minutes. With `true` there is no such fallback |
| `zmnext.share_inference.gpu_id` | `0` | The GPU `zm-infer` runs on |
| `zmnext.ingest.idle_finalize_seconds` | `60` | How long after its last detection an event with no recording is closed; `0` leaves it open |
| `zmnext.results.retention_days` | `30` | Days to keep number plates, faces and vehicle speeds, and descriptions that belong to no event; `0` keeps them as long as their event. See [Plates, speeds, faces and reviews](analysis-results.md) |
| `zmnext.results.review_retention_days` | `0` | Days to keep the descriptions and reviews of an event; `0` keeps them as long as the event |

A monitor's stored pipeline names its models and never gives a path:
`"model_path": {"$model": "yolo-pose"}`. The name is one registered under
`/api/v3/ai/models`, which takes System permission to change. It has to be
enabled, and its file has to be an `.onnx` file inside `zmnext.pipeline.models_dir`
(symbolic links are followed first). Both are checked when the pipeline is saved
and each time the worker starts.

To change the detector of one monitor, send only the settings that differ to
`PUT /api/v3/monitors/{id}/detection`, such as `{"conf_threshold": 0.5}`.
Everything else keeps following the table above and the monitor's analysis FPS
limit. `GET` on the same path shows what was set, what the detector runs with, and
what it would have without. `GET /api/v3/zmnext/models` lists the models that can be
named there. A monitor with a stored pipeline doesn't use these settings: its
pipeline has its own.

A worker follows the monitor's own settings: `Recording` and `Analysing` decide
what is recorded and whether anything is detected, and zone changes reach a
running worker within a few seconds. Events are written with nobody watching,
which needs `streaming.enabled` on.

zm-api supervises workers the way it supervises `zmc`, and the way zmdc.pl
supervises `zma`: they are its children, receive their pipeline on stdin (so
camera credentials never touch disk), and stop when zm-api stops. Switching a
monitor to zm-next is refused when the worker binary isn't there.

A worker that exits within 10 seconds with the same startup error three times
in a row (a bad command line, a pipeline that won't load) isn't restarted
again; `GET /api/v3/monitors/{id}/zmnext` shows why, and starting the monitor
again clears it.

## Profiles

`APP_PROFILE` selects which TOML loads alongside `base.toml`: `dev`, `test`,
`test-db`, or `prod`. Packaged installs use `prod`.

`prod` differs from the defaults in ways worth knowing: it enables the global
per-IP rate limiter (off in `base.toml`) and trusts proxy headers.

## Secrets

JWT signing keys are generated per install into `/var/lib/zm-api/keys` and are
never packaged. To regenerate:

```bash
sudo /usr/share/zm-api/setup-instance.sh   # idempotent; won't overwrite
```

Existing tokens stop working if you delete the old keys first.

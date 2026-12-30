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
| `zmnext.pipeline.model_path` | chosen at startup, see [Detection models](#detection-models) | The object detection model used where a monitor's pipeline names none |
| `zmnext.pipeline.models_dir` | the directory `model_path` is in, else `/var/lib/zm-api/models` | Where the models a pipeline may name have to be. A registered model outside it isn't loaded |
| `zmnext.pipeline.detect_hw` | `"auto"` | What detects: `"cuda"`, `"vaapi"`, `"vulkan"`, `"openvino"`, `"metal"` or `"cpu"`. `"auto"` takes a GPU zm-next can use, else the processor |
| `zmnext.pipeline.detect_conf_threshold` | what suits the model | How sure the model at `model_path` must be, 0 to 1 |
| `zmnext.pipeline.detect_input_size` | `640` | Side of the picture a model gets, if its file doesn't fix one |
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
and each time the worker starts. The detectors in the table below can also be
named by file, such as `yolox_s.onnx`, without registering them. To keep one from
being used, register it and switch it off.

To change the detector of one monitor, send only the settings that differ to
`PUT /api/v3/monitors/{id}/detection`, such as `{"conf_threshold": 0.5}`.
Everything else keeps following the table above and the monitor's analysis FPS
limit. `GET` on the same path shows what was set, what the detector runs with, and
what it would have without. `GET /api/v3/zmnext/models` lists the models that can be
named there. A monitor with a stored pipeline doesn't use these settings: its
pipeline has its own.

One wrong find opens no event. The detector must find something in 3 pictures, and it
must move, before it raises an alarm or starts a recording. A person who only stands
there counts after 3 seconds. Recordings begin 5 seconds before the alarm, and live
view shows a box at once. Set `confirm_looks` to ask for more pictures, or to 1 to let
everything count at once. It needs a zm-next whose detectors
have it: `applies` in the answer of the `GET` lists it then. The default of 3 is also
used for the cameras you had before the upgrade.

#### Detection models

zm-next comes without models. Its source has a script that downloads the first
six of these. The folder is `zmnext.pipeline.models_dir`.

```bash
tools/fetch_detectors.sh /var/lib/zm-api/models yolox_s
```

| File | Licence | Picture | Confidence |
| --- | --- | --- | --- |
| `d_fine_s.onnx`, `d_fine_n.onnx` | Apache-2.0 | 640 | 0.5 |
| `rf_detr_small.onnx`, `rf_detr_nano.onnx` | Apache-2.0 | 512, 384 | 0.4 |
| `yolox_s.onnx` | Apache-2.0 | 640 | 0.25 |
| `yolox_tiny.onnx` | Apache-2.0 | 416 | 0.5 |
| `yolo26n.onnx` | AGPL-3.0 | any, 640 by default | 0.35 |

With no `model_path` set, zm-api picks one when it starts:

- On a GPU it takes D-FINE S, then YOLOX S, D-FINE N and YOLO26.
- On a processor it takes YOLOX S, then D-FINE N, D-FINE S and YOLO26.
- Once a monitor on any of your servers has used zm-next, the model stays as it
  is, also when a better one is installed later. Installs from before zm-api chose
  keep YOLO26, and so does a server you add to them if it has that file. Each
  server keeps its choice in `zmnext.pipeline.dir`, in `default-detector`, with the
  server's number behind it if it has one. Set `model_path` to use another model.
- An older zm-next reads only YOLO26, so there it is always `yolo26n.onnx`.

`GET /api/v3/zmnext/models` gives the default, the licence of each model where it
is known, and the settings each one brings. When the default isn't installed, it
gives the command that fetches one. So does the log at startup.

zm-api tells what a model is from the file, not the name, and gives the detector
the picture size and confidence that suit it. A confidence set for the monitor or
in its pipeline wins.

#### Detection without a GPU

When zm-api starts, it asks zm-next which hardware it was built for and looks
for that hardware. Where there is none, or with `detect_hw` set to `"cpu"`, the
detector runs on the processor. The log says so. Nothing has to be set. zm-api
looks for the hardware again each time a camera's worker starts.

- An older zm-next can't say what it was built for. If you built it for an Intel or
  AMD GPU, set `detect_hw` to `"vaapi"`, `"vulkan"` or `"openvino"`.
- A GPU that is there and can't be used, for example because its driver lacks
  something, is found out when the worker starts. The processor then takes over for
  that camera until zm-api restarts. The log says why, and so does `problems` in
  `GET /api/v3/monitors/{id}/zmnext`.

The detector on the processor:

- The detector rests while nothing moves in the picture. While something moves,
  it takes the newest picture each time it is ready. It uses one processor core
  at most.
- One 1080p camera at 25 pictures a second took about 10% of a core while nothing
  moved and 115% while something did, on a Ryzen 7 9700X with YOLOX S. It looked
  at about 10 pictures a second.
- Plan for one core for each camera on which something moves at the same time. With
  fewer, the detector looks at fewer pictures, and ordinary recordings lose
  nothing. For monitors with privacy zones, see below.
- If the monitor has a second stream, the detector uses that one. It saves most
  of the cost of decoding.
- Detection zones, the analysis FPS limit and `still_after` work when zm-next's
  `detect_onnx` has them, from version 1.2.0 of that plugin. With an older one the
  whole picture counts, and so does a parked car whenever something else moves. The
  log names what is left out.
- Movement alone starts no recording and no alarm. To record on movement without a
  detection, leave `"detection"` and `"tracked_detection"` out of
  `zmnext.pipeline.trigger_types`.
- With a zm-next built for OpenVINO, `detect_hw = "openvino"` looks at about a
  fifth more pictures on the same core. Before version 1.2.0 of `detect_onnx` it
  can't be limited to one: on the same machine, it took up to 6 cores for one
  camera.

A stored pipeline that uses `decode_detect` finds nothing on such a server. Delete
it, and the one zm-api makes there is a good start for a new one.

#### Privacy zones

Monitors with privacy zones use the same stages below the mask, on a GPU where
there is one, so what is said above about zones and limits goes for them too.

- The recording is encoded again at the monitor's size, which takes about half a
  core more for 1080p. Set the monitor's width and height: without them it is
  recorded at 1920x1080. When the processor can't keep up, these recordings lose
  pictures: eight such cameras with something moving on each lost a third of them
  on four cores. A zm-next with version 1.2.0 of `detect_onnx` lets the recording go
  first, and then they lose next to none. That doesn't work under a processor quota
  such as `docker run --cpus 4`. Use `--cpuset-cpus` to limit a container.
- A zone in pixels, from ZoneMinder before 1.37, can't be placed without the width
  and height. Nothing is recorded, detected or shown live until they are set. The
  log and `problems` in `GET /api/v3/monitors/{id}/zmnext` say so.
- The live view is the same encoded H.264 video, also when the camera sends H.265
  and when the monitor records nothing. So a camera that only shows live video
  needs that processor time too, for as long as it runs.
- The recording has sound when the monitor's `record_audio` is on. ZoneMinder has
  that off for a new monitor. It needs a zm-next whose `encode_ffmpeg` has
  `output_audio`. A camera that records without sound has none in the live view
  either. One that only shows live video always has its sound.
- Add, move or remove a privacy zone while the camera runs, and the live view
  follows after about 4 seconds, HLS after about 6. The picture stops for some 3 of
  those. When a camera sends H.265, viewers are disconnected at the first zone and
  connect again.
- A stored pipeline gets the monitor's privacy zones for its recording, its live
  view and its stages that keep or send pictures. A `privacy_mask` stage of its own
  keeps its areas, and with a privacy zone the recording and the live view hide those
  too. They don't hide what such a stage finds by itself, such as people.
- zm-next records a turned monitor as the camera sends it, not turned. zm-api puts
  the zones in the right place for that.

#### Sound models

A CED sound model gets 2 seconds of sound every second unless the pipeline says
otherwise. It names 527 sounds, so it always hears something, and each sound
starts a recording. Add a `sound` rule to `analytics_rules` with the names that
should. From then on only the rules start one, all the rules in that pipeline, and
the other sounds don't. Such a rule needs a tracked object near in time to the
sound, and a zm-next that has it. To record on every sound all the same, set
`zmnext.pipeline.trigger_types` yourself. To record only what the rules name, and
not each detection, set it to `["analytics"]`. Detections then still make events,
but with no video.

#### Event descriptions and review

zm-next can have a vision model write a sentence about what is in the picture when
something is found, and look again at each object it follows and rate it. Both are
off until you switch them on for a monitor. Neither needs a pipeline of your own.

First say who looks at the pictures. That is one setting for the whole
installation and needs the System permission:

```sh
curl -X PUT "$API/api/v3/zmnext/vision" -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"provider": "local", "model": "qwen3-vl", "server_url": "http://192.168.1.20:8080/v1"}'
```

`GET /api/v3/zmnext/vision` lists the providers and says for each whether it needs
a key or an address. `local` and `custom` are servers of your own that speak the
OpenAI chat format, such as llama.cpp, vLLM and Ollama. The others are companies,
which get your cameras' pictures and charge for them. `pictures_leave_network` says
whether the pictures go outside: always to a company, and otherwise by the address.
This machine and private addresses stay inside. A name that can't be looked up
counts as outside.

A change or a removal reaches every camera that uses the setting within seconds, on
every server that shares the database, so look at `cameras_on` before you choose a
company. It says how many there are.
`cameras_on_hidden` counts the ones you may not see.

`POST /api/v3/zmnext/vision/test` sends a picture that zm-api draws, never one from
a camera, and returns what the model says about it or what went wrong. It doesn't
use a proxy.

Then switch it on for a monitor:

```sh
curl -X PUT "$API/api/v3/monitors/3/vision" -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"describe_events": true, "review_events": false}'
```

- The key is stored encrypted and never returned. It stays while the provider and
  the address stay the same. Give it again when you change either, or send
  `"api_key": null` to remove it.
- Servers that share a database share this setting. They need the same
  `[zmnext.secrets].key_file`, or only the server that saved the key can read it.
- The server that takes a change tells the others, which needs `[cluster]` as in
  [Multi-server installs](multi-server.md). `servers` in the answer says how each
  took it. `problems` names a server whose cameras go on with the old setting
  because it couldn't be told. Its zm-api looks for a new setting every minute, and
  a camera's worker also takes it when it next starts. To be sure that no picture
  goes to the old address meanwhile, stop that server's cameras or take the key back
  at the company.
- Both start on what the detector finds, so the monitor's `Analysing` has to be on.
  A monitor gets a description when something appears, and then at most every 30
  seconds while the detector reports something.
- The model gets the picture the detector gets, below the privacy zones. A monitor
  whose privacy zones can't be placed sends nothing.
- Where the graphics card detects, the pictures are decoded once more on the
  processor. A description takes them from the monitor's second stream if there is
  one. A review needs the main stream, and then the detector uses that too.
- A monitor with a stored pipeline runs that, with the stages it has. Its switches
  do nothing, and `in_use` is false.
- When something is missing, the camera is recorded all the same. `problems` in
  `GET /api/v3/monitors/{id}/vision` and in `GET /api/v3/monitors/{id}/zmnext` says
  what. `problem_details` in the second says of each problem whether it stops the
  recording.

#### Vision providers in a stored pipeline

`describe_vlm` and `llm_event_review` can send pictures to a company, by
`provider`. The `api_key` is stored encrypted and never returned. A stored key is
kept only while the provider and address stay the same. Give it again when you
change either. With an older zm-next that can't reach the provider, zm-api leaves
the stage out and says so in the log, unless it is an event review with a
`server_url` of its own.

An older zm-next sent event reviews without a `server_url` to
`http://localhost:8080`, whatever the `provider` was called. At its first start
this version writes that address into such pipelines, so that nothing goes to a
company nobody chose. Remove it to use the provider's own address.

#### Running monitors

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

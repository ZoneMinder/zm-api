# zm-next Worker Integration

> **Status (2026-12-05):** Done. Tasks 1-5 landed in zm-api, and both
> cross-repo items are closed: zm-next's `store` plugin runs the
> `recording_opening` / `assign_recording` handshake, and the per-monitor
> switch moved from a planned `Monitors.UseZmNext` column to zm-api's own
> `zmnext_monitor` table.

Status as of this branch: zm-api can drive and ingest the per-monitor `zm-next`
worker (`zm-core`) over the existing stream-socket protocol. The feature is
**off by default** and reversible per camera.

## What landed

| Task | Area | Where |
|------|------|-------|
| 1 | EVENT (0x06) + `Monitor` stream parsing | `src/streaming/source/protocol.rs`, `stream_socket.rs` |
| 1 | Router → ingest sink | `src/streaming/source/router.rs` (`MonitorEventEnvelope`, `set_event_sink`) |
| 5 | EVENT → Events/Frames ingest | `src/service/zmnext/{detail,ingest}.rs` |
| 2 | Daemon spawns/supervises the worker | `src/daemon/manager.rs` |
| 3 | Pipeline JSON generator | `src/service/zmnext/pipeline.rs` |
| 4 | Per-monitor switch (`zmnext_monitor` table) | `src/repo/zmnext_monitor.rs` |
| — | Alarm state, force and cancel | `src/service/zmnext/alarm.rs`, `src/streaming/source/worker_status.rs` |
| — | `Monitor_Status` rows | `src/service/zmnext/status_row.rs` |
| — | Config + wiring | `src/configure/zmnext.rs`, `src/server/state.rs` |

## Configuration

All under a new `[zmnext]` section; absent ⇒ disabled ⇒ zero behaviour change.

```toml
[zmnext]
enabled = true                       # master switch

[zmnext.worker]
binary = "zm-core"                   # resolved under daemon.bin_path

[zmnext.pipeline]
dir = "/var/lib/zm-api/pipelines"    # generated monitor_{id}.json files
# model_path = "/var/lib/zm-api/models/d_fine_s.onnx"  # default: picked from those installed
# models_dir = "/var/lib/zm-api/models"  # models a graph may name; default: model_path's directory, else this
detect_hw = "auto"
# detect_input_size = 640            # default: the model's own, else 640
# detect_conf_threshold = 0.5        # default: what suits the model
rtsp_transport = "tcp"
# mqtt_url = "mqtt://localhost:1883"  # optional output_mqtt stage

[zmnext.ingest]
channel_capacity = 256
event_name = "zm-next"
# default_storage_id = 1             # else lowest-id storage
idle_finalize_seconds = 60           # closes events no recording belongs to; 0 = never
```

The daemon controller (`[daemon].enabled`) and streaming (`[streaming].enabled`)
must be on for the worker to be spawned and its media/events consumed.

## How a monitor is routed

`DaemonManager` checks, per monitor, `[zmnext].enabled` and the monitor's row in `zmnext_monitor`.
When true it spawns **one** `zm-core` worker instead of `zmc`/`zma`/`zmcontrol`:

```
zm-core --monitor-id <N> --pipeline <dir>/monitor_<N>.json --socket <socks>/stream_<N>.sock
```

* Stable process-map id: `zm-core --monitor-id <N>` (paths ride as extra args).
* Stop: SIGTERM, like every other daemon.
* "Reload": regenerate the pipeline JSON from current DB rows, then restart.
* A saved pipeline graph or a zone edit is applied in place with `configure`
  when the worker takes one, otherwise with a restart. Zone edits wait a second
  for more, so drawing several zones is one change. A crash restart brings back
  the pipeline as last changed.
* With `[zmnext.share_inference]` on and no `zm-infer` running, workers start
  anyway: they capture and record without detections, report that they are
  degraded, and connect once the daemon is up. zm-api tries it again every
  minute.
* `[zmnext.share_inference].enabled` is `"auto"` by default: on when `zm-infer`
  is installed (next to `zm-core`, or in the daemon directories), `detect_hw` is
  `auto` or `cuda`, and zm-api can open `/dev/nvidia<gpu_id>` when it starts.
  Under `"auto"` only, a worker that `zm-infer` fails for two minutes is
  restarted with its own model until zm-api restarts, and `zm-infer` is stopped
  a minute after the last worker using it. See `service::zmnext::shared_inference`.
* `zm-infer` is started only for a worker whose pipeline has a detector.
* `share_inference.max_batch` (1) and `max_wait_us` (0) are passed to it. Batches
  of up to 8 were measured at 76 ms a frame with four busy cameras, against 9 ms
  one at a time (RTX 5070 Ti, yolo26n at 640), and took twice the GPU memory.
* Supervision/backoff/watchdog/reconcile are the shared `ManagedProcess` paths.
* Flipping the flag tears the other daemon down on the next `start_monitor`.

## Recorder pipeline (merged `store` plugin)

zm-next folded `store_filesystem` + `store_event` into one `store` plugin with a
`mode`. The generator emits a single `store` stage and maps the monitor's
`Recording` and `Analysing` settings to the mode. The old `Function` column is
not read, as `zmc` hasn't read it since 1.37:

| `Recording` | `Analysing` | `store.mode` | Was `Function` |
|-------------|-------------|--------------|----------------|
| `Always` | `None` | `continuous` | `Record` |
| `Always` | `Always` | `both` | `Mocord` |
| `OnMotion` | any | `event` | `Modect`, `Nodect` |
| `None` | any | no `store` stage | `Monitor` |

With `Analysing` = `None` the generated pipeline has no detector either. A
stored graph runs whatever stages it holds.

`continuous`/`both` emit `max_secs`; `event`/`both` emit `pre_roll_sec`,
`post_roll_sec`, `max_buffer_sec`, `trigger_types` (all tunable in
`[zmnext.pipeline]`). Every segment (continuous) and every clip (event) is one
ZM event and runs the handshake below.

> **Same-filesystem requirement:** the `store` `root` and the `dir` zm-api hands
> back in `assign_recording` must be on the **same mount** — the worker renames
> the in-progress file into `dir` with an open fd, and a cross-fs target fails
> (the clip then keeps the worker's own name). The generator points `store.root`
> at the monitor's storage path, which is also what zm-api derives `dir` from, so
> they align by construction as long as the storage tree is one filesystem.

## Event-id assignment handshake (correlation + clip path)

The event id is owned by zm-api end to end and handed to the `store` plugin at
clip-open, so clips land natively in ZoneMinder's tree — no schema change, no
file relocation. The contract zm-next must implement:

1. **Open** — when the `store` plugin begins a segment it emits an EVENT (0x06),
   code **`0x0304 recording_opening`** on the Monitor stream, with
   `wall_clock_us` = start and `json_detail`:
   ```json
   { "event": "RecordingOpening", "clip_token": "<opaque handle>", "trigger": "continuous" }
   ```
   `trigger` is `"continuous"` for a continuous segment, else the trigger type
   (`"detection"`, `"motion"`, `"audio_event"`, `"tracked_detection"`, …); zm-api
   maps it to the event `Cause`.
2. **Assign** — zm-api allocates (or adopts) the `Events` row, sets `Cause` from
   `trigger`, computes the Medium-scheme location
   `{Storage.Path}/{monitor}/{YYYY-MM-DD}/{event_id}` + `{event_id}-video.mp4`,
   sets `Scheme=Medium`/`DefaultVideo`, and replies (fire-and-forget) with a
   **`0x11 Command`** (JSON) on the same connection:
   ```json
   { "cmd": "assign_recording", "clip_token": "<echoed verbatim>",
     "event_id": 512, "dir": ".../3/2026-06-22/512", "video_name": "512-video.mp4" }
   ```
   The worker **stages then renames**: record to a temp file immediately, then
   move to `dir/video_name` once the assignment arrives (before emitting
   `recording_saved`) — never blocks capture, tolerates reply latency.
3. **Save** — on close, `recording_saved` (0x0303) `json_detail`:
   ```json
   { "event": "EventClip", "event_id": 512, "path": "<final path>",
     "cause": "<cause>", "duration": 12.5, "frames": 300 }
   ```
   `duration` is **seconds**. zm-api finalizes the row by `event_id` (end time,
   frames, duration, stored video name). `event_id` is `0` (or absent) if the
   clip closed before the assignment arrived — zm-api then falls back to the open
   session, or creates a row from the clip.

ZoneMinder's playback then derives the same path; the clip is fully native.
One event is open per monitor at a time; `detection`/`description` decorate the
open row (and open one themselves if they arrive before `recording_opening`,
which then adopts it).

* A monitor with `Recording` = `None` gets no events. Its detections still go to
  live viewers.
* An event that no recording joins ends with its last detection, once
  `idle_finalize_seconds` pass without another.
* A `recording_opening` with a new `clip_token` while another recording is open
  means the worker died before saving that one. Its event ends when its file was
  last written, and the new recording gets its own event.
* Event times are stored in the server's local time, as ZoneMinder stores them,
  and the date in the clip path is the local one.

zm-api keeps one connection open to every zm-next worker for these events,
whether or not anyone is watching. It asks for events only, and for video and
audio while there is a viewer.

## The per-monitor switch

`zmnext_monitor (monitor_id, enabled, updated_at)` is a zm-api-owned table. A
monitor with no row, or `enabled = 0`, runs on `zmc`. Any error reading it
also reads as `zmc`, so a monitor never loses capture over it.

The switch was first planned as a `Monitors.UseZmNext` column added by a
ZoneMinder migration. No ZoneMinder release added it. A database where it was
added by hand has its set flags copied into `zmnext_monitor` by the migration
that creates the table.

## Per-camera migration (Task 6)

The flag makes every step reversible:

1. `POST /api/v3/monitors/<N>/zmnext`. No graph is stored: the monitor runs the
   pipeline made from its settings and zones, and follows changes to them. Save
   one with `PUT /api/v3/monitors/<N>/pipeline` to run something else.
2. zm-api stops legacy zmc/zma and spawns the zm-next worker, which opens its
   **own** RTSP connection (no shared
   `/dev/shm`, no DB writes from zm-next — a clean parallel run).
3. Validate parity vs. the same camera on legacy: motion/detection, recording
   continuity, live latency (WebRTC/HLS pull from the worker's stream socket
   exactly as from zmc).
4. Happy ⇒ leave it. Unhappy ⇒ `DELETE /api/v3/monitors/<N>/zmnext`;
   the worker is torn down and zmc/zma resume.

PTZ and two-way audio for zm-next monitors go through zm-api's ONVIF client
straight to the camera, **not** the stream socket.

## Open items

### Zone coordinates reach the worker as integers with no units

Found 2026-12-05 while making zones take effect in zm-next's `decode_detect`
(zm-next PR #6).

`parse_coords` in `src/service/zmnext/pipeline.rs` parses each `Zones.Coords`
pair as `i64`, and `translate_zones` sends no units. ZoneMinder 1.37 and later
store zone coordinates as percentages with decimals (`Zones.Units = 'Percent'`,
for example `12.50,30.00`). A pair with a decimal point fails to parse and is
dropped, so the zone loses points or disappears. A whole-number percentage
parses but is read by the worker as pixels, which shrinks the zone into the
frame's top-left corner.

To fix:

- Parse coordinates as floats.
- Carry `Zones.Units` into `ZoneSpec` and send `"units": "percent"` on each
  zone when it is `Percent`. `decode_detect` accepts `units` of `pixels`
  (default) or `percent`.
- Privacy regions go through the same parser, so `privacy_mask` needs the same
  check.
- Add a unit test with a percent zone that has decimals.

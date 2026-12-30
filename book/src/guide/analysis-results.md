# Plates, speeds, faces and reviews

A monitor on [zm-next](configuration.md#zm-next-workers) can read number plates,
measure vehicle speeds, recognise people you enrolled, and have a vision model
describe what happened. zm-api keeps what these pipeline stages find:

| Pipeline stage | Endpoint | One item is |
| --- | --- | --- |
| `lpr` | `GET /api/v3/plates` | a vehicle that passed, with its plate and how sure the reader is |
| `vehicle_speed` | `GET /api/v3/speeds` | a vehicle, with its speed and the error margin |
| `recognize_face` | `GET /api/v3/faces` | a person, from when they came into view until they left |
| `llm_event_review`, `describe_vlm` | `GET /api/v3/reviews` | one text, with a rating if the model gave one |

`GET /api/v3/events/{id}/results` returns all four for one event.

Every list is newest first, in pages, and takes `monitor_id`, `event_id`,
`start_time` and `end_time`. Times are RFC 3339. Each list also has filters of
its own, which the [API reference](../reference/api.md) gives.

## Finding a plate

`plate` ignores case, spaces and dashes. `match` says how to compare it:

| `match` | `plate=1AB2CD` finds |
| --- | --- |
| `exact` (the default) | `1AB2CD` |
| `partial` | also `1AB2CDE`: the text can be anywhere in the plate |
| `similar` | also `1AB2C0`: one character may be another one |

```bash
curl -s -H "Authorization: Bearer $TOKEN" \
  "localhost:8080/api/v3/plates?plate=1AB2CD&match=similar&monitor_id=3"
```

`result` is `confident`, `doubtful` (the plate may be wrong) or `unreadable` (a
vehicle passed and `plate` is null).

## What to know when you show them

- A speed is `kmh` give or take `margin_kmh`. Show both. `over_limit` is true
  only when the speed is over the limit by more than the margin.
- `rating` is `normal`, `unusual`, `urgent` or null. It is a model's opinion. Use
  it to sort and label, and don't hide an event because of it.
- `summary` is a model's text and can repeat words that were in the picture. Show
  it as plain text.
- `track_id` is the vehicle's or person's number in the worker's tracker. In one
  event, the plate, speed and review with the same number belong together.
- `event_id` is null when no event covers the moment, for example on a monitor
  that records nothing.

ZoneMinder's own `Notes` field still shows the last description of an event. All
of them are in `/reviews`.

## Who can see them

The caller needs `View` on `Events`, and sees only the monitors they may view.
Results on other monitors are left out of the lists and the totals. See
[Permissions](permissions.md).

## How long they are kept

Plates and faces are personal data, so check your local rules before you turn
these stages on.

- A face that matches nobody you enrolled is never stored.
- Results go with their event, whoever deletes it. When ZoneMinder deletes it,
  the results are out of the API at once and out of the database within an hour.
- Plates, faces and speeds are deleted after 30 days, even when the event is
  kept. Change that with `zmnext.results.retention_days`.
- Descriptions and reviews stay as long as their event. To limit them too, set
  `zmnext.results.review_retention_days`.

These settings don't cover the plate log that the `lpr` stage can write to the
monitor's storage, or the descriptions in `Notes`.

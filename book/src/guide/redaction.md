# Redacted copies

A person on camera may ask for a copy of the recording. The other people in it
must be hidden first. zm-api makes such a copy: a new video of an event with
people, faces, plates or vehicles covered. The recording itself is never changed.

**A person must watch the copy from start to end before it leaves the building.**
The detector can miss someone, and nothing in the software can know that it did.

It needs a zm-next that has `zm-redact` on the server, and a detection model. The
monitor itself can be captured by ZoneMinder or by zm-next.

## Make a copy

1. **Ask for a preview.** This looks at the whole recording and numbers the people
   and vehicles in it.

   ```
   POST /api/v3/events/{id}/redactions/preview
   ```

   The answer is a job. Poll `GET /api/v3/events/{id}/redactions/{job_id}` until
   `status` is `done`. `progress` says how far it is.

2. **Choose who stays visible.** `GET .../redactions/{job_id}/preview` lists the
   numbers and the pictures that show them. Get a picture from
   `GET .../redactions/{job_id}/frames/{name}`.

   A number is one unbroken sighting. Someone who walks behind a car and comes
   back has two numbers, so pick them all.

3. **Ask for the copy.**

   ```
   POST /api/v3/events/{id}/redactions
   {"cover": ["people", "plates"], "keep": [2, 5], "preview_job_id": 16}
   ```

4. **Watch it.** `GET .../redactions/{job_id}/video` plays in a `<video>` element
   and downloads as `event-<id>-redacted.mp4`.

Without anyone to keep visible you can skip the preview.

The finished job says in `result.kept` how much of each kept person shows, from 0 to
1. Someone close to the camera shows. Someone small among other people mostly stays
hidden, because the others may be in the same place. When you watch the copy, look
closely at the kept person. Two people who walk side by side can count as one, and
then both show.

| Option | Meaning |
| --- | --- |
| `cover` | Any of `people`, `faces`, `plates`, `vehicles` |
| `keep` | Numbers from the preview to leave visible |
| `preview_job_id` | The preview the numbers are from |
| `style` | `solid` (black, the default) or `pixelate` in large blocks |
| `sound` | Keep the sound. Off by default |
| `occupants` | With people or faces, cover the windows of moving vehicles and the space above cycles too. On by default |

The monitor's privacy zones are always covered, in the preview too. The copy has
no title, place or camera name in its metadata. A name or time that the camera draws
into the picture stays, unless a privacy zone covers it.

`DELETE .../redactions/{job_id}` stops a job, or deletes a finished one.

## If something goes wrong

The job fails and there is no copy. That includes a missing model, a recording
with a damaged part, a privacy zone that can't be placed on the picture, and a
recording in which nothing to cover was found. A frame the detector could not look
at is covered whole.

A recording that players turn before they show it is refused for now.

## Who may do it

Anyone who may view the event: `Events: View` and access to its monitor. Only the
user who asked for a copy, or someone who may edit the event, can delete it.

The job keeps who asked, when, what was covered, and the file name and SHA-256 of
each model. It stays in `GET /api/v3/jobs` after the video itself is gone. Deleting
the job deletes that record too.

## Settings

```toml
[redact]
keep_days = 7      # then the copy is deleted; a preview after one day
threads = 4
# model_path = "/var/lib/zm-api/models/larger.onnx"
```

- **`model_path`.** Copies use the workers' model unless you set one here. A larger
  model misses fewer people, and nobody waits for a copy live.
- **`tiles`.** On a picture more than twice as wide as the model's input, the
  detector also looks at four parts of it to find small people. That takes five
  times as long. `tiles = 1` turns it off.
- **`[redact.plate]`.** Settings for zm-next's `lpr` plugin. With them `plates`
  covers the plate. Without them it covers the whole vehicle.
- **`[redact.face]`.** Settings for zm-next's `recognize_face` plugin, to look for
  faces as well. `faces` covers the head of every person found without it.
- **`dir`.** Where copies and previews are kept, `/var/lib/zm-api/redacted` by default.
  The folder is only readable by zm-api's own account.

A copy takes its turn in the media job queue with generated videos, and runs at low
priority. zm-next's `docs/Redacted_Export.md` has the exact rules for what is covered.

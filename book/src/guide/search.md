# Event search

`GET /api/v3/search?q=how many cars yesterday` finds events by what is in them.
It is off until you turn it on.

## What you need

- **MariaDB 11.8 or newer.** The index uses its vector type. MySQL and older
  MariaDB versions can't hold it, and search then stays off and says so.
- **An embeddings server.** It turns text into vectors. zm-api calls it over HTTP
  and never sends anything to a server you did not name.
- **Events with text or detections.** zm-api indexes the labels and descriptions
  zm-next sends, and the notes and tags of any other event.

A reranker, which sorts the results better, and a language model, which words an
answer, are optional.

## One llama.cpp server for all three

`llama-server` can serve several models at once. Describe them in a file:

```ini
version = 1

[bge-small]
model = /srv/models/bge-small-en-v1.5-q8_0.gguf
embeddings = true

[bge-reranker]
model = /srv/models/bge-reranker-v2-m3-Q4_K_M.gguf
reranking = true

[qwen]
model = /srv/models/qwen2.5-1.5b-instruct-q4_k_m.gguf
ctx-size = 8192
```

Start it with `llama-server --models-preset models.ini --host 127.0.0.1 --port 8090`
and point zm-api at it:

```toml
[search]
enabled = "auto"
embed_url = "http://127.0.0.1:8090/v1/embeddings"
embed_model = "bge-small"
rerank_url = "http://127.0.0.1:8090/rerank"
rerank_model = "bge-reranker"
router_url = "http://127.0.0.1:8090/v1"
router_model = "qwen"
```

A path that ends in `/embeddings` is OpenAI's API, which llama.cpp and Ollama
have. Any other is `/embed` of Hugging Face's Text Embeddings Inference. For no
reranker set `rerank = false`, and for no language model set `router_url = ""`.

`embed_dim` is 384, the size of bge-small's vectors. Longer ones are cut to it,
which only some models are made for. Shorter ones are refused.

`timeout_seconds` is how long zm-api waits for one request to any of the three.
If the reranker or the language model takes longer, you still get results.

## Is it on?

`GET /api/v3/search/status` tells any signed-in user whether search is on, and
`reason` says why not. While it is off, a search answers 503 with the same
`reason`.

## Events from before

zm-api indexes the events that were there already, newest first, 16 at a time
with a pause after each batch. After a restart it goes on where it was.
`GET /api/v3/search/index` shows how far it is and needs the System view
permission. To leave old events out, set `backfill = false`.

It looks once an hour at the last day again, for events that got their text late.

## New events

A new event waits its turn to be indexed, so a slow model server never holds up a
recording. An event that can't be indexed when its turn comes is in the log, and
so is one that finds 1,000 others waiting. The hourly look picks both up. With
`backfill = false` there is no such look, and they stay out of the index.

## What it understands

zm-api reads times and objects in the question by fixed rules, in English and in
the server's timezone. Night is 18:00 to 06:00, morning 06:00 to 12:00, afternoon
12:00 to 18:00 and evening 18:00 to midnight. `understood` in the response shows
what it read, and the results and the count follow it. `from`, `to` and `class`
in the request win over the words.

"How many" counts events, not objects: one event with three cars counts once. A
count is in `count` only when it follows every word that matters. "How many red
cars" has a word the rules don't know, so the number of events with any car is in
`approximate_count` instead, with `red` under `ignored`. A count of objects is
also there, with `indexing` true, when an event of that time and those cameras has
text or detections and is not in the index.

An answer from the language model can still be wrong. zm-api drops any sentence
whose events were not in the results.

## Changing the model

Vectors of two models can't be compared, so index everything again after you
change the model or `embed_dim`. Stop zm-api, drop the table
`zmnext_event_vectors` and start zm-api. Leave `zmnext_event_labels`: the new
index gets what zm-next detected from there.

//! External-inference providers (embeddings / rerank / router LLM).
//!
//! All model inference is **local HTTP**, selected by URL — no in-process ONNX.
//! The HTTP impl speaks the common shapes: TEI-style `/embed` + `/rerank`, and
//! OpenAI's `/v1/embeddings` and `/chat/completions`. The traits keep the
//! rest of the search code provider-agnostic and let tests inject canned
//! responses (no live endpoint needed in CI).

use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use super::store::Embedding;
use super::{SearchError, SearchResult};
use crate::configure::search::SearchConfig;

/// Turns text into dense vectors.
#[async_trait]
pub trait EmbeddingProvider: Send + Sync {
    async fn embed(&self, texts: &[String]) -> SearchResult<Vec<Embedding>>;
}

/// Cross-encoder reranker: a relevance score per doc, in the input order.
#[async_trait]
pub trait RerankProvider: Send + Sync {
    async fn rerank(&self, query: &str, docs: &[String]) -> SearchResult<Vec<f32>>;
}

/// OpenAI-compatible chat completion for the query router / grounded answer.
#[async_trait]
pub trait ChatProvider: Send + Sync {
    async fn complete(&self, system: &str, user: &str) -> SearchResult<String>;
    /// Cheap reachability flag so callers can degrade gracefully when the LLM
    /// endpoint isn't configured/up.
    fn available(&self) -> bool {
        true
    }
}

/// The local-HTTP inference client (implements all three provider traits).
pub struct HttpInference {
    client: reqwest::Client,
    embed_url: String,
    /// `embed_url` is OpenAI's endpoint, not TEI's.
    embed_openai: bool,
    embed_model: String,
    rerank_url: String,
    rerank_model: String,
    chat_url: String,
    router_model: String,
    /// Matryoshka-truncate embeddings to this width to match `VECTOR(dim)`.
    dim: usize,
    chat_configured: bool,
    timeout: Duration,
}

impl HttpInference {
    pub fn new(client: reqwest::Client, cfg: &SearchConfig) -> Self {
        Self {
            client,
            embed_url: cfg.embed_url.clone(),
            embed_openai: is_openai(&cfg.embed_url),
            embed_model: cfg.embed_model.clone(),
            rerank_url: cfg.rerank_url.clone(),
            rerank_model: cfg.rerank_model.clone(),
            // OpenAI-compatible base → /chat/completions.
            chat_url: format!("{}/chat/completions", cfg.router_url.trim_end_matches('/')),
            router_model: if cfg.router_model.is_empty() {
                "local".to_string()
            } else {
                cfg.router_model.clone()
            },
            dim: cfg.embed_dim as usize,
            chat_configured: !cfg.router_url.is_empty(),
            timeout: Duration::from_secs(cfg.timeout_seconds.max(1)),
        }
    }

    fn post(&self, url: &str) -> reqwest::RequestBuilder {
        self.client.post(url).timeout(self.timeout)
    }

    fn provider_err(stage: &str) -> impl Fn(reqwest::Error) -> SearchError + '_ {
        move |e| SearchError::Provider(format!("{stage}: {e}"))
    }
}

/// Whether an embeddings URL is OpenAI's: `/v1/embeddings`, where TEI has
/// `/embed`.
fn is_openai(url: &str) -> bool {
    let path = url.split(['?', '#']).next().unwrap_or_default();
    path.trim_end_matches('/').ends_with("/embeddings")
}

/// What an OpenAI-style server is sent of a text. It refuses one that is longer
/// than its model takes, where TEI cuts it. About 512 tokens of English, the
/// limit of the small models.
const OPENAI_MAX_CHARS: usize = 2000;

#[derive(Serialize)]
struct OpenAiEmbedReq<'a> {
    input: Vec<&'a str>,
    /// Ollama and a llama.cpp router choose the model by it.
    #[serde(skip_serializing_if = "str::is_empty")]
    model: &'a str,
    encoding_format: &'a str,
}

#[derive(Deserialize)]
struct OpenAiEmbedResp {
    data: Vec<OpenAiEmbedding>,
}

#[derive(Deserialize)]
struct OpenAiEmbedding {
    index: usize,
    embedding: Vec<f32>,
}

#[derive(Serialize)]
struct EmbedReq<'a> {
    inputs: &'a [String],
    truncate: bool,
}

#[derive(Serialize)]
struct RerankReq<'a> {
    query: &'a str,
    texts: &'a [String],
    #[serde(skip_serializing_if = "str::is_empty")]
    model: &'a str,
}

#[derive(Deserialize)]
struct RerankItem {
    index: usize,
    score: f32,
}

#[derive(Serialize)]
struct ChatReq<'a> {
    model: &'a str,
    messages: Vec<ChatMsg<'a>>,
    temperature: f32,
}

#[derive(Serialize)]
struct ChatMsg<'a> {
    role: &'a str,
    content: &'a str,
}

#[derive(Deserialize)]
struct ChatResp {
    choices: Vec<ChatChoice>,
}

#[derive(Deserialize)]
struct ChatChoice {
    message: ChatRespMsg,
}

#[derive(Deserialize)]
struct ChatRespMsg {
    content: String,
}

/// Texts in one rerank request. Text Embeddings Inference refuses more, unless
/// its --max-client-batch-size says otherwise.
const RERANK_BATCH: usize = 32;

/// The first `max` characters.
fn cut(text: &str, max: usize) -> &str {
    text.char_indices()
        .nth(max)
        .map_or(text, |(end, _)| &text[..end])
}

#[async_trait]
impl EmbeddingProvider for HttpInference {
    async fn embed(&self, texts: &[String]) -> SearchResult<Vec<Embedding>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let request = self.post(&self.embed_url);
        let response = if self.embed_openai {
            request.json(&OpenAiEmbedReq {
                input: texts.iter().map(|t| cut(t, OPENAI_MAX_CHARS)).collect(),
                model: &self.embed_model,
                encoding_format: "float",
            })
        } else {
            request.json(&EmbedReq {
                inputs: texts,
                truncate: true,
            })
        }
        .send()
        .await
        .map_err(Self::provider_err("embed request"))?
        .error_for_status()
        .map_err(Self::provider_err("embed status"))?;
        let decode = Self::provider_err("embed decode");
        let raw: Vec<Vec<f32>> = if self.embed_openai {
            let mut data = response
                .json::<OpenAiEmbedResp>()
                .await
                .map_err(decode)?
                .data;
            data.sort_by_key(|d| d.index);
            data.into_iter().map(|d| d.embedding).collect()
        } else {
            response.json().await.map_err(decode)?
        };
        if raw.len() != texts.len() {
            return Err(SearchError::Provider(format!(
                "embed: {} vectors for {} texts",
                raw.len(),
                texts.len()
            )));
        }

        // Matryoshka-truncate to the index width; reject too-short vectors (a
        // model/dim misconfig) rather than persisting a wrong-width VECTOR.
        raw.into_iter()
            .map(|mut v| {
                if v.len() < self.dim {
                    return Err(SearchError::Provider(format!(
                        "embedding width {} < configured embed_dim {}",
                        v.len(),
                        self.dim
                    )));
                }
                v.truncate(self.dim);
                Ok(Embedding(v))
            })
            .collect()
    }
}

#[async_trait]
impl RerankProvider for HttpInference {
    async fn rerank(&self, query: &str, docs: &[String]) -> SearchResult<Vec<f32>> {
        // A text is scored on its own, so the scores of all batches compare.
        let mut scores = Vec::with_capacity(docs.len());
        for texts in docs.chunks(RERANK_BATCH) {
            let items: Vec<RerankItem> = self
                .post(&self.rerank_url)
                .json(&RerankReq {
                    query,
                    texts,
                    model: &self.rerank_model,
                })
                .send()
                .await
                .map_err(Self::provider_err("rerank request"))?
                .error_for_status()
                .map_err(Self::provider_err("rerank status"))?
                .json()
                .await
                .map_err(Self::provider_err("rerank decode"))?;

            // Re-order scores back into doc order.
            let mut batch = vec![0.0f32; texts.len()];
            for it in items {
                if let Some(s) = batch.get_mut(it.index) {
                    *s = it.score;
                }
            }
            scores.append(&mut batch);
        }
        Ok(scores)
    }
}

#[async_trait]
impl ChatProvider for HttpInference {
    async fn complete(&self, system: &str, user: &str) -> SearchResult<String> {
        let resp: ChatResp = self
            .post(&self.chat_url)
            .json(&ChatReq {
                model: &self.router_model,
                messages: vec![
                    ChatMsg {
                        role: "system",
                        content: system,
                    },
                    ChatMsg {
                        role: "user",
                        content: user,
                    },
                ],
                temperature: 0.1,
            })
            .send()
            .await
            .map_err(Self::provider_err("chat request"))?
            .error_for_status()
            .map_err(Self::provider_err("chat status"))?
            .json()
            .await
            .map_err(Self::provider_err("chat decode"))?;

        resp.choices
            .into_iter()
            .next()
            .map(|c| c.message.content)
            .ok_or_else(|| SearchError::Provider("chat: empty choices".into()))
    }

    fn available(&self) -> bool {
        self.chat_configured
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::State, routing::post, Json, Router};
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};

    /// A server that answers every POST with `answer` and keeps the bodies.
    async fn server(answer: Value) -> (String, Arc<Mutex<Vec<Value>>>) {
        type Kept = (Value, Arc<Mutex<Vec<Value>>>);
        async fn handle(
            State((answer, seen)): State<Kept>,
            Json(body): Json<Value>,
        ) -> Json<Value> {
            seen.lock().unwrap().push(body);
            Json(answer)
        }
        let seen = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new()
            .route("/{*path}", post(handle))
            .with_state((answer, seen.clone()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        (url, seen)
    }

    /// A server that takes the request and says nothing.
    #[tokio::test]
    async fn a_server_that_hangs_is_given_up_on() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let c = client(SearchConfig {
            embed_url: format!("{url}/embed"),
            rerank_url: format!("{url}/rerank"),
            router_url: url,
            timeout_seconds: 1,
            ..Default::default()
        });
        let texts = ["a car".to_string()];
        let all = async {
            tokio::join!(
                c.embed(&texts),
                c.rerank("a car", &texts),
                c.complete("", "")
            )
        };
        let (embed, rerank, chat) = tokio::time::timeout(Duration::from_secs(5), all)
            .await
            .expect("the requests end by themselves");
        assert!(embed.is_err() && rerank.is_err() && chat.is_err());
    }

    fn client(cfg: SearchConfig) -> HttpInference {
        HttpInference::new(
            reqwest::Client::builder().no_proxy().build().unwrap(),
            &SearchConfig {
                embed_dim: 2,
                ..cfg
            },
        )
    }

    #[tokio::test]
    async fn embeds_with_an_openai_endpoint() {
        // OpenAI says where each vector belongs, and not that they are in order.
        let (url, seen) = server(json!({"object": "list", "model": "m", "data": [
            {"object": "embedding", "index": 1, "embedding": [3.0, 4.0, 9.0]},
            {"object": "embedding", "index": 0, "embedding": [1.0, 2.0, 9.0]},
        ]}))
        .await;
        let c = client(SearchConfig {
            embed_url: format!("{url}/v1/embeddings"),
            embed_model: "bge".into(),
            ..Default::default()
        });
        let long = "\u{e9}".repeat(5000);
        let out = c.embed(&["a".into(), long]).await.unwrap();
        assert_eq!(
            out,
            [Embedding(vec![1.0, 2.0]), Embedding(vec![3.0, 4.0])],
            "in the order of the texts, cut to embed_dim"
        );
        let body = seen.lock().unwrap()[0].clone();
        assert_eq!(body["model"], "bge");
        assert_eq!(body["input"][0], "a");
        assert_eq!(
            body["input"][1].as_str().unwrap().chars().count(),
            OPENAI_MAX_CHARS
        );
        assert!(body.get("inputs").is_none());
    }

    #[tokio::test]
    async fn embeds_with_a_tei_endpoint() {
        let (url, seen) = server(json!([[1.0, 2.0, 9.0]])).await;
        let c = client(SearchConfig {
            embed_url: format!("{url}/embed"),
            ..Default::default()
        });
        let out = c.embed(&["a".into()]).await.unwrap();
        assert_eq!(out, [Embedding(vec![1.0, 2.0])]);
        assert_eq!(
            seen.lock().unwrap()[0],
            json!({"inputs": ["a"], "truncate": true})
        );
        // One vector for two texts would index the second under the first.
        assert!(c.embed(&["a".into(), "b".into()]).await.is_err());
    }

    #[tokio::test]
    async fn the_reranker_is_told_its_model_only_when_there_is_one() {
        let (url, seen) =
            server(json!([{"index": 1, "score": 0.9}, {"index": 0, "score": 0.1}])).await;
        for model in ["", "reranker"] {
            let c = client(SearchConfig {
                rerank_url: format!("{url}/rerank"),
                rerank_model: model.into(),
                ..Default::default()
            });
            let docs = ["a".to_string(), "b".to_string()];
            assert_eq!(c.rerank("q", &docs).await.unwrap(), [0.1, 0.9]);
        }
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0], json!({"query": "q", "texts": ["a", "b"]}));
        assert_eq!(seen[1]["model"], "reranker");
    }

    /// TEI refuses a request with more texts than it is set to take.
    #[tokio::test]
    async fn many_texts_are_reranked_a_few_at_a_time() {
        async fn handle(Json(body): Json<Value>) -> Result<Json<Value>, axum::http::StatusCode> {
            let texts = body["texts"].as_array().unwrap();
            if texts.len() > 32 {
                return Err(axum::http::StatusCode::PAYLOAD_TOO_LARGE);
            }
            // Best first, as TEI answers. Each text is its score.
            let mut scores: Vec<(usize, f32)> = texts
                .iter()
                .map(|t| t.as_str().unwrap().parse().unwrap())
                .enumerate()
                .collect();
            scores.sort_by(|a, b| b.1.total_cmp(&a.1));
            let answer = scores
                .iter()
                .map(|(index, score)| json!({"index": index, "score": score}))
                .collect();
            Ok(Json(answer))
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().route("/rerank", post(handle));
        tokio::spawn(async move { axum::serve(listener, app).await });
        let c = client(SearchConfig {
            rerank_url: format!("{url}/rerank"),
            ..Default::default()
        });
        let docs: Vec<String> = (0..70).map(|i| (i * 37 % 70).to_string()).collect();
        let scores = c.rerank("q", &docs).await.unwrap();
        let expected: Vec<f32> = docs.iter().map(|d| d.parse().unwrap()).collect();
        assert_eq!(scores, expected);
    }

    #[test]
    fn the_url_says_which_api_it_is() {
        for url in [
            "http://h:8080/v1/embeddings",
            "http://h/v1/embeddings/",
            "http://h/openai/embeddings?api-version=1",
        ] {
            assert!(is_openai(url), "{url}");
        }
        for url in ["http://h:8090/embed", "http://embeddings/embed", ""] {
            assert!(!is_openai(url), "{url}");
        }
    }
}

#[cfg(test)]
pub(crate) mod mock {
    //! Canned providers for tests — no network. Embeddings are derived from the
    //! text deterministically so similar texts get similar vectors.
    use super::*;

    pub struct MockInference {
        pub dim: usize,
    }

    /// Deterministic toy embedding: a few hashed/lexical features so that texts
    /// sharing words land near each other (enough to test ranking).
    fn toy_embed(text: &str, dim: usize) -> Embedding {
        let mut v = vec![0.0f32; dim];
        for word in text.to_lowercase().split_whitespace() {
            let h = word
                .bytes()
                .fold(0u64, |a, b| a.wrapping_mul(131).wrapping_add(b as u64));
            let idx = (h as usize) % dim;
            v[idx] += 1.0;
        }
        Embedding(v)
    }

    #[async_trait]
    impl EmbeddingProvider for MockInference {
        async fn embed(&self, texts: &[String]) -> SearchResult<Vec<Embedding>> {
            Ok(texts.iter().map(|t| toy_embed(t, self.dim)).collect())
        }
    }

    #[async_trait]
    impl RerankProvider for MockInference {
        async fn rerank(&self, query: &str, docs: &[String]) -> SearchResult<Vec<f32>> {
            // Score by shared-word overlap with the query.
            let qwords: std::collections::HashSet<&str> = query.split_whitespace().collect();
            Ok(docs
                .iter()
                .map(|d| d.split_whitespace().filter(|w| qwords.contains(w)).count() as f32)
                .collect())
        }
    }

    #[async_trait]
    impl ChatProvider for MockInference {
        async fn complete(&self, _system: &str, _user: &str) -> SearchResult<String> {
            Ok("{}".to_string())
        }
        fn available(&self) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn mock_embed_is_deterministic_and_overlapping() {
        let m = MockInference { dim: 16 };
        let a = m.embed(&["a red car".into()]).await.unwrap();
        let b = m.embed(&["a red car".into()]).await.unwrap();
        assert_eq!(a, b, "deterministic");
        let scores = m
            .rerank(
                "red car",
                &["a red car drives".into(), "a cat sleeps".into()],
            )
            .await
            .unwrap();
        assert!(scores[0] > scores[1], "more word overlap ranks higher");
    }
}

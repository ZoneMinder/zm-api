//! Asks a vision provider about a picture zm-api draws, so that an administrator
//! can check a setting. Never a camera's picture.
//!
//! The request goes out from this server to an address the administrator typed.
//! That may be this server or one on the local network, where a model of one's own
//! runs, but never a cloud metadata service, by address or by a name that leads to
//! one. It follows no redirect. What comes back is read as a provider's answer:
//! only the text of that is passed on, or a cause in zm-api's own words, and never
//! what else a server may have sent.

use std::net::SocketAddr;
use std::time::Duration;

use base64::Engine;
use serde_json::{json, Value};

use super::vision::{provider, Choice, Format};
use crate::util::net_guard;

/// For everything, a second try included.
const TIME: Duration = Duration::from_secs(30);
const CONNECT: Duration = Duration::from_secs(5);
const MAX_RESPONSE: usize = 1024 * 1024;
const MAX_ANSWER: usize = 2000;

/// What [`picture`] shows.
pub const PICTURE: &str = "A red circle on the left and a blue square on the right, on white.";

const QUESTION: &str = "Say in one sentence which shapes and colours are in this picture.";

/// Enough for the answer and for a model that reasons first, as zm-next has it.
const MAX_TOKENS: u32 = 4128;

/// Why there is no answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    WrongKey,
    UnknownModel,
    NoCredit,
    TooManyRequests,
    NoAnswer,
    AddressRefused,
    Refused,
    ServerError,
    Unreadable,
}

impl Cause {
    pub fn code(self) -> &'static str {
        match self {
            Self::WrongKey => "wrong_key",
            Self::UnknownModel => "unknown_model",
            Self::NoCredit => "no_credit",
            Self::TooManyRequests => "too_many_requests",
            Self::NoAnswer => "no_answer",
            Self::AddressRefused => "address_refused",
            Self::Refused => "refused",
            Self::ServerError => "server_error",
            Self::Unreadable => "unreadable",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::WrongKey => {
                "The provider doesn't accept the key, or the key may not use this model."
            }
            Self::UnknownModel => {
                "The provider doesn't know this model, or the path in the address is wrong."
            }
            Self::NoCredit => "The account with this provider has no credit left.",
            Self::TooManyRequests => "The provider asks to wait. Try again in a minute.",
            Self::NoAnswer => {
                "Nothing answered in time. Check the address and that the server is running."
            }
            Self::AddressRefused => "zm-api doesn't send to this address.",
            Self::Refused => {
                "The provider refused the request. Check the name of the model and that it takes \
                 pictures."
            }
            Self::ServerError => "The provider has a fault of its own. Try again later.",
            Self::Unreadable => {
                "Something answered, but not as this provider does. Check the address."
            }
        }
    }
}

/// The test picture, as a JPEG.
fn picture() -> Vec<u8> {
    let picture = image::RgbImage::from_fn(640, 360, |x, y| {
        let (dx, dy) = (i64::from(x) - 180, i64::from(y) - 180);
        if dx * dx + dy * dy < 100 * 100 {
            image::Rgb([220, 30, 30])
        } else if (360..560).contains(&x) && (80..280).contains(&y) {
            image::Rgb([30, 60, 220])
        } else {
            image::Rgb([255, 255, 255])
        }
    });
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85)
        .encode_image(&picture)
        .expect("an RGB picture in memory can be encoded");
    out
}

/// What to send, as zm-next's `vision_format.hpp` builds it. `extras`: with the
/// setting that keeps a model from reasoning at length, which some servers refuse.
fn body(choice: &Choice, format: Format, extras: bool) -> Value {
    let jpeg = base64::engine::general_purpose::STANDARD.encode(picture());
    let model = &choice.model;
    match format {
        Format::Anthropic => {
            let mut body = json!({
                "model": model,
                "max_tokens": MAX_TOKENS,
                "messages": [{"role": "user", "content": [
                    {"type": "image", "source":
                        {"type": "base64", "media_type": "image/jpeg", "data": jpeg}},
                    {"type": "text", "text": QUESTION},
                ]}],
            });
            if extras {
                body["output_config"] = json!({"effort": "low"});
            }
            body
        }
        Format::Gemini => {
            let mut body = json!({
                "model": model,
                "input": [
                    {"type": "image", "mime_type": "image/jpeg", "data": jpeg},
                    {"type": "text", "text": QUESTION},
                ],
                "generation_config": {"max_output_tokens": MAX_TOKENS},
                "store": false,
            });
            if extras {
                body["generation_config"]["thinking_level"] = json!("low");
            }
            body
        }
        Format::OpenAiChat => {
            let mut body = json!({
                "model": model,
                "messages": [{"role": "user", "content": [
                    {"type": "image_url",
                        "image_url": {"url": format!("data:image/jpeg;base64,{jpeg}")}},
                    {"type": "text", "text": QUESTION},
                ]}],
            });
            let name = choice.provider.as_str();
            let limit = match name {
                "openai" => "max_completion_tokens",
                _ => "max_tokens",
            };
            body[limit] = json!(MAX_TOKENS);
            if name == "openai" {
                body["store"] = json!(false);
            }
            if name == "openrouter" && !choice.allow_data_collection {
                body["provider"] = json!({"data_collection": "deny", "zdr": true});
            }
            if extras {
                match name {
                    "local" => body["chat_template_kwargs"] = json!({"enable_thinking": false}),
                    "openrouter" | "together" => body["reasoning"] = json!({"enabled": false}),
                    "fireworks" | "deepinfra" => body["reasoning_effort"] = json!("none"),
                    "openai" => body["reasoning_effort"] = json!("low"),
                    _ => {}
                }
            }
            body
        }
    }
}

/// zm-next takes a base address as well as the full one.
fn full_address(address: &str, format: Format) -> String {
    let base = address.trim_end_matches('/');
    if format == Format::OpenAiChat && base.ends_with("/v1") {
        format!("{base}/chat/completions")
    } else {
        address.to_string()
    }
}

/// The text in a provider's answer.
fn text(format: Format, answer: &Value) -> Option<String> {
    let texts = |parts: &Value| -> String {
        let parts = parts.as_array().into_iter().flatten();
        parts
            .filter(|part| part["type"] == "text")
            .filter_map(|part| part["text"].as_str())
            .collect()
    };
    let text = match format {
        Format::OpenAiChat => answer
            .pointer("/choices/0/message/content")?
            .as_str()?
            .to_string(),
        Format::Anthropic => texts(&answer["content"]),
        Format::Gemini => {
            let steps = answer["steps"].as_array()?.iter();
            steps
                .filter(|step| step["type"] == "model_output")
                .map(|step| texts(&step["content"]))
                .collect()
        }
    };
    // Some servers leave a model's reasoning in front of its answer.
    let text = text.rsplit("</think>").next().unwrap_or_default().trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// The word a provider has for an error, wherever it puts it.
fn error_words(answer: &Value) -> Vec<String> {
    let error = &answer["error"];
    [
        &error["details"]["error_code"],
        &error["code"],
        &error["type"],
        &error["status"],
    ]
    .into_iter()
    .filter_map(|v| match v {
        Value::String(word) => Some(word.to_ascii_lowercase()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    })
    .collect()
}

/// What an answer that isn't one means.
fn cause(status: u16, answer: &Value) -> Cause {
    let words = error_words(answer);
    let says = |known: &[&str]| words.iter().any(|w| known.contains(&w.as_str()));
    // OpenRouter reports the fault of the company behind it in a 200.
    let status = match words.iter().find_map(|w| w.parse::<u16>().ok()) {
        Some(inner) if status == 200 => inner,
        _ => status,
    };
    if status == 402 || says(&["insufficient_quota", "quota_exceeded", "billing_error"]) {
        Cause::NoCredit
    } else if says(&["model_not_found"]) {
        Cause::UnknownModel
    } else if says(&["invalid_api_key", "authentication_error", "unauthenticated"]) {
        Cause::WrongKey
    } else {
        match status {
            401 | 403 => Cause::WrongKey,
            404 => Cause::UnknownModel,
            429 => Cause::TooManyRequests,
            408 | 504 => Cause::NoAnswer,
            500.. => Cause::ServerError,
            400..500 => Cause::Refused,
            _ if answer["error"].is_object() => Cause::Refused,
            _ => Cause::Unreadable,
        }
    }
}

/// The client for one address, which connects only to what was checked: a second
/// lookup could lead somewhere else.
async fn client(address: &str) -> Result<reqwest::Client, Cause> {
    let (host, port) = net_guard::address_host(address).ok_or(Cause::AddressRefused)?;
    if net_guard::names_metadata_service(address) {
        return Err(Cause::AddressRefused);
    }
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT);
    if let url::Host::Domain(name) = host {
        let found = tokio::net::lookup_host((name.as_str(), port)).await;
        let found: Vec<SocketAddr> = found.map_err(|_| Cause::NoAnswer)?.collect();
        if found.iter().any(|a| net_guard::is_metadata(a.ip())) {
            return Err(Cause::AddressRefused);
        }
        if found.is_empty() {
            return Err(Cause::NoAnswer);
        }
        builder = builder.resolve_to_addrs(&name, &found);
    }
    builder.build().map_err(|_| Cause::NoAnswer)
}

/// Send one request. Returns the HTTP status and the JSON that came with it, null
/// when it was something else.
async fn post(
    client: &reqwest::Client,
    address: &str,
    format: Format,
    key: Option<&str>,
    body: &Value,
) -> Result<(u16, Value), Cause> {
    let mut request = client.post(address).json(body);
    if format == Format::Anthropic {
        request = request.header("anthropic-version", "2026-10-21");
    }
    if let Some(key) = key {
        let (name, value) = match format {
            Format::OpenAiChat => ("authorization", format!("Bearer {key}")),
            Format::Anthropic => ("x-api-key", key.to_string()),
            Format::Gemini => ("x-goog-api-key", key.to_string()),
        };
        let mut value =
            reqwest::header::HeaderValue::from_str(&value).map_err(|_| Cause::WrongKey)?;
        value.set_sensitive(true);
        request = request.header(name, value);
    }
    let mut response = request.send().await.map_err(|_| Cause::NoAnswer)?;
    let status = response.status().as_u16();
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| Cause::NoAnswer)? {
        if bytes.len() + chunk.len() > MAX_RESPONSE {
            return Err(Cause::Unreadable);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok((status, serde_json::from_slice(&bytes).unwrap_or_default()))
}

/// Ask the provider in `choice` what is in the test picture.
pub async fn ask(choice: &Choice, key: Option<&str>) -> Result<String, Cause> {
    tokio::time::timeout(TIME, ask_without_limit(choice, key))
        .await
        .unwrap_or(Err(Cause::NoAnswer))
}

async fn ask_without_limit(choice: &Choice, key: Option<&str>) -> Result<String, Cause> {
    let provider = provider(&choice.provider).ok_or(Cause::AddressRefused)?;
    let format = provider.format;
    let address = full_address(choice.address().ok_or(Cause::AddressRefused)?, format);
    let client = client(&address).await?;
    let mut answer = post(&client, &address, format, key, &body(choice, format, true)).await?;
    if matches!(answer.0, 400 | 422) {
        let plain = body(choice, format, false);
        answer = post(&client, &address, format, key, &plain).await?;
    }
    let (status, answer) = answer;
    let text = text(format, &answer).filter(|_| (200..300).contains(&status));
    let mut text = text.ok_or_else(|| cause(status, &answer))?;
    // A server that sends the key back must not get it onto a screen.
    if let Some(key) = key.filter(|key| key.len() >= 8) {
        text = text.replace(key, "***");
    }
    Ok(text
        .chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .take(MAX_ANSWER)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    type Seen = Arc<Mutex<Vec<(axum::http::HeaderMap, Value)>>>;

    /// A provider on this machine that gives `answers` in turn.
    async fn fake(answers: Vec<(u16, String)>) -> (String, Seen) {
        let seen = Seen::default();
        let requests = seen.clone();
        let answers = Arc::new(Mutex::new(answers.into_iter()));
        let app = axum::Router::new().fallback(
            move |uri: axum::http::Uri,
                  headers: axum::http::HeaderMap,
                  axum::Json(body): axum::Json<Value>| async move {
                assert_eq!(uri.path(), "/v1/chat/completions");
                requests.lock().unwrap().push((headers, body));
                let (status, text) = answers.lock().unwrap().next().unwrap();
                (axum::http::StatusCode::from_u16(status).unwrap(), text)
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        (address, seen)
    }

    fn at(address: &str) -> Choice {
        Choice::new("local", "eye", Some(address), false)
    }

    fn chat(text: &str) -> (u16, String) {
        let answer = json!({"choices": [{"message": {"content": text}}]});
        (200, answer.to_string())
    }

    #[test]
    fn the_picture_is_the_one_it_says() {
        let picture = image::load_from_memory(&picture()).unwrap().to_rgb8();
        assert_eq!(picture.dimensions(), (640, 360));
        let at = |x, y| picture.get_pixel(x, y).0;
        let [r, g, b] = at(180, 180);
        assert!(r > 180 && g < 80 && b < 80);
        let [r, g, b] = at(460, 180);
        assert!(r < 80 && g < 100 && b > 180);
        assert!(at(10, 10).iter().all(|c| *c > 240));
    }

    #[tokio::test]
    async fn an_answer_comes_back() {
        let (address, seen) = fake(vec![chat("<think>hm</think>\nA red circle.")]).await;
        let answer = ask(&at(&address), Some("sk-12345678")).await;
        assert_eq!(answer.unwrap(), "A red circle.");
        let seen = seen.lock().unwrap();
        let (headers, body) = &seen[0];
        assert_eq!(headers["authorization"], "Bearer sk-12345678");
        assert_eq!(body["model"], "eye");
        let url = body["messages"][0]["content"][0]["image_url"]["url"].as_str();
        assert!(url.unwrap().starts_with("data:image/jpeg;base64,/9j/"));
    }

    #[tokio::test]
    async fn a_server_that_refuses_the_extras_is_asked_without() {
        let refusal = (400, json!({"error": {"code": "unknown_field"}}).to_string());
        let (address, seen) = fake(vec![refusal, chat("Shapes.")]).await;
        assert_eq!(ask(&at(&address), None).await.unwrap(), "Shapes.");
        let seen = seen.lock().unwrap();
        assert!(seen[0].1.get("chat_template_kwargs").is_some());
        assert!(seen[1].1.get("chat_template_kwargs").is_none());
        assert!(seen[1].0.get("authorization").is_none());
    }

    #[tokio::test]
    async fn the_key_and_other_text_stay_out_of_the_answer() {
        let (address, _) = fake(vec![
            chat("your key is sk-12345678\u{7}"),
            (200, "root:x:0:0:root".into()),
            (
                401,
                json!({"error": {"message": "sk-12345678 is wrong"}}).to_string(),
            ),
        ])
        .await;
        let key = Some("sk-12345678");
        assert_eq!(ask(&at(&address), key).await.unwrap(), "your key is ***");
        assert_eq!(ask(&at(&address), key).await, Err(Cause::Unreadable));
        assert_eq!(ask(&at(&address), key).await, Err(Cause::WrongKey));
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed() {
        let (address, seen) = fake(vec![(307, String::new())]).await;
        assert_eq!(ask(&at(&address), None).await, Err(Cause::Unreadable));
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn some_addresses_are_not_asked() {
        for address in [
            "http://169.254.169.254/v1",
            "http://[::ffff:169.254.169.254]/v1",
            "http://metadata.google.internal/v1",
        ] {
            let answer = ask(&at(address), None).await;
            assert_eq!(answer, Err(Cause::AddressRefused), "{address}");
        }
        let nobody = ask(&at("http://no-such-host.invalid/v1"), None).await;
        assert_eq!(nobody, Err(Cause::NoAnswer));
        // Nothing listens where a listener has just gone.
        let gone = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}/v1", gone.local_addr().unwrap());
        drop(gone);
        assert_eq!(ask(&at(&address), None).await, Err(Cause::NoAnswer));
    }

    #[test]
    fn causes() {
        let error = |code: &str| json!({"error": {"code": code}});
        for (status, answer, want) in [
            (401, Value::Null, Cause::WrongKey),
            (400, error("invalid_api_key"), Cause::WrongKey),
            (404, Value::Null, Cause::UnknownModel),
            (400, error("model_not_found"), Cause::UnknownModel),
            (429, error("insufficient_quota"), Cause::NoCredit),
            (429, Value::Null, Cause::TooManyRequests),
            (400, Value::Null, Cause::Refused),
            (503, Value::Null, Cause::ServerError),
            (200, json!({"error": {"code": 502}}), Cause::ServerError),
            (200, json!({"hello": 1}), Cause::Unreadable),
        ] {
            assert_eq!(cause(status, &answer), want, "{status} {answer}");
        }
    }

    #[test]
    fn each_format_is_written_and_read() {
        let choice = |provider| Choice::new(provider, "eye", None, false);
        let anthropic = body(&choice("anthropic"), Format::Anthropic, true);
        assert_eq!(
            anthropic["messages"][0]["content"][0]["source"]["media_type"],
            "image/jpeg"
        );
        let gemini = body(&choice("gemini"), Format::Gemini, true);
        assert_eq!(gemini["store"], false);
        let openai = body(&choice("openai"), Format::OpenAiChat, true);
        assert!(openai.get("max_completion_tokens").is_some() && openai["store"] == false);
        let router = body(&choice("openrouter"), Format::OpenAiChat, true);
        assert_eq!(router["provider"]["data_collection"], "deny");

        let answer = json!({"content": [{"type": "text", "text": "Hi"}]});
        assert_eq!(text(Format::Anthropic, &answer).unwrap(), "Hi");
        let answer = json!({"steps": [
            {"type": "thought", "content": [{"type": "text", "text": "hm"}]},
            {"type": "model_output", "content": [{"type": "text", "text": "Hi"}]}]});
        assert_eq!(text(Format::Gemini, &answer).unwrap(), "Hi");
        assert_eq!(text(Format::Gemini, &json!({})), None);
    }
}

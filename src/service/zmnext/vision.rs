//! Descriptions of events and a second look at them, by a vision model.
//!
//! Who looks at the pictures is set once for the whole installation, and each
//! monitor has a switch for either. From those two zm-api adds the stages
//! `describe_vlm` and `llm_event_review` to the pipeline it makes for a monitor.
//! A monitor with a stored pipeline has its own stages and gets none of this.
//!
//! [`check`] is what may be set, [`plan`] what comes of it for a monitor, and
//! [`super::pipeline::add_vision`] where the stages go.

use std::net::IpAddr;
use std::path::Path;
use std::time::Duration;

use sea_orm::ConnectionTrait;
use serde_json::{json, Map, Value};

use super::control::PathError;
use super::secrets::{is_own_address, own_address, SecretKey};
use crate::entity::zmnext_vision_provider;
use crate::error::AppResult;
use crate::util::net_guard;

/// How a provider wants to be asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    OpenAiChat,
    Anthropic,
    Gemini,
}

/// Someone who can look at pictures, by zm-next's name for them.
#[derive(Debug)]
pub struct Provider {
    pub name: &'static str,
    pub label: &'static str,
    pub format: Format,
    /// A company, which the pictures leave this network for.
    pub company: bool,
}

const fn company(name: &'static str, label: &'static str, format: Format) -> Provider {
    Provider {
        name,
        label,
        format,
        company: true,
    }
}

const fn server(name: &'static str, label: &'static str) -> Provider {
    Provider {
        name,
        label,
        format: Format::OpenAiChat,
        company: false,
    }
}

/// zm-next's own list (`presets()` in its `vision_format.hpp`), in its order.
pub const PROVIDERS: &[Provider] = &[
    server("local", "Local server"),
    company("openai", "OpenAI", Format::OpenAiChat),
    company("anthropic", "Anthropic", Format::Anthropic),
    company("gemini", "Google Gemini", Format::Gemini),
    company("openrouter", "OpenRouter", Format::OpenAiChat),
    company("huggingface", "Hugging Face", Format::OpenAiChat),
    company("together", "Together AI", Format::OpenAiChat),
    company("fireworks", "Fireworks AI", Format::OpenAiChat),
    company("deepinfra", "DeepInfra", Format::OpenAiChat),
    server("custom", "Other server"),
];

pub fn provider(name: &str) -> Option<&'static Provider> {
    PROVIDERS.iter().find(|p| p.name == name)
}

/// What is set, without the key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    pub provider: String,
    pub model: String,
    /// `None`: the provider's own address.
    pub server_url: Option<String>,
    pub allow_data_collection: bool,
}

impl Choice {
    pub fn new(
        provider: &str,
        model: &str,
        server_url: Option<&str>,
        allow_data_collection: bool,
    ) -> Self {
        let server_url = server_url
            .map(str::trim)
            .filter(|url| !url.is_empty() && !is_own_address(provider, url));
        Self {
            provider: provider.to_string(),
            model: model.trim().to_string(),
            server_url: server_url.map(str::to_string),
            allow_data_collection,
        }
    }

    /// Whether a key for `other` may be sent to this one. Nobody can read a stored
    /// key, so pointing it at a server of one's own must not give it away.
    pub fn same_destination(&self, other: &Self) -> bool {
        self.provider == other.provider && self.server_url == other.server_url
    }

    /// The address the pictures go to. `None` for a provider that has none and
    /// wasn't given one.
    pub fn address(&self) -> Option<&str> {
        self.server_url
            .as_deref()
            .or_else(|| own_address(&self.provider))
    }

    /// A company at its own address doesn't answer without a key.
    pub fn needs_key(&self) -> bool {
        self.server_url.is_none() && provider(&self.provider).is_some_and(|p| p.company)
    }

    fn label(&self) -> &str {
        provider(&self.provider).map_or(self.provider.as_str(), |p| p.label)
    }
}

impl From<&zmnext_vision_provider::Model> for Choice {
    fn from(row: &zmnext_vision_provider::Model) -> Self {
        Self {
            provider: row.provider.clone(),
            model: row.model.clone(),
            server_url: row.server_url.clone(),
            allow_data_collection: row.allow_data_collection,
        }
    }
}

/// zm-next sends a company's key over plain http only to these.
fn is_this_machine(url: &url::Url) -> bool {
    matches!(
        url.host_str(),
        Some("localhost" | "127.0.0.1" | "[::1]" | "::1")
    )
}

/// Why `address` can't be used for `provider`.
fn address_fault(provider: &Provider, address: &str) -> Option<&'static str> {
    let Ok(url) = url::Url::parse(address) else {
        return Some("give a full address, such as http://192.168.1.20:8080/v1");
    };
    if !matches!(url.scheme(), "http" | "https") || url.host().is_none() {
        return Some("the address must start with http:// or https://");
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Some("leave the login out of the address and give the key instead");
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Some("leave out what follows ? or # in the address");
    }
    if net_guard::names_metadata_service(address) {
        return Some("zm-api doesn't send to this address");
    }
    if provider.company && url.scheme() == "http" && !is_this_machine(&url) {
        return Some(
            "a company's address must start with https://. For a server of your own choose \
             local or custom",
        );
    }
    None
}

/// The longest values the table takes.
const LONGEST_MODEL: usize = 255;
const LONGEST_ADDRESS: usize = 1024;

/// Everything wrong with `choice`, by field.
pub fn check(choice: &Choice) -> Vec<PathError> {
    let mut errors = Vec::new();
    let mut wrong = |field: &str, why: String| errors.push(PathError::new(field, why));
    if choice.model.is_empty() {
        wrong(
            "model",
            "give the name of a model that takes pictures".into(),
        );
    } else if choice.model.chars().count() > LONGEST_MODEL
        || choice.model.chars().any(char::is_control)
    {
        wrong("model", "this can't be the name of a model".into());
    }
    let Some(provider) = provider(&choice.provider) else {
        let names: Vec<&str> = PROVIDERS.iter().map(|p| p.name).collect();
        wrong("provider", format!("choose one of {}", names.join(", ")));
        return errors;
    };
    match choice.server_url.as_deref() {
        Some(url) if url.chars().count() > LONGEST_ADDRESS => {
            wrong("server_url", "the address is too long".into());
        }
        Some(url) => {
            if let Some(why) = address_fault(provider, url) {
                wrong("server_url", why.into());
            }
        }
        None if choice.address().is_none() => {
            wrong("server_url", "this provider needs an address".into());
        }
        None => {}
    }
    errors
}

/// The key as it is sent, or why it can't be. zm-next refuses the same ones: a
/// line break would add a header of its own to the request.
pub fn clean_key(key: &str) -> Result<String, PathError> {
    let key = key.trim();
    let plain = key.bytes().all(|b| b.is_ascii_graphic());
    if plain && !key.is_empty() && key.len() <= 4000 {
        Ok(key.to_string())
    } else {
        Err(PathError::new(
            "api_key",
            "a key is one line of plain characters without spaces",
        ))
    }
}

/// How long to look a name up before it counts as unknown.
const LOOKUP: Duration = Duration::from_secs(2);

fn stays_here(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_unspecified(),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => stays_here(IpAddr::V4(v4)),
            None => v6.is_loopback() || v6.is_unspecified() || v6.segments()[0] & 0xfe00 == 0xfc00,
        },
    }
}

/// Whether the pictures leave this network. A company: yes. Otherwise the address
/// says, and a name that can't be looked up counts as leaving.
pub async fn leaves_network(choice: &Choice) -> bool {
    if provider(&choice.provider).is_none_or(|p| p.company) {
        return true;
    }
    match choice.address().and_then(net_guard::address_host) {
        Some((url::Host::Ipv4(ip), _)) => !stays_here(IpAddr::V4(ip)),
        Some((url::Host::Ipv6(ip), _)) => !stays_here(IpAddr::V6(ip)),
        Some((url::Host::Domain(name), port)) => {
            let lookup = tokio::net::lookup_host((name.as_str(), port));
            let Ok(Ok(found)) = tokio::time::timeout(LOOKUP, lookup).await else {
                return true;
            };
            let found: Vec<IpAddr> = found.map(|a| a.ip()).collect();
            found.is_empty() || !found.into_iter().all(stays_here)
        }
        None => true,
    }
}

/// The name of the key, as a worker's `configure` refers to it.
pub const KEY_NAME: &str = "vision.api_key";

/// No monitor has this id, so no stored pipeline's secret is sealed for it.
const FOR_ALL_MONITORS: u32 = 0;

/// The key as it is stored.
pub fn seal(key_file: &Path, api_key: &str) -> AppResult<String> {
    let key = SecretKey::load(key_file)?;
    Ok(key.seal(FOR_ALL_MONITORS, KEY_NAME, api_key))
}

/// What is set, and the key it goes with.
#[derive(Debug, Clone)]
pub struct Setting {
    pub choice: Choice,
    /// `Err`: one is stored, but not one this server can read.
    pub key: Result<Option<String>, String>,
}

impl Setting {
    pub async fn load<C: ConnectionTrait>(db: &C, key_file: &Path) -> AppResult<Option<Self>> {
        let row = crate::repo::zmnext_vision::provider(db).await?;
        Ok(row.map(|row| Self::open(&row, key_file)))
    }

    pub fn open(row: &zmnext_vision_provider::Model, key_file: &Path) -> Self {
        let key = row.api_key.as_deref().map(|sealed| {
            let key = SecretKey::load(key_file).map_err(|e| e.to_string())?;
            key.open(FOR_ALL_MONITORS, KEY_NAME, sealed)
        });
        Self {
            choice: Choice::from(row),
            key: key.transpose(),
        }
    }

    /// Why nobody can be asked with this.
    pub fn fault(&self) -> Option<String> {
        match &self.key {
            Err(_) => Some(
                "the stored key can't be read on this server. Give it again. Servers that share \
                 a database need the same [zmnext.secrets].key_file"
                    .into(),
            ),
            Ok(None) if self.choice.needs_key() => {
                Some(format!("the key for {} is missing", self.choice.label()))
            }
            Ok(_) => None,
        }
    }
}

/// What a monitor wants of it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Wanted {
    pub describe: bool,
    pub review: bool,
}

impl Wanted {
    pub fn any(self) -> bool {
        self.describe || self.review
    }

    /// What the operator goes without, as the start of a sentence.
    fn undone(self) -> &'static str {
        match (self.describe, self.review) {
            (true, true) => "Events aren't described or reviewed",
            (true, false) => "Events aren't described",
            _ => "Events aren't reviewed",
        }
    }

    pub fn problem(self, why: &str) -> String {
        format!("{}: {why}.", self.undone())
    }
}

impl From<Option<crate::entity::zmnext_vision_monitor::Model>> for Wanted {
    fn from(row: Option<crate::entity::zmnext_vision_monitor::Model>) -> Self {
        row.map_or_else(Self::default, |row| Self {
            describe: row.describe_events,
            review: row.review_events,
        })
    }
}

pub const DESCRIBE: &str = "describe_vlm";
pub const REVIEW: &str = "llm_event_review";

/// The stages for a monitor, as settings for zm-next's plugins, and why something
/// it wants isn't among them.
#[derive(Debug, Default, PartialEq)]
pub struct Plan {
    pub describe: Option<Value>,
    pub review: Option<Value>,
    pub problems: Vec<String>,
}

impl Plan {
    pub fn wanted(&self) -> Wanted {
        Wanted {
            describe: self.describe.is_some(),
            review: self.review.is_some(),
        }
    }
}

/// Seconds between two descriptions while something is there.
const DESCRIBE_EVERY: u32 = 30;

/// The stages of a monitor that `wanted` them. `api_key` is how its pipeline has
/// the key: the key itself or a reference to it. `detects`: it looks for objects,
/// which is what sets either stage off. `schema`: the settings the installed
/// zm-next has for a plugin.
pub fn plan(
    wanted: Wanted,
    setting: Option<&Setting>,
    api_key: Option<Value>,
    detects: bool,
    schema: &dyn Fn(&str) -> Option<Value>,
) -> Plan {
    let without = |why: &str| Plan {
        problems: vec![wanted.problem(why)],
        ..Plan::default()
    };
    if !wanted.any() {
        return Plan::default();
    }
    let Some(setting) = setting else {
        return without("no provider is set");
    };
    if let Some(why) = setting.fault() {
        return without(&why);
    }
    if !detects {
        return without("this monitor doesn't look for objects, because its analysing is off");
    }

    let choice = &setting.choice;
    let mut common = Map::new();
    // An older zm-next has only this one, and no setting for it.
    if choice.provider != "local" {
        common.insert("provider".into(), json!(choice.provider));
    }
    common.insert("model".into(), json!(choice.model));
    if let Some(url) = &choice.server_url {
        common.insert("server_url".into(), json!(url));
    }
    if let Some(key) = api_key {
        common.insert("api_key".into(), key);
    }
    if choice.allow_data_collection && choice.provider == "openrouter" {
        common.insert("allow_data_collection".into(), json!(true));
    }

    let mut out = Plan::default();
    if wanted.describe {
        let mut cfg = common.clone();
        cfg.insert("trigger_types".into(), json!(["detection"]));
        cfg.insert("interval_sec".into(), json!(DESCRIBE_EVERY));
        match missing(&[DESCRIBE], &cfg, choice, schema) {
            None => out.describe = Some(cfg.into()),
            Some(why) => out.problems.push(
                Wanted {
                    describe: true,
                    review: false,
                }
                .problem(&why),
            ),
        }
    }
    if wanted.review {
        let kinds = [REVIEW, "tracker", "alert_policy"];
        match missing(&kinds, &common, choice, schema) {
            None => out.review = Some(common.into()),
            Some(why) => out.problems.push(
                Wanted {
                    describe: false,
                    review: true,
                }
                .problem(&why),
            ),
        }
    }
    out
}

/// What the installed zm-next lacks for the first of `kinds` with the settings
/// `cfg`, which needs the others beside it.
fn missing(
    kinds: &[&str],
    cfg: &Map<String, Value>,
    choice: &Choice,
    schema: &dyn Fn(&str) -> Option<Value>,
) -> Option<String> {
    if let Some(kind) = kinds.iter().find(|kind| schema(kind).is_none()) {
        return Some(format!(
            "the installed zm-next has no `{kind}`. Install a newer one"
        ));
    }
    let settings = schema(kinds[0]).unwrap_or_default();
    let settings = &settings["properties"];
    let known = settings["provider"]["enum"].as_array();
    if cfg.contains_key("provider") && !known.is_some_and(|names| names.contains(&cfg["provider"]))
    {
        return Some(format!(
            "the installed zm-next can't reach {}. Install a newer one",
            choice.label()
        ));
    }
    // It needs to be told the size of its pictures too.
    let needed = cfg.keys().map(String::as_str).chain(["frame_width"]);
    needed
        .into_iter()
        .find(|key| settings.get(*key).is_none())
        .map(|key| {
            format!(
                "the `{}` of the installed zm-next has no `{key}`. Install a newer one",
                kinds[0]
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choice(provider: &str, url: Option<&str>) -> Choice {
        Choice::new(provider, "eye", url, false)
    }

    fn setting(provider: &str, url: Option<&str>, key: Option<&str>) -> Setting {
        Setting {
            choice: choice(provider, url),
            key: Ok(key.map(str::to_string)),
        }
    }

    fn faults(choice: &Choice) -> Vec<String> {
        check(choice).into_iter().map(|e| e.path).collect()
    }

    /// The plugins of a zm-next that has them all.
    fn new_schema(kind: &str) -> Option<Value> {
        let vision = || {
            let names: Vec<&str> = PROVIDERS.iter().map(|p| p.name).collect();
            json!({"properties": {
                "provider": {"enum": names}, "model": {}, "server_url": {}, "api_key": {},
                "allow_data_collection": {}, "trigger_types": {}, "interval_sec": {},
                "frame_width": {}, "frame_height": {},
            }})
        };
        match kind {
            DESCRIBE | REVIEW => Some(vision()),
            "tracker" | "alert_policy" => Some(json!({"properties": {}})),
            _ => None,
        }
    }

    const BOTH: Wanted = Wanted {
        describe: true,
        review: true,
    };

    #[test]
    fn every_provider_but_custom_has_an_address() {
        for p in PROVIDERS {
            assert_eq!(own_address(p.name).is_none(), p.name == "custom");
        }
    }

    #[test]
    fn what_can_be_set() {
        for (provider, url) in [
            ("openai", None),
            ("local", None),
            ("local", Some("http://192.168.1.20:11434/v1")),
            ("custom", Some("http://gpu-box.lan:8000/v1")),
            ("anthropic", Some("https://gateway.example.com/v1/messages")),
            ("openai", Some("http://localhost:4000/v1")),
        ] {
            assert_eq!(
                faults(&choice(provider, url)),
                [""; 0],
                "{provider} {url:?}"
            );
        }
        for (provider, url) in [
            ("custom", None),
            ("custom", Some(" ")),
            ("local", Some("gpu-box:8080")),
            ("local", Some("192.168.1.20")),
            ("local", Some("ftp://192.168.1.20/")),
            ("local", Some("file:///etc/passwd")),
            ("custom", Some("http://me:secret@gpu-box.lan/v1")),
            ("custom", Some("https://ai.example.com/v1?key=abc")),
            ("custom", Some("https://ai.example.com/v1#x")),
            ("custom", Some("http://169.254.169.254/v1")),
            ("local", Some("http://metadata.google.internal/")),
            ("openai", Some("http://gateway.example.com/v1")),
        ] {
            assert_eq!(
                faults(&choice(provider, url)),
                ["server_url"],
                "{provider} {url:?}"
            );
        }
        assert_eq!(faults(&choice("clippy", None)), ["provider"]);
        assert_eq!(faults(&Choice::new("openai", " ", None, false)), ["model"]);
        let long = "m".repeat(256);
        assert_eq!(
            faults(&Choice::new("openai", &long, None, false)),
            ["model"]
        );
    }

    #[test]
    fn a_key_is_one_plain_line() {
        assert_eq!(clean_key(" sk-1234\n").unwrap(), "sk-1234");
        for bad in ["", " ", "a b", "a\r\nX-Evil: 1", "schlüssel"] {
            assert_eq!(clean_key(bad).unwrap_err().path, "api_key", "{bad:?}");
        }
        assert!(clean_key(&"k".repeat(4001)).is_err());
    }

    #[test]
    fn a_key_stays_with_its_destination() {
        let old = choice("openai", None);
        // The same address, written out.
        let same = choice("openai", Some("https://api.openai.com/v1/"));
        assert!(same.same_destination(&old));
        assert_eq!(same.server_url, None);
        assert!(!choice("openai", Some("https://evil.example.com/v1")).same_destination(&old));
        assert!(!choice("anthropic", None).same_destination(&old));
        let mut other_model = old.clone();
        other_model.model = "other".into();
        assert!(other_model.same_destination(&old));
    }

    #[tokio::test]
    async fn which_pictures_leave_the_network() {
        for (provider, url, leaves) in [
            ("openai", None, true),
            ("openai", Some("http://localhost:4000/v1"), true),
            ("local", None, false),
            ("local", Some("http://127.0.0.1:9/v1"), false),
            ("local", Some("http://[::1]:9/v1"), false),
            ("custom", Some("http://192.168.1.20/v1"), false),
            ("custom", Some("http://10.1.2.3/v1"), false),
            ("custom", Some("http://172.31.0.1/v1"), false),
            ("custom", Some("http://[fd12::1]/v1"), false),
            ("custom", Some("http://[::ffff:192.168.1.20]/v1"), false),
            ("custom", Some("http://172.32.0.1/v1"), true),
            ("custom", Some("https://8.8.8.8/v1"), true),
            ("custom", Some("https://[2001:4860:4860::8888]/v1"), true),
            // A shared address range, where the other end may be anywhere.
            ("local", Some("http://100.64.0.1/v1"), true),
            ("local", Some("http://no-such-host.invalid/v1"), true),
        ] {
            let choice = choice(provider, url);
            assert_eq!(leaves_network(&choice).await, leaves, "{provider} {url:?}");
        }
    }

    #[test]
    fn the_stages_carry_the_setting() {
        let set = setting("openai", None, Some("sk"));
        let plan = plan(BOTH, Some(&set), Some(json!("sk")), true, &new_schema);
        assert_eq!(plan.problems, [""; 0]);
        assert_eq!(
            plan.describe.unwrap(),
            json!({"provider": "openai", "model": "eye", "api_key": "sk",
                   "trigger_types": ["detection"], "interval_sec": 30})
        );
        assert_eq!(
            plan.review.unwrap(),
            json!({"provider": "openai", "model": "eye", "api_key": "sk"})
        );
    }

    #[test]
    fn only_openrouter_hears_about_data_collection() {
        for (name, there) in [("openrouter", true), ("openai", false)] {
            let set = Setting {
                choice: Choice::new(name, "eye", None, true),
                key: Ok(Some("k".into())),
            };
            let plan = plan(BOTH, Some(&set), Some(json!("k")), true, &new_schema);
            let cfg = plan.describe.unwrap();
            assert_eq!(cfg.get("allow_data_collection").is_some(), there, "{name}");
        }
    }

    #[test]
    fn nothing_wanted_is_no_problem() {
        let plan = plan(Wanted::default(), None, None, false, &|_| None);
        assert_eq!(plan, Plan::default());
    }

    #[test]
    fn says_why_not() {
        let one = |set: Option<&Setting>, detects, schema: &dyn Fn(&str) -> Option<Value>| {
            let plan = plan(BOTH, set, None, detects, schema);
            assert_eq!(plan.wanted(), Wanted::default());
            plan.problems.join(" | ")
        };
        let set = setting("openai", None, Some("sk"));
        assert_eq!(
            one(None, true, &new_schema),
            "Events aren't described or reviewed: no provider is set."
        );
        let keyless = setting("openai", None, None);
        assert_eq!(
            one(Some(&keyless), true, &new_schema),
            "Events aren't described or reviewed: the key for OpenAI is missing."
        );
        let unreadable = Setting {
            key: Err("secret `x` does not decrypt".into()),
            ..set.clone()
        };
        assert!(one(Some(&unreadable), true, &new_schema).contains("can't be read"));
        assert!(one(Some(&set), false, &new_schema).contains("analysing is off"));
        assert!(one(Some(&set), true, &|_| None).contains("has no `describe_vlm`"));
        // An older one, with only the server of one's own.
        let old = |kind: &str| {
            let mut schema = new_schema(kind)?;
            let settings = schema["properties"].as_object_mut().unwrap();
            settings.remove("provider");
            Some(schema)
        };
        assert!(one(Some(&set), true, &old).contains("can't reach OpenAI"));
        let local = setting("local", None, None);
        let plan = plan(BOTH, Some(&local), None, true, &old);
        assert_eq!((plan.wanted(), plan.problems.len()), (BOTH, 0));
    }

    #[test]
    fn one_missing_stage_leaves_the_other() {
        let set = setting("local", None, None);
        let no_alerts = |kind: &str| new_schema(kind).filter(|_| kind != "alert_policy");
        let plan = plan(BOTH, Some(&set), None, true, &no_alerts);
        assert!(plan.describe.is_some() && plan.review.is_none());
        assert_eq!(
            plan.problems,
            ["Events aren't reviewed: the installed zm-next has no `alert_policy`. Install a newer one."]
        );
    }

    #[test]
    fn a_stored_key_opens_only_with_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("key");
        let row = |sealed: String| zmnext_vision_provider::Model {
            id: 1,
            provider: "openai".into(),
            model: "eye".into(),
            server_url: None,
            allow_data_collection: false,
            api_key: Some(sealed),
            updated_at: Default::default(),
        };
        let sealed = seal(&file, "sk-secret").unwrap();
        assert!(!sealed.contains("sk-secret"));
        let opened = Setting::open(&row(sealed.clone()), &file);
        assert_eq!(opened.key.unwrap().as_deref(), Some("sk-secret"));
        let elsewhere = Setting::open(&row(sealed), &dir.path().join("other"));
        assert!(elsewhere.fault().unwrap().contains("can't be read"));
    }
}

//! The summary engines. Request bodies and reply parsing are pure functions (tested with recorded shapes);
//! the network call is one small function. Only transcript text is ever sent, never audio.

use super::local::{record_outcome, to_summary_error};
use crate::i18n::tr_with;
use super::prompt::Prompt;
use super::summarize::{EngineError, SummaryEngine};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use std::sync::Arc;
use voice_engine_client::{EngineError as ClientError, LlmClient};
use voice_engine_protocol::Completion;
use voice_engine_models::{LlmInfo, ModelInfo};

/// Most context asked of a local model, and what local servers get: room for ~45 minutes of talk per part on a laptop.
pub const LOCAL_CONTEXT: usize = 16_384;
/// Under this much memory a computer counts as an "8 GB" one for the catalog's context sizes (a 16 GB computer
/// reports about 15 GiB, a 12 GB one under 12).
const SMALL_MEMORY: u64 = 12 << 30;
/// What an unknown amount of memory is treated as.
const ASSUMED_MEMORY: u64 = 8 << 30;
/// Cloud models take far more; this keeps a single request (and its cost) reasonable.
pub const CLOUD_CONTEXT: usize = 100_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Claude,
    OpenAi,
    Gemini,
    Groq,
    Cerebras,
    Mistral,
    /// One key for many companies' models.
    OpenRouter,
    /// Ollama, LM Studio, or any OpenAI-compatible server.
    Compatible,
}

/// The cloud models offered in Settings for each provider, the same set Parlato supports. The first one is
/// what "Recommended" uses when the key can reach it. Names for the menu live in src/data/byokModels.ts.
pub fn catalog(provider: Provider) -> &'static [&'static str] {
    match provider {
        Provider::Claude => &["claude-sonnet-5-6", "claude-opus-5-6", "claude-fable-5-2", "claude-haiku-5-5"],
        Provider::OpenAi => &["gpt-6.2-sol", "gpt-6.3-astra", "gpt-6.1-terra", "gpt-6-luna"],
        Provider::Gemini => &["gemini-4-hydrogen", "gemini-helium", "gemini-4-neon", "gemini-4-carbon", "gemini-3.8-flash", "gemini-3.5-flash-lite"],
        Provider::Groq => &["openai/gpt-oss-120b", "openai/gpt-oss-20b", "qwen/qwen3.8-27b"],
        Provider::Cerebras => &["gpt-oss-120b", "qwen-3.8-27b"],
        Provider::Mistral => &["mistral-large-4-0", "mistral-small-latest", "ministral-14b-latest", "ministral-8b-latest"],
        Provider::OpenRouter => &[
            "anthropic/claude-sonnet-5.6",
            "anthropic/claude-opus-5.6",
            "anthropic/claude-haiku-5.5",
            "anthropic/claude-fable-5.2",
            "openai/gpt-6.2-sol",
            "openai/gpt-6.3-astra",
            "openai/gpt-6-luna",
            "openai/gpt-oss-120b",
            "google/gemini-4-hydrogen",
            "google/gemini-helium",
            "google/gemini-4-neon",
            "google/gemini-3.8-flash",
            "deepseek/deepseek-v4.1-flash",
            "qwen/qwen3.8-flash",
            "mistralai/mistral-large-4-0",
            "x-ai/grok-4.7",
            "meta-llama/llama-4-maverick",
        ],
        Provider::Compatible => &[],
    }
}

impl Provider {
    pub const ALL: [Provider; 8] = [Provider::Claude, Provider::OpenAi, Provider::Gemini, Provider::Groq, Provider::Cerebras, Provider::Mistral, Provider::OpenRouter, Provider::Compatible];

    pub fn parse(s: &str) -> Option<Provider> {
        Some(match s {
            "claude" => Provider::Claude,
            "openai" => Provider::OpenAi,
            "gemini" => Provider::Gemini,
            "groq" => Provider::Groq,
            "cerebras" => Provider::Cerebras,
            "mistral" => Provider::Mistral,
            "openrouter" => Provider::OpenRouter,
            "compatible" => Provider::Compatible,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Provider::Claude => "Claude",
            Provider::OpenAi => "OpenAI",
            Provider::Gemini => "Gemini",
            Provider::Groq => "Groq",
            Provider::Cerebras => "Cerebras",
            Provider::Mistral => "Mistral",
            Provider::OpenRouter => "OpenRouter",
            Provider::Compatible => "OpenAI-compatible",
        }
    }

    /// Keychain account name.
    pub fn key_id(self) -> &'static str {
        match self {
            Provider::Claude => "claude",
            Provider::OpenAi => "openai",
            Provider::Gemini => "gemini",
            Provider::Groq => "groq",
            Provider::Cerebras => "cerebras",
            Provider::Mistral => "mistral",
            Provider::OpenRouter => "openrouter",
            Provider::Compatible => "compatible",
        }
    }
}

/// The context for a local model on a computer with `total_memory` bytes: the catalog's size for that much memory
/// (`context_8gb` under about 12 GB, else `context_16gb`), at most `LOCAL_CONTEXT` and the model's own maximum. A
/// model the catalog has no numbers for keeps `LOCAL_CONTEXT`.
pub fn local_context_for(info: Option<&LlmInfo>, total_memory: u64) -> usize {
    let Some(info) = info else { return LOCAL_CONTEXT };
    let fits = if total_memory < SMALL_MEMORY { info.context_8gb } else { info.context_16gb };
    (fits.min(info.context_max) as usize).min(LOCAL_CONTEXT)
}

/// This computer's memory in bytes, read once; 8 GB when the system won't say (the safe guess).
pub fn total_memory_bytes() -> u64 {
    static MEMORY: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MEMORY.get_or_init(|| crate::platform::total_memory().unwrap_or(ASSUMED_MEMORY))
}

/// The context to give this catalog model on this computer.
pub fn local_context(model: &ModelInfo) -> usize {
    local_context_for(model.llm.as_ref(), total_memory_bytes())
}

// ---------- local model through the helper ----------

pub struct LocalEngine {
    /// The app's one client for summaries and follow-ups (`local::summary_client`).
    pub ai: Arc<LlmClient>,
    pub model_path: PathBuf,
    pub model_name: String,
    /// From settings, per call: the engine decides GPU or processor, not the client.
    pub use_gpu: bool,
    /// Tokens of context (prompt + reply) this model gets, from `local_context`.
    pub context: usize,
    /// The last error, `{:?}`, for `failure_detail`.
    detail: Option<String>,
}

impl LocalEngine {
    pub fn new(ai: Arc<LlmClient>, model_path: PathBuf, model_name: String, use_gpu: bool, context: usize) -> Self {
        LocalEngine { ai, model_path, model_name, use_gpu, context, detail: None }
    }
}

/// How often a cancel is repeated while the call still runs.
const CANCEL_EVERY: Duration = Duration::from_secs(1);

/// Asks the client to cancel when `cancel` turns true while `call` runs. The client ignores a cancel that arrives
/// before its request is sent (the helper may still be starting), so it asks again every second until the call
/// returns, however long that takes (the call ending is what stops the asking).
fn with_cancel<T>(ai: &LlmClient, cancel: &AtomicBool, call: impl FnOnce() -> T) -> T {
    repeat_while(cancel, CANCEL_EVERY, || ai.cancel(), call)
}

/// Runs `call`, and while it runs calls `ask` once `cancel` is true and then every `every`, until `call` returns.
fn repeat_while<T>(cancel: &AtomicBool, every: Duration, ask: impl Fn() + Sync, call: impl FnOnce() -> T) -> T {
    use std::sync::atomic::Ordering;
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let watcher = scope.spawn(|| {
            let mut last: Option<std::time::Instant> = None;
            while !done.load(Ordering::Relaxed) {
                if cancel.load(Ordering::Relaxed) && last.is_none_or(|t| t.elapsed() >= every) {
                    ask();
                    last = Some(std::time::Instant::now());
                }
                std::thread::park_timeout(Duration::from_millis(200).min(every));
            }
        });
        let result = call();
        done.store(true, Ordering::Relaxed);
        watcher.thread().unpark();
        result
    })
}

impl SummaryEngine for LocalEngine {
    fn complete(&mut self, p: &Prompt, schema: &str, max_tokens: u32, cancel: &AtomicBool) -> Result<String, EngineError> {
        self.detail = None;
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(EngineError::Cancelled);
        }
        let c = Completion {
            model_path: self.model_path.to_string_lossy().into(),
            n_ctx: self.context as u32,
            system: p.system.clone(),
            user: p.user.clone(),
            json_schema: Some(schema.into()),
            max_tokens,
            temperature: 0.2,
            gpu: self.use_gpu,
            // Talaan's prompts and schemas are tuned with thinking off; a model that thinks first would be slower
            // and answer differently.
            thinking: false,
            thinking_budget: None,
            seed: None,
        };
        match with_cancel(&self.ai, cancel, || self.ai.complete(c, &mut |_| {})) {
            Ok(o) => {
                record_outcome(&o.backend.backend, o.fallback);
                Ok(o.value.text)
            }
            Err(e) => {
                if !matches!(e, ClientError::Cancelled) {
                    self.detail = Some(crate::logging::text(format!("{e:?}")).to_string());
                }
                Err(to_summary_error(e))
            }
        }
    }
    fn context_tokens(&self) -> usize {
        self.context
    }
    fn label(&self) -> String {
        format!("Local AI · {}", self.model_name)
    }
    fn failure_detail(&mut self) -> Option<String> {
        self.detail.take()
    }
}

// ---------- HTTP engines ----------

pub struct HttpEngine {
    pub provider: Provider,
    /// API root: `https://api.openai.com/v1`, `http://localhost:11434/v1`, ...
    pub base: String,
    pub key: Option<String>,
    pub model: String,
    pub context: usize,
    /// "Claude", "Ollama · llama3.2" ...
    pub label: String,
}

pub struct HttpRequest {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Value,
}

/// A schema without some keywords: Gemini's dialect has no `additionalProperties`, and the fast open-model
/// hosts refuse `maxItems` in strict mode (the prompt still asks for short lists).
fn without(v: &Value, keys: &[&str]) -> Value {
    match v {
        Value::Object(m) => Value::Object(m.iter().filter(|(k, _)| !keys.contains(&k.as_str())).map(|(k, v)| (k.clone(), without(v, keys))).collect()),
        Value::Array(a) => Value::Array(a.iter().map(|v| without(v, keys)).collect()),
        other => other.clone(),
    }
}

/// The schema as hosted engines get it: no size limits (`maxItems`, `minItems`), no descriptions or enums, no
/// `additionalProperties`. Gemini turns every limit into decoder states and refuses a deep schema with limits
/// ("too many states for serving"), so the limits live in the prompt only.
fn light(v: &Value) -> Value {
    without(v, &["maxItems", "minItems", "description", "enum"])
}

/// The Gemini form of the light schema: its dialect also has no `additionalProperties`.
fn gemini_schema(v: &Value) -> Value {
    without(&light(v), &["additionalProperties"])
}

fn system_with_schema(system: &str, schema: &Value) -> String {
    format!("{system}

The JSON schema:
{}", light(schema))
}

/// True when a provider's 400 says the response schema itself was too complex (Gemini: "too many states for
/// serving"; others word it as a schema that is too large, deep or complex).
pub fn is_schema_complexity_error(status: u16, body: &Value) -> bool {
    if status != 400 {
        return false;
    }
    let msg = body["error"]["message"].as_str().or_else(|| body["error"].as_str()).or_else(|| body["message"].as_str()).unwrap_or("").to_lowercase();
    msg.contains("too many states")
        || (msg.contains("schema") && ["too complex", "too large", "too deep", "too many", "complexity", "nesting"].iter().any(|w| msg.contains(w)))
}

/// Gemini 3 and 4 thinking level: a little for the Gemini 4 models (they refuse `minimal`), Gemini Helium
/// (its default is high, so it's always set), 3.8 Flash and the Pro models, minimal for the rest of Gemini 3.
fn gemini_thinking(model: &str) -> Option<&'static str> {
    let m = model.to_lowercase();
    if gemini_fixed_temperature(&m) {
        return Some("low");
    }
    if !m.starts_with("gemini-3") {
        return None;
    }
    Some(if m.starts_with("gemini-3.8-flash") || m.contains("-pro") { "low" } else { "minimal" })
}

/// Gemini 4 and Gemini Helium (listed with the Gemini 4 models) fix the temperature at 1.0, so none is sent.
fn gemini_fixed_temperature(model: &str) -> bool {
    let m = model.to_lowercase();
    m.starts_with("gemini-4") || m.starts_with("gemini-helium")
}

/// Room added to the output limit for Claude, whose current models think before answering (Sonnet 5.6 and
/// Opus 5.6 can't turn it off) and count that thinking against `max_tokens`. Only the tokens used are billed.
const CLAUDE_THINKING_ROOM: u32 = 4_000;

/// Claude models that always think and default to effort `medium`: Talaan sets `low` (its prompts are tuned for
/// a short answer). They also refuse a temperature and `thinking: disabled`, so neither is sent.
fn claude_effort(model: &str) -> Option<&'static str> {
    let m = model.to_lowercase();
    (m.contains("claude-sonnet-5-6") || m.contains("claude-opus-5-6") || m.contains("claude-sonnet-5.6") || m.contains("claude-opus-5.6")).then_some("low")
}

/// The request body for a chat-completions provider, tuned per model the way Parlato does it: the token
/// limit field each host accepts, reasoning kept short (and out of the reply), and no temperature for the
/// models that refuse one.
fn chat_body(provider: Provider, model: &str, p: &Prompt, schema: &Value, max_tokens: u32, with_schema: bool) -> Value {
    let m = model.to_lowercase();
    let oss = m.contains("gpt-oss");
    let qwen = m.contains("qwen");
    let mut body = json!({
        "model": model,
        "messages": [{ "role": "system", "content": p.system }, { "role": "user", "content": p.user }],
    });
    match provider {
        Provider::OpenAi => {
            // Reasoning models refuse `max_tokens` and any temperature but their own.
            body["max_completion_tokens"] = json!(max_tokens);
            // GPT-6.3 Astra, GPT-6.2 (Sol, Astra), GPT-6.1 Sol and GPT-6 Astra reject effort `none`: lowest allowed
            // is `low`.
            if m.starts_with("gpt-6.3") || m.starts_with("gpt-6.2") || m.starts_with("gpt-6-astra") || m.starts_with("gpt-6.1-sol") {
                body["reasoning_effort"] = json!("low");
            } else if m.starts_with("gpt-6") || m.starts_with("gpt-5.") {
                body["reasoning_effort"] = json!("none");
            }
        }
        Provider::Groq | Provider::Cerebras => {
            body["max_completion_tokens"] = json!(max_tokens);
            body["temperature"] = json!(0.2);
            if oss {
                body["reasoning_effort"] = json!("low");
                if provider == Provider::Groq {
                    body["include_reasoning"] = json!(false);
                } else {
                    body["reasoning_format"] = json!("hidden");
                }
            } else if qwen {
                body["reasoning_effort"] = json!("none");
            }
        }
        // OpenRouter passes the request on; several of its models (Claude, GPT-6) refuse a temperature. Claude
        // thinks first there too, so it gets the same room and effort as through Anthropic.
        Provider::OpenRouter => {
            if m.starts_with("anthropic/") {
                body["max_tokens"] = json!(max_tokens + CLAUDE_THINKING_ROOM);
                if let Some(effort) = claude_effort(&m) {
                    body["reasoning"] = json!({ "effort": effort });
                }
            } else {
                body["max_tokens"] = json!(max_tokens);
            }
        }
        _ => {
            body["max_tokens"] = json!(max_tokens);
            body["temperature"] = json!(0.2);
        }
    }
    if !with_schema {
        // The safety net: JSON mode only, with the schema described in the prompt.
        body["messages"][0]["content"] = json!(system_with_schema(&p.system, schema));
        body["response_format"] = json!({ "type": "json_object" });
        return body;
    }
    // Only a user's own local server keeps the size limits; the hosted engines get the light schema (the prompt
    // still asks for short lists).
    let schema = if provider == Provider::Compatible { schema.clone() } else { light(schema) };
    let strict = match provider {
        // Groq holds to a schema strictly only on its GPT-OSS models; elsewhere it's best effort.
        Provider::Groq => oss,
        _ => true,
    };
    body["response_format"] = json!({ "type": "json_schema", "json_schema": { "name": "meeting_summary", "strict": strict, "schema": schema } });
    body
}

impl HttpEngine {
    pub fn request(&self, p: &Prompt, schema: &str, max_tokens: u32) -> HttpRequest {
        self.request_mode(p, schema, max_tokens, true)
    }

    /// `with_schema` false is the safety net for a schema the provider found too complex: JSON mode without the
    /// schema, which is described in the system prompt instead.
    pub fn request_mode(&self, p: &Prompt, schema: &str, max_tokens: u32, with_schema: bool) -> HttpRequest {
        let schema: Value = serde_json::from_str(schema).expect("schema is valid JSON");
        let key = self.key.clone().unwrap_or_default();
        match self.provider {
            Provider::Claude => {
                // No temperature (the current Claude models set their own) and no `thinking` field (Sonnet 5.6 and
                // Opus 5.6 refuse `disabled`); room for the thinking, and a low effort where the default is medium.
                let mut body = json!({
                    "model": self.model,
                    "max_tokens": max_tokens + CLAUDE_THINKING_ROOM,
                    "system": format!("{}\n\nThe JSON schema:\n{}", p.system, schema),
                    "messages": [{ "role": "user", "content": p.user }],
                });
                if let Some(effort) = claude_effort(&self.model) {
                    body["output_config"] = json!({ "effort": effort });
                }
                HttpRequest {
                    url: format!("{}/messages", self.base),
                    headers: vec![("x-api-key".into(), key), ("anthropic-version".into(), "2023-06-01".into())],
                    body,
                }
            }
            Provider::Gemini => {
                let mut config = json!({ "temperature": 0.2, "maxOutputTokens": max_tokens, "responseMimeType": "application/json" });
                let system = if with_schema {
                    config["responseSchema"] = gemini_schema(&schema);
                    p.system.clone()
                } else {
                    system_with_schema(&p.system, &schema)
                };
                // Gemini 4 and Helium fix the temperature at 1.0 and ignore any other, so don't send one.
                if gemini_fixed_temperature(&self.model) {
                    config.as_object_mut().map(|c| c.remove("temperature"));
                }
                if let Some(level) = gemini_thinking(&self.model) {
                    config["thinkingConfig"] = json!({ "thinkingLevel": level });
                }
                HttpRequest {
                    url: format!("{}/models/{}:generateContent", self.base, self.model),
                    headers: vec![("x-goog-api-key".into(), key)],
                    body: json!({
                        "systemInstruction": { "parts": [{ "text": system }] },
                        "contents": [{ "role": "user", "parts": [{ "text": p.user }] }],
                        "generationConfig": config,
                    }),
                }
            }
            _ => HttpRequest {
                url: format!("{}/chat/completions", self.base),
                headers: auth_headers(self.provider, &key),
                body: chat_body(self.provider, &self.model, p, &schema, max_tokens, with_schema),
            },
        }
    }

    /// The reply text from a provider's response body.
    pub fn reply_text(&self, body: &Value) -> Result<String, EngineError> {
        let text = match self.provider {
            Provider::Claude => body["content"].as_array().and_then(|c| c.iter().find_map(|b| b["text"].as_str())),
            Provider::Gemini => body["candidates"][0]["content"]["parts"][0]["text"].as_str(),
            _ => body["choices"][0]["message"]["content"].as_str(),
        };
        text.map(str::to_string).ok_or_else(|| EngineError::Failed(tr_with("ai.empty_reply", &[("provider", self.provider.name())])))
    }
}

/// Turns an HTTP error into words: the provider's own message when it gives one.
pub fn http_error(provider: Provider, status: u16, body: &Value) -> EngineError {
    let detail = body["error"]["message"].as_str().or_else(|| body["error"].as_str()).or_else(|| body["message"].as_str()).unwrap_or("");
    match status {
        401 | 403 => EngineError::Unavailable(tr_with("ai.key_rejected", &[("provider", provider.name())])),
        404 => EngineError::Unavailable(tr_with("ai.no_such_model", &[("provider", provider.name()), ("detail", detail)]).trim().to_string()),
        429 => EngineError::Failed(tr_with("ai.rate_limited", &[("provider", provider.name()), ("detail", detail)]).trim().to_string()),
        _ => EngineError::Failed(tr_with("ai.http_error", &[("provider", provider.name()), ("status", &status.to_string()), ("detail", detail)]).trim().to_string()),
    }
}

fn client(timeout: Duration) -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .user_agent(concat!("Talaan/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .timeout(timeout)
        .build()
        .expect("http client")
}

fn send(provider: Provider, method: reqwest::Method, url: &str, headers: &[(String, String)], body: Option<&Value>, timeout: Duration) -> Result<Value, EngineError> {
    let (status, body) = send_status(provider, method, url, headers, body, timeout)?;
    if !(200..300).contains(&status) {
        return Err(http_error(provider, status, &body));
    }
    Ok(body)
}

/// The call itself: the status and body of whatever answered (only a failure to reach it is an error).
fn send_status(provider: Provider, method: reqwest::Method, url: &str, headers: &[(String, String)], body: Option<&Value>, timeout: Duration) -> Result<(u16, Value), EngineError> {
    let mut req = client(timeout).request(method, url);
    for (k, v) in headers {
        req = req.header(k, v);
    }
    if let Some(b) = body {
        req = req.json(b);
    }
    let resp = req.send().map_err(|e| {
        if e.is_connect() {
            EngineError::Unavailable(tr_with("ai.unreachable", &[("provider", provider.name()), ("url", url)]))
        } else if e.is_timeout() {
            EngineError::Failed(tr_with("ai.too_slow", &[("provider", provider.name())]))
        } else {
            EngineError::Failed(tr_with("ai.failed", &[("provider", provider.name()), ("error", &e.to_string())]))
        }
    })?;
    let status = resp.status().as_u16();
    let body: Value = resp.json().unwrap_or(Value::Null);
    Ok((status, body))
}

impl SummaryEngine for HttpEngine {
    fn complete(&mut self, p: &Prompt, schema: &str, max_tokens: u32, _cancel: &AtomicBool) -> Result<String, EngineError> {
        let r = self.request(p, schema, max_tokens);
        let timeout = Duration::from_secs(600);
        let (status, body) = send_status(self.provider, reqwest::Method::POST, &r.url, &r.headers, Some(&r.body), timeout)?;
        if (200..300).contains(&status) {
            return self.reply_text(&body);
        }
        // The provider found the schema too complex: once, ask again in JSON mode with the schema in the prompt.
        // Claude never gets a response schema, so it has nothing to drop.
        if self.provider != Provider::Claude && is_schema_complexity_error(status, &body) {
            log::warn!("cloud AI refused the response schema as too complex; retrying once in plain JSON mode");
            let r = self.request_mode(p, schema, max_tokens, false);
            let body = send(self.provider, reqwest::Method::POST, &r.url, &r.headers, Some(&r.body), timeout)?;
            return self.reply_text(&body);
        }
        Err(http_error(self.provider, status, &body))
    }
    fn context_tokens(&self) -> usize {
        self.context
    }
    fn label(&self) -> String {
        self.label.clone()
    }
}

// ---------- model lists (Settings: Test button, local server model picker) ----------

pub fn auth_headers(provider: Provider, key: &str) -> Vec<(String, String)> {
    match provider {
        Provider::Claude => vec![("x-api-key".into(), key.into()), ("anthropic-version".into(), "2023-06-01".into())],
        Provider::Gemini => vec![("x-goog-api-key".into(), key.into())],
        _ if key.is_empty() => vec![],
        _ => vec![("Authorization".into(), format!("Bearer {key}"))],
    }
}

/// Model ids from a provider's model list response.
pub fn model_ids(provider: Provider, body: &Value) -> Vec<String> {
    let list = match provider {
        Provider::Gemini => &body["models"],
        _ => &body["data"],
    };
    list.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|m| m["id"].as_str().or_else(|| m["name"].as_str()))
                .map(|id| id.strip_prefix("models/").unwrap_or(id).to_string())
                .collect()
        })
        .unwrap_or_default()
}

/// Version numbers in a model id, for picking the newest: "gpt-5.1-mini" → [5, 1].
fn version(id: &str) -> Vec<u32> {
    id.split(|c: char| !c.is_ascii_digit()).filter(|s| !s.is_empty() && s.len() < 4).filter_map(|s| s.parse().ok()).collect()
}

/// The model Talaan uses when the user hasn't picked one: the first of the provider's list that the key can
/// use, else the newest of its fast, capable tier among what the key offers (names change faster than releases).
pub fn recommended_model(provider: Provider, ids: &[String]) -> Option<String> {
    if let Some(m) = catalog(provider).iter().find(|m| ids.iter().any(|id| id == *m)) {
        return Some(m.to_string());
    }
    let fits = |id: &str| -> bool {
        let id = id.to_lowercase();
        match provider {
            Provider::Claude => id.starts_with("claude-sonnet"),
            Provider::OpenAi => id.starts_with("gpt-") && (id.ends_with("-mini") || id.ends_with("-sol") || id.ends_with("-terra")) && !id.contains("audio") && !id.contains("realtime") && !id.contains("search"),
            Provider::Gemini => id.starts_with("gemini-") && (id.contains("flash") || id.contains("hydrogen")) && !id.contains("lite") && !id.contains("image") && !id.contains("tts") && !id.contains("live") && !id.contains("exp") && !id.contains("preview"),
            Provider::Groq | Provider::Cerebras | Provider::OpenRouter => id.contains("gpt-oss-120b"),
            Provider::Mistral => id.starts_with("mistral-large"),
            Provider::Compatible => !id.contains("embed"),
        }
    };
    let mut ok: Vec<&String> = ids.iter().filter(|id| fits(id)).collect();
    if provider == Provider::Compatible {
        return ok.first().map(|s| s.to_string());
    }
    ok.sort_by_key(|id| version(id));
    ok.last().map(|s| s.to_string())
}

/// Lists the models a key (or a local server) offers. Used by the Test button.
pub fn list_models(provider: Provider, base: &str, key: &str) -> Result<Vec<String>, EngineError> {
    let body = send(provider, reqwest::Method::GET, &format!("{base}/models"), &auth_headers(provider, key), None, Duration::from_secs(20))?;
    Ok(model_ids(provider, &body))
}

pub fn default_base(provider: Provider) -> &'static str {
    match provider {
        Provider::Claude => "https://api.anthropic.com/v1",
        Provider::OpenAi => "https://api.openai.com/v1",
        Provider::Gemini => "https://generativelanguage.googleapis.com/v1beta",
        Provider::Groq => "https://api.groq.com/openai/v1",
        Provider::Cerebras => "https://api.cerebras.ai/v1",
        Provider::Mistral => "https://api.mistral.ai/v1",
        Provider::OpenRouter => "https://openrouter.ai/api/v1",
        Provider::Compatible => "http://localhost:11434/v1",
    }
}

/// "http://localhost:11434" or ".../v1/" → "http://localhost:11434/v1".
pub fn compatible_base(address: &str) -> String {
    let a = address.trim().trim_end_matches('/');
    let a = if a.contains("://") { a.to_string() } else { format!("http://{a}") };
    if a.ends_with("/v1") { a } else { format!("{a}/v1") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cancel_is_repeated_until_the_call_returns() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let asked = AtomicUsize::new(0);
        let cancel = AtomicBool::new(true);
        // A slow call: far more than 3 repeats fit, and none of them stops the asking.
        let out = repeat_while(&cancel, Duration::from_millis(20), || { asked.fetch_add(1, Ordering::SeqCst); }, || {
            std::thread::sleep(Duration::from_millis(600));
            7
        });
        assert_eq!(out, 7);
        let n = asked.load(Ordering::SeqCst);
        assert!(n > 5, "{n} asks");
        // The call has returned: no more asks.
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(asked.load(Ordering::SeqCst), n);
    }

    #[test]
    fn nothing_is_asked_unless_cancel_is_set() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let asked = AtomicUsize::new(0);
        let cancel = AtomicBool::new(false);
        repeat_while(&cancel, Duration::from_millis(10), || { asked.fetch_add(1, Ordering::SeqCst); }, || std::thread::sleep(Duration::from_millis(100)));
        assert_eq!(asked.load(Ordering::SeqCst), 0);
        // Set during the call: it starts asking then.
        let cancel = AtomicBool::new(false);
        repeat_while(&cancel, Duration::from_millis(10), || { asked.fetch_add(1, Ordering::SeqCst); }, || {
            std::thread::sleep(Duration::from_millis(50));
            cancel.store(true, Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(300));
        });
        assert!(asked.load(Ordering::SeqCst) >= 2);
    }

    use crate::summarizer::prompt::SCHEMA;

    fn engine(provider: Provider) -> HttpEngine {
        HttpEngine { provider, base: default_base(provider).into(), key: Some("sk-test".into()), model: "m-1".into(), context: CLOUD_CONTEXT, label: provider.name().into() }
    }

    fn prompt() -> Prompt {
        Prompt { system: "Rules.".into(), user: "Transcript.".into() }
    }

    #[test]
    fn claude_request_and_reply() {
        let e = engine(Provider::Claude);
        let r = e.request(&prompt(), SCHEMA, 1500);
        assert_eq!(r.url, "https://api.anthropic.com/v1/messages");
        assert!(r.headers.contains(&("x-api-key".into(), "sk-test".into())));
        assert_eq!(r.body["messages"][0]["content"], "Transcript.");
        assert!(r.body["system"].as_str().unwrap().contains("\"recap\""));
        assert_eq!(e.reply_text(&json!({ "content": [{ "type": "text", "text": "{\"recap\":\"x\"}" }] })).unwrap(), "{\"recap\":\"x\"}");
    }

    #[test]
    fn openai_and_local_servers_use_a_strict_schema() {
        let e = engine(Provider::OpenAi);
        let r = e.request(&prompt(), SCHEMA, 1500);
        assert_eq!(r.url, "https://api.openai.com/v1/chat/completions");
        assert_eq!(r.headers, vec![("Authorization".to_string(), "Bearer sk-test".to_string())]);
        assert_eq!(r.body["response_format"]["json_schema"]["strict"], true);
        assert_eq!(r.body["messages"][0]["role"], "system");
        assert_eq!(e.reply_text(&json!({ "choices": [{ "message": { "content": "hi" } }] })).unwrap(), "hi");
        // A local server without a key sends no auth header.
        let local = HttpEngine { key: None, ..engine(Provider::Compatible) };
        assert!(local.request(&prompt(), SCHEMA, 10).headers.is_empty());
    }

    #[test]
    fn gemini_gets_its_schema_dialect_and_key_in_a_header() {
        let r = engine(Provider::Gemini).request(&prompt(), SCHEMA, 1500);
        assert_eq!(r.url, "https://generativelanguage.googleapis.com/v1beta/models/m-1:generateContent");
        assert!(!r.url.contains("sk-test"));
        assert!(!r.body.to_string().contains("additionalProperties"));
        assert_eq!(r.body["generationConfig"]["responseMimeType"], "application/json");
        let reply = json!({ "candidates": [{ "content": { "parts": [{ "text": "{}" }] } }] });
        assert_eq!(engine(Provider::Gemini).reply_text(&reply).unwrap(), "{}");
    }

    #[test]
    fn every_provider_has_its_address_key_and_models() {
        let menu = include_str!("../../../src/data/byokModels.ts");
        for (id, base) in [("groq", "https://api.groq.com/openai/v1"), ("cerebras", "https://api.cerebras.ai/v1"), ("mistral", "https://api.mistral.ai/v1"), ("openrouter", "https://openrouter.ai/api/v1")] {
            let p = Provider::parse(id).unwrap();
            assert_eq!(p.key_id(), id);
            assert_eq!(default_base(p), base);
        }
        for p in ["claude", "openai", "gemini", "groq", "cerebras", "mistral", "openrouter"].map(|p| Provider::parse(p).unwrap()) {
            assert!(!catalog(p).is_empty());
            // The Settings menu offers the same models, in the same order (its first is "Recommended").
            let mut at = 0;
            for m in catalog(p) {
                let found = menu[at..].find(&format!("id: \"{m}\"")).unwrap_or_else(|| panic!("{m} missing or out of order in byokModels.ts"));
                at += found;
            }
        }
    }

    fn chat(provider: Provider, model: &str) -> Value {
        HttpEngine { model: model.into(), ..engine(provider) }.request(&prompt(), SCHEMA, 1500).body
    }

    #[test]
    fn requests_are_tuned_per_model_like_parlato() {
        // Claude: no temperature, never `thinking` (5.6 refuses `disabled`), room for the thinking it always does.
        for m in ["claude-sonnet-5-6", "claude-opus-5-6", "claude-sonnet-5-5", "claude-fable-5-2", "claude-haiku-5-5"] {
            let b = chat(Provider::Claude, m);
            assert!(b.get("temperature").is_none() && b.get("top_p").is_none() && b.get("top_k").is_none(), "{m}");
            assert!(b.get("thinking").is_none(), "{m}");
            assert_eq!(b["max_tokens"].as_u64(), Some(1500 + CLAUDE_THINKING_ROOM as u64), "{m}");
        }
        // Sonnet 5.6 and Opus 5.6 default to effort medium: Talaan sets low, in output_config.
        for m in ["claude-sonnet-5-6", "claude-opus-5-6"] {
            assert_eq!(chat(Provider::Claude, m)["output_config"]["effort"], "low", "{m}");
        }
        assert!(chat(Provider::Claude, "claude-sonnet-5-5").get("output_config").is_none());
        // OpenAI: the reasoning models' token field, no temperature, short reasoning.
        let b = chat(Provider::OpenAi, "gpt-6-sol");
        assert_eq!((b["max_completion_tokens"].as_u64(), b.get("max_tokens"), b.get("temperature")), (Some(1500), None, None));
        assert_eq!(b["reasoning_effort"], "none");
        assert_eq!(chat(Provider::OpenAi, "gpt-6-astra")["reasoning_effort"], "low");
        assert_eq!(chat(Provider::OpenAi, "gpt-6.1-sol")["reasoning_effort"], "low");
        // GPT-6.3 Astra and GPT-6.2 (Sol, Astra) reject `none` and any temperature too.
        for m in ["gpt-6.3-astra", "gpt-6.2-sol", "gpt-6.2-astra"] {
            let b = chat(Provider::OpenAi, m);
            assert_eq!((b["reasoning_effort"].as_str(), b.get("temperature"), b["max_completion_tokens"].as_u64()), (Some("low"), None, Some(1500)), "{m}");
        }
        // 6.1 Terra takes `none`, like Luna.
        assert_eq!(chat(Provider::OpenAi, "gpt-6.1-terra")["reasoning_effort"], "none");
        assert!(chat(Provider::OpenAi, "gpt-6.1-terra").get("temperature").is_none());
        assert_eq!(chat(Provider::OpenAi, "gpt-5.4-mini")["reasoning_effort"], "none");
        assert!(chat(Provider::OpenAi, "gpt-4o").get("reasoning_effort").is_none());
        // Groq and Cerebras keep GPT-OSS reasoning short and out of the reply; Qwen doesn't reason.
        let g = chat(Provider::Groq, "openai/gpt-oss-120b");
        assert_eq!((g["reasoning_effort"].as_str(), g["include_reasoning"].as_bool()), (Some("low"), Some(false)));
        assert_eq!(g["response_format"]["json_schema"]["strict"], true);
        let q = chat(Provider::Groq, "qwen/qwen3.8-27b");
        assert_eq!(q["reasoning_effort"], "none");
        assert_eq!(q["response_format"]["json_schema"]["strict"], false);
        let c = chat(Provider::Cerebras, "gpt-oss-120b");
        assert_eq!((c["reasoning_effort"].as_str(), c["reasoning_format"].as_str()), (Some("low"), Some("hidden")));
        assert!(!c.to_string().contains("maxItems"));
        assert_eq!(chat(Provider::Cerebras, "qwen-3.8-27b")["reasoning_effort"], "none");
        // Mistral: the plain chat fields. OpenRouter: no temperature (it forwards to Claude, GPT-6...).
        let m = chat(Provider::Mistral, "mistral-large-4-0");
        assert_eq!((m["max_tokens"].as_u64(), m["temperature"].as_f64()), (Some(1500), Some(0.2)));
        let o = HttpEngine { model: "anthropic/claude-sonnet-5.5".into(), ..engine(Provider::OpenRouter) }.request(&prompt(), SCHEMA, 1500);
        assert_eq!(o.url, "https://openrouter.ai/api/v1/chat/completions");
        assert_eq!(o.headers, vec![("Authorization".to_string(), "Bearer sk-test".to_string())]);
        assert!(o.body.get("temperature").is_none());
        // Claude through OpenRouter thinks too: the same room, and effort low for the 5.6 models.
        assert_eq!(o.body["max_tokens"].as_u64(), Some(1500 + CLAUDE_THINKING_ROOM as u64));
        assert!(o.body.get("reasoning").is_none());
        let o6 = HttpEngine { model: "anthropic/claude-sonnet-5.6".into(), ..engine(Provider::OpenRouter) }.request(&prompt(), SCHEMA, 1500).body;
        assert_eq!((o6["reasoning"]["effort"].as_str(), o6.get("temperature")), (Some("low"), None));
        let og = HttpEngine { model: "openai/gpt-6.3-astra".into(), ..engine(Provider::OpenRouter) }.request(&prompt(), SCHEMA, 1500).body;
        assert_eq!((og["max_tokens"].as_u64(), og.get("reasoning")), (Some(1500), None));
        assert_eq!(engine(Provider::Groq).reply_text(&json!({ "choices": [{ "message": { "content": "{}" } }] })).unwrap(), "{}");
        // Gemini 3: a little thinking for 3.8 Flash and Pro, minimal for the rest, none for older models.
        let level = |m: &str| chat(Provider::Gemini, m)["generationConfig"]["thinkingConfig"]["thinkingLevel"].as_str().map(str::to_string);
        // Gemini 4 refuses `minimal` (400): low, and no temperature (fixed at 1.0).
        // Helium's default is high, so it's always set; Argon is deprecated but a saved choice keeps these settings.
        for m in ["gemini-4-hydrogen", "gemini-helium", "gemini-4-neon", "gemini-4-argon", "gemini-4-carbon"] {
            assert_eq!(level(m).as_deref(), Some("low"), "{m}");
            assert!(chat(Provider::Gemini, m)["generationConfig"].get("temperature").is_none(), "{m}");
        }
        assert!(chat(Provider::Gemini, "gemini-3.8-flash")["generationConfig"].get("temperature").is_some());
        assert_eq!(level("gemini-3.8-flash").as_deref(), Some("low"));
        assert_eq!(level("gemini-3.1-pro-preview").as_deref(), Some("low"));
        assert_eq!(level("gemini-3.5-flash-lite").as_deref(), Some("minimal"));
        assert_eq!(level("gemini-2.5-flash"), None);
    }

    fn depth(v: &Value) -> usize {
        match v {
            Value::Object(m) => 1 + m.values().map(depth).max().unwrap_or(0),
            Value::Array(a) => 1 + a.iter().map(depth).max().unwrap_or(0),
            _ => 0,
        }
    }

    fn gemini_schema_sent(detailed: bool, compact: bool, sections: bool, highlights: usize) -> Value {
        let schema = crate::summarizer::prompt::schema(detailed, compact, sections, highlights);
        engine(Provider::Gemini).request(&prompt(), &schema, 1500).body["generationConfig"]["responseSchema"].clone()
    }

    #[test]
    fn the_gemini_schema_is_light() {
        for (d, c, s, h) in [(false, false, false, 0), (true, false, false, 0), (true, true, false, 0), (true, false, true, 3), (false, false, true, 2)] {
            let sent = gemini_schema_sent(d, c, s, h);
            let text = sent.to_string();
            for banned in ["maxItems", "minItems", "additionalProperties", "description", "enum"] {
                assert!(!text.contains(banned), "{banned} in schema({d},{c},{s},{h})");
            }
            // object > properties > topics > items > properties > bullets > items > properties > sub_bullets > items.
            assert!(depth(&sent) <= DEPTH_BUDGET, "schema({d},{c},{s},{h}) nests {} deep", depth(&sent));
        }
    }

    const DEPTH_BUDGET: usize = 14;

    #[test]
    fn the_gemini_detailed_schema_stays_under_a_size_budget() {
        let all = gemini_schema_sent(true, false, true, 5).to_string().len();
        let detailed = gemini_schema_sent(true, false, false, 0).to_string().len();
        let before = without(&serde_json::from_str::<Value>(&crate::summarizer::prompt::schema(true, false, true, 5)).unwrap(), &["additionalProperties"]).to_string().len();
        println!("before {before}; gemini schema bytes: detailed {detailed}, with sections and highlights {all}");
        assert!(all < SIZE_BUDGET_ALL, "the Gemini schema grew to {all} bytes; Gemini refuses schemas with too many states");
        assert!(detailed < SIZE_BUDGET_DETAILED, "the detailed General schema grew to {detailed} bytes");
    }

    const SIZE_BUDGET_ALL: usize = 1_700;
    const SIZE_BUDGET_DETAILED: usize = 1_200;

    #[test]
    fn hosted_chat_providers_share_the_light_schema_and_a_local_server_keeps_its_limits() {
        let schema = crate::summarizer::prompt::schema(true, false, false, 0);
        for p in [Provider::OpenAi, Provider::Groq, Provider::Cerebras, Provider::OpenRouter, Provider::Mistral] {
            let b = engine(p).request(&prompt(), &schema, 1500).body;
            let sent = b["response_format"]["json_schema"]["schema"].to_string();
            assert!(!sent.contains("maxItems"), "{p:?}");
            if p == Provider::OpenAi {
                assert!(sent.contains("additionalProperties"), "strict mode needs it");
            }
        }
        let local = engine(Provider::Compatible).request(&prompt(), &schema, 1500).body;
        assert!(local["response_format"]["json_schema"]["schema"].to_string().contains("maxItems"));
    }

    #[test]
    fn the_plain_json_request_drops_the_schema_but_describes_it() {
        let schema = crate::summarizer::prompt::schema(true, false, false, 0);
        let g = engine(Provider::Gemini).request_mode(&prompt(), &schema, 1500, false).body;
        assert!(g["generationConfig"].get("responseSchema").is_none());
        assert_eq!(g["generationConfig"]["responseMimeType"], "application/json");
        assert!(g["systemInstruction"]["parts"][0]["text"].as_str().unwrap().contains("\"takeaways\""));
        let o = engine(Provider::OpenAi).request_mode(&prompt(), &schema, 1500, false).body;
        assert_eq!(o["response_format"], json!({ "type": "json_object" }));
        assert!(o["messages"][0]["content"].as_str().unwrap().contains("\"takeaways\""));
    }

    #[test]
    fn only_schema_complexity_400s_count() {
        let too_many = json!({ "error": { "message": "The specified schema produces a constraint that has too many states for serving." } });
        assert!(is_schema_complexity_error(400, &too_many));
        assert!(is_schema_complexity_error(400, &json!({ "error": { "message": "Schema is too complex" } })));
        assert!(!is_schema_complexity_error(500, &too_many));
        assert!(!is_schema_complexity_error(400, &json!({ "error": { "message": "API key not valid." } })));
        assert!(!is_schema_complexity_error(400, &json!({ "error": { "message": "Invalid value for thinkingLevel" } })));
    }

    /// A fake Gemini that answers each request with the next canned (status, body); returns the base URL and the bodies it saw.
    fn fake_gemini(replies: Vec<(u16, String)>) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1beta", server.server_addr().to_ip().unwrap());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let seen2 = seen.clone();
        std::thread::spawn(move || {
            let mut replies = replies.into_iter();
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                req.as_reader().read_to_string(&mut body).unwrap();
                seen2.lock().unwrap().push(body);
                let (status, text) = replies.next().unwrap_or((500, "{}".into()));
                let _ = req.respond(tiny_http::Response::from_string(text).with_status_code(status).with_header("Content-Type: application/json".parse::<tiny_http::Header>().unwrap()));
            }
        });
        (base, seen)
    }

    const TOO_MANY_STATES: &str = r#"{"error":{"code":400,"message":"The specified schema produces a constraint that has too many states for serving.","status":"INVALID_ARGUMENT"}}"#;
    const GEMINI_OK: &str = r#"{"candidates":[{"content":{"parts":[{"text":"{\"title\":\"Plan\",\"recap\":\"We chose onboarding.\",\"decisions\":[],\"action_items\":[],\"open_questions\":[]}"}]}}]}"#;

    #[test]
    fn a_too_many_states_400_is_retried_once_without_the_schema_and_parses() {
        use crate::summarizer::prompt::tests::{line, meeting};
        use crate::summarizer::summarize::summarize;
        let (base, seen) = fake_gemini(vec![(400, TOO_MANY_STATES.into()), (200, GEMINI_OK.into())]);
        let mut e = HttpEngine { base, ..engine(Provider::Gemini) };
        let m = meeting(vec![line("l0", 55_000, "me", "Where did we land on pricing?"), line("l1", 60_000, "them:1", "Pricing moves to Q1."), line("l2", 66_000, "me", "Good, onboarding ships first then.")]);
        let out = summarize(&m, &mut e, "en", &Default::default(), &AtomicBool::new(false), &mut |_| {}).unwrap();
        assert_eq!(out.summary.recap, "We chose onboarding.");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "exactly one retry");
        let first: Value = serde_json::from_str(&seen[0]).unwrap();
        let second: Value = serde_json::from_str(&seen[1]).unwrap();
        assert!(first["generationConfig"].get("responseSchema").is_some());
        assert!(second["generationConfig"].get("responseSchema").is_none());
        assert_eq!(second["generationConfig"]["responseMimeType"], "application/json");
    }

    #[test]
    fn the_schema_retry_never_loops_and_other_400s_are_not_retried() {
        let schema = crate::summarizer::prompt::schema(true, false, false, 0);
        let never = AtomicBool::new(false);
        let (base, seen) = fake_gemini(vec![(400, TOO_MANY_STATES.into()), (400, TOO_MANY_STATES.into()), (200, GEMINI_OK.into())]);
        let mut e = HttpEngine { base, ..engine(Provider::Gemini) };
        assert!(e.complete(&prompt(), &schema, 1500, &never).is_err());
        assert_eq!(seen.lock().unwrap().len(), 2, "one retry, then the error");
        let (base, seen) = fake_gemini(vec![(400, r#"{"error":{"message":"API key not valid."}}"#.into()), (200, GEMINI_OK.into())]);
        let mut e = HttpEngine { base, ..engine(Provider::Gemini) };
        assert!(e.complete(&prompt(), &schema, 1500, &never).is_err());
        assert_eq!(seen.lock().unwrap().len(), 1, "no retry for another 400");
    }

    #[test]
    fn recommended_prefers_the_listed_default_the_key_can_use() {
        let ids = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(recommended_model(Provider::OpenAi, &ids(&["gpt-5.4-mini", "gpt-6-sol", "gpt-6-luna"])).as_deref(), Some("gpt-6-luna"));
        assert_eq!(recommended_model(Provider::OpenAi, &ids(&["gpt-5.4-mini", "gpt-6-sol", "gpt-6.1-sol"])).as_deref(), Some("gpt-6.1-sol"));
        assert_eq!(recommended_model(Provider::OpenAi, &ids(&["gpt-6.1-sol", "gpt-6.2-astra", "gpt-6.2-sol"])).as_deref(), Some("gpt-6.2-sol"));
        assert_eq!(recommended_model(Provider::Gemini, &ids(&["gemini-4-neon", "gemini-4-hydrogen"])).as_deref(), Some("gemini-4-hydrogen"));
        assert_eq!(recommended_model(Provider::Gemini, &ids(&["gemini-3.8-flash", "gemini-4-hydrogen"])).as_deref(), Some("gemini-4-hydrogen"));
        assert_eq!(recommended_model(Provider::Groq, &ids(&["llama-3.3-70b", "openai/gpt-oss-20b"])).as_deref(), Some("openai/gpt-oss-20b"));
        assert_eq!(recommended_model(Provider::Mistral, &ids(&["mistral-small-latest", "mistral-medium-latest", "mistral-large-4-0"])).as_deref(), Some("mistral-large-4-0"));
        // Medium 3.5 is deprecated and no longer listed: a key with only Medium and Small gets Small.
        assert_eq!(recommended_model(Provider::Mistral, &ids(&["mistral-small-latest", "mistral-medium-latest"])).as_deref(), Some("mistral-small-latest"));
        assert_eq!(recommended_model(Provider::OpenRouter, &ids(&["x-ai/grok-4.7", "anthropic/claude-sonnet-5.5", "anthropic/claude-sonnet-5.6"])).as_deref(), Some("anthropic/claude-sonnet-5.6"));
        // Summary quality first: Sonnet 5.6, GPT-6.2 Sol, Gemini 4 Hydrogen, Mistral Large 4 by its fixed id.
        assert_eq!(recommended_model(Provider::Claude, &ids(&["claude-haiku-5-5", "claude-opus-5-6", "claude-sonnet-5-5", "claude-sonnet-5-6"])).as_deref(), Some("claude-sonnet-5-6"));
        assert_eq!(recommended_model(Provider::OpenAi, &ids(&["gpt-6.3-astra", "gpt-6-luna", "gpt-6.2-sol"])).as_deref(), Some("gpt-6.2-sol"));
        assert_eq!(recommended_model(Provider::Gemini, &ids(&["gemini-helium", "gemini-4-carbon", "gemini-4-hydrogen"])).as_deref(), Some("gemini-4-hydrogen"));
        assert_eq!(recommended_model(Provider::Mistral, &ids(&["mistral-large-latest", "mistral-small-latest", "mistral-large-4-0"])).as_deref(), Some("mistral-large-4-0"));
    }

    #[test]
    fn empty_replies_and_http_errors_read_plainly() {
        assert!(matches!(engine(Provider::OpenAi).reply_text(&json!({ "choices": [] })), Err(EngineError::Failed(_))));
        assert!(matches!(http_error(Provider::Claude, 401, &Value::Null), EngineError::Unavailable(m) if m.contains("didn't accept the API key")));
        let e = http_error(Provider::OpenAi, 429, &json!({ "error": { "message": "You exceeded your quota." } }));
        assert_eq!(e, EngineError::Failed("OpenAI is rate limiting or out of credit. Try again later. You exceeded your quota.".into()));
    }

    #[test]
    fn the_newest_fast_model_is_recommended_from_what_the_key_offers() {
        let ids = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(recommended_model(Provider::OpenAi, &ids(&["gpt-4o", "gpt-4.1-mini", "gpt-5-mini", "gpt-5-mini-audio", "text-embedding-3"])).as_deref(), Some("gpt-5-mini"));
        // Newer names have no "-mini": the newest Sol or Terra is picked, never a Pro or audio variant.
        assert_eq!(recommended_model(Provider::OpenAi, &ids(&["gpt-7-sol", "gpt-7-sol-pro", "gpt-4o", "gpt-6.9-terra-audio"])).as_deref(), Some("gpt-7-sol"));
        assert_eq!(recommended_model(Provider::Claude, &ids(&["claude-haiku-4-5", "claude-sonnet-4-6", "claude-sonnet-5-5", "claude-opus-5-5"])).as_deref(), Some("claude-sonnet-5-5"));
        assert_eq!(recommended_model(Provider::Gemini, &ids(&["gemini-2.5-flash", "gemini-3-flash", "gemini-3-flash-lite", "gemini-3-pro"])).as_deref(), Some("gemini-3-flash"));
        assert_eq!(recommended_model(Provider::OpenAi, &ids(&["whisper-1"])), None);
    }

    #[test]
    fn model_lists_parse_for_each_provider() {
        assert_eq!(model_ids(Provider::Gemini, &json!({ "models": [{ "name": "models/gemini-3-flash" }] })), vec!["gemini-3-flash"]);
        assert_eq!(model_ids(Provider::Compatible, &json!({ "data": [{ "id": "llama3.2:3b" }] })), vec!["llama3.2:3b"]);
    }

    #[test]
    fn local_server_addresses_are_normalized() {
        assert_eq!(compatible_base("http://localhost:11434"), "http://localhost:11434/v1");
        assert_eq!(compatible_base("localhost:1234/v1/"), "http://localhost:1234/v1");
    }

    /// The whole HTTP path against a fake OpenAI-compatible server: request shape, auth, reply, parsing.
    #[test]
    fn a_summary_round_trips_through_an_openai_compatible_server() {
        use crate::summarizer::prompt::tests::{line, meeting};
        use crate::summarizer::summarize::summarize;
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", server.server_addr().to_ip().unwrap());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let seen2 = seen.clone();
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                req.as_reader().read_to_string(&mut body).unwrap();
                let auth = req.headers().iter().find(|h| h.field.equiv("Authorization")).map(|h| h.value.to_string());
                seen2.lock().unwrap().push((req.url().to_string(), auth, body));
                let content = r#"{\"title\":\"Onboarding plan\",\"recap\":\"We chose onboarding first.\",\"decisions\":[{\"text\":\"Pricing moves to Q1.\",\"time\":\"01:00\"}],\"action_items\":[],\"open_questions\":[]}"#;
                let reply = format!(r#"{{"choices":[{{"message":{{"role":"assistant","content":"{content}"}}}}]}}"#);
                let _ = req.respond(tiny_http::Response::from_string(reply).with_header("Content-Type: application/json".parse::<tiny_http::Header>().unwrap()));
            }
        });
        let mut e = HttpEngine { provider: Provider::Compatible, base, key: Some("sk-local".into()), model: "qwen".into(), context: LOCAL_CONTEXT, label: "Test server".into() };
        let m = meeting(vec![line("l0", 55_000, "me", "Where did we land on pricing?"), line("l1", 60_000, "them:1", "Pricing moves to Q1."), line("l2", 66_000, "me", "Good, onboarding ships first then.")]);
        let out = summarize(&m, &mut e, "en", &Default::default(), &AtomicBool::new(false), &mut |_| {}).unwrap();
        assert_eq!(out.summary.recap, "We chose onboarding first.");
        assert_eq!(out.summary.decisions[0].at, Some(60_000));
        assert_eq!(out.summary.engine, "Test server");
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].0, "/v1/chat/completions");
        assert_eq!(seen[0].1.as_deref(), Some("Bearer sk-local"));
        assert!(seen[0].2.contains("Dana Reyes: Pricing moves to Q1."));
        // Only text goes out: no audio, no file paths.
        assert!(!seen[0].2.contains(".wav"));
    }

    fn info(max: u32, g8: u32, g16: u32) -> LlmInfo {
        LlmInfo { context_max: max, context_8gb: g8, context_16gb: g16, thinks: false }
    }
    const GIB: u64 = 1 << 30;

    #[test]
    fn local_context_follows_the_computers_memory() {
        let gemma = info(131_072, 4_096, 65_536);
        // 8 GB computers (Windows reports about 7.7 GiB) get the 8 GB size.
        assert_eq!(local_context_for(Some(&gemma), 8 * GIB), 4_096);
        assert_eq!(local_context_for(Some(&gemma), 7 * GIB), 4_096);
        // 16 GB and up get the 16 GB size, held at today's 16384.
        assert_eq!(local_context_for(Some(&gemma), 16 * GIB), 16_384);
        assert_eq!(local_context_for(Some(&gemma), 32 * GIB), 16_384);
        // A model with a roomy 8 GB size is held at 16384 too.
        assert_eq!(local_context_for(Some(&info(262_144, 65_536, 131_072)), 8 * GIB), 16_384);
        // A model with no numbers keeps 16384; one whose own maximum is lower is held to it.
        assert_eq!(local_context_for(None, 8 * GIB), 16_384);
        assert_eq!(local_context_for(Some(&info(8_192, 4_096, 65_536)), 32 * GIB), 8_192);
    }

    #[test]
    fn every_catalog_model_gets_a_context_that_fits_its_numbers() {
        for m in voice_engine_models::catalog::local_ai() {
            let l = m.llm.as_ref().expect("local AI models have LlmInfo");
            assert!(local_context_for(Some(l), 8 * GIB) <= l.context_8gb as usize, "{}", m.id);
            assert!(local_context_for(Some(l), 32 * GIB) <= LOCAL_CONTEXT, "{}", m.id);
            assert!(local_context_for(Some(l), 8 * GIB) >= 4_096, "{}", m.id);
        }
    }

    #[test]
    fn the_memory_is_read_once_and_is_never_zero() {
        assert!(total_memory_bytes() >= 1 << 30);
        assert_eq!(total_memory_bytes(), total_memory_bytes());
    }
}

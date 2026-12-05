//! AI translation layer.
//!
//! Providers share the numbered-JSON batching in [`prompt`] so responses can
//! be re-aligned to inputs. HTTP transports share retry/backoff in [`retry`].
//! The local [`codex_cli`] transport uses the user's existing CLI sign-in.

pub mod agy_cli;
pub mod anthropic;
pub(crate) mod cli;
pub mod codex_cli;
pub mod gemini;
pub mod openai;
pub(crate) mod opencode_cli;
pub mod prompt;
pub mod retry;
pub mod validation;

use std::sync::{atomic::AtomicBool, Arc};

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde::Deserialize;

/// A single string to translate, already control-code-masked by the caller.
#[derive(Debug, Clone)]
pub struct BatchItem {
    pub id: i64,
    /// Masked source text (control codes replaced by ⟦n⟧ sentinels).
    pub text: String,
    pub context: Option<String>,
    /// The full message box this line belongs to (all its lines joined), so the
    /// model can translate one line coherently in the context of the whole
    /// sentence. `None` for standalone units. Masked like `text`.
    pub neighbors: Option<String>,
}

/// Glossary pair passed to the model for consistency.
#[derive(Debug, Clone)]
pub struct GlossPair {
    pub term: String,
    pub translation: String,
}

/// Everything a provider needs to translate one batch.
#[derive(Debug, Clone)]
pub struct BatchReq {
    pub items: Vec<BatchItem>,
    pub glossary: Vec<GlossPair>,
    pub source_lang: String,
    pub target_lang: String,
    pub tone: String,
    /// Extra user instructions appended to the system prompt.
    pub extra_system: Option<String>,
    pub model: String,
    pub temperature: f32,
    pub max_tokens: u32,
    /// Some(true/false) sends an explicit thinking flag to providers that
    /// support it (Ollama). None leaves the model default.
    pub thinking: Option<bool>,
}

/// Provider configuration sent from the frontend. The API key is *not* here —
/// it is loaded from the OS keychain by [`crate::keys`].
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderConfig {
    /// Provider identifier matching one of the cases in `make_provider_for_run`.
    pub kind: String,
    pub base_url: Option<String>,
    pub model: String,
    pub temperature: Option<f32>,
    pub max_tokens: Option<u32>,
    pub batch_size: Option<usize>,
    /// Requests per minute throttle (0/None = unlimited).
    pub rpm: Option<u32>,
    /// How many batches may be in flight at once. A Run is otherwise strictly
    /// serial — one request, wait, next — so its wall-clock is the sum of every
    /// batch's latency. None = the default (4).
    pub concurrency: Option<u32>,
    pub tone: Option<String>,
    pub system_prompt: Option<String>,
    /// Enable/disable model "thinking"/reasoning (mainly Ollama). None = default.
    pub thinking: Option<bool>,
    /// Reasoning effort for the CLI providers (Codex, Antigravity, OpenCode).
    /// None/empty leaves the CLI's own default.
    pub effort: Option<String>,
}

impl ProviderConfig {
    pub fn temperature(&self) -> f32 {
        self.temperature.unwrap_or(0.3)
    }
    pub fn max_tokens(&self) -> u32 {
        self.max_tokens.unwrap_or(4096)
    }
    pub fn batch_size(&self) -> usize {
        if self.kind == "local" && self.model.to_ascii_lowercase().contains("translategemma") {
            return 1;
        }
        self.batch_size
            .unwrap_or(if self.is_cli() { 20 } else { 40 })
            .clamp(1, 200)
    }
    /// How many batches to keep in flight. Clamped to a sane range: 1 restores the
    /// old serial behaviour, and beyond ~16 a provider starts answering with 429s
    /// faster than the extra parallelism buys.
    pub fn concurrency(&self) -> usize {
        if self.is_cli() {
            return 1;
        }
        self.concurrency.unwrap_or(4).clamp(1, 16) as usize
    }
    /// Minimum milliseconds between requests derived from the RPM throttle.
    pub fn min_interval_ms(&self) -> u64 {
        match self.rpm {
            Some(r) if r > 0 => (60_000 / r as u64).max(1),
            _ => 0,
        }
    }
    /// True if this provider needs an API key.
    pub fn needs_key(&self) -> bool {
        self.kind != "local" && !self.is_cli()
    }
    pub fn is_cli(&self) -> bool {
        matches!(self.kind.as_str(), "codex-cli" | "agy-cli" | "opencode-cli")
    }
}

/// A translation backend.
#[async_trait]
pub trait TranslationProvider: Send + Sync {
    /// Translate one batch; returns translations aligned 1:1 with `req.items`.
    async fn translate_batch(
        &self,
        client: &reqwest::Client,
        key: Option<&str>,
        req: &BatchReq,
    ) -> Result<Vec<String>>;

    /// Free-form single-shot completion: send one system+user prompt and return
    /// the raw model text (no per-item alignment). Used for auxiliary tasks such
    /// as mining glossary terms from sampled game text. Reasoning is requested
    /// off, and a low temperature used, for a fast deterministic extraction.
    async fn complete(
        &self,
        client: &reqwest::Client,
        key: Option<&str>,
        system: &str,
        user: &str,
        model: &str,
        max_tokens: u32,
    ) -> Result<String>;
}

/// Translate a batch; on any batch-level failure, fall back to translating each
/// item on its own so one bad item can't sink its whole batch. Returns results
/// aligned 1:1 with `req.items` (`None` = that item failed).
pub async fn translate_batch_or_split(
    provider: &dyn TranslationProvider,
    client: &reqwest::Client,
    key: Option<&str>,
    req: &BatchReq,
) -> Vec<Option<String>> {
    match provider.translate_batch(client, key, req).await {
        Ok(v) => v
            .into_iter()
            .enumerate()
            .map(|(i, t)| {
                if !validation::accepts_masked(&req.target_lang, &t) {
                    return None;
                }
                Some(align_outer_whitespace(
                    req.items.get(i).map(|it| it.text.as_str()).unwrap_or(""),
                    &t,
                ))
            })
            .collect(),
        Err(_) if req.items.len() <= 1 => vec![None; req.items.len()],
        Err(_) => {
            let mut out = Vec::with_capacity(req.items.len());
            for it in &req.items {
                let single = BatchReq {
                    items: vec![it.clone()],
                    ..req.clone()
                };
                match provider.translate_batch(client, key, &single).await {
                    Ok(mut v) => out.push(
                        v.pop()
                            .filter(|t| validation::accepts_masked(&req.target_lang, t))
                            .map(|t| align_outer_whitespace(&it.text, &t)),
                    ),
                    Err(_) => out.push(None),
                }
            }
            out
        }
    }
}

/// Give `translated` the same leading/trailing whitespace as `source`.
///
/// A model routinely answers with a stray leading space — `"(default properties
/// omitted)"` comes back as `" (ละเว้นคุณสมบัติเริ่มต้น)"` — and nothing downstream
/// trimmed it, so the space was stored and shipped into the game.
///
/// Trimming outright would be wrong: some game strings pad deliberately (a menu
/// label aligned with a leading space, a line that ends with one before an inline
/// icon). Copying the source's own outer whitespace keeps those byte-identical
/// while dropping whatever the model invented.
pub fn align_outer_whitespace(source: &str, translated: &str) -> String {
    let core = translated.trim();
    if core.is_empty() {
        // Nothing but whitespace came back — leave it as-is for the caller to judge.
        return translated.to_string();
    }
    let lead = &source[..source.len() - source.trim_start().len()];
    let trail = &source[source.trim_end().len()..];
    if lead.is_empty() && trail.is_empty() {
        return core.to_string();
    }
    format!("{lead}{core}{trail}")
}

/// Resolve the API base URL for a provider (config override or default).
fn resolve_base(cfg: &ProviderConfig) -> String {
    let default = match cfg.kind.as_str() {
        "openai" => "https://api.openai.com/v1",
        "openrouter" => "https://openrouter.ai/api/v1",
        "local" => "http://localhost:11434/v1",
        "ollama" => "https://ollama.com",
        "anthropic" => "https://api.anthropic.com",
        "gemini" => "https://generativelanguage.googleapis.com",
        _ => "",
    };
    cfg.base_url
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| default.to_string())
        .trim_end_matches('/')
        .to_string()
}

/// GET a URL as JSON, returning the parsed body or a descriptive error.
async fn get_json(req: reqwest::RequestBuilder, _url: &str) -> Result<serde_json::Value> {
    let resp = req
        .header("accept", "application/json")
        .send()
        .await
        .map_err(|_| anyhow!("Connection failed."))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(anyhow!("{}", short_provider_error(&status.to_string())));
    }
    serde_json::from_str(&text).map_err(|_| anyhow!("Invalid response from provider."))
}

pub fn short_provider_error(error: &str) -> &'static str {
    let error = error.to_ascii_lowercase();
    if error.contains("429") || error.contains("rate limit") || error.contains("quota") {
        "Rate limit or quota reached."
    } else if error.contains("401")
        || error.contains("unauthorized")
        || error.contains("api key")
        || error.contains("authentication")
    {
        "Invalid or missing API key."
    } else if error.contains("403") || error.contains("forbidden") {
        "Access denied. Check provider permissions."
    } else if error.contains("timeout") || error.contains("timed out") {
        "Connection timed out."
    } else if error.contains("connect") || error.contains("dns") {
        "Connection failed."
    } else {
        "Provider request failed."
    }
}

/// Pull `data[].id` out of an OpenAI-style `/models` response.
fn ids_from_data(v: &serde_json::Value) -> Vec<String> {
    v["data"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|m| m["id"].as_str())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// List the models a provider currently offers. Used to populate the model
/// picker. For Local it tries the OpenAI-compatible `/models` first (works for
/// Ollama and LM Studio) and falls back to Ollama's native `/api/tags`.
pub async fn list_models(
    client: &reqwest::Client,
    key: Option<&str>,
    cfg: &ProviderConfig,
) -> Result<Vec<String>> {
    let base = resolve_base(cfg);

    let mut models: Vec<String> = match cfg.kind.as_str() {
        "openai" | "openrouter" => {
            let url = format!("{base}/models");
            let mut rb = client.get(&url);
            if let Some(k) = key {
                rb = rb.bearer_auth(k);
            }
            ids_from_data(&get_json(rb, &url).await?)
        }
        "local" => {
            // 1) OpenAI-compatible endpoint (Ollama recent / LM Studio).
            let url = format!("{base}/models");
            let mut rb = client.get(&url);
            if let Some(k) = key {
                rb = rb.bearer_auth(k);
            }
            match get_json(rb, &url).await {
                Ok(v) => {
                    let ids = ids_from_data(&v);
                    if !ids.is_empty() {
                        ids
                    } else {
                        ollama_tags(client, None, &base).await?
                    }
                }
                // 2) Fall back to Ollama's native tags API.
                Err(_) => ollama_tags(client, None, &base).await?,
            }
        }
        "ollama" => ollama_tags(client, key, &base).await?,
        "anthropic" => {
            let url = format!("{base}/v1/models");
            let rb = client
                .get(&url)
                .header("x-api-key", key.unwrap_or(""))
                .header("anthropic-version", "2023-06-01");
            ids_from_data(&get_json(rb, &url).await?)
        }
        "gemini" => {
            let url = format!("{base}/v1beta/models?key={}", key.unwrap_or(""));
            let v = get_json(client.get(&url), &url).await?;
            v["models"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|m| m["name"].as_str())
                        .map(|n| n.strip_prefix("models/").unwrap_or(n).to_string())
                        .collect()
                })
                .unwrap_or_default()
        }
        other => return Err(anyhow!("unknown provider kind: {other}")),
    };

    models.sort();
    models.dedup();
    Ok(models)
}

/// Ollama's native model list: `GET {host}/api/tags` → `models[].name`.
/// Cloud calls pass a bearer key; local calls leave it absent.
async fn ollama_tags(
    client: &reqwest::Client,
    key: Option<&str>,
    base: &str,
) -> Result<Vec<String>> {
    // base is typically http://localhost:11434/v1 — the tags API lives at the host.
    let host = base
        .strip_suffix("/v1")
        .unwrap_or(base)
        .trim_end_matches('/');
    let url = format!("{host}/api/tags");
    let mut request = client.get(&url);
    if let Some(key) = key {
        request = request.bearer_auth(key);
    }
    let v = get_json(request, &url).await?;
    Ok(v["models"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|m| m["name"].as_str())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default())
}

/// Build the concrete provider for a config.
pub fn make_provider(cfg: &ProviderConfig) -> Result<Box<dyn TranslationProvider>> {
    make_provider_for_run(cfg, None)
}

pub fn make_provider_for_run(
    cfg: &ProviderConfig,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<Box<dyn TranslationProvider>> {
    match cfg.kind.as_str() {
        "openai" => Ok(Box::new(openai::OpenAiCompat::openai(cfg))),
        "openrouter" => Ok(Box::new(openai::OpenAiCompat::openrouter(cfg))),
        "local" => Ok(Box::new(openai::OpenAiCompat::local(cfg))),
        "ollama" => Ok(Box::new(openai::OpenAiCompat::ollama_cloud(cfg))),
        "anthropic" => Ok(Box::new(anthropic::Anthropic::new(cfg))),
        "gemini" => Ok(Box::new(gemini::Gemini::new(cfg))),
        "codex-cli" => Ok(Box::new(
            codex_cli::CodexCli::new(cancel)?.with_effort(cfg.effort.clone())?,
        )),
        "agy-cli" => Ok(Box::new(
            agy_cli::AgyCli::new(cancel)?.with_effort(cfg.effort.clone())?,
        )),
        "opencode-cli" => Ok(Box::new(
            opencode_cli::OpenCodeCli::new(cancel)?.with_effort(cfg.effort.clone())?,
        )),
        other => Err(anyhow!("unknown provider kind: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::{align_outer_whitespace, resolve_base, ProviderConfig};

    #[test]
    fn provider_errors_are_short_and_do_not_expose_secrets() {
        for (input, expected) in [
            (
                "401 Unauthorized https://example.test?key=secret",
                "Invalid or missing API key.",
            ),
            (
                "403 Forbidden",
                "Access denied. Check provider permissions.",
            ),
            (
                "429 quota exceeded for API key secret",
                "Rate limit or quota reached.",
            ),
            ("request timed out", "Connection timed out."),
            ("connection refused", "Connection failed."),
            ("unexpected secret", "Provider request failed."),
        ] {
            let message = super::short_provider_error(input);
            assert_eq!(message, expected);
            assert!(!message.contains("secret"));
        }
    }

    #[test]
    fn align_outer_whitespace_drops_invented_padding_and_keeps_the_source_s() {
        // The real case: a model prefixed a space that then shipped into the game.
        assert_eq!(
            align_outer_whitespace("(default properties omitted)", " (ละเว้นคุณสมบัติเริ่มต้น)"),
            "(ละเว้นคุณสมบัติเริ่มต้น)"
        );
        assert_eq!(align_outer_whitespace("Start", "  เริ่ม\n"), "เริ่ม");

        // A source that pads deliberately keeps exactly its own padding — a menu
        // label aligned with a leading space, a line ending in one before an icon.
        assert_eq!(align_outer_whitespace("  Menu", "เมนู"), "  เมนู");
        assert_eq!(align_outer_whitespace("HP: ", " พลังชีวิต: "), "พลังชีวิต: ");
        assert_eq!(align_outer_whitespace("\n Line ", "บรรทัด"), "\n บรรทัด ");

        // Inner spacing is the translation's own business.
        assert_eq!(align_outer_whitespace("a b", "ก ข"), "ก ข");
        // A blank answer is left for the caller to judge, not silently reshaped.
        assert_eq!(align_outer_whitespace("x", "   "), "   ");
        assert_eq!(align_outer_whitespace("", "ok"), "ok");
    }

    #[test]
    fn ollama_cloud_uses_its_remote_default_and_requires_a_key() {
        let cfg = ProviderConfig {
            kind: "ollama".into(),
            base_url: None,
            model: "gpt-oss:120b".into(),
            temperature: None,
            max_tokens: None,
            batch_size: None,
            rpm: None,
            concurrency: None,
            tone: None,
            system_prompt: None,
            thinking: None,
            effort: None,
        };
        assert_eq!(resolve_base(&cfg), "https://ollama.com");
        assert!(cfg.needs_key());
    }
}

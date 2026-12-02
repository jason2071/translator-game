//! OpenCode v1's headless translation transport and model catalog.

use std::{
    collections::HashSet,
    env,
    io::Read,
    path::{Path, PathBuf},
    sync::{atomic::AtomicBool, Arc, OnceLock},
};

use anyhow::Result;
use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::process::Command;

use super::{
    cli::{
        self, CliModel, Failure, ModelPricing, OpenCodeFailure, BATCH_FORMAT, STATUS_TIMEOUT,
        TIMEOUT,
    },
    prompt, BatchReq, TranslationProvider,
};

const AGENT: &str = "rpgtl-translation";

pub struct OpenCodeCli {
    executable: PathBuf,
    cancel: Option<Arc<AtomicBool>>,
    version: OnceLock<String>,
    effort: Option<String>,
}

impl OpenCodeCli {
    pub fn new(cancel: Option<Arc<AtomicBool>>) -> Result<Self> {
        Ok(Self {
            executable: find_executable().ok_or(OpenCodeFailure(Failure::Missing))?,
            cancel,
            version: OnceLock::new(),
            effort: None,
        })
    }

    /// Apply the configured reasoning effort as OpenCode's model variant.
    /// Variant names are provider-specific, so only the token shape is checked.
    pub fn with_effort(mut self, effort: Option<String>) -> Result<Self> {
        self.effort = normalize_effort(effort).map_err(OpenCodeFailure)?;
        Ok(self)
    }

    fn command(&self, dir: &Path) -> Command {
        let deny = json!({"*": "deny"});
        let config = json!({
            "share": "disabled",
            "permission": deny,
            "agent": {
                (AGENT): {"mode": "primary", "permission": deny}
            }
        });
        let mut cmd = cli::command(&self.executable, dir);
        cmd.env("OPENCODE_CONFIG_CONTENT", config.to_string())
            .env("OPENCODE_PERMISSION", deny.to_string())
            .env("OPENCODE_DISABLE_PROJECT_CONFIG", "1")
            .env("OPENCODE_DISABLE_AUTOUPDATE", "1")
            .env("OPENCODE_DB", dir.join("opencode.db"));
        cmd
    }

    pub async fn version(&self) -> Result<String> {
        if let Some(version) = self.version.get() {
            return Ok(version.clone());
        }
        let dir = tempfile::tempdir().map_err(|_| OpenCodeFailure(Failure::Setup))?;
        let output = cli::run(
            &mut self.command(dir.path()).arg("--version"),
            "",
            STATUS_TIMEOUT,
            self.cancel.as_deref(),
        )
        .await
        .map_err(OpenCodeFailure)?;
        let version = String::from_utf8_lossy(&output.stdout);
        let version = version.trim();
        if !output.status.success()
            || !version.starts_with("1.")
            || version.len() > 40
            || !version
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b".+-".contains(&byte))
        {
            return Err(OpenCodeFailure(Failure::Setup).into());
        }
        let _ = self.version.set(version.to_owned());
        Ok(version.to_owned())
    }

    pub async fn list_models(&self, refresh: bool) -> Result<Vec<CliModel>> {
        self.version().await?;
        let dir = tempfile::tempdir().map_err(|_| OpenCodeFailure(Failure::Setup))?;
        let mut cmd = self.command(dir.path());
        cmd.args(["models", "--verbose", "--pure"]);
        if refresh {
            cmd.arg("--refresh");
        }
        let output = cli::run(&mut cmd, "", STATUS_TIMEOUT, None)
            .await
            .map_err(OpenCodeFailure)?;
        if !output.status.success() {
            return Err(OpenCodeFailure(classify(&String::from_utf8_lossy(&output.stderr))).into());
        }
        Ok(parse_models(&String::from_utf8_lossy(&output.stdout)))
    }

    async fn ask(&self, system: &str, input: &str, model: &str) -> Result<String> {
        self.version().await?;
        let dir = tempfile::tempdir().map_err(|_| OpenCodeFailure(Failure::Setup))?;
        let mut cmd = self.command(dir.path());
        cmd.args([
            "run",
            "--pure",
            "--print-logs",
            "--log-level",
            "ERROR",
            "--format",
            "json",
            "--agent",
            AGENT,
            "--title",
            "RPGTL translation",
        ]);
        let model = model.trim();
        if !model.is_empty() {
            if !valid_model(model) {
                return Err(OpenCodeFailure(Failure::InvalidModel).into());
            }
            cmd.arg(format!("--model={model}"));
        }
        if let Some(effort) = &self.effort {
            cmd.arg("--variant").arg(effort);
        }
        let output = cli::run_with_diagnostics(
            &mut cmd,
            &cli::request_text(system, input),
            TIMEOUT,
            self.cancel.as_deref(),
            terminal_diagnostic,
        )
        .await
        .map_err(OpenCodeFailure)?;
        parse_answer(
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
            output.status.success(),
        )
        .map_err(|failure| OpenCodeFailure(failure).into())
    }
}

#[async_trait]
impl TranslationProvider for OpenCodeCli {
    async fn translate_batch(
        &self,
        _client: &reqwest::Client,
        _key: Option<&str>,
        req: &BatchReq,
    ) -> Result<Vec<String>> {
        if req.items.is_empty() {
            return Ok(Vec::new());
        }
        let (system, input) = prompt::build_messages_with_format(req, BATCH_FORMAT);
        let output = self.ask(&system, &input, &req.model).await?;
        Ok(cli::align(&prompt::strip_fences(&output), req.items.len()).map_err(OpenCodeFailure)?)
    }

    async fn complete(
        &self,
        _client: &reqwest::Client,
        _key: Option<&str>,
        system: &str,
        input: &str,
        model: &str,
        _max_tokens: u32,
    ) -> Result<String> {
        self.ask(system, input, model).await
    }
}

fn normalize_effort(effort: Option<String>) -> std::result::Result<Option<String>, Failure> {
    let effort = effort
        .map(|effort| effort.trim().to_owned())
        .filter(|effort| !effort.is_empty());
    match effort {
        Some(effort) if cli::valid_effort_name(&effort) => Ok(Some(effort)),
        Some(_) => Err(Failure::InvalidEffort),
        None => Ok(None),
    }
}

fn valid_model(value: &str) -> bool {
    let Some((provider, model)) = value.split_once('/') else {
        return false;
    };
    cli::valid_model(provider)
        && !model.is_empty()
        && value.len() <= 256
        && model
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:/@+-".contains(&byte))
}

fn parse_models(mut stdout: &str) -> Vec<CliModel> {
    let mut models = Vec::new();
    let mut seen = HashSet::new();
    while let Some((line, rest)) = stdout.trim_start_matches('\u{feff}').split_once('\n') {
        let id = line.trim();
        stdout = rest;
        if !valid_model(id) || !rest.trim_start().starts_with('{') {
            continue;
        }
        let mut json = serde_json::Deserializer::from_str(rest).into_iter::<Value>();
        let Some(Ok(metadata)) = json.next() else {
            continue;
        };
        stdout = &rest[json.byte_offset()..];
        let modalities = &metadata["capabilities"];
        if modalities["input"]["text"] == false
            || modalities["output"]["text"] == false
            || !seen.insert(id)
        {
            continue;
        }
        let label = metadata["name"]
            .as_str()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(id);
        models.push(CliModel {
            id: id.to_owned(),
            display_name: label.to_owned(),
            pricing: Some(pricing(id, label, &metadata)),
        });
    }
    models
}

fn pricing(id: &str, label: &str, metadata: &Value) -> ModelPricing {
    let cost = &metadata["cost"];
    if id.starts_with("github-copilot/") {
        return ModelPricing::Unverified;
    }
    if has_charge(cost) {
        return ModelPricing::Paid;
    }
    // OpenCode normalizes absent prices to zero. Only advertised free SKUs
    // on the official OpenCode endpoint qualify as Free.
    let official_model = metadata["api"]["url"]
        .as_str()
        .and_then(|url| reqwest::Url::parse(url).ok())
        .is_some_and(|url| url.scheme() == "https" && url.host_str() == Some("opencode.ai"));
    let advertised_free = id == "opencode/big-pickle"
        || (id.starts_with("opencode/")
            && id.ends_with("-free")
            && label
                .split(|ch: char| !ch.is_ascii_alphanumeric())
                .any(|word| word.eq_ignore_ascii_case("free")));
    if official_model
        && advertised_free
        && cost["input"].as_f64() == Some(0.0)
        && cost["output"].as_f64() == Some(0.0)
    {
        ModelPricing::Free
    } else {
        ModelPricing::Unverified
    }
}

fn has_charge(cost: &Value) -> bool {
    let positive = |price: &Value| price.as_f64().is_some_and(|price| price > 0.0);
    positive(&cost["input"])
        || positive(&cost["output"])
        || positive(&cost["cache"]["read"])
        || positive(&cost["cache"]["write"])
        || cost["tiers"]
            .as_array()
            .is_some_and(|tiers| tiers.iter().any(has_charge))
        || cost.get("experimentalOver200K").is_some_and(has_charge)
}

fn parse_answer(stdout: &str, stderr: &str, success: bool) -> Result<String, Failure> {
    let mut answer = String::new();
    for line in stdout.lines() {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match event["type"].as_str() {
            Some("text") => {
                if let Some(text) = event["part"]["text"].as_str() {
                    answer.push_str(text);
                }
            }
            Some("error") => return Err(classify(&format!("{stderr}\n{}", event["error"]))),
            Some("tool_use") => return Err(Failure::Setup),
            _ => {}
        }
    }
    if !success {
        return Err(classify(stderr));
    }
    if answer.trim().is_empty() {
        return Err(Failure::InvalidResponse);
    }
    Ok(answer)
}

fn classify(details: &str) -> Failure {
    let detail = details.to_ascii_lowercase();
    let has = |patterns: &[&str]| patterns.iter().any(|needle| detail.contains(needle));
    if has(&[
        "quota",
        "usage limit",
        "rate limit",
        "rate_limit",
        "too many requests",
        "resource_exhausted",
        "statuscode\":429",
    ]) {
        Failure::Quota
    } else if has(&[
        "unauthorized",
        "unauthenticated",
        "authentication",
        "api key",
        "credentials",
        "not logged in",
        "statuscode\":401",
    ]) {
        Failure::Login
    } else if has(&[
        "model not found",
        "providermodelnotfounderror",
        "model_not_found",
        "invalid model",
        "unknown model",
    ]) {
        Failure::InvalidModel
    } else if has(&["timed out", "deadline exceeded", "timeout"]) {
        Failure::Timeout
    } else {
        Failure::Process
    }
}

fn terminal_diagnostic(line: &str) -> Option<Failure> {
    if !line.contains("level=ERROR") {
        return None;
    }
    let failure = classify(line);
    matches!(
        failure,
        Failure::Quota | Failure::Login | Failure::InvalidModel
    )
    .then_some(failure)
}

fn find_executable() -> Option<PathBuf> {
    let path = env::var_os("PATH").unwrap_or_default();
    let dirs = env::split_paths(&path).filter(|dir| dir.is_absolute());
    let default_npm = env::var_os("APPDATA")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("npm"));
    let executable = if cfg!(windows) {
        "opencode.exe"
    } else {
        "opencode"
    };
    let platform = if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    };
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x64"
    };
    let package = format!("opencode-{platform}-{arch}");
    for dir in dirs.chain(default_npm) {
        if let Some(path) = native_binary(dir.join(executable)) {
            return Some(path);
        }
        for modules in [dir.join("node_modules"), dir.join("../lib/node_modules")] {
            let cli_package = modules.join("opencode-ai");
            let bundled = cli_package.join("node_modules");
            let binary = Path::new("bin").join(executable);
            for candidate in [
                cli_package.join(&binary),
                bundled.join(&package).join(&binary),
                modules.join(&package).join(&binary),
                bundled.join(format!("{package}-baseline")).join(&binary),
                bundled.join(format!("{package}-musl")).join(&binary),
            ] {
                if let Some(path) = native_binary(candidate) {
                    return Some(path);
                }
            }
        }
    }
    None
}

fn native_binary(path: PathBuf) -> Option<PathBuf> {
    // npm's script shim starts another process, so run a native binary that
    // the app can stop directly on Cancel.
    let mut header = [0; 2];
    std::fs::File::open(&path)
        .ok()?
        .read_exact(&mut header)
        .ok()?;
    (header != *b"#!").then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ai::BatchItem, engine::protect};

    #[test]
    fn accepts_provider_specific_variants_and_rejects_unsafe_tokens() {
        assert_eq!(
            normalize_effort(Some("max".into())).unwrap().as_deref(),
            Some("max")
        );
        assert_eq!(
            normalize_effort(Some(" custom-x ".into()))
                .unwrap()
                .as_deref(),
            Some("custom-x")
        );
        assert_eq!(normalize_effort(None).unwrap(), None);
        assert_eq!(
            normalize_effort(Some("high; rm".into())),
            Err(Failure::InvalidEffort)
        );
        assert_eq!(
            normalize_effort(Some("two words".into())),
            Err(Failure::InvalidEffort)
        );
    }

    #[test]
    fn catalog_groups_confirmed_free_paid_and_unverified_models() {
        let catalog = r#"
opencode/big-pickle
{
  "name":"Big Pickle","api":{"url":"https://opencode.ai/inference/openai/v1"},
  "cost":{"input":0,"output":0}
}
opencode/example-free
{"name":"Example (Free)","api":{"url":"https://opencode.ai/inference/v1"},"cost":{"input":0,"output":0}}
opencode/paid
{"name":"Paid","cost":{"input":0,"output":0,"tiers":[{"input":2,"output":0}]}}
custom/@some/model
{"name":"Custom","cost":{"input":0,"output":0}}
github-copilot/example
{"name":"Included in account","cost":{"input":3,"output":3}}
opencode/unknown-free
{"name":"Unknown Free","api":{"url":"https://other.example/v1"},"cost":{"input":0,"output":0}}
opencode/image
{"name":"Image Model","capabilities":{"output":{"text":false}}}
"#;
        let models = parse_models(catalog);
        assert_eq!(
            models
                .iter()
                .map(|model| (model.id.as_str(), model.pricing.unwrap()))
                .collect::<Vec<_>>(),
            [
                ("opencode/big-pickle", ModelPricing::Free),
                ("opencode/example-free", ModelPricing::Free),
                ("opencode/paid", ModelPricing::Paid),
                ("custom/@some/model", ModelPricing::Unverified),
                ("github-copilot/example", ModelPricing::Unverified),
                ("opencode/unknown-free", ModelPricing::Unverified),
            ],
        );
    }

    #[test]
    fn streams_text_and_stops_on_usage_auth_or_tool_errors() {
        let output = concat!(
            "{\"type\":\"step_start\"}\n",
            "{\"type\":\"text\",\"part\":{\"text\":\"สวัสดี\"}}\n",
            "{\"type\":\"text\",\"part\":{\"text\":\"ชาวโลก\"}}\n",
            "{\"type\":\"step_finish\"}\n"
        );
        assert_eq!(parse_answer(output, "", true).unwrap(), "สวัสดีชาวโลก");
        let quota = r#"{"type":"error","error":{"data":{"statusCode":429}}}"#;
        let auth = r#"{"type":"error","error":{"data":{"statusCode":401}}}"#;
        assert_eq!(parse_answer(quota, "", false), Err(Failure::Quota));
        assert_eq!(parse_answer(auth, "", false), Err(Failure::Login));
        assert_eq!(
            parse_answer(r#"{"type":"tool_use"}"#, "", true),
            Err(Failure::Setup)
        );
        assert_eq!(
            cli::queue_failure(&OpenCodeFailure(Failure::Quota).into()),
            Some(Failure::Quota)
        );
        assert_eq!(
            terminal_diagnostic(
                r#"level=ERROR message="stream error" error.error="Free usage limit reached""#
            ),
            Some(Failure::Quota)
        );
    }

    #[tokio::test]
    #[ignore = "requires an installed OpenCode CLI and a free model"]
    async fn installed_opencode_lists_free_models_and_translates_a_masked_batch() {
        let provider = OpenCodeCli::new(None).unwrap();
        let models = provider.list_models(false).await.unwrap();
        let requested = env::var("RPGTL_OPENCODE_SMOKE_MODEL").ok();
        let model = models
            .into_iter()
            .find(|model| {
                model.pricing == Some(ModelPricing::Free)
                    && requested
                        .as_ref()
                        .map_or(true, |requested| requested == &model.id)
            })
            .expect("OpenCode should list the selected free model");
        assert_masked_translation(&provider, model.id).await;
    }

    #[tokio::test]
    #[ignore = "requires OpenCode and a local fixture provider configured via OPENCODE_CONFIG"]
    async fn installed_opencode_translates_with_a_local_fixture() {
        let provider = OpenCodeCli::new(None).unwrap();
        assert_masked_translation(&provider, "rpgtl-fixture/translation".into()).await;
    }

    async fn assert_masked_translation(provider: &OpenCodeCli, model: String) {
        let masked = protect::mask_for("twine-sugarcube", "Welcome, $player.name!");
        let req = BatchReq {
            items: vec![BatchItem {
                id: 1,
                text: masked.text,
                context: None,
                neighbors: None,
            }],
            glossary: vec![],
            source_lang: "English".into(),
            target_lang: "Thai".into(),
            tone: "natural".into(),
            extra_system: None,
            model,
            temperature: 0.3,
            max_tokens: 4096,
            thinking: None,
        };
        let output = provider
            .translate_batch(&reqwest::Client::new(), None, &req)
            .await
            .unwrap();
        let restored = protect::restore(&output[0], &masked.tokens).unwrap();
        assert!(restored.contains("$player.name"));
        assert!(restored
            .chars()
            .any(|ch| ('\u{0e00}'..='\u{0e7f}').contains(&ch)));
    }
}

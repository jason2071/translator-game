//! Antigravity's headless translation transport.

use std::{
    collections::HashSet,
    env,
    path::{Path, PathBuf},
    process::Output,
    sync::{atomic::AtomicBool, Arc},
};

use anyhow::Result;
use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::process::Command;

use super::{
    cli::{
        self, AgyFailure, CliModel, CliStatus, Failure, BATCH_FORMAT, BATCH_SCHEMA, STATUS_TIMEOUT,
        TIMEOUT,
    },
    prompt, BatchReq, TranslationProvider,
};

pub struct AgyCli {
    executable: PathBuf,
    cancel: Option<Arc<AtomicBool>>,
    effort: Option<String>,
}

const EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

impl AgyCli {
    pub fn new(cancel: Option<Arc<AtomicBool>>) -> Result<Self> {
        let path = env::var_os("PATH").unwrap_or_default();
        let locations = env::split_paths(&path).filter(|dir| dir.is_absolute());
        let default_install = env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join("agy/bin"));
        let binary = if cfg!(windows) { "agy.exe" } else { "agy" };
        let executable = locations
            .chain(default_install)
            .map(|dir| dir.join(binary))
            .find(|path| path.is_file())
            .ok_or(AgyFailure(Failure::Missing))?;
        Ok(Self {
            executable,
            cancel,
            effort: None,
        })
    }

    /// Apply the configured reasoning effort, validating it against the values
    /// this CLI accepts. `None` keeps the CLI's own default.
    pub fn with_effort(mut self, effort: Option<String>) -> Result<Self> {
        self.effort = normalize_effort(effort)?;
        Ok(self)
    }

    fn command(&self, dir: &Path) -> Command {
        let mut command = cli::command(&self.executable, dir);
        command
            .env_remove("GOOGLE_API_KEY")
            .env_remove("GEMINI_API_KEY");
        command
    }

    pub async fn status(&self) -> Result<CliStatus> {
        let dir = tempfile::tempdir().map_err(|_| AgyFailure(Failure::Setup))?;
        let output = cli::run(
            &mut self.command(dir.path()).arg("--version"),
            "",
            STATUS_TIMEOUT,
            None,
        )
        .await
        .map_err(AgyFailure)?;
        let version = String::from_utf8_lossy(&output.stdout);
        let version = version.trim();
        if !output.status.success()
            || !version.starts_with(|c: char| c.is_ascii_digit())
            || version.len() > 40
            || !version
                .bytes()
                .all(|ch| ch.is_ascii_alphanumeric() || b".+-".contains(&ch))
        {
            return Err(AgyFailure(Failure::Setup).into());
        }
        let logged_in = match self.list_models().await {
            Ok(_) => true,
            Err(error)
                if error
                    .downcast_ref::<AgyFailure>()
                    .is_some_and(|error| error.0 == Failure::Login) =>
            {
                false
            }
            Err(error) => return Err(error),
        };
        Ok(CliStatus {
            version: version.to_owned(),
            logged_in,
        })
    }

    pub async fn list_models(&self) -> Result<Vec<CliModel>> {
        let dir = tempfile::tempdir().map_err(|_| AgyFailure(Failure::Setup))?;
        let output = cli::run(
            &mut self.command(dir.path()).arg("models"),
            "",
            STATUS_TIMEOUT,
            None,
        )
        .await
        .map_err(AgyFailure)?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        if !output.status.success() {
            return Err(
                AgyFailure(classify(&format!("{}\n{stdout}", diagnostics(&output)))).into(),
            );
        }
        let models = parse_models(&stdout);
        if models.is_empty() {
            let failure = classify(&format!("{}\n{stdout}", diagnostics(&output)));
            if failure != Failure::Process {
                return Err(AgyFailure(failure).into());
            }
        }
        Ok(models)
    }

    async fn ask(
        &self,
        system: &str,
        input: &str,
        model: &str,
        schema: Option<&str>,
    ) -> Result<String> {
        let dir = tempfile::tempdir().map_err(|_| AgyFailure(Failure::Setup))?;
        let settings = json!({
            "agentMode": "",
            "toolPermission": "strict",
            "permissions": {
                "allow": [],
                "ask": [],
                "deny": ["read_file(*)", "write_file(*)", "read_url(*)", "execute_url(*)", "command(*)", "mcp(*)"]
            }
        });
        let mut cmd = self.command(dir.path());
        cmd.args([
            "--sandbox",
            "--disable-slash-commands",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--print-timeout",
            "175s",
            "--settings",
        ])
        .arg(settings.to_string());
        let model = model.trim();
        if !model.is_empty() {
            if !cli::valid_model(model) {
                return Err(AgyFailure(Failure::InvalidModel).into());
            }
            cmd.arg(format!("--model={model}"));
        }
        if let Some(schema) = schema {
            let schema_path = dir.path().join("schema.json");
            std::fs::write(&schema_path, schema).map_err(|_| AgyFailure(Failure::Setup))?;
            cmd.arg("--json-schema").arg(schema_path);
        }
        if let Some(effort) = &self.effort {
            cmd.arg("--effort").arg(effort);
        }
        let request = json!({
            "event": "user",
            "message": {"content": cli::request_text(system, input)},
        })
        .to_string()
            + "\n";
        let output = cli::run(&mut cmd, &request, TIMEOUT, self.cancel.as_deref())
            .await
            .map_err(AgyFailure)?;
        parse_answer(
            &String::from_utf8_lossy(&output.stdout),
            &diagnostics(&output),
            output.status.success(),
            schema.is_some(),
        )
        .map_err(|failure| AgyFailure(failure).into())
    }
}

#[async_trait]
impl TranslationProvider for AgyCli {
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
        let output = self
            .ask(&system, &input, &req.model, Some(BATCH_SCHEMA))
            .await?;
        Ok(cli::align(&output, req.items.len()).map_err(AgyFailure)?)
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
        self.ask(system, input, model, None).await
    }
}

fn normalize_effort(effort: Option<String>) -> std::result::Result<Option<String>, Failure> {
    let effort = effort
        .map(|effort| effort.trim().to_owned())
        .filter(|effort| !effort.is_empty());
    match effort {
        Some(effort) if cli::valid_effort_name(&effort) && EFFORTS.contains(&effort.as_str()) => {
            Ok(Some(effort))
        }
        Some(_) => Err(Failure::InvalidEffort),
        None => Ok(None),
    }
}

fn diagnostics(output: &Output) -> std::borrow::Cow<'_, str> {
    String::from_utf8_lossy(&output.stderr)
}

fn parse_models(stdout: &str) -> Vec<CliModel> {
    let mut seen = HashSet::new();
    stdout
        .lines()
        .filter_map(|line| {
            let (id, label) = line.trim().split_once('\t')?;
            let id = id.trim();
            let label = label.trim();
            (cli::valid_model(id) && !label.is_empty() && seen.insert(id)).then(|| CliModel {
                id: id.to_owned(),
                display_name: label.to_owned(),
                pricing: None,
            })
        })
        .collect()
}

fn parse_answer(
    stdout: &str,
    stderr: &str,
    success: bool,
    structured: bool,
) -> Result<String, Failure> {
    let mut strict = false;
    let mut result = None;
    for line in stdout.lines() {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match event["event"].as_str() {
            Some("init") => strict = event["init"]["permission_mode"] == "strict",
            Some("result") => result = Some(event["result"].clone()),
            _ => {}
        }
    }
    let Some(result) = result else {
        return Err(if success {
            Failure::InvalidResponse
        } else {
            classify(stderr)
        });
    };
    let status = result["status"].as_str();
    if !success || status != Some("SUCCESS") {
        if status == Some("TIMEOUT") {
            return Err(Failure::Timeout);
        }
        let error = result["error"].as_str().unwrap_or_default();
        return Err(classify(&format!("{stderr}\n{error}")));
    }
    // Refuse to use a result if the CLI did not acknowledge strict permissions.
    if !strict {
        return Err(Failure::Setup);
    }
    if structured && result["structured_output"].is_object() {
        return Ok(result["structured_output"].to_string());
    }
    if !structured {
        if let Some(response) = result["response"]
            .as_str()
            .filter(|text| !text.trim().is_empty())
        {
            return Ok(response.to_owned());
        }
    }
    Err(Failure::InvalidResponse)
}

fn classify(details: &str) -> Failure {
    let details = details.to_ascii_lowercase();
    let has = |patterns: &[&str]| patterns.iter().any(|pattern| details.contains(pattern));
    if has(&[
        "quota",
        "resource_exhausted",
        "usage limit",
        "rate limit",
        "rate_limit",
        "too many requests",
        "429",
    ]) {
        Failure::Quota
    } else if has(&[
        "authentication required",
        "not authenticated",
        "not logged in",
        "unauthenticated",
        "sign in",
        "sign-in",
        "log in",
        "login required",
        "401 unauthorized",
    ]) {
        Failure::Login
    } else if has(&[
        "unknown model",
        "invalid model",
        "model_not_found",
        "model is not available",
        "unsupported model",
    ]) {
        Failure::InvalidModel
    } else if has(&["timed out", "deadline exceeded", "timeout"]) {
        Failure::Timeout
    } else {
        Failure::Process
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ai::BatchItem, engine::protect};

    #[test]
    fn accepts_known_efforts_and_rejects_unknown_ones() {
        assert_eq!(
            normalize_effort(Some("max".into())).unwrap().as_deref(),
            Some("max")
        );
        assert_eq!(
            normalize_effort(Some(" high ".into())).unwrap().as_deref(),
            Some("high")
        );
        assert_eq!(normalize_effort(None).unwrap(), None);
        assert_eq!(
            normalize_effort(Some("minimal".into())),
            Err(Failure::InvalidEffort)
        );
        assert_eq!(
            normalize_effort(Some("high; rm".into())),
            Err(Failure::InvalidEffort)
        );
    }

    #[test]
    fn reads_model_slugs_and_labels() {
        let models = parse_models("Fetching available models...\nmodel-b\tModel B\r\nmodel-b\tDuplicate\nmodel-a\tModel A\n--invalid argument\tNo");
        let data: Vec<_> = models
            .iter()
            .map(|model| (model.id.as_str(), model.display_name.as_str()))
            .collect();
        assert_eq!(data, [("model-b", "Model B"), ("model-a", "Model A")]);
    }

    #[test]
    fn parses_structured_results_and_requires_strict_mode() {
        let stdout = concat!(
            "{\"event\":\"init\",\"init\":{\"permission_mode\":\"strict\"}}\n",
            "{\"event\":\"step_update\",\"step_update\":{}}\n",
            "{\"event\":\"result\",\"result\":{\"status\":\"SUCCESS\",\"structured_output\":{\"translations\":[{\"i\":0,\"t\":\"สวัสดี\"}]}}}\n"
        );
        let reply = parse_answer(stdout, "", true, true).unwrap();
        assert_eq!(cli::align(&reply, 1).unwrap(), ["สวัสดี"]);
        assert_eq!(
            parse_answer(&stdout.replace("strict", "request-review"), "", true, true),
            Err(Failure::Setup)
        );
        assert_eq!(
            parse_answer(stdout, "", true, false),
            Err(Failure::InvalidResponse)
        );
    }

    #[test]
    fn classifies_account_errors_even_when_the_cli_exits_successfully() {
        let quota =
            r#"{"event":"result","result":{"status":"ERROR","error":"RESOURCE_EXHAUSTED"}}"#;
        let timed_out = r#"{"event":"result","result":{"status":"TIMEOUT","error":"run expired"}}"#;
        assert_eq!(parse_answer(quota, "", true, true), Err(Failure::Quota));
        assert_eq!(
            parse_answer(timed_out, "", false, true),
            Err(Failure::Timeout)
        );
        assert_eq!(
            parse_answer("", "authentication required", false, true),
            Err(Failure::Login)
        );
        assert_eq!(
            cli::queue_failure(&AgyFailure(Failure::Quota).into()),
            Some(Failure::Quota)
        );
    }

    #[tokio::test]
    #[ignore = "requires a signed-in Antigravity CLI and uses account quota"]
    async fn installed_agy_lists_models_and_translates_a_masked_batch() {
        let provider = AgyCli::new(None).unwrap();
        assert!(provider.status().await.unwrap().logged_in);
        let model = provider
            .list_models()
            .await
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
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
            model: model.id,
            temperature: 0.3,
            max_tokens: 4096,
            thinking: None,
        };
        let output = provider
            .translate_batch(&reqwest::Client::new(), None, &req)
            .await
            .unwrap();
        let translated = protect::restore(&output[0], &masked.tokens).unwrap();
        assert!(translated.contains("$player.name"));
        assert!(translated
            .chars()
            .any(|ch| ('\u{0e00}'..='\u{0e7f}').contains(&ch)));
    }
}

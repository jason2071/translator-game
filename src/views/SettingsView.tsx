import { useEffect, useRef, useState } from "react";
import { check, type Update } from "@tauri-apps/plugin-updater";
import { relaunch } from "@tauri-apps/plugin-process";
import { getVersion } from "@tauri-apps/api/app";
import { openUrl } from "@tauri-apps/plugin-opener";
import { api, type CliModel, type OpenCodeDeviceLogin, type ProviderKind } from "../ipc";
import { isCliProvider, PROVIDER_LABELS, PROVIDER_KINDS, useSettings } from "../settings";

const UPDATES_ENABLED = !import.meta.env.DEV;
import { Icon } from "../components/Icon";

const TRANSLATION_STYLES = [
  { value: "natural", label: "Natural", description: "Clear, natural dialogue" },
  { value: "faithful", label: "Faithful", description: "Stay close to the source" },
  { value: "casual", label: "Casual", description: "Relaxed, conversational language" },
  { value: "formal", label: "Formal", description: "Polite, formal language" },
  { value: "literary", label: "Literary", description: "Polished narrative prose" },
  { value: "concise", label: "Concise", description: "Short, informal lines close to source length" },
] as const;

// Keep the three credential worlds apart: a Go subscription, an API key, and
// the free quota are billed (and fail) differently, so never mix them in one
// optgroup.
const MODEL_GROUPS = [
  { key: "go", label: "Go — OpenCode Go subscription" },
  { key: "api", label: "API — API key or credits" },
  { key: "free", label: "Free — OpenCode free quota" },
] as const;

/** The OpenCode CLI catalog also lists every other provider the CLI knows
 * (OpenRouter, Copilot, …); those have their own tabs in this app, so keep the
 * OpenCode dropdown to OpenCode's own models only. */
function isOpenCodeModel(model: CliModel) {
  return model.id.startsWith("opencode/") || model.id.startsWith("opencode-go/");
}

function modelGroup(model: CliModel) {
  if (model.id.startsWith("opencode-go/")) return "go";
  if (model.id.startsWith("opencode/")) {
    return model.pricing === "free" ? "free" : "api";
  }
  return "other";
}

/** Reasoning-effort values accepted by each CLI (from their own --help/config). */
const CLI_EFFORTS: Partial<Record<ProviderKind, string[]>> = {
  "codex-cli": ["minimal", "low", "medium", "high", "xhigh"],
  "agy-cli": ["low", "medium", "high", "xhigh", "max"],
};
// OpenCode's --variant is provider-specific, so these are suggestions only.
const OPENCODE_EFFORTS = ["minimal", "low", "medium", "high", "max"];

export default function SettingsView() {
  const s = useSettings();
  // Which provider this modal is *configuring* — independent of the active (Run)
  // provider, and opened on it. Changing this picker only changes which provider is edited.
  const [editing, setEditing] = useState<ProviderKind>(s.active);
  const cfg = s.providers[editing];
  const isCli = isCliProvider(editing);
  const needsKey = editing !== "local" && !isCli;

  const [keyInput, setKeyInput] = useState("");
  const [hasKey, setHasKey] = useState(false);
  const [test, setTest] = useState<string | null>(null);
  const [testing, setTesting] = useState(false);
  const [loginNote, setLoginNote] = useState<string | null>(null);
  const [deviceLogin, setDeviceLogin] = useState<OpenCodeDeviceLogin | null>(null);
  const loginGeneration = useRef(0);
  const loginTimer = useRef<number | null>(null);
  const [models, setModels] = useState<string[]>([]);
  const [loadingModels, setLoadingModels] = useState(false);
  const [modelsErr, setModelsErr] = useState<string | null>(null);
  const [modelsRefresh, setModelsRefresh] = useState(0);
  const [cliCheck, setCliCheck] = useState(0);
  const [cliStatus, setCliStatus] = useState<{ provider: ProviderKind; text: string; ok: boolean } | null>(null);
  const [cliModels, setCliModels] = useState<CliModel[]>([]);
  const [cliRefresh, setCliRefresh] = useState(0);
  const refreshRequested = useRef(false);
  const [cliLoadingModels, setCliLoadingModels] = useState(false);
  const [cliModelsErr, setCliModelsErr] = useState<string | null>(null);
  const currentStatus = cliStatus?.provider === editing ? cliStatus : null;
  const cliReady = isCli && currentStatus?.ok === true;
  const modelError = isCli ? cliModelsErr : modelsErr;
  const modelLoading = isCli ? cliLoadingModels : loadingModels;

  useEffect(() => {
    setCliStatus(null);
    if (!isCli) return;
    let active = true;
    const status = editing === "opencode-cli"
      ? () => api.opencodeCliVersion().then((version) => ({ version, loggedIn: null }))
      : editing === "agy-cli" ? api.agyCliStatus : api.codexCliStatus;
    const login = editing === "agy-cli" ? "agy" : "codex login";
    status().then(
      ({ version, loggedIn }) => {
        if (active) setCliStatus({
          provider: editing,
          text: loggedIn === null ? `v${version} · Ready`
            : loggedIn ? `v${version} · Signed in` : `v${version} · Run ${login} to sign in`,
          ok: loggedIn !== false,
        });
      },
      (error) => {
        if (active) setCliStatus({ provider: editing, text: String(error), ok: false });
      },
    );
    return () => { active = false; };
  }, [editing, isCli, cliCheck]);

  useEffect(() => {
    if (!cliReady) {
      setCliModels([]);
      setCliModelsErr(null);
      setCliLoadingModels(false);
      return;
    }
    let active = true;
    setCliLoadingModels(true);
    setCliModelsErr(null);
    const refresh = refreshRequested.current;
    refreshRequested.current = false;
    const modelsRequest = editing === "opencode-cli" ? api.opencodeCliModels(refresh)
      : editing === "agy-cli" ? api.agyCliModels() : api.codexCliModels();
    modelsRequest.then(
      (list) => {
        if (!active) return;
        setCliModels(list);
        if (list.length === 0) setCliModelsErr("No models returned.");
      },
      (error) => {
        if (!active) return;
        setCliModels([]);
        setCliModelsErr(String(error));
      },
    ).finally(() => {
      if (active) setCliLoadingModels(false);
    });
    return () => { active = false; };
  }, [editing, cliReady, cliRefresh]);

  useEffect(() => () => {
    loginGeneration.current += 1;
    if (loginTimer.current !== null) {
      window.clearTimeout(loginTimer.current);
      loginTimer.current = null;
    }
  }, []);

  useEffect(() => {
    setKeyInput("");
    setTest(null);
    stopLoginPolling();
    setLoginNote(null);
    setModels([]);
    setModelsErr(null);
    if (needsKey) api.hasKey(editing).then(setHasKey);
    else setHasKey(false);
  }, [editing, needsKey]);

  useEffect(() => {
    if (isCli) return;
    let active = true;
    setModels([]);
    setLoadingModels(true);
    setModelsErr(null);
    api.listModels(useSettings.getState().configFor(editing)).then(
      (list) => {
        if (!active) return;
        setModels(list);
        if (list.length === 0) setModelsErr("No models returned.");
      },
      (error) => { if (active) setModelsErr(String(error)); },
    ).finally(() => { if (active) setLoadingModels(false); });
    return () => { active = false; };
  }, [editing, isCli, hasKey, modelsRefresh]);

  async function saveKey() {
    if (!keyInput.trim()) return;
    await api.setKey(editing, keyInput.trim());
    setKeyInput("");
    setHasKey(true);
  }
  async function clearKey() {
    await api.deleteKey(editing);
    setHasKey(false);
  }
  async function runTest() {
    setTesting(true);
    setTest(null);
    try {
      const out = await api.testProvider(s.configFor(editing));
      setTest(`✓ ${out}`);
    } catch (e) {
      setTest(`✗ ${String(e)}`);
    } finally {
      setTesting(false);
    }
  }
  function stopLoginPolling() {
    loginGeneration.current += 1;
    if (loginTimer.current !== null) {
      window.clearTimeout(loginTimer.current);
      loginTimer.current = null;
    }
    setDeviceLogin(null);
  }

  async function signInOpenCode() {
    stopLoginPolling();
    setLoginNote(null);
    const generation = loginGeneration.current;
    try {
      const login = await api.opencodeDeviceLoginStart();
      if (generation !== loginGeneration.current) return;
      setDeviceLogin(login);
      openUrl(login.verificationUrl).catch(() => {});
      const started = Date.now();
      let interval = Math.max(1, login.interval);
      const tick = async () => {
        if (generation !== loginGeneration.current) return;
        if (Date.now() - started > login.expiresIn * 1000) {
          setDeviceLogin(null);
          setLoginNote("✗ Login code expired — click Sign in again.");
          return;
        }
        try {
          const result = await api.opencodeDeviceLoginPoll(login.deviceCode);
          if (generation !== loginGeneration.current) return;
          if (result === "signed_in") {
            setDeviceLogin(null);
            setLoginNote("✓ Signed in. Press Test.");
            setCliCheck((current) => current + 1);
            return;
          }
          if (result === "slow_down") interval += 5;
        } catch (e) {
          if (generation !== loginGeneration.current) return;
          setDeviceLogin(null);
          setLoginNote(`✗ ${String(e)}`);
          return;
        }
        loginTimer.current = window.setTimeout(tick, interval * 1000);
      };
      loginTimer.current = window.setTimeout(tick, interval * 1000);
    } catch (e) {
      setLoginNote(`✗ ${String(e)}`);
    }
  }

  // Updates: the app also auto-checks on startup (see UpdateBanner); this is a
  // manual re-check the user can trigger, e.g. right after a release. Downloads and
  // installs the signed update in place, then relaunches.
  const [version, setVersion] = useState("");
  const [upState, setUpState] = useState<"idle" | "checking" | "latest" | "avail" | "error">("idle");
  const [upMsg, setUpMsg] = useState("");
  const [upAvail, setUpAvail] = useState<Update | null>(null);
  const [upInstalling, setUpInstalling] = useState(false);

  useEffect(() => {
    getVersion().then(setVersion).catch(() => {});
  }, []);

  async function checkUpdate() {
    if (!UPDATES_ENABLED) {
      setUpState("idle");
      setUpMsg("Updates are disabled while running the development build.");
      return;
    }
    setUpState("checking");
    setUpMsg("");
    setUpAvail(null);
    try {
      const u = await check();
      if (u?.available) {
        setUpAvail(u);
        setUpState("avail");
        setUpMsg(`v${u.version} available`);
      } else {
        setUpState("latest");
        setUpMsg("You're on the latest version.");
      }
    } catch (e) {
      setUpState("error");
      setUpMsg(`Couldn't check: ${String(e)}`);
    }
  }

  async function installUpdate() {
    if (!upAvail) return;
    setUpInstalling(true);
    try {
      await upAvail.downloadAndInstall();
      await relaunch();
    } catch (e) {
      setUpState("error");
      setUpMsg(`Install failed: ${String(e)}`);
      setUpInstalling(false);
    }
  }

  return (
    <div className="settings">
      <div className="field-grid">
        <label htmlFor="settings-provider">Provider</label>
        <select
          id="settings-provider"
          value={editing}
          onChange={(e) => setEditing(e.target.value as ProviderKind)}
        >
          {PROVIDER_KINDS.map((kind) => (
            <option key={kind} value={kind}>{PROVIDER_LABELS[kind]}</option>
          ))}
        </select>

        <label htmlFor="provider-model">Model</label>
        <div className="model-row">
          {isCli ? (
            <select
              id="provider-model"
              value={cfg.model}
              onChange={(e) => s.updateProvider(editing, { model: e.target.value })}
            >
              <option value="">CLI default</option>
              {cfg.model && !cliModels.some((model) => model.id === cfg.model) && (
                <option value={cfg.model}>{cfg.model} (Saved)</option>
              )}
              {editing === "opencode-cli"
                ? MODEL_GROUPS.map(({ key, label }) => {
                  const group = cliModels.filter(
                    (model) => isOpenCodeModel(model) && modelGroup(model) === key,
                  );
                  return (
                    <optgroup key={key} label={label}>
                      {group.length === 0 ? (
                        <option disabled>
                          {key === "go"
                            ? "Subscribe to OpenCode Go to unlock these models"
                            : "No models returned"}
                        </option>
                      ) : (
                        group.map(({ id, displayName }) => (
                          <option key={id} value={id}>
                            {key === "go"
                              ? "[Go] "
                              : key === "api"
                                ? "[API] "
                                : key === "free"
                                  ? "[Free] "
                                  : `[${id.split("/")[0]}] `}
                            {displayName}
                          </option>
                        ))
                      )}
                    </optgroup>
                  );
                })
                : cliModels.map(({ id, displayName }) => <option key={id} value={id}>{displayName}</option>)}
            </select>
          ) : (
            <select
              id="provider-model"
              value={cfg.model}
              onChange={(e) => s.updateProvider(editing, { model: e.target.value })}
            >
              {!cfg.model && <option value="">Select a model</option>}
              {cfg.model && !models.includes(cfg.model) && <option value={cfg.model}>{cfg.model} (Saved)</option>}
              {models.map((model) => <option key={model} value={model}>{model}</option>)}
            </select>
          )}
          <button
            type="button"
            className="ghost"
            onClick={isCli ? () => {
              refreshRequested.current = true;
              setCliRefresh((current) => current + 1);
            } : () => setModelsRefresh((current) => current + 1)}
            disabled={modelLoading || (isCli && !cliReady)}
            style={{ display: "inline-flex", alignItems: "center", gap: "0.3rem" }}
          >
            <Icon name="retry" size={14} className={modelLoading ? "spin" : undefined} /> Refresh
          </button>
        </div>

        {editing === "opencode-cli" && (
          <>
            <span />
            <span className="hint models-hint">
              Only OpenCode models: Go = subscription · API = API key or credits · Free = free quota.
            </span>
          </>
        )}

        {modelError && (
          <>
            <span />
            <span className="error models-hint" role="status">{modelError}</span>
          </>
        )}

        {isCli && (
          <>
            <label>{PROVIDER_LABELS[editing]}</label>
            <div className="key-row">
              <span role="status" className={currentStatus?.ok ? "ok-msg" : "hint"}>
                {currentStatus?.text ?? "Checking CLI…"}
              </span>
              {editing === "opencode-cli" && (
                <button type="button" className="ghost" onClick={signInOpenCode} disabled={!currentStatus}>
                  Sign in
                </button>
              )}
              <button type="button" className="ghost" onClick={() => setCliCheck((current) => current + 1)} disabled={!currentStatus}>
                Check
              </button>
            </div>
            {deviceLogin && (
              <>
                <span />
                <div className="key-row" role="status">
                  <span className="hint">
                    Enter code <b>{deviceLogin.userCode}</b> on the OpenCode page. Waiting…
                  </span>
                  <button
                    type="button"
                    className="ghost"
                    onClick={() => openUrl(deviceLogin.verificationUrl).catch(() => {})}
                  >
                    Open page
                  </button>
                </div>
              </>
            )}
            {loginNote && (
              <>
                <span />
                <span className="hint models-hint" role="status">{loginNote}</span>
              </>
            )}
          </>
        )}

        {needsKey && (
          <>
            <label>API key</label>
            <div className="key-row">
              <input
                type="password"
                placeholder={hasKey ? "Stored" : "API key"}
                value={keyInput}
                onChange={(e) => setKeyInput(e.target.value)}
              />
              <button className="primary" onClick={saveKey}>
                Save
              </button>
              {hasKey && (
                <button className="ghost" onClick={clearKey}>
                  Clear
                </button>
              )}
            </div>
          </>
        )}

        <label>Translation style</label>
        <div className="translation-style-control">
          <select value={s.tone} onChange={(e) => s.setShared({ tone: e.target.value })}>
            {!TRANSLATION_STYLES.some((style) => style.value === s.tone) && (
              <option value={s.tone}>{s.tone || "None"} (Saved)</option>
            )}
            {TRANSLATION_STYLES.map((style) => (
              <option key={style.value} value={style.value}>{style.label}</option>
            ))}
          </select>
          <span className="hint translation-style-description">
            {TRANSLATION_STYLES.find((style) => style.value === s.tone)?.description
              ?? "Previously saved translation style"}
          </span>
        </div>

        <label>{isCli ? "Reasoning effort" : "Reasoning"}</label>
        {isCli ? (
          editing === "opencode-cli" ? (
            <>
              <input
                id="provider-reasoning"
                list="provider-reasoning-options"
                placeholder="CLI default"
                value={cfg.effort ?? ""}
                onChange={(e) => s.updateProvider(editing, { effort: e.target.value.trim() || undefined })}
              />
              <datalist id="provider-reasoning-options">
                {OPENCODE_EFFORTS.map((effort) => <option key={effort} value={effort} />)}
              </datalist>
            </>
          ) : (
            <select
              id="provider-reasoning"
              value={cfg.effort ?? ""}
              onChange={(e) => s.updateProvider(editing, { effort: e.target.value || undefined })}
            >
              <option value="">CLI default</option>
              {(CLI_EFFORTS[editing] ?? []).map((effort) => (
                <option key={effort} value={effort}>{effort}</option>
              ))}
            </select>
          )
        ) : (
          <label className="chk settings-toggle">
            <input
              type="checkbox"
              checked={s.thinking}
              onChange={(e) => s.setShared({ thinking: e.target.checked })}
            />
            Enabled
          </label>
        )}

        <div className="test-row settings-test-row">
          <button onClick={runTest} disabled={testing || (isCli && !cliReady)}>Test</button>
          {testing && <span className="hint">Testing</span>}
          {test && <span className={test.startsWith("✓") ? "ok-msg" : "error"}>{test}</span>}
        </div>
      </div>

      <details className="settings-section">
        <summary>Advanced</summary>
        <div className="field-grid settings-section-body">
          {!isCli && (
            <>
              <label>Base URL</label>
              <input
                placeholder="Default"
                value={cfg.baseUrl ?? ""}
                onChange={(e) => s.updateProvider(editing, { baseUrl: e.target.value || undefined })}
              />

              <label>Temperature</label>
              <input
                type="number"
                step="0.1"
                min="0"
                max="2"
                value={cfg.temperature ?? 0.3}
                onChange={(e) => s.updateProvider(editing, { temperature: Number(e.target.value) })}
              />
            </>
          )}

          <label>Batch size</label>
          <input
            type="number"
            min="1"
            max="200"
            value={isCli ? cfg.batchSize ?? 20 : s.batchSize}
            onChange={(e) => {
              const batchSize = Number(e.target.value);
              if (isCli) s.updateProvider(editing, { batchSize });
              else s.setShared({ batchSize });
            }}
          />

          {!isCli && (
            <>
              <label>Parallel requests</label>
              <input
                type="number"
                min="1"
                max="16"
                value={s.concurrency}
                onChange={(e) => s.setShared({ concurrency: Number(e.target.value) })}
              />
            </>
          )}

          <label>Rate limit</label>
          <input
            type="number"
            min="0"
            value={s.rpm}
            onChange={(e) => s.setShared({ rpm: Number(e.target.value) })}
          />

          <label>Width guard</label>
          <input
            type="number"
            min="0"
            max="120"
            value={s.maxLineWidth}
            onChange={(e) => s.setShared({ maxLineWidth: Number(e.target.value) })}
          />

          <label className="label-top">Extra prompt</label>
          <div className="prompt-field">
            <textarea
              rows={4}
              placeholder="Instructions for every game"
              value={s.systemPrompt}
              onChange={(e) => s.setShared({ systemPrompt: e.target.value })}
            />
            <button
              type="button"
              className="btn-reset prompt-reset"
              onClick={() => s.resetSystemPrompt()}
              title="Restore the bundled prompt"
            >
              <Icon name="retry" size={13} /> Reset
            </button>
          </div>
        </div>
      </details>

      <details className="settings-section">
        <summary>About</summary>
        <div className="update-row settings-section-body">
          <button
            className="btn-reset"
            onClick={checkUpdate}
            disabled={upState === "checking" || !UPDATES_ENABLED}
            title={UPDATES_ENABLED ? "Check GitHub for a newer release" : "Updates are disabled in development"}
          >
            <Icon name="retry" size={13} className={upState === "checking" ? "spin" : undefined} /> Check
          </button>
          {version && <span className="hint">v{version}</span>}
          {!UPDATES_ENABLED && <span className="hint">Updates disabled in development</span>}
          {upMsg && (
            <span className={upState === "error" ? "error" : upState === "avail" ? "ok-msg" : "hint"}>
              {upMsg}
            </span>
          )}
          {upState === "avail" && upAvail && (
            <button className="primary" onClick={installUpdate} disabled={upInstalling}>
              Install
            </button>
          )}
          {upInstalling && <span className="hint">Installing</span>}
        </div>
      </details>
    </div>
  );
}

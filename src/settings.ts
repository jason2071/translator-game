import { create } from "zustand";
import type { ProviderConfig, ProviderKind } from "./ipc";
import { DEFAULT_MAX_LINE_WIDTH } from "./messageWidth";
// The bundled Thai game-translation guidance, shipped as the default Extra prompt
// (single source of truth: prompts/extra.txt, inlined at build via Vite's ?raw).
import DEFAULT_EXTRA_PROMPT from "../prompts/extra.txt?raw";

// Provider configs are non-secret and live in localStorage. API keys never do —
// they go to the OS keychain via the set_key/has_key/delete_key commands.

const KEY = "rpgtl.settings.v1";

export const PROVIDER_LABELS: Record<ProviderKind, string> = {
  openai: "OpenAI",
  "codex-cli": "Codex CLI",
  "agy-cli": "Antigravity CLI",
  "opencode-cli": "OpenCode CLI",
  openrouter: "OpenRouter",
  local: "Local (Ollama / LM Studio)",
  ollama: "Ollama Cloud",
  anthropic: "Claude (Anthropic)",
  gemini: "Gemini (Google)",
};

/** Compact labels for tight spots (the Run toolbar); Settings keeps the full ones. */
export const PROVIDER_LABELS_SHORT: Record<ProviderKind, string> = {
  openai: "OpenAI",
  "codex-cli": "Codex CLI",
  "agy-cli": "Antigravity CLI",
  "opencode-cli": "OpenCode CLI",
  openrouter: "OpenRouter",
  local: "Local",
  ollama: "Ollama",
  anthropic: "Claude",
  gemini: "Gemini",
};

/** All provider kinds, in display order (top selector + settings tabs). */
export const PROVIDER_KINDS: ProviderKind[] = [
  "local",
  "ollama",
  "openai",
  "codex-cli",
  "agy-cli",
  "opencode-cli",
  "anthropic",
  "gemini",
  "openrouter",
];

const DEFAULTS: Record<ProviderKind, ProviderConfig> = {
  openai: { kind: "openai", model: "gpt-4o-mini", temperature: 0.3 },
  "codex-cli": { kind: "codex-cli", model: "", batchSize: 20 },
  "agy-cli": { kind: "agy-cli", model: "", batchSize: 20 },
  "opencode-cli": { kind: "opencode-cli", model: "", batchSize: 20 },
  openrouter: {
    kind: "openrouter",
    model: "openai/gpt-4o-mini",
    temperature: 0.3,
  },
  local: {
    kind: "local",
    baseUrl: "http://localhost:11434/v1",
    model: "llama3.1",
    temperature: 0.3,
  },
  ollama: {
    kind: "ollama",
    baseUrl: "https://ollama.com",
    model: "gpt-oss:120b",
    temperature: 0.3,
  },
  anthropic: { kind: "anthropic", model: "claude-sonnet-5", temperature: 0.3 },
  gemini: { kind: "gemini", model: "gemini-2.5-flash", temperature: 0.3 },
};

export function isCliProvider(kind: ProviderKind) {
  return kind === "codex-cli" || kind === "agy-cli" || kind === "opencode-cli";
}

interface SettingsState {
  active: ProviderKind;
  /** Provider used for glossary auto-translate — independent of the Run provider. */
  glossaryProvider: ProviderKind;
  providers: Record<ProviderKind, ProviderConfig>;
  tone: string;
  systemPrompt: string;
  /** Whether the bundled default Extra prompt has been seeded once. After that the
   *  user's value — including an empty string they cleared — is respected, so a
   *  cleared prompt no longer reappears on the next launch. */
  promptSeeded: boolean;
  batchSize: number;
  rpm: number;
  /** How many batches a Run keeps in flight (1 = the old serial behaviour). */
  concurrency: number;
  thinking: boolean;
  /** Message-box width limit (half-width chars); 0 disables the overflow guard. */
  maxLineWidth: number;

  setActive: (k: ProviderKind) => void;
  setGlossaryProvider: (k: ProviderKind) => void;
  updateProvider: (k: ProviderKind, patch: Partial<ProviderConfig>) => void;
  setShared: (
    patch: Partial<
      Pick<
        SettingsState,
        "tone" | "systemPrompt" | "batchSize" | "rpm" | "concurrency" | "thinking" | "maxLineWidth"
      >
    >
  ) => void;
  /** Refill the Extra prompt with the bundled default (the "Reset to default" action). */
  resetSystemPrompt: () => void;
  /** The full ProviderConfig for a given provider, merged with shared opts. */
  configFor: (kind: ProviderKind) => ProviderConfig;
  /** The full ProviderConfig for the active (Run) provider. */
  activeConfig: () => ProviderConfig;
  /** The full ProviderConfig for the glossary auto-translate provider. */
  glossaryConfig: () => ProviderConfig;
}

// gemini-1.5-* were retired from the API (404). Bump a stale saved model so a
// returning user isn't stuck with a gemini provider that can't reach any model.
function migrateProviders(
  p: Record<ProviderKind, ProviderConfig>
): Record<ProviderKind, ProviderConfig> {
  if (p.gemini?.model?.startsWith("gemini-1.5")) {
    return { ...p, gemini: { ...p.gemini, model: DEFAULTS.gemini.model } };
  }
  return p;
}

function load(): Partial<SettingsState> {
  try {
    return JSON.parse(localStorage.getItem(KEY) || "{}");
  } catch {
    return {};
  }
}

function persist(s: SettingsState) {
  const { active, glossaryProvider, providers, tone, systemPrompt, promptSeeded, batchSize, rpm, concurrency, thinking, maxLineWidth } = s;
  localStorage.setItem(
    KEY,
    JSON.stringify({ active, glossaryProvider, providers, tone, systemPrompt, promptSeeded, batchSize, rpm, concurrency, thinking, maxLineWidth })
  );
}

const saved = load();

export const useSettings = create<SettingsState>((set, get) => ({
  active: saved.active ?? "openai",
  glossaryProvider: saved.glossaryProvider ?? saved.active ?? "openai",
  providers: migrateProviders({ ...DEFAULTS, ...(saved.providers ?? {}) }),
  tone: saved.tone ?? "natural",
  // Seed the bundled default Extra prompt exactly ONCE (first run). After that the
  // saved value wins — including an empty string the user deliberately cleared — so a
  // cleared prompt stays cleared instead of reappearing on the next launch. The
  // "Reset to default" button brings it back on demand.
  systemPrompt: saved.promptSeeded ? saved.systemPrompt ?? "" : DEFAULT_EXTRA_PROMPT,
  promptSeeded: true,
  batchSize: saved.batchSize ?? 40,
  rpm: saved.rpm ?? 0,
  concurrency: saved.concurrency ?? 4,
  thinking: saved.thinking ?? false,
  maxLineWidth: saved.maxLineWidth ?? DEFAULT_MAX_LINE_WIDTH,

  setActive: (k) => {
    set({ active: k });
    persist(get());
  },
  setGlossaryProvider: (k) => {
    set({ glossaryProvider: k });
    persist(get());
  },
  updateProvider: (k, patch) => {
    set({ providers: { ...get().providers, [k]: { ...get().providers[k], ...patch } } });
    persist(get());
  },
  setShared: (patch) => {
    set(patch as Partial<SettingsState>);
    persist(get());
  },
  resetSystemPrompt: () => {
    set({ systemPrompt: DEFAULT_EXTRA_PROMPT, promptSeeded: true });
    persist(get());
  },
  configFor: (kind) => {
    const s = get();
    const cli = isCliProvider(kind);
    return {
      ...s.providers[kind],
      tone: s.tone,
      systemPrompt: s.systemPrompt || undefined,
      batchSize: cli ? s.providers[kind].batchSize : s.batchSize,
      rpm: s.rpm || undefined,
      concurrency: cli ? 1 : s.concurrency,
      thinking: cli ? undefined : s.thinking,
    };
  },
  activeConfig: () => get().configFor(get().active),
  glossaryConfig: () => get().configFor(get().glossaryProvider),
}));

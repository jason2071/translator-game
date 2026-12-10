import { create } from "zustand";
import {
  api,
  type Character,
  type FileCount,
  type ProjectInfo,
  type Stats,
  type Status,
  type TransUnit,
  type UnitFilter,
  type UnitUpdate,
} from "./ipc";
import { useGlossarySuggest } from "./glossarySuggest";
import { useRecents } from "./recents";
import { useErrors } from "./errors";

/** A contiguous slice of the filtered unit list, starting at absolute `offset`. */
interface UnitWindow {
  offset: number;
  rows: TransUnit[];
}

interface AppStore {
  project: ProjectInfo | null;
  files: FileCount[];
  /** The cast (speaker → gender), for the sidebar character filter. */
  characters: Character[];
  stats: Stats | null;
  /** Total units matching the current filter (the virtualizer's row count). */
  total: number;
  /** The loaded window around the current scroll position (see WINDOW/MARGIN). */
  window: UnitWindow;
  filter: UnitFilter;
  loading: boolean;
  error: string | null;

  openProject: (path: string, sourceLang?: string, targetLang?: string) => Promise<void>;
  closeProject: () => Promise<void>;
  setLanguages: (source: string, target: string) => Promise<void>;
  setGameContext: (text: string) => Promise<void>;
  setEra: (era: string) => Promise<void>;
  setTranslateNames: (on: boolean) => Promise<void>;
  setPoliteParticles: (on: boolean) => Promise<void>;
  /** Thai first-person pronoun policy: "gender" | "ichan" | "omit". */
  setFirstPerson: (mode: string) => Promise<void>;
  /** Thai second-person policy: "context" | "khun". */
  setSecondPerson: (mode: string) => Promise<void>;
  setFilter: (patch: Partial<UnitFilter>) => Promise<void>;
  reloadUnits: () => Promise<void>;
  refreshMeta: () => Promise<void>;
  refreshStats: () => Promise<void>;
  /** Re-count only (post-Run) — updates the scrollbar size without refetching. */
  refreshTotal: () => Promise<void>;
  /** Fetch a fresh window if the visible range is outside/near the loaded one. */
  ensureWindow: (start: number, end: number) => void;
  editUnit: (id: number, translation: string, status?: Status) => Promise<void>;
  /** Bulk-fill the current filter's Untranslated/Failed units with their source
   *  text (status → Draft); reloads the window. Returns rows changed. */
  fillSourceForFilter: () => Promise<number>;
  /** QA repair: cut every line-mismatch row down to its source's line count
   *  (status unchanged); reloads the window. Returns rows changed. */
  trimLineMismatch: () => Promise<number>;
  setStatus: (id: number, status: Status) => Promise<void>;
  applyUnitUpdates: (updates: UnitUpdate[]) => void;
}

// The grid is windowed: we hold only a slice of the filtered list in memory, so a
// 1M-unit project stays light. WINDOW rows are fetched at a time; a new window is
// fetched once the visible range comes within MARGIN of the loaded slice's edge.
const WINDOW = 400;
const MARGIN = 100;

// Guards window writes: reloadUnits and ensureWindow each bump this before their
// fetch and only apply their result if still the latest — so a stale fetch (old
// filter or superseded scroll) never overwrites a newer window.
let winReq = 0;

// Debounce persisting the game context: the store is updated on every keystroke
// (so the textarea stays responsive), but the DB write fires only after typing
// pauses — avoiding a write per keystroke and out-of-order IPC clobbering.
let gameCtxTimer: ReturnType<typeof setTimeout> | undefined;

// Coalesce stats refreshes during a live Run. applyUnitUpdates fires once per
// batch, and getStats runs a full `GROUP BY status` over EVERY unit — cheap once,
// but on a ~1M-unit project, doing it several times a second is a real tax that
// makes each batch heavier and holds a reader open against WAL checkpointing.
// Throttle to at most one refresh per window (trailing): the grid rows still
// patch live (that's a separate set), only the count query is coalesced. The
// exact final counts are restored by TranslateBar's post-run refreshMeta().
const STATS_THROTTLE_MS = 500;
let statsTimer: ReturnType<typeof setTimeout> | undefined;

const EMPTY_WINDOW: UnitWindow = { offset: 0, rows: [] };

export const useStore = create<AppStore>((set, get) => ({
  project: null,
  files: [],
  characters: [],
  stats: null,
  total: 0,
  window: EMPTY_WINDOW,
  filter: {},
  loading: false,
  error: null,

  openProject: async (path, sourceLang, targetLang) => {
    set({ loading: true, error: null });
    try {
      const project = await api.openProject(path, sourceLang, targetLang);
      useRecents.getState().add(project); // remember it for the import-screen history
      useGlossarySuggest.getState().load(project.root); // restore this game's saved panel
      set({ project, filter: {}, window: EMPTY_WINDOW, total: 0 });
      await get().refreshMeta();
      await get().reloadUnits();
    } catch (e) {
      set({ error: String(e) });
    } finally {
      set({ loading: false });
    }
  },

  closeProject: async () => {
    // Cancel any pending game-context write so it can't land on the next project.
    if (gameCtxTimer) clearTimeout(gameCtxTimer);
    if (statsTimer) {
      clearTimeout(statsTimer);
      statsTimer = undefined;
    }

    // Recent projects keep a local snapshot because the import screen has no
    // project open to query. Refresh it immediately before closing instead of
    // leaving the value from the last open — otherwise a completed Run still
    // appears incomplete until the user reopens the project once.
    const project = get().project;
    let recentProject = project;
    if (project) {
      try {
        recentProject = { ...project, stats: await api.getStats() };
      } catch {
        // A failed final read must not prevent closing; retain the newest
        // in-memory stats (or the snapshot from opening) as a safe fallback.
        recentProject = { ...project, stats: get().stats ?? project.stats };
      }
    }

    await api.closeProject();
    if (recentProject) useRecents.getState().add(recentProject);
    useGlossarySuggest.getState().reset();
    useErrors.getState().reset();
    set({ project: null, files: [], characters: [], stats: null, total: 0, window: EMPTY_WINDOW });
  },

  setLanguages: async (source, target) => {
    await api.setLanguages(source, target);
    const p = get().project;
    if (p) set({ project: { ...p, sourceLang: source, targetLang: target } });
  },

  setGameContext: async (text) => {
    // Update the store FIRST (synchronously) so the controlled textarea reflects
    // each keystroke immediately; awaiting the IPC round-trip before setting made
    // the input lag and drop fast keystrokes (notably spaces).
    const p = get().project;
    if (p) set({ project: { ...p, gameContext: text } });
    // Persist after a short pause so we don't write per keystroke.
    if (gameCtxTimer) clearTimeout(gameCtxTimer);
    gameCtxTimer = setTimeout(() => {
      api.setGameContext(text).catch(() => {});
    }, 400);
  },

  setEra: async (era) => {
    // A dropdown (not typed) — update the store and persist immediately.
    const p = get().project;
    if (p) set({ project: { ...p, era } });
    api.setEra(era).catch(() => {});
  },

  setTranslateNames: async (on) => {
    const p = get().project;
    if (p) set({ project: { ...p, translateNames: on } });
    api.setTranslateNames(on).catch(() => {});
  },

  setFirstPerson: async (mode) => {
    // A dropdown (not typed) — update the store and persist immediately.
    const p = get().project;
    if (p) set({ project: { ...p, firstPerson: mode } });
    api.setFirstPerson(mode).catch(() => {});
  },

  setSecondPerson: async (mode) => {
    const p = get().project;
    if (p) set({ project: { ...p, secondPerson: mode } });
    api.setSecondPerson(mode).catch(() => {});
  },

  setPoliteParticles: async (on) => {
    const p = get().project;
    if (p) set({ project: { ...p, politeParticles: on } });
    api.setPoliteParticles(on).catch(() => {});
  },

  setFilter: async (patch) => {
    set({ filter: { ...get().filter, ...patch } });
    await get().reloadUnits();
  },

  // Reset to the first window of the current filter: re-count + fetch window@0.
  reloadUnits: async () => {
    set({ loading: true });
    const req = ++winReq; // invalidate any in-flight ensureWindow (e.g. old filter)
    try {
      const f = get().filter;
      const [total, rows] = await Promise.all([
        api.countUnits(f),
        api.listUnits({ ...f, limit: WINDOW, offset: 0 }),
      ]);
      if (req === winReq) set({ total, window: { offset: 0, rows } });
    } catch (e) {
      set({ error: String(e) });
    } finally {
      set({ loading: false });
    }
  },

  // Full refresh (files + cast + stats) — only after import / translate / apply-TM.
  // The cast list rides here because it only changes on import/classify, like files.
  refreshMeta: async () => {
    const [files, stats, characters] = await Promise.all([
      api.listFiles(),
      api.getStats(),
      api.charactersList().catch(() => [] as Character[]),
    ]);
    set({ files, stats, characters });
  },

  // Stats only — the file list can't change from an edit, so skip that query.
  refreshStats: async () => {
    set({ stats: await api.getStats() });
  },

  refreshTotal: async () => {
    try {
      set({ total: await api.countUnits(get().filter) });
    } catch {
      /* keep the previous total on a transient failure */
    }
  },

  ensureWindow: (start, end) => {
    const { window, total, filter } = get();
    const loStart = window.offset;
    const loEnd = loStart + window.rows.length;
    const needTop = start < loStart || (start - loStart < MARGIN && loStart > 0);
    const needBottom = end >= loEnd || (loEnd - end < MARGIN && loEnd < total);
    if (!needTop && !needBottom) return;
    // Center a WINDOW-sized slice on the visible range, clamped to [0, total).
    const mid = Math.floor((start + end) / 2);
    const offset = Math.max(0, Math.min(mid - Math.floor(WINDOW / 2), Math.max(0, total - WINDOW)));
    if (offset === loStart && window.rows.length > 0) return; // already loaded there
    const req = ++winReq;
    api
      .listUnits({ ...filter, limit: WINDOW, offset })
      .then((rows) => {
        if (req === winReq) set({ window: { offset, rows } });
      })
      .catch(() => {});
  },

  editUnit: async (id, translation, status) => {
    const cur = get().window.rows.find((u) => u.id === id);
    // First edit of an untranslated/failed unit promotes it to Draft.
    const nextStatus: Status =
      status ??
      (cur && (cur.status === "Untranslated" || cur.status === "Failed")
        ? "Draft"
        : cur?.status ?? "Draft");
    await api.updateUnit(id, translation, nextStatus);
    const win = get().window;
    set({
      window: {
        ...win,
        rows: win.rows.map((u) =>
          u.id === id ? { ...u, translation, status: nextStatus } : u
        ),
      },
    });
    await get().refreshStats();
  },

  fillSourceForFilter: async () => {
    const n = await api.copySourceToTranslation(get().filter);
    if (n > 0) {
      await get().reloadUnits();
      await get().refreshStats();
    }
    return n;
  },

  trimLineMismatch: async () => {
    const n = await api.trimLineMismatch();
    if (n > 0) {
      await get().reloadUnits();
      await get().refreshStats();
    }
    return n;
  },

  setStatus: async (id, status) => {
    const cur = get().window.rows.find((u) => u.id === id);
    await api.updateUnit(id, cur?.translation ?? null, status);
    const win = get().window;
    set({
      window: { ...win, rows: win.rows.map((u) => (u.id === id ? { ...u, status } : u)) },
    });
    await get().refreshStats();
  },

  // Apply a batch of Run results the backend already persisted, so the grid fills
  // row-by-row live. Only rows in the loaded window are patched (cheap); rows
  // outside it load correctly the next time they scroll into view.
  applyUnitUpdates: (updates) => {
    if (updates.length === 0) return;
    const byId = new Map(updates.map((u) => [u.id, u]));
    const win = get().window;
    let changed = false;
    const rows = win.rows.map((u) => {
      const up = byId.get(u.id);
      if (up) {
        changed = true;
        return { ...u, translation: up.status === "Failed" && up.translation === null ? u.translation : up.translation, status: up.status };
      }
      return u;
    });
    if (changed) set({ window: { ...win, rows } });
    // Throttled: don't run the full stats scan on every batch (see STATS_THROTTLE_MS).
    if (!statsTimer) {
      statsTimer = setTimeout(() => {
        statsTimer = undefined;
        void get().refreshStats();
      }, STATS_THROTTLE_MS);
    }
  },
}));

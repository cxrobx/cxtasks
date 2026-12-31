import { create } from "zustand";
import { listen } from "@tauri-apps/api/event";
import { DEFAULT_SORT, SORT_OPTIONS } from "@/types/task";
import type { ActiveFilter, Sort } from "@/types/task";
import { api } from "@/lib/tauri";
import type { ViewName } from "@/types/task";
import {
  PANE_FLOOR,
  TRANSPARENCY_DEFAULT,
  transparencyToAlphas,
  type Theme,
} from "@/lib/windowAlpha";
import {
  deriveVaultTheme,
  parseVaultPalette,
  samePalette,
  VAULT_VARS,
  type VaultPalette,
  type VaultTheme,
} from "@/lib/vaultLook";

import { namedTheme } from "@/lib/namedThemes";
import { SESSION_TARGETS, type SessionTarget } from "@/lib/codeThread";
import type { UrgencyLevel } from "@/lib/urgency";

export { PANE_FLOOR, TRANSPARENCY_DEFAULT, transparencyToAlphas, type Theme };

/**
 * What the user CHOSE. `vault` resolves to the vault palette's own mode; everything keyed per
 * theme takes the
 * RESOLVED `Theme`, never this.
 */
export type ThemePreference = Theme | "vault";

/** Where the vault palette in use came from: Onyx just now, the copy kept from
 * last time (Onyx not answering), or nowhere. */
export type VaultLookSource = "onyx" | "cache" | "none";

/** Onyx's server, on its default port. Loopback only — the Rust side refuses
 * anything else. */
export const ONYX_URL = "http://127.0.0.1:8899";

/**
 * How the list is grouped. `section` (default): sectioned board if any, else flat. `project`
 * groups by
 * `tasks.project`. `none` flattens without deleting sections.
 * One axis at a time, never nested.
 */
export type GroupBy = "none" | "section" | "project";

/**
 * Row density, same vocabulary as cxmail. `comfortable`: two lines. `compact`: one, no tags, but
 * blocked,
 * deferred and tripwire badges stay. `ultra`: also drops the reference chip.
 */
export type Density = "comfortable" | "compact" | "ultra";

export const DENSITY_OPTIONS = [
  { value: "comfortable", label: "Comfortable" },
  { value: "compact", label: "Compact" },
  { value: "ultra", label: "Ultra" },
] as const satisfies readonly { value: Density; label: string }[];

/** Row-height estimate per mode; it must follow padding or the scrollbar thumb jumps (gotcha #33). */
export const DENSITY_ROW_ESTIMATE: Record<Density, number> = {
  comfortable: 62,
  compact: 40,
  ultra: 30,
};

export const GROUP_BY_OPTIONS = [
  { value: "none", label: "None" },
  { value: "section", label: "Sections" },
  { value: "project", label: "Project" },
] as const satisfies readonly { value: GroupBy; label: string }[];

/**
 * Blur radius from the same slider, since a wide-open, sharp window is always wrong.
 * Past ~48 the wallpaper becomes `NSVisualEffectView`-like smoke; floor 10, since slight
 * transparency over a
 * sharp desktop looks like a bug. Default lands on 24 (MonoCode's).
 */
const BLUR_MIN = 10;
const BLUR_MAX = 48;

export function transparencyToBlurRadius(transparency: number): number {
  // `Number.isFinite` before the clamp: NaN would reach `invoke` as `null`, which serde refuses,
  // losing the blur.
  const t = Number.isFinite(transparency)
    ? Math.min(1, Math.max(0, transparency))
    : 0;
  return Math.round(BLUR_MIN + t * (BLUR_MAX - BLUR_MIN));
}

/**
 * Opaque base colour per theme. Must track `--bg-primary` in `globals.css`; duplicated because it
 * is the launch
 * colour. `lib.rs` also carries the dark value.
 */
const THEME_BASE_RGB: Record<Theme, readonly [number, number, number]> = {
  dark: [24, 24, 24],
  light: [248, 247, 245],
};

/**
 * The derived palette being worn (vault or named), or `null` for built-in. Cached because slider
 * drags need it
 * every frame. Only `applyTheme` writes it.
 */
let activeVault: VaultTheme | null = null;

/** Which named theme each mode wears (`namedThemes.ts`), by id. */
export type ThemePicks = Record<Theme, string>;

/** The theme actually painted. Written only by `applyTheme`; read by the
 * callers that repaint the window without changing the theme. */
let paintedTheme: Theme = "dark";

/**
 * Put the vault's tokens on `<html>` as inline custom properties, or take every
 * one of them off.
 *
 * Inline on the root beats the `[data-theme]` blocks in `globals.css` (which
 * match that same element), and every rule in the app reads those variables,
 * so this repaints the whole UI with no other change. The tokens the vault does
 * not set — status colours, the card, shadows — fall through to the block for
 * the palette's mode, which is why `data-theme` still carries the resolved
 * theme. Always clears first: a palette whose accent is rejected must not
 * inherit the previous palette's.
 */
function paintVaultVars(vault: VaultTheme | null): void {
  const root = document.documentElement;
  for (const name of VAULT_VARS) root.style.removeProperty(name);
  if (!vault) return;
  for (const [name, value] of Object.entries(vault.vars)) root.style.setProperty(name, value);
}

/**
 * Glass waits for first paint (`startGlass`), or a clear window shows bare wallpaper.
 * `lastSent` sends the radius to the native side only when the integer changes, keeping a drag
 * pure CSS.
 */
let glassReady = false;
let lastSent: { enabled: boolean; radius: number; theme: Theme; base: string } | null = null;

/**
 * Reduce transparency pins the EFFECTIVE transparency to 0, so panes and native window both go
 * opaque.
 * The stored `transparency` is not moved, so turning it off restores the window.
 */
let reduceTransparency = false;

/** What the window should actually render at, once accessibility has its say. */
function effectiveTransparency(transparency: number): number {
  return reduceTransparency ? 0 : transparency;
}

/**
 * Push glass state to AppKit; transparency 0 really turns it off. Radius and colour are re-sent
 * each time.
 * Failures are swallowed: a missing Tauri bridge throws synchronously.
 */
export function applyGlass(transparency: number, theme: Theme): void {
  if (!glassReady) return;
  const t = Math.min(1, Math.max(0, effectiveTransparency(transparency)));
  const enabled = t > 0;
  const radius = transparencyToBlurRadius(t);
  // Use the vault's ground colour while worn, so window and panes match; it is part of the send
  // guard.
  const rgb = activeVault?.base ?? THEME_BASE_RGB[theme];
  const base = rgb.join(" ");
  if (
    lastSent != null &&
    lastSent.enabled === enabled &&
    lastSent.radius === radius &&
    lastSent.theme === theme &&
    lastSent.base === base
  ) {
    return;
  }
  // Radius-only when nothing else moved: the common case during a drag, and it
  // skips re-running the window setup (opacity, background, shadow) 38 times.
  const radiusOnly =
    lastSent != null &&
    lastSent.enabled === enabled &&
    enabled &&
    lastSent.theme === theme &&
    lastSent.base === base;
  lastSent = { enabled, radius, theme, base };
  try {
    const call = radiusOnly
      ? api.glass.setRadius(radius)
      : api.glass.set(enabled, radius, [rgb[0], rgb[1], rgb[2]]);
    void call.catch(() => {
      // Not macOS, or the window is gone. The CSS half still applied.
    });
  } catch {
    // No Tauri runtime at all. CSS-only transparency is the correct
    // degradation — the panes just sit on an unblurred desktop.
  }
}

/** Arm glass once, after first paint; `main.tsx` calls it behind a double `requestAnimationFrame`. */
export function startGlass(): void {
  const paint = () => applyWindow(readTransparency(), paintedTheme);

  // Read the accessibility setting BEFORE arming, so a user who has it on never
  // sees a frame of glass. If the call fails we are not on macOS (or there is no
  // Tauri bridge at all), and `false` is the right answer in both cases.
  try {
    void api.glass
      .reduceTransparency()
      .catch(() => false)
      .then((on) => {
        reduceTransparency = on;
        glassReady = true;
        paint();
      });
  } catch {
    glassReady = true;
    paint();
  }

  // Someone turns this on because they are struggling *now*, so it has to apply
  // without a relaunch. The native half is already handled by the observer in
  // `glass_macos`; this is the CSS half.
  void listen<boolean>("reduce-transparency-changed", (event) => {
    reduceTransparency = event.payload;
    // The guard in `applyGlass` compares against the last values SENT, and the
    // native side has already moved underneath it — so clear it or a flip back
    // to glass is skipped as a no-op and the window stays opaque.
    lastSent = null;
    paint();
  }).catch(() => {
    // No Tauri event bus. The hydrate read above still applied.
  });
}

/** Chrome state that isn't task data, kept out of `taskStore` so a refresh of
 * the board never touches it. Its own store rather than component state so
 * `useKeyboardShortcuts` can reach it through `getState()` like the rest. */
interface UiState {
  /**
   * Sidebar view order, stored here (there is no `views` table). A **sort key over
   * `SIDEBAR_VIEWS`**, never a
   * replacement (see `orderViews`).
   */
  viewOrder: ViewName[];
  /** The right-hand task detail pane. Collapsed = the board gets its width. */
  detailCollapsed: boolean;
  /**
   * Mission Control is a lens on the sidebar selection, deliberately not a `ViewName`, so it
   * needn't answer
   * sections or quick-add.
   */
  missionControl: boolean;
  /**
   * The Ask view is showing (`components/ask/AskView.tsx`), over whatever the
   * sidebar has selected. Not a `ViewName` for `missionControl`'s reason: no
   * task lives in it. Picking anything in the sidebar leaves it. Not saved.
   */
  ask: boolean;
  setAsk: (ask: boolean) => void;
  /**
   * Agent setup collapse: per task, not persisted. Reset keys on `task.id` ALONE, since
   * `updated_at` bumps on every
   * patch and would slam it shut.
   */
  launchCollapsed: boolean;
  /**
   * Sidebar Tags collapsed, **persisted** (unlike `launchCollapsed`): a standing choice for a list
   * nobody curates.
   */
  tagsCollapsed: boolean;
  /** The whole Areas section, independent of each area's nested-project toggle. */
  areasCollapsed: boolean;
  /**
   * Draw the areas and projects with nothing open in them. **Persisted**: it
   * is a standing choice about what the sidebar is for, and re-making it each
   * launch would make "hidden" mean "hidden until you restart".
   */
  showHidden: boolean;
  /**
   * Collapsed areas, **persisted**, keyed by **id**, not name, so a rename keeps the preference
   * (a deleted area leaves a harmless dead id).
   */
  collapsedAreas: string[];
  /**
   * One grouping preference for the whole app, not per view, so the control means the same
   * everywhere.
   */
  groupBy: GroupBy;
  /** How much room a task row gets — see `Density`. */
  density: Density;
  /** One sort preference for the whole app, for `groupBy`'s reason. */
  sort: Sort;
  /**
   * Filters each view or node opens with. Stored here, not in the DB: `projects` is swept on
   * `created_at` (gotcha #36).
   * Keyed by project ID, not name (invariant 17).
   */
  viewFilters: Record<string, ActiveFilter[]>;
  /** The CHOICE — `vault` included. What is painted is `resolveTheme(theme)`. */
  theme: ThemePreference;
  /**
   * Last vault palette, so a `vault` launch paints at once and survives Onyx being off.
   * Re-validated on read,
   * since localStorage is hand-editable.
   */
  vaultLook: VaultPalette | null;
  /** The named theme Light and Dark each mean. Vault ignores both. */
  themePicks: ThemePicks;
  /** Where `vaultLook` came from on the latest check. Not persisted. */
  vaultLookSource: VaultLookSource;
  /** 0 = fully opaque, 1 = as translucent as the current theme allows. */
  transparency: number;
  /** Where "start this task" opens a session. This Mac's choice, like the
   * phone's own. */
  sessionTarget: SessionTarget;
  /** The urgency pill is pressed: Today shows only these. Never stored, and
   * dropped on leaving Today (`UrgencyPill`). */
  todayFocus: UrgencyLevel | null;
  /** The settings sheet. Chrome state like the rest of this store. */
  settingsOpen: boolean;
  toggleDetail: () => void;
  /** Reveal the task inspector without accidentally closing it when it is
   * already visible. Used after capture so the new task has an obvious home. */
  showDetail: () => void;
  toggleMissionControl: () => void;
  toggleLaunchConsole: () => void;
  setGroupBy: (groupBy: GroupBy) => void;
  setDensity: (density: Density) => void;
  setSort: (sort: Sort) => void;
  /** Remember these filters for this view or node. */
  saveViewFilters: (key: string, filters: ActiveFilter[]) => void;
  /** Forget them — the scope goes back to its baseline. */
  forgetViewFilters: (key: string) => void;
  setTheme: (theme: ThemePreference) => void;
  /** Choose what Light or Dark means, and wear it. */
  setThemePick: (mode: Theme, id: string) => void;
  /** Record a vault-look check: a palette from Onyx, or `null` for "Onyx did
   * not answer", which keeps the last good palette. */
  setVaultLook: (palette: VaultPalette | null) => void;
  toggleTags: () => void;
  toggleAreas: () => void;
  toggleShowHidden: () => void;
  expandAreas: () => void;
  toggleArea: (id: string) => void;
  /** Open an area without the risk of shutting it — the counterpart to
   * `showDetail`. Used where something is about to be REVEALED inside an area
   * (the inline "new project" field), which a blind toggle would hide instead. */
  expandArea: (id: string) => void;
  toggleTheme: () => void;
  setTransparency: (value: number) => void;
  setSessionTarget: (target: SessionTarget) => void;
  setTodayFocus: (level: UrgencyLevel | null) => void;
  setSettingsOpen: (open: boolean) => void;
  setViewOrder: (order: ViewName[]) => void;
}

const COLLAPSED_KEY = "cxtasks.detailCollapsed";
const TAGS_KEY = "cxtasks.tagsCollapsed";
const AREAS_SECTION_KEY = "cxtasks.areasCollapsed";
const SHOW_HIDDEN_KEY = "cxtasks.showHidden";
const MISSION_KEY = "cxtasks.missionControl";
const GROUP_KEY = "cxtasks.groupBy";
const THEME_KEY = "cxtasks.theme";
const THEME_PICK_KEYS: Record<Theme, string> = {
  light: "cxtasks.lightTheme",
  dark: "cxtasks.darkTheme",
};
const VAULT_LOOK_KEY = "cxtasks.vaultLook";
const WINDOW_KEY = "cxtasks.transparency";
const SESSION_TARGET_KEY = "cxtasks.sessionTarget";
const VIEW_ORDER_KEY = "cxtasks.viewOrder";
const AREAS_KEY = "cxtasks.collapsedAreas";
const SORT_KEY = "cxtasks.sortBy";
const DENSITY_KEY = "cxtasks.density";
const VIEW_FILTERS_KEY = "cxtasks.viewFilters";

function readFlag(key: string): boolean {
  try {
    return localStorage.getItem(key) === "1";
  } catch {
    return false;
  }
}

function writeFlag(key: string, value: boolean): void {
  try {
    localStorage.setItem(key, value ? "1" : "0");
  } catch {
    // A write failure only costs the preference across restarts.
  }
}

/** Both actions persist collapsed areas through here, so stored and rendered can't disagree. */
function writeAreas(
  next: string[],
  set: (partial: { collapsedAreas: string[] }) => void
): void {
  try {
    localStorage.setItem(AREAS_KEY, JSON.stringify(next));
  } catch {
    // A write failure only costs the preference across restarts.
  }
  set({ collapsedAreas: next });
}

/**
 * Unrecognised falls back to `section`, the pre-grouping behaviour, not a flat list that looks
 * like sections were deleted.
 */
/**
 * Persist a new saved-filters map and apply it.
 *
 * One write path, `writeAreas`' reason: the failure mode of a second is a
 * strip that looks right until the next launch.
 */
function writeViewFilters(
  next: Record<string, ActiveFilter[]>,
  set: (partial: { viewFilters: Record<string, ActiveFilter[]> }) => void
): void {
  try {
    localStorage.setItem(VIEW_FILTERS_KEY, JSON.stringify(next));
  } catch {
    // A write failure only costs the preference across restarts.
  }
  set({ viewFilters: next });
}

function readGroupBy(): GroupBy {
  try {
    const saved = localStorage.getItem(GROUP_KEY);
    return GROUP_BY_OPTIONS.some((o) => o.value === saved)
      ? (saved as GroupBy)
      : "section";
  } catch {
    return "section";
  }
}

/** Exported because `main.tsx` applies density before React mounts, avoiding a reflow. */
export function readDensity(): Density {
  try {
    const saved = localStorage.getItem(DENSITY_KEY);
    return DENSITY_OPTIONS.some((o) => o.value === saved)
      ? (saved as Density)
      : "comfortable";
  } catch {
    return "comfortable";
  }
}

/** Push the density to the DOM. One attribute; `globals.css` does the rest. */
export function applyDensity(density: Density): void {
  document.documentElement.setAttribute("data-density", density);
}

/** Anything unrecognised means `default`, each view's own order (like `readGroupBy`). */
function readSort(): Sort {
  try {
    const raw = localStorage.getItem(SORT_KEY);
    if (!raw) return DEFAULT_SORT;
    const parsed: unknown = JSON.parse(raw);
    if (typeof parsed !== "object" || parsed === null) return DEFAULT_SORT;
    const { key, dir } = parsed as { key?: unknown; dir?: unknown };
    const okKey = SORT_OPTIONS.some((o) => o.value === key);
    const okDir = dir === "asc" || dir === "desc";
    return okKey && okDir ? { key: key as Sort["key"], dir } : DEFAULT_SORT;
  } catch {
    return DEFAULT_SORT;
  }
}

/**
 * Validate each saved filter field by field since it is replayed into a query; drop bad entries to
 * the baseline.
 */
function readViewFilters(): Record<string, ActiveFilter[]> {
  try {
    const raw = localStorage.getItem(VIEW_FILTERS_KEY);
    if (!raw) return {};
    const parsed: unknown = JSON.parse(raw);
    if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) return {};
    const out: Record<string, ActiveFilter[]> = {};
    for (const [key, value] of Object.entries(parsed as Record<string, unknown>)) {
      if (!Array.isArray(value)) continue;
      const chips = value.filter(
        (f): f is ActiveFilter =>
          typeof f === "object" &&
          f !== null &&
          typeof (f as ActiveFilter).facet === "string" &&
          typeof (f as ActiveFilter).op === "string" &&
          typeof (f as ActiveFilter).value === "string"
      );
      out[key] = chips.map((f) => ({ facet: f.facet, op: f.op, value: f.value }));
    }
    return out;
  } catch {
    return {};
  }
}

/**
 * Not reconciled with the canonical list here; `orderViews` does that. An empty array means no
 * opinion.
 */
function readViewOrder(): ViewName[] {
  try {
    const raw = localStorage.getItem(VIEW_ORDER_KEY);
    if (!raw) return [];
    const parsed: unknown = JSON.parse(raw);
    return Array.isArray(parsed)
      ? parsed
          .filter((v): v is ViewName => typeof v === "string")
          // Map saved "all" to "open", or `orderViews` drops it and the row sinks to the bottom.
          .map((v) => (v === ("all" as ViewName) ? ("open" as ViewName) : v))
      : [];
  } catch {
    // Unparseable, or no localStorage. Either way: no opinion.
    return [];
  }
}

/** Empty array covers never, corrupt or no storage (all areas open). Stale ids are harmless. */
function readCollapsedAreas(): string[] {
  try {
    const raw = localStorage.getItem(AREAS_KEY);
    if (!raw) return [];
    const parsed: unknown = JSON.parse(raw);
    return Array.isArray(parsed)
      ? parsed.filter((v): v is string => typeof v === "string")
      : [];
  } catch {
    return [];
  }
}

/**
 * Apply a saved order to the canonical view list.
 *
 * **The saved order is a sort key, never the list itself**, which is the whole
 * robustness property here. Storage answers only "in what sequence"; the
 * constant always answers "which views exist". So:
 *
 * - a key storage names that no longer exists is **dropped** — a renamed or
 *   retired view can't leave a dead row behind, or worse, a row that renders as
 *   `undefined`;
 * - a canonical key storage doesn't mention is **appended** — add a view in a
 *   later build and every user who has ever dragged a row still sees it, at the
 *   bottom where it is visible and movable. Storing the list itself instead
 *   would make a new view invisible to exactly the users who use this feature;
 * - a duplicate is collapsed, because a hand-edited or half-written entry would
 *   otherwise render one row twice under one React key.
 *
 * Same degradation discipline as `readGroupBy`: anything unrecognised falls
 * back to the app as it ships rather than to a broken sidebar.
 */
export function orderViews<T extends ViewName>(
  saved: readonly ViewName[],
  canonical: readonly T[]
): T[] {
  const known = new Map<ViewName, T>(canonical.map((k) => [k, k]));
  const placed = new Set<ViewName>();
  const out: T[] = [];
  for (const key of saved) {
    const match = known.get(key);
    if (match !== undefined && !placed.has(key)) {
      placed.add(key);
      out.push(match);
    }
  }
  for (const key of canonical) if (!placed.has(key)) out.push(key);
  return out;
}

/** Dark stays the default for a fresh install, matching `index.html`'s
 * `data-theme="dark"` so the first paint needs no JS. Exported because
 * `main.tsx` reads it *before* React mounts — see `applyTheme`. */
export function readTheme(): ThemePreference {
  try {
    const saved = localStorage.getItem(THEME_KEY);
    return saved === "light" || saved === "vault" ? saved : "dark";
  } catch {
    return "dark";
  }
}

/** The named themes picked for each mode. An id nothing answers to reads as the
 * mode's built-in theme. */
export function readThemePicks(): ThemePicks {
  const read = (mode: Theme) => {
    let saved: string | null = null;
    try {
      saved = localStorage.getItem(THEME_PICK_KEYS[mode]);
    } catch {
      // No storage: the built-in theme.
    }
    return namedTheme(mode, saved).id;
  };
  return { light: read("light"), dark: read("dark") };
}

function readSessionTarget(): SessionTarget {
  try {
    const saved = localStorage.getItem(SESSION_TARGET_KEY);
    return SESSION_TARGETS.find((t) => t.value === saved)?.value ?? "t3";
  } catch {
    return "t3";
  }
}

/** The persisted vault palette, validated, or `null`. */
export function readVaultLook(): VaultPalette | null {
  try {
    return parseVaultPalette(JSON.parse(localStorage.getItem(VAULT_LOOK_KEY) ?? "null"));
  } catch {
    return null;
  }
}

/** `vault` with no palette yet paints dark, the default (hand-edited storage). */
export function resolveTheme(
  preference: ThemePreference,
  vaultLook: VaultPalette | null = useUiStore.getState().vaultLook
): Theme {
  if (preference === "vault") return vaultLook?.mode ?? "dark";
  return preference;
}

/**
 * Needed by `main.tsx` before mount. `Number.isFinite`: a NaN would pass `!= null` and make the
 * window fully transparent.
 */
export function readTransparency(): number {
  try {
    const saved = Number.parseFloat(localStorage.getItem(WINDOW_KEY) ?? "");
    return Number.isFinite(saved) ? Math.min(1, Math.max(0, saved)) : TRANSPARENCY_DEFAULT;
  } catch {
    return TRANSPARENCY_DEFAULT;
  }
}

/**
 * Set the three pane alphas. Takes the THEME and must re-run on theme change, since `PANE_FLOOR`
 * differs.
 * The CSS write comes FIRST, never gated on the native call, so a failed IPC can't strand a
 * half-transparent window.
 */
export function applyWindow(transparency: number, theme: Theme): void {
  // A vault palette may need a higher floor, and always takes cxmail's sidebar curve.
  const { pane, sidebar, surface } = transparencyToAlphas(
    effectiveTransparency(transparency),
    theme,
    activeVault ? { floor: activeVault.paneFloor, curve: "lead" } : {}
  );
  const root = document.documentElement;
  root.style.setProperty("--alpha-pane", String(pane));
  root.style.setProperty("--alpha-sidebar", String(sidebar));
  root.style.setProperty("--alpha-surface", String(surface));
  applyGlass(transparency, theme);
}

/**
 * Push theme to both `data-theme` and AppKit's `NSApp.appearance`, or menus, sheets and scrollbars
 * stay on the old one.
 */
export function applyTheme(
  preference: ThemePreference,
  vaultLook: VaultPalette | null = readVaultLook(),
  picks: ThemePicks = readThemePicks()
): void {
  const theme = resolveTheme(preference, vaultLook);
  const palette =
    preference === "vault" ? vaultLook : namedTheme(theme, picks[theme]).palette;
  // Palette, `data-theme` and alphas together, before anything paints: the
  // floor and the window colour below both read `activeVault`.
  activeVault = palette ? deriveVaultTheme(palette) : null;
  paintedTheme = theme;
  paintVaultVars(activeVault);
  document.documentElement.setAttribute("data-theme", theme);
  // Pane alphas depend on theme (`PANE_FLOOR`), so re-derive them here; no path may change one
  // without the other.
  applyWindow(readTransparency(), theme);
  // Runs before `createRoot`, so an escape is a white screen. `invoke` throws SYNCHRONOUSLY
  // without the bridge,
  // hence the try as well as `.catch()`.
  try {
    void api.appearance.setNative(theme === "dark").catch(() => {
      // Not macOS, or no window yet. The CSS half still applied.
    });
  } catch {
    // No Tauri runtime at all. CSS-only theming is the correct degradation.
  }
}

export const useUiStore = create<UiState>((set, get) => ({
  detailCollapsed: readFlag(COLLAPSED_KEY),
  missionControl: readFlag(MISSION_KEY),
  ask: false,
  // Always collapsed to begin with; `TaskDetail` re-collapses on every task.
  launchCollapsed: true,
  // `readFlag` is false for an unset key, so the section starts expanded.
  tagsCollapsed: readFlag(TAGS_KEY),
  areasCollapsed: readFlag(AREAS_SECTION_KEY),
  showHidden: readFlag(SHOW_HIDDEN_KEY),
  collapsedAreas: readCollapsedAreas(),
  groupBy: readGroupBy(),
  density: readDensity(),
  sort: readSort(),
  viewFilters: readViewFilters(),
  viewOrder: readViewOrder(),
  theme: readTheme(),
  vaultLook: readVaultLook(),
  themePicks: readThemePicks(),
  vaultLookSource: readVaultLook() ? "cache" : "none",
  transparency: readTransparency(),
  sessionTarget: readSessionTarget(),
  todayFocus: null,
  settingsOpen: false,

  toggleDetail() {
    const next = !get().detailCollapsed;
    writeFlag(COLLAPSED_KEY, next);
    set({ detailCollapsed: next });
  },

  showDetail() {
    if (!get().detailCollapsed) return;
    writeFlag(COLLAPSED_KEY, false);
    set({ detailCollapsed: false });
  },

  setAsk(ask) {
    if (get().ask !== ask) set({ ask });
  },

  toggleMissionControl() {
    const next = !get().missionControl;
    writeFlag(MISSION_KEY, next);
    set({ missionControl: next });
  },

  toggleTags() {
    const next = !get().tagsCollapsed;
    writeFlag(TAGS_KEY, next);
    set({ tagsCollapsed: next });
  },

  toggleAreas() {
    const next = !get().areasCollapsed;
    writeFlag(AREAS_SECTION_KEY, next);
    set({ areasCollapsed: next });
  },

  toggleShowHidden() {
    const next = !get().showHidden;
    writeFlag(SHOW_HIDDEN_KEY, next);
    set({ showHidden: next });
  },

  expandAreas() {
    if (!get().areasCollapsed) return;
    writeFlag(AREAS_SECTION_KEY, false);
    set({ areasCollapsed: false });
  },

  toggleArea(id) {
    const open = get().collapsedAreas;
    writeAreas(
      open.includes(id) ? open.filter((a) => a !== id) : [...open, id],
      set
    );
  },

  expandArea(id) {
    const open = get().collapsedAreas;
    if (!open.includes(id)) return;
    writeAreas(open.filter((a) => a !== id), set);
  },

  toggleLaunchConsole() {
    // Not written to storage — see `launchCollapsed`. It is scoped to the task
    // you are looking at, and every task open resets it.
    set({ launchCollapsed: !get().launchCollapsed });
  },

  setDensity(density) {
    try {
      localStorage.setItem(DENSITY_KEY, density);
    } catch {
      // A write failure only costs the preference across restarts.
    }
    applyDensity(density);
    set({ density });
  },

  setSort(sort) {
    try {
      localStorage.setItem(SORT_KEY, JSON.stringify(sort));
    } catch {
      // A write failure only costs the preference across restarts.
    }
    set({ sort });
  },

  saveViewFilters(key, filters) {
    writeViewFilters({ ...get().viewFilters, [key]: filters.map((f) => ({ ...f })) }, set);
  },

  forgetViewFilters(key) {
    const next = { ...get().viewFilters };
    delete next[key];
    writeViewFilters(next, set);
  },

  setGroupBy(groupBy) {
    try {
      localStorage.setItem(GROUP_KEY, groupBy);
    } catch {
      // A write failure only costs the preference across restarts.
    }
    set({ groupBy });
  },

  setTheme(theme) {
    try {
      localStorage.setItem(THEME_KEY, theme);
    } catch {
      // A write failure only costs the preference across restarts.
    }
    applyTheme(theme, get().vaultLook, get().themePicks);
    set({ theme });
  },

  setThemePick(mode, id) {
    const picks = { ...get().themePicks, [mode]: namedTheme(mode, id).id };
    try {
      localStorage.setItem(THEME_PICK_KEYS[mode], picks[mode]);
    } catch {
      // A write failure only costs the preference across restarts.
    }
    set({ themePicks: picks });
    get().setTheme(mode);
  },

  setVaultLook(palette) {
    const { theme, vaultLook } = get();
    if (!palette) {
      // Onyx is down or has no palette. Keep wearing the last good one —
      // restarting Onyx or quitting Obsidian must not repaint the window.
      set({ vaultLookSource: vaultLook ? "cache" : "none" });
      return;
    }
    // Polled every minute: an unchanged palette must not repaint anything.
    if (vaultLook !== null && samePalette(vaultLook, palette)) {
      set({ vaultLookSource: "onyx" });
      return;
    }
    try {
      localStorage.setItem(VAULT_LOOK_KEY, JSON.stringify(palette));
    } catch {
      // A write failure only costs the palette across restarts.
    }
    if (theme === "vault") applyTheme("vault", palette);
    set({ vaultLook: palette, vaultLookSource: "onyx" });
  },

  toggleTheme() {
    // Flips what is PAINTED: from the vault's light palette the header's moon
    // means "dark", so the toggle leaves the vault for the built-in opposite.
    get().setTheme(resolveTheme(get().theme) === "dark" ? "light" : "dark");
  },

  setTransparency(value) {
    const next = Math.min(1, Math.max(0, value));
    try {
      localStorage.setItem(WINDOW_KEY, String(next));
    } catch {
      // A write failure only costs the preference across restarts.
    }
    // Paint first, store second. This runs on every frame of a slider drag, and
    // the DOM write is what the user is actually watching; putting the Zustand
    // set first would re-render the dialog before the window updates.
    applyWindow(next, paintedTheme);
    set({ transparency: next });
  },

  setSessionTarget(target) {
    try {
      localStorage.setItem(SESSION_TARGET_KEY, target);
    } catch {
      // A write failure only costs the preference across restarts.
    }
    set({ sessionTarget: target });
  },

  setTodayFocus(level) {
    set({ todayFocus: level });
  },

  setSettingsOpen(open) {
    set({ settingsOpen: open });
  },

  setViewOrder(order) {
    try {
      localStorage.setItem(VIEW_ORDER_KEY, JSON.stringify(order));
    } catch {
      // A write failure only costs the preference across restarts.
    }
    set({ viewOrder: order });
  },
}));

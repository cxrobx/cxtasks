/**
 * Transparency arithmetic, outside `uiStore` so `vaultLook.ts` can use it without an import cycle.
 * `uiStore` re-exports it.
 */

/** A theme that can actually be painted. The PREFERENCE (`vault` included) is
 * `ThemePreference` in `uiStore`, and must be resolved before it reaches any of
 * the per-theme tables below. */
export type Theme = "dark" | "light";

/**
 * Transparency 0 to 1, continuous because the right value depends on the wallpaper; independent of
 * `Theme`.
 * 0 is a real destination.
 */
export const TRANSPARENCY_DEFAULT = 0.38;

/**
 * Light needs a far higher floor: over a dark desktop light glass greys and hides secondary text.
 * 0.82 keeps muted text at 3:1 (`glass.test.ts`); consult it before lowering.
 */
export const PANE_FLOOR: Record<Theme, number> = { dark: 0.25, light: 0.82 };

/**
 * DARK's sidebar is far thinner than content, so it reads lighter. Boost the TRANSPARENCY, not the
 * alpha,
 * so slider 0 stays opaque.
 * Only works because dark's bar is painted much lighter (42 vs 24); light and vault palettes use
 * `SIDEBAR_LEAD`.
 */
const SIDEBAR_BOOST = 1.9;
const SIDEBAR_FLOOR = 0.1;

/**
 * cxmail's curve for light and vault palettes: the bar's alpha leads slightly so it never inverts.
 * Light's 0.05 is set by muted-text legibility; dark's 0.12 is for a bar only 1.25× lighter.
 */
export const SIDEBAR_LEAD: Record<Theme, number> = { dark: 0.12, light: 0.05 };

export type SidebarCurve = "boost" | "lead";

export interface AlphaOptions {
  /** Replaces the theme's `PANE_FLOOR` — a vault palette whose text cannot
   * survive the theme's floor gets a higher one (`deriveVaultTheme`). */
  floor?: number;
  /** Defaults to `boost` for dark and `lead` for light; a vault palette always
   * passes `lead`. */
  curve?: SidebarCurve;
}

/**
 * One slider to three alphas: SIDEBAR below content, SURFACE above it, all 1 at t=0.
 * Non-finite input becomes 0, since a NaN alpha paints a pane fully transparent.
 */
export function transparencyToAlphas(
  transparency: number,
  theme: Theme,
  { floor = PANE_FLOOR[theme], curve = theme === "dark" ? "boost" : "lead" }: AlphaOptions = {}
) {
  const t = Number.isFinite(transparency) ? Math.min(1, Math.max(0, transparency)) : 0;
  const pane = 1 - t * (1 - floor);
  const sidebar =
    curve === "boost"
      ? 1 - Math.min(1, t * SIDEBAR_BOOST) * (1 - SIDEBAR_FLOOR)
      : pane * (1 - t * SIDEBAR_LEAD[theme]);
  return {
    pane,
    sidebar,
    surface: pane + (1 - pane) * 0.5,
  };
}

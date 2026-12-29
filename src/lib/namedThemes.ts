/**
 * The named themes: one list for light, one for dark, picked separately.
 *
 * Cream, White, Mist, Graphite and Midnight are cxmail's (`namedThemes.ts`
 * there); CX Vault and Black are the iPhone app's (`Shared/ColorTheme.swift`).
 * Keep the values in step with those two files.
 *
 * Each is painted by the vault's own path (`deriveVaultTheme` → inline CSS
 * variables on `<html>`), which already re-derives light text shades for the
 * glass and raises the pane floor when a palette needs it. A named theme names
 * no accent: green is the accent in every one of them, as on the phone.
 */

import type { RGB } from "@/lib/contrast";
import type { ThemePalette } from "@/lib/vaultLook";
import type { Theme } from "@/lib/windowAlpha";

export interface NamedTheme {
  id: string;
  label: string;
  /** `null` is the built-in block in `globals.css`. */
  palette: ThemePalette | null;
  /** Ground, raised surface and ink, for the picker's swatch. */
  swatch: readonly [RGB, RGB, RGB];
}

function named(id: string, label: string, palette: ThemePalette): NamedTheme {
  return { id, label, palette, swatch: [palette.bgPrimary, palette.bgSurface, palette.ink] };
}

export const LIGHT_THEMES = [
  {
    id: "paper",
    label: "Paper",
    palette: null,
    swatch: [[248, 247, 245], [255, 255, 254], [30, 25, 15]],
  },
  named("cx-vault", "CX Vault", {
    mode: "light",
    bgPrimary: [253, 246, 227],
    bgSidebar: [237, 232, 214],
    bgSurface: [250, 242, 220],
    bgElevated: [253, 246, 227],
    bgInput: [250, 242, 220],
    ink: [0, 0, 0],
    secondary: [51, 51, 51],
    muted: [102, 102, 102],
    faint: [131, 148, 150],
    success: [133, 153, 0],
    error: [220, 50, 47],
    warning: [181, 137, 0],
    info: [38, 139, 210],
  }),
  named("cream", "Cream", {
    mode: "light",
    bgPrimary: [246, 241, 231],
    bgSidebar: [239, 233, 220],
    bgSurface: [251, 248, 241],
    bgElevated: [250, 246, 238],
    bgInput: [251, 248, 241],
    ink: [36, 29, 18],
    secondary: [82, 72, 56],
    muted: [110, 100, 84],
    faint: [150, 140, 122],
  }),
  named("white", "White", {
    mode: "light",
    bgPrimary: [252, 252, 252],
    bgSidebar: [243, 243, 245],
    bgSurface: [255, 255, 255],
    bgElevated: [255, 255, 255],
    bgInput: [255, 255, 255],
    ink: [20, 20, 22],
    secondary: [70, 70, 75],
    muted: [100, 100, 106],
    faint: [140, 140, 146],
  }),
  named("mist", "Mist", {
    mode: "light",
    bgPrimary: [243, 246, 244],
    bgSidebar: [234, 239, 236],
    bgSurface: [250, 251, 250],
    bgElevated: [248, 250, 249],
    bgInput: [250, 251, 250],
    ink: [22, 32, 29],
    secondary: [66, 80, 76],
    muted: [96, 110, 106],
    faint: [136, 148, 144],
  }),
] as const satisfies readonly NamedTheme[];

export const DARK_THEMES = [
  {
    id: "charcoal",
    label: "Charcoal",
    palette: null,
    swatch: [[24, 24, 24], [42, 43, 43], [255, 255, 255]],
  },
  named("cx-vault", "CX Vault", {
    mode: "dark",
    bgPrimary: [26, 26, 26],
    bgSidebar: [21, 21, 21],
    bgSurface: [32, 32, 32],
    bgElevated: [35, 35, 35],
    bgInput: [35, 35, 35],
    ink: [196, 197, 181],
    secondary: [175, 176, 161],
    muted: [154, 155, 140],
    faint: [111, 112, 97],
    success: [166, 226, 46],
    error: [244, 0, 95],
    warning: [250, 132, 25],
    info: [88, 209, 235],
  }),
  named("black", "Black", {
    mode: "dark",
    bgPrimary: [14, 16, 20],
    bgSidebar: [23, 24, 28],
    bgSurface: [28, 28, 30],
    bgElevated: [33, 33, 33],
    bgInput: [33, 33, 33],
    ink: [255, 255, 255],
    secondary: [205, 205, 205],
    muted: [175, 175, 175],
    faint: [143, 143, 143],
  }),
  named("graphite", "Graphite", {
    mode: "dark",
    bgPrimary: [30, 31, 33],
    bgSidebar: [37, 38, 41],
    bgSurface: [44, 45, 49],
    bgElevated: [56, 57, 62],
    bgInput: [37, 38, 41],
    ink: [240, 240, 242],
    secondary: [200, 201, 205],
    muted: [152, 154, 160],
    faint: [114, 116, 122],
  }),
  named("midnight", "Midnight", {
    mode: "dark",
    bgPrimary: [16, 22, 36],
    bgSidebar: [21, 28, 45],
    bgSurface: [28, 36, 56],
    bgElevated: [38, 48, 72],
    bgInput: [21, 28, 45],
    ink: [234, 239, 248],
    secondary: [192, 202, 220],
    muted: [140, 152, 174],
    faint: [104, 116, 138],
  }),
] as const satisfies readonly NamedTheme[];

export const THEMES_BY_MODE: Record<Theme, readonly NamedTheme[]> = {
  light: LIGHT_THEMES,
  dark: DARK_THEMES,
};

/** The theme with this id, or the mode's built-in one: a stored id can come
 * from a newer build, or name nothing at all. */
export function namedTheme(mode: Theme, id: string | null | undefined): NamedTheme {
  const list = THEMES_BY_MODE[mode];
  return list.find((t) => t.id === id) ?? list[0];
}

import { THEMES_BY_MODE } from "@/lib/namedThemes";
import { triplet } from "@/lib/contrast";
import { cn } from "@/lib/utils";
import type { Theme } from "@/lib/windowAlpha";
import { useUiStore } from "@/stores/uiStore";

/**
 * What Light and Dark each mean: a named theme per mode, picked by its swatch.
 *
 * A click wears the theme, switching mode if it has to. A pick that waited
 * silently for the other mode would look like a button that does nothing.
 */
export function ThemeSettings() {
  const picks = useUiStore((s) => s.themePicks);
  const wearing = useUiStore((s) => s.theme);
  const setThemePick = useUiStore((s) => s.setThemePick);

  return (
    <div className="mt-2.5 flex flex-col gap-2.5">
      {(["light", "dark"] as const satisfies readonly Theme[]).map((mode) => (
        <div
          key={mode}
          role="radiogroup"
          aria-label={mode === "light" ? "Light theme" : "Dark theme"}
          className="grid grid-cols-5 gap-1.5"
        >
          {THEMES_BY_MODE[mode].map((t) => {
            const picked = picks[mode] === t.id;
            const [ground, surface, ink] = t.swatch;
            return (
              <button
                key={t.id}
                type="button"
                role="radio"
                aria-checked={picked}
                onClick={() => setThemePick(mode, t.id)}
                className="group flex min-w-0 flex-col items-center gap-1 outline-none"
              >
                <span
                  aria-hidden
                  className={cn(
                    "flex h-8 w-full items-center gap-1 rounded-md border px-1.5",
                    "group-focus-visible:ring-1 group-focus-visible:ring-accent",
                    picked && wearing === mode
                      ? "border-accent ring-1 ring-accent"
                      : picked
                        ? "border-accent/60"
                        : "border-border group-hover:border-content-faint"
                  )}
                  style={{ background: `rgb(${triplet(ground)})` }}
                >
                  <span
                    className="text-[12px] font-semibold"
                    style={{ color: `rgb(${triplet(ink)})` }}
                  >
                    Aa
                  </span>
                  <span
                    className="ml-auto h-3.5 w-4 rounded-[3px]"
                    style={{
                      background: `rgb(${triplet(surface)})`,
                      boxShadow: `inset 0 0 0 1px rgb(${triplet(ink)} / 0.12)`,
                    }}
                  />
                </span>
                <span
                  className={cn(
                    "w-full truncate text-center text-[10px]",
                    picked ? "text-content" : "text-content-faint"
                  )}
                >
                  {t.label}
                </span>
              </button>
            );
          })}
        </div>
      ))}
    </div>
  );
}

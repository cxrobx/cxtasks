/**
 * Icon colour: Apple's system colours as NAMED hues (`--hue-*` per theme in `globals.css`), so one
 * stored value
 * works in both. Only for icons: labels stay ink, since these are ~2:1 on light.
 */

export const HUES = [
  "blue",
  "red",
  "green",
  "orange",
  "amber",
  "purple",
  "teal",
  "pink",
  "sand",
  "grey",
] as const;

export type Hue = (typeof HUES)[number];

/** The palette a name is hashed into. `grey` is left out: it is the colour of
 * "put away" (Archive), and a live project drawn in it reads as dormant. */
const AUTO: readonly Hue[] = HUES.filter((h) => h !== "grey");

function isHue(value: string): value is Hue {
  return (HUES as readonly string[]).includes(value);
}

/**
 * Honours `stored` if it names a hue, else hashes the lower-cased NAME, so colour is stable across
 * machines
 * (a rename recolours). FNV-1a, so anagrams differ.
 */
export function hueFor(name: string, stored?: string | null): Hue {
  if (stored && isHue(stored)) return stored;
  let h = 0x811c9dc5;
  for (const ch of name.toLowerCase()) {
    h ^= ch.codePointAt(0)!;
    h = Math.imul(h, 0x01000193);
  }
  return AUTO[(h >>> 0) % AUTO.length];
}

/** An inline style that paints an icon in `hue`. Inline rather than a
 * `text-hue-*` class built from the name: Tailwind only emits classes it can
 * find spelled out in the source, and a template string is not spelled out. */
export function hueStyle(hue: Hue): { color: string } {
  return { color: `rgb(var(--hue-${hue}))` };
}

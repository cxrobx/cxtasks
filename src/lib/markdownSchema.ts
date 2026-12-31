import { defaultSchema, type Options as SanitizeSchema } from "rehype-sanitize";
import allowlist from "../../crates/cxtasks-core/src/markdown_allowlist.json";

/**
 * What embedded HTML in agent-written prose may mount: `defaultSchema` plus inline SVG and `style`
 * attributes.
 * Out: `script`, `iframe`, `<style>` elements, `on*`, `foreignObject`, `<use href>`,
 * `javascript:`/`data:` URLs.
 * `style` attributes can't run code; `<style>` selectors could reach outside the note.
 * Tag and attribute lists are shared with the MCP's write-time render check.
 */
type Entry = NonNullable<NonNullable<SanitizeSchema["attributes"]>[string]>[number];
const nameOf = (e: Entry): string => (typeof e === "string" ? e : String(e[0]));

const SVG_TAGS = new Set(allowlist.svg);
const shared = allowlist.attributes as Record<string, string[]>;
const defaults = defaultSchema.attributes ?? {};

/**
 * rehype-sanitize's entries go FIRST, as some carry value constraints the JSON can't express, then
 * the
 * shared list's other names.
 */
function attributesFor(tag: string): Entry[] {
  const own = defaults[tag] ?? [];
  const have = new Set(own.map(nameOf));
  const wanted = [...(shared[tag] ?? []), ...(SVG_TAGS.has(tag) ? allowlist.svgAttributes : [])];
  return [...own, ...wanted.filter((n) => !have.has(n))];
}

const ATTRIBUTE_TAGS = new Set([
  ...Object.keys(defaults),
  ...Object.keys(shared),
  ...allowlist.svg,
]);

/** Everything sanitize lets through — the schema is data, so it is exported for the test. */
export const markdownSchema: SanitizeSchema = {
  ...defaultSchema,
  tagNames: [...allowlist.html, ...allowlist.svg],
  // `href` on SVG is only `textPath`'s, and the protocol table below still
  // refuses anything but http(s)/mailto, so `<use href="evil.svg#x">`-style
  // reaches are moot: `use` isn't a tag here at all.
  attributes: Object.fromEntries([...ATTRIBUTE_TAGS].map((t) => [t, attributesFor(t)])),
  protocols: {
    ...defaultSchema.protocols,
    href: ["http", "https", "mailto"],
    src: ["http", "https"],
  },
  strip: ["script", "style"],
  // Clobbering is off: the `user-content-` prefix breaks `marker-end="url(#a)"` in SVG, and the
  // app addresses
  // nothing by id.
  clobber: [],
  clobberPrefix: "",
};

import { open } from "@tauri-apps/plugin-shell";

/** Schemes we will hand to the OS. Everything else is ignored, silently. */
const ALLOWED = new Set(["http:", "https:", "mailto:"]);

/**
 * Open a link from agent-authored markdown. Keep the scheme allow-list: `open(1)` would launch
 * local files
 * and apps. Never throws, since `invoke` throws synchronously without the Tauri bridge.
 */
export async function openUrl(href: string): Promise<void> {
  let scheme: string;
  try {
    scheme = new URL(href).protocol;
  } catch {
    return; // Relative or malformed — nothing sensible to open.
  }
  if (!ALLOWED.has(scheme)) return;
  try {
    await open(href);
  } catch {
    // No IPC bridge (browser/test), or the OS refused. Not worth surfacing.
  }
}

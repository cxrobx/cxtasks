/**
 * Which machines may run tasks. Mostly read to answer "why has nothing run": switched off, asleep
 * or capped.
 * No control for `executors_ready`, `last_seen_at` or `gate`: these are OBSERVED, and a settable
 * one could route work
 * to a machine that can't run it.
 * No "add a host" button: a host row appears when that machine's runner starts.
 */
import { useCallback, useEffect, useState } from "react";

import { api, type HostEntry, type ToolTier } from "@/lib/tauri";

const TIERS: ToolTier[] = ["read-only", "shell", "write"];

/** Why this host is not going to run anything, in the order the user should
 *  check them — configuration before liveness, because a disabled host that is
 *  also asleep is a configuration problem. */
function idleReason(h: HostEntry): string | null {
  if (!h.capability.enabled) return "switched off";
  if (h.capability.paused) return "paused";
  if (!h.alive) return "not reporting in";
  if (h.capability.executors_ready.length === 0) {
    return h.capability.last_seen_at ? "no agent installed" : "has not checked in yet";
  }
  return null;
}

export function HostSettings() {
  const [hosts, setHosts] = useState<HostEntry[] | null>(null);
  const [note, setNote] = useState<{ kind: "ok" | "err"; text: string } | null>(null);
  const [busy, setBusy] = useState<string | null>(null);

  const refresh = useCallback(async () => {
    try {
      setHosts(await api.hosts.list());
    } catch (e) {
      setNote({ kind: "err", text: String(e) });
    }
  }, []);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  /**
   * Re-read the truth after every action, since this screen is used to decide whether something is
   * broken.
   */
  const run = async (label: string, fn: () => Promise<void>) => {
    setBusy(label);
    setNote(null);
    try {
      await fn();
    } catch (e) {
      setNote({ kind: "err", text: String(e) });
    } finally {
      setBusy(null);
      await refresh();
    }
  };

  if (!hosts) return <p className="text-[11px] text-content-faint">Checking…</p>;

  if (hosts.length === 0) {
    return (
      <p className="text-[11px] text-content-faint">
        No hosts have registered. A machine appears here when its background runner starts —
        there is nothing to add by hand.
      </p>
    );
  }

  return (
    <div className="space-y-2.5">
      {hosts.map((h) => {
        const c = h.capability;
        const idle = idleReason(h);
        return (
          <div key={c.id} className="rounded border border-border px-2.5 py-2">
            <div className="flex items-baseline gap-2">
              <span className="text-[12px] font-medium text-content">{c.label}</span>
              {h.is_this_host && (
                <span className="text-[10px] text-content-faint">this Mac</span>
              )}
              {c.takes_unassigned && (
                <span className="text-[10px] text-accent">default</span>
              )}
              <span className="ml-auto text-[10px] text-content-faint">
                {idle ? idle : "ready"}
              </span>
            </div>

            <p className="mt-0.5 text-[11px] text-content-muted">
              {c.max_tier} · {c.workspaces.join(" + ")}
              {c.max_concurrent > 0 && ` · ${c.max_concurrent} at a time`}
              {c.headroom_pct > 0 && ` · leaves ${c.headroom_pct}% of the budget`}
            </p>

            {/* The mirror set, because "no mirror of this repo yet" is the most
                common reason a remote host is refused, and it is invisible
                otherwise. */}
            {!c.workspaces.includes("live") && (
              <p className="mt-0.5 text-[11px] text-content-faint">
                {h.mirrors.length === 0
                  ? "no repos mirrored here yet"
                  : `${h.mirrors.length} repo${h.mirrors.length === 1 ? "" : "s"} mirrored`}
                {h.mirror_remote ? "" : " · no mirror destination set, so none will be"}
              </p>
            )}

            <div className="mt-1.5 flex flex-wrap items-center gap-1.5">
              <label className="text-[11px] text-content-muted">
                Ceiling{" "}
                <select
                  className="rounded border border-border bg-surface px-1 py-0.5 text-[11px]"
                  value={c.max_tier}
                  disabled={busy !== null}
                  onChange={(e) =>
                    void run("tier", () =>
                      api.hosts.setPolicy(c.id, { max_tier: e.target.value as ToolTier })
                    )
                  }
                >
                  {TIERS.map((t) => (
                    <option key={t} value={t}>
                      {t}
                    </option>
                  ))}
                </select>
              </label>

              <button
                type="button"
                className="rounded border border-border px-1.5 py-0.5 text-[11px]"
                disabled={busy !== null}
                onClick={() =>
                  void run("enabled", () =>
                    api.hosts.setPolicy(c.id, { enabled: !c.enabled })
                  )
                }
              >
                {c.enabled ? "Switch off" : "Switch on"}
              </button>

              {/* Only a machine holding the repos can take unassigned work. */}
              {!c.takes_unassigned && c.workspaces.includes("live") && (
                <button
                  type="button"
                  className="rounded border border-border px-1.5 py-0.5 text-[11px]"
                  disabled={busy !== null}
                  onClick={() => void run("default", () => api.hosts.setDefault(c.id))}
                >
                  Make default
                </button>
              )}

              {/* No remove button for this machine: the local runner would just re-add itself on
                  the next tick. */}
              {!h.is_this_host && (
                <button
                  type="button"
                  className="rounded border border-border px-1.5 py-0.5 text-[11px] text-content-faint"
                  disabled={busy !== null}
                  onClick={() => void run("remove", () => api.hosts.remove(c.id).then(() => {}))}
                >
                  Forget
                </button>
              )}
            </div>
          </div>
        );
      })}

      {note && (
        <p
          className={
            note.kind === "err" ? "text-[11px] text-danger" : "text-[11px] text-content-muted"
          }
        >
          {note.text}
        </p>
      )}
    </div>
  );
}

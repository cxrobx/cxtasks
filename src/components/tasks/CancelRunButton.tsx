import { useState } from "react";
import { Loader2, Square } from "lucide-react";
import { api } from "@/lib/tauri";
import { cn } from "@/lib/utils";

/**
 * Cancel only sets a flag the runner polls every 250ms (`paths::cancel_flag_path`), so "Stopping…"
 * stays until
 * the run's status changes. No confirm: partial text is kept and "Undo this run" is the real undo.
 */
export function CancelRunButton({
  runId,
  className,
}: {
  runId: string;
  className?: string;
}) {
  const [state, setState] = useState<"idle" | "asked" | "gone">("idle");

  if (state === "gone") {
    // The runner said this run was already terminal. Saying so beats a button
    // that silently does nothing — the run finished between paint and click,
    // which is common on a short run and is not an error.
    return <span className="text-[10px] text-content-faint">already finished</span>;
  }

  return (
    <button
      type="button"
      disabled={state === "asked"}
      title="Stop this run. It keeps whatever it has already produced."
      onClick={(e) => {
        // The run row sits inside clickable cards on both surfaces; without
        // this, stopping a run also selects it.
        e.stopPropagation();
        setState("asked");
        void api.runs
          .cancel(runId)
          .then((accepted) => setState(accepted ? "asked" : "gone"))
          .catch(() => setState("idle"));
      }}
      className={cn(
        "flex shrink-0 items-center gap-1 rounded px-1.5 py-0.5 text-[10px] font-medium",
        "text-error hover:bg-error/15 disabled:opacity-60",
        className
      )}
    >
      {state === "asked" ? (
        <>
          <Loader2 size={9} className="animate-spin" />
          Stopping…
        </>
      ) : (
        <>
          <Square size={9} className="fill-current" />
          Stop
        </>
      )}
    </button>
  );
}

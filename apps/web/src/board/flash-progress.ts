// How a running flash reads in the UI: the sidebar badge and the flash toast
// say the same thing, on both hosts.

import type { FlashProgress } from "@/lib/bindings/FlashProgress";

/** "resetting board", "writing 42%", "done", "failed at 42%". */
export function flashProgressLabel(progress: FlashProgress): string {
  switch (progress.phase) {
    case "syncing":
      return "resetting board";
    case "writing":
      return `writing ${progress.percent}%`;
    case "done":
      return "done";
    case "error":
      return `failed at ${progress.percent}%`;
  }
}

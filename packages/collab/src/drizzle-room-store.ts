import { db } from "@microflow/db";
import { flow } from "@microflow/db/schema/flow";
import { eq } from "drizzle-orm";
import { flowPreviewOfState } from "./flow-preview";
import { mergeDocumentStates, type RoomStore } from "./room-store";

/**
 * Production `RoomStore`: the Yjs document lives in `flow.ydoc`, and every
 * save writes its nodes and edges beside it as `flow.preview`.
 *
 * The only file in this package that imports the database — `YjsServer`
 * takes the store as a constructor argument, so room lifecycle and
 * persistence policy stay testable without one.
 */
export const drizzleRoomStore: RoomStore = {
  async load(flowId) {
    const record = await db.query.flow.findFirst({
      where: eq(flow.id, flowId),
      columns: { ydoc: true },
    });
    return record?.ydoc ? new Uint8Array(record.ydoc) : null;
  },

  /**
   * Merge into the row under a row lock, so a save from another instance
   * (an overlapping deploy) can neither be overwritten nor interleave between
   * our read and our write. A deleted flow has no row and the save is a no-op.
   *
   * The preview is taken from the merged state, in the same statement, so the
   * two columns never describe different documents, and `previewAt` is set to
   * this save's `updatedAt` to say so. A state the preview cannot be read from
   * stores `NULL`, which the next list recomputes; it never stops the document
   * from being saved.
   */
  async save(flowId, state) {
    await db.transaction(async (tx) => {
      const [row] = await tx
        .select({ ydoc: flow.ydoc })
        .from(flow)
        .where(eq(flow.id, flowId))
        .for("update");
      if (!row) return;

      const merged = mergeDocumentStates(row.ydoc ? new Uint8Array(row.ydoc) : null, state);
      const preview = flowPreviewOfState(merged);
      const savedAt = new Date();
      await tx
        .update(flow)
        .set({
          ydoc: Buffer.from(merged),
          preview,
          previewAt: preview ? savedAt : null,
          updatedAt: savedAt,
        })
        .where(eq(flow.id, flowId));
    });
  },
};

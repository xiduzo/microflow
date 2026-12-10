import { db } from "@microflow/db";
import { flow } from "@microflow/db/schema/flow";
import { eq } from "drizzle-orm";
import { flowPreviewOfState } from "./flow-preview";
import { unionOfStates, type RoomStore } from "./room-store";

/**
 * Production `RoomStore`: the Yjs document lives in `flow.ydoc`, and every
 * save writes its outline beside it as `flow.preview`.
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
   * A room's save usually skips the merge: when the row still holds the
   * bytes the room last read or wrote (`hint.basis`), nothing else wrote the
   * document and `state` is written as it is, with the outline the room read
   * from its live doc (`hint.preview`). Only a row another writer changed is
   * decoded and merged (see `unionOfStates`).
   *
   * The preview always describes the state written in the same statement,
   * so the two columns never describe different documents, and `previewAt`
   * is set to this save's `updatedAt` to say so. A state the preview cannot be
   * read from stores `NULL`, which the next list recomputes; it never stops
   * the document from being saved.
   */
  async save(flowId, state, hint) {
    await db.transaction(async (tx) => {
      const [row] = await tx
        .select({ ydoc: flow.ydoc })
        .from(flow)
        .where(eq(flow.id, flowId))
        .for("update");
      if (!row) return;

      const union = unionOfStates(row.ydoc ? new Uint8Array(row.ydoc) : null, state, hint);
      const preview = hint && !union.merged ? hint.preview : flowPreviewOfState(union.state);
      const savedAt = new Date();
      await tx
        .update(flow)
        .set({
          ydoc: Buffer.from(union.state),
          preview,
          previewAt: preview ? savedAt : null,
          updatedAt: savedAt,
        })
        .where(eq(flow.id, flowId));
    });
  },
};

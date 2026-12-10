/**
 * Leva's schema helpers, without Leva.
 *
 * A node builds its control schema on every render, selected or not, so the
 * helpers it builds it with sit on the canvas chunk. Leva's own `button` and
 * `folder` are plain object factories, but importing them pulls the whole
 * Leva module (and its deps) into that chunk — the panel that actually reads
 * the schema is loaded lazily (`./leva-settings-panel`).
 *
 * These return exactly what Leva's do (`controls.test.ts` holds them to it),
 * so the schema the panel hands to `useControls` is unchanged.
 */
import type { button as levaButton, folder as levaFolder } from "leva";

export const button: typeof levaButton = (onClick, settings) =>
  ({
    type: "BUTTON",
    onClick,
    settings: { disabled: false, ...settings },
  }) as unknown as ReturnType<typeof levaButton>;

export const folder: typeof levaFolder = ((schema: unknown, settings?: object) =>
  ({
    type: "FOLDER",
    schema,
    settings: { collapsed: false, ...settings },
  })) as unknown as typeof levaFolder;

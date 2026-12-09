import { memo, type ComponentType, type MemoExoticComponent } from "react";

/**
 * The props React Flow rewrites on every frame of a drag (and on a resize or a
 * z-order change) that no node reads. A node's position is applied by React
 * Flow's own wrapper element, so the node component has nothing to redraw when
 * only these move.
 *
 * A node that starts reading one of them must take it off this list first —
 * until then it is neither compared by {@link nodePropsEqual} nor present in
 * the container context (`node-context.ts`).
 */
export const VOLATILE_NODE_PROPS = [
  "positionAbsoluteX",
  "positionAbsoluteY",
  "dragging",
  "width",
  "height",
  "zIndex",
] as const;

export type VolatileNodeProp = (typeof VOLATILE_NODE_PROPS)[number];

const VOLATILE: ReadonlySet<string> = new Set(VOLATILE_NODE_PROPS);

/**
 * Whether two sets of node props would render the same node: every prop but
 * the {@link VOLATILE_NODE_PROPS} is identical. Deliberately an exclusion list
 * — a prop this file has never heard of still triggers a render.
 */
export function nodePropsEqual(previous: object, next: object): boolean {
  const a = previous as Record<string, unknown>;
  const b = next as Record<string, unknown>;
  for (const key in a) {
    if (VOLATILE.has(key)) continue;
    if (!Object.is(a[key], b[key])) return false;
  }
  for (const key in b) {
    if (VOLATILE.has(key)) continue;
    if (!(key in a)) return false;
  }
  return true;
}

/** `props` without the {@link VOLATILE_NODE_PROPS}. */
export function withoutVolatileNodeProps<P extends object>(props: P): Omit<P, VolatileNodeProp> {
  const rest: Record<string, unknown> = {};
  for (const key in props) {
    if (!VOLATILE.has(key)) rest[key] = props[key];
  }
  return rest as Omit<P, VolatileNodeProp>;
}

/**
 * Wrap a node component for React Flow's `nodeTypes`, so a node that is merely
 * being dragged does not render. Applied to every entry by the generated
 * `node-types.generated.ts`.
 */
export function memoNode<P extends object>(
  Component: ComponentType<P>,
): MemoExoticComponent<ComponentType<P>> {
  return memo(Component, nodePropsEqual);
}

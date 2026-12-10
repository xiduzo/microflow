import { describe, expect, test } from "bun:test";
import { classifyClose } from "@microflow/collab/protocol";
import { decideRoomAccess, openRoomSocket, type RoomGateDeps, type RoomGateDecision } from "./room-gate";

class Denied extends Error {
  constructor(readonly kind: "not-found" | "denied") {
    super(kind);
  }
}

function deps(overrides: Partial<RoomGateDeps>): RoomGateDeps {
  return {
    getSession: async () => ({ user: { id: "u1" } }),
    requireAccess: async () => ({ role: "editor" }),
    classifyDenial: (error) => (error instanceof Denied ? error.kind : null),
    ...overrides,
  };
}

/** The verdict a client reaches for the gate's close. */
async function verdict(overrides: Partial<RoomGateDeps>) {
  const decision = await decideRoomAccess(deps(overrides));
  if (decision.ok) throw new Error("expected a refusal");
  return { code: decision.code, verdict: classifyClose(decision.code) };
}

describe("websocket room gate", () => {
  test("an editor is admitted with write, a viewer read-only", async () => {
    expect(await decideRoomAccess(deps({}))).toEqual({ ok: true, userId: "u1", canWrite: true });
    expect(await decideRoomAccess(deps({ requireAccess: async () => ({ role: "viewer" }) }))).toEqual(
      { ok: true, userId: "u1", canWrite: false },
    );
  });

  test("a real denial is terminal", async () => {
    const result = await verdict({
      requireAccess: async () => {
        throw new Denied("denied");
      },
    });
    expect(result).toEqual({ code: 4403, verdict: "terminal" });
  });

  test("a missing flow is terminal, as flow-gone", async () => {
    const result = await verdict({
      requireAccess: async () => {
        throw new Denied("not-found");
      },
    });
    expect(result).toEqual({ code: 4404, verdict: "terminal" });
  });

  test("a database failure while checking access is retryable, not access-lost", async () => {
    const result = await verdict({
      requireAccess: async () => {
        throw new Error("connect ETIMEDOUT");
      },
    });
    expect(result).toEqual({ code: 1011, verdict: "retry" });
  });

  test("a failing session lookup is retryable too", async () => {
    const result = await verdict({
      getSession: async () => {
        throw new Error("pool not ready");
      },
    });
    expect(result).toEqual({ code: 1011, verdict: "retry" });
  });

  test("no session is the bounded re-auth case", async () => {
    expect(await verdict({ getSession: async () => null })).toEqual({ code: 1008, verdict: "reauth" });
  });
});

describe("opening a room socket", () => {
  const delay = <T>(ms: number, value: T) =>
    new Promise<T>((resolve) => setTimeout(() => resolve(value), ms));

  function harness(decision: RoomGateDecision, decideMs = 0) {
    const events: string[] = [];
    return {
      events,
      deps: {
        prefetch: () => {
          events.push("prefetch");
          return () => events.push("release");
        },
        decide: async () => {
          events.push("decide");
          const result = await delay(decideMs, decision);
          events.push("decided");
          return result;
        },
        refuse: (code: number) => events.push(`refuse ${code}`),
        join: async ({ canWrite }: { userId: string; canWrite: boolean }) => {
          events.push(`join ${canWrite ? "write" : "read"}`);
        },
      },
    };
  }

  test("the room load starts before the decision and the join waits for it", async () => {
    const { events, deps } = harness({ ok: true, userId: "u1", canWrite: true });
    await openRoomSocket(deps);
    expect(events).toEqual(["prefetch", "decide", "decided", "join write", "release"]);
  });

  test("a refused socket is closed, never joined, and the room hold released", async () => {
    const { events, deps } = harness({ ok: false, code: 4403, reason: "Forbidden" });
    await openRoomSocket(deps);
    expect(events).toEqual(["prefetch", "decide", "decided", "refuse 4403", "release"]);
  });

  test("the hold is released even when the join throws", async () => {
    const { events, deps } = harness({ ok: true, userId: "u1", canWrite: false });
    deps.join = async () => {
      throw new Error("boom");
    };
    await expect(openRoomSocket(deps)).rejects.toThrow("boom");
    expect(events.at(-1)).toBe("release");
  });

  test("the load overlaps the access check: open takes the longer, not the sum", async () => {
    const check = 100;
    const load = 100;
    let loaded: Promise<void> = Promise.resolve();
    const started = performance.now();
    await openRoomSocket({
      prefetch: () => {
        loaded = delay(load, undefined);
        return () => {};
      },
      decide: () => delay(check, { ok: true, userId: "u1", canWrite: true } as const),
      refuse: () => {},
      // The join waits for the room the prefetch is loading.
      join: () => loaded,
    });
    const elapsed = performance.now() - started;
    // In series it could not be under check + load.
    expect(elapsed).toBeLessThan(check + load - 30);
  });
});

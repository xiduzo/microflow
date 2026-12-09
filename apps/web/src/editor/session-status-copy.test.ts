import { describe, expect, test } from "bun:test";
import type { FlowSessionStatus } from "@/session";
import { describeSessionStatus } from "./session-status-copy";

const base: FlowSessionStatus = {
  kind: "saved",
  readOnly: false,
  unsyncedChanges: 0,
  lastSavedAt: null,
  accessLost: null,
  serverRestarting: false,
  localError: null,
  saveFailing: false,
};

const describe_ = (patch: Partial<FlowSessionStatus>) => describeSessionStatus({ ...base, ...patch });

describe("session status copy", () => {
  test("a healthy local flow shows nothing", () => {
    expect(describe_({ kind: "local" })).toBeNull();
  });

  test("a local flow that is not being stored says so, as an error", () => {
    expect(describe_({ kind: "local-unsaved", localError: "IndexedDB is blocked." })).toMatchObject({
      label: "Not saving locally",
      tone: "bad",
    });
  });

  test("a slow local store is a warning that it is still trying", () => {
    expect(describe_({ kind: "local-slow", localError: "Still loading." })).toMatchObject({
      label: "Saving locally is slow",
      tone: "warn",
    });
  });

  test("offline counts unsynced changes", () => {
    expect(describe_({ kind: "offline", unsyncedChanges: 1 })?.label).toBe("Offline · 1 unsynced change");
    expect(describe_({ kind: "offline", unsyncedChanges: 3 })?.label).toBe(
      "Offline · 3 unsynced changes",
    );
    expect(describe_({ kind: "offline" })?.canRetry).toBe(true);
  });

  test("a failing save is a warning, not 'Saving…'", () => {
    expect(describe_({ kind: "saving" })?.label).toBe("Saving…");
    expect(describe_({ kind: "saving", saveFailing: true })).toMatchObject({
      label: "Not saved yet",
      tone: "warn",
    });
  });

  test("view only with held edits says they can't be saved", () => {
    expect(describe_({ kind: "read-only", readOnly: true })?.label).toBe("View only");
    expect(describe_({ kind: "read-only", readOnly: true, unsyncedChanges: 2 })).toMatchObject({
      label: "View only · 2 local changes not saved",
      tone: "warn",
    });
  });

  test("a server restart is reconnecting, not an error", () => {
    expect(describe_({ kind: "offline", serverRestarting: true })).toMatchObject({
      label: "Server restarting",
      tone: "busy",
      canRetry: false,
    });
  });

  test("access lost names who refused", () => {
    const label = (reason: string, code: number) =>
      describe_({ kind: "access-lost", readOnly: true, accessLost: { reason, code } })?.label;
    expect(label("Unauthorized", 1008)).toBe("Signed out");
    expect(label("Forbidden", 1008)).toBe("No access"); // an older server
    expect(label("Forbidden", 4403)).toBe("No access");
    expect(label("Access revoked", 4401)).toBe("Access removed");
    expect(label("Flow not found", 4404)).toBe("Flow deleted");
  });

  test("retry is offered only where it can help", () => {
    const retry = (code: number) =>
      describe_({ kind: "access-lost", readOnly: true, accessLost: { reason: "", code } })?.canRetry;
    expect(retry(4404)).toBe(false);
    expect(retry(4401)).toBe(false);
    expect(retry(1008)).toBe(true);
  });

  test("a copy shown before the server confirms the sign-in says so, and offers no retry", () => {
    expect(describe_({ kind: "checking-sign-in", readOnly: true })).toMatchObject({
      label: "Checking sign-in…",
      tone: "busy",
      canRetry: false,
    });
    expect(describe_({ kind: "offline-copy", readOnly: true })).toMatchObject({
      label: "Offline · view only",
      tone: "warn",
      canRetry: false,
    });
    const offline = describe_({ kind: "offline-copy", readOnly: true, unsyncedChanges: 1 });
    expect(offline?.label).toBe("Offline · view only · 1 unsynced change");
    expect(offline?.detail).toContain("1 unsynced change is kept on this device");
  });
});

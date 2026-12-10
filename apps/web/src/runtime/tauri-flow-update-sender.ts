import { invokeCommand } from "@/platform/ipc";
import { isResyncError } from "./flow-sync";
import type { FlowDispatch, FlowUpdateSender, SendResult } from "./flow-update-sender";

/** Production `FlowUpdateSender` over the Tauri `flow_update` IPC command. */
export class TauriFlowUpdateSender implements FlowUpdateSender {
  async send(dispatch: FlowDispatch): Promise<SendResult> {
    const response = await invokeCommand({
      type: "flow_update",
      sync: dispatch.sync,
      brokers: dispatch.brokers,
      providers: dispatch.providers,
    });
    if (response.success) return { ok: true };
    return { ok: false, error: response.error, resync: isResyncError(response.error) };
  }
}

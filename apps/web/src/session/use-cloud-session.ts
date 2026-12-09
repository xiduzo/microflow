import {
  createCloudSession,
  type CreateCloudSessionOptions,
  type FlowSession,
} from "./flow-session";
import { cloudSessionKey } from "./session-registry";
import { useRegisteredSession } from "./use-registered-session";

export function useCloudSession(options: CreateCloudSessionOptions): FlowSession {
  return useRegisteredSession(cloudSessionKey(options.user.id, options.flowId), () =>
    createCloudSession(options),
  );
}

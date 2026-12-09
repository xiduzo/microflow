import type { AppRouter } from "@microflow/api/routers/index";

import { env } from "@microflow/env/web";
import { QueryCache, QueryClient } from "@tanstack/react-query";
import { createTRPCClient, httpBatchLink, httpLink, splitLink } from "@trpc/client";
import { createTRPCOptionsProxy } from "@trpc/tanstack-react-query";
import { toast } from "sonner";
import { isDesktop } from "@/platform/platform";
import { wantsErrorToast } from "./query-error-toast";

export const queryClient = new QueryClient({
  defaultOptions: {
    queries: {
      // Every mutation invalidates what it changes, so a short freshness
      // window only drops the refetch on each mount and window focus.
      staleTime: 30 * 1000,
    },
  },
  queryCache: new QueryCache({
    onError: (error, query) => {
      // A prefetch on hover that nothing reads yet: the user asked for nothing.
      if (!wantsErrorToast(query)) return;
      toast.error(error.message, {
        action: {
          label: "retry",
          onClick: query.invalidate,
        },
      });
    },
  }),
});

/** What both links share: the endpoint, the desktop bearer token, the session cookie. */
const linkOptions = {
  url: `${env.VITE_SERVER_URL}/trpc`,
  headers() {
    if (isDesktop()) {
      const token = localStorage.getItem("bearer_token");
      if (token) {
        return { Authorization: `Bearer ${token}` };
      }
    }
    return {};
  },
  fetch(url: URL | RequestInfo, options?: RequestInit) {
    return fetch(url, {
      ...options,
      credentials: "include",
    });
  },
} satisfies Parameters<typeof httpLink>[0];

export const trpcClient = createTRPCClient<AppRouter>({
  links: [
    // A batch answers when its slowest procedure does. `supporters.*` waits on
    // an external API, so it travels alone and holds nothing else up.
    splitLink({
      condition: (op) => op.path.startsWith("supporters."),
      true: httpLink(linkOptions),
      false: httpBatchLink(linkOptions),
    }),
  ],
});

export const trpc = createTRPCOptionsProxy<AppRouter>({
  client: trpcClient,
  queryClient,
});

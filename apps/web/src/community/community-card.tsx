import { Link } from "@tanstack/react-router";
import { ReactFlowProvider } from "@xyflow/react";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import { BookmarkIcon, GitForkIcon } from "lucide-react";
import { toast } from "sonner";
import type { FlowEdge, FlowNode } from "@microflow/collab";

import { trpc } from "@/lib/trpc";
import { applyOptimistic, cacheEdit, rollback } from "@/lib/optimistic";
import {
  bookmarkedIn,
  withBookmarkCountMoved,
  withBookmarkSet,
  type ViewerFlags,
} from "./bookmark-cache";
import { authClient } from "@/account/auth-client";
import { FlowThumbnail } from "@/flows/flow-thumbnail";
import { Button } from "@/ui/button";
import { Icon, type IconName } from "@/ui/icon";
import {
  Card,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@/ui/card";
import { cn } from "@/ui/utils";

export type CommunityAuthor = {
  id: string;
  name: string;
  image: string | null;
  collabColor: string;
  collabIcon: string;
};

// The one public entry of this vertical: routes take the flags hook from here.
export { useWithViewerFlags } from "./viewer-flags";

/**
 * A published flow as a card shows it: what the community endpoints return,
 * plus the viewer's own flags (`isOwn`, `bookmarked`), which come from
 * `community.viewerFlags` and are merged in by `useWithViewerFlags`.
 */
export type CommunityFlow = {
  id: string;
  name: string;
  color?: string | null;
  description: string | null;
  publishedAt: string | Date | null;
  nodes: FlowNode[];
  edges: FlowEdge[];
  author: CommunityAuthor;
  isOwn: boolean;
  bookmarkCount: number;
  forkCount: number;
  bookmarked: boolean;
};

/**
 * Toggle a bookmark. The viewer's flag for the flow flips at once and every
 * cached card of it counts one up or down; a failure puts both back. Only the
 * viewer's bookmark list is refetched, since which flows are in it is the one
 * thing the flip cannot show.
 */
export function useToggleBookmark() {
  const queryClient = useQueryClient();
  const { data: session } = authClient.useSession();
  const isSignedIn = !!session?.user;

  /** What each cached flags query that covers the flow says about its bookmark. */
  const shownBookmarked = (flowId: string) =>
    queryClient
      .getQueriesData({ queryKey: trpc.community.viewerFlags.pathKey() })
      .map(([, flags]) => bookmarkedIn(flags, flowId))
      .filter((shown) => shown !== undefined);

  const mutation = useMutation(
    trpc.community.toggleBookmark.mutationOptions({
      onMutate: ({ flowId }) => {
        // Where the bookmark stands, as far as the cached flags know. Flags
        // that have not loaded read as "not bookmarked"; `onSuccess` corrects
        // that from the server's answer.
        const bookmarked = !shownBookmarked(flowId).some(Boolean);
        const by = bookmarked ? 1 : -1;
        return applyOptimistic(queryClient, [
          cacheEdit<ViewerFlags>(trpc.community.viewerFlags.pathKey(), (flags) =>
            withBookmarkSet(flags, flowId, bookmarked),
          ),
          // Each query that carries cards, by name: `viewerFlags` shares the
          // `community` path and holds no cards.
          ...[
            trpc.community.list.pathKey(),
            trpc.community.get.pathKey(),
            trpc.community.byAuthor.pathKey(),
            trpc.community.bookmarks.pathKey(),
          ].map((queryKey) =>
            cacheEdit(queryKey, (data) => withBookmarkCountMoved(data, flowId, by)),
          ),
        ]);
      },
      onSuccess: (result, { flowId }) => {
        // The flip assumed the cached flags were right about where the
        // bookmark stood. When they did not cover the flow, or the server
        // ended up elsewhere, ask it for the flags and every card again.
        const shown = shownBookmarked(flowId);
        if (shown.length === 0 || shown.some((flag) => flag !== result.bookmarked)) {
          queryClient.invalidateQueries({ queryKey: trpc.community.pathKey() });
        }
      },
      onError: (error, _variables, snapshot) => {
        rollback(queryClient, snapshot);
        // A flags fetch the edit cancelled before it had data has nothing to
        // roll back to: ask again.
        queryClient.invalidateQueries({ queryKey: trpc.community.viewerFlags.pathKey() });
        toast.error(error.message);
      },
      onSettled: () => {
        queryClient.invalidateQueries({ queryKey: trpc.community.bookmarks.pathKey() });
      },
    })
  );

  return (flowId: string) => {
    if (!isSignedIn) {
      toast.info("Sign in to bookmark flows");
      return;
    }
    mutation.mutate({ flowId });
  };
}

export function BookmarkButton({
  flow,
  size = "sm",
}: {
  flow: CommunityFlow;
  size?: "sm" | "lg";
}) {
  const toggleBookmark = useToggleBookmark();

  return (
    <Button
      variant="outline"
      size={size}
      onClick={(event) => {
        event.stopPropagation();
        toggleBookmark(flow.id);
      }}
      title={flow.bookmarked ? "Remove bookmark" : "Bookmark this flow"}
    >
      <BookmarkIcon
        className={cn("size-4", flow.bookmarked && "fill-current")}
      />
      <span className="tabular-nums">{flow.bookmarkCount}</span>
    </Button>
  );
}

/** The identity users configure in their settings — same as collaborator faces. */
export function CollabFace({
  author,
  size = 20,
  iconClassName = "size-3",
}: {
  author: CommunityAuthor;
  size?: number;
  iconClassName?: string;
}) {
  return (
    <div
      title={author.name}
      style={{ backgroundColor: author.collabColor, width: size, height: size }}
      className="shrink-0 rounded-full text-white flex items-center justify-center"
    >
      <Icon icon={author.collabIcon as IconName} className={iconClassName} />
    </div>
  );
}

export function AuthorLink({
  author,
  className,
}: {
  author: CommunityAuthor;
  className?: string;
}) {
  return (
    <Link
      to="/u/$userId"
      params={{ userId: author.id }}
      onClick={(event) => event.stopPropagation()}
      className={cn(
        "flex items-center gap-1.5 min-w-0 hover:underline",
        className
      )}
    >
      <CollabFace author={author} />
      <span className="truncate">{author.name}</span>
    </Link>
  );
}

export function CommunityFlowCard({ flow }: { flow: CommunityFlow }) {
  return (
    <Card className="relative pt-0 hover:bg-muted/40 transition">
      {/* The whole card is the link (so hovering it preloads the flow); the
          author and bookmark controls sit above it and keep their own clicks. */}
      <Link
        to="/community/$flowId"
        params={{ flowId: flow.id }}
        aria-label={flow.name}
        className="absolute inset-0 z-10 rounded-2xl outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-inset"
      />
      <div className="aspect-video border-b bg-background">
        <ReactFlowProvider>
          <FlowThumbnail nodes={flow.nodes} edges={flow.edges} />
        </ReactFlowProvider>
      </div>

      {/* Drawn over the link but transparent to the pointer, except the controls. */}
      <CardHeader className="relative z-20 pointer-events-none">
        <CardTitle className="flex items-center gap-2 min-w-0">
          <span
            style={{ backgroundColor: flow.color ?? "var(--foreground)" }}
            className="size-2.5 shrink-0 rounded-full"
          />
          <span className="truncate">{flow.name}</span>
        </CardTitle>

        {flow.description && (
          <CardDescription className="line-clamp-2">
            {flow.description}
          </CardDescription>
        )}

        <div
          className="pointer-events-auto flex items-center gap-3 text-sm text-muted-foreground pt-1"
          onClick={(event) => event.stopPropagation()}
        >
          <AuthorLink author={flow.author} className="mr-auto" />
          <span
            className="flex items-center gap-1 tabular-nums"
            title={`Copied ${flow.forkCount} times`}
          >
            <GitForkIcon className="size-3.5" />
            {flow.forkCount}
          </span>
          <BookmarkButton flow={flow} />
        </div>
      </CardHeader>
    </Card>
  );
}

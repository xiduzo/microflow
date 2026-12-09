import {
  BadgeCheck,
  Bell,
  ChevronsUpDown,
  CreditCard,
  GemIcon,
  Heart,
  LogIn,
  LogOut,
  PickaxeIcon,
  Sparkles,
  User,
  User2Icon,
} from "lucide-react";
import { useEffect, useState } from "react";
import { Link, useNavigate } from "@tanstack/react-router";
import { useQuery, useQueryClient, type QueryClient } from "@tanstack/react-query";
import { toast } from "sonner";

import { authClient } from "@/account/auth-client";
import {
  forgetUserOnDevice,
  rememberSignedInUser,
  rememberedUser,
} from "@/account/remembered-user";
import { createSessionEndTracker, noteSigningOut } from "@/account/session-end";
import { trpc } from "@/lib/trpc";
import { useActiveFlowStore } from "@/flows/active-flow";
import { isDesktop } from "@/platform/platform";
import { Avatar, AvatarFallback, AvatarImage } from "@/ui/avatar";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuGroup,
  DropdownMenuItem,
  DropdownMenuLabel,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/ui/dropdown-menu";
import {
  SidebarMenu,
  SidebarMenuButton,
  SidebarMenuItem,
  useSidebar,
} from "@/ui/sidebar";
import { Icon, type IconName } from "@/ui/icon";

type User = {
  id: string;
  name: string;
  email: string;
  image?: string | null;
} | null;

type Props = {
  user: User;
};

/**
 * Nothing of an account stays cached for the next one on this device: its
 * flows and profile go, the copies of its flows kept on this device and the
 * device's memory of who signed in (ADR-0051) go, and the Community is asked
 * again for the cards it marked as theirs or bookmarked.
 */
function forgetAccount(queryClient: QueryClient, userId: string): void {
  void forgetUserOnDevice(userId);
  queryClient.removeQueries({ queryKey: trpc.flow.pathKey() });
  queryClient.removeQueries({ queryKey: trpc.profile.pathKey() });
  void queryClient.invalidateQueries({ queryKey: trpc.community.pathKey() });
}

/**
 * Remember on this device who the server says is signed in, so a cold load of
 * a cloud flow can show their copy before it answers (ADR-0051). Forget an
 * account whose sign-in ended without the "Log out" below: the session
 * expired, the user signed out in another tab, or this page load's first
 * answer says the remembered user is no longer signed in. Only on the
 * server's word (`isSignedOut`); a server that cannot be reached ends nothing.
 */
function useForgetAccountOnSessionEnd(queryClient: QueryClient): void {
  const auth = authClient.useSession();
  const [endedUser] = useState(() => createSessionEndTracker(rememberedUser()?.id ?? null));
  const { data, error, isPending } = auth;
  useEffect(() => {
    if (data?.user) rememberSignedInUser(data.user);
    const userId = endedUser({ data, error, isPending });
    if (userId === null) return;
    forgetAccount(queryClient, userId);
    noteSigningOut(false);
  }, [endedUser, queryClient, data, error, isPending]);
}

export function NavUser({ user }: Props) {
  const { isMobile } = useSidebar();
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  useForgetAccountOnSessionEnd(queryClient);
  const setActiveFlowId = useActiveFlowStore((s) => s.setActiveFlowId);

  // Fetch user profile settings if signed in
  const { data: profile } = useQuery({
    ...trpc.profile.get.queryOptions(),
    enabled: !!user,
  });

  const { data: supporterStatus } = useQuery({
    ...trpc.supporters.myStatus.queryOptions(),
    enabled: !!user,
    staleTime: 5 * 60 * 1000,
  });
  const isSupporter = supporterStatus?.isSupporter ?? false;

  if (!user) {
    return (
      <SidebarMenu className="w-full">
        <SidebarMenuItem>
          <SidebarMenuButton
            size="lg"
            className="w-full"
            render={(props) => <Link to="/login" {...props} />}
          >
            <div className="flex aspect-square size-8 items-center justify-center rounded-lg bg-yellow-700 text-yellow-100">
              <User2Icon />
            </div>
            <div className="grid flex-1 text-left text-sm leading-tight">
              <span className="truncate font-medium">Sign in</span>
              <span className="truncate text-xs text-muted-foreground">
                Or create a new account
              </span>
            </div>
          </SidebarMenuButton>
        </SidebarMenuItem>
      </SidebarMenu>
    );
  }

  const collabColor = profile?.settings.collabColor ?? "#4338ca";
  const collabIcon = (profile?.settings.collabIcon ?? "Cat") as IconName;

  return (
    <SidebarMenu className="w-full">
      <SidebarMenuItem>
        <DropdownMenu>
          <DropdownMenuTrigger
            className="w-full"
            render={
              <SidebarMenuButton
                size="lg"
                className="data-[state=open]:bg-sidebar-accent w-full data-[state=open]:text-sidebar-accent-foreground"
              />
            }
          >
            <div className="relative aspect-square size-8 shrink-0">
              <div
                className="size-8 rounded-lg bg-card-foreground flex items-center justify-center"
                style={{
                  backgroundColor: collabColor ?? "var(--foreground)",
                }}
              >
                <Icon icon={collabIcon} size={16} className="text-white" />
              </div>
              {isSupporter ? (
                <Heart
                  className="absolute -top-1 -left-1 size-3! dark:fill-rose-200 fill-rose-600"
                  aria-label="Supporter"
                />
              ) : null}
            </div>
            <div className="grid flex-1 text-left text-sm leading-tight">
              <span className="truncate font-medium">
                {profile?.name ?? user.name}
              </span>
              <span className="truncate text-xs text-muted-foreground">
                {user.email}
              </span>
            </div>
            <ChevronsUpDown className="ml-auto" />
          </DropdownMenuTrigger>

          <DropdownMenuContent
            className="w-(--radix-dropdown-menu-trigger-width) min-w-56 rounded-lg"
            side={isMobile ? "bottom" : "right"}
            align="end"
            sideOffset={4}
          >
            <DropdownMenuGroup>
              <DropdownMenuLabel className="p-0 font-normal">
                <div className="flex items-center gap-2 px-1 py-1.5 text-left text-sm">
                  <div className="relative h-8 w-8 shrink-0">
                    <div
                      className="h-8 w-8 rounded-lg flex items-center justify-center"
                      style={{ backgroundColor: collabColor }}
                    >
                      <Icon
                        icon={collabIcon}
                        size={16}
                        className="text-white"
                      />
                    </div>
                    {isSupporter ? (
                      <Heart
                        className="absolute -top-0.5 -left-0.5 size-2! dark:fill-rose-200 fill-rose-600"
                        aria-label="Supporter"
                      />
                    ) : null}
                  </div>
                  <div className="grid flex-1 text-left text-sm leading-tight">
                    <span className="truncate font-medium">
                      {profile?.name ?? user.name}
                    </span>
                    <span className="truncate text-xs">{user.email}</span>
                  </div>
                </div>
              </DropdownMenuLabel>
            </DropdownMenuGroup>
            {/* <DropdownMenuSeparator />
            <DropdownMenuGroup>
              <DropdownMenuItem>
                <GemIcon />
                Upgrade to Pro
              </DropdownMenuItem>
            </DropdownMenuGroup> */}
            <DropdownMenuSeparator />
            <DropdownMenuGroup>
              <DropdownMenuItem onClick={() => navigate({ to: "/profile" })}>
                <User />
                Profile
              </DropdownMenuItem>
            </DropdownMenuGroup>
            <DropdownMenuSeparator />
            <DropdownMenuItem
              onClick={async () => {
                // This sign-out leaves the page by itself, below.
                noteSigningOut(true);
                try {
                  await authClient.signOut({
                    fetchOptions: {
                      onSuccess: () => {
                        if (isDesktop()) {
                          localStorage.removeItem("bearer_token");
                        }
                        forgetAccount(queryClient, user.id);
                        setActiveFlowId("local");
                        navigate({ to: "/" });
                      },
                      onError: (error) => {
                        noteSigningOut(false);
                        toast.error(error.error.message || "Failed to sign out");
                      },
                    },
                  });
                } catch (error) {
                  noteSigningOut(false);
                  throw error;
                }
              }}
            >
              <LogOut />
              Log out
            </DropdownMenuItem>
          </DropdownMenuContent>
        </DropdownMenu>
      </SidebarMenuItem>
    </SidebarMenu>
  );
}

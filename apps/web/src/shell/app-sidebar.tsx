import * as React from "react";
import { useQuery } from "@tanstack/react-query";
import {
  BookIcon,
  CircuitBoardIcon,
  CodeIcon,
  EarthIcon,
  LibraryBigIcon,
  BotIcon,
  RadioTowerIcon,
  WaypointsIcon,
} from "lucide-react";

import { NavMain } from "@/shell/nav-main";
import { NavSecondary } from "@/shell/nav-secondary";
import { NavUser } from "@/account/nav-user";
import {
  Sidebar,
  SidebarContent,
  SidebarFooter,
  SidebarHeader,
  SidebarRail,
} from "@/ui/sidebar";
import { FlowSwitcher, LOCAL_FLOW } from "@/flows/flow-switcher";
import { NavMicrocontroller } from "@/board/nav-microcontroller";
import { NavDownloadStudio } from "@/platform/nav-download-studio";
import { authClient } from "@/account/auth-client";
import { trpc } from "@/lib/trpc";
import { useActiveFlowStore } from "@/flows/active-flow";
import { useMemo } from "react";

export function AppSidebar({ ...props }: React.ComponentProps<typeof Sidebar>) {
  const { data: session } = authClient.useSession();
  const user = session?.user ?? null;
  const activeFlowId = useActiveFlowStore((s) => s.activeFlowId);

  // Id, name and colour only: the sidebar draws no thumbnails, and
  // `flow.list` carries each flow's outline for them.
  const { data: cloudFlows } = useQuery({
    ...trpc.flow.listSummaries.queryOptions(),
    enabled: !!user,
  });

  const flows = useMemo(() => {
    const allFlows = [LOCAL_FLOW];

    // A disabled query still serves what it cached, so check the session too:
    // signed out, the previous user's flows must not stay in the switcher.
    if (user && cloudFlows) {
      allFlows.push(...cloudFlows.owned, ...cloudFlows.collaborated);
    }

    return allFlows;
  }, [user, cloudFlows]);

  const activeFlow = useMemo(() => {
    return flows.find((f) => f.id === activeFlowId) ?? LOCAL_FLOW;
  }, [flows, activeFlowId]);

  return (
    <>
      <Sidebar collapsible="icon" variant="inset" {...props}>
        <SidebarHeader>
          <FlowSwitcher
            flows={flows}
            user={user}
            activeFlowDescription={
              activeFlow.id !== "local"
                ? "Stored in the cloud"
                : "Stored on this device"
            }
          />
        </SidebarHeader>
        <SidebarContent>
          <NavMicrocontroller />
          <NavDownloadStudio />
          <NavMain
            groups={[
              {
                title: activeFlow.name,
                routes: [
                  {
                    title: "Edit flow",
                    icon: WaypointsIcon,
                    url: `/flow/${activeFlow.id}/graph`,
                  },
                  {
                    title: "Show circuit",
                    icon: CircuitBoardIcon,
                    url: `/flow/${activeFlow.id}/circuit`,
                  },
                  {
                    title: "Show code",
                    icon: CodeIcon,
                    url: `/flow/${activeFlow.id}/code`,
                    badge: "beta",
                  },
                ],
              },
              {
                title: "General",
                routes: [
                  {
                    title: "My flows",
                    url: "/",
                    icon: BookIcon,
                  },
                  {
                    title: "Community",
                    url: "/community",
                    icon: EarthIcon,
                  },
                  {
                    title: "Templates",
                    url: "/templates",
                    icon: LibraryBigIcon,
                  },
                  // {
                  //   title: "Learning",
                  //   url: "/learning",
                  //   icon: GraduationCapIcon,
                  // },
                ],
              },
              // Shown in both hosts: the browser runs the Mqtt/Figma/Llm nodes
              // itself (ADR-0009) and reads these stores, so hiding the pages on
              // web left those nodes unconfigurable there.
              {
                title: "Configuration",
                routes: [
                  {
                    title: "MQTT",
                    url: "/configuration/mqtt",
                    icon: RadioTowerIcon,
                  },
                  {
                    title: "LLM",
                    url: "/configuration/llm",
                    icon: BotIcon,
                  },
                ],
              },
            ]}
          />
          <NavSecondary className="mt-auto" />
        </SidebarContent>
        <SidebarFooter>
          <NavUser user={user} />
        </SidebarFooter>
        <SidebarRail />
      </Sidebar>
    </>
  );
}

import { Boxes, GitPullRequest, KeyRound, Layers3, ListChecks, Network } from "lucide-react";

export const navigationGroups = [
  {
    label: "Workloads",
    items: [
      { url: "/jobs", title: "Jobs", icon: ListChecks },
      { url: "/fleets", title: "Fleets", icon: Boxes },
    ],
  },
  {
    label: "Infrastructure",
    items: [
      { url: "/templates", title: "Templates", icon: Layers3 },
      { url: "/pools", title: "Template pools", icon: Network },
    ],
  },
  {
    label: "Access & audit",
    items: [
      { url: "/auth", title: "Authentication", icon: KeyRound },
      { url: "/settings/access-tokens", title: "Access tokens", icon: KeyRound },
      { url: "/changes", title: "Changes", icon: GitPullRequest },
    ],
  },
];

export const navigation = navigationGroups.flatMap((group) => group.items);

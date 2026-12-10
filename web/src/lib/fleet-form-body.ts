import type { FleetInputs } from "./use-fleet-inputs";
import type { ProfileChoices } from "./profile-choice";
import { canChooseProfile } from "./profile-choice";
import type { ForgejoTarget, GitlabTarget } from "./runner-backend";
import { poolMembersProblem } from "./template-pool";
import {
  githubTargetKey,
  githubTargets,
  type FleetSpec,
  type ForgejoFleetSpec,
  type GitHubFleetSpec,
  type GitHubTarget,
  type GitlabFleetSpec,
  type TemplatePoolMemberSpec,
  type TemplatePoolSpec,
} from "./types";

/** How a fleet routes new runners to templates (spec 0037 §4). */
export type Placement = "single" | "pool" | "shared";

export function initialPlacement(spec?: {
  template_pool?: unknown;
  template_pool_ref?: string;
}): Placement {
  if (spec?.template_pool) return "pool";
  return spec?.template_pool_ref ? "shared" : "single";
}

function parseLabels(labels: string) {
  return labels
    .split(",")
    .map((value) => value.trim())
    .filter(Boolean);
}

/**
 * The submitted spec carries exactly one template source. Template inputs are
 * spliced in as raw JSON so values keep the exact text the editor produced.
 */
function placementBody(
  base: object,
  placement: Placement,
  editor: Pick<FleetInputs, "reference" | "json">,
  pool: TemplatePoolSpec,
  poolRef: string,
) {
  if (placement === "single") {
    const json = JSON.stringify({ ...base, template_profile_ref: editor.reference });
    return `${json.slice(0, -1)},"template_inputs":${editor.json}}`;
  }
  if (placement === "pool") return JSON.stringify({ ...base, template_pool: pool });
  return JSON.stringify({ ...base, template_pool_ref: poolRef });
}

/**
 * First reason a GitHub fleet draft cannot be submitted. "selection" problems
 * disable the submit button; the others are only reported once submitted, and
 * "capacity" lives in the collapsed advanced settings.
 */
export function githubFleetProblem({
  targets,
  placement,
  editor,
  authAllowed,
  templateAllowed,
  poolRef,
  capacity,
  members,
}: {
  targets: GitHubTarget[];
  placement: Placement;
  editor: Pick<FleetInputs, "canSubmit">;
  authAllowed: boolean;
  templateAllowed: boolean;
  poolRef: string;
  capacity: { min_runners: number; max_runners: number };
  members: TemplatePoolMemberSpec[];
}): { kind: "selection" | "target" | "capacity" | "pool"; message: string } | null {
  if (targets.length < 1 || targets.length > 32)
    return { kind: "target", message: "Declare between 1 and 32 GitHub targets." };
  const seen = new Set<string>();
  for (const target of targets) {
    const key = githubTargetKey(target);
    if (seen.has(key))
      return { kind: "target", message: "Each GitHub target in a fleet must be distinct." };
    seen.add(key);
  }
  if (placement === "single" && !editor.canSubmit)
    return {
      kind: "selection",
      message: "Load and review the template input contract before submitting.",
    };
  if (!authAllowed || (placement === "single" && !templateAllowed))
    return {
      kind: "selection",
      message: "Choose available profiles from a successfully loaded list before submitting.",
    };
  if (placement === "shared" && !poolRef.trim())
    return { kind: "selection", message: "Choose a template pool for this fleet." };
  if (targets.length > 1 && capacity.min_runners > 0)
    return {
      kind: "capacity",
      message: "Multi-target GitHub fleets scale on demand only (minimum runners must be 0).",
    };
  if (capacity.min_runners > capacity.max_runners)
    return { kind: "capacity", message: "Minimum runners cannot exceed maximum runners." };
  const poolProblem = placement === "pool" ? poolMembersProblem(members) : null;
  return poolProblem ? { kind: "pool", message: poolProblem } : null;
}

export function githubFleetBody({
  spec,
  fleetKey,
  editing,
  labels,
  draft,
  editor,
}: {
  spec: GitHubFleetSpec;
  fleetKey: string;
  editing: boolean;
  labels: string;
  draft: { placement: Placement; pool: TemplatePoolSpec; poolRef: string };
  editor: Pick<FleetInputs, "reference" | "json">;
}) {
  const targets = githubTargets(spec.github);
  const { target: _single, targets: _multi, ...githubRest } = spec.github;
  void _single;
  void _multi;
  // Omitted template sources stay absent rather than empty; single-target fleets
  // serialize as `target` for wire compatibility, multi-target fleets as `targets`.
  const base = {
    ...spec,
    capacity: targets.length > 1 ? { ...spec.capacity, min_runners: 0 } : spec.capacity,
    github: {
      ...(targets.length === 1 ? { target: targets[0] } : { targets }),
      ...githubRest,
      scale_set_name: editing ? spec.github.scale_set_name : spec.github.scale_set_name || fleetKey,
      labels: parseLabels(labels),
    },
    template_profile_ref: undefined,
    template_pool: undefined,
    template_pool_ref: undefined,
    template_inputs: undefined,
  };
  const { members, failure_policy } = draft.pool;
  return placementBody(
    base,
    draft.placement,
    editor,
    { members, failure_policy },
    draft.poolRef.trim(),
  );
}

/** Draft fields shared by the token backends (Forgejo and GitLab). */
interface TokenFleetDraft<T> {
  fleetKey: string;
  target?: T;
  allowed: boolean;
  auth: string;
  prefix: string;
  capacity: FleetSpec["capacity"];
  draft: { placement: Placement; pool: TemplatePoolSpec; poolRef: string };
  editor: Pick<FleetInputs, "reference" | "json">;
}

/** Throws the first problem common to every token backend, then returns the target. */
function checkTokenDraft<T>(provider: string, input: TokenFleetDraft<T>): T {
  const { target, allowed, draft, capacity } = input;
  if (!target || !allowed)
    throw new Error(
      `Choose an available ${provider} authentication profile and compatible template placement before submitting.`,
    );
  if (draft.placement === "pool") {
    const problem = poolMembersProblem(draft.pool.members);
    if (problem) throw new Error(problem);
  }
  if (capacity.min_runners > capacity.max_runners)
    throw new Error("Minimum runners cannot exceed maximum runners.");
  return target;
}

/** Validates a Forgejo fleet draft and serializes it, throwing the first user-facing problem. */
export function forgejoFleetBody(input: TokenFleetDraft<ForgejoTarget> & { labels: string }) {
  const { fleetKey, auth, prefix, capacity, draft, editor } = input;
  const target = checkTokenDraft("Forgejo", input);
  const names = parseLabels(input.labels);
  if (!names.length)
    throw new Error(
      "Declare at least one label with an explicit backend target, for example linux:host.",
    );
  const spec: ForgejoFleetSpec = {
    kind: "forgejo",
    forgejo: {
      instance_url: target.instance_url,
      scope: target.scope,
      auth_profile_ref: auth,
      runner_name_prefix: prefix || `shaula-${fleetKey}-`,
      labels: names,
    },
    capacity,
  };
  return placementBody(spec, draft.placement, editor, draft.pool, draft.poolRef);
}

/** Validates a GitLab fleet draft and serializes it, throwing the first user-facing problem. */
export function gitlabFleetBody(
  input: TokenFleetDraft<GitlabTarget> & { tags: string; runUntagged: boolean },
) {
  const { fleetKey, auth, capacity, draft, editor, runUntagged } = input;
  const target = checkTokenDraft("GitLab", input);
  const prefix = input.prefix || `shaula-${fleetKey}-`;
  if (prefix.trim() !== prefix || prefix.length > 100)
    throw new Error("Use a runner name prefix of 1–100 characters without surrounding spaces.");
  const tags = parseLabels(input.tags);
  if (!tags.length && !runUntagged)
    throw new Error("Declare at least one runner tag, or allow this fleet to run untagged jobs.");
  const spec: GitlabFleetSpec = {
    kind: "gitlab",
    gitlab: {
      instance_url: target.instance_url,
      scope: target.scope,
      auth_profile_ref: auth,
      runner_name_prefix: prefix,
      tags,
      run_untagged: runUntagged,
    },
    capacity,
  };
  return placementBody(spec, draft.placement, editor, draft.pool, draft.poolRef);
}

/** Whether the chosen token-backend placement can be submitted as-is. */
export function tokenPlacementAllowed({
  placement,
  editor,
  templateAllowed,
  editing,
  original,
  pool,
  poolRef,
  pools,
  templates,
}: {
  placement: Placement;
  editor: Pick<FleetInputs, "canRead" | "canSubmit">;
  templateAllowed: boolean;
  editing: boolean;
  original?: { template_pool?: TemplatePoolSpec; template_pool_ref?: string };
  pool: TemplatePoolSpec;
  poolRef: string;
  pools: { isSuccess: boolean; data?: { data: { pools: { key: string }[] } } };
  templates: ProfileChoices;
}) {
  if (placement === "single") return templateAllowed && editor.canSubmit;
  if (placement === "shared")
    return (
      (editing && poolRef === original?.template_pool_ref) ||
      (editor.canRead &&
        pools.isSuccess &&
        !!pools.data?.data.pools.some((summary) => summary.key === poolRef))
    );
  return (
    (editing && JSON.stringify(pool) === JSON.stringify(original?.template_pool)) ||
    (pool.members.length > 0 &&
      pool.members.every((member) =>
        canChooseProfile(templates, member.template_profile_ref, editor.canRead),
      ))
  );
}

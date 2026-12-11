import { PageHeader } from "@/components/page-header";
import { useState } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Plus, RefreshCw } from "lucide-react";
import { api, resourcePath } from "@/lib/api";
import { useTemplatePools } from "@/lib/queries";
import type { TemplatePoolResource } from "@/lib/types";
import { Button } from "@/components/ui/button";
import { Frame, FrameHeader, FramePanel } from "@/components/ui/frame";
import { Modal } from "@/components/modal";
import { Empty, ErrorNotice, Loading } from "@/components/status";
import { PoolForm } from "@/components/pool-form";

/**
 * Shared TemplatePool inventory (spec 0037): pools author the weighted
 * member mix once; fleets reference them by key.
 */
export function PoolsPage({ scopes }: { scopes: string[] }) {
  const pools = useTemplatePools(scopes.includes("template.read"));
  const [editing, setEditing] = useState<string | "new" | null>(null);
  if (!scopes.includes("template.read"))
    return <ErrorNotice error={new Error("Template read permission is required.")} />;
  return (
    <>
      <PageHeader
        title="Template pools"
        actions={
          <Button disabled={!scopes.includes("template.publish")} onClick={() => setEditing("new")}>
            <Plus />
            Create pool
          </Button>
        }
      />
      <PoolInventory pools={pools} scopes={scopes} onEdit={setEditing} />
      <PoolEditor editing={editing} scopes={scopes} onClose={() => setEditing(null)} />
    </>
  );
}

function PoolInventory({
  pools,
  scopes,
  onEdit,
}: {
  pools: ReturnType<typeof useTemplatePools>;
  scopes: string[];
  onEdit: (key: string) => void;
}) {
  const summaries = pools.data?.data.pools || [];
  if (pools.error) return <ErrorNotice error={pools.error} retry={() => void pools.refetch()} />;
  if (pools.isPending) return <Loading />;
  if (!summaries.length) return <Empty title="No template pools yet" />;
  return (
    <section aria-label="Template pool inventory">
      <Frame>
        <FrameHeader>
          <h2 className="text-sm font-semibold">
            All pools <span className="count">{summaries.length}</span>
          </h2>
          <Button
            variant="ghost"
            size="sm"
            disabled={pools.isFetching}
            onClick={() => void pools.refetch()}
          >
            <RefreshCw className={pools.isFetching ? "animate-spin" : undefined} />
            Refresh
          </Button>
        </FrameHeader>
        <FramePanel className="overflow-hidden">
          <ul className="divide-y">
            {summaries.map((pool) => (
              <li
                key={pool.key}
                className="flex flex-wrap items-center justify-between gap-3 px-4 py-3"
              >
                <p className="min-w-0 font-medium break-all">
                  {pool.key}{" "}
                  <span className="font-normal text-muted-foreground">r{pool.revision}</span>
                </p>
                {scopes.includes("template.publish") && (
                  <Button variant="outline" size="sm" onClick={() => onEdit(pool.key)}>
                    Edit
                  </Button>
                )}
              </li>
            ))}
          </ul>
        </FramePanel>
      </Frame>
    </section>
  );
}

/** Create form, or the edit form once the selected pool's current revision has loaded. */
function PoolEditor({
  editing,
  scopes,
  onClose,
}: {
  editing: string | "new" | null;
  scopes: string[];
  onClose: () => void;
}) {
  const client = useQueryClient();
  const detail = useQuery({
    queryKey: ["template-pool", editing],
    enabled: !!editing && editing !== "new" && scopes.includes("template.read"),
    queryFn: ({ signal }) =>
      api<TemplatePoolResource>(resourcePath("template-pools", editing as string), {
        signal,
      }),
  });
  if (editing === "new")
    return (
      <PoolForm
        scopes={scopes}
        onClose={onClose}
        onAccepted={() => void client.invalidateQueries({ queryKey: ["template-pools"] })}
      />
    );
  if (!editing) return null;
  if (detail.error)
    return (
      <Modal
        open
        title={`Edit pool ${editing}`}
        onOpenChange={(open) => {
          if (!open) onClose();
        }}
      >
        <ErrorNotice error={detail.error} retry={() => void detail.refetch()} />
      </Modal>
    );
  if (!detail.data) return null;
  return (
    <PoolForm
      key={editing}
      resource={detail.data}
      scopes={scopes}
      onClose={onClose}
      onAccepted={() => {
        void client.invalidateQueries({ queryKey: ["template-pools"] });
        void client.invalidateQueries({ queryKey: ["template-pool", editing] });
      }}
    />
  );
}

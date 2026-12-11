import { useQuery } from "@tanstack/react-query";
import { ArrowRight, Box, Library } from "lucide-react";
import { api } from "@/lib/api";
import type { TemplateSource } from "@/lib/template-variables";
import { Button } from "./ui/button";
import { Frame, FrameHeader, FramePanel } from "./ui/frame";
import { ErrorNotice, Loading } from "./status";

export function useTemplateSources(enabled: boolean) {
  return useQuery({
    queryKey: ["template-sources"],
    enabled,
    queryFn: ({ signal }) => api<{ sources: TemplateSource[] }>("/template-sources", { signal }),
  });
}

export function TemplateLibrary({
  canPublish,
  onUse,
}: {
  canPublish: boolean;
  onUse: (source: TemplateSource) => void;
}) {
  const query = useTemplateSources(true);
  return (
    <section className="mb-8" aria-label="Default templates">
      <Frame>
        <FrameHeader>
          <div className="flex items-center gap-2.5">
            <span className="grid size-8 shrink-0 place-items-center rounded-lg border bg-background shadow-xs">
              <Library className="size-4 text-muted-foreground" aria-hidden="true" />
            </span>
            <h2 className="min-w-0 text-sm font-semibold">Default templates</h2>
          </div>
        </FrameHeader>
        {query.error ? (
          <FramePanel className="p-4">
            <ErrorNotice error={query.error} retry={() => void query.refetch()} />
          </FramePanel>
        ) : query.isPending ? (
          <FramePanel className="p-4">
            <Loading />
          </FramePanel>
        ) : !query.data.data.sources.length ? (
          <FramePanel className="border-dashed px-4 py-5">
            <p className="font-medium">No default templates are available.</p>
          </FramePanel>
        ) : (
          <div className="grid gap-1 sm:grid-cols-2">
            {query.data.data.sources.map((source) => (
              <FramePanel key={source.key} className="flex flex-col">
                <div className="flex-1 space-y-4 p-4">
                  <div className="flex items-center gap-2.5">
                    <Box className="size-4 shrink-0 text-muted-foreground" aria-hidden="true" />
                    <h3 className="min-w-0 break-all font-semibold">{source.key}</h3>
                  </div>
                  <dl className="grid min-w-0 grid-cols-2 gap-3 text-xs">
                    <div className="min-w-0">
                      <dt className="mb-1.5 text-muted-foreground">Platform</dt>
                      <dd className="break-all font-medium">{source.platform}</dd>
                    </div>
                    <div className="min-w-0">
                      <dt className="mb-1.5 text-muted-foreground">Engine</dt>
                      <dd className="break-all font-medium">{source.engineRef}</dd>
                    </div>
                  </dl>
                </div>
                <div className="flex items-center justify-end border-t px-4 py-3">
                  <Button
                    variant="outline"
                    size="sm"
                    disabled={!canPublish}
                    aria-label={`Use template ${source.key}`}
                    onClick={() => onUse(source)}
                  >
                    Use template
                    <ArrowRight aria-hidden="true" />
                  </Button>
                </div>
              </FramePanel>
            ))}
          </div>
        )}
      </Frame>
    </section>
  );
}

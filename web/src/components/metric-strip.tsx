import { Frame, FramePanel } from "@/components/ui/frame";

/** A single strip of headline numbers framed as elevated panels inside a muted tray. */
export function MetricStrip({ metrics }: { metrics: { label: string; value: number | null }[] }) {
  return (
    <Frame className="mb-6">
      <dl className="grid grid-cols-2 gap-1 @3xl/main:grid-cols-4">
        {metrics.map(({ label, value }) => (
          <FramePanel key={label} className="px-4 py-3.5">
            <dt className="text-xs font-medium text-muted-foreground">{label}</dt>
            <dd className="mt-1 text-2xl font-semibold break-all tabular-nums">{value ?? "--"}</dd>
          </FramePanel>
        ))}
      </dl>
    </Frame>
  );
}

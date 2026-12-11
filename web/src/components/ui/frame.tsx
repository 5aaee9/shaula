import * as React from "react";
import { cn } from "cn";

function Frame({ className, ...props }: React.ComponentProps<"div">) {
  return (
    <div
      data-slot="frame"
      className={cn("relative flex flex-col gap-1 rounded-2xl border bg-muted/72 p-1", className)}
      {...props}
    />
  );
}

function FrameHeader({ className, ...props }: React.ComponentProps<"div">) {
  return (
    <div
      data-slot="frame-header"
      className={cn("flex flex-wrap items-center justify-between gap-2 px-3 py-2", className)}
      {...props}
    />
  );
}

function FramePanel({ className, ...props }: React.ComponentProps<"div">) {
  return (
    <div
      data-slot="frame-panel"
      className={cn("relative min-w-0 rounded-xl border bg-card shadow-xs", className)}
      {...props}
    />
  );
}

function FrameFooter({ className, ...props }: React.ComponentProps<"div">) {
  return (
    <div
      data-slot="frame-footer"
      className={cn(
        "flex flex-wrap items-center justify-between gap-2 px-3 py-2 text-xs text-muted-foreground",
        className,
      )}
      {...props}
    />
  );
}

export { Frame, FrameHeader, FramePanel, FrameFooter };

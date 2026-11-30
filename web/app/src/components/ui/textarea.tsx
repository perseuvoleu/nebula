import type * as React from "react";
import { Textarea as TextareaPart } from "@ui-sdk/react/textarea";
import { cn } from "@/lib/utils";

function Textarea({ className, ...props }: Omit<React.ComponentProps<typeof TextareaPart>, "className"> & { className?: string }) {
  return (
    <TextareaPart
      className={cn(
        "flex min-h-16 w-full rounded-sm border border-edge bg-bg0 px-2.5 py-2 text-ui text-foreground shadow-xs transition-colors outline-none placeholder:text-muted-foreground hover:border-edge-hover focus-visible:border-primary focus-visible:ring-2 focus-visible:ring-ring/40 disabled:cursor-not-allowed disabled:opacity-50",
        className,
      )}
      {...props}
    />
  );
}

export { Textarea };

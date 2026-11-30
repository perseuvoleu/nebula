import type * as React from "react";
import { Input as InputPart } from "@ui-sdk/react/input";
import { cn } from "@/lib/utils";

function Input({ className, ...props }: Omit<React.ComponentProps<typeof InputPart>, "className"> & { className?: string }) {
  return (
    <InputPart
      className={cn(
        "flex h-8 w-full min-w-0 rounded-sm border border-edge bg-bg0 px-2.5 py-1 text-ui text-foreground shadow-xs transition-colors outline-none placeholder:text-muted-foreground hover:border-edge-hover focus-visible:border-primary focus-visible:ring-2 focus-visible:ring-ring/40 disabled:cursor-not-allowed disabled:opacity-50",
        className,
      )}
      {...props}
    />
  );
}

export { Input };

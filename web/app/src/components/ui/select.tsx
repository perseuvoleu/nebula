import type * as React from "react";
import {
  Select as SelectRoot,
  SelectContent as SelectContentPart,
  SelectGroup,
  SelectGroupLabel,
  SelectItem as SelectItemPart,
  SelectItemIndicator,
  SelectSeparator as SelectSeparatorPart,
  SelectTrigger as SelectTriggerPart,
  SelectValue,
  type SelectProps,
} from "@ui-sdk/react/select";
import { CheckIcon, ChevronDownIcon } from "lucide-react";
import { cn } from "@/lib/utils";

type Classed<T> = Omit<T, "className"> & { className?: string };

/** Single string value only: the callback never sees ui-sdk's null "nothing selected". */
function Select({
  onValueChange,
  ...props
}: Omit<SelectProps<string, false>, "onValueChange" | "multiple" | "value" | "defaultValue"> & {
  value?: string;
  defaultValue?: string;
  onValueChange?: (value: string) => void;
}) {
  return <SelectRoot<string> {...props} onValueChange={(value) => typeof value === "string" && onValueChange?.(value)} />;
}

function SelectTrigger({
  className,
  size = "default",
  children,
  ...props
}: Classed<React.ComponentProps<typeof SelectTriggerPart>> & { size?: "xs" | "sm" | "default"; children?: React.ReactNode }) {
  return (
    <SelectTriggerPart
      data-size={size}
      className={cn(
        "flex w-fit min-w-0 cursor-pointer items-center justify-between gap-1.5 rounded-sm border border-edge bg-bg1 px-2 text-foreground shadow-xs outline-none transition-colors hover:border-edge-hover hover:bg-bg2 focus-visible:border-primary focus-visible:ring-2 focus-visible:ring-ring/40 data-disabled:cursor-not-allowed data-disabled:opacity-50 data-placeholder:text-muted-foreground [&_svg]:pointer-events-none [&_svg]:shrink-0",
        size === "xs" && "h-5 px-1.5 font-mono text-[10px]",
        size === "sm" && "h-7 px-2 font-mono text-[11px]",
        size === "default" && "h-8 px-2.5 text-ui",
        className,
      )}
      {...props}
    >
      <span className="min-w-0 truncate">{children}</span>
      <ChevronDownIcon className="size-3.5 text-muted-foreground opacity-80" />
    </SelectTriggerPart>
  );
}

function SelectContent({ className, sideOffset = 4, ...props }: Classed<React.ComponentProps<typeof SelectContentPart>>) {
  return (
    <SelectContentPart
      sideOffset={sideOffset}
      className={cn(
        "max-h-80 min-w-[max(9rem,var(--anchor-width))] overflow-x-hidden overflow-y-auto rounded-md border border-edge-hover bg-bg1 p-1 text-foreground shadow-modal transition-[opacity,scale] duration-100 data-starting-style:scale-95 data-starting-style:opacity-0 data-ending-style:scale-95 data-ending-style:opacity-0",
        className,
      )}
      {...props}
    />
  );
}

function SelectLabel({ className, ...props }: Classed<React.ComponentProps<typeof SelectGroupLabel>>) {
  return (
    <SelectGroupLabel
      className={cn("px-2 py-1 font-mono text-[9.5px] font-semibold tracking-[0.06em] text-dim uppercase", className)}
      {...props}
    />
  );
}

function SelectItem({
  className,
  children,
  ...props
}: Classed<React.ComponentProps<typeof SelectItemPart<string>>> & { children?: React.ReactNode }) {
  return (
    <SelectItemPart<string>
      className={cn(
        "relative flex min-h-0 w-full cursor-pointer items-center gap-2 rounded-xs py-1.5 pr-7 pl-2 font-mono text-[11px] outline-none select-none data-highlighted:bg-sel2 data-highlighted:text-foreground data-disabled:pointer-events-none data-disabled:opacity-50",
        className,
      )}
      {...props}
    >
      {children}
      <SelectItemIndicator className="absolute right-2 flex size-3.5 items-center justify-center">
        <CheckIcon className="size-3.5 text-primary" />
      </SelectItemIndicator>
    </SelectItemPart>
  );
}

function SelectSeparator({ className, ...props }: Classed<React.ComponentProps<typeof SelectSeparatorPart>>) {
  return <SelectSeparatorPart className={cn("-mx-1 my-1 h-px bg-hair", className)} {...props} />;
}

export { Select, SelectContent, SelectGroup, SelectItem, SelectLabel, SelectSeparator, SelectTrigger, SelectValue };

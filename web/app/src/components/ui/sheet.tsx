import type * as React from "react"
import {
  Dialog as SheetRoot,
  DialogBackdrop,
  DialogClose as SheetClose,
  DialogContent as SheetContentPart,
  DialogDescription as SheetDescriptionPart,
  DialogTitle as SheetTitlePart,
  DialogTrigger as SheetTrigger,
} from "@ui-sdk/react/dialog"
import { XIcon } from "lucide-react"
import { buttonVariants } from "@/components/ui/button"
import { cn } from "@/lib/utils"

type Classed<T> = Omit<T, "className"> & { className?: string }

function Sheet(props: React.ComponentProps<typeof SheetRoot>) {
  return <SheetRoot {...props} />
}

function SheetContent({
  className,
  children,
  side = "right",
  showCloseButton = true,
  ...props
}: Classed<Omit<React.ComponentProps<typeof SheetContentPart>, "children">> & {
  children?: React.ReactNode
  side?: "top" | "right" | "bottom" | "left"
  showCloseButton?: boolean
}) {
  return (
    <>
      <DialogBackdrop className="bg-scrim transition-opacity duration-200 data-starting-style:opacity-0 data-ending-style:opacity-0" />
      <SheetContentPart
        data-side={side}
        className={cn(
          "m-0 flex max-h-none max-w-none flex-col gap-4 rounded-none border-0 bg-popover bg-clip-padding p-0 text-sm text-popover-foreground shadow-lg transition-[opacity,translate] duration-200 ease-in-out data-starting-style:opacity-0 data-ending-style:opacity-0",
          "data-[side=bottom]:inset-x-0 data-[side=bottom]:top-auto data-[side=bottom]:bottom-0 data-[side=bottom]:h-auto data-[side=bottom]:w-full data-[side=bottom]:border-t data-[side=bottom]:data-starting-style:translate-y-10 data-[side=bottom]:data-ending-style:translate-y-10",
          "data-[side=top]:inset-x-0 data-[side=top]:top-0 data-[side=top]:bottom-auto data-[side=top]:h-auto data-[side=top]:w-full data-[side=top]:border-b data-[side=top]:data-starting-style:-translate-y-10 data-[side=top]:data-ending-style:-translate-y-10",
          "data-[side=left]:inset-y-0 data-[side=left]:right-auto data-[side=left]:left-0 data-[side=left]:h-full data-[side=left]:w-3/4 data-[side=left]:border-r data-[side=left]:sm:max-w-sm data-[side=left]:data-starting-style:-translate-x-10 data-[side=left]:data-ending-style:-translate-x-10",
          "data-[side=right]:inset-y-0 data-[side=right]:right-0 data-[side=right]:left-auto data-[side=right]:h-full data-[side=right]:w-3/4 data-[side=right]:border-l data-[side=right]:sm:max-w-sm data-[side=right]:data-starting-style:translate-x-10 data-[side=right]:data-ending-style:translate-x-10",
          className
        )}
        {...props}
      >
        {children}
        {showCloseButton && (
          <SheetClose
            aria-label="Close"
            className={cn(buttonVariants({ variant: "ghost", size: "icon-sm" }), "absolute top-3 right-3")}
          >
            <XIcon />
          </SheetClose>
        )}
      </SheetContentPart>
    </>
  )
}

function SheetHeader({ className, ...props }: React.ComponentProps<"div">) {
  return <div data-sheet-header="" className={cn("flex flex-col gap-0.5 p-4", className)} {...props} />
}

function SheetFooter({ className, ...props }: React.ComponentProps<"div">) {
  return <div data-sheet-footer="" className={cn("mt-auto flex flex-col gap-2 p-4", className)} {...props} />
}

function SheetTitle({ className, ...props }: Classed<React.ComponentProps<typeof SheetTitlePart>>) {
  return <SheetTitlePart className={cn("font-heading text-base font-medium text-foreground", className)} {...props} />
}

function SheetDescription({ className, ...props }: Classed<React.ComponentProps<typeof SheetDescriptionPart>>) {
  return <SheetDescriptionPart className={cn("text-sm text-muted-foreground", className)} {...props} />
}

export {
  Sheet,
  SheetTrigger,
  SheetClose,
  SheetContent,
  SheetHeader,
  SheetFooter,
  SheetTitle,
  SheetDescription,
}

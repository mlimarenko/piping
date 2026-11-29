import * as React from "react";

import { cn } from "@/shared/lib/utils";
import { CONTROL_HEIGHT } from "@/shared/ui-primitives/controlSize";

const Input = React.forwardRef<HTMLInputElement, React.ComponentProps<"input">>(
  ({ className, type, ...props }, ref) => {
    return (
      <input
        data-slot="input"
        type={type}
        className={cn(
          "control-surface flex w-full px-3 py-2 file:border-0 file:bg-transparent file:text-sm file:font-medium file:text-foreground placeholder:text-muted-foreground disabled:cursor-not-allowed disabled:opacity-50",
          CONTROL_HEIGHT,
          className,
          "text-base md:text-sm",
        )}
        ref={ref}
        {...props}
      />
    );
  },
);
Input.displayName = "Input";

export { Input };

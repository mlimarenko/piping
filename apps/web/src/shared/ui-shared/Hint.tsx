import { cloneElement, useEffect, useRef, useState, type MouseEvent, type PointerEvent, type ReactElement, type ReactNode } from "react";
import { Tooltip, TooltipContent, TooltipProvider, TooltipTrigger } from "@/shared/ui-primitives/tooltip";
import { cn } from "@/shared/lib/utils";

function usePassiveTouch(onTouch: (element: HTMLElement) => void, allowDisabled = false) {
  const touch = useRef(false);
  return {
    onPointerDown: (event: PointerEvent<HTMLElement>) => {
      const target = event.target;
      touch.current = event.pointerType === "touch" && (allowDisabled || !(target instanceof Element) || !target.closest("button, a, [role=button], [role=combobox], [role=tab]"));
      if (!touch.current) return;
      event.preventDefault();
      onTouch(event.currentTarget);
    },
    onClick: (event: MouseEvent<HTMLElement>) => {
      if (touch.current) event.preventDefault();
      touch.current = false;
    },
  };
}

export function Hint({ content, children, disabled = false, passive = false }: {
  content: ReactNode;
  children: ReactElement;
  disabled?: boolean;
  passive?: boolean;
}) {
  const props = children.props as { disabled?: boolean; "aria-label"?: string; "aria-describedby"?: string; onPointerDown?: (event: PointerEvent<HTMLElement>) => void; onClick?: (event: MouseEvent<HTMLElement>) => void };
  const disabledTrigger = disabled || props.disabled === true;
  const [open, setOpen] = useState(false);
  const touch = usePassiveTouch((element) => {
    element.focus();
    setOpen(true);
  }, disabledTrigger);
  const passiveChild = passive ? cloneElement(children as ReactElement<typeof props>, {
    onPointerDown: (event) => { props.onPointerDown?.(event); if (!event.defaultPrevented) touch.onPointerDown(event); },
    onClick: (event) => { props.onClick?.(event); if (!event.defaultPrevented) touch.onClick(event); },
  }) : children;
  return (
    <TooltipProvider>
      <Tooltip open={open} onOpenChange={setOpen}>
        <TooltipTrigger asChild>
          {disabledTrigger ? <span tabIndex={0}
            className="inline-flex rounded-sm focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
            aria-label={props["aria-label"] ?? (typeof content === "string" ? content : undefined)}
            aria-describedby={props["aria-describedby"]}
            aria-disabled="true"
            onPointerDown={touch.onPointerDown}
            onClick={touch.onClick}
          >{children}</span> : passiveChild}
        </TooltipTrigger>
        {content != null && <TooltipContent>{content}</TooltipContent>}
      </Tooltip>
    </TooltipProvider>
  );
}

export function TooltipText({ children, className }: {
  children: ReactNode;
  className?: string;
}) {
  const element = useRef<HTMLSpanElement>(null);
  const interactiveParent = useRef<HTMLElement | null>(null);
  const [overflow, setOverflow] = useState(false);
  const [open, setOpen] = useState(false);
  const measure = (node: HTMLElement) => node.scrollWidth > node.clientWidth || node.scrollHeight > node.clientHeight;
  const touch = usePassiveTouch((node) => {
    if (interactiveParent.current) return;
    setOverflow(measure(node));
    node.focus();
    setOpen(true);
  });
  useEffect(() => {
    const label = element.current;
    if (!label) return;
    const parent = label.parentElement?.closest<HTMLElement>("button, a, [role=button], [role=tab]") ?? null;
    interactiveParent.current = parent;
    label.tabIndex = parent ? -1 : 0;
    if (!parent) return;
    const focus = () => {
      const clipped = measure(label);
      setOverflow(clipped);
      setOpen(clipped);
    };
    const blur = () => setOpen(false);
    parent.addEventListener("focus", focus);
    parent.addEventListener("blur", blur);
    return () => {
      parent.removeEventListener("focus", focus);
      parent.removeEventListener("blur", blur);
    };
  }, []);
  return (
    <TooltipProvider><Tooltip open={open && overflow} onOpenChange={setOpen}>
      <TooltipTrigger asChild>
      <span
        ref={element}
        tabIndex={0}
        className={cn("min-w-0 truncate rounded-sm focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring", className)}
        onPointerEnter={(event) => setOverflow(measure(event.currentTarget))}
        onFocus={(event) => setOverflow(measure(event.currentTarget))}
         onPointerDown={touch.onPointerDown}
         onClick={touch.onClick}
      >
        {children}
      </span>
      </TooltipTrigger>
      {overflow && <TooltipContent>{children}</TooltipContent>}
    </Tooltip></TooltipProvider>
  );
}

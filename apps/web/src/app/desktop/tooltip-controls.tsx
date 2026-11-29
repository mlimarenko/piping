import { useEffect, useState } from "react";
import { createRoot, type Root } from "react-dom/client";
import { flushSync } from "react-dom";
import { Tooltip, TooltipContent, TooltipProvider, TooltipTrigger } from "@/shared/ui-primitives/tooltip";
import tooltipCss from "@/shared/ui-primitives/tooltip.css?inline";

export { tooltipCss };

export type DesktopControl = {
  className: string;
  label: string;
  hint: string;
  text?: string;
  menu?: boolean;
  logo?: string;
  onClick: (button: HTMLButtonElement) => void;
};

// This IIFE entry exports an imperative renderer; it is not a Fast Refresh module.
// eslint-disable-next-line react-refresh/only-export-components
function Control({ control }: { control: DesktopControl }) {
  const [menuOpen, setMenuOpen] = useState(false);
  const [hintOpen, setHintOpen] = useState(false);
  const [button, setButton] = useState<HTMLButtonElement | null>(null);

  useEffect(() => {
    if (!button || !control.menu) return;
    const update = () => {
      const open = button.getAttribute("aria-expanded") === "true";
      setMenuOpen(open);
      if (open) setHintOpen(false);
    };
    const observer = new MutationObserver(update);
    observer.observe(button, { attributes: true, attributeFilter: ["aria-expanded"] });
    update();
    return () => observer.disconnect();
  }, [button, control.menu]);

  return (
    <TooltipProvider>
      <Tooltip open={hintOpen && !menuOpen} onOpenChange={setHintOpen}>
        <TooltipTrigger asChild>
          <button
            ref={setButton}
            type="button"
            className={control.className}
            aria-label={control.label}
            aria-haspopup={control.menu ? "menu" : undefined}
            aria-expanded={control.menu ? false : undefined}
            onClick={(event) => {
              if (control.menu) event.stopPropagation();
              control.onClick(event.currentTarget);
            }}
          >
            {control.menu ? (
              <img src={control.logo} width={17} height={17} alt="" />
            ) : control.text}
          </button>
        </TooltipTrigger>
        <TooltipContent className="piping-desktop-tooltip">{control.hint}</TooltipContent>
      </Tooltip>
    </TooltipProvider>
  );
}

const roots = new WeakMap<Element, Root>();

export function renderDesktopControl(host: Element, control: DesktopControl) {
  let root = roots.get(host);
  if (!root) {
    root = createRoot(host);
    roots.set(host, root);
  }
  flushSync(() => root.render(<Control control={control} />));
}

export function unmountDesktopControl(host: Element) {
  roots.get(host)?.unmount();
  roots.delete(host);
}

Object.assign(window, {
  PipingDesktopControls: { renderDesktopControl, unmountDesktopControl, tooltipCss },
});

import { type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { Sheet, SheetContent, SheetTitle } from "@/shared/ui-primitives/sheet";
import PaneResizer from "@/shared/ui-shared/PaneResizer";

export default function InspectorPane({ width, onResize, overlay, mobile = false, stacked = false, onClose, onOpenAutoFocus, onCloseAutoFocus, title, outsideFilter, children }: Readonly<{
  width: number;
  onResize: (width: number) => void;
  overlay: boolean;
  mobile?: boolean;
  stacked?: boolean;
  onClose: () => void;
  onOpenAutoFocus?: (event: Event) => void;
  onCloseAutoFocus?: (event: Event) => void;
  title: string;
  outsideFilter?: boolean;
  children: ReactNode;
}>) {
  const { t } = useTranslation();
  const content = <>
    {outsideFilter && <output className="block shrink-0 border-b border-border bg-accent px-3 py-2 text-xs text-muted-foreground">{t("inspector.outsideFilter")}</output>}
    {children}
  </>;
  if (overlay || mobile) {
    return <Sheet open onOpenChange={open => { if (!open) onClose(); }}>
      <SheetContent side={mobile ? "bottom" : "right"} hideClose
        aria-describedby={undefined}
        onOpenAutoFocus={onOpenAutoFocus ?? (mobile ? event => {
          event.preventDefault();
          (event.target as HTMLElement).focus();
        } : undefined)}
        onCloseAutoFocus={onCloseAutoFocus ?? (event => event.preventDefault())}
        className={mobile ? "flex h-[85dvh] min-h-0 flex-col gap-0 overflow-hidden p-0" : "flex h-full w-[min(100vw,30rem)] min-h-0 max-w-none flex-col gap-0 overflow-hidden p-0 sm:max-w-none"}>
        <SheetTitle className="sr-only">{title}</SheetTitle>
        {content}
      </SheetContent>
    </Sheet>;
  }
  return <aside tabIndex={-1} aria-label={title} style={{ width: stacked ? "100%" : width, order: 2 }}
    className="relative flex min-h-0 shrink-0"
    onKeyDown={event => {
      if (event.key === "Escape" && !event.defaultPrevented && event.currentTarget.contains(event.target as Node)) {
        event.stopPropagation();
        onClose();
      }
    }}>
    {!stacked && <PaneResizer orientation="horizontal" reverse size={width} min={280} max={480} onResize={onResize} label={t("inspector.resize")} className="absolute inset-y-0 -left-2 w-2" />}
    <div className="flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden rounded-md border border-border bg-card text-card-foreground">{content}</div>
  </aside>;
}

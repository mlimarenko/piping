import { useEffect, useRef, useState, type ComponentProps } from "react";
import { useTranslation } from "react-i18next";
import { Check, Copy } from "lucide-react";
import { writeBrowserClipboardText } from "@/shared/lib/clipboard";
import { notify } from "@/shared/lib/notifications";
import { cn } from "@/shared/lib/utils";
import { Button } from "@/shared/ui-primitives/button";
import { Tooltip, TooltipContent, TooltipProvider, TooltipTrigger } from "@/shared/ui-primitives/tooltip";

export function InspectorAction({ label, className, ...props }: ComponentProps<typeof Button> & { label: string }) {
  return (
    <TooltipProvider delayDuration={300}>
      <Tooltip>
        <TooltipTrigger asChild>
          <Button {...props} type={props.asChild ? undefined : "button"} variant="ghost" size="icon" aria-label={label} className={cn(
            "size-9 shrink-0 [@media(pointer:fine)]:size-7 [&_svg]:size-3",
            "[@media(hover:hover)_and_(pointer:fine)]:opacity-0 [@media(hover:hover)_and_(pointer:fine)]:group-hover/inspector-row:opacity-100 [@media(hover:hover)_and_(pointer:fine)]:group-focus-within/inspector-row:opacity-100",
            className,
          )} />
        </TooltipTrigger>
        <TooltipContent>{label}</TooltipContent>
      </Tooltip>
    </TooltipProvider>
  );
}

export function InspectorCopyButton({ label, value }: { label?: string; value?: string | null }) {
  const { t } = useTranslation();
  const [copiedValue, setCopiedValue] = useState<string | null>(null);
  const reset = useRef<number | undefined>(undefined);
  useEffect(() => () => window.clearTimeout(reset.current), []);
  if (!value?.trim()) return null;
  const copied = copiedValue === value;
  const Icon = copied ? Check : Copy;
  const action = label
    ? t(copied ? "connections.inspector.copiedFieldValue" : "connections.inspector.copyFieldValue", { field: label })
    : t(copied ? "copied" : "copy");

  return (
    <InspectorAction
      label={action}
      className={copied ? "text-primary" : undefined}
      onClick={(event) => {
        event.preventDefault();
        event.stopPropagation();
        void writeBrowserClipboardText(value).then(
          () => {
            setCopiedValue(value);
            window.clearTimeout(reset.current);
            reset.current = window.setTimeout(() => setCopiedValue(null), 1200);
          },
          () => notify("warning", t("connections.clipboard.receiveUnavailable"), {
            description: t("connections.clipboard.receiveFailedDescription"),
            source: "connections",
          }),
        );
      }}
    >
      <Icon aria-hidden />
    </InspectorAction>
  );
}

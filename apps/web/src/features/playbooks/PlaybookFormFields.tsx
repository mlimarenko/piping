import { useId } from "react";
import { Label } from "@/shared/ui-primitives/label";
import { Switch } from "@/shared/ui-primitives/switch";
import { cn } from "@/shared/lib/utils";

/** Read-only label/value pair for a detail sheet. */
export function DetailField({
  label,
  children,
  className,
  mono = false,
}: Readonly<{
  label: React.ReactNode;
  children: React.ReactNode;
  className?: string;
  mono?: boolean;
}>) {
  return (
    <div className={cn("flex min-w-0 flex-col gap-1", className)}>
      <p className="text-xs text-muted-foreground">
        {label}
      </p>
      <div
        className={cn(
          "min-w-0 break-words text-sm text-foreground",
          mono && "font-mono text-[11px]",
        )}
      >
        {children}
      </div>
    </div>
  );
}

export function SectionLabel({ children }: Readonly<{ children: React.ReactNode }>) {
  return (
    <h2 className="text-sm font-medium text-foreground">
      {children}
    </h2>
  );
}

export function ToggleField({
  label,
  description,
  checked,
  onCheckedChange,
  disabled = false,
}: Readonly<{
  label: string;
  description?: string;
  checked: boolean;
  onCheckedChange: (checked: boolean) => void;
  disabled?: boolean;
}>) {
  const id = useId();
  return (
    <div className="flex items-center justify-between gap-4 py-2">
      <div className="min-w-0">
        <Label htmlFor={id} className="text-sm font-medium">{label}</Label>
        {description ? (
          <p className="text-xs leading-snug text-muted-foreground">{description}</p>
        ) : null}
      </div>
      <Switch id={id} checked={checked} disabled={disabled} onCheckedChange={onCheckedChange} />
    </div>
  );
}

import { useTranslation } from "react-i18next";
import { useId, type ElementType } from "react";
import { ArrowUp, ArrowDown, Trash2, Plus, Terminal, Monitor, Globe, ClipboardList } from "lucide-react";
import { Button } from "@/shared/ui-primitives/button";
import { Switch } from "@/shared/ui-primitives/switch";
import { Label } from "@/shared/ui-primitives/label";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/shared/ui-primitives/tooltip";
import { cn } from "@/shared/lib/utils";
import SearchableSelect from "@/shared/ui-shared/SearchableSelect";
import { ALL_GROUPS, TREE_QUICK_ACCESS_PROTOCOLS, normalizeTreeConfig, type TreeGroupKey, type TreeQuickAccessConfig, type TreeQuickAccessProtocol } from "@/shared/settings/treeConfig";

const quickAccessIcons: Record<TreeQuickAccessProtocol, ElementType> = { ssh: Terminal, rdp: Monitor, vnc: Monitor, app: Globe, playbook: ClipboardList };
export function ConnectionTreeEditor({ value, onChange, disabled = false, autoOrder }: { value: unknown; onChange: (value: unknown) => void; disabled?: boolean; autoOrder?: TreeGroupKey[] }) {
  const { t } = useTranslation();
  const placementLabelId = useId();
  const config = normalizeTreeConfig(value);
  const available = ALL_GROUPS.filter((g) => !config.order.includes(g));
  const quickAccess = config.quickAccess;
  const updateQuickAccess = (patch: Partial<TreeQuickAccessConfig>) => onChange({ ...config, quickAccess: { ...quickAccess, ...patch } });
  const toggleProtocol = (protocol: TreeQuickAccessProtocol) => {
    const hasProtocol = quickAccess.protocols.includes(protocol);
    if (hasProtocol && quickAccess.protocols.length <= 1) return;
    updateQuickAccess({ protocols: hasProtocol ? quickAccess.protocols.filter((item) => item !== protocol) : [...quickAccess.protocols, protocol] });
  };
  const moveGroup = (index: number, delta: number) => {
    const order = [...config.order]; const target = index + delta;
    if (target < 0 || target >= order.length) return;
    const item = order[index]; const other = order[target];
    if (item === undefined || other === undefined) return;
    order[index] = other; order[target] = item; onChange({ ...config, order });
  };
  return (
        <div className="space-y-4">
          <div>
            <Label className="text-xs font-medium text-muted-foreground mb-2 block uppercase tracking-wider">
              {t("connections.treeSettings.mode")}
            </Label>
            <div className="flex gap-2">
              <Button
                type="button"
                size="sm"
                disabled={disabled}
                variant={config.mode === "auto" ? "default" : "outline"}
                className="h-9 text-sm flex-1"
                onClick={() => onChange({ ...config, mode: "auto" })}
              >
                {t("connections.treeSettings.modeAuto")}
              </Button>
              <Button
                type="button"
                size="sm"
                disabled={disabled}
                variant={config.mode === "custom" ? "default" : "outline"}
                className="h-9 text-sm flex-1"
                onClick={() => onChange({ ...config, mode: "custom", order: config.mode === "auto" && autoOrder !== undefined ? autoOrder : config.order })}
              >
                {t("connections.treeSettings.modeCustom")}
              </Button>
            </div>
          </div>

          <div className={cn(config.mode === "auto" && "opacity-50 pointer-events-none")}>
            <Label className="text-xs font-medium text-muted-foreground mb-2 block uppercase tracking-wider">
              {t("connections.treeSettings.hierarchy")}
            </Label>
            <div className="space-y-1 mb-2">
              {config.order.length === 0 && (
                <div className="text-xs text-muted-foreground italic py-2 text-center">
                  {t("connections.treeSettings.empty")}
                </div>
              )}
              {config.order.map((key, idx) => (
                <div
                  key={key}
                  className="flex items-center gap-2 px-2 py-1.5 rounded-md surface-inset text-xs"
                >
                  <span className="text-muted-foreground font-mono text-xs w-4">
                    {idx + 1}
                  </span>
                  <span className="flex-1">
                    {t(`connections.treeSettings.groups.${key}`, key)}
                  </span>
                  <Tooltip><TooltipTrigger asChild><Button
                    type="button"
                    variant="ghost"
                    size="icon"
                    className="h-8 w-8"
                    disabled={disabled || config.mode === "auto" || idx === 0}
                    onClick={() => moveGroup(idx, -1)}
                    aria-label={t("connections.treeSettings.moveUp")}
                  >
                    <ArrowUp className="h-3 w-3" />
                  </Button></TooltipTrigger><TooltipContent>{t("connections.treeSettings.moveUp")}</TooltipContent></Tooltip>
                  <Tooltip><TooltipTrigger asChild><Button
                    type="button"
                    variant="ghost"
                    size="icon"
                    className="h-8 w-8"
                    disabled={disabled || config.mode === "auto" || idx === config.order.length - 1}
                    onClick={() => moveGroup(idx, 1)}
                    aria-label={t("connections.treeSettings.moveDown")}
                  >
                    <ArrowDown className="h-3 w-3" />
                  </Button></TooltipTrigger><TooltipContent>{t("connections.treeSettings.moveDown")}</TooltipContent></Tooltip>
                  <Tooltip><TooltipTrigger asChild><Button
                    type="button"
                    variant="ghost"
                    size="icon"
                    className="h-8 w-8 text-muted-foreground hover:text-destructive"
                    disabled={disabled || config.mode === "auto"}
                    onClick={() => onChange({ ...config, order: config.order.filter((item) => item !== key) })}
                    aria-label={t("connections.treeSettings.remove")}
                  >
                    <Trash2 className="h-3 w-3" />
                  </Button></TooltipTrigger><TooltipContent>{t("connections.treeSettings.remove")}</TooltipContent></Tooltip>
                </div>
              ))}
            </div>

            {available.length > 0 && (
              <SearchableSelect
                value=""
                disabled={disabled || config.mode === "auto"}
                onValueChange={(v) => onChange({ ...config, order: [...config.order, v] })}
                placeholder={t("connections.treeSettings.addLevel")}
                searchPlaceholder={t("search")}
                items={available.map((key) => ({
                  id: key,
                  label: t(`connections.treeSettings.groups.${key}`, key),
                  icon: Plus,
                }))}
                triggerClassName="h-9 text-sm"
              />
            )}
          </div>

          <div className="flex items-center justify-between">
            <Label htmlFor="include-unknown" className="text-xs">
              {t("connections.treeSettings.includeUnknown")}
            </Label>
            <Switch
              id="include-unknown"
              disabled={disabled}
              checked={config.includeUnknown}
              onCheckedChange={(includeUnknown) => onChange({ ...config, includeUnknown })}
            />
          </div>

          <div className="rounded-md border border-border/35 bg-background p-3">
            <div className="mb-2 flex items-center justify-between gap-3">
              <div>
                <Label htmlFor="tree-quick-access" className="text-xs font-medium">
                  {t("connections.treeSettings.quickAccess.title")}
                </Label>
                <p className="mt-0.5 text-xs leading-snug text-muted-foreground">
                  {t("connections.treeSettings.quickAccess.description")}
                </p>
              </div>
              <Switch
                id="tree-quick-access"
                disabled={disabled}
                checked={quickAccess.enabled}
                onCheckedChange={(enabled) => updateQuickAccess({ enabled })}
              />
            </div>

            <div className={cn("space-y-3", !quickAccess.enabled && "opacity-50 pointer-events-none")}>
              <div>
                <Label id={placementLabelId} className="mb-1.5 block text-xs font-medium text-muted-foreground">
                  {t("connections.treeSettings.quickAccess.connectionPlacementLabel")}
                </Label>
                <div role="group" aria-labelledby={placementLabelId} className="flex gap-2">
                  {(["hover", "inspector"] as const).map((placement) => (
                    <Button
                      key={placement}
                      type="button"
                      variant={quickAccess.connectionPlacement === placement ? "default" : "outline"}
                      size="sm"
                      className="h-auto min-h-9 flex-1 whitespace-normal [@media(pointer:coarse)]:min-h-11"
                      disabled={disabled || !quickAccess.enabled}
                      aria-pressed={quickAccess.connectionPlacement === placement}
                      onClick={() => updateQuickAccess({ connectionPlacement: placement })}
                    >
                      {t(`connections.treeSettings.quickAccess.connectionPlacement.${placement}`)}
                    </Button>
                  ))}
                </div>
              </div>
              <div>
                <Label className="mb-1.5 block text-xs font-medium uppercase tracking-wider text-muted-foreground">
                  {t("connections.treeSettings.quickAccess.protocolsLabel")}
                </Label>
                <div className="grid grid-cols-2 gap-1 sm:grid-cols-5">
                  {TREE_QUICK_ACCESS_PROTOCOLS.map((protocol) => {
                    const Icon = quickAccessIcons[protocol];
                    const selected = quickAccess.protocols.includes(protocol);
                    return (
                      <Button
                        key={protocol}
                        type="button"
                        variant={selected ? "default" : "outline"}
                        size="sm"
                        className="h-9 gap-1 px-2 text-sm"
                        onClick={() => toggleProtocol(protocol)}
                        disabled={disabled || !quickAccess.enabled}
                        aria-pressed={selected}
                      >
                        <Icon className="h-3 w-3" />
                        {t(`connections.treeSettings.quickAccess.protocols.${protocol}`)}
                      </Button>
                    );
                  })}
                </div>
              </div>

            </div>
          </div>
        </div>

  );
}

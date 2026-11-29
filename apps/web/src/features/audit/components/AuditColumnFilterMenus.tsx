import { useState } from "react";
import { useTranslation } from "react-i18next";
import { useQuery } from "@tanstack/react-query";
import { Check, X } from "lucide-react";
import { cn } from "@/shared/lib/utils";
import { Badge } from "@/shared/ui-primitives/badge";
import { Button } from "@/shared/ui-primitives/button";
import { Input } from "@/shared/ui-primitives/input";
import { Command, CommandGroup, CommandInput, CommandItem, CommandList } from "@/shared/ui-primitives/command";
import { CommandPickerEmptyRow, CommandPickerLoading } from "@/shared/ui-shared/CommandPicker";
import MultiSelect from "@/shared/ui-shared/MultiSelect";
import type { EntityOption } from "@/shared/ui-shared/EntitySelect";
import { useDebouncedValue } from "@/shared/hooks/useDebouncedValue";
import { listAuditEventTypes, searchAuditActors, searchAuditTargets } from "@/features/audit/api";
import { resolveAuditAction } from "@/features/audit/lib/auditActions";
import { recordedName } from "@/features/audit/lib/auditLabels";
import type { AuditActorOption, AuditLookupOption } from "@/shared/api/types";

const LOOKUP_LIMIT = 30;
const LOOKUP_DEBOUNCE_MS = 200;

interface AuditLookupItem {
  key: string;
  label: string;
  secondary?: string;
  option: unknown;
}

interface AuditAsyncLookupProps {
  /** Query identity without the search term (kind/type scope). */
  queryScope: readonly unknown[];
  load: (search: string) => Promise<AuditLookupItem[]>;
  selected: (item: AuditLookupItem) => boolean;
  onToggle: (item: AuditLookupItem) => void;
  searchPlaceholder: string;
  groupLabel: string;
  emptyText: string;
  loadingText: string;
  unavailableText: string;
}

/**
 * The one async lookup body behind the audit column funnels. A failed or denied
 * lookup renders an explicit unavailable state and drops every previously
 * received option: a partial permission or an error must never read as an
 * authoritative empty catalog.
 */
function AuditAsyncLookup({
  queryScope,
  load,
  selected,
  onToggle,
  searchPlaceholder,
  groupLabel,
  emptyText,
  loadingText,
  unavailableText,
}: Readonly<AuditAsyncLookupProps>) {
  const [search, setSearch] = useState("");
  const debouncedSearch = useDebouncedValue(search.trim(), LOOKUP_DEBOUNCE_MS);
  const lookup = useQuery({
    queryKey: ["audit-lookup", ...queryScope, debouncedSearch],
    queryFn: () => load(debouncedSearch),
  });
  const unavailable = lookup.isError;
  const items = unavailable ? [] : (lookup.data ?? []);

  return (
    <>
      <Command shouldFilter={false}>
        <CommandInput
          value={search}
          onValueChange={setSearch}
          placeholder={searchPlaceholder}
          className="h-9 text-sm"
          autoFocus
        />
        <CommandList className="max-h-72">
          {lookup.isLoading ? (
            <CommandPickerLoading>{loadingText}</CommandPickerLoading>
          ) : unavailable ? (
            <div role="alert" className="px-3 py-4 text-center text-xs text-muted-foreground">
              {unavailableText}
            </div>
          ) : items.length === 0 ? (
            <CommandPickerEmptyRow>{emptyText}</CommandPickerEmptyRow>
          ) : (
            <CommandGroup heading={groupLabel}>
              {items.map((item) => {
                const isSelected = selected(item);
                return (
                  <CommandItem
                    key={item.key}
                    value={`${item.label} ${item.secondary ?? ""}`}
                    onSelect={() => onToggle(item)}
                    className="group gap-2 py-1.5"
                  >
                    <Check
                      className={cn(
                        "size-4 shrink-0",
                        isSelected ? "opacity-100" : "opacity-0",
                      )}
                    />
                    <span className="min-w-0">
                      <span className="block truncate text-sm">{item.label}</span>
                      {item.secondary && (
                        <span className="block truncate font-mono text-xs text-muted-foreground">
                          {item.secondary}
                        </span>
                      )}
                    </span>
                  </CommandItem>
                );
              })}
            </CommandGroup>
          )}
        </CommandList>
      </Command>
    </>
  );
}

export interface AuditActorFilterMenuProps {
  /** The chosen initiator, or null for every recorded principal. */
  value: AuditActorOption | null;
  onChange: (next: AuditActorOption | null) => void;
  /** Localizes a recorded authentication-channel key (`mcp_agent`, …). */
  channelLabel: (kind?: string) => string;
  /** Closes the funnel after a committed single-value pick. */
  close: () => void;
}

export function AuditActorFilterMenu({
  value,
  onChange,
  channelLabel,
  close,
}: Readonly<AuditActorFilterMenuProps>) {
  const { t } = useTranslation();
  const toItem = (actor: AuditActorOption): AuditLookupItem => ({
    key: actor.id,
    label: recordedName(actor.label) ?? t("auditLog.actorNameMissing"),
    secondary: [actor.secondary ? channelLabel(actor.secondary) : undefined, actor.id]
      .filter(Boolean)
      .join(" · "),
    option: actor,
  });

  return (
    <div className="p-1">
      <AuditAsyncLookup
        queryScope={["actor"]}
        load={async (search) =>
          (await searchAuditActors({ search: search || undefined, limit: LOOKUP_LIMIT })).map(toItem)
        }
        selected={(item) => item.key === value?.id}
        onToggle={(item) => {
          const next = item.key === value?.id ? null : (item.option as AuditActorOption);
          onChange(next);
          if (next) close();
        }}
        searchPlaceholder={t("auditLog.actorSearchPlaceholder")}
        groupLabel={t("auditLog.lookupGroup")}
        emptyText={t("auditLog.lookupEmpty")}
        loadingText={t("auditLog.lookupLoading")}
        unavailableText={t("auditLog.lookupUnavailable")}
      />
    </div>
  );
}

export interface AuditTargetFilterMenuProps {
  targetTypes: string[];
  targetTypeItems: EntityOption[];
  onTargetTypesChange: (values: string[]) => void;
  value: AuditLookupOption[];
  onChange: (next: AuditLookupOption[]) => void;
  /** Scopes the server lookup to one target type when exactly one is chosen. */
  targetType?: string;
  kindLabel: (kind?: string) => string;
}

export function AuditTargetFilterMenu({
  targetTypes,
  targetTypeItems,
  onTargetTypesChange,
  value,
  onChange,
  targetType,
  kindLabel,
}: Readonly<AuditTargetFilterMenuProps>) {
  const { t } = useTranslation();
  const selectedKeys = new Set(value.map((option) => `${option.target_type}:${option.id}`));
  const toItem = (option: AuditLookupOption): AuditLookupItem => ({
    key: `${option.target_type}:${option.id}`,
    label: recordedName(option.label) ?? t("auditLog.targetNameMissing"),
    secondary: [kindLabel(option.kind), option.secondary ?? option.id].filter(Boolean).join(" · "),
    option,
  });

  return (
    <div className="space-y-2 p-2">
      <MultiSelect
        items={targetTypeItems}
        value={targetTypes}
        onValueChange={onTargetTypesChange}
        placeholder={t("auditLog.allTargetTypes")}
        searchPlaceholder={t("auditLog.targetTypeSearchPlaceholder")}
        emptyText={t("auditLog.lookupEmpty")}
        aria-label={t("auditLog.targetType")}
      />
      <AuditAsyncLookup
        queryScope={["target", targetType ?? "all"]}
        load={async (search) =>
          (
            await searchAuditTargets({
              targetType,
              search: search || undefined,
              limit: LOOKUP_LIMIT,
            })
          ).map(toItem)
        }
        selected={(item) => selectedKeys.has(item.key)}
        onToggle={(item) => {
          const key = item.key;
          onChange(
            selectedKeys.has(key)
              ? value.filter((option) => `${option.target_type}:${option.id}` !== key)
              : [...value, item.option as AuditLookupOption],
          );
        }}
        searchPlaceholder={t("auditLog.targetSearchPlaceholder")}
        groupLabel={t("auditLog.lookupGroup")}
        emptyText={t("auditLog.lookupEmpty")}
        loadingText={t("auditLog.lookupLoading")}
        unavailableText={t("auditLog.lookupUnavailable")}
      />
    </div>
  );
}

export interface AuditEventTypeFilterMenuProps {
  /** Selected event types; preserved as user input even when the catalog fails. */
  value: string[];
  onChange: (values: string[]) => void;
}

/**
 * Action-column funnel body. The recorded event types come from the backend
 * catalog, so a failed or denied read is an unavailable catalog, not an empty
 * one: the control stays discoverable, cached catalog rows are masked, and the
 * current selection remains visible and removable. Retry re-runs the same read.
 */
export function AuditEventTypeFilterMenu({
  value,
  onChange,
}: Readonly<AuditEventTypeFilterMenuProps>) {
  const { t, i18n } = useTranslation();
  const [search, setSearch] = useState("");
  const catalog = useQuery({
    queryKey: ["audit", "event-types"],
    queryFn: listAuditEventTypes,
  });
  const resolve = (action: string) => resolveAuditAction(action, t, (key) => i18n.exists(key));
  const selected = new Set(value);
  const normalizedQuery = search.trim().toLocaleLowerCase();
  const filtered = (catalog.isError ? [] : (catalog.data ?? []))
    .map((action) => ({ action, ...resolve(action) }))
    .filter((option) => !normalizedQuery
      || [option.label, option.secondary]
        .filter((part): part is string => Boolean(part))
        .some((part) => part.toLocaleLowerCase().includes(normalizedQuery)));
  const retrying = catalog.isError && catalog.isFetching;
  const unavailable = catalog.isError && !catalog.isFetching;

  const toggle = (action: string) => {
    onChange(selected.has(action) ? value.filter((item) => item !== action) : [...value, action]);
  };

  return (
    <div className="space-y-1 p-1">
      {value.length > 0 && (
        <div className="flex flex-wrap gap-1 px-1 pb-1">
          {value.map((action) => {
            const label = resolve(action).label;
            return (
              <Badge key={action} variant="secondary" className="gap-1 pr-1 text-xs font-normal">
                <span className="max-w-[160px] truncate">{label}</span>
                <button
                  type="button"
                  onClick={() => toggle(action)}
                  aria-label={`${t("remove")} ${label}`}
                  className="flex size-6 items-center justify-center rounded-sm outline-none hover:text-destructive focus-visible:ring-1 focus-visible:ring-ring"
                >
                  <X className="size-3.5" />
                </button>
              </Badge>
            );
          })}
        </div>
      )}
      {unavailable ? (
        <div className="space-y-2 px-2 py-3 text-center">
          <p role="alert" className="text-xs text-muted-foreground">{t("auditLog.lookupUnavailable")}</p>
          <Button type="button" variant="outline" size="sm" onClick={() => catalog.refetch()}>
            {t("retry")}
          </Button>
        </div>
      ) : retrying || (catalog.isPending && !catalog.data) ? (
        <CommandPickerLoading>{t("auditLog.lookupLoading")}</CommandPickerLoading>
      ) : (
        <Command shouldFilter={false}>
          <CommandInput
            value={search}
            onValueChange={setSearch}
            placeholder={t("dataTable.searchValues")}
            className="h-9 text-sm"
            autoFocus
          />
          <CommandList className="max-h-72">
            {filtered.length === 0 ? (
              <CommandPickerEmptyRow>{t("auditLog.lookupEmpty")}</CommandPickerEmptyRow>
            ) : (
              <CommandGroup heading={t("auditLog.lookupGroup")}>
                {filtered.map((option) => (
                  <CommandItem
                    key={option.action}
                    value={`${option.label} ${option.secondary ?? ""}`}
                    onSelect={() => toggle(option.action)}
                    className="group gap-2 py-1.5"
                  >
                    <Check
                      className={cn(
                        "size-4 shrink-0",
                        selected.has(option.action) ? "opacity-100" : "opacity-0",
                      )}
                    />
                    <span className="min-w-0">
                      <span className="block truncate text-sm">{option.label}</span>
                      {option.secondary && (
                        <span className="block truncate font-mono text-xs text-muted-foreground">
                          {option.secondary}
                        </span>
                      )}
                    </span>
                  </CommandItem>
                ))}
              </CommandGroup>
            )}
          </CommandList>
        </Command>
      )}
    </div>
  );
}

export interface AuditTimeFilterMenuProps {
  from: string;
  to: string;
  onFromChange: (value: string) => void;
  onToChange: (value: string) => void;
  presets: readonly { key: string; hours: number }[];
  onPreset: (hours: number) => void;
}

/** Date-range body for the timestamp column funnel; presets edit the same state. */
export function AuditTimeFilterMenu({
  from,
  to,
  onFromChange,
  onToChange,
  presets,
  onPreset,
}: Readonly<AuditTimeFilterMenuProps>) {
  const { t } = useTranslation();
  return (
    <div className="space-y-2 p-2">
      <div className="flex flex-wrap gap-1">
        {presets.map((preset) => (
          <Button
            key={preset.key}
            type="button"
            variant="outline"
            size="sm"
            className="px-2 font-normal"
            onClick={() => onPreset(preset.hours)}
          >
            {t(`auditLog.presets.${preset.key}`)}
          </Button>
        ))}
      </div>
      <label className="grid gap-1 text-xs">
        {t("auditLog.fromPlaceholder")}
        <Input
          type="datetime-local"
          value={from}
          onChange={(event) => onFromChange(event.target.value)}
          aria-label={t("auditLog.fromPlaceholder")}
          className="h-9 text-sm"
        />
      </label>
      <label className="grid gap-1 text-xs">
        {t("auditLog.toPlaceholder")}
        <Input
          type="datetime-local"
          value={to}
          onChange={(event) => onToChange(event.target.value)}
          aria-label={t("auditLog.toPlaceholder")}
          className="h-9 text-sm"
        />
      </label>
    </div>
  );
}

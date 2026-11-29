import { useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { Button } from "@/shared/ui-primitives/button";
import { Input } from "@/shared/ui-primitives/input";
import FormField, { FormFieldControl } from "@/shared/ui-shared/FormField";
import FormSelect from "@/shared/ui-shared/FormSelect";
import { listZabbixMetricItems, type QuerySourceItem, type ZabbixMetricItem } from "./api";

interface Props {
  source: QuerySourceItem | null;
  targetId: string;
  selectedKey: string;
  disabled: boolean;
  onSelect: (item: ZabbixMetricItem) => void;
}

export default function ZabbixMetricItemPicker({ source, targetId, selectedKey, disabled, onSelect }: Props) {
  const { t } = useTranslation();
  const [filter, setFilter] = useState("");
  const [submittedFilter, setSubmittedFilter] = useState<string | null>(null);
  const canBrowse = !!source && !!targetId && !disabled;
  const catalog = useQuery({
    queryKey: ["observability", "zabbix-items", source?.id, source?.query_url, targetId, submittedFilter],
    queryFn: () => listZabbixMetricItems({
      query_source_id: source!.id,
      query_url: source!.query_url,
      target_id: targetId,
      search: submittedFilter,
    }),
    enabled: canBrowse && submittedFilter !== null,
    retry: false,
    staleTime: 30_000,
  });
  const search = () => {
    if (!canBrowse) return;
    const value = filter.trim();
    if (submittedFilter === value) void catalog.refetch();
    else setSubmittedFilter(value);
  };
  return (
    <div className="grid min-w-0 gap-2 rounded-md border p-3 sm:col-span-2">
      <FormField
        htmlFor="zabbix-item-search"
        label={t("observability.metric.itemCatalog.search")}
        help={t("observability.metric.itemCatalog.hint")}
      >
        <div className="flex min-w-0 gap-2">
          <FormFieldControl><Input
            id="zabbix-item-search"
            value={filter}
            maxLength={128}
            disabled={!canBrowse || catalog.isFetching}
            onChange={(event) => setFilter(event.target.value)}
            onKeyDown={(event) => {
              if (event.key === "Enter") {
                event.preventDefault();
                search();
              }
            }}
            className="min-w-0"
          /></FormFieldControl>
          <Button
            type="button"
            variant="outline"
            disabled={!canBrowse || catalog.isFetching}
            onClick={search}
          >
            {catalog.isFetching
              ? t("observability.metric.itemCatalog.loading")
              : t("observability.metric.itemCatalog.browse")}
          </Button>
        </div>
      </FormField>
      {catalog.isError ? (
        <p role="alert" className="text-xs text-destructive">
          {t("observability.metric.itemCatalog.failed")}
        </p>
      ) : catalog.data ? (
        catalog.data.items.length ? (
          <>
            <FormSelect
              label={t("observability.metric.itemCatalog.choose")}
              value={catalog.data.items.find((item) => item.key === selectedKey)?.itemid ?? "none"}
              disabled={!canBrowse || catalog.isFetching}
              contentClassName="max-w-[--radix-select-trigger-width]"
              options={[
                { value: "none", label: t("observability.metric.itemCatalog.placeholder"), disabled: true },
                ...catalog.data.items.map((item) => {
                  const supported = ["0", "1", "2", "3", "4"].includes(item.value_type);
                  return {
                    value: item.itemid,
                    label: supported ? `${item.name} (${item.key})`
                      : `${item.name} (${item.key}) - ${t("observability.metric.itemCatalog.unsupportedType")}`,
                    disabled: !supported,
                  };
                }),
              ]}
              onValueChange={(id) => {
                const item = catalog.data?.items.find((candidate) => candidate.itemid === id);
                if (item) onSelect(item);
              }}
            />
            {catalog.data.has_more ? (
              <p className="text-xs text-muted-foreground">{t("observability.metric.itemCatalog.more")}</p>
            ) : null}
          </>
        ) : (
          <p role="status" className="text-xs text-muted-foreground">{t("observability.metric.itemCatalog.empty")}</p>
        )
      ) : null}
    </div>
  );
}

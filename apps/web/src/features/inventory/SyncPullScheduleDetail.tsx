import { useTranslation } from "react-i18next";
import { Link, useParams } from "react-router";
import { useQuery } from "@tanstack/react-query";
import { ArrowLeft, CalendarClock } from "lucide-react";
import PageChrome from "@/shared/ui-shared/PageChrome";
import PageState from "@/shared/ui-shared/PageState";
import EntityDetail, { type EntityDetailField } from "@/shared/ui-shared/EntityDetail";
import { Button } from "@/shared/ui-primitives/button";
import { getPullSchedule } from "@/features/inventory/sync-api";
import { SYNC_PROVIDERS_ROUTE } from "./syncSections";

/** Placeholder for a timestamp the schedule has not produced yet. */
const NOT_SCHEDULED = "—";

/**
 * Read-only detail of one pull schedule.
 *
 * The surface is identity and timing only: the schedule id, the provider it
 * pulls from, the pinned mapping version, its cron/timezone and the next/last
 * run timestamps. The principal binding, the occurrence log and every mutation
 * (create, cancel, delete) stay on the backend and are not rendered — the route
 * is read-only even for an administrator.
 */
const SyncPullScheduleDetail = () => {
  const { t, i18n } = useTranslation();
  const { id } = useParams<{ id: string }>();
  const scheduleQuery = useQuery({
    queryKey: ["sync", "pull-schedule", id],
    queryFn: () => getPullSchedule(id!),
    enabled: !!id,
    retry: false,
  });

  const backLink = (
    <Button asChild variant="ghost" className="self-start">
      <Link to={SYNC_PROVIDERS_ROUTE}>
        <ArrowLeft className="size-4" />
        {t("inventory.sync.providersTab")}
      </Link>
    </Button>
  );

  if (!id || scheduleQuery.isPending) {
    return (
      <div className="flex min-w-0 flex-col gap-4">
        <PageChrome title={t("inventory.sync.pullScheduleTitle")} icon={CalendarClock} />
        <PageState kind="loading" />
      </div>
    );
  }

  if (scheduleQuery.isError || !scheduleQuery.data) {
    return (
      <div className="flex min-w-0 flex-col gap-4">
        {backLink}
        <PageChrome title={t("inventory.sync.pullScheduleTitle")} icon={CalendarClock} />
        <PageState
          kind="error"
          title={t("inventory.sync.pullScheduleUnavailable")}
          description={t("inventory.sync.pullScheduleUnavailableDescription")}
          action={
            <Button variant="outline" onClick={() => void scheduleQuery.refetch()}>
              {t("retry")}
            </Button>
          }
        />
      </div>
    );
  }

  const schedule = scheduleQuery.data;
  const formatMoment = (value?: string) =>
    value ? new Date(value).toLocaleString(i18n.language) : NOT_SCHEDULED;
  const fields: EntityDetailField[] = [
    { label: t("inventory.sync.pullScheduleId"), value: schedule.id },
    { label: t("inventory.sync.pullScheduleProvider"), value: schedule.providerId },
    { label: t("inventory.sync.pullScheduleMapping"), value: schedule.mappingRef },
    { label: t("inventory.sync.pullScheduleCron"), value: schedule.cronExpression },
    { label: t("inventory.sync.pullScheduleTimezone"), value: schedule.timezone },
    { label: t("inventory.sync.pullScheduleNextRun"), value: formatMoment(schedule.nextRunAt) },
    { label: t("inventory.sync.pullScheduleLastRun"), value: formatMoment(schedule.lastRunAt) },
  ];

  return (
    <EntityDetail
      icon={CalendarClock}
      title={t("inventory.sync.pullScheduleTitle")}
      backHref={SYNC_PROVIDERS_ROUTE}
      backLabel={t("inventory.sync.providersTab")}
      status={{
        tone: schedule.enabled ? "positive" : "neutral",
        label: schedule.enabled ? t("enabled") : t("disabled"),
      }}
      fields={fields}
      actions={[]}
    />
  );
};

export default SyncPullScheduleDetail;

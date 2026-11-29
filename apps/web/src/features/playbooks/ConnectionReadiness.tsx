import { useTranslation } from "react-i18next";
import { Button } from "@/shared/ui-primitives/button";
import FormSection from "@/shared/ui-shared/FormSection";
import type { PlaybookTargetSelectorPreview } from "./api";
import { connectionsReady, type LaunchResource } from "./launchReadiness";

export function ConnectionReadiness({ preview, onRetry, pending = false }: Readonly<{
  preview: LaunchResource<PlaybookTargetSelectorPreview>;
  onRetry: () => void;
  pending?: boolean;
}>) {
  const { t } = useTranslation();
  const data = preview.status === "ready" ? preview.data : undefined;
  const readiness = data?.connection_readiness;
  const ready = connectionsReady(data);
  return <FormSection
    title={t("playbooks.connectionReadiness.title", { defaultValue: "Connection readiness" })}
    description={t("playbooks.connectionReadiness.scope", { defaultValue: "Checks configuration for your current account, without connecting to hosts. Schedules use their owner's current permissions at run time." })}
    action={<Button type="button" variant="outline" size="sm" disabled={pending || preview.status === "loading"} onClick={onRetry}>{t("playbooks.connectionReadiness.check", { defaultValue: "Check again" })}</Button>}
  >
    {preview.status === "loading" ? <p role="status" className="text-sm">{t("playbooks.connectionReadiness.loading", { defaultValue: "Checking connections and credential access…" })}</p>
      : preview.status === "failed" || !data || !readiness ? <p role="alert" className="text-sm text-status-warning">{t("playbooks.connectionReadiness.failed", { defaultValue: "Readiness could not be checked. Check your permissions and try again." })}</p>
        : <div className="flex min-w-0 flex-col gap-2 text-sm">
          <p role="status" className="font-medium">{data.total === 0
            ? t("playbooks.connectionReadiness.noHosts", { defaultValue: "No eligible hosts. Add a host with a bound address and a supported connection record." })
            : ready ? t("playbooks.connectionReadiness.ready", { count: readiness.ready_hosts, defaultValue: "Configuration ready for {{count}} hosts." })
              : t("playbooks.connectionReadiness.blocked", { ready: readiness.ready_hosts, total: data.total, defaultValue: "Configuration ready for {{ready}} of {{total}} hosts." })}</p>
          {readiness.unprepared_hosts > 0 && <p className="text-status-warning">{t("playbooks.connectionReadiness.unprepared", { count: readiness.unprepared_hosts, defaultValue: "{{count}} hosts need connection records, credentials, SSH host keys or Windows transport settings. Prepare their connection configuration and check again." })}</p>}
          {readiness.denied_hosts > 0 && <p className="text-status-warning">{t("playbooks.connectionReadiness.denied", { count: readiness.denied_hosts, defaultValue: "Credential delegation or execution access is denied for {{count}} hosts. Ask an administrator to review access." })}</p>}
          {readiness.failed_hosts > 0 && <p className="text-status-warning">{t("playbooks.connectionReadiness.unavailable", { count: readiness.failed_hosts, defaultValue: "{{count}} hosts could not be checked. Try again before enabling." })}</p>}
          {!readiness.complete && <p className="text-status-warning">{t("playbooks.connectionReadiness.incomplete", { defaultValue: "The check does not cover the whole selection. Readiness is not confirmed." })}</p>}
        </div>}
  </FormSection>;
}

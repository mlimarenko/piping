import { useTranslation } from "react-i18next";
import type { PlaybookRunEvent } from "@/features/playbooks/api";

const groups = new Set(["platform", "device_type", "serial", "resources", "ansible", "interfaces", "ip_addresses", "mac_addresses", "virtual_disks"]);
const collectionStatuses = new Set(["unreported", "complete", "partial", "skipped", "error"]);
const writeStatuses = new Set(["success", "skipped", "error"]);
const reasons = new Set(["disabled", "provider_unavailable", "permission_denied", "incomplete_observation", "projection_loss", "invalid_record", "ambiguous_record", "write_policy_disabled", "no_data", "not_applicable", "write_failed", "interfaces_disabled", "conflict", "source_conflict", "serial_conflict", "manual_override", "stale"]);
const uuid = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

function record(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function count(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
}

/** Only the database column, never the event name or payload, establishes origin. */
function isVerifiedReceipt(event: PlaybookRunEvent): boolean {
  const provenance: unknown = event.server_verified_ingest;
  return "server_verified_ingest" in event && provenance === true && event.event_type === "collected_facts_ingest_verified";
}

function receipt(event: PlaybookRunEvent) {
  if (!isVerifiedReceipt(event)) return null;
  const payload: unknown = event.payload;
  if (!record(payload) || payload.collection_origin !== "source_reported" ||
      typeof payload.connection_target_id !== "string" || !uuid.test(payload.connection_target_id) ||
      typeof payload.inventory_id !== "string" || !uuid.test(payload.inventory_id) ||
      (payload.inventory_kind !== "device" && payload.inventory_kind !== "virtual_machine") ||
      typeof payload.observed_at !== "string" || !Number.isFinite(Date.parse(payload.observed_at)) ||
      !Array.isArray(payload.groups) || payload.groups.length > groups.size) return null;
  const seen = new Set<string>();
  const rows = [];
  for (const item of payload.groups) {
    if (!record(item) || typeof item.group !== "string" || !groups.has(item.group) || seen.has(item.group) ||
        !record(item.collection) || typeof item.collection.status !== "string" || !collectionStatuses.has(item.collection.status) ||
        !record(item.write) || typeof item.write.status !== "string" || !writeStatuses.has(item.write.status) ||
        !count(item.write.updated) || !count(item.write.skipped)) return null;
    const collectionReason = item.collection.reason;
    const writeReason = item.write.reason;
    if ((collectionReason != null && (typeof collectionReason !== "string" || !reasons.has(collectionReason))) ||
        (writeReason != null && (typeof writeReason !== "string" || !reasons.has(writeReason)))) return null;
    seen.add(item.group);
    rows.push({ name: item.group, collection: item.collection.status, collectionReason, write: item.write.status, writeReason, updated: item.write.updated, skipped: item.write.skipped });
  }
  if (rows.length === 0) return null;
  const host = typeof event.host === "string" && event.host.length > 0 && event.host.length <= 120 ? event.host : null;
  return { host, target: payload.connection_target_id, inventory: payload.inventory_id, observedAt: payload.observed_at, rows };
}

export function RunOutcomeSummary({ events, loading, failed }: { events: PlaybookRunEvent[]; loading: boolean; failed: boolean }) {
  const { t, i18n } = useTranslation();
  const latest = new Map<string, ReturnType<typeof receipt>>();
  for (const event of events) {
    if (!isVerifiedReceipt(event)) continue;
    latest.set(event.run_id ?? event.id, receipt(event));
  }
  return (
    <section aria-label={t("playbooks.runOutcomes.title")} className="rounded-md border border-border bg-background p-3 text-sm">
      <h3 className="font-medium">{t("playbooks.runOutcomes.title")}</h3>
      {failed ? <p className="mt-1 text-muted-foreground">{t("playbooks.runOutcomes.loadFailed")}</p> : loading ? <p className="mt-1 text-muted-foreground">{t("loading")}</p> : latest.size === 0 ? <p className="mt-1 text-muted-foreground">{t("playbooks.runOutcomes.notRecorded")}</p> :
        Array.from(latest.entries()).map(([key, outcome]) => outcome === null ? <p key={key} className="mt-2 text-muted-foreground">{t("playbooks.runOutcomes.invalid")}</p> : (
          <div key={key} className="mt-3">
            {outcome.host ? <p className="[overflow-wrap:anywhere] font-medium">{t("playbooks.runOutcomes.host", { host: outcome.host })}</p> : null}
            <p className="[overflow-wrap:anywhere] text-xs text-muted-foreground">{t("playbooks.runOutcomes.target", { target: outcome.target, inventory: outcome.inventory })}</p>
            <p className="text-xs text-muted-foreground">{t("playbooks.runOutcomes.observed", { time: new Date(outcome.observedAt).toLocaleString(i18n.resolvedLanguage) })}</p>
            <div className="mt-2 overflow-x-auto"><table className="w-full text-left text-xs"><thead><tr><th className="p-1">{t("playbooks.runOutcomes.group")}</th><th className="p-1">{t("playbooks.runOutcomes.collection")}</th><th className="p-1">{t("playbooks.runOutcomes.write")}</th></tr></thead><tbody>
              {outcome.rows.map((row) => <tr key={row.name} className="border-t border-border"><th scope="row" className="p-1 font-medium">{t(`playbooks.runOutcomes.groups.${row.name}`)}</th><td className="p-1">{t(`playbooks.runOutcomes.status.${row.collection}`)}{row.collectionReason ? ` · ${t(`playbooks.runOutcomes.reasons.${row.collectionReason}`)}` : ""}</td><td className="p-1">{t(`playbooks.runOutcomes.status.${row.write}`)}{row.writeReason ? ` · ${t(`playbooks.runOutcomes.reasons.${row.writeReason}`)}` : ""}<span className="block text-muted-foreground">{t("playbooks.runOutcomes.counts", { updated: row.updated, skipped: row.skipped })}</span></td></tr>)}
            </tbody></table></div>
          </div>
        ))}
    </section>
  );
}

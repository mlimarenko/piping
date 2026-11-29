import { useTranslation } from "react-i18next";
import { z } from "zod";

const field = z.object({
  field: z.enum(["platform_id", "device_type_id", "serial", "resources.vcpus", "resources.memory", "resources.disk"]),
  owned: z.boolean(),
  source_kind: z.string().min(1).max(100),
  source_id: z.string().uuid(),
  observed_at: z.string().refine(value => Number.isFinite(Date.parse(value))),
});

/** A missing record is unknown, not an observation or an absence. */
export default function CollectedHostFields({ value }: { value: unknown }) {
  const { t, i18n } = useTranslation();
  const parsed = z.array(field).max(6).safeParse(value);
  if (!parsed.success || parsed.data.length === 0) return null;
  return <section aria-label={t("inventory.collectedHost.title")} className="flex min-w-0 flex-col gap-2 text-sm">
    <h3 className="font-medium">{t("inventory.collectedHost.title")}</h3>
    <ul className="flex flex-col gap-2">
      {parsed.data.map(item => <li key={item.field} className="break-words [overflow-wrap:anywhere]">
        <div>{t(`inventory.collectedHost.fields.${item.field.replace(".", "_")}`)} — {t(item.owned ? "inventory.collectedHost.owned" : "inventory.collectedHost.manual")}</div>
        <div className="text-xs text-muted-foreground">{t(item.owned ? "inventory.collectedHost.source" : "inventory.collectedHost.previousSource")}: {item.source_kind} / {item.source_id}</div>
        <div className="text-xs text-muted-foreground">{t("inventory.collectedPresence.observedAt")}: <time dateTime={item.observed_at}>{new Date(item.observed_at).toLocaleString(i18n.resolvedLanguage)}</time></div>
      </li>)}
    </ul>
  </section>;
}

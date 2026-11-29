import { useTranslation } from "react-i18next";
import type { CollectedPresence } from "@/shared/api/types";
import StatusChip from "@/shared/ui-shared/StatusChip";

export default function CollectedPresenceIndicator({ presence }: { presence?: CollectedPresence | null }) {
  const { t, i18n } = useTranslation();
  if (!presence) return null;
  const observedAt = new Date(presence.observed_at);
  return (
    <details className="inline-block min-w-0 max-w-full text-xs">
      <summary className="cursor-pointer list-none rounded-sm focus-visible:outline focus-visible:outline-2 focus-visible:outline-primary">
        <StatusChip status={presence.state === "absent" ? "warning" : "positive"} label={t(`inventory.collectedPresence.${presence.state}`)} />
      </summary>
      <div className="mt-1 whitespace-normal break-all text-muted-foreground">
        <div>{t("inventory.collectedPresence.source")}: {presence.source_kind} / {presence.source_id}</div>
        <div>{t("inventory.collectedPresence.observedAt")}: <time dateTime={presence.observed_at}>{observedAt.toLocaleString(i18n.resolvedLanguage)}</time></div>
      </div>
    </details>
  );
}

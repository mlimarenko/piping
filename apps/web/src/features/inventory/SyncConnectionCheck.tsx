import { useTranslation } from "react-i18next";
import { Link2, Loader2 } from "lucide-react";
import { useApiMutation } from "@/shared/api/hooks";
import { Button } from "@/shared/ui-primitives/button";
import { validateProvider } from "./sync-api";

export default function SyncConnectionCheck({ providerId, canExecute }: Readonly<{
  providerId: string;
  canExecute: boolean;
}>) {
  const { t } = useTranslation();
  const check = useApiMutation({ mutationFn: () => validateProvider(providerId) });
  const status = check.error?.status;
  const label = !canExecute || status === 401 || status === 403
    ? "inventory.sync.sourceDetail.checkForbidden"
    : check.isPending
      ? "inventory.sync.sourceDetail.checkPending"
      : check.data?.ok === true
        ? "inventory.sync.sourceDetail.checkPassed"
        : check.isError || check.isSuccess
          ? "inventory.sync.sourceDetail.checkFailed"
          : "inventory.sync.sourceDetail.checkUnknown";

  return (
    <div className="flex flex-wrap items-center gap-2">
      <span role="status" className="text-sm">{t(label)}</span>
      {canExecute && (
        <Button type="button" size="sm" variant="outline" onClick={() => check.mutate()} disabled={check.isPending}>
          {check.isPending ? <Loader2 className="size-4 animate-spin" aria-hidden /> : <Link2 className="size-4" aria-hidden />}
          {t("inventory.sync.testConnection")}
        </Button>
      )}
    </div>
  );
}

import { useState } from "react";
import { useTranslation } from "react-i18next";
import { AlertCircle, Download, Loader2 } from "lucide-react";
import type { Resource } from "@/shared/api/types";
import { Button } from "@/shared/ui-primitives/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/shared/ui-primitives/dialog";
import {
  encodeExportJson,
  encodeSafeCsv,
  MAX_INVENTORY_EXPORT_ROWS,
  projectRowsForExport,
  safeExportFilename,
  type ExportColumnDef,
  type InventoryExportFormat,
  type InventoryExportScope,
} from "@/features/inventory/inventoryExport";

interface InventoryExportDialogProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  entity: string;
  pageRows: ReadonlyArray<Resource>;
  selectedRows: ReadonlyArray<Resource>;
  totalMatching: number;
  columns: ReadonlyArray<ExportColumnDef>;
  /** Fetch authorized rows for `all_filtered` up to `cap`. Must fail closed on 403. */
  fetchAllFiltered: (cap: number) => Promise<{ rows: Resource[]; total: number }>;
  /** Optional download override for tests. */
  onDownload?: (filename: string, mimeType: string, content: string) => void;
}

function triggerBrowserDownload(filename: string, mimeType: string, content: string) {
  const blob = new Blob([content], { type: mimeType });
  const url = URL.createObjectURL(blob);
  const anchor = document.createElement("a");
  anchor.href = url;
  anchor.download = filename;
  document.body.appendChild(anchor);
  anchor.click();
  anchor.remove();
  URL.revokeObjectURL(url);
}

export default function InventoryExportDialog({
  open,
  onOpenChange,
  entity,
  pageRows,
  selectedRows,
  totalMatching,
  columns,
  fetchAllFiltered,
  onDownload = triggerBrowserDownload,
}: InventoryExportDialogProps) {
  const { t } = useTranslation();
  const [scope, setScope] = useState<InventoryExportScope>(
    selectedRows.length > 0 ? "selection" : "page",
  );
  const [format, setFormat] = useState<InventoryExportFormat>("csv");
  const [pending, setPending] = useState(false);
  const [errorMessage, setErrorMessage] = useState<string | null>(null);
  const [truncationNotice, setTruncationNotice] = useState<string | null>(null);

  const effectiveScope: InventoryExportScope =
    scope === "selection" && selectedRows.length === 0 ? "page" : scope;

  const handleExport = async () => {
    setPending(true);
    setErrorMessage(null);
    setTruncationNotice(null);
    try {
      let rowsToExport: ReadonlyArray<Resource>;
      let total = totalMatching;

      if (effectiveScope === "selection") {
        rowsToExport = selectedRows;
        total = selectedRows.length;
      } else if (effectiveScope === "page") {
        rowsToExport = pageRows;
        total = pageRows.length;
      } else {
        const fetched = await fetchAllFiltered(MAX_INVENTORY_EXPORT_ROWS);
        rowsToExport = fetched.rows;
        total = fetched.total;
        if (total > rowsToExport.length && rowsToExport.length >= MAX_INVENTORY_EXPORT_ROWS) {
          setTruncationNotice(
            t("inventory.export.truncatedNotice", {
              exported: rowsToExport.length,
              total,
              cap: MAX_INVENTORY_EXPORT_ROWS,
            }),
          );
        }
      }

      const projected = projectRowsForExport(rowsToExport, columns);
      const filename = safeExportFilename(entity, format);
      if (format === "csv") {
        const csv = encodeSafeCsv(projected, columns);
        onDownload(filename, "text/csv;charset=utf-8", csv);
      } else {
        const json = encodeExportJson(
          entity,
          effectiveScope,
          projected,
          total,
          MAX_INVENTORY_EXPORT_ROWS,
        );
        onDownload(filename, "application/json;charset=utf-8", json);
      }

      if (!(total > rowsToExport.length && rowsToExport.length >= MAX_INVENTORY_EXPORT_ROWS)) {
        onOpenChange(false);
      }
    } catch (err) {
      setErrorMessage(
        err instanceof Error && err.message.trim()
          ? err.message
          : t("inventory.export.failed"),
      );
    } finally {
      setPending(false);
    }
  };

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="sm:max-w-md">
        <DialogHeader>
          <DialogTitle>{t("inventory.export.title")}</DialogTitle>
          <DialogDescription>{t("inventory.export.description")}</DialogDescription>
        </DialogHeader>

        <div className="flex flex-col gap-4 py-2 text-xs">
          <fieldset className="flex flex-col gap-2">
            <legend className="mb-1 font-medium text-foreground">
              {t("inventory.export.scopeLabel")}
            </legend>
            <label className="inline-flex items-center gap-2">
              <input
                type="radio"
                name="export-scope"
                value="page"
                checked={effectiveScope === "page"}
                onChange={() => setScope("page")}
              />
              <span>{t("inventory.export.scopePage", { count: pageRows.length })}</span>
            </label>
            <label className="inline-flex items-center gap-2">
              <input
                type="radio"
                name="export-scope"
                value="selection"
                disabled={selectedRows.length === 0}
                checked={effectiveScope === "selection"}
                onChange={() => setScope("selection")}
              />
              <span>{t("inventory.export.scopeSelection", { count: selectedRows.length })}</span>
            </label>
            <label className="inline-flex items-center gap-2">
              <input
                type="radio"
                name="export-scope"
                value="all_filtered"
                checked={effectiveScope === "all_filtered"}
                onChange={() => setScope("all_filtered")}
              />
              <span>
                {t("inventory.export.scopeAllFiltered", {
                  total: totalMatching,
                  cap: MAX_INVENTORY_EXPORT_ROWS,
                })}
              </span>
            </label>
          </fieldset>

          <fieldset className="flex flex-col gap-2">
            <legend className="mb-1 font-medium text-foreground">
              {t("inventory.export.formatLabel")}
            </legend>
            <label className="inline-flex items-center gap-2">
              <input
                type="radio"
                name="export-format"
                value="csv"
                checked={format === "csv"}
                onChange={() => setFormat("csv")}
              />
              <span>{t("inventory.export.formatCsv")}</span>
            </label>
            <label className="inline-flex items-center gap-2">
              <input
                type="radio"
                name="export-format"
                value="json"
                checked={format === "json"}
                onChange={() => setFormat("json")}
              />
              <span>{t("inventory.export.formatJson")}</span>
            </label>
          </fieldset>

          {effectiveScope === "all_filtered" && totalMatching > MAX_INVENTORY_EXPORT_ROWS && (
            <p
              role="status"
              className="rounded border border-amber-500/40 bg-amber-500/10 px-2.5 py-1.5 text-amber-900 dark:text-amber-200"
            >
              {t("inventory.export.capWarning", {
                total: totalMatching,
                cap: MAX_INVENTORY_EXPORT_ROWS,
              })}
            </p>
          )}

          {truncationNotice && (
            <p
              role="alert"
              className="rounded border border-amber-500/40 bg-amber-500/10 px-2.5 py-1.5 text-amber-900 dark:text-amber-200"
            >
              {truncationNotice}
            </p>
          )}

          {errorMessage && (
            <p role="alert" className="inline-flex items-center gap-1.5 text-status-negative">
              <AlertCircle className="h-3.5 w-3.5 shrink-0" />
              <span>{errorMessage}</span>
            </p>
          )}
        </div>

        <DialogFooter>
          <Button
            type="button"
            variant="outline"
            disabled={pending}
            onClick={() => onOpenChange(false)}
          >
            {t("cancel")}
          </Button>
          <Button type="button" disabled={pending} onClick={() => void handleExport()}>
            {pending ? (
              <Loader2 className="h-3.5 w-3.5 animate-spin" />
            ) : (
              <Download className="h-3.5 w-3.5" />
            )}
            <span>{t("inventory.export.download")}</span>
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

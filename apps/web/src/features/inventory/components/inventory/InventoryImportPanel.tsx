import { useState } from "react";
import { useMutation } from "@tanstack/react-query";
import {
  applyImportPlan,
  preflightInventoryImport,
  type ImportPlan,
  type ImportReceipt,
} from "@/features/inventory/bulkOperations";
import { Button } from "@/shared/ui-primitives/button";
import { Badge } from "@/shared/ui-primitives/badge";

export interface InventoryImportPanelProps {
  defaultEntityType?: "devices" | "sites" | "virtual_machines";
}

export default function InventoryImportPanel({
  defaultEntityType = "sites",
}: InventoryImportPanelProps) {
  const [entityType, setEntityType] = useState<"devices" | "sites" | "virtual_machines">(
    defaultEntityType,
  );
  const [sourceFormat, setSourceFormat] = useState<"csv" | "yaml">("csv");
  const [mode, setMode] = useState<"create" | "update" | "upsert">("upsert");
  const [content, setContent] = useState("");
  const [plan, setPlan] = useState<ImportPlan | null>(null);
  const [receipt, setReceipt] = useState<ImportReceipt | null>(null);
  const [errorMessage, setErrorMessage] = useState<string | null>(null);

  const preflightMut = useMutation({
    mutationFn: () =>
      preflightInventoryImport({
        entity_type: entityType,
        source_format: sourceFormat,
        mode,
        content,
        column_mapping: {},
      }),
    onSuccess: (nextPlan) => {
      setPlan(nextPlan);
      setReceipt(null);
      setErrorMessage(null);
    },
    onError: (err: Error) => {
      // Malformed file preserves draft/mapping without clearing editor content
      setErrorMessage(err.message);
    },
  });

  const applyMut = useMutation({
    mutationFn: () => {
      if (!plan) throw new Error("Run preflight first");
      return applyImportPlan(plan.id, {
        expected_file_sha256: plan.file_sha256,
        expected_schema_digest: plan.schema_digest,
        expected_plan_digest: plan.plan_digest,
        idempotency_key: `apply-${plan.id}-${plan.plan_digest.slice(0, 12)}`,
      });
    },
    onSuccess: (nextReceipt) => {
      setReceipt(nextReceipt);
      setErrorMessage(null);
    },
    onError: (err: Error) => {
      setErrorMessage(err.message);
    },
  });

  return (
    <section
      aria-label="Inventory CSV/YAML import"
      className="flex flex-col gap-3 rounded-md border border-border bg-card p-4"
    >
      <div className="flex flex-wrap items-center gap-2">
        <select
          aria-label="Entity type"
          value={entityType}
          onChange={(e) => setEntityType(e.target.value as "devices" | "sites" | "virtual_machines")}
          className="h-9 rounded-md border border-border bg-background px-2 text-sm"
        >
          <option value="sites">Sites</option>
          <option value="devices">Devices</option>
          <option value="virtual_machines">Virtual Machines</option>
        </select>
        <select
          aria-label="Source format"
          value={sourceFormat}
          onChange={(e) => setSourceFormat(e.target.value as "csv" | "yaml")}
          className="h-9 rounded-md border border-border bg-background px-2 text-sm"
        >
          <option value="csv">CSV</option>
          <option value="yaml">YAML</option>
        </select>
        <select
          aria-label="Import mode"
          value={mode}
          onChange={(e) => setMode(e.target.value as "create" | "update" | "upsert")}
          className="h-9 rounded-md border border-border bg-background px-2 text-sm"
        >
          <option value="create">Create</option>
          <option value="update">Update</option>
          <option value="upsert">Upsert</option>
        </select>
      </div>

      <textarea
        aria-label="Import content"
        rows={6}
        value={content}
        onChange={(e) => setContent(e.target.value)}
        placeholder="name,status,description"
        className="w-full rounded-md border border-border bg-background p-2 font-mono text-xs"
      />

      {errorMessage && (
        <div role="alert" className="rounded-md border border-status-negative/40 bg-status-negative/10 px-3 py-2 text-xs text-status-negative">
          {errorMessage}
        </div>
      )}

      <div className="flex items-center gap-2">
        <Button
          type="button"
          size="sm"
          disabled={!content.trim() || preflightMut.isPending}
          onClick={() => preflightMut.mutate()}
        >
          Preflight Plan
        </Button>
        <Button
          type="button"
          size="sm"
          variant="outline"
          disabled={!plan || plan.status !== "ready" || applyMut.isPending}
          onClick={() => applyMut.mutate()}
        >
          Apply Plan
        </Button>
      </div>

      {plan && (
        <div className="flex flex-col gap-2 rounded-md border border-border p-3 text-xs">
          <div className="flex flex-wrap items-center gap-2">
            <Badge variant="outline">{plan.status}</Badge>
            <span>
              Valid: {plan.valid_rows} / {plan.total_rows} (Blocked: {plan.blocked_rows})
            </span>
          </div>
          {plan.diagnostics.length > 0 && (
            <ul className="list-disc pl-4 text-status-negative">
              {plan.diagnostics.map((d, i) => (
                <li key={`${d.row_number}-${d.code}-${i}`}>
                  Row {d.row_number} [{d.code}]: {d.message}
                </li>
              ))}
            </ul>
          )}
        </div>
      )}

      {receipt && (
        <div role="status" className="rounded-md border border-border p-3 text-xs">
          Receipt {receipt.id}: {receipt.status} (committed: {receipt.committed_count}, failed:{" "}
          {receipt.failed_count}, cancelled: {receipt.cancelled_count})
        </div>
      )}
    </section>
  );
}

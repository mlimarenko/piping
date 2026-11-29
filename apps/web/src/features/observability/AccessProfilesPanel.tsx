import { useMemo, useState } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { AlertTriangle, Eye, Plus, Shield, Trash2 } from "lucide-react";
import { usePermissions } from "@/shared/auth/permissionsContext";
import { Badge } from "@/shared/ui-primitives/badge";
import { Button } from "@/shared/ui-primitives/button";
import { Input } from "@/shared/ui-primitives/input";
import FormField from "@/shared/ui-shared/FormField";
import FormSection from "@/shared/ui-shared/FormSection";
import {
  createAccessProfile,
  deleteAccessProfile,
  listAccessProfiles,
  previewAccessProfile,
  updateAccessProfile,
  type AccessProfileEntry,
  type AccessProfilePayload,
  type AccessProfilePreviewResponse,
} from "./api";

const QUERY_KEY = ["monitoring", "access-profiles"] as const;

type AccessProfileMode = "direct_http" | "mtls_gateway" | "static";

interface AccessProfileDraft {
  name: string;
  slug: string;
  description: string;
  mode: AccessProfileMode;
  target_source: string;
  scheme: "http" | "https";
  port: string;
  metrics_path_template: string;
  tls_ca_file: string;
  tls_cert_file: string;
  tls_key_file: string;
  tls_server_name: string;
}

const EMPTY_DRAFT: AccessProfileDraft = {
  name: "",
  slug: "",
  description: "",
  mode: "direct_http",
  target_source: "primary_ip",
  scheme: "http",
  port: "9100",
  metrics_path_template: "/metrics",
  tls_ca_file: "",
  tls_cert_file: "",
  tls_key_file: "",
  tls_server_name: "",
};

function draftFromEntry(entry: AccessProfileEntry): AccessProfileDraft {
  return {
    name: entry.name,
    slug: entry.slug,
    description: entry.description,
    mode: (entry.mode as AccessProfileMode) || "direct_http",
    target_source: entry.target_source,
    scheme: entry.scheme === "https" ? "https" : "http",
    port: entry.port != null ? String(entry.port) : "",
    metrics_path_template: entry.metrics_path_template,
    tls_ca_file: entry.tls_ca_file ?? "",
    tls_cert_file: entry.tls_cert_file ?? "",
    tls_key_file: entry.tls_key_file ?? "",
    tls_server_name: entry.tls_server_name ?? "",
  };
}

function validateAccessProfileDraft(draft: AccessProfileDraft): string | null {
  if (!draft.name.trim()) return "Name is required.";
  if (!/^[a-z0-9][a-z0-9_-]*$/.test(draft.slug.trim())) {
    return "Slug must use lowercase letters, digits, '-' or '_'.";
  }
  if (!draft.metrics_path_template.trim().startsWith("/")) {
    return "Metrics path template must start with '/'.";
  }
  if (draft.port.trim() !== "") {
    const p = Number(draft.port);
    if (!Number.isInteger(p) || p < 1 || p > 65535) {
      return "Port must be an integer between 1 and 65535.";
    }
  }
  if (draft.mode === "mtls_gateway") {
    if (draft.target_source !== "host_name" && draft.target_source !== "fqdn") {
      return "mTLS gateway mode requires target source host_name or fqdn.";
    }
    if (draft.scheme !== "https") {
      return "mTLS gateway mode requires scheme https.";
    }
  }
  if (draft.mode === "static" && draft.target_source !== "explicit" && draft.target_source !== "static") {
    return "Static mode requires target source explicit or static.";
  }
  for (const tlsVal of [draft.tls_ca_file, draft.tls_cert_file, draft.tls_key_file]) {
    if (tlsVal.includes("-----BEGIN") || tlsVal.toUpperCase().includes("PRIVATE KEY")) {
      return "TLS fields accept collector file paths only, never inline key material.";
    }
  }
  return null;
}

function toPayload(draft: AccessProfileDraft): AccessProfilePayload {
  return {
    name: draft.name.trim(),
    slug: draft.slug.trim().toLowerCase(),
    description: draft.description.trim(),
    mode: draft.mode,
    target_source: draft.target_source,
    scheme: draft.scheme,
    port: draft.port.trim() === "" ? null : Number(draft.port),
    metrics_path_template: draft.metrics_path_template.trim(),
    labels: {},
    tls_ca_file: draft.tls_ca_file.trim() || null,
    tls_cert_file: draft.tls_cert_file.trim() || null,
    tls_key_file: draft.tls_key_file.trim() || null,
    tls_server_name: draft.tls_server_name.trim() || null,
    tls_insecure_skip_verify: false,
    enabled: true,
  };
}

export default function AccessProfilesPanel() {
  const { t } = useTranslation();
  const { can } = usePermissions();
  const qc = useQueryClient();
  const canWrite = can("UPDATE", "MONITORING", "entry");

  const listQuery = useQuery({
    queryKey: QUERY_KEY,
    queryFn: listAccessProfiles,
    retry: false,
  });

  const [editingId, setEditingId] = useState<string | null>(null);
  const [draft, setDraft] = useState<AccessProfileDraft>(EMPTY_DRAFT);
  const [sampleHost, setSampleHost] = useState("web-01.nodes.piping.space");
  const [sampleIp, setSampleIp] = useState("192.0.2.10");
  const [sampleJob, setSampleJob] = useState("node");
  const [preview, setPreview] = useState<AccessProfilePreviewResponse | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);

  const validationError = useMemo(() => validateAccessProfileDraft(draft), [draft]);

  const handleModeChange = (mode: AccessProfileMode) => {
    setDraft((prev) => {
      if (mode === "mtls_gateway") {
        return {
          ...prev,
          mode,
          target_source: "host_name",
          scheme: "https",
          port: prev.port || "9440",
          metrics_path_template: prev.metrics_path_template === "/metrics" ? "/{job}/metrics" : prev.metrics_path_template,
        };
      }
      if (mode === "static") {
        return { ...prev, mode, target_source: "explicit" };
      }
      return { ...prev, mode, target_source: "primary_ip", scheme: "http", metrics_path_template: "/metrics" };
    });
    setPreview(null);
    setError(null);
  };

  const handlePreview = async () => {
    if (validationError) {
      setError(validationError);
      return;
    }
    setError(null);
    try {
      const res = await previewAccessProfile({
        profile: toPayload(draft),
        sample_host: sampleHost,
        sample_ip: sampleIp,
        sample_job: sampleJob,
      });
      setPreview(res);
    } catch (err) {
      setError(err instanceof Error ? err.message : t("observability.workflow.saveFailed"));
    }
  };

  const handleSave = async () => {
    if (validationError) {
      setError(validationError);
      return;
    }
    setSaving(true);
    setError(null);
    try {
      const payload = toPayload(draft);
      if (editingId) {
        await updateAccessProfile(editingId, payload);
      } else {
        await createAccessProfile(payload);
      }
      await qc.invalidateQueries({ queryKey: QUERY_KEY });
      setEditingId(null);
      setDraft(EMPTY_DRAFT);
      setPreview(null);
    } catch (err) {
      setError(err instanceof Error ? err.message : t("observability.workflow.saveFailed"));
    } finally {
      setSaving(false);
    }
  };

  const handleDelete = async (id: string) => {
    setError(null);
    try {
      await deleteAccessProfile(id);
      await qc.invalidateQueries({ queryKey: QUERY_KEY });
      if (editingId === id) {
        setEditingId(null);
        setDraft(EMPTY_DRAFT);
      }
    } catch (err) {
      setError(err instanceof Error ? err.message : t("observability.workflow.saveFailed"));
    }
  };

  return (
    <div className="flex flex-col gap-6" data-testid="access-profiles-panel">
      <FormSection
        title="Exporter access profiles"
        description="Describe direct HTTP, mTLS gateway, or static scrape transport once and preview the resolved target URL and collector config."
        contentClassName="flex flex-col gap-3"
      >
        {(listQuery.data ?? []).length === 0 ? (
          <p className="text-sm text-muted-foreground">
            No access profiles defined yet. Existing assignments default to direct HTTP.
          </p>
        ) : (
          <ul className="grid gap-2 sm:grid-cols-2" data-testid="access-profiles-list">
            {(listQuery.data ?? []).map((item) => (
              <li
                key={item.id}
                className="flex items-start justify-between gap-2 rounded-md border border-border p-3 text-sm"
              >
                <div className="flex min-w-0 flex-col gap-1">
                  <div className="flex flex-wrap items-center gap-2">
                    <span className="font-medium">{item.name}</span>
                    <Badge variant={item.mode === "mtls_gateway" ? "default" : "secondary"}>
                      {item.mode}
                    </Badge>
                  </div>
                  <span className="font-mono text-xs text-muted-foreground">
                    {item.scheme}://[{item.target_source}]:{item.port ?? "default"}
                    {item.metrics_path_template}
                  </span>
                </div>
                {canWrite && (
                  <div className="flex items-center gap-1">
                    <Button
                      type="button"
                      size="sm"
                      variant="outline"
                      onClick={() => {
                        setEditingId(item.id);
                        setDraft(draftFromEntry(item));
                        setPreview(null);
                        setError(null);
                      }}
                    >
                      {t("edit")}
                    </Button>
                    <Button
                      type="button"
                      size="sm"
                      variant="ghost"
                      aria-label={`Delete ${item.name}`}
                      onClick={() => void handleDelete(item.id)}
                    >
                      <Trash2 className="size-4" aria-hidden="true" />
                    </Button>
                  </div>
                )}
              </li>
            ))}
          </ul>
        )}
      </FormSection>

      {canWrite && (
        <FormSection
          title={editingId ? "Edit access profile" : "New access profile"}
          contentClassName="flex flex-col gap-4"
        >
          <div className="grid gap-3 sm:grid-cols-2">
            <FormField label="Name" required>
              <Input
                aria-label="Access profile name"
                value={draft.name}
                onChange={(e) => setDraft((d) => ({ ...d, name: e.target.value }))}
                placeholder="mTLS Exporter Gateway"
              />
            </FormField>
            <FormField label="Slug" required>
              <Input
                aria-label="Access profile slug"
                value={draft.slug}
                onChange={(e) => setDraft((d) => ({ ...d, slug: e.target.value }))}
                placeholder="mtls-gateway"
              />
            </FormField>
            <FormField label="Transport mode" required>
              <select
                aria-label="Transport mode"
                value={draft.mode}
                onChange={(e) => handleModeChange(e.target.value as AccessProfileMode)}
                className="h-9 w-full rounded-md border border-input bg-background px-3 text-sm"
                data-testid="access-profile-mode"
              >
                <option value="direct_http">direct_http</option>
                <option value="mtls_gateway">mtls_gateway</option>
                <option value="static">static</option>
              </select>
            </FormField>
            <FormField label="Target source" required>
              <select
                aria-label="Target source"
                value={draft.target_source}
                onChange={(e) => setDraft((d) => ({ ...d, target_source: e.target.value }))}
                className="h-9 w-full rounded-md border border-input bg-background px-3 text-sm"
                data-testid="access-profile-target-source"
              >
                <option value="primary_ip">primary_ip</option>
                <option value="host_name">host_name</option>
                <option value="fqdn">fqdn</option>
                <option value="explicit">explicit</option>
              </select>
            </FormField>
            <FormField label="Scheme" required>
              <select
                aria-label="Scheme"
                value={draft.scheme}
                onChange={(e) => setDraft((d) => ({ ...d, scheme: e.target.value as "http" | "https" }))}
                className="h-9 w-full rounded-md border border-input bg-background px-3 text-sm"
              >
                <option value="http">http</option>
                <option value="https">https</option>
              </select>
            </FormField>
            <FormField label="Port">
              <Input
                aria-label="Port"
                type="number"
                value={draft.port}
                onChange={(e) => setDraft((d) => ({ ...d, port: e.target.value }))}
                placeholder="9440"
              />
            </FormField>
            <FormField label="Metrics path template" required>
              <Input
                aria-label="Metrics path template"
                value={draft.metrics_path_template}
                onChange={(e) => setDraft((d) => ({ ...d, metrics_path_template: e.target.value }))}
                placeholder="/{job}/metrics"
              />
            </FormField>
            {draft.scheme === "https" && (
              <FormField label="TLS CA file path">
                <Input
                  aria-label="TLS CA file path"
                  value={draft.tls_ca_file}
                  onChange={(e) => setDraft((d) => ({ ...d, tls_ca_file: e.target.value }))}
                  placeholder="/etc/prometheus/tls/ca.crt"
                />
              </FormField>
            )}
          </div>

          <div className="grid gap-3 rounded-md border border-border/70 bg-muted/20 p-3 sm:grid-cols-3">
            <FormField label="Sample host">
              <Input
                aria-label="Sample host"
                value={sampleHost}
                onChange={(e) => setSampleHost(e.target.value)}
              />
            </FormField>
            <FormField label="Sample IP">
              <Input
                aria-label="Sample IP"
                value={sampleIp}
                onChange={(e) => setSampleIp(e.target.value)}
              />
            </FormField>
            <FormField label="Sample job">
              <Input
                aria-label="Sample job"
                value={sampleJob}
                onChange={(e) => setSampleJob(e.target.value)}
              />
            </FormField>
          </div>

          {(validationError || error) && (
            <div
              role="alert"
              data-testid="access-profile-error"
              className="flex items-center gap-2 rounded-md border border-destructive/40 bg-destructive/10 px-3 py-2 text-sm text-destructive"
            >
              <AlertTriangle className="size-4 shrink-0" aria-hidden="true" />
              <span>{error ?? validationError}</span>
            </div>
          )}

          <div className="flex flex-wrap items-center gap-2">
            <Button
              type="button"
              variant="outline"
              onClick={() => void handlePreview()}
              disabled={!!validationError}
              data-testid="access-profile-preview-btn"
            >
              <Eye className="mr-1.5 size-4" aria-hidden="true" />
              Preview URL
            </Button>
            <Button
              type="button"
              onClick={() => void handleSave()}
              disabled={saving || !!validationError}
              data-testid="access-profile-save-btn"
            >
              <Plus className="mr-1.5 size-4" aria-hidden="true" />
              {editingId ? t("save") : t("create")}
            </Button>
          </div>

          {preview && (
            <div
              className="flex flex-col gap-2 rounded-md border border-border bg-muted/30 p-3 text-xs"
              data-testid="access-profile-preview-output"
            >
              <div className="flex items-center gap-2 font-medium text-foreground">
                <Shield className="size-4 text-primary" aria-hidden="true" />
                <span className="font-mono">{preview.resolved_url}</span>
              </div>
              <pre className="overflow-x-auto rounded border border-border bg-background p-2 font-mono text-xs">
                {preview.collector_scrape_config}
              </pre>
            </div>
          )}
        </FormSection>
      )}
    </div>
  );
}

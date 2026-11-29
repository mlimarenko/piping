import { useMemo, useState } from "react";
import { Link } from "react-router";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Network, Pencil, Plus, Trash2 } from "lucide-react";
import { usePermissions } from "@/shared/auth/permissionsContext";
import { Badge } from "@/shared/ui-primitives/badge";
import { Button } from "@/shared/ui-primitives/button";
import { Input } from "@/shared/ui-primitives/input";
import type { InventoryEntityKey, Resource } from "@/shared/api/types";
import { inventoryResourceDetailHref } from "@/features/inventory/resourceLinks";
import {
  bgpSessionPayloadFromDraft,
  bgpSessionQueryForResource,
  createBgpSession,
  deleteBgpSession,
  draftFromBgpSession,
  emptyBgpSessionDraft,
  entitySupportsBgpSessions,
  listBgpSessions,
  switchBgpSessionMode,
  updateBgpSession,
  validateBgpSessionDraft,
  type BgpAddressFamily,
  type BgpSessionDraft,
  type BgpSessionEntry,
  type BgpSessionMode,
  type BgpSessionStatus,
} from "../../bgpSessions";

interface BgpSessionsSectionProps {
  entity: InventoryEntityKey;
  resource: Resource;
}

function ResourceLink({
  entity,
  id,
  label,
}: Readonly<{ entity: InventoryEntityKey; id: string; label: string }>) {
  const href = inventoryResourceDetailHref(entity, id);
  if (!href) {
    return <span className="font-mono text-xs">{label}</span>;
  }
  return (
    <Link
      to={href}
      className="font-mono text-xs text-primary underline-offset-2 hover:underline"
    >
      {label}
    </Link>
  );
}

function shortId(id: string): string {
  return id.length > 8 ? `${id.slice(0, 8)}...` : id;
}

export default function BgpSessionsSection({
  entity,
  resource,
}: Readonly<BgpSessionsSectionProps>) {
  const { can } = usePermissions();
  const queryClient = useQueryClient();
  const supported = entitySupportsBgpSessions(entity);
  const canEdit = can("UPDATE", "INVENTORY");

  const [modeFilter, setModeFilter] = useState<"all" | BgpSessionMode>("all");
  const [editingId, setEditingId] = useState<string | null>(null);
  const [draft, setDraft] = useState<BgpSessionDraft>(() =>
    emptyBgpSessionDraft(entity, resource.id),
  );
  const [validationError, setValidationError] = useState<string | null>(null);

  const queryParams = useMemo(
    () => ({
      ...bgpSessionQueryForResource(entity, resource.id),
      ...(modeFilter === "all" ? {} : { mode: modeFilter }),
    }),
    [entity, resource.id, modeFilter],
  );

  const queryKey = ["inventory-bgp-sessions", entity, resource.id, modeFilter];

  const sessionsQuery = useQuery({
    queryKey,
    queryFn: () => listBgpSessions(queryParams),
    enabled: supported,
  });

  const invalidate = () =>
    queryClient.invalidateQueries({
      queryKey: ["inventory-bgp-sessions", entity, resource.id],
    });

  const saveMutation = useMutation({
    mutationFn: async () => {
      const payload = bgpSessionPayloadFromDraft(draft);
      if (editingId && editingId !== "new") {
        return updateBgpSession(editingId, payload);
      }
      return createBgpSession(payload);
    },
    onSuccess: async () => {
      setEditingId(null);
      setValidationError(null);
      await invalidate();
    },
  });

  const deleteMutation = useMutation({
    mutationFn: (id: string) => deleteBgpSession(id),
    onSuccess: async () => {
      await invalidate();
    },
  });

  if (!supported) return null;

  const openCreate = () => {
    setDraft(emptyBgpSessionDraft(entity, resource.id));
    setValidationError(null);
    setEditingId("new");
  };

  const openEdit = (entry: BgpSessionEntry) => {
    setDraft(draftFromBgpSession(entry));
    setValidationError(null);
    setEditingId(entry.id);
  };

  const handleSubmit = (event: React.FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    const err = validateBgpSessionDraft(draft);
    if (err) {
      setValidationError(err);
      return;
    }
    setValidationError(null);
    saveMutation.mutate();
  };

  const items = sessionsQuery.data ?? [];

  return (
    <section
      className="flex flex-col gap-3 rounded-lg border border-border bg-card p-4"
      aria-label="BGP Sessions"
    >
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex items-center gap-2">
          <Network className="size-4 text-muted-foreground" aria-hidden="true" />
          <h2 className="text-base font-semibold">BGP Sessions</h2>
          <Badge variant="secondary">{items.length}</Badge>
        </div>
        <div className="flex flex-wrap items-center gap-2">
          <label className="flex items-center gap-1.5 text-xs text-muted-foreground">
            <span>Mode</span>
            <select
              aria-label="Filter BGP sessions by mode"
              className="h-8 rounded-md border border-input bg-background px-2 text-xs text-foreground"
              value={modeFilter}
              onChange={(event) =>
                setModeFilter(event.target.value as "all" | BgpSessionMode)
              }
            >
              <option value="all">All modes</option>
              <option value="static">Static peer</option>
              <option value="listen_prefix">Listen prefix</option>
            </select>
          </label>
          {canEdit && editingId === null && (
            <Button type="button" size="sm" variant="outline" onClick={openCreate}>
              <Plus className="size-3.5" />
              Add BGP session
            </Button>
          )}
        </div>
      </div>

      {editingId !== null && (
        <form
          onSubmit={handleSubmit}
          className="flex flex-col gap-3 rounded-md border border-border bg-muted/30 p-3"
          aria-label="BGP session editor"
        >
          <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
            <label className="flex flex-col gap-1 text-xs font-medium">
              <span>Name</span>
              <Input
                value={draft.name}
                onChange={(event) =>
                  setDraft((prev) => ({ ...prev, name: event.target.value }))
                }
                placeholder="e.g. core-edge-v4"
                required
              />
            </label>
            <label className="flex flex-col gap-1 text-xs font-medium">
              <span>Mode</span>
              <select
                aria-label="BGP session mode"
                className="h-9 rounded-md border border-input bg-background px-2.5 text-sm text-foreground"
                value={draft.mode}
                onChange={(event) =>
                  setDraft((prev) =>
                    switchBgpSessionMode(
                      prev,
                      event.target.value as BgpSessionMode,
                    ),
                  )
                }
              >
                <option value="static">Static peer (remote IP)</option>
                <option value="listen_prefix">
                  Listen prefix (remote prefix)
                </option>
              </select>
            </label>
            <label className="flex flex-col gap-1 text-xs font-medium">
              <span>Status</span>
              <select
                aria-label="BGP session status"
                className="h-9 rounded-md border border-input bg-background px-2.5 text-sm text-foreground"
                value={draft.status}
                onChange={(event) =>
                  setDraft((prev) => ({
                    ...prev,
                    status: event.target.value as BgpSessionStatus,
                  }))
                }
              >
                <option value="active">Active</option>
                <option value="draft">Draft</option>
                <option value="disabled">Disabled</option>
              </select>
            </label>
            <label className="flex flex-col gap-1 text-xs font-medium">
              <span>Address family</span>
              <select
                aria-label="BGP address family"
                className="h-9 rounded-md border border-input bg-background px-2.5 text-sm text-foreground"
                value={draft.address_family}
                onChange={(event) =>
                  setDraft((prev) => ({
                    ...prev,
                    address_family: event.target.value as BgpAddressFamily,
                  }))
                }
              >
                <option value="ipv4_unicast">IPv4 unicast</option>
                <option value="ipv6_unicast">IPv6 unicast</option>
              </select>
            </label>
            <label className="flex flex-col gap-1 text-xs font-medium">
              <span>Local Device ID</span>
              <Input
                value={draft.local_device_id}
                onChange={(event) =>
                  setDraft((prev) => ({
                    ...prev,
                    local_device_id: event.target.value,
                    local_vm_id: event.target.value.trim()
                      ? ""
                      : prev.local_vm_id,
                  }))
                }
                placeholder="UUID (exclusive with VM)"
              />
            </label>
            <label className="flex flex-col gap-1 text-xs font-medium">
              <span>Local Virtual Machine ID</span>
              <Input
                value={draft.local_vm_id}
                onChange={(event) =>
                  setDraft((prev) => ({
                    ...prev,
                    local_vm_id: event.target.value,
                    local_device_id: event.target.value.trim()
                      ? ""
                      : prev.local_device_id,
                  }))
                }
                placeholder="UUID (exclusive with Device)"
              />
            </label>
            <label className="flex flex-col gap-1 text-xs font-medium">
              <span>Local ASN ID</span>
              <Input
                value={draft.local_asn_id}
                onChange={(event) =>
                  setDraft((prev) => ({
                    ...prev,
                    local_asn_id: event.target.value,
                  }))
                }
                placeholder="Local ASN UUID"
                required
              />
            </label>
            <label className="flex flex-col gap-1 text-xs font-medium">
              <span>Remote ASN ID</span>
              <Input
                value={draft.remote_asn_id}
                onChange={(event) =>
                  setDraft((prev) => ({
                    ...prev,
                    remote_asn_id: event.target.value,
                  }))
                }
                placeholder="Remote ASN UUID"
                required
              />
            </label>
            <label className="flex flex-col gap-1 text-xs font-medium">
              <span>Local IP Address ID</span>
              <Input
                value={draft.local_ip_id}
                onChange={(event) =>
                  setDraft((prev) => ({
                    ...prev,
                    local_ip_id: event.target.value,
                  }))
                }
                placeholder="Local IP UUID"
                required
              />
            </label>
            {draft.mode === "static" ? (
              <label className="flex flex-col gap-1 text-xs font-medium">
                <span>Remote IP Address ID</span>
                <Input
                  value={draft.remote_ip_id}
                  onChange={(event) =>
                    setDraft((prev) => ({
                      ...prev,
                      remote_ip_id: event.target.value,
                      remote_prefix_id: "",
                    }))
                  }
                  placeholder="Remote IP UUID"
                  required
                />
              </label>
            ) : (
              <label className="flex flex-col gap-1 text-xs font-medium">
                <span>Remote Prefix ID</span>
                <Input
                  value={draft.remote_prefix_id}
                  onChange={(event) =>
                    setDraft((prev) => ({
                      ...prev,
                      remote_prefix_id: event.target.value,
                      remote_ip_id: "",
                    }))
                  }
                  placeholder="Remote Prefix UUID"
                  required
                />
              </label>
            )}
            <label className="flex flex-col gap-1 text-xs font-medium sm:col-span-2">
              <span>Description</span>
              <Input
                value={draft.description}
                onChange={(event) =>
                  setDraft((prev) => ({
                    ...prev,
                    description: event.target.value,
                  }))
                }
                placeholder="Optional peering description"
              />
            </label>
          </div>

          {(validationError || saveMutation.isError) && (
            <div
              role="alert"
              className="rounded-md border border-destructive/40 bg-destructive/10 px-3 py-2 text-xs text-destructive"
            >
              {validationError ??
                (saveMutation.error instanceof Error
                  ? saveMutation.error.message
                  : "Failed to save BGP session.")}
            </div>
          )}

          <div className="flex flex-wrap justify-end gap-2">
            <Button
              type="button"
              size="sm"
              variant="ghost"
              onClick={() => {
                setEditingId(null);
                setValidationError(null);
              }}
            >
              Cancel
            </Button>
            <Button type="submit" size="sm" disabled={saveMutation.isPending}>
              {editingId === "new" ? "Create session" : "Save changes"}
            </Button>
          </div>
        </form>
      )}

      {sessionsQuery.isPending && (
        <p className="text-xs text-muted-foreground">Loading BGP sessions...</p>
      )}
      {sessionsQuery.isError && (
        <div
          role="alert"
          className="rounded-md border border-destructive/40 bg-destructive/10 px-3 py-2 text-xs text-destructive"
        >
          Failed to load BGP sessions.
        </div>
      )}
      {!sessionsQuery.isPending &&
        !sessionsQuery.isError &&
        items.length === 0 && (
          <p className="text-xs text-muted-foreground">
            No BGP sessions linked to this resource.
          </p>
        )}

      {items.length > 0 && (
        <ul className="flex flex-col gap-2">
          {items.map((entry) => (
            <li
              key={entry.id}
              className="flex flex-col gap-2 rounded-md border border-border bg-background p-3 sm:flex-row sm:items-center sm:justify-between"
            >
              <div className="flex min-w-0 flex-col gap-1">
                <div className="flex flex-wrap items-center gap-1.5">
                  <span className="font-medium text-sm">{entry.name}</span>
                  <Badge variant="outline">
                    {entry.mode === "listen_prefix"
                      ? "Listen prefix"
                      : "Static"}
                  </Badge>
                  <Badge variant="secondary">{entry.status}</Badge>
                  <Badge variant="outline">{entry.address_family}</Badge>
                </div>
                <div className="flex flex-wrap items-center gap-x-3 gap-y-1 text-xs text-muted-foreground">
                  {entry.local_device_id && (
                    <span>
                      Device:{" "}
                      <ResourceLink
                        entity="Devices"
                        id={entry.local_device_id}
                        label={shortId(entry.local_device_id)}
                      />
                    </span>
                  )}
                  {entry.local_vm_id && (
                    <span>
                      VM:{" "}
                      <ResourceLink
                        entity="Virtual Machines"
                        id={entry.local_vm_id}
                        label={shortId(entry.local_vm_id)}
                      />
                    </span>
                  )}
                  <span>
                    Local ASN:{" "}
                    <ResourceLink
                      entity="ASNs"
                      id={entry.local_asn_id}
                      label={shortId(entry.local_asn_id)}
                    />
                  </span>
                  <span>
                    Remote ASN:{" "}
                    <ResourceLink
                      entity="ASNs"
                      id={entry.remote_asn_id}
                      label={shortId(entry.remote_asn_id)}
                    />
                  </span>
                  <span>
                    Local IP:{" "}
                    <ResourceLink
                      entity="IP Addresses"
                      id={entry.local_ip_id}
                      label={shortId(entry.local_ip_id)}
                    />
                  </span>
                  {entry.mode === "static" && entry.remote_ip_id && (
                    <span>
                      Remote IP:{" "}
                      <ResourceLink
                        entity="IP Addresses"
                        id={entry.remote_ip_id}
                        label={shortId(entry.remote_ip_id)}
                      />
                    </span>
                  )}
                  {entry.mode === "listen_prefix" && entry.remote_prefix_id && (
                    <span>
                      Remote Prefix:{" "}
                      <ResourceLink
                        entity="Prefixes"
                        id={entry.remote_prefix_id}
                        label={shortId(entry.remote_prefix_id)}
                      />
                    </span>
                  )}
                </div>
                {entry.description && (
                  <p className="text-xs text-muted-foreground">
                    {entry.description}
                  </p>
                )}
              </div>
              {canEdit && (
                <div className="flex items-center gap-1.5">
                  <Button
                    type="button"
                    size="sm"
                    variant="ghost"
                    aria-label={`Edit ${entry.name}`}
                    onClick={() => openEdit(entry)}
                  >
                    <Pencil className="size-3.5" />
                  </Button>
                  <Button
                    type="button"
                    size="sm"
                    variant="ghost"
                    aria-label={`Delete ${entry.name}`}
                    disabled={deleteMutation.isPending}
                    onClick={() => deleteMutation.mutate(entry.id)}
                  >
                    <Trash2 className="size-3.5" />
                  </Button>
                </div>
              )}
            </li>
          ))}
        </ul>
      )}
    </section>
  );
}

import { useMemo, useState, type FormEvent } from "react";
import { Link, useLocation } from "react-router";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { AlertCircle, ArrowUpDown, Loader2, ZoomIn, ZoomOut } from "lucide-react";
import { usePermissions } from "@/shared/auth/permissionsContext";
import type { Resource } from "@/shared/api/types";
import FormSection from "@/shared/ui-shared/FormSection";
import StatusChip from "@/shared/ui-shared/StatusChip";
import { Badge } from "@/shared/ui-primitives/badge";
import { Button } from "@/shared/ui-primitives/button";
import { cn } from "@/shared/lib/utils";
import {
  getResource,
  listRackDevices,
  listResources,
  updateResource,
} from "@/features/inventory/api";
import { inventoryResourceDetailHref } from "@/features/inventory/resourceLinks";
import {
  buildRackElevation,
  validateRackPlacementDraft,
  type RackElevationDeviceInput,
  type RackFace,
  type RackUnitSlot,
} from "@/features/inventory/rackElevation";

interface RackElevationSectionProps {
  resource: Resource;
  raw: Record<string, unknown>;
}

const ZOOM_LEVELS = [24, 32, 44] as const;

function parseRackNumber(value: unknown, fallback: number): number {
  if (typeof value === "number" && Number.isFinite(value)) return value;
  if (typeof value === "string" && value.trim() !== "") {
    const num = Number(value);
    if (Number.isFinite(num)) return num;
  }
  return fallback;
}

function parseRackBool(value: unknown): boolean {
  return value === true || value === "true";
}

function FaceColumn({
  face,
  title,
  slots,
  rowHeightPx,
  returnTo,
  canEdit,
  onSelectDevice,
}: {
  face: RackFace;
  title: string;
  slots: RackUnitSlot[];
  rowHeightPx: number;
  returnTo: string;
  canEdit: boolean;
  onSelectDevice: (deviceId: string) => void;
}) {
  const { t } = useTranslation();

  return (
    <div className="min-w-0 flex flex-col gap-1.5" data-testid={`rack-elevation-face-${face}`}>
      <h3 className="text-xs font-semibold uppercase tracking-wide text-muted-foreground">
        {title}
      </h3>
      <div className="overflow-x-auto rounded-md border border-border bg-background">
        <div
          role="list"
          aria-label={title}
          className="flex min-w-[240px] flex-col divide-y divide-border/60"
        >
          {slots.map((slot) => {
            if (slot.kind === "device" && !slot.isStart) return null;
            if (slot.kind === "blocked_opposite" && !slot.isStart) return null;

            const span =
              slot.kind === "device" || slot.kind === "blocked_opposite" ? slot.span : 1;
            const unitRangeLabel =
              slot.kind === "device" || slot.kind === "blocked_opposite"
                ? slot.device.spanUnits > 1
                  ? `U${slot.device.position}–U${slot.device.endUnit}`
                  : `U${slot.device.position}`
                : `U${slot.unit}`;

            return (
              <div
                key={`${face}-${slot.unit}`}
                role="listitem"
                className="flex items-stretch"
                style={{ minHeight: `${span * rowHeightPx}px` }}
              >
                <span className="flex w-14 shrink-0 items-center justify-center border-r border-border/60 bg-muted/40 px-1.5 font-mono text-xs tabular-nums text-muted-foreground">
                  {unitRangeLabel}
                </span>
                <div className="flex min-w-0 flex-1 items-center px-2.5 py-1 text-xs">
                  {slot.kind === "free" && (
                    <span className="text-muted-foreground/60">
                      {t("inventory.rackElevation.freeUnit")}
                    </span>
                  )}
                  {slot.kind === "device" && (
                    <div className="flex min-w-0 flex-1 flex-wrap items-center justify-between gap-2 rounded bg-primary/10 px-2 py-1">
                      <Link
                        className="truncate font-medium text-primary underline underline-offset-2 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                        to={inventoryResourceDetailHref("Devices", slot.device.id, returnTo)!}
                      >
                        {slot.device.name}
                      </Link>
                      <div className="flex shrink-0 items-center gap-2">
                        <span className="font-mono text-xs text-muted-foreground">
                          {slot.device.uHeight}U
                          {slot.device.isFullDepth ? "" : ` · ${t("inventory.rackElevation.depthHalf")}`}
                        </span>
                        {canEdit && (
                          <button
                            type="button"
                            aria-label={t("inventory.rackElevation.moveDeviceLabel", {
                              name: slot.device.name,
                            })}
                            onClick={() => onSelectDevice(slot.device.id)}
                            className="inline-flex items-center gap-1 rounded border border-border bg-background px-1.5 py-0.5 text-[11px] font-medium text-foreground hover:bg-accent focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                          >
                            <ArrowUpDown className="h-3 w-3" />
                            {t("inventory.rackElevation.moveAction")}
                          </button>
                        )}
                      </div>
                    </div>
                  )}
                  {slot.kind === "blocked_opposite" && (
                    <div className="flex min-w-0 flex-1 flex-wrap items-center justify-between gap-2 rounded border border-dashed border-border bg-muted/40 px-2 py-1 text-muted-foreground">
                      <Link
                        className="truncate underline underline-offset-2 hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                        to={inventoryResourceDetailHref("Devices", slot.device.id, returnTo)!}
                      >
                        {slot.device.name}
                      </Link>
                      <span className="shrink-0 text-xs">
                        {t("inventory.rackElevation.fullDepthBlocked")}
                      </span>
                    </div>
                  )}
                  {slot.kind === "conflict" && (
                    <div className="flex min-w-0 flex-1 flex-wrap items-center gap-2 rounded border border-status-negative/40 bg-status-negative/10 px-2 py-1 text-status-negative">
                      <AlertCircle className="h-3.5 w-3.5 shrink-0" />
                      {slot.devices.map((dev) => (
                        <Link
                          key={dev.id}
                          className="truncate font-medium underline underline-offset-2"
                          to={inventoryResourceDetailHref("Devices", dev.id, returnTo)!}
                        >
                          {dev.name}
                        </Link>
                      ))}
                    </div>
                  )}
                </div>
              </div>
            );
          })}
        </div>
      </div>
    </div>
  );
}

export default function RackElevationSection({ resource, raw }: RackElevationSectionProps) {
  const { t } = useTranslation();
  const { can } = usePermissions();
  const location = useLocation();
  const queryClient = useQueryClient();
  const [viewMode, setViewMode] = useState<"elevation" | "list">("elevation");
  const [mobileFace, setMobileFace] = useState<RackFace>("front");
  const [zoomIndex, setZoomIndex] = useState(1);
  const [editingDeviceId, setEditingDeviceId] = useState<string | null>(null);
  const [draftPosition, setDraftPosition] = useState<string>("");
  const [draftUnpositioned, setDraftUnpositioned] = useState(false);
  const [draftFace, setDraftFace] = useState<RackFace>("front");
  const [saveError, setSaveError] = useState<string | null>(null);

  const canRead = can("READ", "INVENTORY");
  const canEdit = can("UPDATE", "INVENTORY");
  const returnTo = `${location.pathname}${location.search}${location.hash}`;

  const uHeight = parseRackNumber(raw.u_height ?? resource.uHeight, 0);
  const startingUnit = parseRackNumber(raw.starting_unit ?? resource.startingUnit, 1);
  const descUnits = parseRackBool(raw.desc_units ?? resource.descUnits);

  const devicesQuery = useQuery({
    queryKey: ["inventory", "rack-elevation", "devices", resource.id],
    queryFn: ({ signal }) => listRackDevices(resource.id, signal),
    enabled: canRead,
  });

  const deviceTypesQuery = useQuery({
    queryKey: ["inventory", "rack-elevation", "device-types"],
    queryFn: () => listResources("Device Types", { limit: 1000, offset: 0 }),
    enabled: canRead,
  });

  const deviceInputs = useMemo<RackElevationDeviceInput[]>(() => {
    const typeMap = new Map<string, Resource>();
    for (const dt of deviceTypesQuery.data?.items ?? []) {
      typeMap.set(dt.id, dt);
    }
    return (devicesQuery.data ?? []).map((dev) => {
      const dt = dev.deviceTypeId ? typeMap.get(dev.deviceTypeId) : undefined;
      return {
        id: dev.id,
        name: dev.name,
        position: dev.position ?? null,
        face: dev.face ?? null,
        uHeight: dt?.uHeight ?? dev.uHeight ?? 1,
        isFullDepth: dt?.isFullDepth ?? true,
        deviceTypeName: dev.deviceType ?? dt?.name ?? null,
        roleName: dev.role ?? null,
        status: dev.status ?? null,
      };
    });
  }, [devicesQuery.data, deviceTypesQuery.data]);

  const elevation = useMemo(
    () => buildRackElevation({ uHeight, startingUnit, descUnits }, deviceInputs),
    [uHeight, startingUnit, descUnits, deviceInputs],
  );

  const editingDevice = useMemo(
    () => (editingDeviceId ? deviceInputs.find((d) => d.id === editingDeviceId) ?? null : null),
    [editingDeviceId, deviceInputs],
  );

  const parsedDraftPosition = useMemo<number | null>(() => {
    if (draftUnpositioned) return null;
    if (draftPosition.trim() === "") return Number.NaN;
    return Number(draftPosition);
  }, [draftPosition, draftUnpositioned]);

  const draftValidation = useMemo(() => {
    if (!editingDevice) return null;
    return validateRackPlacementDraft(
      { uHeight, startingUnit, descUnits },
      deviceInputs,
      {
        deviceId: editingDevice.id,
        position: parsedDraftPosition,
        face: draftUnpositioned ? null : draftFace,
      },
    );
  }, [
    editingDevice,
    uHeight,
    startingUnit,
    descUnits,
    deviceInputs,
    parsedDraftPosition,
    draftUnpositioned,
    draftFace,
  ]);

  const placementMutation = useMutation({
    mutationFn: async (args: { deviceId: string; position: number | null; face: RackFace | null }) => {
      const current = await getResource("Devices", args.deviceId);
      return updateResource("Devices", args.deviceId, {
        ...current,
        rackId: resource.id,
        position: args.position === null ? undefined : String(args.position),
        face: args.position === null ? undefined : (args.face ?? undefined),
      });
    },
    onSuccess: async (_saved, args) => {
      setSaveError(null);
      setEditingDeviceId(null);
      await Promise.all([
        queryClient.invalidateQueries({
          queryKey: ["inventory", "rack-elevation", "devices", resource.id],
        }),
        queryClient.invalidateQueries({
          queryKey: ["inventory", "resource-detail", "Devices", args.deviceId],
        }),
      ]);
    },
    onError: (err) => {
      const msg = err instanceof Error && err.message.trim() ? err.message : null;
      setSaveError(msg ?? t("inventory.rackElevation.placementSaveError"));
    },
  });

  const openPlacementEditor = (deviceId: string) => {
    const dev = deviceInputs.find((d) => d.id === deviceId);
    if (!dev) return;
    setEditingDeviceId(deviceId);
    setSaveError(null);
    const hasPos = dev.position !== null && dev.position !== undefined && dev.position !== "";
    setDraftUnpositioned(!hasPos);
    setDraftPosition(hasPos ? String(dev.position) : String(startingUnit));
    setDraftFace(dev.face === "rear" ? "rear" : "front");
  };

  const handleSavePlacement = (event: FormEvent) => {
    event.preventDefault();
    if (!editingDevice || !draftValidation || !draftValidation.ok) return;
    setSaveError(null);
    placementMutation.mutate({
      deviceId: editingDevice.id,
      position: draftValidation.unpositioned ? null : draftValidation.startUnit,
      face: draftValidation.unpositioned ? null : draftValidation.face,
    });
  };

  if (!canRead) return null;

  const isLoading = devicesQuery.isPending || deviceTypesQuery.isPending;
  const isError = devicesQuery.isError || deviceTypesQuery.isError;
  const rowHeightPx = ZOOM_LEVELS[zoomIndex]!;

  return (
    <FormSection
      title={t("inventory.rackElevation.section")}
      description={t("inventory.rackElevation.description")}
      action={
        <div className="flex flex-wrap items-center gap-2">
          <div
            role="group"
            aria-label={t("inventory.rackElevation.viewModeLabel")}
            className="inline-flex shrink-0 overflow-hidden rounded-md border border-border"
          >
            {(["elevation", "list"] as const).map((mode) => (
              <button
                key={mode}
                type="button"
                aria-pressed={viewMode === mode}
                onClick={() => setViewMode(mode)}
                className={cn(
                  "min-h-8 px-2.5 text-xs font-medium transition-colors",
                  "focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                  viewMode === mode
                    ? "bg-primary/15 text-primary"
                    : "text-muted-foreground hover:bg-accent/20 hover:text-foreground",
                )}
              >
                {mode === "elevation"
                  ? t("inventory.rackElevation.viewElevation")
                  : t("inventory.rackElevation.viewList")}
              </button>
            ))}
          </div>

          {viewMode === "elevation" && (
            <div className="inline-flex items-center gap-1">
              <Button
                type="button"
                variant="outline"
                size="icon-sm"
                aria-label={t("inventory.rackElevation.zoomOut")}
                disabled={zoomIndex === 0}
                onClick={() => setZoomIndex((i) => Math.max(0, i - 1))}
              >
                <ZoomOut className="h-3.5 w-3.5" />
              </Button>
              <Button
                type="button"
                variant="outline"
                size="icon-sm"
                aria-label={t("inventory.rackElevation.zoomIn")}
                disabled={zoomIndex === ZOOM_LEVELS.length - 1}
                onClick={() => setZoomIndex((i) => Math.min(ZOOM_LEVELS.length - 1, i + 1))}
              >
                <ZoomIn className="h-3.5 w-3.5" />
              </Button>
            </div>
          )}
        </div>
      }
      contentClassName="flex flex-col gap-3"
    >
      {isLoading ? (
        <div className="flex items-center gap-2 py-2 text-xs text-muted-foreground" role="status">
          <Loader2 className="h-3.5 w-3.5 animate-spin" />
          <span>{t("loading")}</span>
        </div>
      ) : isError ? (
        <div
          role="alert"
          className="flex flex-wrap items-center justify-between gap-2 rounded-md border border-status-negative/40 bg-status-negative/5 px-3 py-2 text-xs text-status-negative"
        >
          <span className="inline-flex items-center gap-1.5">
            <AlertCircle className="h-3.5 w-3.5 shrink-0" />
            {t("inventory.rackElevation.loadError")}
          </span>
          <Button
            type="button"
            size="sm"
            variant="outline"
            onClick={() => {
              if (devicesQuery.isError) void devicesQuery.refetch();
              if (deviceTypesQuery.isError) void deviceTypesQuery.refetch();
            }}
          >
            {t("retry")}
          </Button>
        </div>
      ) : !elevation.validHeight ? (
        <p className="text-xs text-muted-foreground">{t("inventory.rackElevation.invalidHeight")}</p>
      ) : (
        <>
          <div className="flex flex-wrap items-center gap-2 text-xs">
            <Badge variant="outline" className="h-6 font-mono tabular-nums">
              {t("inventory.rackElevation.summaryOccupied", {
                occupied: elevation.occupiedUnitCount,
                total: elevation.uHeight,
              })}
            </Badge>
            <Badge variant="outline" className="h-6 font-mono tabular-nums text-muted-foreground">
              {t("inventory.rackElevation.summaryFree", { free: elevation.freeUnitCount })}
            </Badge>
            {elevation.invalidPlacements.length > 0 && (
              <StatusChip
                status="negative"
                label={t("inventory.rackElevation.summaryInvalid", {
                  count: elevation.invalidPlacements.length,
                })}
              />
            )}
          </div>

          {viewMode === "elevation" ? (
            <div className="flex flex-col gap-3">
              {/* Mobile face switcher */}
              <div
                role="group"
                aria-label={t("inventory.rackElevation.faceSelectorLabel")}
                className="inline-flex w-fit overflow-hidden rounded-md border border-border lg:hidden"
              >
                {(["front", "rear"] as const).map((face) => (
                  <button
                    key={face}
                    type="button"
                    aria-pressed={mobileFace === face}
                    onClick={() => setMobileFace(face)}
                    className={cn(
                      "min-h-8 px-3 text-xs font-medium transition-colors",
                      mobileFace === face
                        ? "bg-primary/15 text-primary"
                        : "text-muted-foreground hover:bg-accent/20 hover:text-foreground",
                    )}
                  >
                    {face === "front"
                      ? t("inventory.rackElevation.faceFront")
                      : t("inventory.rackElevation.faceRear")}
                  </button>
                ))}
              </div>

              <div className="grid grid-cols-1 gap-4 lg:grid-cols-2">
                <div className={cn(mobileFace !== "front" && "hidden lg:block")}>
                  <FaceColumn
                    face="front"
                    title={t("inventory.rackElevation.faceFront")}
                    slots={elevation.frontSlots}
                    rowHeightPx={rowHeightPx}
                    returnTo={returnTo}
                    canEdit={canEdit}
                    onSelectDevice={openPlacementEditor}
                  />
                </div>
                <div className={cn(mobileFace !== "rear" && "hidden lg:block")}>
                  <FaceColumn
                    face="rear"
                    title={t("inventory.rackElevation.faceRear")}
                    slots={elevation.rearSlots}
                    rowHeightPx={rowHeightPx}
                    returnTo={returnTo}
                    canEdit={canEdit}
                    onSelectDevice={openPlacementEditor}
                  />
                </div>
              </div>
            </div>
          ) : (
            <div className="overflow-x-auto rounded-md border border-border bg-background">
              {elevation.placedDevices.length === 0 &&
              elevation.zeroUDevices.length === 0 &&
              elevation.invalidPlacements.length === 0 ? (
                <p className="p-4 text-xs text-muted-foreground">
                  {t("inventory.rackElevation.emptyRack")}
                </p>
              ) : (
                <table className="w-full text-left text-xs" data-testid="rack-elevation-list">
                  <thead className="border-b border-border bg-muted/40 text-muted-foreground">
                    <tr>
                      <th className="px-3 py-2 font-medium">{t("inventory.rackElevation.columns.device")}</th>
                      <th className="px-3 py-2 font-medium">{t("inventory.rackElevation.columns.position")}</th>
                      <th className="px-3 py-2 font-medium">{t("inventory.rackElevation.columns.face")}</th>
                      <th className="px-3 py-2 font-medium">{t("inventory.rackElevation.columns.height")}</th>
                      <th className="px-3 py-2 font-medium">{t("inventory.rackElevation.columns.depth")}</th>
                      <th className="px-3 py-2 font-medium">{t("inventory.rackElevation.columns.status")}</th>
                    </tr>
                  </thead>
                  <tbody className="divide-y divide-border/60">
                    {elevation.placedDevices.map((dev) => (
                      <tr key={dev.id}>
                        <td className="px-3 py-2">
                          <Link
                            className="font-medium text-primary underline underline-offset-2"
                            to={inventoryResourceDetailHref("Devices", dev.id, returnTo)!}
                          >
                            {dev.name}
                          </Link>
                        </td>
                        <td className="px-3 py-2 font-mono tabular-nums">
                          {dev.spanUnits > 1 ? `U${dev.position}–U${dev.endUnit}` : `U${dev.position}`}
                        </td>
                        <td className="px-3 py-2">
                          {dev.face === "front"
                            ? t("inventory.rackElevation.faceFront")
                            : t("inventory.rackElevation.faceRear")}
                        </td>
                        <td className="px-3 py-2 font-mono tabular-nums">{dev.uHeight}U</td>
                        <td className="px-3 py-2">
                          {dev.isFullDepth
                            ? t("inventory.rackElevation.depthFull")
                            : t("inventory.rackElevation.depthHalf")}
                        </td>
                        <td className="px-3 py-2">
                          <StatusChip
                            status={dev.conflict ? "negative" : "positive"}
                            label={
                              dev.conflict
                                ? t("inventory.rackElevation.placementInvalid")
                                : t("inventory.rackElevation.placementValid")
                            }
                          />
                        </td>
                      </tr>
                    ))}
                    {elevation.zeroUDevices.map((dev) => (
                      <tr key={dev.id}>
                        <td className="px-3 py-2">
                          <Link
                            className="font-medium text-primary underline underline-offset-2"
                            to={inventoryResourceDetailHref("Devices", dev.id, returnTo)!}
                          >
                            {dev.name}
                          </Link>
                        </td>
                        <td className="px-3 py-2 text-muted-foreground">—</td>
                        <td className="px-3 py-2 text-muted-foreground">
                          {dev.face === "front"
                            ? t("inventory.rackElevation.faceFront")
                            : dev.face === "rear"
                              ? t("inventory.rackElevation.faceRear")
                              : "—"}
                        </td>
                        <td className="px-3 py-2 font-mono tabular-nums">{dev.uHeight}U</td>
                        <td className="px-3 py-2 text-muted-foreground">—</td>
                        <td className="px-3 py-2">
                          <StatusChip status="neutral" label={t("inventory.rackElevation.placementZeroU")} />
                        </td>
                      </tr>
                    ))}
                    {elevation.invalidPlacements
                      .filter((inv) => inv.reason !== "overlap")
                      .map((inv) => (
                        <tr key={`${inv.id}-${inv.reason}`}>
                          <td className="px-3 py-2">
                            <Link
                              className="font-medium text-primary underline underline-offset-2"
                              to={inventoryResourceDetailHref("Devices", inv.id, returnTo)!}
                            >
                              {inv.name}
                            </Link>
                          </td>
                          <td className="px-3 py-2 font-mono tabular-nums">
                            {inv.position != null ? `U${inv.position}` : "—"}
                          </td>
                          <td className="px-3 py-2 text-muted-foreground">{inv.face ?? "—"}</td>
                          <td className="px-3 py-2 font-mono tabular-nums">{inv.uHeight}U</td>
                          <td className="px-3 py-2 text-muted-foreground">—</td>
                          <td className="px-3 py-2">
                            <StatusChip
                              status="negative"
                              label={t(`inventory.rackElevation.reasons.${inv.reason}`)}
                            />
                          </td>
                        </tr>
                      ))}
                  </tbody>
                </table>
              )}
            </div>
          )}

          {canEdit && editingDevice && draftValidation && (
            <form
              onSubmit={handleSavePlacement}
              aria-label={t("inventory.rackElevation.placementFormTitle")}
              data-testid="rack-placement-form"
              className="flex flex-col gap-3 rounded-md border border-primary/40 bg-primary/5 p-3 text-xs"
            >
              <div className="flex flex-wrap items-center justify-between gap-2">
                <h3 className="font-semibold text-foreground">
                  {t("inventory.rackElevation.placementFormTitle")}: {editingDevice.name}
                </h3>
                <span className="font-mono text-muted-foreground">
                  {editingDevice.uHeight ?? 1}U ·{" "}
                  {(editingDevice.isFullDepth ?? true)
                    ? t("inventory.rackElevation.depthFull")
                    : t("inventory.rackElevation.depthHalf")}
                </span>
              </div>

              <div className="flex flex-wrap items-end gap-3">
                <label className="flex flex-col gap-1">
                  <span className="font-medium text-muted-foreground">
                    {t("inventory.rackElevation.placementPositionLabel")}
                  </span>
                  <input
                    type="number"
                    min={startingUnit}
                    max={startingUnit + uHeight - 1}
                    step={1}
                    disabled={draftUnpositioned || placementMutation.isPending}
                    value={draftPosition}
                    onChange={(e) => {
                      setDraftPosition(e.target.value);
                      setSaveError(null);
                    }}
                    className="h-8 w-24 rounded-md border border-input bg-background px-2 font-mono text-xs"
                  />
                </label>

                <label className="flex flex-col gap-1">
                  <span className="font-medium text-muted-foreground">
                    {t("inventory.rackElevation.placementFaceLabel")}
                  </span>
                  <select
                    disabled={draftUnpositioned || placementMutation.isPending}
                    value={draftFace}
                    onChange={(e) => {
                      setDraftFace(e.target.value === "rear" ? "rear" : "front");
                      setSaveError(null);
                    }}
                    className="h-8 rounded-md border border-input bg-background px-2 text-xs"
                  >
                    <option value="front">{t("inventory.rackElevation.faceFront")}</option>
                    <option value="rear">{t("inventory.rackElevation.faceRear")}</option>
                  </select>
                </label>

                <label className="inline-flex h-8 items-center gap-1.5 text-muted-foreground">
                  <input
                    type="checkbox"
                    checked={draftUnpositioned}
                    disabled={placementMutation.isPending}
                    onChange={(e) => {
                      setDraftUnpositioned(e.target.checked);
                      setSaveError(null);
                    }}
                  />
                  <span>{t("inventory.rackElevation.placementUnpositionedLabel")}</span>
                </label>
              </div>

              {draftValidation.ok ? (
                <p role="status" className="font-mono text-foreground">
                  {draftValidation.unpositioned
                    ? t("inventory.rackElevation.placementPreviewUnpositioned")
                    : draftValidation.startUnit === draftValidation.endUnit
                      ? t("inventory.rackElevation.placementPreviewSingle", {
                          start: draftValidation.startUnit,
                          face:
                            draftValidation.face === "front"
                              ? t("inventory.rackElevation.faceFront")
                              : t("inventory.rackElevation.faceRear"),
                        })
                      : t("inventory.rackElevation.placementPreview", {
                          start: draftValidation.startUnit,
                          end: draftValidation.endUnit,
                          face:
                            draftValidation.face === "front"
                              ? t("inventory.rackElevation.faceFront")
                              : t("inventory.rackElevation.faceRear"),
                        })}
                </p>
              ) : (
                <p role="alert" className="inline-flex items-center gap-1.5 text-status-negative">
                  <AlertCircle className="h-3.5 w-3.5 shrink-0" />
                  <span>
                    {draftValidation.reason === "overlap"
                      ? t("inventory.rackElevation.placementOverlap", {
                          devices: draftValidation.conflictingDevices.join(", "),
                        })
                      : draftValidation.reason === "zero_u"
                        ? t("inventory.rackElevation.placementZeroUError")
                        : t(`inventory.rackElevation.reasons.${draftValidation.reason}`)}
                  </span>
                </p>
              )}

              {saveError && (
                <p role="alert" className="inline-flex items-center gap-1.5 text-status-negative">
                  <AlertCircle className="h-3.5 w-3.5 shrink-0" />
                  <span>{saveError}</span>
                </p>
              )}

              <div className="flex flex-wrap items-center gap-2">
                <Button
                  type="submit"
                  size="sm"
                  disabled={!draftValidation.ok || placementMutation.isPending}
                >
                  {placementMutation.isPending
                    ? t("inventory.rackElevation.placementSaving")
                    : t("inventory.rackElevation.placementSave")}
                </Button>
                <Button
                  type="button"
                  size="sm"
                  variant="outline"
                  disabled={placementMutation.isPending}
                  onClick={() => {
                    setEditingDeviceId(null);
                    setSaveError(null);
                  }}
                >
                  {t("cancel")}
                </Button>
              </div>
            </form>
          )}

          {elevation.zeroUDevices.length > 0 && (
            <div className="flex flex-col gap-1.5 rounded-md border border-border bg-accent/10 p-3">
              <div className="flex flex-col gap-0.5">
                <h3 className="text-xs font-semibold text-foreground">
                  {t("inventory.rackElevation.zeroUHeading")}
                </h3>
                <p className="text-xs text-muted-foreground">{t("inventory.rackElevation.zeroUHint")}</p>
              </div>
              <ul className="flex flex-wrap gap-2">
                {elevation.zeroUDevices.map((dev) => (
                  <li key={dev.id} className="inline-flex items-center gap-1.5 rounded border border-border bg-background px-2 py-1 text-xs">
                    <Link
                      className="font-medium text-primary underline underline-offset-2"
                      to={inventoryResourceDetailHref("Devices", dev.id, returnTo)!}
                    >
                      {dev.name}
                    </Link>
                    <span className="font-mono text-muted-foreground">{dev.uHeight}U</span>
                    {canEdit && dev.uHeight > 0 && (
                      <button
                        type="button"
                        aria-label={t("inventory.rackElevation.placeDeviceLabel", { name: dev.name })}
                        onClick={() => openPlacementEditor(dev.id)}
                        className="rounded border border-border bg-muted/40 px-1.5 py-0.5 text-[11px] font-medium text-foreground hover:bg-accent focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                      >
                        {t("inventory.rackElevation.placeAction")}
                      </button>
                    )}
                  </li>
                ))}
              </ul>
            </div>
          )}

          {elevation.invalidPlacements.length > 0 && (
            <div
              role="alert"
              className="flex flex-col gap-1.5 rounded-md border border-status-negative/40 bg-status-negative/5 p-3 text-xs text-status-negative"
            >
              <h3 className="font-semibold">{t("inventory.rackElevation.invalidHeading")}</h3>
              <ul className="flex flex-col gap-1">
                {elevation.invalidPlacements.map((inv) => (
                  <li key={`${inv.id}-${inv.reason}`} className="flex flex-wrap items-center gap-2">
                    <Link
                      className="font-medium underline underline-offset-2"
                      to={inventoryResourceDetailHref("Devices", inv.id, returnTo)!}
                    >
                      {inv.name}
                    </Link>
                    <span>— {t(`inventory.rackElevation.reasons.${inv.reason}`)}</span>
                  </li>
                ))}
              </ul>
            </div>
          )}
        </>
      )}
    </FormSection>
  );
}

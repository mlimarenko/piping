/**
 * Pure read-only rack elevation model.
 *
 * Builds aligned front and rear rack-unit layouts from visible rack metadata
 * and visible device placements:
 * - Respects `startingUnit` (default 1) and `descUnits` (top-to-bottom order).
 * - Multi-U devices span `Math.ceil(uHeight)` consecutive units starting at
 *   `position`.
 * - Full-depth devices occupy their mounted face AND block the opposite face.
 * - Half-depth devices occupy only their mounted face, allowing another
 *   half-depth device on the opposite face at the same U without conflict.
 * - Zero-U (`uHeight === 0`) and unpositioned (`position == null`) devices are
 *   preserved in a dedicated `zeroU` list so they are never lost.
 * - Out-of-bounds, missing-face, and overlapping placements are flagged
 *   explicitly in `invalidPlacements`.
 */

export type RackFace = "front" | "rear";

export type InvalidPlacementReason = "out_of_bounds" | "missing_face" | "overlap";

export interface RackElevationConfig {
  uHeight: number;
  startingUnit?: number;
  descUnits?: boolean;
}

export interface RackElevationDeviceInput {
  id: string;
  name: string;
  position?: number | string | null;
  face?: string | null;
  /** Device height in rack units; defaults to 1 when omitted, 0 means zero-U. */
  uHeight?: number | string | null;
  /** Defaults to true (NetBox standard) when omitted. */
  isFullDepth?: boolean | null;
  deviceTypeName?: string | null;
  roleName?: string | null;
  status?: string | null;
}

export interface RackPlacedDevice {
  id: string;
  name: string;
  position: number;
  endUnit: number;
  uHeight: number;
  spanUnits: number;
  face: RackFace;
  isFullDepth: boolean;
  deviceTypeName: string | null;
  roleName: string | null;
  status: string | null;
  conflict: boolean;
}

export interface RackZeroUDevice {
  id: string;
  name: string;
  uHeight: number;
  face: RackFace | null;
  deviceTypeName: string | null;
  roleName: string | null;
  status: string | null;
}

export interface RackInvalidPlacement {
  id: string;
  name: string;
  position: number | null;
  face: string | null;
  uHeight: number;
  reason: InvalidPlacementReason;
}

export type RackUnitSlot =
  | { kind: "free"; unit: number }
  | { kind: "device"; unit: number; device: RackPlacedDevice; isStart: boolean; span: number }
  | { kind: "blocked_opposite"; unit: number; device: RackPlacedDevice; isStart: boolean; span: number }
  | { kind: "conflict"; unit: number; devices: RackPlacedDevice[] };

export interface RackElevationModel {
  validHeight: boolean;
  uHeight: number;
  startingUnit: number;
  descUnits: boolean;
  /** Ordered rack unit numbers from top to bottom for rendering. */
  units: number[];
  frontSlots: RackUnitSlot[];
  rearSlots: RackUnitSlot[];
  placedDevices: RackPlacedDevice[];
  zeroUDevices: RackZeroUDevice[];
  invalidPlacements: RackInvalidPlacement[];
  occupiedUnitCount: number;
  freeUnitCount: number;
}

function parseOptionalNumber(value: number | string | null | undefined): number | null {
  if (value === null || value === undefined || value === "") return null;
  const num = typeof value === "number" ? value : Number(value);
  return Number.isFinite(num) ? num : null;
}

function normalizeFace(face: string | null | undefined): RackFace | null {
  if (!face) return null;
  const token = face.trim().toLowerCase();
  if (token === "front" || token === "rear") return token;
  return null;
}

function buildFaceSlots(
  units: number[],
  face: RackFace,
  placedDevices: RackPlacedDevice[],
): RackUnitSlot[] {
  // Map unit -> list of entries occupying that unit on this face.
  const entriesByUnit = new Map<
    number,
    Array<{ device: RackPlacedDevice; primary: boolean }>
  >();

  for (const device of placedDevices) {
    const isPrimary = device.face === face;
    const isOppositeFullDepth = device.face !== face && device.isFullDepth;
    if (!isPrimary && !isOppositeFullDepth) continue;
    for (let u = device.position; u <= device.endUnit; u += 1) {
      const list = entriesByUnit.get(u) ?? [];
      list.push({ device, primary: isPrimary });
      entriesByUnit.set(u, list);
    }
  }

  // Track which top-most visual unit starts each contiguous device span.
  const firstVisualIndex = new Map<string, number>();
  const visualSpanCount = new Map<string, number>();

  units.forEach((unit, idx) => {
    const list = entriesByUnit.get(unit);
    if (!list || list.length !== 1) return;
    const only = list[0]!;
    const key = `${only.primary ? "d" : "b"}:${only.device.id}`;
    if (!firstVisualIndex.has(key)) {
      firstVisualIndex.set(key, idx);
    }
    visualSpanCount.set(key, (visualSpanCount.get(key) ?? 0) + 1);
  });

  return units.map((unit, idx): RackUnitSlot => {
    const list = entriesByUnit.get(unit);
    if (!list || list.length === 0) {
      return { kind: "free", unit };
    }
    if (list.length > 1) {
      return { kind: "conflict", unit, devices: list.map((e) => e.device) };
    }
    const only = list[0]!;
    const key = `${only.primary ? "d" : "b"}:${only.device.id}`;
    const isStart = firstVisualIndex.get(key) === idx;
    const span = visualSpanCount.get(key) ?? 1;
    return only.primary
      ? { kind: "device", unit, device: only.device, isStart, span }
      : { kind: "blocked_opposite", unit, device: only.device, isStart, span };
  });
}

export function buildRackElevation(
  config: RackElevationConfig,
  devices: ReadonlyArray<RackElevationDeviceInput>,
): RackElevationModel {
  const uHeight = Math.floor(config.uHeight);
  const startingUnit = Math.floor(config.startingUnit ?? 1);
  const descUnits = Boolean(config.descUnits);

  if (!Number.isFinite(uHeight) || uHeight <= 0 || uHeight > 200) {
    return {
      validHeight: false,
      uHeight: 0,
      startingUnit,
      descUnits,
      units: [],
      frontSlots: [],
      rearSlots: [],
      placedDevices: [],
      zeroUDevices: [],
      invalidPlacements: [],
      occupiedUnitCount: 0,
      freeUnitCount: 0,
    };
  }

  const minUnit = startingUnit;
  const maxUnit = startingUnit + uHeight - 1;
  const units: number[] = [];
  if (descUnits) {
    for (let u = minUnit; u <= maxUnit; u += 1) units.push(u);
  } else {
    for (let u = maxUnit; u >= minUnit; u -= 1) units.push(u);
  }

  const placedDevices: RackPlacedDevice[] = [];
  const zeroUDevices: RackZeroUDevice[] = [];
  const invalidPlacements: RackInvalidPlacement[] = [];

  for (const raw of devices) {
    const parsedU = parseOptionalNumber(raw.uHeight);
    const deviceUHeight = parsedU !== null && parsedU >= 0 ? parsedU : 1;
    const position = parseOptionalNumber(raw.position);
    const face = normalizeFace(raw.face);
    const isFullDepth = raw.isFullDepth ?? true;

    // Zero-U or unpositioned rack devices stay visible in the zero-U section.
    if (deviceUHeight === 0 || position === null) {
      zeroUDevices.push({
        id: raw.id,
        name: raw.name,
        uHeight: deviceUHeight,
        face,
        deviceTypeName: raw.deviceTypeName ?? null,
        roleName: raw.roleName ?? null,
        status: raw.status ?? null,
      });
      continue;
    }

    const posInt = Math.floor(position);
    const spanUnits = Math.max(1, Math.ceil(deviceUHeight));
    const endUnit = posInt + spanUnits - 1;

    if (posInt < minUnit || endUnit > maxUnit) {
      invalidPlacements.push({
        id: raw.id,
        name: raw.name,
        position: posInt,
        face: raw.face ?? null,
        uHeight: deviceUHeight,
        reason: "out_of_bounds",
      });
      continue;
    }

    if (!face) {
      invalidPlacements.push({
        id: raw.id,
        name: raw.name,
        position: posInt,
        face: raw.face ?? null,
        uHeight: deviceUHeight,
        reason: "missing_face",
      });
      continue;
    }

    placedDevices.push({
      id: raw.id,
      name: raw.name,
      position: posInt,
      endUnit,
      uHeight: deviceUHeight,
      spanUnits,
      face,
      isFullDepth,
      deviceTypeName: raw.deviceTypeName ?? null,
      roleName: raw.roleName ?? null,
      status: raw.status ?? null,
      conflict: false,
    });
  }

  // Detect overlaps per (face, unit).
  const occupancy = new Map<string, RackPlacedDevice[]>();
  const mark = (face: RackFace, unit: number, device: RackPlacedDevice) => {
    const key = `${face}:${unit}`;
    const list = occupancy.get(key) ?? [];
    list.push(device);
    occupancy.set(key, list);
  };

  for (const device of placedDevices) {
    for (let u = device.position; u <= device.endUnit; u += 1) {
      mark(device.face, u, device);
      if (device.isFullDepth) {
        mark(device.face === "front" ? "rear" : "front", u, device);
      }
    }
  }

  const conflictingIds = new Set<string>();
  for (const list of occupancy.values()) {
    if (list.length > 1) {
      for (const device of list) {
        device.conflict = true;
        conflictingIds.add(device.id);
      }
    }
  }

  for (const device of placedDevices) {
    if (conflictingIds.has(device.id)) {
      invalidPlacements.push({
        id: device.id,
        name: device.name,
        position: device.position,
        face: device.face,
        uHeight: device.uHeight,
        reason: "overlap",
      });
    }
  }

  const occupiedUnits = new Set<number>();
  for (const device of placedDevices) {
    for (let u = device.position; u <= device.endUnit; u += 1) {
      occupiedUnits.add(u);
    }
  }

  return {
    validHeight: true,
    uHeight,
    startingUnit,
    descUnits,
    units,
    frontSlots: buildFaceSlots(units, "front", placedDevices),
    rearSlots: buildFaceSlots(units, "rear", placedDevices),
    placedDevices,
    zeroUDevices,
    invalidPlacements,
    occupiedUnitCount: occupiedUnits.size,
    freeUnitCount: uHeight - occupiedUnits.size,
  };
}

export interface RackPlacementDraft {
  deviceId: string;
  /** `null` unpositions the device (keeps it in the rack as unpositioned). */
  position: number | null;
  face: RackFace | null;
}

export type RackPlacementValidationResult =
  | { ok: true; unpositioned: true; startUnit: null; endUnit: null; face: RackFace | null }
  | { ok: true; unpositioned: false; startUnit: number; endUnit: number; face: RackFace }
  | {
      ok: false;
      reason: "invalid_rack" | "zero_u" | "missing_face" | "out_of_bounds" | "overlap";
      conflictingDevices: string[];
    };

/**
 * Pure pre-save validator for moving or placing a device inside a rack.
 * Mirrors the backend `check_rack_placement` contract so operators get instant
 * bounds, face, and full-depth collision feedback before submitting.
 */
export function validateRackPlacementDraft(
  config: RackElevationConfig,
  devices: ReadonlyArray<RackElevationDeviceInput>,
  draft: RackPlacementDraft,
): RackPlacementValidationResult {
  const uHeight = Math.floor(config.uHeight);
  const startingUnit = Math.floor(config.startingUnit ?? 1);
  if (!Number.isFinite(uHeight) || uHeight <= 0 || uHeight > 200) {
    return { ok: false, reason: "invalid_rack", conflictingDevices: [] };
  }

  const target = devices.find((d) => d.id === draft.deviceId);
  const parsedU = parseOptionalNumber(target?.uHeight);
  const deviceUHeight = parsedU !== null && parsedU >= 0 ? parsedU : 1;
  const isFullDepth = target?.isFullDepth ?? true;

  if (draft.position === null) {
    return { ok: true, unpositioned: true, startUnit: null, endUnit: null, face: draft.face };
  }

  if (deviceUHeight === 0) {
    return { ok: false, reason: "zero_u", conflictingDevices: [] };
  }

  if (!Number.isInteger(draft.position)) {
    return { ok: false, reason: "out_of_bounds", conflictingDevices: [] };
  }

  if (!draft.face) {
    return { ok: false, reason: "missing_face", conflictingDevices: [] };
  }

  const spanUnits = Math.max(1, Math.ceil(deviceUHeight));
  const startUnit = draft.position;
  const endUnit = startUnit + spanUnits - 1;
  const minUnit = startingUnit;
  const maxUnit = startingUnit + uHeight - 1;
  if (startUnit < minUnit || endUnit > maxUnit) {
    return { ok: false, reason: "out_of_bounds", conflictingDevices: [] };
  }

  const conflictingDevices: string[] = [];
  for (const peer of devices) {
    if (peer.id === draft.deviceId) continue;
    const peerPos = parseOptionalNumber(peer.position);
    const peerFace = normalizeFace(peer.face);
    const peerParsedU = parseOptionalNumber(peer.uHeight);
    const peerU = peerParsedU !== null && peerParsedU >= 0 ? peerParsedU : 1;
    if (peerPos === null || !peerFace || peerU === 0) continue;

    const peerStart = Math.floor(peerPos);
    const peerSpan = Math.max(1, Math.ceil(peerU));
    const peerEnd = peerStart + peerSpan - 1;
    const peerFullDepth = peer.isFullDepth ?? true;

    const unitsOverlap = startUnit <= peerEnd && peerStart <= endUnit;
    const facesConflict = draft.face === peerFace || isFullDepth || peerFullDepth;
    if (unitsOverlap && facesConflict) {
      conflictingDevices.push(peer.name);
    }
  }

  if (conflictingDevices.length > 0) {
    return { ok: false, reason: "overlap", conflictingDevices };
  }

  return { ok: true, unpositioned: false, startUnit, endUnit, face: draft.face };
}

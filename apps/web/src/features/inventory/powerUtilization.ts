/**
 * Canonical rack and power-feed capacity, estimated draw, and utilization
 * calculation.
 *
 * Units and contract:
 * - Voltage: Volts (V). DC feeds may store negative voltage (e.g. -48 V);
 *   magnitude `|V|` is used for capacity. AC feeds require `voltage > 0`.
 * - Amperage: Amperes (A), must be `> 0`.
 * - Max utilization (derating): integer percentage in `(0, 100]`.
 * - Nominal capacity (VA):
 *   - DC or single-phase AC: `|V| * A`
 *   - Three-phase AC: `|V| * A * sqrt(3)`
 * - Effective capacity (VA):
 *   - Explicit `available_power` (VA) when stored as `> 0`, otherwise
 *     `round(nominalVA * (max_utilization / 100))` when nominal and derating
 *     inputs are valid.
 *   - Zero or invalid inputs never produce division by zero and never turn
 *     unknown values into `0`.
 * - Estimated draw (W):
 *   - Aggregated from visible `dcim.powerport` rows (`allocated_draw` and
 *     `maximum_draw` kept separate; never labeled as measured telemetry).
 *   - Upstream PDU inlet ports whose outlets cable to downstream ports already
 *     in the set are excluded to prevent double counting.
 *   - Redundant feeds (`type === "redundant"`) are reported separately as
 *     backup capacity and never summed into primary usable capacity.
 * - Utilization (%):
 *   - Conservative apparent-power comparison `(drawW / effectiveCapacityVA) * 100`
 *     (PF = 1.0 upper bound), computed only when capacity is valid (`> 0`) and
 *     draw is complete (no ports missing that draw attribute).
 */

const SQRT3 = Math.sqrt(3);

export type PowerFeedCapacityStatus =
  | "ok"
  | "insufficient_data"
  | "invalid_capacity";

export type PowerFeedCapacitySource = "available_power" | "derived" | "none";

export interface PowerFeedInput {
  id: string;
  name: string;
  type?: string | null;
  supply?: string | null;
  phase?: string | null;
  voltage?: number | string | null;
  amperage?: number | string | null;
  maxUtilization?: number | string | null;
  availablePower?: number | string | null;
  rackId?: string | null;
}

export interface PowerPortInput {
  id: string;
  deviceId?: string | null;
  name?: string | null;
  allocatedDraw?: number | string | null;
  maximumDraw?: number | string | null;
  cableId?: string | null;
}

export interface PowerOutletInput {
  id: string;
  deviceId?: string | null;
  powerPortId?: string | null;
  cableId?: string | null;
}

export interface PowerFeedCapacityResult {
  feedId: string;
  feedName: string;
  isRedundant: boolean;
  status: PowerFeedCapacityStatus;
  source: PowerFeedCapacitySource;
  /** Nominal (un-derated) apparent power in VA, when V/A/phase are valid. */
  nominalVA: number | null;
  /** Usable (derated or explicit `available_power`) capacity in VA. */
  effectiveVA: number | null;
  voltageV: number | null;
  amperageA: number | null;
  maxUtilizationPct: number | null;
  supply: string | null;
  phase: string | null;
}

export interface PowerDrawSummary {
  /** Number of deduplicated leaf power ports included in the draw summary. */
  portCount: number;
  /** Number of upstream PDU inlet ports excluded because their downstream outlets are in the same set. */
  excludedUpstreamPduPortCount: number;
  /** Sum of known `allocated_draw` (W), or `null` when ports exist but none declare `allocated_draw`. */
  allocatedDrawW: number | null;
  allocatedKnownCount: number;
  allocatedMissingCount: number;
  /** Sum of known `maximum_draw` (W), or `null` when ports exist but none declare `maximum_draw`. */
  maximumDrawW: number | null;
  maximumKnownCount: number;
  maximumMissingCount: number;
}

export type PowerUtilizationState =
  | "normal"
  | "over_limit"
  | "insufficient_data"
  | "invalid_capacity";

export interface RackPowerSummary {
  state: PowerUtilizationState;
  primaryFeeds: PowerFeedCapacityResult[];
  redundantFeeds: PowerFeedCapacityResult[];
  /** Usable primary capacity in VA, or `null` if no primary feeds or any primary feed lacks valid capacity. */
  primaryEffectiveVA: number | null;
  /** Backup capacity from redundant feeds in VA (never added to primary usable capacity). */
  redundantEffectiveVA: number | null;
  /** True when at least one primary feed has invalid capacity. */
  hasInvalidPrimaryCapacity: boolean;
  /** True when at least one primary feed is missing capacity inputs. */
  hasIncompletePrimaryCapacity: boolean;
  draw: PowerDrawSummary;
  /** Complete allocated utilization (%) against primary usable capacity, or `null` if incomplete/unknown. */
  allocatedUtilizationPct: number | null;
  /** Complete maximum-draw utilization (%) against primary usable capacity, or `null` if incomplete/unknown. */
  maximumUtilizationPct: number | null;
  /** True when known allocated or maximum draw exceeds primary usable capacity. */
  overLimit: boolean;
}

function parseFiniteNumber(value: number | string | null | undefined): number | null {
  if (value === null || value === undefined || value === "") return null;
  const num = typeof value === "number" ? value : Number(value);
  return Number.isFinite(num) ? num : null;
}

function normalizeToken(value: string | null | undefined): string | null {
  if (!value) return null;
  const trimmed = value.trim().toLowerCase();
  return trimmed.length > 0 ? trimmed : null;
}

export function isRedundantFeed(feed: Pick<PowerFeedInput, "type">): boolean {
  return normalizeToken(feed.type) === "redundant";
}

export function computeFeedCapacity(feed: PowerFeedInput): PowerFeedCapacityResult {
  const supply = normalizeToken(feed.supply);
  const phase = normalizeToken(feed.phase);
  const voltage = parseFiniteNumber(feed.voltage);
  const amperage = parseFiniteNumber(feed.amperage);
  const maxUtil = parseFiniteNumber(feed.maxUtilization);
  const availablePower = parseFiniteNumber(feed.availablePower);
  const redundant = isRedundantFeed(feed);

  const base = {
    feedId: feed.id,
    feedName: feed.name,
    isRedundant: redundant,
    voltageV: voltage,
    amperageA: amperage,
    maxUtilizationPct: maxUtil,
    supply,
    phase,
  };

  // Explicit negative values are always invalid.
  if (
    (availablePower !== null && availablePower < 0) ||
    (amperage !== null && amperage < 0) ||
    (maxUtil !== null && (maxUtil < 0 || maxUtil > 100)) ||
    (supply === "ac" && voltage !== null && voltage < 0)
  ) {
    return {
      ...base,
      status: "invalid_capacity",
      source: "none",
      nominalVA: null,
      effectiveVA: null,
    };
  }

  // Compute nominal VA when V, A, and phase/supply are valid.
  let nominalVA: number | null = null;
  if (voltage !== null && voltage !== 0 && amperage !== null && amperage > 0) {
    if (supply === "dc" || phase === "single-phase") {
      nominalVA = Math.round(Math.abs(voltage) * amperage);
    } else if (phase === "three-phase" && supply !== "dc") {
      nominalVA = Math.round(Math.abs(voltage) * amperage * SQRT3);
    }
  }

  // Explicit stored available_power (> 0) takes precedence as the declared usable capacity.
  if (availablePower !== null && availablePower > 0) {
    return {
      ...base,
      status: "ok",
      source: "available_power",
      nominalVA,
      effectiveVA: Math.round(availablePower),
    };
  }

  // Otherwise derive from nominalVA * max_utilization%.
  if (nominalVA !== null && nominalVA > 0 && maxUtil !== null && maxUtil > 0 && maxUtil <= 100) {
    const effectiveVA = Math.round(nominalVA * (maxUtil / 100));
    if (effectiveVA > 0) {
      return {
        ...base,
        status: "ok",
        source: "derived",
        nominalVA,
        effectiveVA,
      };
    }
    return {
      ...base,
      status: "invalid_capacity",
      source: "none",
      nominalVA,
      effectiveVA: null,
    };
  }

  // Zero-valued explicit capacity with zero V/A/derating means inputs are missing, not 0 VA usable.
  return {
    ...base,
    status: "insufficient_data",
    source: "none",
    nominalVA,
    effectiveVA: null,
  };
}

/**
 * Aggregate estimated power draw from visible power ports without double counting.
 *
 * If a port supplies `PowerOutlet`s whose `cableId` connects to another
 * `PowerPort` already present in `ports`, that upstream PDU inlet port is
 * excluded so downstream device draw is not counted twice.
 */
export function aggregatePowerPorts(
  ports: ReadonlyArray<PowerPortInput>,
  outlets: ReadonlyArray<PowerOutletInput> = [],
): PowerDrawSummary {
  const uniquePorts = new Map<string, PowerPortInput>();
  for (const port of ports) {
    if (!uniquePorts.has(port.id)) uniquePorts.set(port.id, port);
  }

  const cableIdsToPorts = new Map<string, Set<string>>();
  for (const port of uniquePorts.values()) {
    if (!port.cableId) continue;
    const set = cableIdsToPorts.get(port.cableId) ?? new Set<string>();
    set.add(port.id);
    cableIdsToPorts.set(port.cableId, set);
  }

  const upstreamPduPorts = new Set<string>();
  for (const outlet of outlets) {
    if (!outlet.powerPortId || !outlet.cableId) continue;
    if (!uniquePorts.has(outlet.powerPortId)) continue;
    const connectedPorts = cableIdsToPorts.get(outlet.cableId);
    if (!connectedPorts) continue;
    for (const downstreamPortId of connectedPorts) {
      if (downstreamPortId !== outlet.powerPortId) {
        upstreamPduPorts.add(outlet.powerPortId);
        break;
      }
    }
  }

  let portCount = 0;
  let allocatedSum = 0;
  let allocatedKnownCount = 0;
  let allocatedMissingCount = 0;
  let maximumSum = 0;
  let maximumKnownCount = 0;
  let maximumMissingCount = 0;

  for (const port of uniquePorts.values()) {
    if (upstreamPduPorts.has(port.id)) continue;
    portCount += 1;

    const alloc = parseFiniteNumber(port.allocatedDraw);
    if (alloc !== null && alloc >= 0) {
      allocatedSum += alloc;
      allocatedKnownCount += 1;
    } else {
      allocatedMissingCount += 1;
    }

    const max = parseFiniteNumber(port.maximumDraw);
    if (max !== null && max >= 0) {
      maximumSum += max;
      maximumKnownCount += 1;
    } else {
      maximumMissingCount += 1;
    }
  }

  return {
    portCount,
    excludedUpstreamPduPortCount: upstreamPduPorts.size,
    allocatedDrawW: allocatedKnownCount > 0 ? Math.round(allocatedSum) : null,
    allocatedKnownCount,
    allocatedMissingCount,
    maximumDrawW: maximumKnownCount > 0 ? Math.round(maximumSum) : null,
    maximumKnownCount,
    maximumMissingCount,
  };
}

export function computeRackPowerSummary(
  feeds: ReadonlyArray<PowerFeedInput>,
  ports: ReadonlyArray<PowerPortInput>,
  outlets: ReadonlyArray<PowerOutletInput> = [],
): RackPowerSummary {
  const uniqueFeeds = new Map<string, PowerFeedInput>();
  for (const feed of feeds) {
    if (!uniqueFeeds.has(feed.id)) uniqueFeeds.set(feed.id, feed);
  }

  const evaluated = Array.from(uniqueFeeds.values()).map(computeFeedCapacity);
  const primaryFeeds = evaluated.filter((f) => !f.isRedundant);
  const redundantFeeds = evaluated.filter((f) => f.isRedundant);

  const hasInvalidPrimaryCapacity = primaryFeeds.some((f) => f.status === "invalid_capacity");
  const hasIncompletePrimaryCapacity = primaryFeeds.some((f) => f.status === "insufficient_data");

  const primaryEffectiveVA =
    primaryFeeds.length > 0 && !hasInvalidPrimaryCapacity && !hasIncompletePrimaryCapacity
      ? primaryFeeds.reduce((sum, f) => sum + (f.effectiveVA ?? 0), 0)
      : null;

  const validRedundant = redundantFeeds.filter((f) => f.status === "ok" && f.effectiveVA !== null);
  const redundantEffectiveVA =
    redundantFeeds.length > 0 && validRedundant.length === redundantFeeds.length
      ? validRedundant.reduce((sum, f) => sum + (f.effectiveVA ?? 0), 0)
      : null;

  const draw = aggregatePowerPorts(ports, outlets);

  const allocatedComplete = draw.portCount > 0 && draw.allocatedMissingCount === 0 && draw.allocatedDrawW !== null;
  const maximumComplete = draw.portCount > 0 && draw.maximumMissingCount === 0 && draw.maximumDrawW !== null;

  const allocatedUtilizationPct =
    primaryEffectiveVA !== null && primaryEffectiveVA > 0 && allocatedComplete
      ? Math.round((draw.allocatedDrawW! / primaryEffectiveVA) * 1000) / 10
      : null;

  const maximumUtilizationPct =
    primaryEffectiveVA !== null && primaryEffectiveVA > 0 && maximumComplete
      ? Math.round((draw.maximumDrawW! / primaryEffectiveVA) * 1000) / 10
      : null;

  const overLimit =
    primaryEffectiveVA !== null &&
    primaryEffectiveVA > 0 &&
    ((draw.allocatedDrawW !== null && draw.allocatedDrawW > primaryEffectiveVA) ||
      (draw.maximumDrawW !== null && draw.maximumDrawW > primaryEffectiveVA));

  let state: PowerUtilizationState;
  if (hasInvalidPrimaryCapacity) {
    state = "invalid_capacity";
  } else if (primaryEffectiveVA === null || primaryEffectiveVA <= 0) {
    state = "insufficient_data";
  } else if (overLimit) {
    state = "over_limit";
  } else if (draw.portCount === 0 || (!allocatedComplete && !maximumComplete)) {
    state = "insufficient_data";
  } else {
    state = "normal";
  }

  return {
    state,
    primaryFeeds,
    redundantFeeds,
    primaryEffectiveVA,
    redundantEffectiveVA,
    hasInvalidPrimaryCapacity,
    hasIncompletePrimaryCapacity,
    draw,
    allocatedUtilizationPct,
    maximumUtilizationPct,
    overLimit,
  };
}

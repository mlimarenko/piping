import { describe, expect, it } from "vitest";
import {
  aggregatePowerPorts,
  computeFeedCapacity,
  computeRackPowerSummary,
} from "./powerUtilization";

describe("powerUtilization", () => {
  it("computes single-phase, three-phase, and DC feed capacities with derating", () => {
    const single = computeFeedCapacity({
      id: "feed-1",
      name: "Feed A",
      type: "primary",
      supply: "ac",
      phase: "single-phase",
      voltage: 230,
      amperage: 16,
      maxUtilization: 80,
      availablePower: 0,
    });
    expect(single.status).toBe("ok");
    expect(single.source).toBe("derived");
    expect(single.nominalVA).toBe(3680);
    expect(single.effectiveVA).toBe(2944);

    const threePhase = computeFeedCapacity({
      id: "feed-3p",
      name: "Feed 3P",
      type: "primary",
      supply: "ac",
      phase: "three-phase",
      voltage: 400,
      amperage: 32,
      maxUtilization: 80,
      availablePower: 0,
    });
    expect(threePhase.status).toBe("ok");
    expect(threePhase.nominalVA).toBe(Math.round(400 * 32 * Math.sqrt(3)));
    expect(threePhase.effectiveVA).toBe(Math.round(threePhase.nominalVA! * 0.8));

    const dc = computeFeedCapacity({
      id: "feed-dc",
      name: "DC -48V",
      type: "primary",
      supply: "dc",
      phase: "single-phase",
      voltage: -48,
      amperage: 60,
      maxUtilization: 80,
      availablePower: 0,
    });
    expect(dc.status).toBe("ok");
    expect(dc.nominalVA).toBe(2880);
    expect(dc.effectiveVA).toBe(2304);
  });

  it("prefers explicit available_power when positive", () => {
    const feed = computeFeedCapacity({
      id: "feed-explicit",
      name: "Explicit Feed",
      supply: "ac",
      phase: "single-phase",
      voltage: 230,
      amperage: 16,
      maxUtilization: 80,
      availablePower: 2500,
    });
    expect(feed.status).toBe("ok");
    expect(feed.source).toBe("available_power");
    expect(feed.effectiveVA).toBe(2500);
    expect(feed.nominalVA).toBe(3680);
  });

  it("handles zero/missing capacity and invalid capacity without division by zero", () => {
    const missing = computeFeedCapacity({
      id: "feed-zero",
      name: "Zero Feed",
      supply: "ac",
      phase: "single-phase",
      voltage: 0,
      amperage: 0,
      maxUtilization: 0,
      availablePower: 0,
    });
    expect(missing.status).toBe("insufficient_data");
    expect(missing.effectiveVA).toBeNull();

    const invalid = computeFeedCapacity({
      id: "feed-invalid",
      name: "Invalid Feed",
      supply: "ac",
      phase: "single-phase",
      voltage: -230,
      amperage: 16,
      maxUtilization: 80,
      availablePower: 0,
    });
    expect(invalid.status).toBe("invalid_capacity");
    expect(invalid.effectiveVA).toBeNull();

    const summary = computeRackPowerSummary(
      [
        {
          id: "feed-invalid",
          name: "Invalid Feed",
          supply: "ac",
          phase: "single-phase",
          voltage: 230,
          amperage: 16,
          maxUtilization: 150,
          availablePower: 0,
        },
      ],
      [{ id: "p1", allocatedDraw: 400, maximumDraw: 600 }],
    );
    expect(summary.state).toBe("invalid_capacity");
    expect(summary.allocatedUtilizationPct).toBeNull();
    expect(summary.maximumUtilizationPct).toBeNull();
    expect(summary.overLimit).toBe(false);
  });

  it("does not turn unknown power draw into zero and distinguishes allocated vs maximum draw", () => {
    const draw = aggregatePowerPorts([
      { id: "p1", allocatedDraw: null, maximumDraw: 500 },
      { id: "p2", allocatedDraw: null, maximumDraw: null },
    ]);
    expect(draw.portCount).toBe(2);
    expect(draw.allocatedDrawW).toBeNull();
    expect(draw.allocatedMissingCount).toBe(2);
    expect(draw.maximumDrawW).toBe(500);
    expect(draw.maximumKnownCount).toBe(1);
    expect(draw.maximumMissingCount).toBe(1);

    const summary = computeRackPowerSummary(
      [{ id: "f1", name: "Feed A", type: "primary", availablePower: 2000 }],
      [
        { id: "p1", allocatedDraw: null, maximumDraw: 500 },
        { id: "p2", allocatedDraw: null, maximumDraw: null },
      ],
    );
    expect(summary.state).toBe("insufficient_data");
    expect(summary.allocatedUtilizationPct).toBeNull();
    expect(summary.maximumUtilizationPct).toBeNull();
  });

  it("excludes redundant feeds from primary usable capacity and flags over-limit honestly", () => {
    const summary = computeRackPowerSummary(
      [
        { id: "f-primary", name: "Feed A", type: "primary", availablePower: 2000 },
        { id: "f-redundant", name: "Feed B", type: "redundant", availablePower: 2000 },
      ],
      [
        { id: "p1", allocatedDraw: 1400, maximumDraw: 2200 },
        { id: "p2", allocatedDraw: 400, maximumDraw: 500 },
      ],
    );

    // Primary usable capacity is 2000 VA (NOT 4000 VA!), redundant is tracked separately.
    expect(summary.primaryEffectiveVA).toBe(2000);
    expect(summary.redundantEffectiveVA).toBe(2000);
    expect(summary.draw.allocatedDrawW).toBe(1800);
    expect(summary.draw.maximumDrawW).toBe(2700);
    expect(summary.allocatedUtilizationPct).toBe(90);
    expect(summary.maximumUtilizationPct).toBe(135);
    expect(summary.overLimit).toBe(true);
    expect(summary.state).toBe("over_limit");
  });

  it("deduplicates upstream PDU inlet ports when downstream outlets are cabled to ports in the same rack", () => {
    const draw = aggregatePowerPorts(
      [
        { id: "pdu-inlet", deviceId: "pdu-1", allocatedDraw: 1000, maximumDraw: 1500 },
        { id: "srv-1-psu", deviceId: "srv-1", allocatedDraw: 450, maximumDraw: 700, cableId: "c-1" },
        { id: "srv-2-psu", deviceId: "srv-2", allocatedDraw: 350, maximumDraw: 600, cableId: "c-2" },
      ],
      [
        { id: "out-1", deviceId: "pdu-1", powerPortId: "pdu-inlet", cableId: "c-1" },
        { id: "out-2", deviceId: "pdu-1", powerPortId: "pdu-inlet", cableId: "c-2" },
      ],
    );

    expect(draw.excludedUpstreamPduPortCount).toBe(1);
    expect(draw.portCount).toBe(2);
    expect(draw.allocatedDrawW).toBe(800);
    expect(draw.maximumDrawW).toBe(1300);
  });
});

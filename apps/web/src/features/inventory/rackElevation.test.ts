import { describe, expect, it } from "vitest";
import { buildRackElevation, validateRackPlacementDraft } from "./rackElevation";

describe("rackElevation", () => {
  it("aligns front and rear faces for multi-U full-depth and half-depth devices", () => {
    const model = buildRackElevation(
      { uHeight: 6, startingUnit: 1, descUnits: false },
      [
        { id: "d1", name: "core-sw-1", position: 5, face: "front", uHeight: 2, isFullDepth: true },
        { id: "d2", name: "patch-front", position: 3, face: "front", uHeight: 1, isFullDepth: false },
        { id: "d3", name: "console-rear", position: 3, face: "rear", uHeight: 1, isFullDepth: false },
      ],
    );

    expect(model.validHeight).toBe(true);
    expect(model.units).toEqual([6, 5, 4, 3, 2, 1]);
    expect(model.occupiedUnitCount).toBe(3); // U6, U5, U3
    expect(model.freeUnitCount).toBe(3); // U4, U2, U1
    expect(model.invalidPlacements).toEqual([]);

    // U6..U5 front is d1 (span 2), rear is blocked_opposite (span 2)
    expect(model.frontSlots[0]).toMatchObject({ kind: "device", unit: 6, isStart: true, span: 2 });
    expect(model.rearSlots[0]).toMatchObject({ kind: "blocked_opposite", unit: 6, isStart: true, span: 2 });

    // U3 has half-depth d2 on front and half-depth d3 on rear without conflict
    expect(model.frontSlots[3]).toMatchObject({ kind: "device", unit: 3, device: { id: "d2", conflict: false } });
    expect(model.rearSlots[3]).toMatchObject({ kind: "device", unit: 3, device: { id: "d3", conflict: false } });
  });

  it("supports descending unit numbering (top = 1)", () => {
    const model = buildRackElevation({ uHeight: 4, startingUnit: 1, descUnits: true }, []);
    expect(model.units).toEqual([1, 2, 3, 4]);
    expect(model.freeUnitCount).toBe(4);
  });

  it("preserves zero-U and unpositioned devices without losing them", () => {
    const model = buildRackElevation(
      { uHeight: 10 },
      [
        { id: "pdu-0u", name: "Vertical PDU A", position: null, face: "rear", uHeight: 0 },
        { id: "sensor", name: "Temp Sensor", position: null, face: null, uHeight: 1 },
      ],
    );
    expect(model.zeroUDevices.map((d) => d.id)).toEqual(["pdu-0u", "sensor"]);
    expect(model.occupiedUnitCount).toBe(0);
    expect(model.invalidPlacements).toEqual([]);
  });

  it("flags out-of-bounds, missing-face, and overlapping placements", () => {
    const model = buildRackElevation(
      { uHeight: 4, startingUnit: 1 },
      [
        { id: "oob", name: "Too Tall", position: 4, face: "front", uHeight: 2, isFullDepth: true },
        { id: "no-face", name: "No Face", position: 1, face: null, uHeight: 1, isFullDepth: true },
        { id: "a", name: "Full Depth A", position: 2, face: "front", uHeight: 1, isFullDepth: true },
        { id: "b", name: "Rear Conflict B", position: 2, face: "rear", uHeight: 1, isFullDepth: false },
      ],
    );

    expect(model.invalidPlacements).toEqual(
      expect.arrayContaining([
        expect.objectContaining({ id: "oob", reason: "out_of_bounds" }),
        expect.objectContaining({ id: "no-face", reason: "missing_face" }),
        expect.objectContaining({ id: "a", reason: "overlap" }),
        expect.objectContaining({ id: "b", reason: "overlap" }),
      ]),
    );
    const rearU2 = model.rearSlots.find((s) => s.unit === 2);
    expect(rearU2?.kind).toBe("conflict");
  });

  it("validates placement drafts for bounds, full-depth collision, half-depth coexistence, and unpositioning", () => {
    const devices = [
      { id: "full-2u", name: "full-srv", position: 3, face: "front", uHeight: 2, isFullDepth: true },
      { id: "half-1u", name: "half-sw", position: 1, face: "front", uHeight: 1, isFullDepth: false },
      { id: "mover", name: "edge-1u", position: 6, face: "rear", uHeight: 1, isFullDepth: false },
    ];
    const cfg = { uHeight: 6, startingUnit: 1 };

    // Out-of-bounds
    expect(
      validateRackPlacementDraft(cfg, devices, { deviceId: "full-2u", position: 6, face: "front" }),
    ).toEqual({ ok: false, reason: "out_of_bounds", conflictingDevices: [] });

    // Full-depth opposite-face collision
    expect(
      validateRackPlacementDraft(cfg, devices, { deviceId: "mover", position: 4, face: "rear" }),
    ).toEqual({ ok: false, reason: "overlap", conflictingDevices: ["full-srv"] });

    // Half-depth rear opposite half-depth front at U1 is allowed
    expect(
      validateRackPlacementDraft(cfg, devices, { deviceId: "mover", position: 1, face: "rear" }),
    ).toEqual({ ok: true, unpositioned: false, startUnit: 1, endUnit: 1, face: "rear" });

    // Unpositioning is allowed
    expect(
      validateRackPlacementDraft(cfg, devices, { deviceId: "mover", position: null, face: null }),
    ).toEqual({ ok: true, unpositioned: true, startUnit: null, endUnit: null, face: null });
  });
});

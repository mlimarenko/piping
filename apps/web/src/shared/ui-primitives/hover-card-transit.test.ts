import { describe, expect, it } from "vitest";

import { isPointInHoverCardTransit } from "./hover-card-transit";

function rect(left: number, top: number, width: number, height: number): DOMRect {
  return {
    x: left,
    y: top,
    left,
    top,
    width,
    height,
    right: left + width,
    bottom: top + height,
    toJSON: () => ({}),
  };
}

describe("hover card transit corridor", () => {
  it("contains the diagonal from a wide anchor to a narrow card and rejects leaving it", () => {
    const anchor = rect(0, 0, 585, 89);
    const content = rect(0, 93, 320, 322);

    expect(isPointInHoverCardTransit({ x: 400, y: 300 }, anchor, content)).toBe(true);
    expect(isPointInHoverCardTransit({ x: 600, y: 500 }, anchor, content)).toBe(false);
    expect(isPointInHoverCardTransit({ x: 40, y: 120 }, anchor, null)).toBe(false);
  });
});

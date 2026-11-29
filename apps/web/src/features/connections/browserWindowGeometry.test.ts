import { describe, expect, it } from "vitest";
import { browserWindowFeatures } from "./browserWindowGeometry";

describe("browser connection window geometry", () => {
  it("requests no more than the reported available screen size", () => {
    expect(browserWindowFeatures(1280, 800, { availWidth: 900, availHeight: 600 }))
      .toBe("popup=yes,width=900,height=600");
  });

  it("keeps the requested size when the browser does not report a work area", () => {
    expect(browserWindowFeatures(640, 480, { availWidth: 0, availHeight: 0 }))
      .toBe("popup=yes,width=640,height=480");
  });
});

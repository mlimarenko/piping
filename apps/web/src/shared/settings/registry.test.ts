import { describe, expect, it } from "vitest";
import {
  defaultLanguageFor,
  getServerSettingDefinition,
  normalizeConnectionsOpenInNewTabSetting,
  normalizeMonitoringPresentation,
  normalizeMonitoringShowNoData,
  normalizeTablePageSize,
  shouldOpenConnectionInNewTab,
  TABLE_PAGE_SIZE_OPTIONS,
} from "./registry";

describe("settings registry", () => {
  it("bounds connection window size and falls back for invalid input", () => {
    const width = getServerSettingDefinition("connections.window.width")!;
    const height = getServerSettingDefinition("connections.window.height")!;
    expect(width.normalize("640")).toBe(640);
    expect(width.normalize("not a number")).toBe(1280);
    expect(width.normalize(1)).toBe(480);
    expect(width.normalize(99999)).toBe(7680);
    expect(height.normalize(1)).toBe(320);
    expect(height.normalize(Infinity)).toBe(800);
  });
  it("keeps the table page-size normalizer aligned with selectable options", () => {
    expect(TABLE_PAGE_SIZE_OPTIONS).toEqual([50, 100, 250, 500, 1000]);
    expect(normalizeTablePageSize(1000)).toBe(1000);
    expect(normalizeTablePageSize("1000")).toBe(1000);
    expect(normalizeTablePageSize(1500)).toBe(1000);
    expect(normalizeTablePageSize(1)).toBe(10);
  });

  it("defaults monitoring display to profile with no-data placeholders shown", () => {
    expect(normalizeMonitoringPresentation(undefined)).toBe("profile");
    expect(normalizeMonitoringPresentation("availability")).toBe("availability");
    expect(normalizeMonitoringPresentation({ value: "profile" })).toBe("profile");
    expect(normalizeMonitoringShowNoData(undefined)).toBe(true);
    expect(normalizeMonitoringShowNoData(false)).toBe(false);
    expect(normalizeMonitoringShowNoData("false")).toBe(false);
    expect(normalizeMonitoringShowNoData("unexpected")).toBe(true);
  });

  it("normalizes open-in-new-tab settings from bare-boolean and partial values", () => {
    expect(normalizeConnectionsOpenInNewTabSetting(true)).toEqual({
      enabled: true,
      protocols: { ssh: false, rdp: false, vnc: false },
    });
    expect(
      normalizeConnectionsOpenInNewTabSetting({
        enabled: false,
        protocols: { ssh: "yes", rdp: false },
      }),
    ).toEqual({
      enabled: false,
      protocols: { ssh: true, rdp: false, vnc: false },
    });
  });

  it("resolves open-in-new-tab globally or per protocol", () => {
    const perProtocol = normalizeConnectionsOpenInNewTabSetting({
      enabled: false,
      protocols: { ssh: true, rdp: false, vnc: true },
    });
    expect(shouldOpenConnectionInNewTab(perProtocol, "ssh")).toBe(true);
    expect(shouldOpenConnectionInNewTab(perProtocol, "rdp")).toBe(false);
    expect(shouldOpenConnectionInNewTab(perProtocol, "vnc")).toBe(true);

    const global = normalizeConnectionsOpenInNewTabSetting({
      enabled: true,
      protocols: { ssh: false, rdp: false, vnc: false },
    });
    expect(shouldOpenConnectionInNewTab(global, "ssh")).toBe(true);
    expect(shouldOpenConnectionInNewTab(global, "rdp")).toBe(true);
    expect(shouldOpenConnectionInNewTab(global, "vnc")).toBe(true);
  });

  it("reports the browser language until the user stores a choice", () => {
    expect(defaultLanguageFor(["ru-RU", "en-US"])).toBe("ru");
    expect(defaultLanguageFor(["en-GB", "ru-RU"])).toBe("en");
    expect(defaultLanguageFor(["de-DE"])).toBe("en");
    expect(defaultLanguageFor([undefined, ""])).toBe("en");
  });
});

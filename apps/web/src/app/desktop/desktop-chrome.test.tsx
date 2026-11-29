import { act, fireEvent, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { renderDesktopControl, unmountDesktopControl } from "./tooltip-controls";

const controls = { renderDesktopControl };

afterEach(() => {
  const dispose = (window as Window & { __PIPING_DESKTOP_SERVICE_CHROME_DISPOSE__?: () => void })
    .__PIPING_DESKTOP_SERVICE_CHROME_DISPOSE__;
  dispose?.();
  delete (window as Window & { __PIPING_DESKTOP_SERVICE_CHROME_DISPOSE__?: () => void })
    .__PIPING_DESKTOP_SERVICE_CHROME_DISPOSE__;
  for (const host of document.querySelectorAll("[data-desktop-control]")) {
    act(() => unmountDesktopControl(host));
  }
  document.body.replaceChildren();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("desktop chrome integration", () => {
  it("mounts bootstrap controls and invokes the window command", async () => {
    document.body.innerHTML = `<span data-desktop-control="menu"></span>
      <span data-desktop-control="minimize"></span>
      <span data-desktop-control="toggle-maximize"></span>
      <span data-desktop-control="close"></span>`;
    Object.assign(window, { PipingDesktopControls: controls });
    const invoke = vi.fn().mockResolvedValue("en");
    Object.assign(window, { __TAURI__: { core: { invoke } } });
    const chrome = await import("../../../../desktop/ui/chrome.js");
    await act(async () => { await chrome.initChrome(); });
    const close = screen.getByRole("button", { name: "Close" });
    expect(close).not.toHaveAttribute("title");
    fireEvent.click(close);
    expect(invoke).toHaveBeenCalledWith("close_window");
  });

  it("mounts service controls and retains the instance action", async () => {
    Object.assign(window, { PipingDesktopControls: controls });
    const invoke = vi.fn().mockResolvedValue(undefined);
    Object.assign(window, { __TAURI__: { core: { invoke } } });
    await act(async () => {
      await import("../../../../desktop/ui/desktop-menu.js");
      await import("../../../../desktop/ui/service-chrome.js");
      document.dispatchEvent(new Event("DOMContentLoaded"));
    });
    const context = screen.getByRole("button", { name: /Switch instance:/ });
    expect(context).not.toHaveAttribute("title");
    fireEvent.click(context);
    expect(invoke).toHaveBeenCalledWith("change_service_address", undefined);
  });

  it("stops pending mountTitlebar timers on pagehide before DOM teardown", async () => {
    vi.useFakeTimers();
    vi.resetModules();
    Object.assign(window, { PipingDesktopControls: controls });
    const invoke = vi.fn().mockResolvedValue(undefined);
    Object.assign(window, { __TAURI__: { core: { invoke } } });
    await act(async () => {
      await import("../../../../desktop/ui/desktop-menu.js");
      await import("../../../../desktop/ui/service-chrome.js");
    });
    expect(document.getElementById("piping-desktop-native-titlebar")).not.toBeNull();

    window.dispatchEvent(new Event("pagehide"));
    for (const host of document.querySelectorAll("[data-desktop-control]")) {
      act(() => unmountDesktopControl(host));
    }
    document.body.replaceChildren();

    act(() => {
      vi.advanceTimersByTime(6000);
    });
    expect(document.getElementById("piping-desktop-native-titlebar")).toBeNull();
  });
});

import { fireEvent, screen, waitFor } from "@testing-library/react";
import { render } from "@/test/pageChrome";
import { MemoryRouter } from "react-router";
import { afterEach, describe, expect, it, vi } from "vitest";
import "@/shared/i18n";

import McpAdminPage from "./McpAdminPage";
import { AllPermissions } from "@/test/permissions";
import { PermissionsContext } from "@/shared/auth/permissionsContext";
import type { PermissionsValue } from "@/shared/auth/permissionsContext";
import { notify } from "@/shared/lib/notifications";
vi.mock("@/shared/lib/notifications", () => ({ notify: vi.fn() }));

/** Entry-only capabilities, mirroring the server's exact UI entry decisions. */
function entryPermissions(entries: string[]): PermissionsValue {
  return {
    roles: [],
    userId: null,
    scopeKey: "test:permissions",
    isAdmin: false,
    can: (action, resource, scope) =>
      scope === "entry" && entries.includes(`${String(action)}:${String(resource)}`),
    canAny: () => false,
    hasRole: () => false,
  };
}

describe("McpAdminPage", () => {
  afterEach(() => { vi.unstubAllGlobals(); vi.clearAllMocks(); });
  it("links onboarding to token creation and exposes one page heading", () => {
    render(<MemoryRouter><AllPermissions><McpAdminPage /></AllPermissions></MemoryRouter>);
    expect(screen.getAllByRole("heading", { level: 1 })).toHaveLength(1);
    expect(screen.getByRole("link", { name: /create api token/i })).toHaveAttribute(
      "href", "/user/settings?create=token",
    );
    expect(screen.getByRole("link", { name: /mcp audit/i })).toHaveAttribute("href", "/audit-logs");
  });

  it("keeps onboarding and token help but hides the audit action without VIEW_AUDIT", () => {
    render(
      <MemoryRouter>
        <PermissionsContext.Provider value={entryPermissions([])}>
          <McpAdminPage />
        </PermissionsContext.Provider>
      </MemoryRouter>,
    );
    expect(screen.getAllByRole("heading", { level: 1 })).toHaveLength(1);
    expect(screen.queryByRole("link", { name: /mcp audit/i })).not.toBeInTheDocument();
    expect(screen.getByRole("link", { name: /create api token/i })).toHaveAttribute(
      "href", "/user/settings?create=token",
    );
    expect(screen.getByRole("link", { name: /documentation/i })).toBeInTheDocument();
  });

  it("does not report copy success when the clipboard rejects", async () => {
    const writeText = vi.fn().mockRejectedValue(new Error("Clipboard denied"));
    vi.stubGlobal("navigator", { clipboard: { writeText } });
    render(<MemoryRouter><AllPermissions><McpAdminPage /></AllPermissions></MemoryRouter>);
    fireEvent.click(screen.getAllByRole("button", { name: /copy/i })[0]!);
    await waitFor(() => expect(notify).toHaveBeenCalledWith("error", expect.any(String)));
    expect(notify).not.toHaveBeenCalledWith("success", expect.anything());
  });
});

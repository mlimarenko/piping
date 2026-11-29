import type { ReactNode } from "react";
import { render, screen } from "@testing-library/react";
import { MemoryRouter } from "react-router";
import { describe, expect, it, vi } from "vitest";
import "@/shared/i18n";
import { AllPermissions } from "@/test/permissions";
import { PermissionsContext } from "@/shared/auth/permissionsContext";
import { PageChromeProvider } from "@/shared/ui-shared/pageChromeContext";
import AccessControlWorkspace from "./AccessControlWorkspace";

vi.mock("@/features/access-control/components/access/AccessDataContext", () => ({
  AccessDataProvider: ({ children }: { children: ReactNode }) => <div data-testid="directory-data">{children}</div>,
}));
vi.mock("@/features/access-control/components/access/AccessRules", () => ({ default: () => <p>Access rules surface</p> }));
vi.mock("@/features/access-control/components/access/AccessDirectory", () => ({ default: () => <p>Directory surface</p> }));
vi.mock("@/features/access-control/components/access/AccessSSO", () => ({ default: () => <p>Instance SSO settings</p> }));
vi.mock("@/features/access-control/components/access/AccessCollectionBoundary", () => ({
  AccessCollectionBoundary: ({ children }: { children: ReactNode }) => children,
}));

function Workspace() {
  return <PageChromeProvider navigationToken="test"><AccessControlWorkspace /></PageChromeProvider>;
}

describe("SSO instance settings", () => {
  it("keeps the direct SSO destination separate from access and directory tabs", () => {
    render(<MemoryRouter initialEntries={["/access-control?tab=sso"]}>
      <AllPermissions><Workspace /></AllPermissions>
    </MemoryRouter>);
    expect(screen.getByText("Instance SSO settings")).toBeInTheDocument();
    expect(screen.queryByTestId("directory-data")).toBeNull();
    expect(screen.queryByRole("link", { name: "Access Rules" })).toBeNull();
    expect(screen.queryByRole("link", { name: "Directory" })).toBeNull();
  });

  it("does not duplicate instance SSO in the access workspace", () => {
    render(<MemoryRouter initialEntries={["/access-control?tab=access"]}>
      <AllPermissions><Workspace /></AllPermissions>
    </MemoryRouter>);
    expect(screen.getByText("Access rules surface")).toBeInTheDocument();
    expect(screen.getByRole("link", { name: "Directory" })).toBeInTheDocument();
    expect(screen.queryByRole("link", { name: "SSO" })).toBeNull();
    expect(screen.queryByText("Instance SSO settings")).toBeNull();
  });

  it("does not mount SSO configuration for a directory-only reader", () => {
    render(<MemoryRouter initialEntries={["/access-control?tab=sso"]}>
      <PermissionsContext.Provider value={{
        userId: null,
        scopeKey: "test:permissions",
        roles: [], isAdmin: false,
        can: (action, resource) => action === "READ" && resource === "USER",
        canAny: (resource, actions) => resource === "USER" && actions.includes("READ"),
        hasRole: () => false,
      }}><Workspace /></PermissionsContext.Provider>
    </MemoryRouter>);
    expect(screen.queryByText("Instance SSO settings")).toBeNull();
    expect(screen.queryByTestId("directory-data")).toBeNull();
  });

  it.each(["/access-control", "/access-control?tab=access", "/access-control?tab=directory", "/access-control?tab=sso-extra"])(
    "lands an SSO-only reader on their readable instance settings from %s",
    async path => {
      render(<MemoryRouter initialEntries={[path]}>
        <PermissionsContext.Provider value={{
          userId: null,
          scopeKey: "test:permissions",
          roles: [], isAdmin: false,
          can: (action, resource) => action === "READ" && resource === "KEYCLOAK",
          canAny: (resource, actions) => resource === "KEYCLOAK" && actions.includes("READ"),
          hasRole: () => false,
        }}><Workspace /></PermissionsContext.Provider>
      </MemoryRouter>);
      expect(await screen.findByText("Instance SSO settings")).toBeInTheDocument();
      expect(screen.queryByTestId("directory-data")).toBeNull();
      expect(screen.queryByText("Access rules surface")).toBeNull();
      expect(screen.queryByText("Directory surface")).toBeNull();
    },
  );

  it("does not load access catalogs when the reader has no readable surface", () => {
    render(<MemoryRouter initialEntries={["/access-control"]}>
      <PermissionsContext.Provider value={{
        userId: null,
        scopeKey: "test:permissions",
        roles: [], isAdmin: false, can: () => false, canAny: () => false, hasRole: () => false,
      }}><Workspace /></PermissionsContext.Provider>
    </MemoryRouter>);
    expect(screen.queryByTestId("directory-data")).toBeNull();
    expect(screen.queryByText("Access rules surface")).toBeNull();
    expect(screen.queryByText("Instance SSO settings")).toBeNull();
  });
});

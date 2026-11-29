import { useState } from "react";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { beforeEach, describe, expect, it, vi } from "vitest";
import "@/shared/i18n";
import { AllPermissions } from "@/test/permissions";
import { makePermissions } from "@/test/permissionsValue";
import { ApiError } from "@/shared/api/client";
import { PermissionsContext, type PermissionsValue } from "@/shared/auth/permissionsContext";

import NamedSecretField, {
  NamedSecretValue,
  useCredentialBindingGate,
  type CredentialBindingVerdict,
} from "./NamedSecretField";
import type * as SecretsApi from "@/features/automation-secrets/api";
import {
  AUTOMATION_SECRETS_QUERY_KEY,
  type AutomationSecret,
} from "@/features/automation-secrets/api";

const secretsMock = vi.hoisted(() => ({ listAutomationSecrets: vi.fn() }));
vi.mock("@/features/automation-secrets/api", async (importOriginal) => ({
  ...(await importOriginal<typeof SecretsApi>()),
  listAutomationSecrets: secretsMock.listAutomationSecrets,
}));

const REF = "11111111-1111-4111-8111-111111111111";

const secret: AutomationSecret = {
  id: REF,
  key: "alertmanager-token",
  description: "Alertmanager bearer token",
  has_value: true,
  is_masked: true,
  usage_count: 1,
  created_at: "2026-01-01T00:00:00Z",
};

function renderWithClient(
  ui: React.ReactNode,
  { canRead = true, seed }: { canRead?: boolean; seed?: AutomationSecret[] } = {},
) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  if (seed) client.setQueryData(AUTOMATION_SECRETS_QUERY_KEY, seed);
  const content = canRead ? <AllPermissions>{ui}</AllPermissions>
    : <PermissionsContext.Provider value={makePermissions(() => false)}>
      {ui}
    </PermissionsContext.Provider>;
  return render(<QueryClientProvider client={client}>{content}</QueryClientProvider>);
}

function FieldHarness({ initial = REF }: { initial?: string }) {
  const [value, setValue] = useState(initial);
  return <NamedSecretField id="named-secret" value={value} onChange={setValue} />;
}

function PermissionLossHarness() {
  const [canRead, setCanRead] = useState(true);
  const permissions = makePermissions(
    (action, resource) => canRead && action === "READ" && resource === "SECRET_VARIABLE",
  );
  return (
    <PermissionsContext.Provider value={permissions}>
      <button type="button" onClick={() => setCanRead(false)}>Lose read</button>
      <FieldHarness />
    </PermissionsContext.Provider>
  );
}

function GateButton({ onResult }: { onResult: (verdict: CredentialBindingVerdict) => void }) {
  const verify = useCredentialBindingGate();
  return (
    <button
      type="button"
      onClick={() => {
        void verify(REF, "33333333-3333-4333-8333-333333333333").then(onResult);
      }}
    >
      Check binding
    </button>
  );
}

function ScopeChangeGateHarness({
  onResult,
}: {
  onResult: (verdict: CredentialBindingVerdict) => void;
}) {
  const [scopeKey, setScopeKey] = useState("scope-a");
  const permissions: PermissionsValue = {
    roles: [],
    userId: "user-a",
    isAdmin: false,
    scopeKey,
    can: (action, resource) => action === "READ" && resource === "SECRET_VARIABLE",
    canAny: () => true,
    hasRole: () => false,
  };
  return (
    <PermissionsContext.Provider value={permissions}>
      <button type="button" onClick={() => setScopeKey("scope-b")}>Switch scope</button>
      <GateButton onResult={onResult} />
    </PermissionsContext.Provider>
  );
}

describe("NamedSecretField", () => {
  beforeEach(() => {
    secretsMock.listAutomationSecrets.mockReset();
  });

  it("shows the secret name and never the stored reference", async () => {
    secretsMock.listAutomationSecrets.mockResolvedValue([secret]);
    renderWithClient(<FieldHarness />);

    await waitFor(() => expect(secretsMock.listAutomationSecrets).toHaveBeenCalled());
    const picker = await screen.findByRole("combobox", {
      name: /named secret/i,
    });
    await waitFor(() => expect(picker).not.toBeDisabled());
    expect(picker).toHaveTextContent("alertmanager-token — Alertmanager bearer token");
    expect(screen.queryByText(REF)).not.toBeInTheDocument();
    expect(document.body.textContent).not.toContain(REF);
  });

  it("keeps the stored reference and hides removal when the catalog is denied", async () => {
    secretsMock.listAutomationSecrets.mockRejectedValue(new Error("403 forbidden"));
    renderWithClient(<FieldHarness />);

    expect(await screen.findByText("Failed to load")).toBeInTheDocument();
    const picker = await screen.findByRole("combobox", {
      name: /named secret/i,
    });
    expect(picker).toHaveTextContent("Unknown secret");
    expect(screen.queryByRole("button", { name: "Remove secret" })).not.toBeInTheDocument();
    expect(document.body.textContent).not.toContain(REF);
  });

  it("reports a deleted secret by name and only clears it through the explicit action", async () => {
    secretsMock.listAutomationSecrets.mockResolvedValue([]);
    renderWithClient(<FieldHarness />);

    await waitFor(() => expect(secretsMock.listAutomationSecrets).toHaveBeenCalled());
    expect((await screen.findAllByText("Unknown secret")).length).toBeGreaterThan(0);
    const picker = await screen.findByRole("combobox", {
      name: /named secret/i,
    });
    expect(picker).toHaveTextContent("Unknown secret");
    expect(screen.getByRole("button", { name: "Remove secret" })).toBeInTheDocument();
    expect(document.body.textContent).not.toContain(REF);
  });

  it("does not fetch names or expose the stored reference without read access", () => {
    renderWithClient(<FieldHarness />, { canRead: false });
    expect(screen.getByRole("combobox", { name: /named secret/i })).toBeDisabled();
    expect(screen.getByText("No access to the secret catalog")).toBeVisible();
    expect(screen.queryByRole("button", { name: "Remove secret" })).not.toBeInTheDocument();
    expect(document.body.textContent).not.toContain(REF);
    expect(secretsMock.listAutomationSecrets).not.toHaveBeenCalled();
  });

  it("locks and hides the confirmed list when READ is lost", async () => {
    secretsMock.listAutomationSecrets.mockResolvedValue([secret]);
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    render(<QueryClientProvider client={client}><PermissionLossHarness /></QueryClientProvider>);

    const picker = await screen.findByRole("combobox", { name: /named secret/i });
    await waitFor(() => expect(picker).toHaveTextContent("alertmanager-token"));

    fireEvent.click(screen.getByRole("button", { name: "Lose read" }));

    expect(picker).toBeDisabled();
    expect(screen.getByText("No access to the secret catalog")).toBeVisible();
    expect(screen.queryByText(/alertmanager-token/)).toBeNull();
  });

  it("never shows a warm cached name before the entering read confirms", async () => {    secretsMock.listAutomationSecrets.mockRejectedValue(
      new ApiError({ status: 403, message: "forbidden" }),
    );
    renderWithClient(<FieldHarness />, { seed: [secret] });

    expect(screen.queryByText(/alertmanager-token/)).toBeNull();
    expect(await screen.findByText("No access to the secret catalog")).toBeVisible();
    expect(screen.getByRole("combobox", { name: /named secret/i })).toBeDisabled();
    expect(screen.queryByText(/alertmanager-token/)).toBeNull();
  });

  it("revalidates the catalog when the chooser opens and hides a denied list", async () => {
    secretsMock.listAutomationSecrets
      .mockResolvedValueOnce([secret])
      .mockRejectedValueOnce(new ApiError({ status: 403, message: "revoked" }));
    renderWithClient(<FieldHarness />);

    const picker = await screen.findByRole("combobox", { name: /named secret/i });
    await waitFor(() => expect(picker).not.toBeDisabled());
    fireEvent.click(picker);

    await waitFor(() => expect(secretsMock.listAutomationSecrets).toHaveBeenCalledTimes(2));
    expect((await screen.findAllByText("No access to the secret catalog")).length).toBeGreaterThan(0);
    expect(screen.queryByText("alertmanager-token — Alertmanager bearer token")).toBeNull();
    expect(picker).toBeDisabled();
  });

  it("hides the confirmed list while the chooser revalidation is in flight", async () => {
    let resolveRefresh!: (value: AutomationSecret[]) => void;
    secretsMock.listAutomationSecrets
      .mockResolvedValueOnce([secret])
      .mockReturnValueOnce(new Promise<AutomationSecret[]>((resolve) => { resolveRefresh = resolve; }));
    renderWithClient(<FieldHarness />);

    const picker = await screen.findByRole("combobox", { name: /named secret/i });
    await waitFor(() => expect(picker).toHaveTextContent("alertmanager-token"));
    fireEvent.click(picker);

    await waitFor(() => expect(picker).toHaveTextContent("Loading..."));
    expect(screen.queryByText("alertmanager-token — Alertmanager bearer token")).toBeNull();

    await act(async () => {
      resolveRefresh([secret]);
      await Promise.resolve();
    });
    expect((await screen.findAllByText("alertmanager-token — Alertmanager bearer token")).length)
      .toBeGreaterThan(0);
  });
});

describe("NamedSecretValue", () => {
  beforeEach(() => {
    secretsMock.listAutomationSecrets.mockReset();
  });

  it("resolves the detail value to the secret name", async () => {
    secretsMock.listAutomationSecrets.mockResolvedValue([secret]);
    renderWithClient(<NamedSecretValue credentialRef={REF} />);

    expect(await screen.findByText("alertmanager-token")).toBeInTheDocument();
    expect(document.body.textContent).not.toContain(REF);
  });

  it("describes a failed catalog read without exposing the reference", async () => {
    secretsMock.listAutomationSecrets.mockRejectedValue(new Error("network down"));
    renderWithClient(<NamedSecretValue credentialRef={REF} />);

    expect(await screen.findByText("Failed to load")).toBeInTheDocument();
    expect(document.body.textContent).not.toContain(REF);
  });

  it("does not show a warm cached name on entering after a 403", async () => {
    secretsMock.listAutomationSecrets.mockRejectedValue(
      new ApiError({ status: 403, message: "forbidden" }),
    );
    renderWithClient(<NamedSecretValue credentialRef={REF} />, { seed: [secret] });

    expect(await screen.findByText("No access to the secret catalog")).toBeInTheDocument();
    expect(screen.queryByText("alertmanager-token")).toBeNull();
    expect(document.body.textContent).not.toContain(REF);
  });
});

describe("useCredentialBindingGate", () => {
  beforeEach(() => {
    secretsMock.listAutomationSecrets.mockReset();
  });

  it("rejects a changed binding when the authorization scope changes before the read returns", async () => {
    let resolveRead!: (value: AutomationSecret[]) => void;
    secretsMock.listAutomationSecrets.mockReturnValue(
      new Promise<AutomationSecret[]>((resolve) => { resolveRead = resolve; }),
    );
    const onResult = vi.fn();
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    render(
      <QueryClientProvider client={client}>
        <ScopeChangeGateHarness onResult={onResult} />
      </QueryClientProvider>,
    );

    fireEvent.click(screen.getByRole("button", { name: "Check binding" }));
    await waitFor(() => expect(secretsMock.listAutomationSecrets).toHaveBeenCalledTimes(1));
    fireEvent.click(screen.getByRole("button", { name: "Switch scope" }));

    await act(async () => {
      resolveRead([secret, {
        id: "33333333-3333-4333-8333-333333333333",
        key: "rotated-token",
        description: "Rotated bearer token",
        has_value: true,
        is_masked: true,
        usage_count: 0,
        created_at: "2026-01-01T00:00:00Z",
      }]);
      await Promise.resolve();
    });

    await waitFor(() => expect(onResult).toHaveBeenCalled());
    expect(onResult).toHaveBeenCalledWith("denied");
  });
});

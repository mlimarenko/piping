import { describe, expect, it, vi, beforeEach } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter } from "react-router";
import BgpSessionsSection from "./BgpSessionsSection";
import {
  bgpSessionPayloadFromDraft,
  draftFromBgpSession,
  switchBgpSessionMode,
  validateBgpSessionDraft,
  type BgpSessionEntry,
} from "../../bgpSessions";
import type { Resource } from "@/shared/api/types";

const listBgpSessionsMock = vi.fn();
const createBgpSessionMock = vi.fn();
const updateBgpSessionMock = vi.fn();
const deleteBgpSessionMock = vi.fn();

vi.mock("../../bgpSessions", async (importOriginal) => {
  const actual = await importOriginal<Record<string, unknown>>();
  return {
    ...actual,
    listBgpSessions: (...args: unknown[]) => listBgpSessionsMock(...args),
    createBgpSession: (...args: unknown[]) => createBgpSessionMock(...args),
    updateBgpSession: (...args: unknown[]) => updateBgpSessionMock(...args),
    deleteBgpSession: (...args: unknown[]) => deleteBgpSessionMock(...args),
  };
});

vi.mock("@/shared/auth/permissionsContext", () => ({
  usePermissions: () => ({
    can: () => true,
  }),
}));

const sampleResource: Resource = {
  id: "11111111-1111-4111-8111-111111111111",
  name: "edge-rtr-01",
  type: "device",
  status: "active",
  description: "",
};

const staticSession: BgpSessionEntry = {
  id: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
  name: "upstream-static-v4",
  status: "active",
  mode: "static",
  address_family: "ipv4_unicast",
  local_device_id: sampleResource.id,
  local_vm_id: null,
  local_asn_id: "22222222-2222-4222-8222-222222222222",
  remote_asn_id: "33333333-3333-4333-8333-333333333333",
  local_ip_id: "44444444-4444-4444-8444-444444444444",
  remote_ip_id: "55555555-5555-4555-8555-555555555555",
  remote_prefix_id: null,
  description: "Primary transit",
  comments: "",
  created_at: "2026-11-22T00:00:00Z",
  updated_at: "2026-11-22T00:00:00Z",
};

const listenPrefixSession: BgpSessionEntry = {
  id: "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
  name: "ix-dynamic-v6",
  status: "draft",
  mode: "listen_prefix",
  address_family: "ipv6_unicast",
  local_device_id: sampleResource.id,
  local_vm_id: null,
  local_asn_id: "22222222-2222-4222-8222-222222222222",
  remote_asn_id: "66666666-6666-4666-8666-666666666666",
  local_ip_id: "77777777-7777-4777-8777-777777777777",
  remote_ip_id: null,
  remote_prefix_id: "88888888-8888-4888-8888-888888888888",
  description: "Route-server listen range",
  comments: "",
  created_at: "2026-11-22T00:00:00Z",
  updated_at: "2026-11-22T00:00:00Z",
};

function renderSection() {
  const queryClient = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  return render(
    <QueryClientProvider client={queryClient}>
      <MemoryRouter>
        <BgpSessionsSection entity="Devices" resource={sampleResource} />
      </MemoryRouter>
    </QueryClientProvider>,
  );
}

describe("bgpSessions helpers", () => {
  it("clears remote_ip_id when switching static -> listen_prefix while preserving unrelated fields", () => {
    const initial = draftFromBgpSession(staticSession);
    const transitioned = switchBgpSessionMode(initial, "listen_prefix");
    expect(transitioned.mode).toBe("listen_prefix");
    expect(transitioned.remote_ip_id).toBe("");
    expect(transitioned.name).toBe(staticSession.name);
    expect(transitioned.description).toBe("Primary transit");
    expect(transitioned.local_asn_id).toBe(staticSession.local_asn_id);
  });

  it("rejects simultaneous remote_ip_id and remote_prefix_id", () => {
    const draft = {
      ...draftFromBgpSession(staticSession),
      remote_prefix_id: "88888888-8888-4888-8888-888888888888",
    };
    expect(validateBgpSessionDraft(draft)).toMatch(/forbids a remote prefix/i);
  });

  it("produces mutually exclusive payload for listen_prefix mode", () => {
    const payload = bgpSessionPayloadFromDraft(
      draftFromBgpSession(listenPrefixSession),
    );
    expect(payload.mode).toBe("listen_prefix");
    expect(payload.remote_ip_id).toBeNull();
    expect(payload.remote_prefix_id).toBe(listenPrefixSession.remote_prefix_id);
  });
});

describe("BgpSessionsSection", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    listBgpSessionsMock.mockResolvedValue([staticSession, listenPrefixSession]);
    updateBgpSessionMock.mockResolvedValue({
      ...staticSession,
      mode: "listen_prefix",
      remote_ip_id: null,
      remote_prefix_id: "99999999-9999-4999-8999-999999999999",
    });
  });

  it("renders static and listen_prefix sessions and supports explicit static -> listen_prefix edit transition", async () => {
    renderSection();

    expect(await screen.findByText("upstream-static-v4")).toBeInTheDocument();
    expect(screen.getByText("ix-dynamic-v6")).toBeInTheDocument();
    expect(screen.getByText("Static")).toBeInTheDocument();
    expect(screen.getAllByText("Listen prefix").length).toBeGreaterThanOrEqual(2);

    fireEvent.click(screen.getByRole("button", { name: "Edit upstream-static-v4" }));
    fireEvent.change(screen.getByLabelText("BGP session mode"), {
      target: { value: "listen_prefix" },
    });

    const prefixInput = screen.getByPlaceholderText("Remote Prefix UUID");
    fireEvent.change(prefixInput, {
      target: { value: "99999999-9999-4999-8999-999999999999" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Save changes" }));

    await waitFor(() => {
      expect(updateBgpSessionMock).toHaveBeenCalledWith(
        staticSession.id,
        expect.objectContaining({
          mode: "listen_prefix",
          remote_ip_id: null,
          remote_prefix_id: "99999999-9999-4999-8999-999999999999",
          description: "Primary transit",
        }),
      );
    });
  });
});

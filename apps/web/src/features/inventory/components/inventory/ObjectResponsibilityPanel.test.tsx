import { describe, expect, it, vi, beforeEach } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import ObjectResponsibilityPanel from "./ObjectResponsibilityPanel";

const getObjectResponsibilityMock = vi.fn();
const setObjectOwnerMock = vi.fn();
const addObjectContactMock = vi.fn();

vi.mock("../../objectResponsibility", () => ({
  getObjectResponsibility: (...args: unknown[]) =>
    getObjectResponsibilityMock(...args),
  setObjectOwner: (...args: unknown[]) => setObjectOwnerMock(...args),
  addObjectContact: (...args: unknown[]) => addObjectContactMock(...args),
  deleteObjectContact: vi.fn(),
}));

vi.mock("@/shared/auth/permissionsContext", () => ({
  usePermissions: () => ({
    can: () => true,
  }),
}));

function renderPanel() {
  const queryClient = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  return render(
    <QueryClientProvider client={queryClient}>
      <ObjectResponsibilityPanel
        objectType="dcim.device"
        objectId="11111111-1111-4111-8111-111111111111"
      />
    </QueryClientProvider>,
  );
}

describe("ObjectResponsibilityPanel", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    getObjectResponsibilityMock.mockResolvedValue({
      object_type: "dcim.device",
      object_id: "11111111-1111-4111-8111-111111111111",
      supports_owner: true,
      owner: {
        id: "22222222-2222-4222-8222-222222222222",
        name: "NetOps Team",
        description: "Core network operations",
        group_id: "33333333-3333-4333-8333-333333333333",
        group_name: "Infrastructure",
      },
      contacts: [
        {
          id: "44444444-4444-4444-8444-444444444444",
          contact_id: "55555555-5555-4555-8555-555555555555",
          contact_name: "Elena Petrova",
          contact_email: "elena@example.com",
          role_id: "66666666-6666-4666-8666-666666666666",
          role_name: "On-Call",
          priority: "primary",
        },
      ],
    });
    setObjectOwnerMock.mockResolvedValue({
      object_type: "dcim.device",
      object_id: "11111111-1111-4111-8111-111111111111",
      supports_owner: true,
      owner: null,
      contacts: [],
    });
    addObjectContactMock.mockResolvedValue({
      id: "77777777-7777-4777-8777-777777777777",
      contact_id: "88888888-8888-4888-8888-888888888888",
      contact_name: "Ivan",
      contact_email: "ivan@example.com",
      role_id: null,
      role_name: null,
      priority: "secondary",
    });
  });

  it("renders owner/group and contacts and allows changing owner and assigning contacts", async () => {
    renderPanel();

    expect(await screen.findByText("NetOps Team")).toBeInTheDocument();
    expect(screen.getByText("Infrastructure")).toBeInTheDocument();
    expect(screen.getByText("Elena Petrova")).toBeInTheDocument();
    expect(screen.getByText("On-Call")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Change owner" }));
    fireEvent.change(screen.getByLabelText("Owner ID"), {
      target: { value: "" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Save owner" }));

    await waitFor(() => {
      expect(setObjectOwnerMock).toHaveBeenCalledWith({
        object_type: "dcim.device",
        object_id: "11111111-1111-4111-8111-111111111111",
        owner_id: null,
      });
    });

    fireEvent.click(screen.getByRole("button", { name: "Assign contact" }));
    fireEvent.change(screen.getByPlaceholderText("Contact UUID"), {
      target: { value: "88888888-8888-4888-8888-888888888888" },
    });
    fireEvent.change(screen.getByLabelText("Contact priority"), {
      target: { value: "secondary" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Save contact" }));

    await waitFor(() => {
      expect(addObjectContactMock).toHaveBeenCalledWith({
        object_type: "dcim.device",
        object_id: "11111111-1111-4111-8111-111111111111",
        contact_id: "88888888-8888-4888-8888-888888888888",
        role_id: null,
        priority: "secondary",
      });
    });
  });
});

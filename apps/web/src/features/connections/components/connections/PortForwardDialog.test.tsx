import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { beforeEach, expect, it, vi } from "vitest";
import i18n from "@/shared/i18n";
import type { LiveSession } from "../../ConnectionsWorkspace";
import type { PortForward } from "../../port-forward-api";
import PortForwardDialog from "./PortForwardDialog";

const mocks = vi.hoisted(() => ({
  desktop: true, listPortForwards: vi.fn(), openPortForward: vi.fn(), closePortForward: vi.fn(),
}));
vi.mock("@/app/desktop/runtime", () => ({ isPipingDesktopShell: () => mocks.desktop }));
vi.mock("../../port-forward-api", () => mocks);

const session = { id: "session-1", hostId: "host-1", hostName: "SSH target", protocol: "ssh", status: "connected" } as LiveSession;
const forward: PortForward = {
  id: "forward-1", sessionId: "session-1", localHost: "127.0.0.1", localPort: 34567,
  remoteHost: "127.0.0.1", remotePort: 5432, status: "active",
};

beforeEach(async () => {
  await i18n.changeLanguage("en");
  mocks.desktop = true;
  mocks.listPortForwards.mockReset().mockResolvedValue([]);
  mocks.openPortForward.mockReset().mockResolvedValue(forward);
  mocks.closePortForward.mockReset().mockResolvedValue(undefined);
});

function mount(current = session) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  render(<QueryClientProvider client={client}><PortForwardDialog session={current} open onOpenChange={vi.fn()} /></QueryClientProvider>);
}

it("starts a local tunnel, displays its actual address and stops it", async () => {
  mount();
  await screen.findByText("No forwarded ports yet");
  fireEvent.change(screen.getByRole("spinbutton", { name: "Destination port" }), { target: { value: "5432" } });
  mocks.listPortForwards.mockResolvedValue([forward]);
  fireEvent.click(screen.getByRole("button", { name: "Forward port" }));
  await waitFor(() => expect(mocks.openPortForward).toHaveBeenCalledWith("session-1", "127.0.0.1", 5432, 0));
  expect(await screen.findByText("127.0.0.1:34567")).toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: "Stop forwarding port 34567" }));
  await waitFor(() => expect(mocks.closePortForward).toHaveBeenCalledWith("forward-1", expect.anything()));
});

it("explains the desktop requirement without requesting a ticket in a browser", () => {
  mocks.desktop = false;
  mount();
  expect(screen.getByText("Port forwarding is available in Piping Desktop.")).toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "Forward port" })).not.toBeInTheDocument();
  expect(mocks.listPortForwards).not.toHaveBeenCalled();
  expect(mocks.openPortForward).not.toHaveBeenCalled();
});

it("requires an active SSH session and only shows its own tunnels", async () => {
  mocks.listPortForwards.mockResolvedValue([{ ...forward, sessionId: "other-session" }]);
  mount({ ...session, status: "disconnected" });
  await screen.findByText("No forwarded ports yet");
  expect(screen.getByRole("button", { name: "Forward port" })).toBeDisabled();
  expect(screen.queryByText("127.0.0.1:34567")).not.toBeInTheDocument();
});

it("shows a safe error and permits retry without echoing a native credential error", async () => {
  mocks.openPortForward.mockRejectedValue(new Error("private credential data"));
  mount();
  await screen.findByText("No forwarded ports yet");
  fireEvent.change(screen.getByRole("spinbutton", { name: "Destination port" }), { target: { value: "5432" } });
  fireEvent.click(screen.getByRole("button", { name: "Forward port" }));
  expect(await screen.findByRole("alert")).toHaveTextContent("Could not forward the port");
  expect(screen.queryByText(/private credential data/)).not.toBeInTheDocument();
  expect(screen.getByRole("button", { name: "Forward port" })).toBeEnabled();
});

it("reports a failed stream without leaking its raw error or claiming the listener stopped", async () => {
  mocks.listPortForwards.mockResolvedValue([{ ...forward, error: "private peer diagnostics" }]);
  mount();
  expect(await screen.findByRole("alert")).toHaveTextContent("Port forwarding is still active");
  expect(screen.getByText("Active")).toBeInTheDocument();
  expect(screen.queryByText("private peer diagnostics")).not.toBeInTheDocument();
});

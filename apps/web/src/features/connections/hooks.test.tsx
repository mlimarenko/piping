import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act, render, screen, waitFor } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import {
  connectionLaunchOptionsQueryKey,
  prefetchConnectionLaunchOptions,
  useConnectionLaunchOptions,
  fetchCurrentConnectionLaunchOptions,
} from "./hooks";
import QuickAccessButtons from "./components/connections/QuickAccessButtons";
import ConnectButtons from "./components/connections/ConnectButtons";
import { DEFAULT_TREE_CONFIG } from "@/shared/settings/treeConfig";
import "@/shared/i18n";
import type { ConnectionLaunchOptions, ConnectionTarget } from "@/shared/api/types";
import { fireEvent } from "@testing-library/react";
vi.mock("@/shared/auth/permissionsContext", () => ({ usePermissions: () => ({ can: () => true }) }));

const fetchOptions = vi.hoisted(() => vi.fn());
vi.mock("@/features/connections/api", () => ({ getConnectionLaunchOptions: fetchOptions }));

const target = { id: "A", name: "host" } as ConnectionTarget;
function personalOptions(entryId: string): ConnectionLaunchOptions {
  return { hostId: "A", protocols: [{ protocol: "ssh", render: "buttons", accounts: [
    { entryId, kind: "personal", label: entryId, username: "me", source: {}, isDefault: true, requiresInput: false },
  ] }] };
}

it("revalidates through the canonical owner before launching the primary", async () => {
  fetchOptions.mockReset();
  fetchOptions.mockResolvedValue(personalOptions("current"));
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const onConnect = vi.fn();
  render(<QueryClientProvider client={client}><QuickAccessButtons host={target} config={{ ...DEFAULT_TREE_CONFIG.quickAccess, protocols: ["ssh"] }} intentStartedAt={1} onConnect={onConnect} /></QueryClientProvider>);
  const primary = await screen.findByRole("button", { name: "Connect" });
  expect(fetchOptions).toHaveBeenCalledTimes(1);
  fireEvent.click(primary);
  await waitFor(() => expect(onConnect).toHaveBeenCalledExactlyOnceWith(target, "ssh", "current", "me"));
  expect(fetchOptions).toHaveBeenCalledTimes(2);
  expect(screen.queryByRole("menu")).not.toBeInTheDocument();
});

it("does not switch the clicked account when revalidation returns a different default", async () => {
  fetchOptions.mockReset();
  fetchOptions.mockResolvedValue(personalOptions("new-default"));
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  client.setQueryData(connectionLaunchOptionsQueryKey("A"), personalOptions("old-default"));
  const onConnect = vi.fn();
  render(<QueryClientProvider client={client}><QuickAccessButtons host={target} config={{ ...DEFAULT_TREE_CONFIG.quickAccess, protocols: ["ssh"] }} intentStartedAt={1} onConnect={onConnect} /></QueryClientProvider>);
  const primary = await screen.findByRole("button", { name: "Connect" });
  fireEvent.click(primary);
  await waitFor(() => {
    expect(fetchOptions).toHaveBeenCalledOnce();
    expect(client.getQueryData(connectionLaunchOptionsQueryKey("A"))).toEqual(personalOptions("new-default"));
    expect(screen.getByRole("button", { name: "Connect" })).toBeEnabled();
  }, { timeout: 1500 });
  expect(onConnect).not.toHaveBeenCalled();
});

it("does not use the fresh cached value if current-default resolution fails", async () => {
  fetchOptions.mockReset();
  fetchOptions.mockRejectedValue(new Error("Unavailable"));
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  client.setQueryData(connectionLaunchOptionsQueryKey("A"), personalOptions("old-default"));
  await expect(fetchCurrentConnectionLaunchOptions(client, "A")).rejects.toThrow("Unavailable");
  expect(client.getQueryData(connectionLaunchOptionsQueryKey("A"))).toEqual(personalOptions("old-default"));
});

it("refreshes the preferred inspector account before automatically dispatching it", async () => {
  fetchOptions.mockReset();
  fetchOptions.mockResolvedValue(personalOptions("new-default"));
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  client.setQueryData(connectionLaunchOptionsQueryKey("A"), personalOptions("old-default"));
  const onConnect = vi.fn();
  render(<QueryClientProvider client={client}><ConnectButtons host={target} onConnect={onConnect} /></QueryClientProvider>);
  fireEvent.click(screen.getByRole("button", { name: "SSH old-default" }));
  await waitFor(() => expect(onConnect).toHaveBeenCalledExactlyOnceWith(target, "ssh", "new-default", "me"));
});

it("completes only the missing personal username through the existing inspector challenge", async () => {
  fetchOptions.mockReset();
  const options = personalOptions("personal");
  options.protocols[0]!.accounts[0] = { ...options.protocols[0]!.accounts[0]!, username: undefined, requiresInput: true, usernameOnly: true };
  fetchOptions.mockResolvedValue(options);
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const onConnect = vi.fn();
  const onOpenAdHoc = vi.fn();
  render(<QueryClientProvider client={client}><ConnectButtons host={target} onConnect={onConnect} onOpenAdHoc={onOpenAdHoc} /></QueryClientProvider>);
  fireEvent.click(await screen.findByRole("button", { name: "SSH personal" }));
  await waitFor(() => expect(onOpenAdHoc).toHaveBeenCalledWith(expect.objectContaining({
    account: expect.objectContaining({ entryId: "personal", usernameOnly: true }),
  })));
  expect(onConnect).not.toHaveBeenCalled();
});
function Observer({ id, enabled = true }: { id: string; enabled?: boolean }) {
  const query = useConnectionLaunchOptions(id, { enabled });
  return <span>{id}:{query.data?.hostId ?? "pending"}</span>;
}

it("aborts an abandoned target even while an uninterested row remains mounted", async () => {
  const signals = new Map<string, AbortSignal>();
  fetchOptions.mockImplementation((id: string, signal: AbortSignal) => {
    signals.set(id, signal);
    return new Promise(() => {});
  });
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const view = render(<QueryClientProvider client={client}><Observer id="A" enabled={false} /><Observer id="A" /></QueryClientProvider>);
  await waitFor(() => expect(signals.has("A")).toBe(true));
  view.rerender(<QueryClientProvider client={client}><Observer id="A" enabled={false} /><Observer id="B" /></QueryClientProvider>);
  await waitFor(() => expect(signals.get("A")?.aborted).toBe(true));
  expect(screen.getByText("B:pending")).toBeInTheDocument();
  expect(signals.get("B")?.aborted).toBe(false);
});

it("deduplicates an actively shared target without cancelling an interested consumer", async () => {
  fetchOptions.mockReset();
  let signal: AbortSignal | undefined;
  fetchOptions.mockImplementation((id: string, current: AbortSignal) => {
    if (id === "A") signal = current;
    return new Promise(() => {});
  });
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const view = render(<QueryClientProvider client={client}><Observer id="A" /><Observer id="A" /></QueryClientProvider>);
  await waitFor(() => expect(fetchOptions).toHaveBeenCalledTimes(1));
  view.rerender(<QueryClientProvider client={client}><Observer id="A" /><Observer id="B" /></QueryClientProvider>);
  await waitFor(() => expect(fetchOptions).toHaveBeenCalledTimes(2));
  expect(signal?.aborted).toBe(false);
});

it("shares a selection prefetch with the inspector observer instead of fetching twice", async () => {
  fetchOptions.mockReset();
  let resolve!: (value: { hostId: string; protocols: [] }) => void;
  fetchOptions.mockImplementation(() => new Promise((done) => { resolve = done; }));
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });

  const prefetched = prefetchConnectionLaunchOptions(client, "A");
  const view = render(<QueryClientProvider client={client}><Observer id="A" /></QueryClientProvider>);
  await waitFor(() => expect(fetchOptions).toHaveBeenCalledTimes(1));

  await act(async () => {
    resolve({ hostId: "A", protocols: [] });
    await prefetched;
  });

  expect(await screen.findByText("A:A")).toBeInTheDocument();
  expect(fetchOptions).toHaveBeenCalledTimes(1);
  expect(client.getQueryData(connectionLaunchOptionsQueryKey("A"))).toEqual({ hostId: "A", protocols: [] });
  view.unmount();
});

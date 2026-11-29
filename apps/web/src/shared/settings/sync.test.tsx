import { QueryClient, QueryClientProvider, useQuery } from "@tanstack/react-query";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type * as SettingsApi from "./api";
import { useAdminSettingDefaults, useSetting } from "./hooks";
import { useSettingsSync } from "./sync";

const api = vi.hoisted(() => ({ fetch: vi.fn(), put: vi.fn(), remove: vi.fn(), adminPut: vi.fn(), adminRemove: vi.fn() }));
vi.mock("./api", async original => ({
  ...(await original<typeof SettingsApi>()),
  fetchEffectiveSetting: api.fetch,
  upsertUserSetting: api.put,
  deleteUserSetting: api.remove,
  upsertAdminSettingDefault: api.adminPut,
  deleteAdminSettingDefault: api.adminRemove,
}));

const key = "app.theme";
let value: "dark" | "light";
function Tab({ name, admin = false }: { name: string; admin?: boolean }) {
  useSettingsSync();
  const setting = useSetting<{ mode: string }>(key, { mode: "light" });
  const defaults = useAdminSettingDefaults({ enabled: false });
  const assistant = useQuery({
    queryKey: ["assistant", "bootstrap"],
    queryFn: () => Promise.resolve(value),
    staleTime: Infinity,
    enabled: admin,
  });
  return <>
    <output data-testid={`${name}-theme`}>{setting.value.mode}</output>
    <output data-testid={`${name}-assistant`}>{assistant.data}</output>
    <button onClick={() => { void setting.setValue({ mode: "dark" }); }}>{name} save</button>
    <button onClick={() => { void setting.resetValue(); }}>{name} reset</button>
    <button onClick={() => { void defaults.upsertDefaultAsync({ key: "assistant.instance.model", value: "model" }).catch(() => undefined); }}>{name} admin save</button>
    <button onClick={() => { void defaults.deleteDefaultAsync("assistant.instance.model").catch(() => undefined); }}>{name} admin reset</button>
  </>;
}

function client(userId: string) {
  const qc = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: Infinity }, mutations: { retry: false } } });
  qc.setQueryData(["auth", "me"], { id: userId });
  qc.setQueryData(["settings", "effective", key], { key, value: { mode: "light" }, source: "instance", instance_value: { mode: "light" } });
  return qc;
}

describe("cross-tab settings synchronization", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    value = "light";
    api.fetch.mockImplementation(() => Promise.resolve({ key, value: { mode: value }, source: "user", instance_value: { mode: "light" } }));
    api.put.mockImplementation(() => { value = "dark"; return Promise.resolve(); });
    api.remove.mockImplementation(() => { value = "light"; return Promise.resolve(); });
    api.adminPut.mockImplementation((_key: string, next: unknown) => Promise.resolve({ key: "assistant.instance.model", value: next }));
    api.adminRemove.mockResolvedValue(undefined);
  });

  it("refreshes a same-user effective consumer after save and reset but not a different user", async () => {
    const first = client("alice");
    const second = client("alice");
    const other = client("bob");
    render(<>
      <QueryClientProvider client={first}><Tab name="first" /></QueryClientProvider>
      <QueryClientProvider client={second}><Tab name="second" /></QueryClientProvider>
      <QueryClientProvider client={other}><Tab name="other" /></QueryClientProvider>
    </>);
    fireEvent.click(screen.getByRole("button", { name: "first save" }));
    await waitFor(() => expect(screen.getByTestId("second-theme")).toHaveTextContent("dark"));
    expect(screen.getByTestId("other-theme")).toHaveTextContent("light");
    fireEvent.click(screen.getByRole("button", { name: "first reset" }));
    await waitFor(() => expect(screen.getByTestId("second-theme")).toHaveTextContent("light"));
    expect(screen.getByTestId("other-theme")).toHaveTextContent("light");
  });

  it("publishes only the key and scope, never a setting value", async () => {
    const observer = new BroadcastChannel("piping.settings.changed.v1");
    try {
      const notice = new Promise<unknown>(resolve => { observer.onmessage = event => resolve(event.data); });
      const first = client("alice");
      render(<QueryClientProvider client={first}><Tab name="first" /></QueryClientProvider>);
      fireEvent.click(screen.getByRole("button", { name: "first save" }));
      expect(await notice).toEqual({ version: 1, scope: "user", userId: "alice", key });
    } finally {
      observer.close();
    }
  });

  it("refreshes mounted assistant bootstrap across identities for instance mutations", async () => {
    const first = client("alice");
    const other = client("bob");
    render(<>
      <QueryClientProvider client={first}><Tab name="first" /></QueryClientProvider>
      <QueryClientProvider client={other}><Tab name="other" admin /></QueryClientProvider>
    </>);
    await waitFor(() => expect(screen.getByTestId("other-assistant")).toHaveTextContent("light"));
    value = "dark";
    fireEvent.click(screen.getByRole("button", { name: "first admin save" }));
    await waitFor(() => expect(screen.getByTestId("other-assistant")).toHaveTextContent("dark"));
    value = "light";
    fireEvent.click(screen.getByRole("button", { name: "first admin reset" }));
    await waitFor(() => expect(screen.getByTestId("other-assistant")).toHaveTextContent("light"));
  });

  it("does not refresh another client after a failed or stale-identity write", async () => {
    const first = client("alice");
    const second = client("alice");
    let fail!: (error: Error) => void;
    api.put.mockImplementation(() => new Promise<void>((_, reject) => { fail = reject; }));
    render(<>
      <QueryClientProvider client={first}><Tab name="first" /></QueryClientProvider>
      <QueryClientProvider client={second}><Tab name="second" /></QueryClientProvider>
    </>);
    fireEvent.click(screen.getByRole("button", { name: "first save" }));
    await waitFor(() => expect(api.put).toHaveBeenCalledTimes(1));
    act(() => { first.setQueryData(["auth", "me"], { id: "bob" }); });
    await act(async () => { fail(new Error("failed")); await Promise.resolve(); });
    expect(screen.getByTestId("second-theme")).toHaveTextContent("light");
    expect(api.fetch).not.toHaveBeenCalled();
  });

  it("does not signal a failed write for the current identity", async () => {
    const first = client("alice");
    const second = client("alice");
    api.put.mockRejectedValue(new Error("failed"));
    const invalidations = vi.spyOn(second, "invalidateQueries");
    render(<>
      <QueryClientProvider client={first}><Tab name="first" /></QueryClientProvider>
      <QueryClientProvider client={second}><Tab name="second" /></QueryClientProvider>
    </>);
    fireEvent.click(screen.getByRole("button", { name: "first save" }));
    await waitFor(() => expect(api.fetch).toHaveBeenCalled());
    expect(screen.getByTestId("second-theme")).toHaveTextContent("light");
    expect(invalidations).not.toHaveBeenCalled();
  });

  it("does not signal a successful response after the sender changes identity", async () => {
    const first = client("alice");
    const second = client("alice");
    let finish!: () => void;
    api.put.mockImplementation(() => new Promise<void>(resolve => { finish = resolve; }));
    const invalidations = vi.spyOn(second, "invalidateQueries");
    render(<>
      <QueryClientProvider client={first}><Tab name="first" /></QueryClientProvider>
      <QueryClientProvider client={second}><Tab name="second" /></QueryClientProvider>
    </>);
    fireEvent.click(screen.getByRole("button", { name: "first save" }));
    await waitFor(() => expect(api.put).toHaveBeenCalledTimes(1));
    act(() => { first.setQueryData(["auth", "me"], { id: "bob" }); });
    value = "dark";
    await act(async () => { finish(); await Promise.resolve(); });
    expect(screen.getByTestId("second-theme")).toHaveTextContent("light");
    expect(invalidations).not.toHaveBeenCalled();
  });

  it("does not signal an old administrator's completed mutation after identity change", async () => {
    const first = client("alice");
    const second = client("bob");
    let finish!: (result: { key: string; value: string }) => void;
    api.adminPut.mockImplementation(() => new Promise(resolve => { finish = resolve; }));
    const invalidations = vi.spyOn(second, "invalidateQueries");
    render(<>
      <QueryClientProvider client={first}><Tab name="first" /></QueryClientProvider>
      <QueryClientProvider client={second}><Tab name="second" admin /></QueryClientProvider>
    </>);
    await waitFor(() => expect(screen.getByTestId("second-assistant")).toHaveTextContent("light"));
    fireEvent.click(screen.getByRole("button", { name: "first admin save" }));
    await waitFor(() => expect(api.adminPut).toHaveBeenCalledTimes(1));
    act(() => { first.setQueryData(["auth", "me"], { id: "charlie" }); });
    value = "dark";
    await act(async () => { finish({ key: "assistant.instance.model", value: "model" }); await Promise.resolve(); });
    expect(screen.getByTestId("second-assistant")).toHaveTextContent("light");
    expect(invalidations).not.toHaveBeenCalled();
  });

  it("does not signal a failed instance mutation", async () => {
    const first = client("alice");
    const second = client("bob");
    api.adminPut.mockRejectedValue(new Error("failed"));
    const invalidations = vi.spyOn(second, "invalidateQueries");
    render(<>
      <QueryClientProvider client={first}><Tab name="first" /></QueryClientProvider>
      <QueryClientProvider client={second}><Tab name="second" admin /></QueryClientProvider>
    </>);
    await waitFor(() => expect(screen.getByTestId("second-assistant")).toHaveTextContent("light"));
    fireEvent.click(screen.getByRole("button", { name: "first admin save" }));
    await waitFor(() => expect(api.adminPut).toHaveBeenCalledTimes(1));
    expect(screen.getByTestId("second-assistant")).toHaveTextContent("light");
    expect(invalidations).not.toHaveBeenCalled();
  });
});

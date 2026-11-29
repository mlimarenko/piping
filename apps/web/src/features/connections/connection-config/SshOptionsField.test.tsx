import { useState } from "react";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { beforeEach, expect, it, vi } from "vitest";
import i18n from "@/shared/i18n";
import SshOptionsField from "./SshOptionsField";
import type { ConnConfSessionOptions, SshOptionSpec } from "./api";
import type * as Api from "./api";

const mocks = vi.hoisted(() => ({ listSshOptions: vi.fn() }));
vi.mock("./api", async original => ({ ...await original<typeof Api>(), ...mocks }));

const specs: SshOptionSpec[] = [
  { keyword: "ServerAliveInterval", category: "network", kind: "integer", choices: [], minimum: 0, maximum: 86400, default_value: "15" },
  { keyword: "Compression", category: "network", kind: "boolean", choices: [], default_value: "no" },
  { keyword: "RemoteCommand", category: "session", kind: "text", choices: [] },
];

beforeEach(async () => {
  await i18n.changeLanguage("en");
  mocks.listSshOptions.mockReset().mockResolvedValue(specs);
});

function Fixture({ initial }: { initial?: ConnConfSessionOptions }) {
  const [value, setValue] = useState(initial);
  return <><SshOptionsField value={value} onChange={setValue} /><output data-testid="value">{JSON.stringify(value ?? null)}</output></>;
}

function mount(initial?: ConnConfSessionOptions) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  render(<QueryClientProvider client={client}><Fixture initial={initial} /></QueryClientProvider>);
}

it("edits native options while preserving other settings and resets to inheritance", async () => {
  mount({ shell: "powershell", openssh: { ServerAliveInterval: "45", RemoteCommand: "bash -l" } });
  const interval = await screen.findByRole("spinbutton", { name: "ServerAliveInterval" });
  fireEvent.change(interval, { target: { value: "60" } });
  expect(JSON.parse(screen.getByTestId("value").textContent ?? "null")).toEqual({
    shell: "powershell", openssh: { ServerAliveInterval: "60", RemoteCommand: "bash -l" },
  });
  fireEvent.click(screen.getByRole("button", { name: "Reset ServerAliveInterval to inherited value" }));
  expect(JSON.parse(screen.getByTestId("value").textContent ?? "null")).toEqual({
    shell: "powershell", openssh: { RemoteCommand: "bash -l" },
  });
});

it("finds native directives and stores yes/no without serializing inherited defaults", async () => {
  mount();
  fireEvent.change(await screen.findByRole("searchbox"), { target: { value: "Compression" } });
  expect(screen.queryByRole("spinbutton", { name: "ServerAliveInterval" })).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole("combobox", { name: "Compression" }));
  fireEvent.click(screen.getByRole("option", { name: "yes" }));
  expect(JSON.parse(screen.getByTestId("value").textContent ?? "null")).toEqual({ openssh: { Compression: "yes" } });
  fireEvent.click(screen.getByRole("button", { name: "Reset Compression to inherited value" }));
  expect(screen.getByTestId("value")).toHaveTextContent("null");
});

it("marks an out-of-range value invalid instead of silently clamping it", async () => {
  mount({ openssh: { ServerAliveInterval: "15" } });
  const interval = await screen.findByRole("spinbutton", { name: "ServerAliveInterval" });
  fireEvent.change(interval, { target: { value: "-1" } });
  expect(interval).toBeInvalid();
  expect(screen.getByRole("alert")).toHaveTextContent("from 0 to 86400");
  expect(JSON.parse(screen.getByTestId("value").textContent ?? "null").openssh.ServerAliveInterval).toBe("-1");
  fireEvent.change(interval, { target: { value: "10" } });
  expect(interval).toBeValid();
});

it("preserves unsupported stored values until the user explicitly removes them", async () => {
  mount({ openssh: { Include: "/untrusted", RemoteCommand: "whoami" } });
  fireEvent.click(await screen.findByRole("button", { name: "Remove unsupported option Include" }));
  expect(JSON.parse(screen.getByTestId("value").textContent ?? "null")).toEqual({ openssh: { RemoteCommand: "whoami" } });
});

it("keeps current settings when catalog loading fails and offers retry", async () => {
  mocks.listSshOptions.mockRejectedValueOnce(new Error("offline"));
  mount({ openssh: { Compression: "yes" } });
  expect(await screen.findByRole("alert")).toHaveTextContent("settings are unchanged");
  fireEvent.click(screen.getByRole("button", { name: "Retry" }));
  await waitFor(() => expect(screen.getByRole("searchbox")).toBeInTheDocument());
  expect(JSON.parse(screen.getByTestId("value").textContent ?? "null")).toEqual({ openssh: { Compression: "yes" } });
});

it("lets the user repair malformed stored options without discarding the automation shell", async () => {
  mount({ shell: "sh", openssh: [] } as unknown as ConnConfSessionOptions);
  expect(await screen.findByRole("alert")).toHaveTextContent("settings are invalid");
  fireEvent.click(screen.getByRole("button", { name: "Remove invalid OpenSSH settings" }));
  expect(JSON.parse(screen.getByTestId("value").textContent ?? "null")).toEqual({ shell: "sh" });
});

it("marks an unsupported stored choice and allows an explicit reset", async () => {
  mount({ openssh: { Compression: "invalid-choice" } });
  expect(await screen.findByRole("combobox", { name: "Compression" })).toHaveAttribute("aria-invalid", "true");
  fireEvent.click(screen.getByRole("button", { name: "Reset Compression to inherited value" }));
  expect(screen.getByTestId("value")).toHaveTextContent("null");
});

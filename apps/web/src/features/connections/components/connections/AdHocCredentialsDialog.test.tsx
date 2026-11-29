import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { expect, it, vi } from "vitest";
import "@/shared/i18n";
import AdHocCredentialsDialog from "./AdHocCredentialsDialog";

vi.mock("@/features/auth/api", () => ({ me: vi.fn().mockResolvedValue({ username: "admin" }) }));

it("collects only a username when the stored SSH secret is ready", async () => {
  const onSubmit = vi.fn().mockResolvedValue(undefined);
  const context = { protocol: "ssh" as const, host: { id: "host", name: "Host" }, account: { entryId: "config:connconf:ssh:0", name: "Shared", usernameOnly: true } };
  render(<QueryClientProvider client={new QueryClient()}><AdHocCredentialsDialog context={context} onOpenChange={() => {}} onSubmit={onSubmit} /></QueryClientProvider>);
  expect(screen.getByText("The saved credential will be used for this connection.")).toBeInTheDocument();
  expect(screen.queryByText("Password")).not.toBeInTheDocument();
  expect(screen.queryByText("Private key")).not.toBeInTheDocument();
  const username = screen.getByRole("textbox", { name: "Username" });
  expect(username).toHaveValue("");
  fireEvent.click(screen.getByRole("button", { name: "Connect" }));
  expect(screen.getByText("Username is required")).toBeInTheDocument();
  expect(onSubmit).not.toHaveBeenCalled();
  fireEvent.change(username, { target: { value: "operator" } });
  fireEvent.click(screen.getByRole("button", { name: "Connect" }));
  await waitFor(() => expect(onSubmit).toHaveBeenCalledWith(expect.objectContaining({ entryId: context.account.entryId, credentials: { username: "operator" }, makeDefault: false })));
});

it("keeps the full SSH secret prompt when a secret is missing", () => {
  const context = { protocol: "ssh" as const, host: { id: "host", name: "Host" }, account: { entryId: "config:connconf:ssh:0", name: "Shared", username: "operator", usernameOnly: false } };
  render(<QueryClientProvider client={new QueryClient()}><AdHocCredentialsDialog context={context} onOpenChange={() => {}} onSubmit={vi.fn()} /></QueryClientProvider>);
  expect(screen.getByRole("button", { name: "Private key" })).toBeInTheDocument();
  expect(screen.getByRole("button", { name: "Password" })).toBeInTheDocument();
  expect(screen.queryByText("The saved credential will be used for this connection.")).not.toBeInTheDocument();
});

import { render, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter } from "react-router";
import { expect, it, vi } from "vitest";
import { ThemeProvider } from "@/shared/hooks/use-theme";
import { useLanguagePreference } from "@/shared/i18n/useLanguagePreference";
import type * as SettingsApi from "@/shared/settings/api";
import UserMenu from "./UserMenu";

const api = vi.hoisted(() => ({
  fetch: vi.fn(),
  put: vi.fn(),
  remove: vi.fn(),
  me: vi.fn(),
  logout: vi.fn(),
}));
vi.mock("@/shared/settings/api", async original => ({
  ...await original<typeof SettingsApi>(),
  fetchEffectiveSetting: api.fetch,
  upsertUserSetting: api.put,
  deleteUserSetting: api.remove,
}));
vi.mock("@/features/auth/api", () => ({ me: api.me, logout: api.logout }));
vi.mock("@/shared/lib/notifications", () => ({ notify: vi.fn() }));

const key = "app.language";

function Shell({ userId }: { userId: string }) {
  useLanguagePreference(userId);
  return <UserMenu />;
}

it("reads the language preference once when the shell opens", async () => {
  api.fetch.mockImplementation((requested: string) => Promise.resolve(
    requested === key
      ? { key, value: { lng: "ru" }, source: "instance" }
      : { key: requested, value: { mode: "light" }, source: "instance" },
  ));
  const client = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: Infinity } } });
  client.setQueryData(["auth", "me"], { id: "operator-id", username: "operator" });
  render(
    <QueryClientProvider client={client}>
      <ThemeProvider>
        <MemoryRouter initialEntries={["/connections"]}>
          <Shell userId="operator-id" />
        </MemoryRouter>
      </ThemeProvider>
    </QueryClientProvider>,
  );
  await waitFor(() => expect(document.documentElement.lang).toBe("ru"));
  const languageReads = api.fetch.mock.calls.filter(([requested]) => requested === key);
  expect(languageReads).toHaveLength(1);
});

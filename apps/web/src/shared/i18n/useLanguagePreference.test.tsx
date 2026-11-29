import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type * as SettingsApi from "@/shared/settings/api";
import { normalizeLanguageSetting, useSetting } from "@/shared/settings";
import i18n, { changeAppLanguage, initI18n } from "./index";
import { useLanguagePreference } from "./useLanguagePreference";

const api = vi.hoisted(() => ({ fetch: vi.fn(), put: vi.fn(), remove: vi.fn() }));
vi.mock("@/shared/settings/api", async (original) => ({
  ...await original<typeof SettingsApi>(),
  fetchEffectiveSetting: api.fetch,
  upsertUserSetting: api.put,
  deleteUserSetting: api.remove,
}));
const key = "app.language";
const response = (lng: "en" | "ru", source: "user" | "instance") => ({ key, value: { lng }, source });
function Probe({ userId }: { userId?: string }) {
  useLanguagePreference(userId);
  const { t } = useTranslation();
  const preference = useSetting(key, { lng: "en" }, { normalize: normalizeLanguageSetting, enabled: Boolean(userId) });
  return <><span data-testid="translated">{t("save")}</span><button onClick={() => { void preference.setValue({ lng: "ru" }); }}>Choose Russian</button><button onClick={() => { void preference.resetValue(); }}>Reset language</button></>;
}
function setup(userId = "one") {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: Infinity } } });
  const view = render(<QueryClientProvider client={client}><Probe key={userId} userId={userId} /></QueryClientProvider>);
  return { client, ...view, show: (id: string | undefined) => view.rerender(<QueryClientProvider client={client}><Probe key={id} userId={id} /></QueryClientProvider>) };
}
async function expectLanguage(language: "en" | "ru") {
  await waitFor(() => { expect(document.documentElement.lang).toBe(language); expect(screen.getByTestId("translated")).toHaveTextContent(language === "ru" ? "Сохранить" : "Save"); });
  expect(document.documentElement.dir).toBe("ltr");
}
describe("effective language preference", () => {
  beforeEach(async () => {
    localStorage.clear(); vi.clearAllMocks(); await initI18n(); await changeAppLanguage("en");
    api.fetch.mockResolvedValue(response("en", "instance")); api.put.mockResolvedValue(undefined); api.remove.mockResolvedValue(undefined);
  });
  it("reacts to effective updates and inherited reset", async () => {
    const { client } = setup();
    await waitFor(() => expect(api.fetch).toHaveBeenCalled());
    await expectLanguage("en");
    act(() => client.setQueryData(["settings", "effective", key], response("ru", "user")));
    await expectLanguage("ru");
    fireEvent.click(screen.getByText("Reset language"));
    await waitFor(() => expect(api.remove).toHaveBeenCalledWith(key));
    await expectLanguage("en");
  });
  it("applies an optimistic write and rolls back on failure", async () => {
    let fail!: (reason: Error) => void;
    api.put.mockImplementation(() => new Promise<void>((_, reject) => { fail = reject; }));
    setup(); await waitFor(() => expect(api.fetch).toHaveBeenCalled()); await expectLanguage("en");
    fireEvent.click(screen.getByText("Choose Russian"));
    await waitFor(() => expect(api.put).toHaveBeenCalled()); await expectLanguage("ru");
    await act(async () => { fail(new Error("rejected")); await Promise.resolve(); });
    await expectLanguage("en");
  });
  it("ignores a late response from the previous user", async () => {
    let oldReply!: (value: ReturnType<typeof response>) => void;
    api.fetch.mockImplementationOnce(() => new Promise((resolve) => { oldReply = resolve; })).mockResolvedValue(response("en", "instance"));
    const { show } = setup("one"); await waitFor(() => expect(api.fetch).toHaveBeenCalledTimes(1));
    show(undefined); show("two"); await waitFor(() => expect(api.fetch).toHaveBeenCalledTimes(2));
    await expectLanguage("en");
    await act(async () => { oldReply(response("ru", "user")); await Promise.resolve(); });
    await expectLanguage("en");
    expect(i18n.resolvedLanguage).toBe("en");
  });
  it("does not apply a failed previous-user write after switching users", async () => {
    let current = response("ru", "user");
    let blockRefetch = false;
    api.fetch.mockImplementation(() => blockRefetch ? new Promise(() => {}) : Promise.resolve(current));
    let fail!: (reason: Error) => void;
    api.put.mockImplementation(() => new Promise<void>((_, reject) => { fail = reject; }));
    const { show, client } = setup("one");
    await expectLanguage("ru");
    fireEvent.click(screen.getByText("Choose Russian"));
    await waitFor(() => expect(api.put).toHaveBeenCalled());
    current = response("en", "instance");
    show(undefined); show("two");
    await expectLanguage("en");
    blockRefetch = true;
    await act(async () => { fail(new Error("previous user failed")); await Promise.resolve(); });
    expect(client.getQueryData<{ value: { lng: string } }>(["settings", "effective", key])?.value.lng).toBe("en");
    await expectLanguage("en");
  }, 12000);
  it("migrates a retired preference only after an unset effective setting", async () => {
    localStorage.setItem("i18nextLng", "ru");
    api.fetch.mockResolvedValue({ key, source: "unset" });
    let finish!: () => void;
    api.put.mockImplementation(() => new Promise<void>((resolve) => { finish = resolve; }));
    setup();
    await waitFor(() => expect(api.put).toHaveBeenCalledWith(key, { lng: "ru" }));
    expect(localStorage.getItem("i18nextLng")).toBe("ru");
    await expectLanguage("ru");
    await act(async () => { finish(); await Promise.resolve(); });
    await waitFor(() => expect(localStorage.getItem("i18nextLng")).toBeNull());
  });
  it("keeps a retired preference when migration fails", async () => {
    localStorage.setItem("i18nextLng", "ru");
    api.fetch.mockResolvedValue({ key, source: "unset" });
    api.put.mockRejectedValue(new Error("rejected"));
    setup();
    await waitFor(() => expect(api.put).toHaveBeenCalled());
    await expectLanguage("en");
    expect(localStorage.getItem("i18nextLng")).toBe("ru");
  });
});

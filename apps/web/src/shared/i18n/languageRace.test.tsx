import { act, render, screen } from "@testing-library/react";
import { I18nextProvider, useTranslation } from "react-i18next";
import { expect, it, vi } from "vitest";

it("does not apply a late dictionary after a newer language choice", async () => {
  vi.resetModules();
  let resolve!: (module: { default: object }) => void;
  const delayed = new Promise<{ default: object }>((done) => { resolve = done; });
  vi.doMock("./locales/ru", () => delayed);
  try {
    const { default: i18n, initI18n, changeAppLanguage } = await import("./index");
    await initI18n();
    await changeAppLanguage("en");
    function Probe() { const { t } = useTranslation(); return <span>{t("save")}</span>; }
    render(<I18nextProvider i18n={i18n}><Probe /></I18nextProvider>);
    let old!: Promise<void>;
    await act(async () => {
      old = changeAppLanguage("ru");
      await changeAppLanguage("en");
      resolve({ default: { save: "Сохранить" } });
      await old;
    });
    expect(document.documentElement.lang).toBe("en");
    expect(screen.getByText("Save")).toBeInTheDocument();
  } finally {
    vi.doUnmock("./locales/ru");
  }
});

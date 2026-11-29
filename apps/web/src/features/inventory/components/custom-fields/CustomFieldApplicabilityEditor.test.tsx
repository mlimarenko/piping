import { useState } from "react";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { beforeEach, describe, expect, it, vi } from "vitest";
import i18n from "i18next";
import "@/shared/i18n";
import { CustomFieldApplicabilityEditor, type CustomFieldApplicability } from "./CustomFieldApplicabilityEditor";

const mocks = vi.hoisted(() => ({ listAllResources: vi.fn() }));
vi.mock("@/features/inventory/api", () => ({ listAllResources: mocks.listAllResources }));
const siteType = "10000000-0000-4000-8000-000000000001";
const EMPTY_APPLICABILITY = { site_type_ids: [], device_role_ids: [], device_type_ids: [] };
const role = "20000000-0000-4000-8000-000000000001";
const otherRole = "20000000-0000-4000-8000-000000000002";

beforeEach(() => {
  mocks.listAllResources.mockReset().mockImplementation((entity: string) => Promise.resolve(entity === "Site Types"
    ? [{ id: siteType, name: "Office" }]
    : entity === "Device Roles" ? [{ id: role, name: "Switch" }, { id: otherRole, name: "Router" }] : []));
});

function mount(initial: CustomFieldApplicability = EMPTY_APPLICABILITY) {
  const onSave = vi.fn();
  function Editor() {
    const [value, setValue] = useState<CustomFieldApplicability>(initial);
    return <><CustomFieldApplicabilityEditor value={value} onChange={setValue} /><button onClick={() => onSave(value)}>Save scope</button></>;
  }
  render(<QueryClientProvider client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}><Editor /></QueryClientProvider>);
  return onSave;
}

describe("custom field instance conditions", () => {
  it("submits independent selector kinds without changing the holder scope", async () => {
    const onSave = mount();
    const sites = screen.getByRole("combobox", { name: i18n.t("customFields.def.siteTypes") });
    await waitFor(() => expect(sites).toBeEnabled());
    fireEvent.click(sites);
    fireEvent.click(await screen.findByRole("option", { name: "Office" }));
    fireEvent.click(sites);
    fireEvent.click(screen.getByRole("combobox", { name: i18n.t("customFields.def.deviceRoles") }));
    fireEvent.click(await screen.findByRole("option", { name: "Switch" }));
    fireEvent.click(screen.getByRole("option", { name: "Router" }));
    fireEvent.click(screen.getByRole("button", { name: "Save scope" }));
    expect(onSave).toHaveBeenCalledWith({ site_type_ids: [siteType], device_role_ids: [role, otherRole], device_type_ids: [] });
  });

  it("keeps unavailable selections until the operator explicitly removes them", async () => {
    const unknown = "30000000-0000-4000-8000-000000000001";
    const onSave = mount({ ...EMPTY_APPLICABILITY, site_type_ids: [unknown] });
    await waitFor(() => expect(screen.getByRole("combobox", { name: i18n.t("customFields.def.siteTypes") })).toBeEnabled());
    fireEvent.click(screen.getByRole("button", { name: "Save scope" }));
    expect(onSave).toHaveBeenLastCalledWith({ ...EMPTY_APPLICABILITY, site_type_ids: [unknown] });
    fireEvent.click(screen.getByRole("button", { name: `${i18n.t("remove")} ${i18n.t("customFields.def.applicabilityUnavailable", { id: unknown.slice(0, 8) })}` }));
    fireEvent.click(screen.getByRole("button", { name: "Save scope" }));
    expect(onSave).toHaveBeenLastCalledWith(EMPTY_APPLICABILITY);
  });

  it("does not broaden a saved selector when its catalog is denied", async () => {
    mocks.listAllResources.mockRejectedValue(new Error("Forbidden"));
    const initial = { ...EMPTY_APPLICABILITY, device_role_ids: [role] };
    const onSave = mount(initial);
    await screen.findAllByText(i18n.t("customFields.def.applicabilityLoadError"));
    expect(screen.getByRole("combobox", { name: i18n.t("customFields.def.deviceRoles") })).toBeDisabled();
    fireEvent.click(screen.getByRole("button", { name: "Save scope" }));
    expect(onSave).toHaveBeenCalledWith(initial);
  });
});

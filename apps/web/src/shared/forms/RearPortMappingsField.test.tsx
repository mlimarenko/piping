import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import "@/shared/i18n";
import en from "@/shared/i18n/locales/en";
import RearPortMappingsField from "./RearPortMappingsField";

describe("RearPortMappingsField", () => {
  it("shows why adding a mapping is unavailable without requiring hover", () => {
    render(<RearPortMappingsField label="Ports" value="" frontPositions="1" options={[]} />);
    expect(screen.getByRole("button", { name: en.inventory.resources.form.addRearPortMapping })).toBeDisabled();
    expect(screen.getByText(en.inventory.resources.form.noRearPortTargets)).toBeVisible();
  });
});

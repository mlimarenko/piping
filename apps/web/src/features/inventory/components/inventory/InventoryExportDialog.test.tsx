import { fireEvent, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import "@/shared/i18n";
import en from "@/shared/i18n/locales/en";
import { render } from "@/test/pageChrome";
import InventoryExportDialog from "./InventoryExportDialog";

describe("InventoryExportDialog", () => {
  it("exports selection to safe CSV and fails closed when all_filtered access is revoked", async () => {
    const onDownload = vi.fn();
    const fetchAllFiltered = vi.fn().mockRejectedValue(new Error("403 Forbidden"));

    render(
      <InventoryExportDialog
        open
        onOpenChange={vi.fn()}
        entity="Devices"
        pageRows={[
          { id: "d1", name: "=EVIL()", type: "Devices", status: "active" },
          { id: "d2", name: "core-02", type: "Devices", status: "active" },
        ]}
        selectedRows={[{ id: "d1", name: "=EVIL()", type: "Devices", status: "active" }]}
        totalMatching={2}
        columns={[
          { key: "name", label: "Name", accessor: (r) => r.name },
          { key: "status", label: "Status", accessor: (r) => r.status ?? null },
        ]}
        fetchAllFiltered={fetchAllFiltered}
        onDownload={onDownload}
      />,
    );

    // Selection is preselected; download produces safe CSV without formula execution
    fireEvent.click(screen.getByRole("button", { name: en.inventory.export.download }));
    expect(onDownload).toHaveBeenCalledWith(
      "devices-export.csv",
      "text/csv;charset=utf-8",
      "id,name,status\r\nd1,'=EVIL(),active",
    );

    // Switch to all_filtered -> 403 fails closed and does NOT download
    onDownload.mockClear();
    fireEvent.click(screen.getByLabelText(/All filtered/));
    fireEvent.click(screen.getByRole("button", { name: en.inventory.export.download }));
    expect(await screen.findByRole("alert")).toHaveTextContent("403 Forbidden");
    expect(onDownload).not.toHaveBeenCalled();
  });
});

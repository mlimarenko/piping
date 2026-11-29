import { describe, expect, it } from "vitest";
import type { Resource } from "@/shared/api/types";
import {
  encodeExportJson,
  encodeSafeCsv,
  encodeSafeCsvCell,
  projectRowsForExport,
  type ExportColumnDef,
} from "./inventoryExport";

describe("inventoryExport safe CSV and JSON projection", () => {
  it("neutralizes spreadsheet formulas, handles CRLF/quotes/null/Unicode, and strips secret canaries", () => {
    expect(encodeSafeCsvCell("=CMD|' /C calc'!A0")).toBe("'=CMD|' /C calc'!A0");
    expect(encodeSafeCsvCell(" +SUM(A1:A2)")).toBe("' +SUM(A1:A2)");
    expect(encodeSafeCsvCell("-1+1")).toBe("'-1+1");
    expect(encodeSafeCsvCell("@HYPERLINK(\"http://evil\")")).toBe(
      "\"'@HYPERLINK(\"\"http://evil\"\")\"",
    );
    expect(encodeSafeCsvCell("line1\r\nline2, \"quoted\"")).toBe(
      "\"line1\r\nline2, \"\"quoted\"\"\"",
    );
    expect(encodeSafeCsvCell(null)).toBe("");
    expect(encodeSafeCsvCell("Стойка-МСК-01 🚀")).toBe("Стойка-МСК-01 🚀");

    const rows: Resource[] = [
      {
        id: "dev-1",
        name: "=HYPERLINK(\"http://evil\")",
        type: "Devices",
        status: "active",
        customFields: {
          owner_team: "netops",
          db_password: "SECRET_CANARY_VALUE_999",
          api_token: "SECRET_TOKEN_CANARY",
        },
      },
    ];
    const columns: ExportColumnDef[] = [
      { key: "name", label: "Name", accessor: (r) => r.name },
      { key: "status", label: "Status", accessor: (r) => r.status ?? null },
      { key: "api_secret", label: "Secret", accessor: () => "SECRET_COLUMN_CANARY" },
      { key: "customFields", label: "Custom Fields", accessor: (r) => r.customFields ?? null },
    ];

    const projected = projectRowsForExport(rows, columns);
    const csv = encodeSafeCsv(projected, columns);
    const json = encodeExportJson("Devices", "all_filtered", projected, 7500, 5000);

    // Secret canary absent from BOTH CSV and JSON artifacts.
    expect(csv).not.toContain("SECRET_CANARY_VALUE_999");
    expect(csv).not.toContain("SECRET_TOKEN_CANARY");
    expect(csv).not.toContain("SECRET_COLUMN_CANARY");
    expect(json).not.toContain("SECRET_CANARY_VALUE_999");
    expect(json).not.toContain("SECRET_TOKEN_CANARY");
    expect(json).not.toContain("SECRET_COLUMN_CANARY");

    // Formula neutralized in CSV.
    expect(csv).toContain("'=HYPERLINK(");

    // JSON reports exact counts and never masks truncation when total > cap.
    const parsed = JSON.parse(json) as {
      exported_count: number;
      total_matching: number;
      truncated: boolean;
      cap: number;
    };
    expect(parsed.exported_count).toBe(1);
    expect(parsed.total_matching).toBe(7500);
    expect(parsed.cap).toBe(5000);
    expect(parsed.truncated).toBe(false); // 1 < cap

    const truncatedJson = encodeExportJson("Devices", "all_filtered", projected, 7500, 1);
    const truncatedParsed = JSON.parse(truncatedJson) as { truncated: boolean; cap: number };
    expect(truncatedParsed.truncated).toBe(true);
    expect(truncatedParsed.cap).toBe(1);
  });
});

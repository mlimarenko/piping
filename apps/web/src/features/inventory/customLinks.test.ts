import { describe, expect, it } from "vitest";
import { renderCustomLinkClient } from "./customLinks";

describe("renderCustomLinkClient URL policy", () => {
  it("blocks javascript:, data:, file:, userinfo, CRLF, and secret variable names", () => {
    for (const origin of [
      "javascript:alert(1)",
      "data:text/html,hi",
      "file:///etc/passwd",
      "https://user:pass@ops.example.com",
      "https://ops.example.com\r\nX: 1",
    ]) {
      const res = renderCustomLinkClient(
        {
          id: "1",
          label_template: "Open",
          origin,
          path_template: "/",
          query_template: {},
          new_window: true,
        },
        {},
      );
      expect(res.ok).toBe(false);
    }

    const secretVar = renderCustomLinkClient(
      {
        id: "2",
        label_template: "Open {{api_token}}",
        origin: "https://ops.example.com",
        path_template: "/items/{{name}}",
        query_template: {},
        new_window: true,
      },
      { api_token: "abc", name: "edge-01" },
    );
    expect(secretVar.ok).toBe(false);
  });

  it("percent-encodes origin-spoofing input, preserves fixed origin, and reports missing variables", () => {
    const rendered = renderCustomLinkClient(
      {
        id: "3",
        label_template: "Grafana {{name}}",
        origin: "https://grafana.example.com",
        path_template: "/d/{{name}}",
        query_template: { q: "{{name}}" },
        new_window: true,
      },
      { name: "@evil.com/../../?x=1#frag" },
    );
    expect(rendered.ok).toBe(true);
    expect(rendered.link?.origin).toBe("https://grafana.example.com");
    expect(rendered.link?.url).toMatch(/^https:\/\/grafana\.example\.com\/d\/%40evil\.com/);

    const missing = renderCustomLinkClient(
      {
        id: "4",
        label_template: "Asset {{serial}}",
        origin: "https://cmdb.example.com",
        path_template: "/assets/{{serial}}",
        query_template: {},
        new_window: true,
      },
      {},
    );
    expect(missing.ok).toBe(false);
    expect(missing.missingVariables).toEqual(["serial"]);
    expect(missing.link).toBeNull();
  });
});

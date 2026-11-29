import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";

import "@/shared/i18n";
import type { InventorySearchHit } from "@/shared/api/searchHit";
import { SearchHitDetails } from "./SearchHitDetails";
import { testUuid } from "@/test/ids";

type Match = InventorySearchHit["matches"][number];

/** The component renders a fragment, so its direct children are the visible lines. */
function lines(container: HTMLElement): (string | null)[] {
  return Array.from(container.children).map((element) => element.textContent);
}

function hit(matches: Match[]): InventorySearchHit {
  return {
    object: { object_type: "dcim.device", object_id: testUuid("device-1"), label: "pxm-piping01" },
    path: [
      { object_type: "dcim.site", object_id: testUuid("site-1"), label: "Berlin DC" },
      { object_type: "dcim.device", object_id: testUuid("device-1"), label: "pxm-piping01" },
    ],
    matches,
  };
}

function match(
  field: string,
  value: string,
  label: string,
  overrides: Partial<Match> = {},
): Match {
  return {
    field,
    value,
    label,
    label_key: "inventorySearch.fields.name",
    match_kind: "exact_token",
    source: "builtin",
    ...overrides,
  };
}

const connectionMatches = (): Match[] => [
  match("name", " PXM-PIPING01 ", "Name"),
  match("custom.owner", "Platform team", "Owner", { source: "custom_field" }),
  match("site", "Berlin DC", "Name", {
    related_object: { object_type: "dcim.site", object_id: testUuid("site-1"), label: "Site" },
  }),
  match("monitoring.status", "reachable", "Status", { source: "monitoring" }),
];

describe("SearchHitDetails", () => {
  it("renders the object path and every match in the order the server sent", () => {
    const { container } = render(
      <SearchHitDetails
        hit={hit([
          match("name", "pxm-piping01", "Name"),
          match("site", "Berlin DC", "Site"),
          match("custom.owner", "Platform", "Owner", { source: "custom_field" }),
        ])}
        query="plat"
      />,
    );

    expect(lines(container)).toEqual([
      "Berlin DC / pxm-piping01",
      "Name: pxm-piping01",
      "Site: Berlin DC",
      "Owner: Platform",
    ]);
    expect(screen.getByText("Plat").tagName).toBe("MARK");
  });

  it("drops the path and the name that only repeats the visible title", () => {
    const { container } = render(
      <SearchHitDetails hit={hit(connectionMatches())} title="pxm-piping01" showPath={false} />,
    );

    expect(lines(container)).toEqual([
      "Owner: Platform team",
      "Site / Name: Berlin DC",
      "Status: reachable",
    ]);
  });

  it("keeps at most maxReasons reasons without reordering them", () => {
    const { container } = render(
      <SearchHitDetails hit={hit(connectionMatches())} title="pxm-piping01" showPath={false} maxReasons={1} />,
    );

    expect(lines(container)).toHaveLength(1);
    expect(lines(container)).toEqual(["Owner: Platform team"]);
    expect(container).not.toHaveTextContent("reachable");
  });

  it("renders no reasons when maxReasons is zero", () => {
    const { container } = render(
      <SearchHitDetails hit={hit([match("custom.owner", "Platform team", "Owner")])} showPath={false} maxReasons={0} />,
    );

    expect(lines(container)).toEqual([]);
    expect(container).toHaveTextContent("");
  });

  it("collapses duplicate reasons into one line", () => {
    const { container } = render(
      <SearchHitDetails
        hit={hit([
          match("custom.owner", "Platform", "Owner", { source: "custom_field" }),
          match("custom.owner", " Platform ", "Owner", { source: "custom_field" }),
        ])}
        showPath={false}
      />,
    );

    expect(lines(container)).toEqual(["Owner: Platform"]);
  });

  it("keeps a name reason whose value differs from the visible title", () => {
    const { container } = render(
      <SearchHitDetails
        hit={hit([match("name", "pxm-piping02", "Name")])}
        title="pxm-piping01"
        showPath={false}
      />,
    );

    expect(lines(container)).toEqual(["Name: pxm-piping02"]);
  });

  it("keeps the label and the object path as plain unhighlighted text", () => {
    const matches = [match("custom.owner", "Platform", "Owner")];
    const byLabel = render(<SearchHitDetails hit={hit(matches)} query="owner" />);
    expect(byLabel.container.querySelectorAll("mark")).toHaveLength(0);

    const byPath = render(<SearchHitDetails hit={hit(matches)} query="berlin" />);
    expect(byPath.container.querySelectorAll("mark")).toHaveLength(0);
  });

  it("drops a reason the row already shows on the same field and keeps another field with the same text", () => {
    const matches = [
      match("address", "192.0.2.11", "Address"),
      match("custom.asset_tag", "192.0.2.11", "Asset tag", { source: "custom_field" }),
    ];
    const withVisibleAddress = render(
      <SearchHitDetails hit={hit(matches)} title="router-a" visible={{ name: "router-a", address: "192.0.2.11" }} showPath={false} />,
    );
    expect(lines(withVisibleAddress.container)).toEqual(["Asset tag: 192.0.2.11"]);

    const withoutVisibleAddress = render(
      <SearchHitDetails hit={hit(matches)} title="router-a" visible={{ name: "router-a" }} showPath={false} />,
    );
    expect(lines(withoutVisibleAddress.container)).toEqual(["Address: 192.0.2.11", "Asset tag: 192.0.2.11"]);
  });

  it("keeps a long user label and a match at the end of a long value inside the row", () => {
    const longLabel = "Owner group with an extremely long user defined name that must not squeeze the value";
    const longValue = `${"segment-".repeat(17)}target-tail`;
    const { container } = render(
      <SearchHitDetails
        hit={hit([match("custom.owner_group", longValue, longLabel, { source: "custom_field" })])}
        query="target-tail"
        showPath={false}
      />,
    );
    const row = container.firstElementChild as HTMLElement;
    expect(row.textContent).toContain(longLabel);
    expect(row.textContent).toContain(longValue);
    expect(Array.from(row.querySelectorAll("mark")).map((mark) => mark.textContent)).toEqual(["target-tail"]);
  });
});

import { useState } from "react";
import { fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import "@/shared/i18n";
import ParametersEditor from "./ParametersEditor";
import { parseParameterValues } from "./varsSchema";

const schema = { type: "object", properties: {
  name: { type: "string", title: "Service name" },
  count: { type: "integer", title: "Retries", default: 3 },
  enabled: { type: "boolean", title: "Enabled" },
  hosts: { type: "array", title: "Hosts" },
  settings: { type: "object", title: "Settings" },
}, required: ["name"] };

function Harness() {
  const [value, setValue] = useState('{"name":"first","enabled":false,"hosts":[],"settings":{}}');
  const [valid, setValid] = useState(false);
  return <><ParametersEditor schema={schema} value={value} onChange={setValue} onValidityChange={setValid} /><button disabled={!valid}>Save parameters</button><output data-testid="values">{value}</output></>;
}

describe("parameter editor", () => {
  it("edits typed values, YAML and JSON through the same object", () => {
    render(<Harness />);
    fireEvent.change(screen.getByLabelText(/^Service name/), { target: { value: "" } });
    fireEvent.change(screen.getByLabelText("Retries"), { target: { value: "0" } });
    fireEvent.click(screen.getByRole("button", { name: "YAML" }));
    expect(parseParameterValues(screen.getByRole<HTMLTextAreaElement>("textbox", { name: "Parameters YAML" }).value, "yaml")).toEqual({ name: "", enabled: false, hosts: [], settings: {}, count: 0 });
    fireEvent.change(screen.getByRole("textbox", { name: "Parameters YAML" }), { target: { value: 'name: changed\ncount: 0\nenabled: false\nhosts: [one, two]\nsettings: {port: 22}' } });
    fireEvent.click(screen.getByRole("button", { name: "Fields" }));
    expect(screen.getByLabelText(/^Service name/)).toHaveValue("changed");
    expect(screen.getByLabelText("Retries")).toHaveValue(0);
    fireEvent.click(screen.getByRole("button", { name: "JSON" }));
    expect(JSON.parse(screen.getByRole<HTMLTextAreaElement>("textbox", { name: "Parameters JSON" }).value)).toEqual({ name: "changed", count: 0, enabled: false, hosts: ["one", "two"], settings: { port: 22 } });
  });

  it("blocks save while a raw or nested draft is incomplete, without discarding it", () => {
    render(<Harness />);
    fireEvent.change(screen.getByLabelText("Hosts"), { target: { value: '["one",' } });
    expect(screen.getByRole("button", { name: "Save parameters" })).toBeDisabled();
    expect(screen.getByLabelText("Hosts")).toHaveValue('["one",');
    fireEvent.change(screen.getByLabelText("Hosts"), { target: { value: '["one"]' } });
    expect(screen.getByRole("button", { name: "Save parameters" })).toBeEnabled();
    fireEvent.click(screen.getByRole("button", { name: "YAML" }));
    fireEvent.change(screen.getByRole("textbox", { name: "Parameters YAML" }), { target: { value: 'name: a\nname: b' } });
    expect(screen.getByRole("button", { name: "Save parameters" })).toBeDisabled();
    expect(JSON.parse(screen.getByTestId("values").textContent)).toHaveProperty("name", "first");
    expect(screen.getByRole("button", { name: "Fields" })).toBeDisabled();
    fireEvent.change(screen.getByRole("textbox", { name: "Parameters YAML" }), { target: { value: 'name: b' } });
    expect(screen.getByRole("button", { name: "Save parameters" })).toBeEnabled();
  });

  it("retains invalid structured scalar values across form and raw views", () => {
    const malformed = { name: { nested: "value" }, enabled: [true, false], count: { n: 2 } };
    function Fixture() {
      const [value, setValue] = useState("{}");
      const [valid, setValid] = useState(true);
      return <><ParametersEditor schema={schema} value={value} inherited={malformed} onChange={setValue} onValidityChange={setValid} /><button disabled={!valid}>Save parameters</button><output data-testid="values">{value}</output></>;
    }
    render(<Fixture />);
    expect(screen.getByLabelText(/^Service name/)).toHaveValue('{"nested":"value"}');
    expect(screen.getByLabelText(/^Service name/)).toHaveAttribute("aria-invalid", "true");
    expect(screen.getByLabelText("Retries")).toHaveValue(null);
    expect(screen.getByLabelText("Retries")).toHaveAttribute("aria-invalid", "true");
    expect(screen.getByLabelText("Enabled")).toHaveAttribute("aria-invalid", "true");
    expect(screen.getByLabelText("Enabled")).toHaveTextContent("[true,false]");
    expect(screen.getByRole("button", { name: "Save parameters" })).toBeDisabled();
    expect(screen.getByTestId("values")).toHaveTextContent("{}");
    fireEvent.click(screen.getByRole("button", { name: "JSON" }));
    expect(JSON.parse(screen.getByRole<HTMLTextAreaElement>("textbox", { name: "Parameters JSON" }).value)).toEqual(malformed);
    fireEvent.click(screen.getByRole("button", { name: "YAML" }));
    expect(parseParameterValues(screen.getByRole<HTMLTextAreaElement>("textbox", { name: "Parameters YAML" }).value, "yaml")).toEqual(malformed);
    fireEvent.click(screen.getByRole("button", { name: "Fields" }));
    expect(screen.getByLabelText(/^Service name/)).toHaveValue('{"nested":"value"}');
    expect(screen.getByRole("button", { name: "Save parameters" })).toBeDisabled();
    expect(screen.getByTestId("values")).toHaveTextContent("{}");
  });

  it("preserves empty, zero, false, null and unset scalar values", () => {
    const nullableSchema = { type: "object", properties: {
      name: { type: "string", title: "Name" },
      count: { type: "integer", title: "Count" },
      enabled: { type: "boolean", title: "Enabled" },
      optional: { type: ["boolean", "null"], title: "Optional" },
      missing: { type: "boolean", title: "Missing" },
    } };
    function Fixture() {
      const [value, setValue] = useState('{"name":"","count":0,"enabled":false,"optional":null}');
      const [valid, setValid] = useState(false);
      return <><ParametersEditor schema={nullableSchema} value={value} onChange={setValue} onValidityChange={setValid} /><button disabled={!valid}>Save parameters</button></>;
    }
    render(<Fixture />);
    expect(screen.getByLabelText("Name")).toHaveValue("");
    expect(screen.getByLabelText("Count")).toHaveValue(0);
    expect(screen.getByLabelText("Enabled")).toHaveTextContent("false");
    expect(screen.getByLabelText("Optional")).toHaveTextContent("null");
    expect(screen.getByLabelText("Missing")).toHaveTextContent("Not set");
    expect(screen.getByRole("button", { name: "Save parameters" })).toBeEnabled();
  });
});

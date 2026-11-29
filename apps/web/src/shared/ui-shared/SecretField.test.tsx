import { fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import "@/shared/i18n";
import { Input } from "@/shared/ui-primitives/input";
import FormField from "./FormField";
import SecretField from "./SecretField";

const getMaskedInput = (name: string) => screen.getByLabelText(name);
const maskOf = (input: HTMLElement) =>
  (input.style as unknown as { WebkitTextSecurity?: string }).WebkitTextSecurity ?? "";

describe("SecretField", () => {
  it("names the control from the shared field label and reveals it without touching the value", () => {
    const onChange = vi.fn();
    render(<SecretField label="Password" value="s3cret" onChange={onChange} />);

    const input = getMaskedInput("Password");
    expect(input).toHaveValue("s3cret");
    expect(maskOf(input)).toBe("disc");

    fireEvent.click(screen.getByRole("button", { name: "Reveal secret value" }));
    expect(maskOf(getMaskedInput("Password"))).toBe("");
    expect(getMaskedInput("Password")).toHaveValue("s3cret");
    expect(onChange).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole("button", { name: "Hide secret value" }));
    expect(maskOf(getMaskedInput("Password"))).toBe("disc");
  });

  it("keeps the value masked without an eye when the caller may not reveal or a reveal is loading", () => {
    const { rerender } = render(
      <SecretField label="Password" value="secret-ref" canReveal={false} onChange={vi.fn()} />,
    );
    expect(screen.queryByRole("button", { name: "Reveal secret value" })).not.toBeInTheDocument();
    expect(maskOf(getMaskedInput("Password"))).toBe("disc");

    rerender(<SecretField label="Password" value="secret-ref" loading onChange={vi.fn()} />);
    expect(screen.queryByRole("button", { name: "Reveal secret value" })).not.toBeInTheDocument();
    expect(maskOf(getMaskedInput("Password"))).toBe("disc");
  });

  it("drops the eye for an empty value and reports typing back to the caller", () => {
    const onChange = vi.fn();
    render(<SecretField label="Password" value="" onChange={onChange} />);
    expect(screen.queryByRole("button", { name: "Reveal secret value" })).not.toBeInTheDocument();

    fireEvent.change(getMaskedInput("Password"), { target: { value: "typed" } });
    expect(onChange).toHaveBeenLastCalledWith("typed");
    fireEvent.change(getMaskedInput("Password"), { target: { value: "   " } });
    expect(onChange).toHaveBeenLastCalledWith(undefined);
  });

  it("renders a validation message through the shared field row and describes the control with it", () => {
    render(
      <SecretField label="Password" value="" error="Password is required" onChange={vi.fn()} />,
    );
    const alert = screen.getByRole("alert");
    expect(alert).toHaveTextContent("Password is required");
    expect(getMaskedInput("Password")).toHaveAccessibleDescription("Password is required");
    expect(getMaskedInput("Password")).toHaveAttribute("aria-invalid", "true");
  });

  it("stays a bare control inside an enclosing field that owns the label and the help text", () => {
    render(
      <FormField label="Authentication Key" help="Stored encrypted">
        <SecretField ariaLabel="Authentication Key" value="value" onChange={vi.fn()} />
      </FormField>,
    );
    expect(screen.getAllByText("Authentication Key")).toHaveLength(1);
    expect(getMaskedInput("Authentication Key")).toHaveAccessibleDescription("Stored encrypted");
    expect(screen.getByRole("textbox", { name: /Authentication Key/ })).toBe(getMaskedInput("Authentication Key"));
  });

  it("keeps a plain control unlabelled by any field when used outside FormField", () => {
    render(<SecretField ariaLabel="Private key" value="key" multiline onChange={vi.fn()} />);
    expect(screen.getByLabelText("Private key").tagName).toBe("TEXTAREA");
  });
});

describe("FormField label row", () => {
  it("keeps label-row actions outside the label element and still names the control", () => {
    render(
      <FormField
        label="Limit"
        htmlFor="limit"
        labelAccessory={<button type="button">Use inherited value</button>}
      >
        <Input id="limit" />
      </FormField>,
    );
    const control = screen.getByRole("textbox", { name: "Limit" });
    const action = screen.getByRole("button", { name: "Use inherited value" });
    expect(action.closest("label")).toBeNull();
    fireEvent.click(action);
    expect(control).not.toHaveFocus();
  });
});

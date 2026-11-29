import { useState } from "react";
import type { Meta, StoryObj } from "@storybook/react-vite";
import "@/shared/i18n";
import { Button } from "@/shared/ui-primitives/button";
import { Input } from "@/shared/ui-primitives/input";
import { Textarea } from "@/shared/ui-primitives/textarea";
import FormField, { FormFieldControl } from "./FormField";
import FormGrid from "./FormGrid";
import SecretField from "./SecretField";

const meta = { title: "Forms/FormGrid", component: FormGrid } satisfies Meta<typeof FormGrid>;
export default meta;
type Story = StoryObj<typeof meta>;

function RowGeometry() {
  const [error, setError] = useState(false);
  const [secret, setSecret] = useState<string>();
  return (
    <div className="mx-auto max-w-4xl p-4">
      <FormGrid className="grid-cols-1 gap-4 sm:grid-cols-2">
        <FormField
          label="A deliberately long descriptive field label that wraps onto several lines without truncation"
          htmlFor="long-label"
          help="A longer explanation remains below its own control without shifting the next row's controls or overlapping the adjacent field."
        >
          <FormFieldControl><Input id="long-label" /></FormFieldControl>
        </FormField>
        <SecretField label="Password" value={secret} onChange={setSecret} />
        <FormField
          label="Endpoint"
          htmlFor="endpoint"
          labelAccessory={<Button variant="outline" size="sm" onClick={() => setError(value => !value)}>Toggle validation</Button>}
          error={error ? "The endpoint is unavailable. Choose a different endpoint or check the supplied connection settings before trying again." : undefined}
        >
          <FormFieldControl><Input id="endpoint" /></FormFieldControl>
        </FormField>
        <FormField label="Notes" htmlFor="notes">
          <FormFieldControl><Textarea id="notes" /></FormFieldControl>
        </FormField>
        <FormField>
          <FormFieldControl><Input aria-label="Unlabelled field" /></FormFieldControl>
        </FormField>
        <FormField label="Additional settings" group>
          <Input aria-label="First setting" />
          <Input aria-label="Second setting" />
        </FormField>
      </FormGrid>
    </div>
  );
}

export const RowAlignment: Story = { render: () => <RowGeometry /> };

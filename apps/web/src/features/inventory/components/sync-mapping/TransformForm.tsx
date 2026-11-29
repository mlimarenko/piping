import { useTranslation } from "react-i18next";
import type { Transform } from "@/shared/api/types";
import OperatorPicker from "./OperatorPicker";
import OperatorArgsForm from "./OperatorArgsForm";

interface TransformFormProps {
  value: Transform;
  onChange: (value: Transform) => void;
  disabled: boolean;
  slot: "forward" | "reverse";
  sourceEntity: string;
  entityFieldPaths?: string[];
}

export default function TransformForm({ value, onChange, disabled, slot, sourceEntity, entityFieldPaths }: TransformFormProps) {
  const { t } = useTranslation();
  return (
    <fieldset disabled={disabled} className="contents">
      <div className="space-y-2">
        <div className="text-sm font-medium">{t("sync.mapping.operatorLabel", "Operator")}</div>
        {"canonical_json" in value ? (
          <div className="font-mono text-sm">{value.operator}</div>
        ) : (
          <OperatorPicker value={value.operator} onChange={(operator) => onChange({ operator, args: {} })} disabled={disabled} slot={slot} />
        )}
      </div>
      {"canonical_json" in value ? (
        <p className="text-xs text-muted-foreground">{t("sync.mapping.savedExpressionNotEditable", "This saved expression cannot be edited in this form. It will be preserved unchanged.")}</p>
      ) : (
        <OperatorArgsForm operator={value.operator} args={value.args} onChange={(args) => onChange({ ...value, args })} disabled={disabled} sourceEntity={sourceEntity} entityFieldPaths={entityFieldPaths} />
      )}
    </fieldset>
  );
}

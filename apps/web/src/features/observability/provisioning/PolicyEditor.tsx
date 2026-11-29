import { useState } from "react";
import { useTranslation } from "react-i18next";
import { Button } from "@/shared/ui-primitives/button";
import { Input } from "@/shared/ui-primitives/input";
import { Switch } from "@/shared/ui-primitives/switch";
import FormField, { FormFieldControl } from "@/shared/ui-shared/FormField";
import FormGrid from "@/shared/ui-shared/FormGrid";
import FormSelect from "@/shared/ui-shared/FormSelect";
import MultiSelect from "@/shared/ui-shared/MultiSelect";
import ScopeFields from "@/features/observability/ScopeFields";
import { AutomationSecretSelect } from "@/features/automation-secrets/AutomationSecretSelect";
import { useAutomationSecrets } from "@/features/automation-secrets/useAutomationSecrets";
import {
  PROVISIONING_SCOPE_TYPES,
  useProvisioningEntities,
  type ProvisioningScopeType,
} from "./useProvisioningEntities";
import type { Catalog, Policy, PolicyInput, PolicySpec } from "./api";

type Interface = NonNullable<PolicySpec["interfaces"]>[number];
type Macro = NonNullable<PolicySpec["macros"]>[number];
type Snmp = NonNullable<Interface["snmp"]>;
type MonitoringBy = "inherit" | NonNullable<PolicySpec["collector"]>["kind"];

const emptySpec: PolicySpec = {
  tag_remove: [],
  macro_remove: [],
  inventory_remove: [],
};

const MACRO_KEY = /^\{\$[A-Z0-9_.]{1,124}\}$/;

function TextField({
  id,
  label,
  value,
  onChange,
  type = "text",
  help,
  disabled,
}: {
  id: string;
  label: string;
  value: string | number | null | undefined;
  onChange: (value: string) => void;
  type?: "text" | "number";
  help?: string;
  disabled?: boolean;
}) {
  return (
    <FormField htmlFor={id} label={label} help={help}>
      <FormFieldControl>
        <Input
          id={id}
          type={type}
          value={value ?? ""}
          disabled={disabled}
          onChange={(event) => onChange(event.target.value)}
        />
      </FormFieldControl>
    </FormField>
  );
}

function SwitchField({
  id,
  label,
  checked,
  onChange,
  disabled,
}: {
  id: string;
  label: string;
  checked: boolean;
  onChange: (checked: boolean) => void;
  disabled?: boolean;
}) {
  return (
    <FormField htmlFor={id} label={label}>
      <FormFieldControl>
        <Switch id={id} checked={checked} disabled={disabled} onCheckedChange={onChange} />
      </FormFieldControl>
    </FormField>
  );
}

export function PolicyEditor({
  sourceId,
  catalog,
  policy,
  onCancel,
  onSave,
  saving,
  canWrite,
}: {
  sourceId: string;
  catalog?: Catalog;
  policy?: Policy;
  onCancel: () => void;
  onSave: (input: PolicyInput, id?: string) => void;
  saving: boolean;
  canWrite: boolean;
}) {
  const { t } = useTranslation();
  const entities = useProvisioningEntities();
  const secrets = useAutomationSecrets();
  const [name, setName] = useState(policy?.name ?? "");
  const [scope, setScope] = useState<ProvisioningScopeType>(
    (policy?.scope_type as ProvisioningScopeType | undefined) ?? "global",
  );
  const [scopeId, setScopeId] = useState(policy?.scope_id ?? "");
  const [enabled, setEnabled] = useState(policy?.enabled ?? true);
  const [spec, setSpec] = useState<PolicySpec>(() => ({
    ...emptySpec,
    ...structuredClone(policy?.spec ?? emptySpec),
  }));
  const target: MonitoringBy = spec.collector?.kind ?? "inherit";
  const [invalid, setInvalid] = useState(false);
  const disabled = saving || !canWrite;
  const patch = (value: Partial<PolicySpec>) => setSpec((current) => ({ ...current, ...value }));

  const interfaces = spec.interfaces ?? [];
  const tags = spec.tags ?? [];
  const macros = spec.macros ?? [];
  const inventory = spec.inventory ?? { mode: "disabled", fields: {}, remove: [] };
  const inventoryRows = Object.entries(inventory.fields ?? {});
  const tls = spec.tls ?? {};
  const groups = spec.groups ?? { add: [], remove: [] };
  const templates = spec.templates ?? { add: [], remove: [] };

  const updateInterface = (index: number, update: Partial<Interface>) =>
    patch({
      interfaces: interfaces.map((item, position) =>
        position === index ? { ...item, ...update } : item,
      ),
    });
  const updateSnmp = (index: number, snmp: Snmp) => updateInterface(index, { snmp });

  function setMonitoringBy(next: MonitoringBy) {
    const current = spec.collector;
    if (next === "inherit") patch({ collector: null });
    else if (next === "server") patch({ collector: { kind: "server" } });
    else if (next === "proxy") patch({ collector: { kind: "proxy", proxy: current?.kind === "proxy" ? current.proxy : "" } });
    else patch({ collector: { kind: "proxy_group", proxy_group: current?.kind === "proxy_group" ? current.proxy_group : "" } });
  }

  function save() {
    const snmpValid = (snmp: Snmp | null | undefined): boolean => {
      if (!snmp) return false;
      if (snmp.version === "1" || snmp.version === "2") {
        if ((!!snmp.community_macro_ref) === (!!snmp.community_secret_ref)) return false;
        if (snmp.community_macro_ref && !MACRO_KEY.test(snmp.community_macro_ref)) return false;
        if (snmp.security_name || snmp.auth_passphrase_secret_ref || snmp.priv_passphrase_secret_ref) {
          return false;
        }
        return true;
      }
      if (snmp.version !== "3") return false;
      if (snmp.community_macro_ref || snmp.community_secret_ref) return false;
      if (!snmp.security_name?.trim()) return false;
      const level = snmp.security_level ?? 0;
      if (level < 0 || level > 2) return false;
      if (level >= 1 && (snmp.auth_protocol == null || !snmp.auth_passphrase_secret_ref)) return false;
      if (level >= 2 && (snmp.priv_protocol == null || !snmp.priv_passphrase_secret_ref)) return false;
      return true;
    };
    const interfacesValid = interfaces.every(
      (item, index) =>
        !!item.role &&
        (item.port == null || (Number.isInteger(item.port) && item.port >= 1 && item.port <= 65535)) &&
        (item.role === "snmp" ? snmpValid(item.snmp) : !item.snmp) &&
        (!!item.ip || !!item.dns || item.use_ip) &&
        interfaces.findIndex((other) => other.role === item.role) === index,
    );
    const collectionValid = (value: { add?: string[]; remove?: string[] }) =>
      (value.add ?? []).every((id) => !(value.remove ?? []).includes(id));
    const tagsValid =
      tags.every(
        (tag, index) =>
          !!tag.tag.trim() &&
          tag.tag.length <= 255 &&
          !tag.tag.startsWith("piping.") &&
          tags.findIndex((other) => other.tag === tag.tag) === index,
      ) && (spec.tag_remove ?? []).every((target) => !target.startsWith("piping."));
    const macrosValid = macros.every(
      (macro, index) =>
        MACRO_KEY.test(macro.key) &&
        macros.findIndex((other) => other.key === macro.key) === index &&
        (!!macro.value !== !!macro.secret_ref),
    );
    const tlsValid =
      (tls.connect == null || [1, 2, 4].includes(tls.connect)) &&
      (tls.accept == null || (Number.isInteger(tls.accept) && tls.accept >= 1 && tls.accept <= 7)) &&
      (!!tls.psk_identity === !!tls.psk_secret_ref) &&
      (!(tls.connect === 2 || (tls.accept ?? 0) & 2) || !!tls.psk_identity);
    const targetValid =
      target === "inherit" ||
      target === "server" ||
      (spec.collector?.kind === "proxy" && !!spec.collector.proxy) ||
      (spec.collector?.kind === "proxy_group" && !!spec.collector.proxy_group);

    if (
      !name.trim() ||
      !targetValid ||
      (scope !== "global" && !scopeId) ||
      !collectionValid(groups) ||
      !collectionValid(templates) ||
      !interfacesValid ||
      !tagsValid ||
      !macrosValid ||
      !tlsValid
    ) {
      setInvalid(true);
      return;
    }
    setInvalid(false);
    const tlsEmpty = Object.values(tls).every((value) => value === null || value === undefined);
    const normalized: PolicySpec = {
      ...spec,
      tag_remove: spec.tag_remove ?? [],
      macro_remove: spec.macro_remove ?? [],
      inventory_remove: spec.inventory_remove ?? [],
      tls: tlsEmpty ? (spec.tls === undefined ? undefined : null) : tls,
    };
    onSave(
      {
        query_source_id: sourceId,
        name: name.trim(),
        scope_type: scope,
        scope_id: scope === "global" ? null : scopeId,
        enabled,
        spec: normalized,
      },
      policy?.id,
    );
  }

  return (
    <section className="space-y-4 border-t py-4">
      <h3 className="font-semibold">{policy ? t("edit") : t("observability.provisioning.newPolicy")}</h3>
      {invalid && (
        <p role="alert" className="text-sm text-destructive">
          {t("observability.provisioning.invalid")}
        </p>
      )}
      {!canWrite && (
        <p role="status" className="text-sm text-muted-foreground">
          {t("observability.provisioning.readOnly")}
        </p>
      )}
      <FormGrid className="gap-4 sm:grid-cols-2">
        <TextField
          id="provisioning-policy-name"
          label={t("name")}
          value={name}
          onChange={setName}
          disabled={disabled}
        />
        <SwitchField
          id="provisioning-policy-enabled"
          label={t("observability.provisioning.enabled")}
          checked={enabled}
          onChange={setEnabled}
          disabled={disabled}
        />
      </FormGrid>
      <ScopeFields<ProvisioningScopeType>
        scopeType={scope}
        scopeId={scopeId}
        onScopeTypeChange={setScope}
        onScopeIdChange={setScopeId}
        entities={entities.scopeEntities}
        scopeTypes={PROVISIONING_SCOPE_TYPES}
        targetOptions={entities.scopeTargets}
        scopeLabels={{
          device: t("observability.provisioning.scope.device", { defaultValue: "Device" }),
          virtual_machine: t("observability.provisioning.scope.virtualMachine", {
            defaultValue: "Virtual machine",
          }),
        }}
        disabled={disabled}
      />
      <FormGrid className="gap-4 sm:grid-cols-2">
        <TextField
          id="provisioning-display-name"
          label={t("observability.provisioning.displayNameTemplate")}
          value={spec.display_name_template}
          onChange={(value) => patch({ display_name_template: value || null })}
          disabled={disabled}
          help={t("observability.provisioning.displayNameHint")}
        />
        <FormSelect
          id="provisioning-host-enabled"
          label={t("observability.provisioning.hostEnabled")}
          value={spec.host_enabled == null ? "inherit" : String(spec.host_enabled)}
          onValueChange={(value) => patch({ host_enabled: value === "inherit" ? null : value === "true" })}
          options={[
            { value: "inherit", label: t("observability.provisioning.inherit") },
            { value: "true", label: t("enabled") },
            { value: "false", label: t("disabled") },
          ]}
          disabled={disabled}
        />
        <FormSelect
          label={t("observability.provisioning.templateRemoval")}
          value={spec.template_removal ?? "inherit"}
          onValueChange={(value) => patch({ template_removal: value === "inherit" ? null : value })}
          options={[
            { value: "inherit", label: t("observability.provisioning.inherit") },
            { value: "keep", label: t("observability.provisioning.templateKeep") },
            { value: "unlink", label: t("observability.provisioning.templateUnlink") },
            { value: "clear", label: t("observability.provisioning.templateClear") },
          ]}
          help={t("observability.provisioning.templateClearHint")}
          disabled={disabled}
        />
      </FormGrid>
      <div className="grid gap-4 sm:grid-cols-2">
        {(["groups", "templates"] as const).flatMap((kind) =>
          (["add", "remove"] as const).map((action) => {
            const label = t(
              `observability.provisioning.${kind}.${action}`,
              { defaultValue: `${kind === "groups" ? "Groups" : "Templates"} to ${action}` },
            );
            const value = spec[kind]?.[action] ?? [];
            return (
              <div key={`${kind}-${action}`} className="flex flex-col gap-2">
                <span className="text-sm font-medium">{label}</span>
                <MultiSelect
                  aria-label={label}
                  disabled={disabled}
                  items={(catalog?.[kind] ?? []).map((item) => ({ id: item.id, label: item.name }))}
                  value={value}
                  onValueChange={(ids) => {
                    const current = spec[kind] ?? { add: [], remove: [] };
                    const next = action === "add"
                      ? { ...current, add: ids }
                      : { ...current, remove: ids };
                    patch(kind === "groups" ? { groups: next } : { templates: next });
                  }}
                />
              </div>
            );
          }),
        )}
      </div>
      <h4 className="font-medium">{t("observability.provisioning.interfaces")}</h4>
      {interfaces.map((item, index) => (
        <fieldset key={index} className="space-y-3 border-l pl-3">
          <legend className="text-sm">
            {t("observability.provisioning.interfaces")} {index + 1}
          </legend>
          <FormGrid className="gap-4 sm:grid-cols-2">
            <FormSelect
              label={t("observability.provisioning.interfaceRole")}
              value={item.role}
              onValueChange={(value) =>
                updateInterface(index, {
                  role: value,
                  snmp: value === "snmp" ? { version: "2" } : null,
                })
              }
              options={[
                { value: "agent", label: t("observability.provisioning.roleAgent") },
                { value: "snmp", label: t("observability.provisioning.roleSnmp") },
                { value: "jmx", label: t("observability.provisioning.roleJmx") },
                { value: "ipmi", label: t("observability.provisioning.roleIpmi") },
              ]}
              disabled={disabled}
            />
            <SwitchField
              id={`provisioning-interface-${index}-use-ip`}
              label={t("observability.provisioning.useIp")}
              checked={item.use_ip ?? true}
              onChange={(value) => updateInterface(index, { use_ip: value })}
              disabled={disabled}
            />
            <TextField
              id={`provisioning-interface-${index}-ip`}
              label={t("observability.provisioning.ip")}
              value={item.ip}
              onChange={(value) => updateInterface(index, { ip: value || null })}
              disabled={disabled}
            />
            <TextField
              id={`provisioning-interface-${index}-dns`}
              label={t("observability.provisioning.dns")}
              value={item.dns}
              onChange={(value) => updateInterface(index, { dns: value || null })}
              disabled={disabled}
            />
            <TextField
              id={`provisioning-interface-${index}-port`}
              label={t("observability.provisioning.port")}
              value={item.port}
              type="number"
              onChange={(value) => updateInterface(index, { port: value ? Number(value) : null })}
              disabled={disabled}
            />
          </FormGrid>
          {item.role === "snmp" && (() => {
            const snmp = item.snmp ?? { version: "2" };
            const update = (value: Partial<Snmp>) => updateSnmp(index, { ...snmp, ...value });
            return (
              <FormGrid className="gap-4 sm:grid-cols-2">
                <FormSelect
                  label={t("observability.provisioning.snmpVersion")}
                  value={snmp.version}
                  onValueChange={(value) =>
                    updateSnmp(index, value === "3"
                      ? { version: value, security_level: 0 }
                      : { version: value })
                  }
                  options={[
                    { value: "1", label: "SNMP v1" },
                    { value: "2", label: "SNMP v2c" },
                    { value: "3", label: "SNMP v3" },
                  ]}
                  disabled={disabled}
                />
                {snmp.version !== "3" ? (
                  <>
                    <TextField
                      id={`provisioning-interface-${index}-community`}
                      label={t("observability.provisioning.community")}
                      value={snmp.community_macro_ref}
                      onChange={(value) => update({ community_macro_ref: value || null, community_secret_ref: null })}
                      disabled={disabled}
                    />
                    <AutomationSecretSelect
                      label={t("observability.provisioning.communitySecret")}
                      value={snmp.community_secret_ref}
                      onChange={(value) => update({ community_secret_ref: value, community_macro_ref: null })}
                      secrets={secrets}
                      noneLabel={t("observability.provisioning.noSecret")}
                      disabled={disabled}
                    />
                  </>
                ) : (
                  <>
                    <TextField
                      id={`provisioning-interface-${index}-security-name`}
                      label={t("observability.provisioning.securityName")}
                      value={snmp.security_name}
                      onChange={(value) => update({ security_name: value || null })}
                      disabled={disabled}
                    />
                    <FormSelect
                      label={t("observability.provisioning.securityLevel")}
                      value={String(snmp.security_level ?? 0)}
                      onValueChange={(value) => update({ security_level: Number(value) })}
                      options={[
                        { value: "0", label: t("observability.provisioning.securityNoAuthNoPriv") },
                        { value: "1", label: t("observability.provisioning.securityAuthNoPriv") },
                        { value: "2", label: t("observability.provisioning.securityAuthPriv") },
                      ]}
                      disabled={disabled}
                    />
                    <TextField
                      id={`provisioning-interface-${index}-auth-protocol`}
                      label={t("observability.provisioning.authProtocol")}
                      type="number"
                      value={snmp.auth_protocol}
                      onChange={(value) => update({ auth_protocol: value ? Number(value) : null })}
                      disabled={disabled}
                    />
                    <AutomationSecretSelect
                      label={t("observability.provisioning.authSecret")}
                      value={snmp.auth_passphrase_secret_ref}
                      onChange={(value) => update({ auth_passphrase_secret_ref: value })}
                      secrets={secrets}
                      noneLabel={t("observability.provisioning.noSecret")}
                      disabled={disabled}
                    />
                    <TextField
                      id={`provisioning-interface-${index}-priv-protocol`}
                      label={t("observability.provisioning.privProtocol")}
                      type="number"
                      value={snmp.priv_protocol}
                      onChange={(value) => update({ priv_protocol: value ? Number(value) : null })}
                      disabled={disabled}
                    />
                    <AutomationSecretSelect
                      label={t("observability.provisioning.privSecret")}
                      value={snmp.priv_passphrase_secret_ref}
                      onChange={(value) => update({ priv_passphrase_secret_ref: value })}
                      secrets={secrets}
                      noneLabel={t("observability.provisioning.noSecret")}
                      disabled={disabled}
                    />
                    <TextField
                      id={`provisioning-interface-${index}-context`}
                      label={t("observability.provisioning.contextName")}
                      value={snmp.context_name}
                      onChange={(value) => update({ context_name: value || null })}
                      disabled={disabled}
                    />
                  </>
                )}
              </FormGrid>
            );
          })()}
          <Button
            type="button"
            variant="outline"
            disabled={disabled}
            onClick={() => patch({ interfaces: interfaces.filter((_, position) => position !== index) })}
          >
            {t("observability.provisioning.remove")}
          </Button>
        </fieldset>
      ))}
      <Button
        type="button"
        variant="outline"
        disabled={disabled || interfaces.length >= 8}
        onClick={() => patch({ interfaces: [...interfaces, { role: "agent", use_ip: true, port: 10050 }] })}
      >
        {t("observability.provisioning.addInterface")}
      </Button>

      <h4 className="font-medium">{t("observability.provisioning.monitoredBy")}</h4>
      <FormGrid className="gap-4 sm:grid-cols-2">
        <FormSelect
          label={t("observability.provisioning.monitoredBy")}
          value={target}
          onValueChange={setMonitoringBy}
          options={[
            { value: "inherit", label: t("observability.provisioning.monitoredByInherit") },
            { value: "server", label: t("observability.provisioning.monitoredByServer") },
            { value: "proxy", label: t("observability.provisioning.monitoredByProxy") },
            { value: "proxy_group", label: t("observability.provisioning.monitoredByProxyGroup") },
          ]}
          help={t("observability.provisioning.monitoredByHint")}
          disabled={disabled}
        />
        {target === "proxy" && (
          <FormSelect
            label={t("observability.provisioning.proxy")}
            value={spec.collector?.kind === "proxy" ? spec.collector.proxy : ""}
            onValueChange={(value) => patch({ collector: { kind: "proxy", proxy: value } })}
            placeholder={t("observability.provisioning.selectProxy")}
            options={(catalog?.proxies ?? []).map((entry) => ({ value: entry.id, label: entry.name }))}
            disabled={disabled}
          />
        )}
        {target === "proxy_group" && (
          <FormSelect
            label={t("observability.provisioning.proxyGroup")}
            value={spec.collector?.kind === "proxy_group" ? spec.collector.proxy_group : ""}
            onValueChange={(value) => patch({ collector: { kind: "proxy_group", proxy_group: value } })}
            placeholder={t("observability.provisioning.selectProxyGroup")}
            options={(catalog?.proxy_groups ?? []).map((entry) => ({ value: entry.id, label: entry.name }))}
            disabled={disabled}
          />
        )}
      </FormGrid>

      <h4 className="font-medium">{t("observability.provisioning.tags")}</h4>
      {tags.map((tag, index) => (
        <div key={index} className="grid gap-4 sm:grid-cols-3">
          <TextField
            id={`provisioning-tag-${index}-name`}
            label={t("observability.provisioning.tag")}
            value={tag.tag}
            onChange={(value) =>
              patch({ tags: tags.map((item, position) => (position === index ? { ...item, tag: value } : item)) })
            }
            disabled={disabled}
          />
          <TextField
            id={`provisioning-tag-${index}-value`}
            label={t("observability.provisioning.value")}
            value={tag.value}
            onChange={(value) =>
              patch({ tags: tags.map((item, position) => (position === index ? { ...item, value } : item)) })
            }
            disabled={disabled}
          />
          <Button
            type="button"
            variant="outline"
            disabled={disabled}
            onClick={() => patch({ tags: tags.filter((_, position) => position !== index) })}
          >
            {t("observability.provisioning.remove")}
          </Button>
        </div>
      ))}
      <Button
        type="button"
        variant="outline"
        disabled={disabled || tags.length >= 100}
        onClick={() => patch({ tags: [...tags, { tag: "", value: "" }] })}
      >
        {t("observability.provisioning.addTag")}
      </Button>
      <MultiSelect
        aria-label={t("observability.provisioning.tagRemovals")}
        disabled={disabled}
        items={tags.map((tag) => ({ id: tag.tag, label: tag.tag }))}
        value={spec.tag_remove ?? []}
        onValueChange={(ids) => patch({ tag_remove: ids })}
        placeholder={t("observability.provisioning.tagRemovals")}
      />

      <h4 className="font-medium">{t("observability.provisioning.macros")}</h4>
      {macros.map((macro, index) => {
        const update = (value: Partial<Macro>) =>
          patch({ macros: macros.map((item, position) => (position === index ? { ...item, ...value } : item)) });
        return (
          <FormGrid key={index} className="gap-4 sm:grid-cols-2">
            <TextField
              id={`provisioning-macro-${index}-key`}
              label={t("observability.provisioning.macroKey")}
              value={macro.key}
              onChange={(value) => update({ key: value })}
              disabled={disabled}
            />
            <TextField
              id={`provisioning-macro-${index}-value`}
              label={t("observability.provisioning.macroValue")}
              value={macro.value}
              onChange={(value) => update({ value: value || null, secret_ref: null, macro_type: 0 })}
              disabled={disabled}
            />
            <AutomationSecretSelect
              label={t("observability.provisioning.macroSecret")}
              value={macro.secret_ref}
              onChange={(value) => update({ secret_ref: value, value: value ? null : macro.value, macro_type: value ? 1 : null })}
              secrets={secrets}
              noneLabel={t("observability.provisioning.usePlainValue")}
              disabled={disabled}
            />
            <Button
              type="button"
              variant="outline"
              disabled={disabled}
              onClick={() => patch({ macros: macros.filter((_, position) => position !== index) })}
            >
              {t("observability.provisioning.remove")}
            </Button>
          </FormGrid>
        );
      })}
      <Button
        type="button"
        variant="outline"
        disabled={disabled || macros.length >= 200}
        onClick={() => patch({ macros: [...macros, { key: "" }] })}
      >
        {t("observability.provisioning.addMacro")}
      </Button>
      <MultiSelect
        aria-label={t("observability.provisioning.macroRemovals")}
        disabled={disabled}
        items={macros.map((macro) => ({ id: macro.key, label: macro.key }))}
        value={spec.macro_remove ?? []}
        onValueChange={(ids) => patch({ macro_remove: ids })}
        placeholder={t("observability.provisioning.macroRemovals")}
      />

      <h4 className="font-medium">{t("observability.provisioning.inventory")}</h4>
      <FormSelect
        label={t("observability.provisioning.inventoryMode")}
        value={inventory.mode}
        onValueChange={(value) => patch({ inventory: { ...inventory, mode: value } })}
        options={[
          { value: "disabled", label: t("observability.provisioning.inventoryDisabled") },
          { value: "manual", label: t("observability.provisioning.inventoryManual") },
        ]}
        disabled={disabled}
      />
      {inventoryRows.map(([key, value], index) => (
        <div key={index} className="grid gap-4 sm:grid-cols-3">
          <TextField
            id={`provisioning-inventory-${index}-key`}
            label={t("observability.provisioning.inventoryKey")}
            value={key}
            onChange={(next) => {
              const rows = [...inventoryRows];
              rows[index] = [next, value];
              patch({ inventory: { ...inventory, fields: Object.fromEntries(rows) } });
            }}
            disabled={disabled}
          />
          <TextField
            id={`provisioning-inventory-${index}-value`}
            label={t("observability.provisioning.value")}
            value={value}
            onChange={(next) =>
              patch({ inventory: { ...inventory, fields: { ...inventory.fields, [key]: next } } })
            }
            disabled={disabled}
          />
          <Button
            type="button"
            variant="outline"
            disabled={disabled}
            onClick={() =>
              patch({
                inventory: {
                  ...inventory,
                  fields: Object.fromEntries(inventoryRows.filter((_, position) => position !== index)),
                },
              })
            }
          >
            {t("observability.provisioning.remove")}
          </Button>
        </div>
      ))}
      <Button
        type="button"
        variant="outline"
        disabled={disabled || inventoryRows.length >= 100}
        onClick={() => patch({ inventory: { ...inventory, fields: { ...inventory.fields, "": "" } } })}
      >
        {t("observability.provisioning.addField")}
      </Button>
      <MultiSelect
        aria-label={t("observability.provisioning.inventoryRemovals")}
        disabled={disabled}
        items={inventoryRows.map(([key]) => ({ id: key, label: key }))}
        value={spec.inventory_remove ?? []}
        onValueChange={(ids) => patch({ inventory_remove: ids })}
        placeholder={t("observability.provisioning.inventoryRemovals")}
      />

      <h4 className="font-medium">{t("observability.provisioning.tls")}</h4>
      <FormGrid className="gap-4 sm:grid-cols-2">
        <FormSelect
          id="provisioning-tls-connect"
          label={t("observability.provisioning.tlsConnect")}
          value={tls.connect == null ? "inherit" : String(tls.connect)}
          onValueChange={(value) => patch({ tls: { ...tls, connect: value === "inherit" ? null : Number(value) } })}
          options={[
            { value: "inherit", label: t("observability.provisioning.inherit") },
            { value: "1", label: t("observability.provisioning.tlsUnencrypted") },
            { value: "2", label: "PSK" },
            { value: "4", label: t("observability.provisioning.tlsCertificate") },
          ]}
          disabled={disabled}
        />
        <FormField label={t("observability.provisioning.tlsAccept")} help={t("observability.provisioning.tlsAcceptHint")}>
          <MultiSelect
            aria-label={t("observability.provisioning.tlsAccept")}
            items={[
              { id: "1", label: t("observability.provisioning.tlsUnencrypted") },
              { id: "2", label: "PSK" },
              { id: "4", label: t("observability.provisioning.tlsCertificate") },
            ]}
            value={[1, 2, 4].filter((value) => ((tls.accept ?? 0) & value) !== 0).map(String)}
            onValueChange={(values) => patch({ tls: { ...tls, accept: values.length ? values.reduce((mask, value) => mask | Number(value), 0) : null } })}
            placeholder={t("observability.provisioning.inherit")}
            disabled={disabled}
          />
        </FormField>
        <TextField
          id="provisioning-tls-issuer"
          label={t("observability.provisioning.tlsIssuer")}
          value={tls.issuer}
          onChange={(value) => patch({ tls: { ...tls, issuer: value || null } })}
          disabled={disabled}
        />
        <TextField
          id="provisioning-tls-subject"
          label={t("observability.provisioning.tlsSubject")}
          value={tls.subject}
          onChange={(value) => patch({ tls: { ...tls, subject: value || null } })}
          disabled={disabled}
        />
        <TextField
          id="provisioning-tls-psk-identity"
          label={t("observability.provisioning.pskIdentity")}
          value={tls.psk_identity}
          onChange={(value) => patch({ tls: { ...tls, psk_identity: value || null } })}
          disabled={disabled}
        />
        <AutomationSecretSelect
          label={t("observability.provisioning.pskSecret")}
          value={tls.psk_secret_ref}
          onChange={(value) => patch({ tls: { ...tls, psk_secret_ref: value } })}
          secrets={secrets}
          noneLabel={t("observability.provisioning.noSecret")}
          disabled={disabled}
        />
        <FormSelect
          id="provisioning-auto-create-groups"
          label={t("observability.provisioning.autoCreateGroups")}
          value={spec.auto_create_groups == null ? "inherit" : String(spec.auto_create_groups)}
          onValueChange={(value) => patch({ auto_create_groups: value === "inherit" ? null : value === "true" })}
          options={[
            { value: "inherit", label: t("observability.provisioning.inherit") },
            { value: "true", label: t("enabled") },
            { value: "false", label: t("disabled") },
          ]}
          disabled={disabled}
        />
        <TextField
          id="provisioning-group-name-template"
          label={t("observability.provisioning.groupNameTemplate")}
          value={spec.group_name_template}
          onChange={(value) => patch({ group_name_template: value || null })}
          disabled={disabled}
        />
      </FormGrid>
      <div className="flex flex-wrap gap-2">
        <Button variant="outline" onClick={onCancel}>{t("cancel")}</Button>
        <Button disabled={disabled} onClick={save}>{t("save")}</Button>
      </div>
    </section>
  );
}

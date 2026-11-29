import { useId, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { Button } from "@/shared/ui-primitives/button";
import { Input } from "@/shared/ui-primitives/input";
import FormField, { FormFieldControl } from "@/shared/ui-shared/FormField";
import FormSelect from "@/shared/ui-shared/FormSelect";
import FormSection from "@/shared/ui-shared/FormSection";
import { listSshOptions, type ConnConfSessionOptions, type SshOptionSpec } from "./api";

const INHERIT = "__inherit__";
const CATEGORIES = ["network", "authentication", "security", "session"];

function OptionField({ spec, value, onChange }: {
  spec: SshOptionSpec;
  value: string | undefined;
  onChange: (value: string | undefined) => void;
}) {
  const id = useId();
  const { t } = useTranslation();
  const help = t(`connectionConfig.ssh.help.${spec.keyword}`, { defaultValue: "" });
  const inherited = spec.default_value
    ? t("connectionConfig.ssh.inheritDefault", { value: spec.default_value })
    : t("connectionConfig.ssh.inherit");
  const choices = spec.kind === "boolean" ? ["yes", "no"] : spec.kind === "choice" ? spec.choices : [];
  const invalid = value !== undefined && (
    /[\r\n\0]/.test(value) || value.endsWith("\\") ||
    (choices.length > 0 && !choices.includes(value)) ||
    (spec.kind === "integer" && (
      !/^\d+$/.test(value) ||
      (spec.minimum != null && Number(value) < spec.minimum) ||
      (spec.maximum != null && Number(value) > spec.maximum)
    ))
  );
  const error = invalid
    ? spec.kind === "integer" && spec.minimum != null && spec.maximum != null
      ? t("connectionConfig.ssh.invalidRange", { minimum: spec.minimum, maximum: spec.maximum })
      : t("connectionConfig.ssh.invalidValue", { keyword: spec.keyword })
    : undefined;

  return <div className="min-w-0">
    {choices.length > 0 ? <FormSelect
      id={id}
      label={spec.keyword}
      value={value ?? INHERIT}
      onValueChange={next => onChange(next === INHERIT ? undefined : next)}
      options={[
        { value: INHERIT, label: inherited },
        ...choices.map(choice => ({ value: choice, label: choice })),
      ]}
      help={help || undefined}
      error={error}
          /> : <FormField htmlFor={id} label={spec.keyword} help={help || undefined} error={error}>
      <FormFieldControl><Input
        ref={element => { element?.setCustomValidity(error ?? ""); }}
        id={id}
        type={spec.kind === "integer" ? "number" : "text"}
        min={spec.minimum ?? undefined}
        max={spec.maximum ?? undefined}
        step={spec.kind === "integer" ? 1 : undefined}
        maxLength={8192}
        value={value ?? ""}
        placeholder={inherited}
        onChange={event => onChange(event.target.value === "" ? undefined : event.target.value)}
        className="min-w-0 text-sm"
        spellCheck={false}
        autoComplete="off"
      /></FormFieldControl>
    </FormField>}
    {value !== undefined && <Button type="button" size="sm" variant="ghost"
      aria-label={t("connectionConfig.ssh.resetOption", { keyword: spec.keyword })}
      className="mt-1 h-8 px-1 text-xs text-muted-foreground max-md:h-11 pointer-coarse:h-11"
      onClick={() => onChange(undefined)}>{t("connectionConfig.ssh.reset")}</Button>}
  </div>;
}

export default function SshOptionsField({ value, onChange }: {
  value: ConnConfSessionOptions | undefined;
  onChange: (value: ConnConfSessionOptions | undefined) => void;
}) {
  const { t } = useTranslation();
  const searchId = useId();
  const [search, setSearch] = useState("");
  const query = useQuery({
    queryKey: ["connection-config", "ssh-options"],
    queryFn: listSshOptions,
    staleTime: 300_000,
  });
  const raw = value?.openssh;
  const valid = raw === undefined || (
    raw !== null && typeof raw === "object" && !Array.isArray(raw) &&
    Object.values(raw).every(item => typeof item === "string")
  );
  const configured = valid ? raw ?? {} : {};
  const specs = query.data ?? [];
  const known = new Set(specs.map(spec => spec.keyword));
  const unsupported = Object.keys(configured).filter(key => !known.has(key));
  const needle = search.trim().toLocaleLowerCase();
  const filtered = specs.filter(spec => `${spec.keyword} ${t(`connectionConfig.ssh.help.${spec.keyword}`, { defaultValue: "" })}`
    .toLocaleLowerCase().includes(needle));
  const setOption = (keyword: string, next: string | undefined) => {
    const openssh = { ...configured };
    if (next === undefined) delete openssh[keyword];
    else openssh[keyword] = next;
    const options = { ...value };
    if (Object.keys(openssh).length) options.openssh = openssh;
    else delete options.openssh;
    onChange(Object.keys(options).length ? options : undefined);
  };

  return <FormSection title={t("connectionConfig.ssh.title")}
    description={t("connectionConfig.ssh.description")} contentClassName="flex flex-col gap-4">
    <FormSelect label={t("connectionConfig.ssh.shell")} value={value?.shell ?? INHERIT}
      options={[
        { value: INHERIT, label: t("connectionConfig.ssh.inherit") },
        { value: "sh", label: "sh" }, { value: "powershell", label: "PowerShell" }, { value: "cmd", label: "cmd" },
      ]}
      onValueChange={next => {
        const options = { ...value };
        if (next === "sh" || next === "powershell" || next === "cmd") options.shell = next;
        else delete options.shell;
        onChange(Object.keys(options).length ? options : undefined);
      }} />
    {query.isPending ? <p role="status" className="text-sm text-muted-foreground">{t("loading")}</p>
      : query.isError ? <div role="alert" className="flex flex-wrap items-center gap-2">
        <p className="text-sm text-destructive">{t("connectionConfig.ssh.loadFailed")}</p>
        <Button type="button" variant="outline" size="sm" className="max-md:min-h-11 pointer-coarse:min-h-11" onClick={() => { void query.refetch(); }}>{t("retry")}</Button>
      </div> : !valid ? <div className="space-y-2">
        <p role="alert" className="text-sm text-destructive">{t("connectionConfig.ssh.invalidStored")}</p>
        <Button type="button" variant="outline" size="sm" className="max-md:min-h-11 pointer-coarse:min-h-11" onClick={() => {
          const options = { ...value };
          delete options.openssh;
          onChange(Object.keys(options).length ? options : undefined);
        }}>{t("connectionConfig.ssh.resetInvalid")}</Button>
      </div> : <>
        <FormField htmlFor={searchId} label={t("connectionConfig.ssh.search")}>
          <FormFieldControl><Input id={searchId} value={search} onChange={event => setSearch(event.target.value)}
            type="search" placeholder="ServerAliveInterval, Ciphers, RemoteCommand"
            className="text-sm" /></FormFieldControl>
        </FormField>
        {unsupported.length > 0 && <div role="alert" className="space-y-2 text-sm text-destructive">
          <p>{t("connectionConfig.ssh.unsupported")}</p>
          {unsupported.map(keyword => <div key={keyword} className="flex min-w-0 flex-wrap items-center justify-between gap-2">
            <span className="break-all">{keyword}</span>
            <Button type="button" variant="outline" size="sm" className="max-md:min-h-11 pointer-coarse:min-h-11"
              aria-label={t("connectionConfig.ssh.removeOption", { keyword })}
              onClick={() => setOption(keyword, undefined)}>{t("delete")}</Button>
          </div>)}
        </div>}
        {filtered.length === 0 && <p role="status" className="text-sm text-muted-foreground">{t("connectionConfig.ssh.noMatches")}</p>}
        {CATEGORIES.map(category => {
          const fields = filtered.filter(spec => spec.category === category);
          if (!fields.length) return null;
          const count = fields.filter(spec => configured[spec.keyword] !== undefined).length;
          return <details key={`${category}-${needle ? "search" : "all"}`}
            open={needle || count > 0 ? true : undefined}
            className="group rounded-md border border-border">
            <summary className="cursor-pointer px-3 py-3 text-sm font-medium focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring">
              {t(`connectionConfig.ssh.categories.${category}`)}
              {count > 0 && <span className="ml-2 text-xs font-normal text-muted-foreground">{t("connectionConfig.ssh.overrides", { count })}</span>}
            </summary>
            <div className="grid min-w-0 grid-cols-1 gap-x-5 gap-y-4 border-t border-border p-3 sm:grid-cols-2">
              {fields.map(spec => <OptionField key={spec.keyword} spec={spec}
                value={configured[spec.keyword]} onChange={next => setOption(spec.keyword, next)} />)}
            </div>
          </details>;
        })}
      </>}
  </FormSection>;
}

import {
  ACCOUNT_SETTINGS_ROUTE,
  ACCOUNT_SETTINGS_SECTION_PARAM,
  type SettingsHrefContext,
} from "@/shared/settings/navigation";

export const USER_CREDENTIAL_NEW_ROUTE = `${ACCOUNT_SETTINGS_ROUTE}/credentials/new`;

export const USER_TOKEN_NEW_ROUTE = `${ACCOUNT_SETTINGS_ROUTE}/tokens/new`;

export function userCredentialEditHref(id: string): string {
  return `${ACCOUNT_SETTINGS_ROUTE}/credentials/${encodeURIComponent(id)}/edit`;
}

/** Link to a routed account editor, dropping the account-only query keys. */
export function userSettingsEditorHref(path: string, context: SettingsHrefContext): string {
  const params = new URLSearchParams(context.search);
  params.delete(ACCOUNT_SETTINGS_SECTION_PARAM);
  params.delete("create");
  const search = params.toString();
  return `${path}${search ? `?${search}` : ""}${context.hash ?? ""}`;
}

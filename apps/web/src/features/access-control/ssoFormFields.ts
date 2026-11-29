/**
 * Static labels of the SSO configuration form.
 *
 * The form is rendered by the access-control feature, not by the shared settings
 * catalog, so its field titles are projected into search from this owner rather
 * than restated in the search feature. Only labels are listed: the form's values
 * (including the client secret) are never read, indexed or returned. The form has
 * no stable per-field focus id (React `useId`), so a search destination points at
 * the SSO page itself and does not promise control focus.
 */

/** Route that renders the SSO form, owned by the access-control navigation. */
export const SSO_SETTINGS_ROUTE = "/access-control?tab=sso";

export interface SsoFormField {
  /** Stable, language-independent identity of the field. */
  key: "issuerUrl" | "clientId" | "clientSecret" | "redirectUri" | "scopes" | "groupClaim";
  /** Label key rendered by the form and searched by the palette. */
  labelKey: string;
}

/** Form order, used by the rendered form and by the search projection. */
export const SSO_FORM_FIELDS: readonly SsoFormField[] = [
  { key: "issuerUrl", labelKey: "accessControl.sso.issuerUrl" },
  { key: "clientId", labelKey: "accessControl.sso.clientId" },
  { key: "clientSecret", labelKey: "accessControl.sso.clientSecret" },
  { key: "redirectUri", labelKey: "accessControl.sso.redirectUri" },
  { key: "scopes", labelKey: "accessControl.sso.scopes" },
  { key: "groupClaim", labelKey: "accessControl.users.authSources.oidc" },
];

/** Label key of one field, for the form's own `FormField` labels. */
export function ssoFieldLabelKey(key: SsoFormField["key"]): string {
  return SSO_FORM_FIELDS.find((field) => field.key === key)?.labelKey ?? "";
}

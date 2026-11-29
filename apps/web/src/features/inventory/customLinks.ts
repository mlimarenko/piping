import { apiClient, unwrap } from "@/shared/api/client";
import type { components } from "@/shared/api/schema.gen";
import type { Resource } from "@/shared/api/types";

export type CustomLink = components["schemas"]["CustomLinkResponse"];
export type CustomLinkListResponse = components["schemas"]["CustomLinkListResponse"];
export type CustomLinkWriteRequest = components["schemas"]["CustomLinkWriteRequest"];
export type CustomLinkPreviewRequest = components["schemas"]["CustomLinkPreviewRequest"];
export type CustomLinkPreviewResponse = components["schemas"]["CustomLinkPreviewResponse"];

const MAX_RENDERED_URL_LEN = 2048;
const VAR_NAME_RE = /^[a-z0-9_.-]{1,64}$/;
const FORBIDDEN_VAR_TOKENS = [
  "secret",
  "password",
  "passwd",
  "token",
  "credential",
  "private_key",
  "api_key",
  "apikey",
  "auth",
];

function hasControlChars(value: string): boolean {
  for (let i = 0; i < value.length; i += 1) {
    const code = value.charCodeAt(i);
    if (code < 0x20 || code === 0x7f) return true;
  }
  return false;
}

export async function listCustomLinks(
  params?: { object_type?: string; enabled?: boolean },
  signal?: AbortSignal,
): Promise<CustomLinkListResponse> {
  return unwrap(
    await apiClient.GET("/api/v1/inventory/custom-links", {
      params: { query: params },
      signal,
    }),
  );
}

export async function createCustomLink(body: CustomLinkWriteRequest): Promise<CustomLink> {
  return unwrap(
    await apiClient.POST("/api/v1/inventory/custom-links", { body }),
  );
}

export async function updateCustomLink(
  id: string,
  body: CustomLinkWriteRequest,
): Promise<CustomLink> {
  return unwrap(
    await apiClient.PUT("/api/v1/inventory/custom-links/{id}", {
      params: { path: { id } },
      body,
    }),
  );
}

export async function deleteCustomLink(id: string): Promise<void> {
  await apiClient.DELETE("/api/v1/inventory/custom-links/{id}", {
    params: { path: { id } },
  });
}

export async function previewCustomLink(
  body: CustomLinkPreviewRequest,
): Promise<CustomLinkPreviewResponse> {
  return unwrap(
    await apiClient.POST("/api/v1/inventory/custom-links/preview", { body }),
  );
}

/** Extract safe non-secret string variables from a visible inventory resource. */
export function resourceCustomLinkVariables(
  resource: Resource,
  raw?: Record<string, unknown>,
): Record<string, string> {
  const vars: Record<string, string> = {};
  const add = (key: string, value: unknown) => {
    if (typeof value === "string" && value.trim()) {
      vars[key] = value.trim();
    } else if (typeof value === "number" && Number.isFinite(value)) {
      vars[key] = String(value);
    }
  };
  add("id", resource.id);
  add("name", resource.name);
  add("slug", resource.slug ?? raw?.slug);
  add("status", resource.status ?? raw?.status);
  add("serial", resource.serial ?? raw?.serial);
  add("asset_tag", resource.assetTag ?? raw?.asset_tag);
  add("site", resource.site);
  add("tenant", resource.tenant);
  add("role", resource.role);
  add("rack", raw?.rack_name ?? raw?.rack);
  add("primary_ip", resource.primaryIp);
  return vars;
}

export interface RenderedCustomLink {
  id: string;
  label: string;
  origin: string;
  url: string;
  newWindow: boolean;
}

export interface CustomLinkRenderOutcome {
  ok: boolean;
  link: RenderedCustomLink | null;
  missingVariables: string[];
  error: string | null;
}

/**
 * Client-side mirror of the backend strict fixed-origin HTTP(S) custom link
 * renderer. Never executes HTML, never changes origin, percent-encodes every
 * substituted path/query value, and rejects forbidden schemes/userinfo/CRLF.
 */
export function renderCustomLinkClient(
  def: Pick<
    CustomLink,
    "id" | "label_template" | "origin" | "path_template" | "query_template" | "new_window"
  >,
  variables: Record<string, string>,
): CustomLinkRenderOutcome {
  const fail = (error: string): CustomLinkRenderOutcome => ({
    ok: false,
    link: null,
    missingVariables: [],
    error,
  });

  if (hasControlChars(def.origin) || hasControlChars(def.label_template) || hasControlChars(def.path_template)) {
    return fail("Control characters are not allowed");
  }

  let parsedOrigin: URL;
  try {
    parsedOrigin = new URL(def.origin.trim());
  } catch {
    return fail("Invalid origin URL");
  }
  if (parsedOrigin.protocol !== "http:" && parsedOrigin.protocol !== "https:") {
    return fail(`Forbidden scheme: ${parsedOrigin.protocol}`);
  }
  if (parsedOrigin.username || parsedOrigin.password) {
    return fail("Userinfo is forbidden in origin");
  }
  if ((parsedOrigin.pathname && parsedOrigin.pathname !== "/") || parsedOrigin.search || parsedOrigin.hash) {
    return fail("Origin must contain only scheme, host, and optional port");
  }
  const canonicalOrigin = parsedOrigin.origin;

  const pathTpl = def.path_template.trim() || "/";
  if (!pathTpl.startsWith("/") || pathTpl.startsWith("//") || pathTpl.includes("?") || pathTpl.includes("#")) {
    return fail("Invalid path template");
  }

  const missing: string[] = [];
  const substitute = (tpl: string, encode: boolean): string | null => {
    let errorFound = false;
    const out = tpl.replace(/\{\{([^}]+)\}\}/g, (_match, rawKey: string) => {
      const key = rawKey.trim();
      if (!VAR_NAME_RE.test(key) || FORBIDDEN_VAR_TOKENS.some((t) => key.includes(t))) {
        errorFound = true;
        return "";
      }
      const val = variables[key]?.trim();
      if (!val) {
        if (!missing.includes(key)) missing.push(key);
        return "";
      }
      if (hasControlChars(val)) {
        errorFound = true;
        return "";
      }
      return encode ? encodeURIComponent(val) : val;
    });
    return errorFound ? null : out;
  };

  const label = substitute(def.label_template.trim(), false);
  const renderedPath = substitute(pathTpl, true);
  if (label === null || renderedPath === null || renderedPath.startsWith("//")) {
    return fail("Invalid template variable or value");
  }

  const queryPairs: string[] = [];
  for (const [k, vTpl] of Object.entries(def.query_template ?? {})) {
    if (!k.trim() || hasControlChars(k) || hasControlChars(vTpl)) {
      return fail("Invalid query parameter");
    }
    const renderedVal = substitute(vTpl, true);
    if (renderedVal === null) return fail("Invalid query template variable");
    queryPairs.push(`${encodeURIComponent(k.trim())}=${renderedVal}`);
  }

  if (missing.length > 0) {
    return { ok: false, link: null, missingVariables: missing, error: null };
  }

  const full = `${canonicalOrigin}${renderedPath}${queryPairs.length > 0 ? `?${queryPairs.join("&")}` : ""}`;
  if (full.length > MAX_RENDERED_URL_LEN) {
    return fail("Rendered URL exceeds maximum length");
  }

  let verified: URL;
  try {
    verified = new URL(full);
  } catch {
    return fail("Rendered URL is invalid");
  }
  if (verified.origin !== canonicalOrigin || verified.username || verified.password) {
    return fail("Rendered URL attempted to change origin");
  }

  return {
    ok: true,
    link: {
      id: def.id,
      label,
      origin: canonicalOrigin,
      url: verified.toString(),
      newWindow: def.new_window,
    },
    missingVariables: [],
    error: null,
  };
}

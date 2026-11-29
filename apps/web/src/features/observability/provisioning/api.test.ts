import createClient from "openapi-fetch";
import { beforeEach, expect, it, vi } from "vitest";
import type { paths } from "@/shared/api/schema.gen";
import type * as ClientModule from "@/shared/api/client";
import { activatePolicy, adoptHost, getPreview, getWriterCredential, setWriterCredential } from "./api";

const fetchMock = vi.hoisted(() => vi.fn());
vi.mock("@/shared/api/client", async (original) => ({
  ...(await original<typeof ClientModule>()),
  apiClient: createClient<paths>({ baseUrl: window.location.origin, fetch: fetchMock }),
}));

const policy = { id: "policy", query_source_id: "source", scope_type: "global", scope_id: null, name: "Name", enabled: true, writer_enabled: true, spec: {}, revision: 4 };
const binding = { id: "binding", query_source_id: "source", object_kind: "device", object_id: "object", object_name: "host", zabbix_hostid: "123", state: "pending", revision: 1, applied_revision: null, last_error: null, last_synced_at: null };
const response = (body: unknown, status = 200) => new Response(JSON.stringify(body), {
  status, headers: { "Content-Type": "application/json" },
});
beforeEach(() => fetchMock.mockReset());

it("loads the writer binding through the canonical client for the exact source", async () => {
  fetchMock.mockResolvedValueOnce(response({ query_source_id: "source", writer_bound: true }));
  await expect(getWriterCredential("source")).resolves.toEqual({ query_source_id: "source", writer_bound: true });
  const request = fetchMock.mock.calls[0]?.[0] as Request;
  expect(new URL(request.url).pathname).toBe("/api/v1/monitoring/zabbix/provisioning/sources/source/writer-credential");
  expect(request.method).toBe("GET");
});

it("rejects a writer status for a different source", async () => {
  fetchMock.mockResolvedValueOnce(response({ query_source_id: "other", writer_bound: true }));
  await expect(getWriterCredential("source")).rejects.toThrow("Writer credential source mismatch");
});

it("retains matched policy IDs from the preview", async () => {
  fetchMock.mockResolvedValueOnce(response({
    source_id: "source", object_kind: "device", object_id: "object", object_name: "host",
    has_policy: true, writer_enabled: false, policy_revision: 5, matched_policy_ids: ["tenant"],
    desired: null, current_hostid: null, current_name: null, owned_by_piping: false,
    can_activate: true, activation_blockers: [], conflicts: [], warnings: [], changes: [],
  }));
  await expect(getPreview("source", "device", "object")).resolves.toMatchObject({ matched_policy_ids: ["tenant"] });
  const request = fetchMock.mock.calls[0]?.[0] as Request;
  expect(new URL(request.url).searchParams.get("object_id")).toBe("object");
});

it("sends writer binding and clearing using PUT", async () => {
  fetchMock.mockImplementation(() => Promise.resolve(response({ query_source_id: "source", writer_bound: true })));
  await setWriterCredential("source", "secret-reference");
  await setWriterCredential("source", null);
  const requests = fetchMock.mock.calls.map((call) => call[0] as Request);
  expect(requests.map((request) => request.method)).toEqual(["PUT", "PUT"]);
  expect(await requests[0]!.clone().json()).toEqual({ secret_id: "secret-reference" });
  expect(await requests[1]!.clone().json()).toEqual({ secret_id: null });
});

it("sends explicit confirmation and the selected policy revision for writes", async () => {
  fetchMock.mockResolvedValueOnce(response(policy)).mockResolvedValueOnce(response(binding, 201));
  await activatePolicy("policy", 4);
  await adoptHost("source", "device", "object", "123");
  const activation = fetchMock.mock.calls[0]?.[0] as Request;
  const adoption = fetchMock.mock.calls[1]?.[0] as Request;
  expect(await activation.clone().json()).toEqual({ preview_revision: 4, confirm: true });
  expect(await adoption.clone().json()).toEqual({
    query_source_id: "source", object_kind: "device", object_id: "object", hostid: "123", confirm: true,
  });
});

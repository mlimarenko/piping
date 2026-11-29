import { http, HttpResponse } from "msw";
import { findById, insert, remove, rows, update } from "./store";

const root = "monitoring/zabbix/provisioning";
const endpoint = `*/api/v1/${root}`;
const notFound = () => HttpResponse.json({ message: "Demo record not found." }, { status: 404 });
const list = (items: unknown[]) => HttpResponse.json({ items, total: items.length });
const sourceRecords = (collection: string, request: Request) => {
  const source = new URL(request.url).searchParams.get("source_id");
  return rows(`${root}/${collection}`).filter((record) => !source || record.query_source_id === source);
};

export const provisioningHandlers = [
  http.get(`${endpoint}/sources/:id/catalog`, ({ params }) => {
    const record = findById(`${root}/catalogs`, String(params.id));
    return record ? HttpResponse.json(record) : notFound();
  }),
  http.post(`${endpoint}/sources/:id/catalog/refresh`, ({ params }) => {
    const id = String(params.id);
    return findById(`${root}/catalogs`, id)
      ? HttpResponse.json(update(`${root}/catalogs`, id, { fetched_at: new Date().toISOString() }))
      : notFound();
  }),
  http.get(`${endpoint}/sources/:id/writer-credential`, ({ params }) => HttpResponse.json({
    query_source_id: String(params.id),
    writer_bound: !!findById(`${root}/writers`, String(params.id))?.secret_id,
  })),
  http.put(`${endpoint}/sources/:id/writer-credential`, async ({ params, request }) => {
    const id = String(params.id);
    const body = await request.json() as { secret_id?: string | null };
    const source = findById("monitoring/query-sources", id);
    if (!source) return notFound();
    if (body.secret_id && (!findById("automation-secrets", body.secret_id) || source.credential_ref === body.secret_id)) {
      return HttpResponse.json({ message: "Select a separate named writer secret." }, { status: 400 });
    }
    update(`${root}/writers`, id, { secret_id: body.secret_id ?? null });
    return HttpResponse.json({ query_source_id: id, writer_bound: !!body.secret_id });
  }),
  http.get(`${endpoint}/policies`, ({ request }) => list(sourceRecords("policies", request))),
  http.post(`${endpoint}/policies`, async ({ request }) => {
    const body = await request.json() as Record<string, unknown>;
    return HttpResponse.json(insert(`${root}/policies`, { ...body, writer_enabled: false, revision: 1 }), { status: 201 });
  }),
  http.put(`${endpoint}/policies/:id`, async ({ params, request }) => {
    const id = String(params.id);
    const current = findById(`${root}/policies`, id);
    if (!current) return notFound();
    const body = await request.json() as Record<string, unknown>;
    return HttpResponse.json(update(`${root}/policies`, id, { ...body, revision: Number(current.revision) + 1 }));
  }),
  http.delete(`${endpoint}/policies/:id`, ({ params }) => {
    remove(`${root}/policies`, String(params.id));
    return new HttpResponse(null, { status: 204 });
  }),
  http.post(`${endpoint}/policies/:id/activate`, async ({ params, request }) => {
    const id = String(params.id);
    const policy = findById(`${root}/policies`, id);
    if (!policy) return notFound();
    const body = await request.json() as { preview_revision?: number; confirm?: boolean };
    if (!body.confirm || body.preview_revision !== policy.revision) {
      return HttpResponse.json({ message: "Preview revision changed." }, { status: 409 });
    }
    if (!findById(`${root}/writers`, String(policy.query_source_id))?.secret_id) {
      return HttpResponse.json({ message: "Bind a named writer secret first." }, { status: 400 });
    }
    return HttpResponse.json(update(`${root}/policies`, id, { writer_enabled: true }));
  }),
  http.get(`${endpoint}/sources/:id/preview`, ({ params, request }) => {
    const sourceId = String(params.id);
    const query = new URL(request.url).searchParams;
    const kind = query.get("object_kind");
    const objectId = query.get("object_id") ?? "";
    const object = kind === "device" || kind === "virtual_machine"
      ? findById(`inventory/${kind === "device" ? "devices" : "virtual_machines"}`, objectId)
      : undefined;
    if (!object) return notFound();
    // This fixture shows one seeded plan, not a second policy resolver.
    const policy = rows(`${root}/policies`).find((item) =>
      item.query_source_id === sourceId && item.scope_type === "global" && item.enabled);
    const binding = rows(`${root}/bindings`).find((item) =>
      item.query_source_id === sourceId && item.object_kind === kind && item.object_id === objectId);
    const writer = !!findById(`${root}/writers`, sourceId)?.secret_id;
    return HttpResponse.json({
      source_id: sourceId, object_kind: kind, object_id: objectId, object_name: object.name,
      has_policy: !!policy, writer_enabled: !!policy?.writer_enabled, policy_revision: policy?.revision ?? null,
      matched_policy_ids: policy ? [policy.id] : [], desired: policy ? { name: object.name } : null,
      desired_hash: null, current_hostid: binding?.zabbix_hostid ?? null, current_name: binding?.remote_name ?? null,
      owned_by_piping: !!binding, can_activate: !!policy && writer,
      activation_blockers: writer ? [] : ["Bind a named writer secret first."], conflicts: [],
      warnings: ["Synthetic demo plan. No external Zabbix host is created or changed."],
      changes: policy ? [{ action: "configure", target: "host", detail: "Synthetic inventory host plan." }] : [],
    });
  }),
  http.get(`${endpoint}/bindings`, ({ request }) => {
    const includeRetired = new URL(request.url).searchParams.get("include_retired") === "true";
    return list(sourceRecords("bindings", request).filter((item) => includeRetired || !item.retired_at));
  }),
  http.post(`${endpoint}/bindings/adopt`, async ({ request }) => {
    const body = await request.json() as Record<string, unknown>;
    if (!body.confirm || typeof body.hostid !== "string" || !/^[1-9]\d*$/.test(body.hostid)) {
      return HttpResponse.json({ message: "Select a host and confirm adoption." }, { status: 400 });
    }
    const object = findById(`inventory/${body.object_kind === "device" ? "devices" : "virtual_machines"}`, String(body.object_id));
    if (!object) return notFound();
    return HttpResponse.json(insert(`${root}/bindings`, {
      query_source_id: body.query_source_id, source_name: "Zabbix (demo)", object_kind: body.object_kind,
      object_id: body.object_id, object_name: object.name, zabbix_hostid: body.hostid, remote_name: object.name,
      managed: true, state: "paused", revision: 1, applied_revision: null, desired_hash: null,
      last_error: null, last_synced_at: null, retired_at: null, updated_at: new Date().toISOString(),
    }), { status: 201 });
  }),
  http.post(`${endpoint}/bindings/:id/:action`, ({ params }) => {
    const id = String(params.id), action = String(params.action);
    if (!findById(`${root}/bindings`, id)) return notFound();
    if (!["pause", "resume", "retire", "reconcile"].includes(action)) return notFound();
    const timestamp = new Date().toISOString();
    update(`${root}/bindings`, id, {
      state: action === "retire" ? "retired" : action === "pause" ? "paused" : "pending",
      retired_at: action === "retire" ? timestamp : null,
    });
    insert(`${root}/journal`, {
      binding_id: id, action, outcome: "demo", revision: 1, summary: "Synthetic demo action; no remote write.",
      error_code: null, details: {}, created_at: timestamp,
    });
    return new HttpResponse(null, { status: 204 });
  }),
  http.get(`${endpoint}/journal`, ({ request }) => {
    const binding = new URL(request.url).searchParams.get("binding_id");
    return list(rows(`${root}/journal`).filter((item) => !binding || item.binding_id === binding));
  }),
  http.get(`${endpoint}/summary`, () => {
    const bindings = rows(`${root}/bindings`);
    const states = ["active", "pending", "paused", "conflict", "uncertain", "error", "missing", "retired"];
    return HttpResponse.json({
      total: bindings.length, due_work: 0,
      ...Object.fromEntries(states.map((state) => [state, bindings.filter((item) => item.state === state).length])),
    });
  }),
];

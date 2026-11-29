import { act, fireEvent, screen, waitFor, within } from "@testing-library/react";
import { render } from "@/test/pageChrome";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import type { ReactElement } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import "@/shared/i18n";
import { changeAppLanguage } from "@/shared/i18n";
import i18n from "i18next";
import AuditLog from "./AuditLog";
import type { AuditEntry } from "@/shared/api/types";
import { AllPermissions } from "@/test/permissions";
import { ApiError } from "@/shared/api/client";
import { formatAuditTimestamp, formatAuditTimestampUtc } from "./lib/auditTime";

function expectHint(element: HTMLElement, value: string) {
  expect(element).not.toHaveAttribute("title");
  fireEvent.focus(element);
  expect(screen.getByRole("tooltip")).toHaveTextContent(value);
  fireEvent.blur(element);
}

const apiMocks = vi.hoisted(() => ({
  listAuditLogs: vi.fn(),
  getAuditLog: vi.fn(),
  searchAuditTargets: vi.fn(),
  searchAuditActors: vi.fn(),
  listAuditEventTypes: vi.fn(),
}));

vi.mock("@/features/audit/api", () => ({
  listAuditLogs: apiMocks.listAuditLogs,
  getAuditLog: apiMocks.getAuditLog,
  searchAuditTargets: apiMocks.searchAuditTargets,
  searchAuditActors: apiMocks.searchAuditActors,
  listAuditEventTypes: apiMocks.listAuditEventTypes,
}));

vi.mock("@/shared/hooks/useTablePageSize", () => ({
  useTablePageSize: () => ({ value: 25, setValue: vi.fn() }),
}));

function renderAuditLog(ui: ReactElement = <AuditLog />) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  const view = render(
    <QueryClientProvider client={client}>
      <AllPermissions>{ui}</AllPermissions>
    </QueryClientProvider>,
  );
  return { ...view, client };
}

/** The shared funnel trigger for an audit column. */
function columnFunnel(key: string): HTMLElement {
  const trigger = document.querySelector<HTMLElement>(
    `button[data-column-filter-key="${key}"]`,
  );
  if (!trigger) throw new Error(`No column funnel for ${key}`);
  return trigger;
}

/** The open funnel body for one audit column. */
function funnelPanel(key: string): HTMLElement {
  const panel = document.querySelector<HTMLElement>(
    `[data-column-filter-content="true"][data-column-filter-key="${key}"]`,
  );
  if (!panel) throw new Error(`No open funnel panel for ${key}`);
  return panel;
}

function lastAuditQuery(): Record<string, unknown> {
  const calls = apiMocks.listAuditLogs.mock.calls;
  return (calls.at(-1)?.[0] ?? {}) as Record<string, unknown>;
}

/** A hand-off promise the test resolves/rejects to control query timing. */
function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

/** MCP tool-call entry: channel badge, decision result, `mcp.` info style. */
const mcpEntry: AuditEntry = {
  id: "evt-mcp-1",
  timestamp: "2026-07-15T10:00:00Z",
  actor: "Alice",
  actorKind: "mcp_agent",
  action: "mcp.tool.invoked",
  resourceType: "device",
  resourceId: "dev-1",
  context: { outcome: "succeeded", decision: "allowed", correlation: { request_id: "123e4567-e89b-12d3-a456-426614174000" }, display: {} },
  actorRef: { kind: "user", id: "u-1", label: "Alice" },
  targetRef: { kind: "device", id: "dev-1", label: "router01", secondary: "site-a" },
  details: { decision: "allowed", tool: "ssh.exec", protocol: "ssh", via: "CI token" },
};

/** Created entry: positive style, no decision/status → em-dash result. */
const createdEntry: AuditEntry = {
  id: "evt-pb-1",
  timestamp: "2026-07-15T09:00:00Z",
  actor: "Bob",
  actorKind: "user",
  action: "playbook.created",
  resourceType: "playbook",
  resourceId: "pb-1",
  context: { outcome: "unknown", correlation: {}, display: {} },
  actorRef: { kind: "user", id: "u-2", label: "Bob" },
  targetRef: { kind: "playbook", id: "pb-1", label: "Deploy web" },
  details: {},
};

/** Failed entry: negative style, result derived from `status`. */
const failedEntry: AuditEntry = {
  id: "evt-sess-1",
  timestamp: "2026-07-15T08:00:00Z",
  actor: "Carol",
  actorKind: "user",
  action: "connection.session.failed",
  resourceType: "connection_session",
  resourceId: "sess-1",
  context: { outcome: "failed", state: { domain: "session", value: "failed" }, correlation: {}, display: {} },
  actorRef: { kind: "user", id: "u-3", label: "Carol" },
  targetRef: { kind: "connection_session", id: "sess-1", label: "SSH to host9" },
  details: { status: "failed" },
};

/**
 * Wire shapes of the observer audit gate: the admission record is `unknown`
 * (authorization is known, a visible display is not), the stop is
 * `not_applicable` with a disconnected transport, and the denial is decided.
 */
const observeEntry = (id: string, action: string, context: AuditEntry["context"]): AuditEntry => ({
  id,
  timestamp: "2026-07-15T11:00:00Z",
  actor: "Dana",
  actorKind: "user",
  action,
  resourceType: "connection_session",
  resourceId: "sess-1",
  context,
  actorRef: { kind: "user", id: "u-4", label: "Dana" },
  targetRef: { kind: "connection_session", id: "sess-1", label: "SSH to host9" },
  details: {},
});
const observeStarted = observeEntry("evt-observe-1", "connection.session.observe.started", {
  outcome: "unknown", decision: "allowed", emitter: { kind: "api" }, correlation: { session_id: "sess-1" }, display: {},
});
const observeStopped = observeEntry("evt-observe-2", "connection.session.observe.stopped", {
  outcome: "not_applicable", state: { domain: "transport", value: "disconnected" }, emitter: { kind: "api" }, correlation: { session_id: "sess-1" }, display: {},
});
const observeDenied = observeEntry("evt-observe-3", "connection.session.observe.denied", {
  outcome: "denied", decision: "denied", emitter: { kind: "api" }, correlation: { session_id: "sess-1" }, display: {},
});
/** A refused second operator leg; the live session keeps running, so no state. */
const attachDenied = observeEntry("evt-attach-denied", "connection.session.websocket.attach_denied", {
  outcome: "denied", emitter: { kind: "system" }, correlation: { session_id: "sess-1" }, display: {},
});

const targetFilter = {
  id: "device-filter-1",
  kind: "device",
  label: "Edge camera",
  secondary: "198.51.100.10",
  target_type: "device",
};

function envelope(items: AuditEntry[], total = items.length) {
  return { items, total, limit: 25, offset: 0 };
}

beforeEach(() => {
  apiMocks.searchAuditTargets.mockResolvedValue([]);
  apiMocks.searchAuditActors.mockResolvedValue([]);
  apiMocks.listAuditEventTypes.mockResolvedValue([
    "connection.session.failed",
    "mcp.tool.invoked",
    "playbook.created",
  ]);
  apiMocks.getAuditLog.mockImplementation(async (id: string) => {
    const response = await apiMocks.listAuditLogs.mock.results.at(-1)?.value;
    return response.items.find((item: AuditEntry) => item.id === id) ?? mcpEntry;
  });
});

afterEach(() => {
  vi.clearAllMocks();
});

describe("AuditLog rendering", () => {
  it("replaces cached audit rows and an open detail with denial after a forbidden refetch", async () => {
    await changeAppLanguage("en");
    apiMocks.listAuditLogs.mockResolvedValue(envelope([mcpEntry]));
    const { client } = renderAuditLog();
    await screen.findByText("Alice");
    fireEvent.click(screen.getByRole("button", { name: "Details" }));
    await screen.findByRole("dialog");
    apiMocks.listAuditLogs.mockRejectedValue(new ApiError({ status: 403, message: "Forbidden" }));
    await act(async () => { await client.refetchQueries({ queryKey: ["audit"] }); });
    expect(await screen.findByText(i18n.t("accessDenied.body"))).toBeInTheDocument();
    expect(screen.queryByText("Alice")).not.toBeInTheDocument();
    expect(screen.queryByRole("table")).not.toBeInTheDocument();
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
  });

  it("exposes the exact UTC timestamp on keyboard focus", async () => {
    apiMocks.listAuditLogs.mockResolvedValue(envelope([mcpEntry]));
    renderAuditLog();
    const local = formatAuditTimestamp(mcpEntry.timestamp, i18n.resolvedLanguage ?? i18n.language);
    const timestamp = await screen.findByText(local);
    expectHint(timestamp, formatAuditTimestampUtc(mcpEntry.timestamp));
  });

  it("PIP-205 shows Russian initiator and truthful target types with advanced actor filtering", async () => {
    await changeAppLanguage("ru");
    const entry = (id: string, resourceType: string): AuditEntry => ({ ...createdEntry, id, resourceType, resourceId: id, targetRef: undefined });
    apiMocks.listAuditLogs.mockResolvedValue(envelope([entry("target-1", "connection_target"), entry("target-2", "secret_variable"), { ...entry("target-3", "historical_kind"), action: "historical.action" }, entry("target-4", "connection.target")]));
    const view = renderAuditLog();
    try {
      expect(await screen.findByRole("columnheader", { name: /Инициатор/ })).toBeInTheDocument();
      await screen.findByText(i18n.t("accessControl.policies.resourceTypes.connection_target"));
      const rows = screen.getAllByRole("row").slice(1);
      expectHint(within(rows[0]!).getByText(i18n.t("accessControl.policies.resourceTypes.connection_target")), "connection_target");
      expectHint(within(rows[1]!).getByText(i18n.t("accessControl.policies.resourceTypes.secret_variable")), "secret_variable");
      expectHint(within(rows[2]!).getByText("Неизвестный тип цели"), "historical_kind");
      expectHint(within(rows[3]!).getByText("Неизвестный тип цели"), "connection.target");
      expectHint(within(rows[2]!).getByText("Historical action"), "historical.action");
      fireEvent.click(screen.getAllByRole("button", { name: "Детали" })[1]!);
      const dialog = await screen.findByRole("dialog");
      expect(await within(dialog).findByText("Секретная переменная (secret_variable)")).toBeVisible();
      fireEvent.click(within(dialog).getByRole("button", { name: /закрыть|close/i }));
      expect(screen.queryByLabelText("ID инициатора")).toBeNull();
      expect(screen.getByRole("combobox", { name: "Канал" })).toBeInTheDocument();
      expect(columnFunnel("action")).toBeInTheDocument();
      expect(columnFunnel("actor")).toBeInTheDocument();
      fireEvent.click(columnFunnel("target"));
      fireEvent.click(screen.getByRole("combobox", { name: "Тип цели" }));
      expect(await screen.findByRole("option", { name: i18n.t("accessControl.policies.resourceTypes.connection_target") })).toBeInTheDocument();
      expect(screen.getByRole("button", { name: "Сбросить фильтры" })).toBeInTheDocument();
    } finally {
      view.unmount();
      await changeAppLanguage("en");
    }
  });
  it.each(["another-row", "empty", "error"])("returns to primary search after query refetch removes the opener (%s)", async state => {
    apiMocks.listAuditLogs.mockResolvedValue(envelope([mcpEntry, createdEntry]));
    const { client } = renderAuditLog();
    await screen.findByText("Alice");
    const opener = screen.getAllByRole("button", { name: "Details" })[0]!;
    fireEvent.click(opener);
    const dialog = await screen.findByRole("dialog");
    if (state === "error") apiMocks.listAuditLogs.mockRejectedValue(new Error("query failed"));
    else apiMocks.listAuditLogs.mockResolvedValue(envelope(state === "empty" ? [] : [createdEntry]));
    await act(async () => { await client.refetchQueries({ queryKey: ["audit"] }); });
    await waitFor(() => expect(opener).not.toBeInTheDocument());
    expect(dialog).toHaveTextContent(mcpEntry.id);
    fireEvent.keyDown(dialog, { key: "Escape" });
    await waitFor(() => expect(screen.getByPlaceholderText("Search event, name or ID...")).toHaveFocus());
  });
  it("renders each entry's actor, action label, summary, and result", async () => {
    apiMocks.listAuditLogs.mockResolvedValue(envelope([mcpEntry, createdEntry]));

    renderAuditLog();

    // Actors from both rows.
    expect(await screen.findByText("Alice")).toBeInTheDocument();
    expect(screen.getByText("Bob")).toBeInTheDocument();
    // Action labels resolve through auditLog.events.<event>.action.
    expect(screen.getByText("MCP tool call")).toBeInTheDocument();
    expect(screen.getByText("Playbook created")).toBeInTheDocument();
    expect(screen.queryByText("Alice used ssh.exec through CI token on router01: Allowed")).toBeNull();
    // The count badge in the header reflects the envelope total.
    expect(screen.getByText("2 items")).toBeInTheDocument();
  });

  it("distinguishes a recorded identity without a name from a missing initiator and preserves IDs in details", async () => {
    const id = "019ec6e2-1946-78c1-aae3-a8bc12345678";
    const unnamed: AuditEntry = { ...createdEntry, actor: id, actorRef: { kind: "user", id, label: id }, resourceId: id, targetRef: { kind: "device", id, label: id } };
    apiMocks.listAuditLogs.mockResolvedValue(envelope([unnamed, { ...createdEntry, id: "missing", actor: "", actorRef: undefined }]));
    renderAuditLog();
    expect(await screen.findByText("Name not recorded")).toBeVisible();
    expect(screen.getByText("Initiator not recorded")).toBeVisible();
    expect(screen.getByText("Target name not recorded")).toBeVisible();
    fireEvent.click(screen.getAllByRole("button", { name: "Details" })[0]!);
    const dialog = await screen.findByRole("dialog");
    await waitFor(() => expect(within(dialog).getAllByText(id).length).toBeGreaterThanOrEqual(2));
  });

  it("names the system actor and secret-field actions without mistaking their inventory type for an unknown target", async () => {
    apiMocks.listAuditLogs.mockResolvedValue(envelope([{
      ...createdEntry, actor: "", actorRef: undefined, actorKind: "system",
      action: "inventory.custom_fields.reveal", resourceType: "inventory:dcim.device",
      targetRef: { kind: "inventory:dcim.device", id: "device-1", label: "<img src=x onerror=alert(1)>" },
    }]));
    renderAuditLog();
    expect(await screen.findByText("System")).toBeVisible();
    expectHint(screen.getByText("Secret fields viewed"), "inventory.custom_fields.reveal");
    expectHint(screen.getByText("Device"), "inventory:dcim.device");
    expect(screen.getByText("<img src=x onerror=alert(1)>")).toBeVisible();
    expect(document.querySelector("img[src='x']")).toBeNull();
  });

  it("applies quick filters on the server and restores the full history when toggled off", async () => {
    apiMocks.listAuditLogs.mockResolvedValue(envelope([mcpEntry]));
    renderAuditLog();
    await screen.findByText("Alice");
    const errors = screen.getByRole("button", { name: "Errors and denials" });
    fireEvent.click(errors);
    await waitFor(() => expect(lastAuditQuery().outcomes).toEqual(["failed", "denied"]));
    expect(errors).toHaveAttribute("aria-pressed", "true");
    fireEvent.click(errors);
    await waitFor(() => expect(lastAuditQuery().outcomes).toBeUndefined());
    fireEvent.click(screen.getByRole("button", { name: "Session lifecycle" }));
    await waitFor(() => expect(apiMocks.listAuditLogs).toHaveBeenLastCalledWith(expect.objectContaining({ stateDomain: "session", stateValue: undefined })));
    fireEvent.click(screen.getByRole("button", { name: "Session lifecycle" }));
    await waitFor(() => expect(apiMocks.listAuditLogs).toHaveBeenLastCalledWith(expect.objectContaining({ stateDomain: undefined })));
  });

  it("labels the actor channel icon per actor_kind", async () => {
    apiMocks.listAuditLogs.mockResolvedValue(envelope([mcpEntry]));

    renderAuditLog();

    // The channel glyph exposes an accessible "Channel: <kind>" label.
    expect(await screen.findByLabelText("Channel: MCP agent")).toBeInTheDocument();
  });

  it("keeps the raw event type inspectable alongside the action label", async () => {
    apiMocks.listAuditLogs.mockResolvedValue(envelope([mcpEntry, createdEntry, failedEntry]));

    renderAuditLog();

    // Raw event names remain inspectable even when the action label is translated.
    await screen.findByText("Alice");
    const rows = screen.getAllByRole("row").slice(1);
    for (const [index, action] of ["mcp.tool.invoked", "playbook.created", "connection.session.failed"].entries()) {
      const cell = within(rows[index]!).getAllByRole("cell")[2]!;
      expectHint(cell.firstElementChild as HTMLElement, action);
    }
  });

  it.each([
    ["en", { started: "Observation started", stopped: "Observation stopped", denied: "Observation denied", attachDenied: "WebSocket attach denied" }],
    ["ru", { started: "Наблюдение начато", stopped: "Наблюдение остановлено", denied: "Наблюдение отклонено", attachDenied: "Подключение WebSocket отклонено" }],
  ] as const)("localizes the observer events in %s while the wire identifiers stay inspectable", async (language, labels) => {
    await changeAppLanguage(language);
    apiMocks.listAuditLogs.mockResolvedValue(envelope([observeStarted, observeStopped, observeDenied, attachDenied]));
    const view = renderAuditLog();
    try {
      expectHint(await screen.findByText(labels.started), "connection.session.observe.started");
      expectHint(screen.getByText(labels.stopped), "connection.session.observe.stopped");
      expectHint(screen.getByText(labels.denied), "connection.session.observe.denied");
      expectHint(screen.getByText(labels.attachDenied), "connection.session.websocket.attach_denied");
    } finally {
      view.unmount();
      await changeAppLanguage("en");
    }
  });

  it("keeps observer admission unknown, the stop not applicable, and the denial decided", async () => {
    apiMocks.listAuditLogs.mockResolvedValue(envelope([observeStarted, observeStopped, observeDenied]));
    renderAuditLog();

    // Admission proves authorization only, not that a display was visible.
    const started = (await screen.findByText("Observation started")).closest("tr")!;
    expect(within(started).getByText("Unconfirmed")).toBeInTheDocument();
    expect(within(started).queryByText("Allowed")).toBeNull();

    const stopped = screen.getByText("Observation stopped").closest("tr")!;
    expect(within(stopped).getByText("Not applicable")).toBeInTheDocument();
    expect(within(stopped).getByText("Lifecycle state: Transport / Disconnected")).toBeInTheDocument();

    const denied = screen.getByText("Observation denied").closest("tr")!;
    expect(within(denied).getByText("Denied")).toBeInTheDocument();
    fireEvent.click(within(denied).getByRole("button", { name: "Details" }));
    const dialog = await screen.findByRole("dialog");
    expect(await within(dialog).findByText("connection.session.observe.denied")).toBeInTheDocument();
    expectHint(within(dialog).getAllByText("Denied").at(-1)!, "denied");
  });

  it("shows a refused second operator leg as denied without ending the live session", async () => {
    apiMocks.listAuditLogs.mockResolvedValue(envelope([attachDenied]));
    renderAuditLog();

    const row = (await screen.findByText("WebSocket attach denied")).closest("tr")!;
    expect(within(row).getByText("Denied")).toBeInTheDocument();
    // A refused attach leaves the session live: no lifecycle state may be shown.
    expect(within(row).queryByText(/Lifecycle state:/)).toBeNull();
    fireEvent.click(within(row).getByRole("button", { name: "Details" }));
    const dialog = await screen.findByRole("dialog");
    expect(await within(dialog).findByText("connection.session.websocket.attach_denied")).toBeInTheDocument();
    expect(within(dialog).queryByText(/Lifecycle state:/)).toBeNull();
  });

  it("uses outcome rather than metadata decision or state", async () => {
    apiMocks.listAuditLogs.mockResolvedValue(envelope([mcpEntry, failedEntry]));

    renderAuditLog();

    // mcpEntry.details.decision = allowed → "Allowed".
    expect(await screen.findByText("Succeeded")).toBeInTheDocument();
    // failedEntry has no decision; details.status = failed → "Failed".
    expect(screen.getByText("Failed")).toBeInTheDocument();
  });

  it("does not infer success from a historical active state", async () => {
    apiMocks.listAuditLogs.mockResolvedValue(envelope([{ ...createdEntry, context: { outcome: "unknown", state: { domain: "session", value: "active" }, correlation: {}, display: {} }, details: { status: "success", _omitted: true } }]));
    renderAuditLog();
    expect(await screen.findByText("Unconfirmed")).toBeInTheDocument();
    expect(screen.getByText("Lifecycle state: Session / Active")).toBeInTheDocument();
    expect(screen.queryByText("Succeeded")).toBeNull();
  });

  it.each([
    ["en", "Unconfirmed", "Lifecycle state: Session / Active", "Details", "Allowed", "Worker"],
    ["ru", "Результат не подтвержден", "Состояние: Сессия / Активна", "Детали", "Разрешено", "Обработчик"],
  ] as const)("localizes %s state separately from outcome and preserves wire codes", async (language, outcome, state, details, decision, emitter) => {
    await changeAppLanguage(language);
    const entry: AuditEntry = { ...createdEntry, context: { outcome: "unknown", state: { domain: "session", value: "active" }, decision: "allowed", emitter: { kind: "worker" }, correlation: {}, display: {} } };
    apiMocks.listAuditLogs.mockResolvedValue(envelope([entry]));
    const view = renderAuditLog();
    try {
      expect(await screen.findByText(outcome)).toBeInTheDocument();
      expectHint(screen.getByText(state), "session / active");
      fireEvent.click(screen.getByRole("button", { name: details }));
      expectHint(await screen.findByText(decision), "allowed");
      expectHint(screen.getByText(emitter), "worker");
      expectHint(within(await screen.findByRole("dialog")).getByText(/Session \/ Active|Сессия \/ Активна/), "session / active");
    } finally {
      view.unmount();
      await changeAppLanguage("en");
    }
  });

  it("labels an unreported automation state without inferring a verdict", async () => {
    const entry: AuditEntry = {
      ...createdEntry,
      context: { outcome: "unknown", state: { domain: "automation", value: "unreported" }, correlation: {}, display: {} },
    };
    apiMocks.listAuditLogs.mockResolvedValue(envelope([entry]));
    renderAuditLog();
    expectHint(await screen.findByText("Lifecycle state: Automation / Unreported"), "automation / unreported");
    expect(screen.getByText("Unconfirmed")).toBeInTheDocument();
    expect(screen.queryByText("Succeeded")).toBeNull();
    expect(screen.queryByText("Failed")).toBeNull();
  });

  it("labels an unrecognized lifecycle state without inferring an outcome", async () => {
    const context = { outcome: "unknown", state: { domain: "__proto__", value: "future" }, correlation: {}, display: {} } as unknown as AuditEntry["context"];
    apiMocks.listAuditLogs.mockResolvedValue(envelope([{ ...createdEntry, context }]));
    renderAuditLog();
    expect(await screen.findByText("Unconfirmed")).toBeInTheDocument();
    expectHint(screen.getByText("Lifecycle state: Unknown state"), "__proto__ / future");
  });
});

describe("AuditLog loading / empty / error states", () => {
  it("shows the loading skeleton until data resolves (not the empty state)", async () => {
    const pending = deferred<ReturnType<typeof envelope>>();
    apiMocks.listAuditLogs.mockReturnValue(pending.promise);

    renderAuditLog();

    // While pending the empty state must NOT show — the skeleton branch is active.
    expect(screen.queryByText("No audit entries")).toBeNull();

    await act(async () => {
      pending.resolve(envelope([mcpEntry]));
      await pending.promise;
    });

    expect(await screen.findByText("Alice")).toBeInTheDocument();
  });

  it("renders the empty state when there are no entries", async () => {
    apiMocks.listAuditLogs.mockResolvedValue(envelope([], 0));

    renderAuditLog();

    expect(await screen.findByText("No audit entries")).toBeInTheDocument();
    expect(screen.getByText("Audit events will appear here")).toBeInTheDocument();
    expect(screen.getByText("0 items")).toBeInTheDocument();
  });

  it("surfaces a retryable error and reloads on retry", async () => {
    apiMocks.listAuditLogs
      .mockRejectedValueOnce(new Error("boom"))
      .mockResolvedValue(envelope([mcpEntry]));

    renderAuditLog();

    const alert = await screen.findByRole("alert");
    expect(within(alert).getByText("Failed to load data")).toBeInTheDocument();
    expect(within(alert).getByText("Could not load audit events.")).toBeInTheDocument();
    expect(within(alert).queryByText("boom")).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "Retry" }));

    // The retry refetch clears the error branch and renders the row.
    expect(await screen.findByText("Alice")).toBeInTheDocument();
    expect(screen.queryByRole("alert")).toBeNull();
    expect(apiMocks.listAuditLogs).toHaveBeenCalledTimes(2);
  });
});

describe("AuditLog detail dialog", () => {
  it("explains omitted metadata without presenting the marker as a field", async () => {
    apiMocks.listAuditLogs.mockResolvedValue(envelope([{ ...mcpEntry, details: { protocol: "ssh", _omitted: true } }]));
    renderAuditLog();
    fireEvent.click(await screen.findByRole("button", { name: "Details" }));
    const region = await screen.findByRole("region", { name: "Metadata" });
    expect(within(region).getByText("Some fields are omitted for privacy.")).toBeInTheDocument();
    expect(within(region).queryByText("_omitted")).toBeNull();
    expect(within(region).getByText("ssh")).toBeInTheDocument();
    fireEvent.click(within(region).getByText("Raw JSON"));
    await waitFor(() => expect(region.querySelector("pre")).toHaveTextContent('"_omitted": true'));
  });
  it("shows a safe detail error without exposing the backend message", async () => {
    apiMocks.listAuditLogs.mockResolvedValue(envelope([mcpEntry]));
    apiMocks.getAuditLog.mockRejectedValueOnce(new Error("sensitive backend error"));
    renderAuditLog();
    fireEvent.click(await screen.findByRole("button", { name: "Details" }));
    expect(await screen.findByText("Could not load event details.")).toBeInTheDocument();
    expect(screen.queryByText("sensitive backend error")).toBeNull();
  });

  it("filters related events using the correlation ID", async () => {
    apiMocks.listAuditLogs.mockResolvedValue(envelope([mcpEntry], 7));
    renderAuditLog();
    fireEvent.click(await screen.findByRole("button", { name: "Details" }));
    fireEvent.click(await screen.findByRole("button", { name: "Related events" }));
    await waitFor(() => expect(apiMocks.listAuditLogs).toHaveBeenCalledWith(expect.objectContaining({ requestId: "123e4567-e89b-12d3-a456-426614174000" })));
    expect(screen.getByText("7 items")).toBeInTheDocument();
  });
  it("opens the detail dialog with identity fields and readable metadata", async () => {
    apiMocks.listAuditLogs.mockResolvedValue(envelope([mcpEntry]));

    renderAuditLog();

    await screen.findByText("Alice");
    fireEvent.click(screen.getByRole("button", { name: "Details" }));

    const dialog = await screen.findByRole("dialog");
    expect(within(dialog).getByText("Audit Detail")).toBeInTheDocument();
    // Log ID and raw event type rows.
    expect(await within(dialog).findByText("evt-mcp-1")).toBeInTheDocument();
    expect(within(dialog).getByText("mcp.tool.invoked")).toBeInTheDocument();
    expect(within(dialog).getByText("Metadata")).toBeInTheDocument();
    expect(dialog).toHaveTextContent("ssh.exec");
    expect(dialog.querySelector("pre")).toBeNull();
    fireEvent.click(within(dialog).getByText("Raw JSON"));
    await waitFor(() => expect(dialog.querySelector("pre")?.textContent).toBe(JSON.stringify(mcpEntry.details, null, 2)));
  });

  it("preserves nested fields, ordered array values and primitive type distinctions as text", async () => {
    const details = {
      nested: { enabled: false, count: 0, absent: null, textNull: "null", textFalse: "false", empty: "", "": "empty-key value" },
      values: [true, false, 0, "", null, {}, [], { literal: "<img src=x onerror=alert(1)>" }],
      emptyObject: {}, emptyArray: [],
      ["long-key".repeat(40)]: "long-value".repeat(100),
    };
    apiMocks.listAuditLogs.mockResolvedValue(envelope([{ ...mcpEntry, details }]));
    renderAuditLog();
    fireEvent.click(await screen.findByRole("button", { name: "Details" }));
    const region = await within(await screen.findByRole("dialog")).findByRole("region", { name: "Metadata" });
    function field(key: string) {
      const term = within(region).getByText(key, { selector: "dt" });
      return term.parentElement!.querySelector("dd")!;
    }
    expect(field("enabled")).toHaveTextContent("Booleanfalse");
    expect(field("count")).toHaveTextContent("Number0");
    expect(field("absent")).toHaveTextContent("Nullnull");
    expect(field("textNull")).toHaveTextContent("Stringnull");
    expect(field("textFalse")).toHaveTextContent("Stringfalse");
    expect(field("empty")).toHaveTextContent("StringEmpty string");
    expect(field('Empty key ("")')).toHaveTextContent("empty-key value");
    expect(field("emptyObject")).toHaveTextContent("Object (0 fields)");
    expect(field("emptyArray")).toHaveTextContent("Array (0 items)");
    const items = within(region).getAllByRole("listitem");
    expect(items).toHaveLength(8);
    expect(items.map(item => item.textContent)).toEqual([
      "Booleantrue", "Booleanfalse", "Number0", "StringEmpty string", "Nullnull",
      "Object (0 fields)", "Array (0 items)", expect.stringContaining("<img src=x onerror=alert(1)>"),
    ]);
    expect(region.querySelector("img, a")).toBeNull();
    expect(field("long-key".repeat(40))).toHaveTextContent("long-value".repeat(100));
    const nestedDisclosure = field("nested").querySelector("details")!;
    fireEvent.click(nestedDisclosure.querySelector("summary")!);
    expect(nestedDisclosure.open).toBe(false);
    fireEvent.click(nestedDisclosure.querySelector("summary")!);
    expect(nestedDisclosure.open).toBe(true);
  });

  it("bounds large structured metadata and keeps omitted values in complete raw JSON", async () => {
    const details = { values: Array.from({ length: 1000 }, (_, i) => `value-${i}`) };
    apiMocks.listAuditLogs.mockResolvedValue(envelope([{ ...mcpEntry, details }]));
    renderAuditLog();
    fireEvent.click(await screen.findByRole("button", { name: "Details" }));
    const dialog = await screen.findByRole("dialog");
    await within(dialog).findByText("Metadata");
    expect(within(dialog).getAllByRole("listitem").length).toBeLessThanOrEqual(100);
    expect(dialog).toHaveTextContent("Structured view limited to 100 values");
    expect(within(dialog).queryByText("value-999")).toBeNull();
    fireEvent.click(within(dialog).getByText("Raw JSON"));
    await waitFor(() => expect(dialog.querySelector("pre")?.textContent).toBe(JSON.stringify(details, null, 2)));
  });

  it("uses the same display budget for deeply nested metadata", async () => {
    let details: Record<string, unknown> = { finalValue: "deep leaf" };
    for (let i = 0; i < 150; i += 1) details = { child: details };
    apiMocks.listAuditLogs.mockResolvedValue(envelope([{ ...mcpEntry, details }]));
    renderAuditLog();
    fireEvent.click(await screen.findByRole("button", { name: "Details" }));
    const dialog = await screen.findByRole("dialog");
    await within(dialog).findByText("Metadata");
    expect(dialog.querySelectorAll("dt").length).toBeLessThanOrEqual(100);
    expect(dialog).toHaveTextContent("Structured view limited to 100 values");
    fireEvent.click(await within(dialog).findByText("Raw JSON"));
    await waitFor(() => expect(dialog.querySelector("pre")?.textContent).toBe(JSON.stringify(details, null, 2)));
  });

  it("resets disclosures and raw view for another record and restores the opening action focus", async () => {
    apiMocks.listAuditLogs.mockResolvedValue(envelope([mcpEntry, createdEntry]));
    renderAuditLog();
    await screen.findByText("Alice");
    const triggers = screen.getAllByRole("button", { name: "Details" });
    expect(triggers).toHaveLength(2);
    fireEvent.click(triggers[0]!);
    let dialog = await screen.findByRole("dialog");
    fireEvent.click(await within(dialog).findByText("Raw JSON"));
    await waitFor(() => expect(dialog.querySelector("pre")).not.toBeNull());
    fireEvent.click(within(dialog).getByRole("button", { name: "Close" }));
    await waitFor(() => expect(triggers[0]).toHaveFocus());
    fireEvent.click(triggers[1]!);
    dialog = await screen.findByRole("dialog");
    expect(await within(dialog).findByText("evt-pb-1")).toBeInTheDocument();
    expect(dialog).toHaveTextContent("Object (0 fields)");
    expect(dialog.querySelector("pre")).toBeNull();
    expect(within(dialog).getByText("Raw JSON").closest("details")).not.toHaveAttribute("open");
  });
});

const actorFilter = {
  id: "123e4567-e89b-12d3-a456-426614174000",
  label: "Alice Operator",
  secondary: "mcp_agent",
};

describe("AuditLog filtering and pagination", () => {
  it("filters by an initiator chosen by name, resets paging, and clears by chip", async () => {
    apiMocks.listAuditLogs.mockResolvedValue(envelope([mcpEntry], 60));
    apiMocks.searchAuditActors.mockResolvedValue([actorFilter]);
    renderAuditLog();

    await screen.findByText("Alice");
    fireEvent.click(screen.getByRole("combobox", { name: "Channel" }));
    fireEvent.click(await screen.findByRole("option", { name: /MCP agent/i }));
    fireEvent.click(screen.getByRole("combobox", { name: "Channel" }));

    fireEvent.click(screen.getByRole("button", { name: "Next page" }));
    await waitFor(() => expect(lastAuditQuery().offset).toBe(25));
    apiMocks.listAuditLogs.mockClear();

    fireEvent.click(columnFunnel("actor"));
    const search = await screen.findByPlaceholderText("Search initiators...");
    fireEvent.change(search, { target: { value: "alice" } });
    await waitFor(() =>
      expect(apiMocks.searchAuditActors).toHaveBeenCalledWith(
        expect.objectContaining({ search: "alice", limit: 30 }),
      ),
    );
    // The option names the principal; its channel and UUID stay secondary.
    const option = await screen.findByRole("option", { name: /Alice Operator/ });
    expect(option).toHaveTextContent("MCP agent · 123e4567-e89b-12d3-a456-426614174000");
    fireEvent.click(option);

    await waitFor(() => {
      const query = lastAuditQuery();
      expect(query.actorIds).toEqual(["123e4567-e89b-12d3-a456-426614174000"]);
      expect(query.actorKinds).toEqual(["mcp_agent"]);
      expect(query.offset).toBe(0);
    });
    // A committed single-value pick closes the funnel.
    expect(document.querySelector('[data-column-filter-content="true"]')).toBeNull();

    const chip = screen.getByRole("button", { name: /Initiator: Alice Operator/i });
    expectHint(chip, `Initiator: Alice Operator · 123e4567-e89b-12d3-a456-426614174000`);
    fireEvent.click(chip);
    await waitFor(() => expect(lastAuditQuery().actorIds).toBeUndefined());
    expect(screen.queryByRole("button", { name: /Initiator: Alice Operator/i })).toBeNull();
  });

  it("keeps a denied actor lookup unavailable instead of an empty recorded catalog", async () => {
    apiMocks.listAuditLogs.mockResolvedValue(envelope([mcpEntry]));
    apiMocks.searchAuditActors
      .mockResolvedValueOnce([actorFilter])
      .mockRejectedValue(new ApiError({ status: 403, message: "Forbidden" }));
    renderAuditLog();

    fireEvent.click(await screen.findByRole("button", { name: /filter:\s*initiator/i }));
    expect(await screen.findByRole("option", { name: /Alice Operator/ })).toBeInTheDocument();

    fireEvent.change(screen.getByPlaceholderText("Search initiators..."), {
      target: { value: "bob" },
    });

    const panel = funnelPanel("actor");
    expect(await within(panel).findByRole("alert")).toHaveTextContent("Lookup unavailable");
    expect(within(panel).queryByRole("option", { name: /Alice Operator/ })).toBeNull();
    expect(within(panel).queryByText("No matches")).toBeNull();
  });

  it("scopes target lookup by type and forwards target and result selections", async () => {
    apiMocks.listAuditLogs.mockResolvedValue(envelope([mcpEntry]));
    apiMocks.searchAuditTargets.mockResolvedValue([targetFilter]);

    renderAuditLog();

    fireEvent.click(columnFunnel("target"));
    fireEvent.click(screen.getByRole("combobox", { name: "Target type" }));
    fireEvent.click(await screen.findByRole("option", { name: /^Connection target$/i }));
    fireEvent.click(screen.getByRole("combobox", { name: "Target type" }));

    expect(await screen.findByRole("option", { name: /Edge camera/i })).toBeInTheDocument();
    expect(apiMocks.searchAuditTargets).toHaveBeenCalledWith(
      expect.objectContaining({ targetType: "connection_target", limit: 30 }),
    );
    fireEvent.click(screen.getByRole("option", { name: /Edge camera/i }));

    fireEvent.click(columnFunnel("outcome"));
    fireEvent.click(await within(funnelPanel("outcome")).findByRole("button", { name: /^Failed$/i }));

    await waitFor(() => {
      const query = lastAuditQuery();
      expect(query.targetTypes, JSON.stringify(query)).toEqual(["connection_target"]);
      expect(query.targetIds, JSON.stringify(query)).toEqual(["device-filter-1"]);
      expect(query.outcomes, JSON.stringify(query)).toEqual(["failed"]);
    });

    const targetChip = screen.getByRole("button", { name: /Target: Edge camera/i });
    apiMocks.listAuditLogs.mockClear();
    fireEvent.click(targetChip);

    await waitFor(() => {
      const query = lastAuditQuery();
      expect(query.targetIds, JSON.stringify(query)).toEqual([]);
      expect(query.targetTypes, JSON.stringify(query)).toEqual(["connection_target"]);
      expect(query.outcomes, JSON.stringify(query)).toEqual(["failed"]);
    });
    expect(screen.queryByRole("button", { name: /Target: Edge camera/i })).toBeNull();
    const targetTypeChip = screen.getByRole("button", { name: /Resource Type: Connection target/i });
    const resultChip = screen.getByRole("button", { name: /Outcome: Failed/i });

    apiMocks.listAuditLogs.mockClear();
    fireEvent.click(targetTypeChip);
    fireEvent.click(resultChip);

    await waitFor(() => {
      const query = lastAuditQuery();
      expect(query.targetTypes, JSON.stringify(query)).toBeUndefined();
      expect(query.targetIds, JSON.stringify(query)).toEqual([]);
      expect(query.outcomes, JSON.stringify(query)).toBeUndefined();
    });
    expect(screen.queryByRole("button", { name: /Resource Type: Connection target/i })).toBeNull();
    expect(screen.queryByRole("button", { name: /Outcome: Failed/i })).toBeNull();
  });

  it("keeps a denied target lookup unavailable and drops received options", async () => {
    apiMocks.listAuditLogs.mockResolvedValue(envelope([mcpEntry]));
    apiMocks.searchAuditTargets
      .mockResolvedValueOnce([targetFilter])
      .mockRejectedValue(new ApiError({ status: 403, message: "Forbidden" }));
    renderAuditLog();

    fireEvent.click(await screen.findByRole("button", { name: /filter:\s*target/i }));
    expect(await screen.findByRole("option", { name: /Edge camera/i })).toBeInTheDocument();

    // Changing the scoped type starts a new lookup that the backend denies.
    fireEvent.click(screen.getByRole("combobox", { name: "Target type" }));
    fireEvent.click(await screen.findByRole("option", { name: /^Device$/i }));

    const panel = funnelPanel("target");
    expect(await within(panel).findByRole("alert")).toHaveTextContent("Lookup unavailable");
    expect(within(panel).queryByRole("option", { name: /Edge camera/i })).toBeNull();
  });

  it("forwards the timestamp range from its column and clears it", async () => {
    apiMocks.listAuditLogs.mockResolvedValue(envelope([mcpEntry]));
    renderAuditLog();
    await waitFor(() => expect(apiMocks.listAuditLogs).toHaveBeenCalled());

    fireEvent.click(columnFunnel("timestamp"));
    const panel = funnelPanel("timestamp");
    fireEvent.change(within(panel).getByLabelText("From time"), { target: { value: "2026-08-10T08:00" } });
    fireEvent.change(within(panel).getByLabelText("To time"), { target: { value: "2026-08-10T09:00" } });
    await waitFor(() => {
      expect(lastAuditQuery().from).toEqual(expect.any(String));
      expect(lastAuditQuery().to).toEqual(expect.any(String));
    });

    fireEvent.click(screen.getByRole("button", { name: "Clear filters" }));
    await waitFor(() => {
      expect(lastAuditQuery().from).toBeUndefined();
      expect(lastAuditQuery().to).toBeUndefined();
    });
  });

  it.each([
    ["en", { template: "Job template created", notes: "Site notes consolidated" }],
    ["ru", { template: "Шаблон задания создан", notes: "Заметки сайта объединены" }],
  ] as const)("renders readable %s action options and keeps an unknown code as secondary context", async (language, labels) => {
    await changeAppLanguage(language);
    apiMocks.listAuditEventTypes.mockResolvedValue([
      "playbook.job_template.created",
      "inventory.sites.notes.consolidated",
      "future.widget.something",
    ]);
    apiMocks.listAuditLogs.mockResolvedValue(envelope([{ ...createdEntry, action: "future.widget.something" }]));
    const view = renderAuditLog();
    try {
      // The row and the option use the same resolver: known labels localize,
      // an unknown historical code gets a readable fallback, not the raw code.
      expectHint(await screen.findByText("Future widget something"), "future.widget.something");
      await waitFor(() => expect(columnFunnel("action")).toBeInTheDocument());
      fireEvent.click(columnFunnel("action"));
      const panel = funnelPanel("action");
      expect(await within(panel).findByText(labels.template)).toBeInTheDocument();
      expect(within(panel).getByText(labels.notes)).toBeInTheDocument();
      expect(within(panel).getByText("Future widget something")).toBeInTheDocument();
      expect(within(panel).getByText("future.widget.something")).toBeInTheDocument();

      fireEvent.change(within(panel).getByPlaceholderText(i18n.t("dataTable.searchValues")), {
        target: { value: "future.widget" },
      });
      expect(within(panel).queryByText(labels.template)).toBeNull();
      fireEvent.click(within(panel).getByRole("option", { name: /Future widget something/i }));

      await waitFor(() => expect(lastAuditQuery().eventTypes).toEqual(["future.widget.something"]));
      expectHint(
        screen.getByRole("button", { name: new RegExp(`${i18n.t("auditLog.action")}: Future widget something`, "i") }),
        `${i18n.t("auditLog.action")}: future.widget.something`,
      );
    } finally {
      view.unmount();
      await changeAppLanguage("en");
    }
  });

  it("keeps the action funnel discoverable and retries a denied event-type catalog", async () => {
    apiMocks.listAuditLogs.mockResolvedValue(envelope([mcpEntry]));
    apiMocks.listAuditEventTypes.mockRejectedValue(new ApiError({ status: 403, message: "Forbidden" }));
    renderAuditLog();
    await screen.findByText("Alice");

    // The shared funnel stays present even when the catalog read fails.
    fireEvent.click(columnFunnel("action"));
    const panel = funnelPanel("action");
    expect(await within(panel).findByRole("alert")).toHaveTextContent("Lookup unavailable");
    expect(within(panel).queryByText("No matches")).toBeNull();

    apiMocks.listAuditEventTypes.mockResolvedValue(["mcp.tool.invoked"]);
    fireEvent.click(within(panel).getByRole("button", { name: "Retry" }));
    expect(await within(panel).findByRole("option", { name: /MCP tool call/ })).toBeInTheDocument();
    expect(within(panel).queryByRole("alert")).toBeNull();
  });

  it("preserves a selected action and masks the catalog when a later read fails", async () => {
    apiMocks.listAuditLogs.mockResolvedValue(envelope([mcpEntry]));
    apiMocks.listAuditEventTypes.mockResolvedValue(["mcp.tool.invoked"]);
    renderAuditLog();
    await screen.findByText("Alice");

    fireEvent.click(columnFunnel("action"));
    let panel = funnelPanel("action");
    fireEvent.click(await within(panel).findByRole("option", { name: /MCP tool call/ }));
    await waitFor(() => expect(lastAuditQuery().eventTypes).toEqual(["mcp.tool.invoked"]));

    fireEvent.keyDown(panel, { key: "Escape" });
    await waitFor(() => expect(document.querySelector('[data-column-filter-content="true"]')).toBeNull());

    apiMocks.listAuditEventTypes.mockRejectedValue(new ApiError({ status: 403, message: "Forbidden" }));
    fireEvent.click(columnFunnel("action"));
    panel = funnelPanel("action");
    expect(await within(panel).findByRole("alert")).toHaveTextContent("Lookup unavailable");
    // The chosen action stays editable user input; no stale catalog row is exposed.
    expect(within(panel).getByRole("button", { name: /Remove MCP tool call/i })).toBeInTheDocument();
    expect(within(panel).queryByRole("option", { name: /MCP tool call/ })).toBeNull();
    expect(within(panel).queryByText("No matches")).toBeNull();

    apiMocks.listAuditEventTypes.mockResolvedValue(["mcp.tool.invoked"]);
    fireEvent.click(within(panel).getByRole("button", { name: "Retry" }));
    expect(await within(panel).findByRole("option", { name: /MCP tool call/ })).toBeInTheDocument();
  });

  it("keeps only technical lifecycle and correlation options in the advanced panel", async () => {
    apiMocks.listAuditLogs.mockResolvedValue(envelope([mcpEntry]));
    renderAuditLog();
    await screen.findByText("Alice");

    fireEvent.click(screen.getByRole("button", { name: "Filters" }));
    expect(screen.getByLabelText("State domain")).toBeInTheDocument();
    expect(screen.getByLabelText("Request ID")).toBeInTheDocument();
    // Primary dimensions live on their columns now, not in this grid.
    expect(screen.queryByLabelText("Initiator ID")).toBeNull();
    expect(screen.queryByLabelText("From time")).toBeNull();
    expect(screen.queryByRole("combobox", { name: "Target type" })).toBeNull();
    expect(screen.queryByRole("combobox", { name: "Outcome" })).toBeNull();
  });

  it("offers unreported as an automation lifecycle filter", async () => {
    apiMocks.listAuditLogs.mockResolvedValue(envelope([mcpEntry]));

    renderAuditLog();

    await waitFor(() => expect(apiMocks.listAuditLogs).toHaveBeenCalled());
    fireEvent.click(screen.getByRole("button", { name: "Filters" }));

    fireEvent.change(screen.getByLabelText("State domain"), {
      target: { value: "automation" },
    });
    const stateValue = screen.getByLabelText("State value");
    expect(
      within(stateValue).getByRole("option", { name: "Unreported" }),
    ).toBeInTheDocument();

    fireEvent.change(stateValue, { target: { value: "unreported" } });
    await waitFor(() =>
      expect(apiMocks.listAuditLogs).toHaveBeenCalledWith(
        expect.objectContaining({
          stateDomain: "automation",
          stateValue: "unreported",
        }),
      ),
    );
  });

  it("applies a date preset from the timestamp column and shows its chip", async () => {
    apiMocks.listAuditLogs.mockResolvedValue(envelope([mcpEntry]));

    renderAuditLog();

    await waitFor(() => expect(apiMocks.listAuditLogs).toHaveBeenCalled());
    apiMocks.listAuditLogs.mockClear();

    fireEvent.click(columnFunnel("timestamp"));
    fireEvent.click(await within(funnelPanel("timestamp")).findByRole("button", { name: "Last 24h" }));

    await waitFor(() => expect(lastAuditQuery().from).toEqual(expect.any(String)));
    expect(screen.getByRole("button", { name: /^From time:/i })).toBeInTheDocument();
  });

  it("closes a column funnel on Escape", async () => {
    apiMocks.listAuditLogs.mockResolvedValue(envelope([mcpEntry]));
    renderAuditLog();
    await screen.findByText("Alice");

    await waitFor(() => expect(columnFunnel("action")).toBeInTheDocument());
    fireEvent.click(columnFunnel("action"));
    expect(funnelPanel("action")).toBeInTheDocument();
    fireEvent.keyDown(funnelPanel("action"), { key: "Escape" });
    await waitFor(() =>
      expect(document.querySelector('[data-column-filter-content="true"]')).toBeNull(),
    );
  });

  it("clears every active filter via the reset control", async () => {
    apiMocks.listAuditLogs.mockResolvedValue(envelope([mcpEntry]));

    renderAuditLog();

    await waitFor(() => expect(apiMocks.listAuditLogs).toHaveBeenCalled());

    const reset = screen.getByRole("button", { name: "Clear filters" });
    // No active filters yet → the reset control is disabled.
    expect(reset).toBeDisabled();

    fireEvent.click(columnFunnel("timestamp"));
    fireEvent.click(await within(funnelPanel("timestamp")).findByRole("button", { name: "Last hour" }));

    expect(screen.getByRole("button", { name: /^From time:/i })).toBeInTheDocument();
    expect(reset).toBeEnabled();

    fireEvent.click(reset);

    await waitFor(() => {
      expect(screen.queryByRole("button", { name: /^From time:/i })).toBeNull();
    });
    expect(reset).toBeDisabled();
  });

  it("shows a query chip for the search term and clears it on click", async () => {
    apiMocks.listAuditLogs.mockResolvedValue(envelope([mcpEntry]));

    renderAuditLog();

    await screen.findByText("Alice");
    const searchBox = screen.getByPlaceholderText("Search event, name or ID...");
    fireEvent.change(searchBox, { target: { value: "router01" } });

    const chip = await screen.findByRole("button", { name: /query: router01/i });
    fireEvent.click(chip);

    await waitFor(() => {
      expect(screen.queryByRole("button", { name: /query: router01/i })).toBeNull();
    });
  });

  it("re-queries with the backend sort key when a sortable header is clicked", async () => {
    apiMocks.listAuditLogs.mockResolvedValue(envelope([mcpEntry]));

    renderAuditLog();

    await screen.findByText("Alice");
    apiMocks.listAuditLogs.mockClear();

    // The Timestamp header maps to the backend `created_at` sort key; first
    // click sorts ascending.
    fireEvent.click(screen.getByRole("button", { name: "Timestamp" }));

    await waitFor(() => {
      expect(apiMocks.listAuditLogs).toHaveBeenCalledWith(
        expect.objectContaining({ sort: "created_at", order: "asc" }),
      );
    });
  });

  it("requests the next page offset when paginating", async () => {
    apiMocks.listAuditLogs.mockResolvedValue(envelope([mcpEntry], 60));

    renderAuditLog();

    // Wait for the loaded row so the total (60) reaches the pagination footer and
    // the Next control becomes enabled (three pages at 25/page).
    await screen.findByText("Alice");
    apiMocks.listAuditLogs.mockClear();

    fireEvent.click(screen.getByRole("button", { name: "Next page" }));

    await waitFor(() => {
      expect(apiMocks.listAuditLogs).toHaveBeenCalledWith(
        expect.objectContaining({ limit: 25, offset: 25 }),
      );
    });
  });
});

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { render, screen, waitFor, within } from "@testing-library/react";
import { MemoryRouter } from "react-router";
import { beforeEach, describe, expect, it, vi } from "vitest";
import "@/shared/i18n";
import { PermissionsContext, type PermissionsValue } from "@/shared/auth/permissionsContext";
import { GitSourceSummary } from "./GitSourceSummary";
import { projectRevisionQueryKey } from "./projectFilesModel";
import type { Project, ProjectRevision, RevisionSelection } from "./api";

const api = vi.hoisted(() => ({ revision: vi.fn() }));
vi.mock("./api", () => ({ getProjectRevision: api.revision }));

const allowAll: PermissionsValue = { roles: ["admin"], userId: "test", scopeKey: "test:allow-all", isAdmin: true, can: () => true, canAny: () => true, hasRole: () => true };
const withoutRevisionRead: PermissionsValue = { roles: [], userId: "test", scopeKey: "test:no-revision", isAdmin: false, can: (action, type) => action === "READ" && type === "PLAYBOOK_PROJECT", canAny: () => false, hasRole: () => false };

const project: Project = { id: "project", name: "Operations", source: { kind: "git", url: "https://git.example.test/ops.git", reference: "main", auth: { kind: "anonymous" } }, current_revision_id: "revision-a", created_at: "", updated_at: "" };
const a: ProjectRevision = { project_id: project.id, revision_id: "revision-a", source_commit_oid: "a".repeat(40), tree_sha256: "1".repeat(64), created_at: "2026-11-01T10:00:00Z", entries: [] };
const b: ProjectRevision = { ...a, revision_id: "revision-b", source_commit_oid: "b".repeat(40), created_at: "2026-11-02T10:00:00Z" };

function setup(selection: RevisionSelection, initial = project) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const view = (value: Project) => <PermissionsContext.Provider value={allowAll}><QueryClientProvider client={client}><MemoryRouter><GitSourceSummary project={value} selection={selection} /></MemoryRouter></QueryClientProvider></PermissionsContext.Provider>;
  const result = render(view(initial));
  return { update: (value: Project) => result.rerender(view(value)) };
}

describe("Git source selection", () => {
  beforeEach(() => {
    api.revision.mockReset().mockImplementation((_projectId: string, revisionId: string) => Promise.resolve(revisionId === a.revision_id ? a : b));
  });

  it("follows the successfully synchronized revision and refreshes the displayed commit", async () => {
    const { update } = setup({ kind: "current" });
    expect(await screen.findByText(a.source_commit_oid!)).toBeInTheDocument();
    expect(screen.getByText("Follow branch")).toBeInTheDocument();
    expect(screen.getByText("main")).toBeInTheDocument();
    update({ ...project, current_revision_id: b.revision_id });
    expect(await screen.findByText(b.source_commit_oid!)).toBeInTheDocument();
    expect(screen.queryByText(a.source_commit_oid!)).not.toBeInTheDocument();
    expect(screen.getByText("Last successful sync").parentElement?.querySelector("time")).toHaveAttribute("datetime", b.created_at);
  });

  it("keeps the pinned commit while reporting the newer successful project sync", async () => {
    const { update } = setup({ kind: "fixed", revision_id: a.revision_id });
    expect(await screen.findByText(a.source_commit_oid!)).toBeInTheDocument();
    update({ ...project, current_revision_id: b.revision_id });
    await vi.waitFor(() => expect(screen.getByText("Last successful sync").parentElement?.querySelector("time")).toHaveAttribute("datetime", b.created_at));
    expect(screen.getByText(a.source_commit_oid!)).toBeInTheDocument();
    expect(screen.queryByText(b.source_commit_oid!)).not.toBeInTheDocument();
    expect(screen.getByText("Pin commit")).toBeInTheDocument();
  });

  it("names an unsynchronized source and links to the existing sync page", () => {
    setup({ kind: "current" }, { ...project, current_revision_id: null });
    expect(screen.getByText("Not synchronized")).toBeInTheDocument();
    expect(screen.getByRole("status")).toHaveTextContent("Synchronize the project");
    expect(screen.getByRole("link", { name: "Open project to sync" })).toHaveAttribute("href", "/playbooks/projects/project/source");
    expect(api.revision).not.toHaveBeenCalled();
  });

  it("does not substitute the current commit when the pinned revision cannot be read", async () => {
    api.revision.mockImplementation((_projectId: string, revisionId: string) => revisionId === a.revision_id ? Promise.reject(new Error("private upstream diagnostic")) : Promise.resolve(b));
    setup({ kind: "fixed", revision_id: a.revision_id }, { ...project, current_revision_id: b.revision_id });
    expect(await screen.findByRole("alert")).toHaveTextContent("No other revision is substituted");
    const commit = screen.getByText("Selected commit").parentElement!;
    expect(within(commit).getByText("Unavailable")).toBeInTheDocument();
    expect(screen.queryByText(b.source_commit_oid!)).not.toBeInTheDocument();
    expect(screen.queryByText("private upstream diagnostic")).not.toBeInTheDocument();
  });

  it("masks cached commit and sync facts when the revision read permission is revoked on the same component", async () => {
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const view = (permissions: PermissionsValue) => (
      <PermissionsContext.Provider value={permissions}>
        <QueryClientProvider client={client}><MemoryRouter><GitSourceSummary project={project} selection={{ kind: "current" }} /></MemoryRouter></QueryClientProvider>
      </PermissionsContext.Provider>
    );
    const result = render(view(allowAll));
    expect(await screen.findByText(a.source_commit_oid!)).toBeInTheDocument();
    expect(screen.getByText("Last successful sync").parentElement?.querySelector("time")).toHaveAttribute("datetime", a.created_at);
    expect(api.revision).toHaveBeenCalledTimes(1);

    result.rerender(view(withoutRevisionRead));

    // The cache still holds the revision; the mask comes from the permission owner.
    expect(client.getQueryData(projectRevisionQueryKey(project.id, a.revision_id))).toBeDefined();
    expect(screen.getByRole("status")).toHaveTextContent("Commit and sync details are not available to your role.");
    expect(screen.queryByText(a.source_commit_oid!)).not.toBeInTheDocument();
    expect(screen.queryByText("Selected commit")).not.toBeInTheDocument();
    expect(screen.queryByText("Last successful sync")).not.toBeInTheDocument();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(screen.getByText("Follow branch")).toBeInTheDocument();
    expect(screen.getByText("main")).toBeInTheDocument();
    expect(screen.getByText(a.revision_id)).toBeInTheDocument();
    expect(api.revision).toHaveBeenCalledTimes(1);
  });

  it("withdraws Retry and cannot refetch a retained revision error after the source read permission is revoked", async () => {
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const view = (permissions: PermissionsValue) => (
      <PermissionsContext.Provider value={permissions}>
        <QueryClientProvider client={client}><MemoryRouter><GitSourceSummary project={project} selection={{ kind: "current" }} /></MemoryRouter></QueryClientProvider>
      </PermissionsContext.Provider>
    );
    api.revision.mockRejectedValue(new Error("private upstream diagnostic"));
    const result = render(view(allowAll));
    expect(await screen.findByRole("alert")).toHaveTextContent("No other revision is substituted");
    expect(screen.getByRole("button", { name: "Retry" })).toBeInTheDocument();
    expect(api.revision).toHaveBeenCalledTimes(1);

    result.rerender(view(withoutRevisionRead));

    // The error stays cached; only the permission gate can remove the request.
    expect(client.getQueryState(projectRevisionQueryKey(project.id, a.revision_id))?.status).toBe("error");
    expect(screen.getByRole("status")).toHaveTextContent("Commit and sync details are not available to your role.");
    expect(screen.queryByRole("button", { name: "Retry" })).not.toBeInTheDocument();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(api.revision).toHaveBeenCalledTimes(1);
  });

  it("keeps current sync metadata masked when the pinned draft id is empty but the project still has a revision", async () => {
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const view = (permissions: PermissionsValue) => (
      <PermissionsContext.Provider value={permissions}>
        <QueryClientProvider client={client}><MemoryRouter><GitSourceSummary project={project} selection={{ kind: "fixed", revision_id: "" }} /></MemoryRouter></QueryClientProvider>
      </PermissionsContext.Provider>
    );
    const result = render(view(allowAll));
    expect(await screen.findByText("Last successful sync")).toBeInTheDocument();
    await waitFor(() => expect(screen.getByText("Last successful sync").parentElement?.querySelector("time")).toHaveAttribute("datetime", a.created_at));
    expect(api.revision).toHaveBeenCalledTimes(1);

    result.rerender(view(withoutRevisionRead));

    expect(screen.getByRole("status")).toHaveTextContent("Commit and sync details are not available to your role.");
    expect(screen.queryByText("Last successful sync")).not.toBeInTheDocument();
    expect(screen.getByText("Pin commit")).toBeInTheDocument();
    expect(api.revision).toHaveBeenCalledTimes(1);
  });
});

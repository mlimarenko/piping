import { act, fireEvent, screen, waitFor } from "@testing-library/react";
import { render } from "@/test/pageChrome";
import { EditorView } from "@codemirror/view";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { beforeEach, describe, expect, it, vi } from "vitest";
import "@/shared/i18n";
import en from "@/shared/i18n/locales/en";
import { AllPermissions } from "@/test/permissions";
import ConfigContexts from "./ConfigContexts";
import type * as configContextsApi from "@/features/inventory/config-contexts-api";

const mocks = vi.hoisted(() => ({
  listContexts: vi.fn(),
  createContext: vi.fn(),
  updateContext: vi.fn(),
  deleteContext: vi.fn(),
  listBindings: vi.fn(),
}));

vi.mock("@/features/inventory/config-contexts-api", async (original) => ({
  ...await original<typeof configContextsApi>(),
  listContexts: mocks.listContexts,
  createContext: mocks.createContext,
  updateContext: mocks.updateContext,
  deleteContext: mocks.deleteContext,
  listBindings: mocks.listBindings,
}));

function mount() {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  return render(
    <QueryClientProvider client={client}>
      <AllPermissions>
        <ConfigContexts />
      </AllPermissions>
    </QueryClientProvider>,
  );
}

describe("ConfigContexts shared CodeEditor integration", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mocks.listContexts.mockResolvedValue({
      items: [
        {
          id: "ctx-1",
          name: "Base NTP",
          description: "Regional NTP servers",
          weight: 1000,
          active: true,
          data: '{\n  "ntp": ["10.0.0.1"]\n}',
        },
      ],
      total: 1,
    });
    mocks.listBindings.mockResolvedValue({ items: [], total: 0 });
  });

  it("edits and formats JSON through the shared CodeMirror editor", async () => {
    mocks.createContext.mockResolvedValue({
      id: "ctx-2",
      name: "DNS Layer",
      description: "",
      weight: 1000,
      active: false,
      data: '{\n  "dns": [\n    "1.1.1.1"\n  ]\n}',
    });
    mount();
    await screen.findByText("Base NTP");

    fireEvent.click(screen.getByRole("button", { name: new RegExp(en.configContexts.newContext, "i") }));
    await screen.findByRole("heading", { name: en.configContexts.createTitle });
    const nameInput = screen.getByLabelText(new RegExp(`^${en.name}`, "i"));
    fireEvent.change(nameInput, { target: { value: "DNS Layer" } });

    const editorHost = await screen.findByLabelText(en.configContexts.contextData);
    await waitFor(() => expect(editorHost.querySelector(".cm-editor")).not.toBeNull());
    const view = EditorView.findFromDOM(editorHost.querySelector<HTMLElement>(".cm-editor")!)!;

    act(() => {
      view.dispatch({
        changes: { from: 0, to: view.state.doc.length, insert: '{"dns":["1.1.1.1"]}' },
      });
    });

    await waitFor(() => expect(screen.getByRole("button", { name: en.configContexts.formatJson })).toBeEnabled());
    fireEvent.click(screen.getByRole("button", { name: en.configContexts.formatJson }));
    await waitFor(() => expect(view.state.doc.toString()).toBe('{\n  "dns": [\n    "1.1.1.1"\n  ]\n}'));

    fireEvent.click(screen.getByRole("button", { name: en.create }));
    await waitFor(() =>
      expect(mocks.createContext).toHaveBeenCalledWith(
        expect.objectContaining({
          name: "DNS Layer",
          data: '{\n  "dns": [\n    "1.1.1.1"\n  ]\n}',
        }),
      ),
    );
  });

  it("flags invalid JSON with line/column, jumps to the error position, marks preview stale, and blocks stale downloads", async () => {
    mount();
    await screen.findByText("Base NTP");

    fireEvent.click(screen.getByRole("button", { name: new RegExp(en.configContexts.newContext, "i") }));
    await screen.findByRole("heading", { name: en.configContexts.createTitle });
    const nameInput = screen.getByLabelText(new RegExp(`^${en.name}`, "i"));
    fireEvent.change(nameInput, { target: { value: "Broken Layer" } });

    const editorHost = await screen.findByLabelText(en.configContexts.contextData);
    await waitFor(() => expect(editorHost.querySelector(".cm-editor")).not.toBeNull());
    const view = EditorView.findFromDOM(editorHost.querySelector<HTMLElement>(".cm-editor")!)!;

    act(() => {
      view.dispatch({
        changes: {
          from: 0,
          to: view.state.doc.length,
          insert: '{\n  "safe": "<script>alert(1)</script>"\n}',
        },
      });
    });

    const preview = await screen.findByTestId("config-context-preview");
    expect(preview).toHaveAttribute("data-stale", "false");
    expect(preview.textContent).toContain("<script>alert(1)</script>");
    expect(preview.querySelector("script")).toBeNull();
    expect(screen.getByRole("button", { name: en.configContexts.preview.download })).toBeEnabled();

    act(() => {
      view.dispatch({
        changes: {
          from: 0,
          to: view.state.doc.length,
          insert: '{\n  "broken": \n}',
        },
        selection: { anchor: 0 },
      });
    });

    const errorButton = await screen.findByRole("button", {
      name: new RegExp(en.configContexts.focusError, "i"),
    });
    expect(errorButton).toHaveTextContent(/\$\.broken\s+\(line\s+3,\s+column\s+1\)/i);
    expect(editorHost).toHaveAttribute("aria-invalid", "true");
    expect(screen.getByRole("button", { name: en.create })).toBeDisabled();

    // Preview remains on the last valid revision, marked stale, and download is disabled.
    expect(preview).toHaveAttribute("data-stale", "true");
    expect(preview.textContent).toContain("<script>alert(1)</script>");
    expect(screen.getByRole("button", { name: en.configContexts.preview.download })).toBeDisabled();

    // Clicking the JSON error badge moves the cursor to the error position.
    fireEvent.click(errorButton);
    await waitFor(() => expect(view.state.selection.main.anchor).toBeGreaterThan(0));
  });

  it("preserves the draft on failed save and prompts the discard guard on dirty Back", async () => {
    mocks.createContext.mockRejectedValue(new Error("Database write failed"));
    mount();
    await screen.findByText("Base NTP");

    fireEvent.click(screen.getByRole("button", { name: new RegExp(en.configContexts.newContext, "i") }));
    await screen.findByRole("heading", { name: en.configContexts.createTitle });
    const nameInput = screen.getByLabelText(new RegExp(`^${en.name}`, "i"));
    fireEvent.change(nameInput, { target: { value: "Preserved Draft" } });

    const editorHost = await screen.findByLabelText(en.configContexts.contextData);
    await waitFor(() => expect(editorHost.querySelector(".cm-editor")).not.toBeNull());
    const view = EditorView.findFromDOM(editorHost.querySelector<HTMLElement>(".cm-editor")!)!;

    act(() => {
      view.dispatch({
        changes: { from: 0, to: view.state.doc.length, insert: '{"ntp":["192.0.2.1"]}' },
      });
    });

    fireEvent.click(screen.getByRole("button", { name: en.create }));
    expect(await screen.findByRole("alert")).toHaveTextContent(en.configContexts.saveFailed);
    expect(screen.getByRole("heading", { name: en.configContexts.createTitle })).toBeInTheDocument();
    expect(nameInput).toHaveValue("Preserved Draft");
    expect(view.state.doc.toString()).toBe('{"ntp":["192.0.2.1"]}');

    // Back button when dirty must open the unsaved-changes confirmation dialog.
    fireEvent.click(screen.getByRole("button", { name: en.back }));
    expect(await screen.findByRole("alertdialog")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: en.entityEditor.continueEditing }));
    expect(screen.getByRole("heading", { name: en.configContexts.createTitle })).toBeInTheDocument();
  });
});

import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { Suspense, useState } from "react";
import { describe, expect, it, vi } from "vitest";
import { ErrorBoundary } from "./ErrorBoundary";
import { lazyRoute, routeModuleFailure } from "@/shared/lib/routeLazy";

const captureClientError = vi.hoisted(() => vi.fn());
vi.mock("@/shared/lib/telemetry", () => ({ captureClientError }));

function Boom({ explode }: { explode: boolean }) {
  if (explode) throw new Error("boom");
  return <div>page content</div>;
}

describe("ErrorBoundary", () => {
  it("renders the fallback instead of the crashed child", () => {
    // React logs the caught error; silence it so the run stays readable.
    const consoleError = vi.spyOn(console, "error").mockImplementation(() => {});
    captureClientError.mockClear();
    render(
      <ErrorBoundary scope="Page" boundary="page">
        <Boom explode />
      </ErrorBoundary>,
    );
    expect(screen.queryByText("page content")).not.toBeInTheDocument();
    // Classification, boundary and owning route only: the fallback label, the
    // message and the component stack are not part of the report contract.
    expect(captureClientError.mock.calls).toHaveLength(1);
    const [source, error, attribution] = captureClientError.mock.calls[0] ?? [];
    expect(source).toBe("react");
    expect(error).toBeInstanceOf(Error);
    expect(attribution).toEqual({ boundary: "page" });
    expect(JSON.stringify(attribution)).not.toContain("Page");
    consoleError.mockRestore();
  });

  it.each(["app", "page", "workspace"] as const)(
    "reports the %s boundary that caught the exception",
    (boundary) => {
      const consoleError = vi.spyOn(console, "error").mockImplementation(() => {});
      captureClientError.mockClear();
      render(
        <ErrorBoundary boundary={boundary}>
          <Boom explode />
        </ErrorBoundary>,
      );
      expect(captureClientError).toHaveBeenCalledTimes(1);
      expect(captureClientError.mock.calls[0]?.[2]).toEqual({ boundary });
      consoleError.mockRestore();
    },
  );

  it("names the owning route of a retained workspace failure", () => {
    const consoleError = vi.spyOn(console, "error").mockImplementation(() => {});
    captureClientError.mockClear();
    render(
      <ErrorBoundary boundary="workspace" ownerRoute="connections">
        <Boom explode />
      </ErrorBoundary>,
    );
    expect(captureClientError.mock.calls[0]?.[2]).toEqual({
      boundary: "workspace",
      route: "connections",
    });
    consoleError.mockRestore();
  });

  it("reports an untagged boundary without inventing attribution", () => {
    const consoleError = vi.spyOn(console, "error").mockImplementation(() => {});
    captureClientError.mockClear();
    render(
      <ErrorBoundary>
        <Boom explode />
      </ErrorBoundary>,
    );
    expect(captureClientError.mock.calls[0]?.[2]).toBeUndefined();
    consoleError.mockRestore();
  });

  it("attributes a rejected route chunk to its boundary as a module-load failure", async () => {
    // React logs the caught error; silence it so the run stays readable.
    const consoleError = vi.spyOn(console, "error").mockImplementation(() => {});
    captureClientError.mockClear();
    const Broken = lazyRoute(() =>
      Promise.reject(new Error("chunk SECRET_MARKER failed to evaluate")),
    );

    render(
      <ErrorBoundary boundary="page">
        <Suspense fallback={<div>loading</div>}>
          <Broken />
        </Suspense>
      </ErrorBoundary>,
    );

    await waitFor(() => {
      expect(captureClientError).toHaveBeenCalledTimes(1);
    });
    const [source, error, attribution] = captureClientError.mock.calls[0] ?? [];
    expect(source).toBe("react");
    expect(routeModuleFailure(error)).toBeDefined();
    expect(attribution).toEqual({ boundary: "page" });
    expect(screen.getByRole("button", { name: "Retry" })).toBeInTheDocument();
    consoleError.mockRestore();
  });

  it("clears the error when resetKey changes, so navigating away recovers", () => {
    const consoleError = vi.spyOn(console, "error").mockImplementation(() => {});

    function Harness() {
      const [route, setRoute] = useState("/a");
      return (
        <>
          <button type="button" onClick={() => setRoute("/b")}>
            navigate
          </button>
          <ErrorBoundary scope="Page" boundary="page" resetKey={route}>
            <Boom explode={route === "/a"} />
          </ErrorBoundary>
        </>
      );
    }

    render(<Harness />);
    expect(screen.queryByText("page content")).not.toBeInTheDocument();

    // Before resetKey existed the fallback survived navigation, because the
    // only recovery was a retry that re-rendered the very route that threw.
    fireEvent.click(screen.getByRole("button", { name: "navigate" }));
    expect(screen.getByText("page content")).toBeInTheDocument();

    consoleError.mockRestore();
  });
});

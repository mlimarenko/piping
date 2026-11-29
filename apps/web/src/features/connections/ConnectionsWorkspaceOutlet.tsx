import { Suspense, useState } from "react";
import { useLocation } from "react-router";
import { RequireCapability } from "@/shared/auth/permissions";
import { lazyRoute } from "@/shared/lib/routeLazy";
import { ErrorBoundary } from "@/shared/ui-shared/ErrorBoundary";
import { PageRenderError } from "@/shared/ui-shared/PageState";

const ConnectionsWorkspace = lazyRoute(() => import("./ConnectionsWorkspace"));

/** A running workspace belongs to the authenticated shell, not to an editor route. */
export default function ConnectionsWorkspaceOutlet() {
  const { pathname } = useLocation();
  const visible = pathname === "/connections";
  // Every entry into connections, including Back, gets a new reset key. Leaving
  // keeps the retained workspace and any hidden failure in place.
  const [visit, setVisit] = useState(() => ({ visible, visited: visible, entry: visible ? 1 : 0 }));
  if (visit.visible !== visible) {
    setVisit({ visible, visited: visit.visited || visible, entry: visit.entry + (visible ? 1 : 0) });
  }
  if (!visit.visited) return null;
  return <div hidden={!visible} inert={!visible} className="h-full min-h-0 min-w-0" aria-hidden={!visible}>
    <RequireCapability visible={visible} check={permissions => permissions.can("READ", "CONNECTION_TARGET")}>
      <ErrorBoundary scope="ConnectionsWorkspace" boundary="workspace" ownerRoute="connections" resetKey={String(visit.entry)}
        fallback={({ reset }) => <PageRenderError reset={reset} visible={visible} />}>
        <Suspense fallback={null}><ConnectionsWorkspace visible={visible} /></Suspense>
      </ErrorBoundary>
    </RequireCapability>
  </div>;
}

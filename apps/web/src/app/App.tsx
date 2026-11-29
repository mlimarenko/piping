// Vite resolves the package-relative font URLs before Tailwind processes app CSS.
import "medeo-font/sans.css";
import "medeo-font/mono.css";

import { Suspense } from "react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { createBrowserRouter, RouterProvider, Route, Routes, Navigate, useParams } from "react-router";
import { Loader2 } from "lucide-react";
import { Toaster as Sonner } from "@/shared/ui-primitives/sonner";
import { Toaster } from "@/shared/ui-primitives/toaster";
import { TooltipProvider } from "@/shared/ui-primitives/tooltip";
import { ThemeProvider } from "@/shared/hooks/use-theme";
import { ErrorBoundary } from "@/shared/ui-shared/ErrorBoundary";
import { captureClientError } from "@/shared/lib/telemetry";
import { lazyRoute } from "@/shared/lib/routeLazy";
import { BrandingProvider } from "@/app/BrandingContext";
import DesktopShellFrame from "@/app/desktop/DesktopShellFrame";
import { useSettingsSync } from "@/shared/settings/sync";
import {
  ACCOUNT_SETTINGS_ROUTE,
  INSTANCE_SETTINGS_ROUTE,
} from "@/shared/settings/navigation";

import AppShell from "@/app/layout/AppShell";
import PageLayout from "@/shared/ui-shared/PageLayout";
import { Outlet } from "react-router";
import AuthLogin from "@/features/auth/AuthLogin";
import AuthRedirect from "@/features/auth/AuthRedirect";
import SessionRecovery from "@/features/auth/SessionRecovery";
import { RequireCapability } from "@/shared/auth/permissions";
import { requiresCapability, usePermissions } from "@/shared/auth/permissionsContext";
import { surfaceAccess } from "./access";
import { playbookSettingsTabGate } from "@/features/playbooks/playbookNavigation";
import { firstLandingPath } from "./navigation";
import {
  TARGET_SET_EDITOR_NEW_PATH,
  TARGET_SET_EDITOR_EDIT_PATH,
  SCHEDULE_EDITOR_NEW_PATH,
  SCHEDULE_EDITOR_EDIT_PATH,
  EXECUTION_ENVIRONMENT_EDITOR_NEW_PATH,
  PROJECT_EDITOR_NEW_PATH,
  JOB_TEMPLATE_EDITOR_NEW_PATH,
  JOB_TEMPLATE_EDITOR_EDIT_PATH,
} from "@/features/playbooks/playbookEditorRoutes";
import { CUSTOM_FIELDS_ROUTE } from "@/features/inventory/customFieldsRoutes";
import { SYNC_SOURCE_RUN_ROUTE, SYNC_SOURCE_SECTIONS } from "@/features/inventory/syncSections";
import {
  USER_CREDENTIAL_NEW_ROUTE,
  USER_TOKEN_NEW_ROUTE,
} from "@/features/user-settings/userSettingsRoutes";

// Hot-path pages: rendered on the default route or on every navigation.
// NotFound is tiny and kept eager. ConnectionsWorkspace is lazy because the
// default route always redirects through auth first — it is never rendered
// before the shell hydrates.
import NotFound from "@/pages/NotFound";

// Heavy / off-the-default-route pages: split out so the initial main chunk
// stays small. Each lazyRoute() yields a separate vite chunk; a rejected chunk
// import is tagged so the failing boundary reports a module-load fault.
const ConnectionConfig = lazyRoute(() => import("@/features/connections/connection-config/ConnectionConfig"));
const ConnectionConfigEditor = lazyRoute(() => import("@/features/connections/connection-config/ConnectionConfigEditor"));
const ConnectionConfigDetail = lazyRoute(() => import("@/features/connections/connection-config/ConnectionConfigDetail"));
const CustomFields = lazyRoute(() => import("@/features/inventory/CustomFields"));
const ActiveConnections = lazyRoute(() => import("@/features/connections/ActiveConnections"));
const ProxyNodes = lazyRoute(() => import("@/features/connections/ProxyNodes"));
const DeviceDashboardPage = lazyRoute(() => import("@/features/device-dashboard/DeviceDashboardPage"));
const SyncPage = lazyRoute(() => import("@/features/inventory/SyncPage"));
const SyncMappingList = lazyRoute(() => import("@/features/inventory/SyncMappingList"));
const SyncSourceDetail = lazyRoute(() => import("@/features/inventory/SyncSourceDetail"));
const SyncMappingEditor = lazyRoute(() => import("@/features/inventory/SyncMappingEditor"));
const SyncPullScheduleDetail = lazyRoute(() => import("@/features/inventory/SyncPullScheduleDetail"));
const InventoryResources = lazyRoute(() => import("@/features/inventory/InventoryResources"));
const DataflowsPage = lazyRoute(() => import("@/features/inventory/DataflowsPage"));
const DataflowEditorPage = lazyRoute(() => import("@/features/inventory/DataflowEditorPage"));
const ApplicationsPage = lazyRoute(() => import("@/features/inventory/ApplicationsPage"));
const ApplicationEditorPage = lazyRoute(() => import("@/features/inventory/ApplicationEditorPage"));
const DataflowGroupsPage = lazyRoute(() => import("@/features/inventory/DataflowGroupsPage"));
const DataflowGroupEditorPage = lazyRoute(() => import("@/features/inventory/DataflowGroupEditorPage"));
const AddressGroupsPage = lazyRoute(() => import("@/features/inventory/AddressGroupsPage"));
const AddressGroupEditorPage = lazyRoute(() => import("@/features/inventory/AddressGroupEditorPage"));
const EntityResourceEditorPage = lazyRoute(() => import("@/features/inventory/EntityResourceEditorPage"));
const InventoryResourceDetailPage = lazyRoute(() => import("@/features/inventory/InventoryResourceDetailPage"));
const InventoryTemplates = lazyRoute(() => import("@/features/inventory/InventoryTemplates"));
const TemplateEditorPage = lazyRoute(() => import("@/features/inventory/TemplateEditorPage"));
const BackupPage = lazyRoute(() => import("@/features/backup/BackupPage"));
const ObservabilityPage = lazyRoute(() => import("@/features/observability/ObservabilityPage"));
const PlaybooksPage = lazyRoute(() => import("@/features/playbooks/PlaybooksPage"));
const ProjectFilesPage = lazyRoute(() => import("@/features/playbooks/ProjectFilesPage"));
const TargetSetEditorPage = lazyRoute(() => import("@/features/playbooks/TargetSetEditorPage"));
const ScheduleEditorPage = lazyRoute(() => import("@/features/playbooks/ScheduleEditorPage"));
const ExecutionEnvironmentEditorPage = lazyRoute(() => import("@/features/playbooks/ExecutionEnvironmentEditorPage"));
const ProjectEditorPage = lazyRoute(() => import("@/features/playbooks/ProjectEditorPage"));
const JobTemplateEditorPage = lazyRoute(() => import("@/features/playbooks/JobTemplateEditorPage"));
const AutomationSecretsPage = lazyRoute(() => import("@/features/automation-secrets/AutomationSecretsPage"));
const McpAdminPage = lazyRoute(() => import("@/features/mcp/McpAdminPage"));
const AccessControlWorkspace = lazyRoute(() => import("@/features/access-control/AccessControlWorkspace"));
const AuditLog = lazyRoute(() => import("@/features/audit/AuditLog"));
const LicensePage = lazyRoute(() => import("@/features/licensing/LicensePage"));
const WebhooksPage = lazyRoute(() => import("@/features/webhooks/WebhooksPage"));
const AppearancePage = lazyRoute(() => import("@/features/branding/AppearancePage"));
const AdminSettingsPage = lazyRoute(() => import("@/features/settings/AdminSettingsPage"));
const UserSettings = lazyRoute(() => import("@/features/user-settings/UserSettings"));
const ApiDocsPage = lazyRoute(() => import("@/features/api-docs/ApiDocsPage"));
// DetachedSession pulls in guacamole/xterm bundles for the
// session viewer; never load it on the default route.
const DetachedSession = lazyRoute(() => import("@/pages/DetachedSession"));
const DetachedGroup = lazyRoute(() => import("@/pages/DetachedGroup"));
const ObservedSession = lazyRoute(() => import("@/pages/ObservedSession"));
const ProxyNodeEditor = lazyRoute(() => import("@/features/connections/ProxyNodeEditor"));
const ProxyNodeDetail = lazyRoute(() => import("@/features/connections/ProxyNodeDetail"));
const ProxyAssignmentEditor = lazyRoute(() => import("@/features/connections/ProxyAssignmentEditor"));
const QuerySourceEditor = lazyRoute(() => import("@/features/observability/QuerySourceEditor"));
const ProfileAssignmentEditor = lazyRoute(() => import("@/features/observability/ProfileAssignmentEditor"));
const ProfileAssignmentDetail = lazyRoute(() => import("@/features/observability/ProfileAssignmentDetail"));
const ProfileEditor = lazyRoute(() => import("@/features/observability/ProfileEditor"));
const ProfileDetail = lazyRoute(() => import("@/features/observability/ProfileDetail"));
const QuerySourceDetail = lazyRoute(() => import("@/features/observability/QuerySourceDetail"));
const MetricQueryEditor = lazyRoute(() => import("@/features/observability/MetricQueryEditor"));
const MetricQueryDetail = lazyRoute(() => import("@/features/observability/MetricQueryDetail"));
const MetricSetEditor = lazyRoute(() => import("@/features/observability/MetricSetEditor"));
const MetricSetDetail = lazyRoute(() => import("@/features/observability/MetricSetDetail"));
const AlertSourceEditor = lazyRoute(() => import("@/features/observability/AlertSourceEditor"));
const AlertSourceDetail = lazyRoute(() => import("@/features/observability/AlertSourceDetail"));
const ExternalTargetEditor = lazyRoute(() => import("@/features/observability/ExternalTargetEditor"));
const ExternalTargetDetail = lazyRoute(() => import("@/features/observability/ExternalTargetDetail"));
const TargetRuleEditor = lazyRoute(() => import("@/features/observability/TargetRuleEditor"));
const TargetRuleDetail = lazyRoute(() => import("@/features/observability/TargetRuleDetail"));
const UserCredentialEditor = lazyRoute(() => import("@/features/user-settings/UserCredentialEditor"));
const UserTokenEditor = lazyRoute(() => import("@/features/user-settings/UserTokenEditor"));

function captureMutationError(error: Error): void {
  // A failed mutation is application code, not a transport report: the API
  // client owns the bounded API failure counter, and this path only records the
  // classification and route.
  captureClientError("react", error);
}

const queryClient = new QueryClient({
  defaultOptions: {
    queries: {
      retry: (failureCount, error) => {
        const status = (error as { status?: number })?.status;
        if (status === 401 || status === 403 || status === 404) return false;
        return failureCount < 2;
      },
      refetchOnWindowFocus: false,
      staleTime: 30_000,
    },
    mutations: {
      onError: captureMutationError,
    },
  },
});

const RouteFallback = () => (
  <div className="flex min-h-[40vh] items-center justify-center">
    <Loader2 className="h-6 w-6 animate-spin text-muted-foreground" />
  </div>
);

// Router base path. In the normal app `import.meta.env.BASE_URL` is "/", so the
// basename is undefined (default). The demo build (`--mode demo`) sets the Vite
// base to "/demo-app/", so the router is mounted under "/demo-app" to match the
// portal's embed path — additive, no effect on the production app.
const ROUTER_BASENAME =
  import.meta.env.BASE_URL && import.meta.env.BASE_URL !== "/"
    ? import.meta.env.BASE_URL.replace(/\/$/, "")
    : undefined;

function RootLanding() {
  return <Navigate to={firstLandingPath(usePermissions())} replace />;
}

function SyncMappingRoute() {
  const { id, mode } = useParams();
  const action = mode === "readonly" ? "READ" : mode === "create" || !id ? "CREATE" : "UPDATE";
  return <RequireCapability check={requiresCapability(action, "INVENTORY")}><SyncMappingEditor /></RequireCapability>;
}

const AppRoutes = () => (
  <>
              <SessionRecovery />
              <ErrorBoundary scope="App" boundary="app">
                <Suspense fallback={<RouteFallback />}>
                  <Routes>
                    <Route path="/auth/login" element={<AuthLogin />} />
                    <Route path="/auth/redirect" element={<AuthRedirect />} />
                    <Route path="/connections/detached/:connectionId" element={<DetachedSession />} />
                    <Route path="/connections/detached-group" element={<DetachedGroup />} />
                    <Route path="/connections/observe/:sessionId" element={<ObservedSession />} />

                    <Route element={<AppShell />}>
                      <Route path="/" element={<RootLanding />} />
                      {/* Connections/inventory route gates mirror the sidebar
                          `gate:` entries in app/navigation.ts — a deep link must not
                          render a privileged frame the nav already hides. */}
                      <Route path="/connections" element={null} />
                      <Route path="/playbooks/projects/:projectId/*" element={<PageLayout fill className="h-full"><RequireCapability check={(p) => p.can("READ", "PLAYBOOK_PROJECT")}><ProjectFilesPage /></RequireCapability></PageLayout>} />
                      {/* All management routes share one canvas, in every load and permission state. */}
                      <Route element={<PageLayout fill><Outlet /></PageLayout>}>
                        <Route path="/connections/config" element={<RequireCapability check={surfaceAccess.connectionConfig}><ConnectionConfig /></RequireCapability>} />
                        <Route path="/playbooks/runs" element={<RequireCapability check={(p) => p.can("READ", "PLAYBOOK_RUN_GROUP")}><PlaybooksPage initialTab="runs" /></RequireCapability>} />
                        <Route path="/connections/config/:id" element={<RequireCapability check={(p) => p.can("READ", "CONFIG_CONTEXT")}><ConnectionConfigDetail /></RequireCapability>} />
                      <Route path="/connections/config/new" element={<RequireCapability check={requiresCapability("CREATE", "CONFIG_CONTEXT")}><ConnectionConfigEditor /></RequireCapability>} />
                      <Route path="/connections/config/:id/edit" element={<RequireCapability check={requiresCapability("UPDATE", "CONFIG_CONTEXT")}><ConnectionConfigEditor /></RequireCapability>} />

                      <Route path="/connections/active" element={<RequireCapability check={surfaceAccess.activeConnections}><ActiveConnections /></RequireCapability>} />
                      <Route path="/connections/proxies" element={<RequireCapability check={surfaceAccess.proxyNodes}><ProxyNodes /></RequireCapability>} />
                       <Route path="/inventory/sync" element={<RequireCapability check={surfaceAccess.inventory}><SyncPage /></RequireCapability>} />
                       <Route path="/inventory/sync/mappings" element={<RequireCapability check={surfaceAccess.inventory}><SyncMappingList /></RequireCapability>} />
                       <Route path="/inventory/sync/pull-schedules/:id" element={<RequireCapability check={surfaceAccess.inventory}><SyncPullScheduleDetail /></RequireCapability>} />
                       {SYNC_SOURCE_SECTIONS.map(({ value, path }) => (
                         <Route key={value} path={path} element={<RequireCapability check={surfaceAccess.inventory}><SyncSourceDetail section={value} /></RequireCapability>} />
                       ))}
                       <Route path={SYNC_SOURCE_RUN_ROUTE} element={<RequireCapability check={surfaceAccess.inventory}><SyncSourceDetail section="runs" /></RequireCapability>} />
                      <Route path="/inventory/dataflows" element={<RequireCapability check={(p) => p.can("READ", "INVENTORY")}><DataflowsPage /></RequireCapability>} />
                      <Route path="/inventory/dataflows/applications" element={<RequireCapability check={(p) => p.can("READ", "INVENTORY")}><ApplicationsPage /></RequireCapability>} />
                      <Route path="/inventory/dataflows/groups" element={<RequireCapability check={(p) => p.can("READ", "INVENTORY")}><DataflowGroupsPage /></RequireCapability>} />
                      <Route path="/inventory/dataflows/address-groups" element={<RequireCapability check={(p) => p.can("READ", "INVENTORY")}><AddressGroupsPage /></RequireCapability>} />
                      <Route path="/inventory/templates" element={<RequireCapability check={(p) => p.can("READ", "INVENTORY")}><InventoryTemplates /></RequireCapability>} />
                      <Route path="/api-docs" element={<ApiDocsPage />} />
                      <Route
                        path="/playbooks/projects"
                        element={<RequireCapability check={surfaceAccess.playbookProjects}><PlaybooksPage initialTab="projects" /></RequireCapability>}
                      />
                      <Route
                        path="/playbooks/jobs"
                        element={<RequireCapability check={surfaceAccess.playbookJobTemplates}><PlaybooksPage initialTab="job-templates" /></RequireCapability>}
                      />
                      <Route
                        path="/playbooks/settings"
                        element={<RequireCapability check={playbookSettingsTabGate}><PlaybooksPage initialTab="settings" /></RequireCapability>}
                      />
                      <Route
                        path="/playbooks/settings/execution-environments"
                        element={<RequireCapability check={surfaceAccess.playbookExecutionEnvironments}><PlaybooksPage initialTab="execution-environments" /></RequireCapability>}
                      />
                      <Route
                        path="/playbooks/settings/target-sets"
                        element={<RequireCapability check={surfaceAccess.playbookTargetSets}><PlaybooksPage initialTab="target-sets" /></RequireCapability>}
                      />
                      <Route path="/playbooks/settings/assignments" element={<RequireCapability check={surfaceAccess.playbookAssignments}><PlaybooksPage initialTab="assignments" /></RequireCapability>} />
                      <Route path="/playbooks/settings/service-principals" element={<RequireCapability check={surfaceAccess.playbookServicePrincipals}><PlaybooksPage initialTab="service-principals" /></RequireCapability>} />
                      <Route
                        path="/playbooks/schedules"
                        element={<RequireCapability check={surfaceAccess.playbookSchedules}><PlaybooksPage initialTab="schedules" /></RequireCapability>}
                      />
                      <Route path="/automation/secrets" element={<RequireCapability check={(p) => p.can("READ", "SECRET_VARIABLE")}><AutomationSecretsPage /></RequireCapability>} />


                      <Route path="/access-control" element={<RequireCapability check={surfaceAccess.accessWorkspace}><AccessControlWorkspace /></RequireCapability>} />
                      <Route path={ACCOUNT_SETTINGS_ROUTE} element={<UserSettings />} />
                      <Route path="/observability" element={<RequireCapability check={surfaceAccess.monitoring}><ObservabilityPage /></RequireCapability>} />
                      <Route path={CUSTOM_FIELDS_ROUTE} element={<RequireCapability check={surfaceAccess.inventory}><CustomFields /></RequireCapability>} />
                      <Route path="/inventory/resources" element={<RequireCapability check={surfaceAccess.inventory}><InventoryResources /></RequireCapability>} />

                        <Route path="/inventory/resources/:entity/:id" element={<RequireCapability check={(p) => p.can("READ", "INVENTORY")}><InventoryResourceDetailPage /></RequireCapability>} />
                        <Route path="/connections/proxies/:id" element={<RequireCapability check={surfaceAccess.proxyNodes}><ProxyNodeDetail /></RequireCapability>} />
                        <Route path="/observability/sources/:id" element={<RequireCapability check={surfaceAccess.monitoring}><QuerySourceDetail /></RequireCapability>} />
                        <Route path="/observability/profile-assignments/:id" element={<RequireCapability check={surfaceAccess.monitoring}><ProfileAssignmentDetail /></RequireCapability>} />
                        <Route path="/observability/profiles/:id" element={<RequireCapability check={surfaceAccess.monitoring}><ProfileDetail /></RequireCapability>} />
                        <Route path="/observability/profiles/new" element={<RequireCapability check={requiresCapability("CREATE", "MONITORING", "entry")}><ProfileEditor /></RequireCapability>} />
                        <Route path="/observability/profiles/:id/edit" element={<RequireCapability check={requiresCapability("UPDATE", "MONITORING", "entry")}><ProfileEditor /></RequireCapability>} />
                        <Route path="/observability/rules/new" element={<RequireCapability check={requiresCapability("CREATE", "MONITORING", "entry")}><TargetRuleEditor /></RequireCapability>} />
                        <Route path="/observability/rules/:id/edit" element={<RequireCapability check={requiresCapability("UPDATE", "MONITORING", "entry")}><TargetRuleEditor /></RequireCapability>} />
                        <Route path="/observability/rules/:id" element={<RequireCapability check={surfaceAccess.monitoring}><TargetRuleDetail /></RequireCapability>} />
                        <Route path="/observability/metrics/:id" element={<RequireCapability check={surfaceAccess.monitoring}><MetricQueryDetail /></RequireCapability>} />
                        <Route path="/observability/sets/:id" element={<RequireCapability check={surfaceAccess.monitoring}><MetricSetDetail /></RequireCapability>} />
                        <Route path="/observability/alert-sources/:id" element={<RequireCapability check={surfaceAccess.monitoring}><AlertSourceDetail /></RequireCapability>} />
                        <Route path="/observability/external-targets/:id" element={<RequireCapability check={surfaceAccess.monitoring}><ExternalTargetDetail /></RequireCapability>} />
                        <Route path={TARGET_SET_EDITOR_NEW_PATH} element={<RequireCapability check={requiresCapability("CREATE", "PLAYBOOK_TARGET_SET")}><TargetSetEditorPage /></RequireCapability>} />
                        <Route path={TARGET_SET_EDITOR_EDIT_PATH} element={<RequireCapability check={requiresCapability("UPDATE", "PLAYBOOK_TARGET_SET")}><TargetSetEditorPage /></RequireCapability>} />
                        <Route path={SCHEDULE_EDITOR_NEW_PATH} element={<RequireCapability check={requiresCapability("CREATE", "PLAYBOOK_SCHEDULE")}><ScheduleEditorPage /></RequireCapability>} />
                        <Route path={SCHEDULE_EDITOR_EDIT_PATH} element={<RequireCapability check={requiresCapability("UPDATE", "PLAYBOOK_SCHEDULE")}><ScheduleEditorPage /></RequireCapability>} />
                        <Route path="/inventory/resources/:entity/new" element={<RequireCapability check={requiresCapability("CREATE", "INVENTORY")}><EntityResourceEditorPage /></RequireCapability>} />
                        <Route path="/inventory/resources/:entity/:id/edit" element={<RequireCapability check={requiresCapability("UPDATE", "INVENTORY")}><EntityResourceEditorPage /></RequireCapability>} />
                        <Route path="/inventory/templates/new" element={<RequireCapability check={requiresCapability("CREATE", "INVENTORY")}><TemplateEditorPage /></RequireCapability>} />
                        <Route path="/inventory/templates/:id/edit" element={<RequireCapability check={requiresCapability("UPDATE", "INVENTORY")}><TemplateEditorPage /></RequireCapability>} />
                        <Route path="/inventory/dataflows/new" element={<RequireCapability check={requiresCapability("CREATE", "INVENTORY")}><DataflowEditorPage /></RequireCapability>} />
                        <Route path="/inventory/dataflows/:id/edit" element={<RequireCapability check={requiresCapability("UPDATE", "INVENTORY")}><DataflowEditorPage /></RequireCapability>} />
                        <Route path="/inventory/dataflows/applications/new" element={<RequireCapability check={requiresCapability("CREATE", "INVENTORY")}><ApplicationEditorPage /></RequireCapability>} />
                        <Route path="/inventory/dataflows/applications/:id/edit" element={<RequireCapability check={requiresCapability("UPDATE", "INVENTORY")}><ApplicationEditorPage /></RequireCapability>} />
                        <Route path="/inventory/dataflows/groups/new" element={<RequireCapability check={requiresCapability("CREATE", "INVENTORY")}><DataflowGroupEditorPage /></RequireCapability>} />
                        <Route path="/inventory/dataflows/groups/:id/edit" element={<RequireCapability check={requiresCapability("UPDATE", "INVENTORY")}><DataflowGroupEditorPage /></RequireCapability>} />
                        <Route path="/inventory/dataflows/address-groups/new" element={<RequireCapability check={requiresCapability("CREATE", "INVENTORY")}><AddressGroupEditorPage /></RequireCapability>} />
                        <Route path="/inventory/dataflows/address-groups/:id/edit" element={<RequireCapability check={requiresCapability("UPDATE", "INVENTORY")}><AddressGroupEditorPage /></RequireCapability>} />
                        <Route path="/inventory/sync/mappings/:id/:mode" element={<SyncMappingRoute />} />
                        <Route path="/inventory/sync/mappings/new" element={<SyncMappingRoute />} />
                        <Route path="/inventory/sync/:providerId/mappings/new" element={<SyncMappingRoute />} />
                        <Route path="/connections/proxies/assignments/new" element={<RequireCapability check={requiresCapability("CREATE", "PROXY_NODE", "entry")}><ProxyAssignmentEditor /></RequireCapability>} />
                        <Route path="/connections/proxies/assignments/:id/edit" element={<RequireCapability check={requiresCapability("UPDATE", "PROXY_NODE", "entry")}><ProxyAssignmentEditor /></RequireCapability>} />
                        <Route path="/connections/proxies/new" element={<RequireCapability check={requiresCapability("CREATE", "PROXY_NODE", "entry")}><ProxyNodeEditor /></RequireCapability>} />
                        <Route path="/connections/proxies/:id/edit" element={<RequireCapability check={requiresCapability("UPDATE", "PROXY_NODE", "entry")}><ProxyNodeEditor /></RequireCapability>} />
                        <Route path="/observability/sources/new" element={<RequireCapability check={requiresCapability("CREATE", "MONITORING", "entry")}><QuerySourceEditor /></RequireCapability>} />
                        <Route path="/observability/profile-assignments/new" element={<RequireCapability check={requiresCapability("CREATE", "MONITORING", "entry")}><ProfileAssignmentEditor /></RequireCapability>} />
                        <Route path="/observability/profile-assignments/:id/edit" element={<RequireCapability check={requiresCapability("UPDATE", "MONITORING", "entry")}><ProfileAssignmentEditor /></RequireCapability>} />
                        <Route path="/observability/sources/:id/edit" element={<RequireCapability check={requiresCapability("UPDATE", "MONITORING", "entry")}><QuerySourceEditor /></RequireCapability>} />
                        <Route path="/observability/metrics/new" element={<RequireCapability check={requiresCapability("CREATE", "MONITORING", "entry")}><MetricQueryEditor /></RequireCapability>} />
                        <Route path="/observability/metrics/:id/edit" element={<RequireCapability check={requiresCapability("UPDATE", "MONITORING", "entry")}><MetricQueryEditor /></RequireCapability>} />
                        <Route path="/observability/sets/new" element={<RequireCapability check={requiresCapability("CREATE", "MONITORING", "entry")}><MetricSetEditor /></RequireCapability>} />
                        <Route path="/observability/sets/:id/edit" element={<RequireCapability check={requiresCapability("UPDATE", "MONITORING", "entry")}><MetricSetEditor /></RequireCapability>} />
                        <Route path="/observability/alert-sources/new" element={<RequireCapability check={requiresCapability("CREATE", "MONITORING", "entry")}><AlertSourceEditor /></RequireCapability>} />
                        <Route path="/observability/alert-sources/:id/edit" element={<RequireCapability check={requiresCapability("UPDATE", "MONITORING", "entry")}><AlertSourceEditor /></RequireCapability>} />
                        <Route path="/observability/external-targets/new" element={<RequireCapability check={requiresCapability("CREATE", "MONITORING", "entry")}><ExternalTargetEditor /></RequireCapability>} />
                        <Route path="/observability/external-targets/:id/edit" element={<RequireCapability check={requiresCapability("UPDATE", "MONITORING", "entry")}><ExternalTargetEditor /></RequireCapability>} />
                        <Route path={EXECUTION_ENVIRONMENT_EDITOR_NEW_PATH} element={<RequireCapability check={requiresCapability("CREATE", "PLAYBOOK_EXECUTION_ENVIRONMENT")}><ExecutionEnvironmentEditorPage /></RequireCapability>} />
                        <Route path={PROJECT_EDITOR_NEW_PATH} element={<RequireCapability check={requiresCapability("CREATE", "PLAYBOOK_PROJECT")}><ProjectEditorPage /></RequireCapability>} />
                        <Route path={JOB_TEMPLATE_EDITOR_NEW_PATH} element={<RequireCapability check={requiresCapability("CREATE", "PLAYBOOK_JOB_TEMPLATE")}><JobTemplateEditorPage /></RequireCapability>} />
                        <Route path={JOB_TEMPLATE_EDITOR_EDIT_PATH} element={<RequireCapability check={requiresCapability("UPDATE", "PLAYBOOK_JOB_TEMPLATE")}><JobTemplateEditorPage /></RequireCapability>} />
                        <Route path={USER_CREDENTIAL_NEW_ROUTE} element={<UserCredentialEditor />} />
                        <Route path={`${ACCOUNT_SETTINGS_ROUTE}/credentials/:id/edit`} element={<UserCredentialEditor />} />
                        <Route path={USER_TOKEN_NEW_ROUTE} element={<UserTokenEditor />} />
                        <Route path="/connections/devices/:targetId" element={<RequireCapability check={(p) => p.can("READ", "CONNECTION_TARGET")}><DeviceDashboardPage /></RequireCapability>} />
                        <Route path="/mcp" element={<McpAdminPage />} />
                        <Route path="/audit-logs" element={<RequireCapability check={surfaceAccess.audit}><AuditLog /></RequireCapability>} />
                        <Route path="/administration/license" element={<RequireCapability check={surfaceAccess.license}><LicensePage /></RequireCapability>} />
                        <Route path="/administration/webhooks" element={<RequireCapability check={surfaceAccess.webhooks}><WebhooksPage /></RequireCapability>} />
                        <Route path="/administration/branding" element={<RequireCapability check={surfaceAccess.branding}><AppearancePage /></RequireCapability>} />
                        <Route path={INSTANCE_SETTINGS_ROUTE} element={<RequireCapability check={surfaceAccess.instanceSettings}><AdminSettingsPage /></RequireCapability>} />
                        <Route path="/administration/backup" element={<RequireCapability check={surfaceAccess.backup}><BackupPage /></RequireCapability>} />
                      </Route>
                    </Route>

                    <Route path="*" element={<NotFound />} />
                  </Routes>
                </Suspense>
              </ErrorBoundary>
  </>
);

const router = createBrowserRouter([{ path: "*", element: <AppRoutes /> }], { basename: ROUTER_BASENAME });

function SettingsSync() {
  useSettingsSync();
  return null;
}

const App = () => (
  <QueryClientProvider client={queryClient}>
    <SettingsSync />
    <ThemeProvider>
      <BrandingProvider>
        <TooltipProvider>
          <Toaster />
          <Sonner />
          <DesktopShellFrame>
            <RouterProvider router={router} />
          </DesktopShellFrame>
        </TooltipProvider>
      </BrandingProvider>
    </ThemeProvider>
  </QueryClientProvider>
);

export default App;

import type { ElementType } from "react";
import {
  Monitor, Server, Shield, Settings, User, Plug, Sliders, Activity, Radio,
  RefreshCw, Layers, Database, FileText, Archive, Users, FileCheck, Lock,
  ScrollText, CreditCard, Webhook, Palette, Network, ClipboardList,
  Tags, KeyRound,
} from "lucide-react";
import { PLAYBOOK_TAB_ROUTES } from "@/features/playbooks/playbookNavigation";
import type { PermissionsValue } from "@/shared/auth/permissionsContext";
import {
  ACCOUNT_SETTINGS_ROUTE,
  INSTANCE_SETTINGS_ROUTE,
  type SettingsSurface,
} from "@/shared/settings/navigation";
import { surfaceAccess } from "./access";

type NavGate = (permissions: PermissionsValue) => boolean;
export interface NavItem {
  labelKey: string;
  labelDefault?: string;
  path: string;
  icon: ElementType;
  gate?: NavGate;
  resolvePath?: (permissions: PermissionsValue) => string;
  /** Additional keyword group for the search index; the sidebar renders no subheaders. */
  subheaderKey?: string;
  hidden?: boolean;
  /** Informational destinations do not replace a user's working landing page. */
  landing?: boolean;
  /** Several route families can share one sidebar destination. */
  ownedPaths?: readonly string[];
  /** Typed identity of the settings catalog this destination opens. */
  settingsSurface?: SettingsSurface;
}
export interface NavSection {
  labelKey: string;
  icon: ElementType;
  basePath: string;
  items: NavItem[];
}

// Setup pill order determines the first readable landing. Every entry takes its
// gate from the shared surface contract, so the pill and the routed page cannot
// disagree about who may open a Playbooks workspace.
const SETUP_SURFACES = [
  { gate: surfaceAccess.playbookProjects, path: PLAYBOOK_TAB_ROUTES.projects },
  { gate: surfaceAccess.playbookJobTemplates, path: PLAYBOOK_TAB_ROUTES["job-templates"] },
  { gate: surfaceAccess.playbookExecutionEnvironments, path: PLAYBOOK_TAB_ROUTES["execution-environments"] },
  { gate: surfaceAccess.playbookRuns, path: PLAYBOOK_TAB_ROUTES.runs },
  { gate: surfaceAccess.playbookTargetSets, path: PLAYBOOK_TAB_ROUTES["target-sets"] },
  { gate: surfaceAccess.playbookAssignments, path: PLAYBOOK_TAB_ROUTES.assignments },
  { gate: surfaceAccess.playbookSchedules, path: PLAYBOOK_TAB_ROUTES.schedules },
  { gate: surfaceAccess.playbookServicePrincipals, path: PLAYBOOK_TAB_ROUTES["service-principals"] },
] as const;

export const navigationSections: NavSection[] = [
  { labelKey: "nav.connections", icon: Monitor, basePath: "/connections", items: [
    { labelKey: "navItems.workspace", path: "/connections", icon: Plug, gate: surfaceAccess.connections },
    { labelKey: "navItems.connectionConfig", path: "/connections/config", icon: Sliders, gate: surfaceAccess.connectionConfig },
    { labelKey: "navItems.active", path: "/connections/active", icon: Activity, gate: surfaceAccess.activeConnections },
  ] },
  { labelKey: "nav.inventory", icon: Server, basePath: "/inventory", items: [
    { labelKey: "navItems.resources", path: "/inventory/resources", icon: Database, gate: surfaceAccess.inventory },
    { labelKey: "dataflows.title", path: "/inventory/dataflows", icon: Network, gate: surfaceAccess.inventory },
    { labelKey: "navItems.templates", path: "/inventory/templates", icon: FileText, gate: surfaceAccess.inventory },
    { labelKey: "navItems.customFields", path: "/inventory/custom-fields", icon: Tags, gate: surfaceAccess.inventory },
  ] },
  // Canonical automation hierarchy: the section owns exactly two destinations.
  // The Playbooks workspace owns projects, jobs, runs, schedules and the
  // settings surfaces (execution environments, target sets, assignments,
  // service principals); Secrets stays a separate destination. Never point a
  // second item at a destination another item already owns.
  { labelKey: "nav.automation", icon: ClipboardList, basePath: "/automation", items: [
    { labelKey: "navItems.automationSecrets", path: "/automation/secrets", icon: KeyRound, gate: surfaceAccess.automationSecrets },
    { labelKey: "navItems.playbooks", path: PLAYBOOK_TAB_ROUTES.projects, icon: Layers,
      gate: p => SETUP_SURFACES.some(({ gate }) => gate(p)),
      // Called only after the same gate passes.
      resolvePath: p => SETUP_SURFACES.find(({ gate }) => gate(p))!.path,
      ownedPaths: ["/playbooks"] },
  ] },
  { labelKey: "nav.monitoring", icon: Activity, basePath: "/observability", items: [
    { labelKey: "navItems.observability", path: "/observability", icon: Activity, gate: surfaceAccess.monitoring },
  ] },
  { labelKey: "nav.integrations", icon: Webhook, basePath: "/integrations", items: [
    { labelKey: "navItems.sync", path: "/inventory/sync", icon: RefreshCw, gate: surfaceAccess.inventory },
    { labelKey: "navItems.webhooks", path: "/administration/webhooks", icon: Webhook, gate: surfaceAccess.webhooks },
    { labelKey: "navItems.mcp", path: "/mcp", icon: Network, landing: false },
    { labelKey: "apiDocs.title", path: "/api-docs", icon: FileText, hidden: true },
  ] },
  { labelKey: "nav.accessControl", icon: Shield, basePath: "/access-control", items: [
    { labelKey: "navItems.accessRules", path: "/access-control?tab=access", icon: FileCheck, gate: surfaceAccess.accessRules },
    { labelKey: "navItems.directory", path: "/access-control?tab=directory", icon: Users, gate: surfaceAccess.directory },
    { labelKey: "navItems.auditLog", path: "/audit-logs", icon: ScrollText, gate: surfaceAccess.audit },
  ] },
  { labelKey: "nav.administration", icon: Settings, basePath: "/administration", items: [
    { labelKey: "navItems.instanceSettings", path: INSTANCE_SETTINGS_ROUTE, icon: Settings, gate: surfaceAccess.instanceSettings, settingsSurface: "instance" },
    { labelKey: "navItems.sso", path: "/access-control?tab=sso", icon: Lock, gate: surfaceAccess.sso },
    { labelKey: "navItems.branding", path: "/administration/branding", icon: Palette, gate: surfaceAccess.branding },
    { labelKey: "navItems.proxyNodes", path: "/connections/proxies", icon: Radio, gate: surfaceAccess.proxyNodes },
    { labelKey: "navItems.backup", path: "/administration/backup", icon: Archive, gate: surfaceAccess.backup },
    { labelKey: "navItems.license", path: "/administration/license", icon: CreditCard, gate: surfaceAccess.license },
  ] },
  { labelKey: "nav.account", icon: User, basePath: "/user", items: [
    { labelKey: "navItems.settings", path: ACCOUNT_SETTINGS_ROUTE, icon: User, settingsSurface: "account" },
  ] },
];

export function visibleNavigation(permissions: PermissionsValue): NavSection[] {
  return navigationSections.map(section => ({
    ...section,
    items: section.items.filter(item => !item.hidden && (!item.gate || item.gate(permissions)))
      .map(item => item.resolvePath ? { ...item, path: item.resolvePath(permissions) } : item),
  })).filter(section => section.items.length > 0);
}

export function firstLandingPath(permissions: PermissionsValue): string {
  return visibleNavigation(permissions)
    .flatMap(section => section.items)
    .find(item => item.landing !== false)?.path ?? ACCOUNT_SETTINGS_ROUTE;
}

function ownsPath(path: string, pathname: string): boolean {
  return pathname === path || pathname.startsWith(`${path}/`);
}

/** Resolve ownership before visibility, so a denied proxy never lights Connections. */
export function resolveNavigation(pathname: string, search = "") {
  const query = new URLSearchParams(search);
  const candidates = navigationSections.flatMap(section => section.items.flatMap(item =>
    (item.ownedPaths ?? [item.path]).flatMap(destination => {
      const [path, params] = destination.split("?");
      if (!ownsPath(path!, pathname)) return [];
      if (params && !Array.from(new URLSearchParams(params)).every(([key, value]) => query.get(key) === value)) return [];
      return [{ section, item, specificity: destination.length }];
    }),
  ));
  const owner = candidates.sort((a, b) => b.specificity - a.specificity)[0];
  if (owner) return { section: owner.section, item: owner.item };
  return { section: navigationSections.find(section => ownsPath(section.basePath, pathname)), item: undefined };
}

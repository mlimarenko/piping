import { requiresAnyCapability, requiresCapability } from "@/shared/auth/permissionsContext";

/** Entry requirements shared by sidebar destinations and their routed pages.
 * Object-filtered workspaces use availability; global catalogs use server entry
 * decisions. Neither is authority over an individual object or mutation.
 */
export const surfaceAccess = {
  connections: requiresCapability("READ", "CONNECTION_TARGET"),
  connectionConfig: requiresCapability("READ", "CONFIG_CONTEXT"),
  activeConnections: requiresCapability("READ", "CONNECTION_SESSION"),
  inventory: requiresCapability("READ", "INVENTORY"),
  automationSecrets: requiresCapability("READ", "SECRET_VARIABLE"),
  // Playbooks workspaces. The sidebar resolves the first readable one, so each
  // setup surface keeps its own gate instead of one aggregate predicate.
  playbookProjects: requiresCapability("READ", "PLAYBOOK_PROJECT", "entry"),
  playbookJobTemplates: requiresCapability("READ", "PLAYBOOK_JOB_TEMPLATE", "entry"),
  playbookExecutionEnvironments: requiresCapability("READ", "PLAYBOOK_EXECUTION_ENVIRONMENT", "entry"),
  playbookRuns: requiresCapability("READ", "PLAYBOOK_RUN_GROUP", "entry"),
  playbookTargetSets: requiresCapability("READ", "PLAYBOOK_TARGET_SET", "entry"),
  playbookAssignments: requiresCapability("READ", "PLAYBOOK_ASSIGNMENT", "entry"),
  playbookSchedules: requiresCapability("READ", "PLAYBOOK_SCHEDULE", "entry"),
  playbookServicePrincipals: requiresCapability("READ", "SERVICE_PRINCIPAL", "entry"),
  monitoring: requiresCapability("READ", "MONITORING", "entry"),
  accessRules: requiresCapability("READ", "POLICY", "entry"),
  directory: requiresAnyCapability([
    { action: "READ", resourceType: "USER" },
    { action: "READ", resourceType: "GROUP" },
    { action: "READ", resourceType: "ROLE" },
  ], "entry"),
  accessWorkspace: requiresAnyCapability([
    { action: "READ", resourceType: "POLICY" },
    { action: "READ", resourceType: "USER" },
    { action: "READ", resourceType: "GROUP" },
    { action: "READ", resourceType: "ROLE" },
    { action: "READ", resourceType: "KEYCLOAK" },
  ], "entry"),
  sso: requiresCapability("READ", "KEYCLOAK", "entry"),
  audit: requiresCapability("VIEW_AUDIT", "AUDIT_EVENT", "entry"),
  webhooks: requiresCapability("READ", "WEBHOOK", "entry"),
  proxyNodes: requiresCapability("READ", "PROXY_NODE", "entry"),
  instanceSettings: requiresCapability("READ", "SETTINGS", "entry"),
  backup: requiresAnyCapability([
    { action: "READ", resourceType: "BACKUP" },
    { action: "UPDATE", resourceType: "BACKUP" },
  ], "entry"),
  license: requiresCapability("READ", "LICENSE", "entry"),
  branding: requiresAnyCapability([
    { action: "READ", resourceType: "BRANDING" },
    { action: "UPDATE", resourceType: "BRANDING" },
  ], "entry"),
};

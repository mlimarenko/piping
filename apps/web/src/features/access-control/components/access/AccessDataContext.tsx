import React, { createContext, useCallback, useContext, useMemo } from "react";
import { useTranslation } from "react-i18next";
import { useQueries, useQuery, useQueryClient } from "@tanstack/react-query";
import { useApiMutation } from "@/shared/api/hooks";
import { notify } from "@/shared/lib/notifications";
import {
  createGrant,
  createGroup,
  createPolicy,
  createRole,
  createUser,
  changeUserPassword,
  deleteGrant,
  deleteGroup,
  deletePolicy,
  deleteRole,
  deleteUser,
  disablePolicy,
  enablePolicy,
  getAccessVocabulary,
  listAllGroups,
  listAllRoles,
  listAllUsers,
  listGrants,
  listPolicies,
  USERS_QUERY_KEY,
  updateGroup,
  updatePolicy,
  updateRole,
  updateUser,
} from "@/features/access-control/api";
import { listResources } from "@/features/inventory/api";
import { ApiError } from "@/shared/api/client";
import { usePermissions } from "@/shared/auth/permissionsContext";
import type {
  CreateUserRequest,
  Grant,
  Group,
  Policy,
  Role,
  SubjectRule,
  UserRow,
} from "@/shared/api/types";

export type { ActionRule, ScopeRule } from "@/shared/api/types";

export type {
  Grant,
  Group,
  Policy,
  Role,
  SubjectRule,
  UserRow,
};

/* Catalog metadata used by policy editors. These are domain-level constants,
   not user data, so they stay in the frontend. */
export const actionCatalog = [
  {
    group: "Connections",
    actions: [
      "READ",
      "CONNECT",
      "OBSERVE",
      "EXECUTE",
      "UPDATE",
      "SECRET",
      "CCTV_VIEW",
      "CCTV_RECORDINGS",
      "CCTV_EXPORT",
      "DEVICE_USERS",
      "CCTV_SETTINGS",
      "CCTV_PTZ",
    ],
  },
  {
    group: "Inventory",
    actions: ["READ", "CREATE", "UPDATE", "DELETE", "EXECUTE"],
  },
  {
    group: "Admin",
    actions: ["READ", "CREATE", "UPDATE", "DELETE", "MANAGE_ROLES", "MANAGE_POLICIES", "VIEW_AUDIT"],
  },
  {
    group: "Assistant",
    actions: ["READ", "EXECUTE", "UPDATE", "VIEW_AUDIT"],
  },
  {
    group: "Playbooks",
    actions: ["READ", "CREATE", "UPDATE", "DELETE", "EXECUTE"],
  },
  {
    // SECRET_VARIABLE vocabulary: EXECUTE = "use in automation" (the C3 gate),
    // SECRET = "set/reveal the value", distinct from READ/UPDATE/DELETE of the
    // secret record itself.
    group: "Secrets",
    actions: ["READ", "EXECUTE", "SECRET", "UPDATE", "DELETE"],
  },
  { group: "Audit", actions: ["READ", "VIEW_AUDIT"] },
];

/* The full action list in canonical (SCREAMING_SNAKE) order. This is the
   fallback / static default used before the {@link useAccessVocabulary}
   query resolves, and the value the AccessCheck dropdown reads through the
   context. It is a superset of `actionCatalog` (which omits the reserved
   `WRITE` action from the human policy-builder groups on purpose). */
export const allActions = [
  "CREATE",
  "READ",
  "UPDATE",
  "DELETE",
  "CONNECT",
  "OBSERVE",
  "EXECUTE",
  "CCTV_VIEW",
  "CCTV_RECORDINGS",
  "CCTV_EXPORT",
  "DEVICE_USERS",
  "CCTV_SETTINGS",
  "CCTV_PTZ",
  "MANAGE_ROLES",
  "MANAGE_POLICIES",
  "VIEW_AUDIT",
  "SECRET",
];

/* Every supported resource type (lowercased wire form, in the vocabulary
   endpoint's canonical order). This is the fallback the policy editor and
   AccessCheck render until {@link useAccessVocabulary} resolves — keeping the
   list complete means nothing renders empty and the order never flickers when
   the live vocabulary confirms it. The live list is derived per-request in
   {@link AccessDataProvider}; consumers read it from `useAccessData()`. */
export const resourceTypes = [
  "connection_target",
  "connection_session",
  "connection_filter_preset",
  "user",
  "group",
  "role",
  "policy",
  "inventory",
  "config_context",
  "secret_variable",
  "audit_event",
  "keycloak",
  "webhook",
  "assistant",
  "assistant_conversation",
  "playbook",
  "playbook_version",
  "playbook_assignment",
  "playbook_target_set",
  "playbook_run_group",
  "playbook_run",
  "playbook_schedule",
  "playbook_artifact",
  "service_principal",
  "playbook_execution_environment",
  "playbook_project",
  "playbook_job_template",
  "license",
  "settings",
  "branding",
  "proxy_node",
  "monitoring",
  "backup",
  "cctv",
];

/**
 * The permission vocabulary (actions + resource types) from the single
 * source-of-truth registry. Static-ish config, so it is cached for 5 minutes.
 * The policy editor and AccessCheck derive their catalogs from it (with the
 * module-level fallbacks above until it resolves).
 */
export const useAccessVocabulary = () =>
  useQuery({
    queryKey: ["access", "vocabulary"],
    queryFn: () => getAccessVocabulary(),
    staleTime: 5 * 60 * 1000,
  });

/**
 * One Inventory row type as the server advertises its policy facts.
 *
 * `typedActions` is the authoritative per-action gate: a type that adopted typed
 * scoping for reads only lists `READ`, and the write path rejects any other
 * action combined with its `object_type` discriminator. `constraintAttributeKeys`
 * is the projection the type actually supplies (always including `object_type`
 * for a typed type), so it also bounds per-type attribute authoring.
 *
 * Derived verbatim from the vocabulary's `inventory_types`; the frontend keeps
 * no per-model capability table of its own.
 */
export interface InventoryTypeCapability {
  /** Canonical `app_label.model` token used as `attributes.object_type`. */
  objectType: string;
  /** Coarse actions the type's public routes expose. */
  actions: string[];
  /** Actions whose enforcement site supplies the row attributes. */
  typedActions: string[];
  /** Whether typed authoring is advertised at all (a read-only type is still
   *  `true` here — its `typedActions` carries only `READ`). */
  typedScoping: boolean;
  /** Attribute keys the typed projection supplies, including `object_type`. */
  constraintAttributeKeys: string[];
}

const uid = () => Math.random().toString(36).slice(2, 8);

/** The access-directory collections the provider loads and gates. */
export type AccessCollectionKey = "users" | "groups" | "roles" | "policies" | "grants";

/**
 * Query state for one access-directory collection.
 *
 * `permitted` is the caller's server-owned entry decision; a collection that was
 * never permitted is never fetched. `isDenied` is a real HTTP 403 from the
 * enabled query — the server refusing a read the UI believed it had — and is
 * kept apart from other failures so a denial renders the access-denied panel
 * while a transient failure renders a retryable load error.
 */
export interface AccessCollectionState {
  permitted: boolean;
  isPending: boolean;
  isError: boolean;
  /** True when the failure is an authorization denial (HTTP 403). */
  isDenied: boolean;
  error?: unknown;
  /** Re-run this collection's fetch. A no-op for a collection that may not be read. */
  refetch: () => void;
}

/** An authorization denial, as opposed to a transient or server failure. */
const isDenial = (error: unknown): boolean =>
  error instanceof ApiError && error.status === 403;

interface AccessDataContextType {
  users: UserRow[];
  groups: Group[];
  roles: Role[];
  policies: Policy[];
  grants: Grant[];
  /** Per-collection loading/denial/error state, consumed by
   *  `AccessCollectionBoundary` so a section renders its own state instead of a
   *  false empty table. */
  collections: Record<AccessCollectionKey, AccessCollectionState>;
  availableSites: string[];
  availableTenants: string[];
  /** Every supported resource type (lowercased), vocabulary-driven with a
   *  static fallback. Consumed by the policy editor + AccessCheck. */
  resourceTypes: string[];
  /** Every action (SCREAMING_SNAKE), vocabulary-driven with a static fallback. */
  allActions: string[];
  /** Per resource type (lowercased), the object-attribute keys a policy
   *  constraint may scope on. Empty array = not attribute-scopable. Empty map
   *  until the vocabulary resolves. Consumed by the policy constraint builder.
   *  Inventory is governed per object type instead — see `inventoryTypes`; the
   *  coarse `inventory` entry here is the resource-type union and is never
   *  offered for authoring. */
  constraintAttributeKeys: Record<string, string[]>;
  /** Inventory row types and the typed authoring each accepts, verbatim from
   *  the vocabulary. Empty until it resolves *and* empty when the server
   *  advertises none: the editor then offers no typed Inventory authoring
   *  rather than inventing capabilities. */
  inventoryTypes: InventoryTypeCapability[];
  /** True while any *permitted* collection is still loading. A collection the
   *  caller may not read is never fetched and never keeps the workspace
   *  waiting. */
  isPending: boolean;

  // Users
  createUser: (body: CreateUserRequest) => Promise<void>;
  updateUser: (id: string, body: Omit<UserRow, "id">) => Promise<void>;
  changeUserPassword: (id: string, newPassword: string) => Promise<void>;
  deleteUser: (id: string) => Promise<void>;

  // Groups
  createGroup: (body: Omit<Group, "id">) => Promise<void>;
  updateGroup: (id: string, body: Omit<Group, "id">) => Promise<void>;
  deleteGroup: (id: string) => Promise<void>;

  // Roles
  createRole: (body: Omit<Role, "id" | "policyCount">) => Promise<void>;
  updateRole: (id: string, body: Omit<Role, "id" | "policyCount">) => Promise<void>;
  deleteRole: (id: string) => Promise<void>;

  // Policies
  createPolicy: (body: Omit<Policy, "id">) => Promise<void>;
  updatePolicy: (id: string, body: Omit<Policy, "id">) => Promise<void>;
  deletePolicy: (id: string) => Promise<void>;
  enablePolicy: (id: string) => Promise<void>;
  disablePolicy: (id: string) => Promise<void>;

  // Grants
  createGrant: (body: Omit<Grant, "id">) => Promise<void>;
  deleteGrant: (id: string) => Promise<void>;

  uid: () => string;
}

const AccessDataContext = createContext<AccessDataContextType | null>(null);

export const useAccessData = () => {
  const ctx = useContext(AccessDataContext);
  if (!ctx) throw new Error("useAccessData must be used within AccessDataProvider");
  return ctx;
};

/**
 * Resolvers that turn raw role/subject ids (or names) into `{ id, name }` pairs
 * for `<EntityRef>`. Grants can carry either a UUID id or an already-human name
 * depending on how they were created, so each resolver looks up by id first,
 * then by name, and leaves `name` undefined when nothing matches (EntityRef then
 * renders a graceful short-id instead of a raw UUID).
 */
export const useAccessLabels = () => {
  const { roles, users, groups } = useAccessData();
  return useMemo(() => {
    // These lookups are keyed by *either* a bare id or a display name (callers
    // pass a free `string` that may be either), so the key type is widened to
    // `string` — a branded id `Uuid` is still a valid `string` key.
    const roleById = new Map<string, (typeof roles)[number]>(roles.map((r) => [r.id, r]));
    const roleByName = new Map(roles.map((r) => [r.name, r] as const));
    const userById = new Map<string, (typeof users)[number]>(users.map((u) => [u.id, u]));
    const userByName = new Map(users.map((u) => [u.username, u] as const));
    const groupById = new Map<string, (typeof groups)[number]>(groups.map((g) => [g.id, g]));
    const groupByName = new Map(groups.map((g) => [g.name, g] as const));
    const role = (value: string): { id: string; name?: string } => {
      const r = roleById.get(value) ?? roleByName.get(value);
      return { id: value, name: r?.name };
    };
    const subject = (
      value: string,
      type: "user" | "group",
    ): { id: string; name?: string } => {
      if (type === "user") {
        const u = userById.get(value) ?? userByName.get(value);
        return { id: value, name: u?.username };
      }
      const g = groupById.get(value) ?? groupByName.get(value);
      return { id: value, name: g?.name };
    };
    return {
      role,
      subject,
      /**
       * Kind-aware resolver for a canonical policy subject. `rule.id` is the bare
       * entity id (uuid, or the external name for `oidc_group`); resolves to the
       * display name from the loaded caches, leaving `name` undefined (EntityRef
       * then renders a short id) when nothing matches. `oidc_group` has no local
       * entity, so its external name is surfaced directly.
       */
      policySubject: (rule: SubjectRule): { id: string; name?: string } => {
        switch (rule.kind) {
          case "role":
            return role(rule.id);
          case "user":
            return subject(rule.id, "user");
          case "group":
            return subject(rule.id, "group");
          case "service_principal":
            return { id: rule.id };
          case "oidc_group":
            return { id: rule.id, name: rule.label ?? rule.id };
        }
      },
    };
  }, [roles, users, groups]);
};

export const AccessDataProvider = ({ children }: { children: React.ReactNode }) => {
  const { t } = useTranslation();
  const { can } = usePermissions();
  const qc = useQueryClient();

  const handleError = useCallback(
    (action: string, err: unknown) => {
      const message =
        err instanceof Error ? err.message : t("accessControl.data.actionFailed", { action });
      notify("error", message);
    },
    [t],
  );

  // Access-directory collections are unfiltered: users, groups, roles, policies
  // and role assignments each have their own non-filtered read guard, so the
  // server-owned entry decision says whether the caller may load the list at
  // all. Inventory Sites/Tenants are filtered server-side (the backend selects
  // the visible rows), so any-object availability is the correct gate there.
  const canReadUsers = can("READ", "USER", "entry");
  const canReadGroups = can("READ", "GROUP", "entry");
  const canReadRoles = can("READ", "ROLE", "entry");
  const canReadPolicies = can("READ", "POLICY", "entry");
  // A grant is a role assignment, guarded by the same READ ROLE decision.
  const canReadGrants = canReadRoles;
  const canReadInventory = can("READ", "INVENTORY");

  const enabledCollections = [
    canReadUsers,
    canReadGroups,
    canReadRoles,
    canReadPolicies,
    canReadGrants,
    canReadInventory,
    canReadInventory,
  ];

  const queries = useQueries({
    queries: [
      { queryKey: USERS_QUERY_KEY, queryFn: () => listAllUsers(), enabled: canReadUsers },
      { queryKey: ["access", "groups"], queryFn: () => listAllGroups(), enabled: canReadGroups },
      { queryKey: ["access", "roles"], queryFn: () => listAllRoles(), enabled: canReadRoles },
      { queryKey: ["access", "policies"], queryFn: () => listPolicies(), enabled: canReadPolicies },
      { queryKey: ["access", "grants"], queryFn: () => listGrants(), enabled: canReadGrants },
      {
        queryKey: ["inventory", "resources", "Sites"],
        queryFn: () => listResources("Sites"),
        enabled: canReadInventory,
      },
      {
        queryKey: ["inventory", "resources", "Tenants"],
        queryFn: () => listResources("Tenants"),
        enabled: canReadInventory,
      },
    ],
  });

  const [usersQ, groupsQ, rolesQ, policiesQ, grantsQ, sitesQ, tenantsQ] = queries;

  const collectionState = (
    permitted: boolean,
    query: (typeof queries)[number] | undefined,
  ): AccessCollectionState => ({
    permitted,
    isPending: permitted && Boolean(query?.isPending),
    isError: permitted && Boolean(query?.isError),
    isDenied: permitted && isDenial(query?.error),
    error: permitted ? query?.error ?? undefined : undefined,
    refetch: () => {
      void query?.refetch();
    },
  });
  const usersData = usersQ?.data;
  const groupsData = groupsQ?.data;
  const rolesData = rolesQ?.data;
  const policiesData = policiesQ?.data;
  const grantsData = grantsQ?.data;
  const sitesData = sitesQ?.data;
  const tenantsData = tenantsQ?.data;
  // listAll* return the fully-paged arrays directly (not a Paginated envelope),
  // so the label + subject-picker caches resolve every entity, not just page 1.
  //
  // Displayed data follows the same decision as the fetch, not just the query
  // result: disabling a query leaves its cached rows in place, and a caller who
  // lost the role must not keep seeing stale names in labels or pickers. A 403
  // from the still-permitted query is the authoritative receipt for the same
  // situation under stale session metadata, so that cache is masked too —
  // without touching collections the caller may still read.
  const users = useMemo<UserRow[]>(
    () => (canReadUsers && !isDenial(usersQ?.error) ? usersData ?? [] : []),
    [canReadUsers, usersQ?.error, usersData],
  );
  const groups = useMemo<Group[]>(
    () => (canReadGroups && !isDenial(groupsQ?.error) ? groupsData ?? [] : []),
    [canReadGroups, groupsQ?.error, groupsData],
  );
  const roles = useMemo<Role[]>(
    () => (canReadRoles && !isDenial(rolesQ?.error) ? rolesData ?? [] : []),
    [canReadRoles, rolesQ?.error, rolesData],
  );
  const policies = useMemo<Policy[]>(
    () => (canReadPolicies && !isDenial(policiesQ?.error) ? policiesData?.items ?? [] : []),
    [canReadPolicies, policiesQ?.error, policiesData],
  );
  const grants = useMemo<Grant[]>(
    () => (canReadGrants && !isDenial(grantsQ?.error) ? grantsData?.items ?? [] : []),
    [canReadGrants, grantsQ?.error, grantsData],
  );
  // Reference lists behind policy authoring have no table and no boundary; a
  // denial there must not offer stale site/tenant names either.
  const sitesLive = useMemo<{ name: string }[]>(
    () => (canReadInventory && !isDenial(sitesQ?.error) ? sitesData?.items ?? [] : []),
    [canReadInventory, sitesQ?.error, sitesData],
  );
  const tenantsLive = useMemo<{ name: string }[]>(
    () => (canReadInventory && !isDenial(tenantsQ?.error) ? tenantsData?.items ?? [] : []),
    [canReadInventory, tenantsQ?.error, tenantsData],
  );
  const availableSitesLive = sitesLive.map((s) => s.name).filter(Boolean);
  const availableTenantsLive = tenantsLive.map((t) => t.name).filter(Boolean);
  // A query that is disabled reports `isPending` for as long as it stays idle,
  // so only the permitted collections may hold the workspace in a loading
  // state.
  const isPending = queries.some((q, index) => Boolean(enabledCollections[index]) && q.isPending);

  const collections = {
    users: collectionState(canReadUsers, usersQ),
    groups: collectionState(canReadGroups, groupsQ),
    roles: collectionState(canReadRoles, rolesQ),
    policies: collectionState(canReadPolicies, policiesQ),
    grants: collectionState(canReadGrants, grantsQ),
  } satisfies Record<AccessCollectionKey, AccessCollectionState>;

  // Permission vocabulary → the resource-type + action catalogs the policy
  // editor and AccessCheck render. Resource types are lowercased to match the
  // existing `accessControl.policies.resourceTypes.*` i18n keys; actions stay
  // SCREAMING_SNAKE. Fall back to the static lists when the derived list is
  // empty *or* absent (a partial/failed/empty response must never render an
  // empty picker) — mirrors the defensive envelope handling in `api.ts`.
  const vocabularyQuery = useAccessVocabulary();
  const vocabulary = vocabularyQuery.data;
  const resourceTypesLive = useMemo(() => {
    const derived = (vocabulary?.resources ?? [])
      .map((r) => r.resource_type.toLowerCase())
      .filter(Boolean);
    return derived.length > 0 ? derived : resourceTypes;
  }, [vocabulary]);
  const allActionsLive = useMemo(() => {
    const derived = (vocabulary?.actions ?? []).filter(Boolean);
    return derived.length > 0 ? derived : allActions;
  }, [vocabulary]);
  // Attribute-scoping keys per resource type, keyed by the lowercased type to
  // match the scope values the policy editor stores. Only resources the backend
  // marks scopable carry keys; everything else maps to `[]`. Empty until the
  // vocabulary resolves (the constraint builder then hides its picker).
  const constraintAttributeKeysLive = useMemo<Record<string, string[]>>(() => {
    const map: Record<string, string[]> = {};
    for (const r of vocabulary?.resources ?? []) {
      map[r.resource_type.toLowerCase()] = r.constraint_attribute_keys ?? [];
    }
    return map;
  }, [vocabulary]);
  // Inventory row types and the typed authoring each currently enforces. No
  // static fallback and no per-model table: a loading, failed or coarse-only
  // response yields an empty list, so the editor cannot claim a capability the
  // server did not advertise. The coarse Inventory resource type keeps working
  // independently of this list.
  const inventoryTypesLive = useMemo<InventoryTypeCapability[]>(
    () =>
      (vocabulary?.inventory_types ?? [])
        .filter((entry) => Boolean(entry?.object_type))
        .map((entry) => ({
          objectType: entry.object_type,
          actions: entry.actions ?? [],
          typedActions: entry.typed_scoping_actions ?? [],
          typedScoping: Boolean(entry.typed_scoping),
          constraintAttributeKeys: entry.constraint_attribute_keys ?? [],
        })),
    [vocabulary],
  );

  const invalidate = useCallback(
    (key: "users" | "groups" | "roles" | "policies" | "grants") =>
      // Anchor the users invalidation on the shared base key so it prefix-covers
      // every user variant (base list, paginated table, enrichment "all" lookup).
      qc.invalidateQueries({
        queryKey: key === "users" ? USERS_QUERY_KEY : ["access", key],
      }),
    [qc],
  );

  /**
   * Collapse the near-identical CRUD mutation blocks (the plan's
   * `defineCrudMutation`): invalidate the owning collection on success, toast the
   * success message, and route errors to the shared `handleError`. `key` null
   * skips invalidation (a password change mutates no list); `notifyKey` null
   * stays silent (policy enable/disable flip no toast).
   */
  const useCrudMutation = <TVars,>(
    key: "users" | "groups" | "roles" | "policies" | "grants" | null,
    mutationFn: (vars: TVars) => Promise<unknown>,
    notifyKey: string | null,
    actionKey: string,
  ) =>
    useApiMutation({
      mutationFn,
      onSuccess: async () => {
        if (key) await invalidate(key);
        if (notifyKey) notify("success", t(`accessControl.data.${notifyKey}`));
      },
      onError: (err) => handleError(t(`accessControl.data.actions.${actionKey}`), err),
    });

  const userCreate = useCrudMutation("users", (body: CreateUserRequest) => createUser(body), "userCreated", "createUser");
  const userUpdate = useCrudMutation("users", ({ id, body }: { id: string; body: Omit<UserRow, "id"> }) => updateUser(id, body), "userUpdated", "updateUser");
  const userDelete = useCrudMutation("users", (id: string) => deleteUser(id), "userDeleted", "deleteUser");
  const userPasswordChange = useCrudMutation(null, ({ id, newPassword }: { id: string; newPassword: string }) => changeUserPassword(id, newPassword), "userPasswordChanged", "changeUserPassword");

  const groupCreate = useCrudMutation("groups", (body: Omit<Group, "id">) => createGroup(body), "groupCreated", "createGroup");
  const groupUpdate = useCrudMutation("groups", ({ id, body }: { id: string; body: Omit<Group, "id"> }) => updateGroup(id, body), "groupUpdated", "updateGroup");
  const groupDelete = useCrudMutation("groups", (id: string) => deleteGroup(id), "groupDeleted", "deleteGroup");

  const roleCreate = useCrudMutation("roles", (body: Omit<Role, "id" | "policyCount">) => createRole(body), "roleCreated", "createRole");
  const roleUpdate = useCrudMutation("roles", ({ id, body }: { id: string; body: Omit<Role, "id" | "policyCount"> }) => updateRole(id, body), "roleUpdated", "updateRole");
  const roleDelete = useCrudMutation("roles", (id: string) => deleteRole(id), "roleDeleted", "deleteRole");

  const policyCreate = useCrudMutation("policies", (body: Omit<Policy, "id">) => createPolicy(body), "policyCreated", "createPolicy");
  const policyUpdate = useCrudMutation("policies", ({ id, body }: { id: string; body: Omit<Policy, "id"> }) => updatePolicy(id, body), "policyUpdated", "updatePolicy");
  const policyDelete = useCrudMutation("policies", (id: string) => deletePolicy(id), "policyDeleted", "deletePolicy");
  const policyEnable = useCrudMutation("policies", (id: string) => enablePolicy(id), null, "enablePolicy");
  const policyDisable = useCrudMutation("policies", (id: string) => disablePolicy(id), null, "disablePolicy");

  const grantCreate = useCrudMutation("grants", (body: Omit<Grant, "id">) => createGrant(body), "grantCreated", "createGrant");
  const grantDelete = useCrudMutation("grants", (id: string) => deleteGrant(id), "grantDeleted", "deleteGrant");

  const value = useMemo<AccessDataContextType>(
    () => ({
      users,
      groups,
      roles,
      policies,
      grants,
      collections,
      availableSites: availableSitesLive,
      availableTenants: availableTenantsLive,
      resourceTypes: resourceTypesLive,
      allActions: allActionsLive,
      constraintAttributeKeys: constraintAttributeKeysLive,
      inventoryTypes: inventoryTypesLive,
      isPending,
      uid,

      createUser: async (body) => {
        await userCreate.mutateAsync(body);
      },
      updateUser: async (id, body) => {
        await userUpdate.mutateAsync({ id, body });
      },
      changeUserPassword: async (id, newPassword) => {
        await userPasswordChange.mutateAsync({ id, newPassword });
      },
      deleteUser: async (id) => {
        await userDelete.mutateAsync(id);
      },

      createGroup: async (body) => {
        await groupCreate.mutateAsync(body);
      },
      updateGroup: async (id, body) => {
        await groupUpdate.mutateAsync({ id, body });
      },
      deleteGroup: async (id) => {
        await groupDelete.mutateAsync(id);
      },

      createRole: async (body) => {
        await roleCreate.mutateAsync(body);
      },
      updateRole: async (id, body) => {
        await roleUpdate.mutateAsync({ id, body });
      },
      deleteRole: async (id) => {
        await roleDelete.mutateAsync(id);
      },

      createPolicy: async (body) => {
        await policyCreate.mutateAsync(body);
      },
      updatePolicy: async (id, body) => {
        await policyUpdate.mutateAsync({ id, body });
      },
      deletePolicy: async (id) => {
        await policyDelete.mutateAsync(id);
      },
      enablePolicy: async (id) => {
        await policyEnable.mutateAsync(id);
      },
      disablePolicy: async (id) => {
        await policyDisable.mutateAsync(id);
      },

      createGrant: async (body) => {
        await grantCreate.mutateAsync(body);
      },
      deleteGrant: async (id) => {
        await grantDelete.mutateAsync(id);
      },
    }),
    [
      users,
      groups,
      roles,
      policies,
      grants,
      collections,
      availableSitesLive,
      availableTenantsLive,
      resourceTypesLive,
      allActionsLive,
      constraintAttributeKeysLive,
      inventoryTypesLive,
      isPending,
      userCreate,
      userUpdate,
      userPasswordChange,
      userDelete,
      groupCreate,
      groupUpdate,
      groupDelete,
      roleCreate,
      roleUpdate,
      roleDelete,
      policyCreate,
      policyUpdate,
      policyDelete,
      policyEnable,
      policyDisable,
      grantCreate,
      grantDelete,
    ],
  );

  return <AccessDataContext.Provider value={value}>{children}</AccessDataContext.Provider>;
};

import { lazy, type LazyExoticComponent } from "react";

/**
 * The component bound `React.lazy` itself accepts, taken from its own signature
 * so the route components keep their prop types without restating a looser one.
 */
type LazyComponent = Parameters<typeof lazy>[0] extends () => Promise<{
  default: infer Component;
}>
  ? Component
  : never;

const failedImports = new WeakMap<object, { cause: unknown }>();

/** An import rejection can be a fetch or module evaluation failure, not necessarily a 404. */
export function loadRouteModule<M>(load: () => Promise<M>): Promise<M> {
  return load().catch((cause: unknown): never => {
    const failure = new Error("route module failed to load", { cause });
    failedImports.set(failure, { cause });
    throw failure;
  });
}

export function routeModuleFailure(value: unknown): { cause: unknown } | undefined {
  return typeof value === "object" && value !== null ? failedImports.get(value) : undefined;
}

/** A route chunk bound to {@link loadRouteModule}; same contract as `React.lazy`. */
export function lazyRoute<T extends LazyComponent>(
  load: () => Promise<{ default: T }>,
): LazyExoticComponent<T> {
  return lazy(() => loadRouteModule(load));
}

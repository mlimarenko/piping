import { QueryClient, QueryObserver } from "@tanstack/react-query";
import { expect, it } from "vitest";
import type { HostMetricSelectionsResponse } from "./api";
import {
  COVERAGE_KEY,
  HOST_METRIC_SELECTIONS_KEY,
  PROFILES_KEY,
  SERVICE_DISCOVERY_PREVIEW_KEY,
  TARGET_RULES_KEY,
  invalidateMonitoringTargetRuleCaches,
} from "./keys";

it("refreshes visible host selections and expires dependent reads after a rule write", async () => {
  const hostId = "66666666-6666-4666-8666-666666666666";
  const visibleBatch = [...HOST_METRIC_SELECTIONS_KEY, "viewer", [hostId]] as const;
  const otherBatch = [...HOST_METRIC_SELECTIONS_KEY, "viewer", ["77777777-7777-4777-8777-777777777777"]] as const;
  const dependentReads = [
    [...TARGET_RULES_KEY, "all"],
    COVERAGE_KEY,
    [...SERVICE_DISCOVERY_PREVIEW_KEY, "page", { limit: 20, offset: 0 }],
    otherBatch,
  ];
  const client = new QueryClient({ defaultOptions: { queries: { staleTime: Infinity } } });
  for (const key of [...dependentReads, PROFILES_KEY]) {
    client.setQueryData(key, []);
  }
  client.setQueryData<HostMetricSelectionsResponse>(visibleBatch, {
    hosts: [{ host_id: hostId, configured: true, metrics: [], resolved_source_types: ["prometheus"] }],
  });
  const selection = new QueryObserver(client, {
    queryKey: visibleBatch,
    queryFn: (): Promise<HostMetricSelectionsResponse> => Promise.resolve({
      hosts: [{ host_id: hostId, configured: false, metrics: [], resolved_source_types: [] }],
    }),
  });
  const unsubscribe = selection.subscribe(() => {});

  try {
    expect(selection.getCurrentResult().data?.hosts[0]?.configured).toBe(true);
    await invalidateMonitoringTargetRuleCaches(client);
    expect(selection.getCurrentResult().data?.hosts[0]?.configured).toBe(false);
    for (const key of dependentReads) {
      expect(client.getQueryState(key)?.isInvalidated).toBe(true);
    }
    expect(client.getQueryState(PROFILES_KEY)?.isInvalidated).toBe(false);
  } finally {
    unsubscribe();
    client.clear();
  }
});

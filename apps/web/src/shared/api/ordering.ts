export interface OrderingKey {
  field: string;
  direction: "asc" | "desc";
  category_value_ids?: string[];
}

/** An empty array is an explicit order override, distinct from no override. */
export function serializeOrdering(ordering: readonly OrderingKey[] | undefined): string | undefined {
  return ordering === undefined ? undefined : JSON.stringify(ordering);
}

import { useSetting } from "./hooks";
import { DEFAULT_TREE_CONFIG, normalizeTreeConfig, type TreeConfig } from "./treeConfig";

export function useTreeConfig() {
  const { value: config, setValue, resetValue, isLoading, isFetching, isConfirmed } = useSetting<TreeConfig>(
    "connections.tree.config",
    DEFAULT_TREE_CONFIG,
    { normalize: normalizeTreeConfig },
  );
  return { config, setConfig: setValue, resetConfig: resetValue, isLoading, isFetching, isConfirmed };
}

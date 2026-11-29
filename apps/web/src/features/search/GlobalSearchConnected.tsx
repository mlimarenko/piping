import { GlobalSearchDialog, type GlobalSearchDialogContract } from "./GlobalSearchDialog";
import { RECORD_TYPE_LABEL_KEYS, resolveGlobalSearchDestination } from "@/app/search/destinations";
import { INVENTORY_SEARCH_TYPE_OPTIONS } from "@/features/inventory/searchDestinations";
import { listInventoryFields } from "@/features/inventory/list-fields-api";
import { connectionsHostHref } from "@/features/connections/workspaceLinks";

/**
 * App composition for the global-search dialog.
 *
 * This is the only module that binds search to the destination table, the
 * inventory content-type matrix, the inventory field loader and the connections
 * deep-link owner. `GlobalSearch` imports it dynamically, so those feature
 * owners stay out of the first-screen graph until the user opens search.
 */
export default function GlobalSearchConnected(contract: GlobalSearchDialogContract) {
  return (
    <GlobalSearchDialog
      {...contract}
      resolveDestination={resolveGlobalSearchDestination}
      inventoryTypeOptions={INVENTORY_SEARCH_TYPE_OPTIONS}
      loadInventoryFields={listInventoryFields}
      connectionsHref={connectionsHostHref}
      recordKindLabels={RECORD_TYPE_LABEL_KEYS}
    />
  );
}

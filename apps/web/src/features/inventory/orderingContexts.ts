import type { InventoryEntityKey } from "@/shared/api/types";

const contexts: Partial<Record<InventoryEntityKey, string>> = {
  Sites: "dcim.site",
  "Site Types": "dcim.sitetype",
  "Device Roles": "dcim.devicerole",
  "Device Types": "dcim.devicetype",
  Devices: "dcim.device",
  "Virtual Machines": "virtualization.virtualmachine",
};

export function inventoryOrderingContext(entity: InventoryEntityKey | null): string | undefined {
  return entity === null ? undefined : contexts[entity];
}

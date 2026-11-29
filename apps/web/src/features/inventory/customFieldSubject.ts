import type { InventoryEntityKey } from "@/shared/api/types";
import type { EntityFormValues } from "@/shared/forms/entityForm";
import type { CustomFieldSubject } from "./custom-fields-api";
import { customFieldContentTypeTokenFor } from "./tableConfig";

export function customFieldSubject(entity: InventoryEntityKey, draft: EntityFormValues): CustomFieldSubject {
  const content_type = customFieldContentTypeTokenFor(entity) ?? "";
  if (entity === "Sites") return { content_type, site_type_id: draft.siteTypeId || null };
  if (entity === "Devices") return { content_type, site_id: draft.siteId || null, device_role_id: draft.roleId || null, device_type_id: draft.deviceTypeId || null };
  if (entity === "Virtual Machines") return { content_type, site_id: draft.siteId || null, device_role_id: draft.roleId || null };
  return { content_type };
}

/**
 * The fixed controls of the service-discovery label form.
 *
 * `SdLabelSettings` renders these controls and the GlobalSearch metadata
 * projects their labels, so a control id, its title key and its help key have
 * one owner. Only labels live here: never a saved value, a default, a current
 * status list or any other configuration the form loads.
 *
 * `?setting=<control id>` on the Discovery settings tab names one of them.
 */

export const SD_LABEL_GROUPS = [
  "location",
  "tenant",
  "role",
  "status",
  "hardware",
  "network",
  "contacts",
  "description",
  "identifiers",
] as const;

export type SdLabelGroup = (typeof SD_LABEL_GROUPS)[number];

export const SD_LABEL_STATUS_FIELDS = ["device_statuses", "site_statuses"] as const;

export type SdLabelStatusField = (typeof SD_LABEL_STATUS_FIELDS)[number];

/** DOM id of one label-group toggle, also its `?setting=` value. */
export function sdLabelGroupControlId(group: SdLabelGroup): string {
  return `sd-label-${group}`;
}

/** DOM id of one status filter, also its `?setting=` value. */
export function sdStatusControlId(field: SdLabelStatusField): string {
  return `sd-${field}`;
}

export interface SdLabelSettingControl {
  /** DOM control id and `?setting=` value. */
  id: string;
  titleKey: string;
  /** Help text the form renders with the control, where it has one. */
  helpKey?: string;
}

export const SD_LABEL_GROUP_CONTROLS: Readonly<Record<SdLabelGroup, SdLabelSettingControl>> = {
  location: {
    id: sdLabelGroupControlId("location"),
    titleKey: "observability.sd.labelGroups.groups.location.title",
    helpKey: "observability.sd.labelGroups.groups.location.helper",
  },
  tenant: {
    id: sdLabelGroupControlId("tenant"),
    titleKey: "observability.sd.labelGroups.groups.tenant.title",
    helpKey: "observability.sd.labelGroups.groups.tenant.helper",
  },
  role: {
    id: sdLabelGroupControlId("role"),
    titleKey: "observability.sd.labelGroups.groups.role.title",
    helpKey: "observability.sd.labelGroups.groups.role.helper",
  },
  status: {
    id: sdLabelGroupControlId("status"),
    titleKey: "observability.sd.labelGroups.groups.status.title",
    helpKey: "observability.sd.labelGroups.groups.status.helper",
  },
  hardware: {
    id: sdLabelGroupControlId("hardware"),
    titleKey: "observability.sd.labelGroups.groups.hardware.title",
    helpKey: "observability.sd.labelGroups.groups.hardware.helper",
  },
  network: {
    id: sdLabelGroupControlId("network"),
    titleKey: "observability.sd.labelGroups.groups.network.title",
    helpKey: "observability.sd.labelGroups.groups.network.helper",
  },
  contacts: {
    id: sdLabelGroupControlId("contacts"),
    titleKey: "observability.sd.labelGroups.groups.contacts.title",
    helpKey: "observability.sd.labelGroups.groups.contacts.helper",
  },
  description: {
    id: sdLabelGroupControlId("description"),
    titleKey: "observability.sd.labelGroups.groups.description.title",
    helpKey: "observability.sd.labelGroups.groups.description.helper",
  },
  identifiers: {
    id: sdLabelGroupControlId("identifiers"),
    titleKey: "observability.sd.labelGroups.groups.identifiers.title",
    helpKey: "observability.sd.labelGroups.groups.identifiers.helper",
  },
};

export const SD_LABEL_STATUS_CONTROLS: Readonly<Record<SdLabelStatusField, SdLabelSettingControl>> = {
  device_statuses: {
    id: sdStatusControlId("device_statuses"),
    titleKey: "observability.sd.statusFilters.device_statuses",
    helpKey: "observability.sd.statusFilters.helper",
  },
  site_statuses: {
    id: sdStatusControlId("site_statuses"),
    titleKey: "observability.sd.statusFilters.site_statuses",
    helpKey: "observability.sd.statusFilters.helper",
  },
};

/** All eleven controls in render order: nine label groups, then two filters. */
export const SD_LABEL_SETTING_CONTROLS: readonly SdLabelSettingControl[] = [
  ...SD_LABEL_GROUPS.map((group) => SD_LABEL_GROUP_CONTROLS[group]),
  ...SD_LABEL_STATUS_FIELDS.map((field) => SD_LABEL_STATUS_CONTROLS[field]),
];

/** Fail-closed lookup of a `?setting=` value; anything else is unknown. */
export function sdLabelSettingControl(
  value: string | null | undefined,
): SdLabelSettingControl | undefined {
  return SD_LABEL_SETTING_CONTROLS.find((control) => control.id === value);
}

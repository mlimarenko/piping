/**
 * Normalized i18n key segment for a backend identifier: the stored event types
 * may use dots, dashes or underscores (`inventory.sites.notes.consolidated`,
 * `inventory_sites_notes_consolidated`), while locale keys use one form.
 */
export function eventKey(value: string): string {
  return value.replace(/[^a-zA-Z0-9]+/g, "_").replace(/^_+|_+$/g, "");
}

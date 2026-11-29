import type { ElementType } from "react";
import {
  Activity, ClipboardList, Database, FileText, Monitor, Palette, Server,
  Settings, Shield, Sliders, Webhook,
} from "lucide-react";
import type { SearchCategory } from "./searchResponse";
import type { SettingCategory } from "@/shared/settings/registry";

/** Fallback icon for a page whose registry path is unknown. */
export const DEFAULT_PAGE_ICON = FileText;

/** Icon of every backend category the canonical search contract returns. */
export const RESULT_CATEGORY_ICONS: Record<SearchCategory, ElementType> = {
  inventory: Server,
  access: Shield,
  integrations: Webhook,
  automation: ClipboardList,
  monitoring: Activity,
  navigation: FileText,
};

/** Icon of a setting row, keyed by the settings catalog's own category. */
export const SETTING_CATEGORY_ICONS: Record<SettingCategory, ElementType> = {
  appearance: Palette,
  connections: Sliders,
  workspace: Monitor,
  assistant: Settings,
  data: Database,
};

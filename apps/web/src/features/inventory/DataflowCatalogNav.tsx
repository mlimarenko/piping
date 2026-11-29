import { useLocation } from "react-router";
import { useTranslation } from "react-i18next";
import { Boxes, Network, Server, Waypoints, type LucideIcon } from "lucide-react";
import SectionLinks from "@/shared/ui-shared/SectionLinks";
import {
  DATAFLOW_CATALOG_ROUTES,
  DATAFLOW_CATALOG_SECTIONS,
  dataflowCatalogSection,
  type DataflowCatalogSection,
} from "./dataflowCatalogRoutes";

const CATALOG_ICONS: Record<DataflowCatalogSection, LucideIcon> = {
  flows: Waypoints,
  applications: Boxes,
  groups: Network,
  addressGroups: Server,
};

/** One catalog navigation for flow CRUD plus the three management catalogs. */
export default function DataflowCatalogNav() {
  const { t } = useTranslation();
  const { pathname } = useLocation();
  const active = dataflowCatalogSection(pathname);
  return <SectionLinks label={t("dataflows.catalogNavLabel")} activeValue={active} items={DATAFLOW_CATALOG_SECTIONS.map(({ section, labelKey }) => ({
    value: section,
    label: t(labelKey),
    icon: CATALOG_ICONS[section],
    to: DATAFLOW_CATALOG_ROUTES[section],
  }))} />;
}

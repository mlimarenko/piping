import { useState } from "react";
import { useSearchParams } from "react-router";
import { useTranslation } from "react-i18next";
import { Rocket, Telescope } from "lucide-react";
import { usePermissions } from "@/shared/auth/permissionsContext";
import { RequireCapability } from "@/shared/auth/permissions";
import { Button } from "@/shared/ui-primitives/button";
import PageChrome from "@/shared/ui-shared/PageChrome";
import SectionLinks from "@/shared/ui-shared/SectionLinks";
import CoverageScreen from "./CoverageScreen";
import ServiceDiscoveryScreen from "./ServiceDiscoveryScreen";
import InspectorMetricsScreen from "./InspectorMetricsScreen";
import QuickStartWizard from "./QuickStartWizard";
import SdPreviewPanel from "./SdPreviewPanel";
import SdLabelSettings from "./SdLabelSettings";
import ProfilesScreen from "./ProfilesScreen";
import TargetRulesScreen from "./TargetRulesScreen";
import { observabilityTab, visibleObservabilityTabs } from "./observabilityRoutes";
import ProvisioningScreen from "./provisioning/ProvisioningScreen";

export default function ObservabilityPage() {
  const { t } = useTranslation();
  const permissions = usePermissions();
  const [params, setParams] = useSearchParams();
  // The URL is the source of truth: the tab registry owns the accepted ids and
  // falls back to the page default for anything else.
  const active = observabilityTab(params.get("tab")).id;
  const tabs = visibleObservabilityTabs(permissions);
  const [quickStartOpen, setQuickStartOpen] = useState(false);
  // The wizard submits CREATE and UPDATE, and its preset catalog is a config read.
  const canQuickStart =
    permissions.can("CREATE", "MONITORING", "entry") &&
    permissions.can("UPDATE", "MONITORING", "entry") &&
    permissions.can("READ", "MONITORING", "entry");
  return <div className="flex min-h-0 min-w-0 flex-1 flex-col gap-4">
    <RequireCapability check={p => p.can("READ", "MONITORING", "entry")}>
      <PageChrome icon={Telescope} title={t("observability.title")} description={t("observability.subtitle")}
        actions={active === "inspector-metrics" && canQuickStart ? <Button onClick={() => setQuickStartOpen(true)}><Rocket className="size-4" />{t("observability.quickStart.title")}</Button> : undefined} />
      <SectionLinks activeValue={active} label={t("observability.title")} items={tabs.map(tab => ({ value: tab.id, to: tab.href, label: t(tab.labelKey), icon: tab.icon }))} />
      {active === "profiles" ? <ProfilesScreen /> : active === "rules" ? <TargetRulesScreen /> : active === "assignments" ? <ServiceDiscoveryScreen /> : active === "coverage" ? <CoverageScreen /> : active === "collector" ? <div className="flex min-w-0 flex-col gap-4"><p className="text-sm text-muted-foreground">{t("observability.workflow.collectorHint", { defaultValue: "Add this endpoint to your collector's http_sd_configs. Load a sample to inspect discovery output, not scrape health." })}</p><SdPreviewPanel /></div> : active === "discovery-settings" ? <SdLabelSettings /> : active === "provisioning" ? <ProvisioningScreen /> : <InspectorMetricsScreen />}
      {active === "inspector-metrics" && <QuickStartWizard open={quickStartOpen} onOpenChange={setQuickStartOpen} onCompleted={() => setParams({ tab: "inspector-metrics" })} />}
    </RequireCapability>
  </div>;
}

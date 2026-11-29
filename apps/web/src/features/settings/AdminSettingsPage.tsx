import { Settings2 } from "lucide-react";
import { useTranslation } from "react-i18next";

import SettingsCatalog from "@/features/settings/SettingsCatalog";
import SettingsShell from "@/features/settings/SettingsShell";

const AdminSettingsPage = () => {
  const { t } = useTranslation();

  return (
    <SettingsShell
        title={t("adminSettings.title")}
        description={t("adminSettings.description")}
        icon={Settings2}
    >
      <SettingsCatalog mode="admin" />
    </SettingsShell>
  );
};

export default AdminSettingsPage;

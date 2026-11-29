import type { ComponentProps, ReactNode } from "react";
import PageChrome from "@/shared/ui-shared/PageChrome";

export default function SettingsShell({ children, ...header }: ComponentProps<typeof PageChrome> & { children: ReactNode }) {
  return <div className="flex min-w-0 flex-col gap-4">
    <PageChrome {...header} />
    {children}
  </div>;
}

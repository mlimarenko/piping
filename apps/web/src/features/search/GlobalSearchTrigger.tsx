import { forwardRef } from "react";
import { Search } from "lucide-react";
import { useTranslation } from "react-i18next";
import { Button, type ButtonProps } from "@/shared/ui-primitives/button";

/**
 * The portal's single global-search trigger.
 *
 * The eager controller renders this control through `DialogTrigger`; the lazy
 * dialog module never renders a second trigger, so the button, its accessible
 * name and its geometry stay stable before and after the dialog loads.
 */
export const GlobalSearchTrigger = forwardRef<HTMLButtonElement, ButtonProps>(
  ({ variant = "ghost", size = "icon-sm", ...props }, ref) => {
    const { t } = useTranslation();
    return (
      <Button ref={ref} variant={variant} size={size} aria-label={t("globalSearch.title")} {...props}>
        <Search className="size-4" />
      </Button>
    );
  },
);
GlobalSearchTrigger.displayName = "GlobalSearchTrigger";

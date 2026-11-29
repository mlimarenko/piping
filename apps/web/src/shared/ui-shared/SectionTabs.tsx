import { useEffect, useRef, type ComponentPropsWithoutRef, type ComponentType } from "react";
import { TabsList, TabsTrigger } from "@/shared/ui-primitives/tabs";
import { cn } from "@/shared/lib/utils";

export interface SectionTabItem<TValue extends string = string> {
  value: TValue;
  label: string;
  icon?: ComponentType<{ className?: string }>;
}

/**
 * Standard `TabsList` attributes forwarded to the rendered tablist. `aria-label`
 * (or `aria-labelledby`) belongs here: the shared tablist otherwise has no
 * accessible name, and a tablist without one violates the tabs pattern.
 */
type SectionTabsListProps = Omit<
  ComponentPropsWithoutRef<typeof TabsList>,
  "children" | "className"
>;

interface SectionTabsProps<TValue extends string = string> extends SectionTabsListProps {
  items: readonly SectionTabItem<TValue>[];
  wrapperClassName?: string;
  /**
   * When the tab strip overflows, keep the selected tab visible. Radix does
   * not scroll an active trigger into view on mount or when the value changes.
   */
  activeValue?: TValue;
}

const SectionTabs = <TValue extends string = string>({
  items,
  wrapperClassName,
  activeValue,
  ...listProps
}: SectionTabsProps<TValue>) => {
  const wrapper = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (!activeValue) return;
    wrapper.current
      ?.querySelector<HTMLElement>('[data-state="active"]')
      ?.scrollIntoView({ block: "nearest", inline: "nearest" });
  }, [activeValue]);

  return (
    <div ref={wrapper} className={cn("min-w-0 max-w-full shrink-0", wrapperClassName)}>
      <TabsList {...listProps}>
        {items.map((item) => {
          const Icon = item.icon;
          return (
            <TabsTrigger
              key={item.value}
              value={item.value}
            >
              {Icon && <Icon className="size-4 shrink-0" aria-hidden />}
              {item.label}
            </TabsTrigger>
          );
        })}
      </TabsList>
    </div>
  );
};

export default SectionTabs;

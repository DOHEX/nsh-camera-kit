import { Text, View } from "nsh";
import { Select as BaseSelect, type SelectItem } from "nsh/base";
import { Icon } from "./Icon";
import { transition } from "./motion";

export interface SelectOption {
  value: string;
  title: string;
}

export function Select(props: {
  label: string;
  options: SelectOption[];
  value: string | null;
  placeholder?: string;
  disabled?: boolean;
  onChange: (value: string) => void;
  testID?: string;
}) {
  const items = (): SelectItem[] =>
    props.options.map((option) => ({
      value: option.value,
      title: option.title,
    }));

  const currentTitle = () =>
    props.options.find((option) => option.value === props.value)?.title ?? props.placeholder ?? "Select";

  return (
    <View class="gap-1">
      <Text class="text-xs font-medium text-muted-foreground">{props.label}</Text>
      <BaseSelect
        testID={props.testID}
        items={items()}
        value={props.value}
        disabled={props.disabled}
        placeholder={props.placeholder ?? "Select"}
        accessibilityLabel={props.label}
        onChange={(event) => {
          if (event.value !== null) {
            props.onChange(event.value);
          }
        }}
        popupClass="rounded-(--radius) border border-border bg-popover p-1 shadow-lg transition-all"
        popupStyle={transition("fast", "out")}
        popupStartingClass="opacity-0 -translate-y-1"
        popupEndingClass="opacity-0 -translate-y-1"
        backdropClass="bg-scrim"
        listClass="gap-0.5"
        itemClass="group min-h-10 flex-row items-center justify-between rounded-(--radius-sm) px-3 py-2 focus:bg-accent selected:bg-accent/70 disabled:opacity-40"
        renderItem={(entry) => (
          <View class="flex-1 flex-row items-center justify-between gap-2">
            <Text class="flex-1 text-sm text-popover-foreground">{entry.title}</Text>
          </View>
        )}
        trigger={
          <View
            class="min-h-10 flex-row items-center justify-between gap-2 rounded-(--radius) border border-input bg-card px-3 py-2 transition hover:bg-accent/50 focus-visible:ring-2 focus-visible:ring-ring"
            style={transition("instant", "out")}
          >
            <Text class="flex-1 text-sm font-medium text-card-foreground">{currentTitle()}</Text>
            <Icon name="chevron-down" size="sm" tone="muted-foreground" />
          </View>
        }
      />
    </View>
  );
}

import { Text, View } from "nsh";
import { Slider as BaseSlider } from "nsh/base";

export function Slider(props: {
  label: string;
  valueText: string;
  value: number;
  min: number;
  max: number;
  step: number;
  disabled?: boolean;
  onChange: (value: number) => void;
  testID?: string;
}) {
  return (
    <View class="gap-1">
      <View class="flex-row items-center justify-between gap-2">
        <Text class="text-xs font-medium text-muted-foreground">{props.label}</Text>
        <Text class="font-mono text-xs tabular-nums text-foreground">{props.valueText}</Text>
      </View>
      <BaseSlider
        testID={props.testID}
        value={props.value}
        min={props.min}
        max={props.max}
        step={props.step}
        disabled={props.disabled}
        accessibilityLabel={props.label}
        onChange={(event) => {
          const next = Array.isArray(event.value) ? event.value[0] : event.value;
          props.onChange(next);
        }}
        trackClass="h-8 justify-center disabled:opacity-40"
        indicatorClass="h-1.5 rounded-full bg-muted"
        rangeClass="rounded-full bg-primary"
        thumbClass="size-5 rounded-full border-2 border-primary bg-card shadow-sm transition hover:scale-105 active:scale-110 focus-visible:ring-2 focus-visible:ring-ring motion-reduce:transition-none motion-reduce:hover:scale-100 motion-reduce:active:scale-100"
      />
    </View>
  );
}

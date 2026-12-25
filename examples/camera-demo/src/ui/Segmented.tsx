import { Text } from "nsh";
import { Toggle, ToggleGroup } from "nsh/base";
import { transition } from "./motion";

export interface Segment<T extends string | number> {
  value: T;
  label: string;
  accessibilityLabel?: string;
}

export type SegmentedTone = "surface" | "camera";

export function Segmented<T extends string | number>(props: {
  label: string;
  segments: Segment<T>[];
  value: T;
  onChange: (value: T) => void;
  tone?: SegmentedTone;
  disabled?: boolean;
  testID?: string;
}) {
  const isCamera = () => (props.tone ?? "surface") === "camera";
  return (
    <ToggleGroup
      testID={props.testID}
      accessibilityLabel={props.label}
      class={`flex-row items-center gap-1 rounded-full p-1 ${isCamera() ? "bg-camera-surface" : "bg-muted"}`}
    >
      <Each of={props.segments} key={(segment) => String(segment.value)}>
        {(segment) => (
          <Toggle
            pressed={segment().value === props.value}
            disabled={props.disabled}
            onChange={() => props.onChange(segment().value)}
            accessibilityLabel={segment().accessibilityLabel ?? null}
            class={`group min-h-9 flex-1 items-center justify-center rounded-full px-3 transition active:scale-(--press-scale-icon) focus-visible:ring-2 focus-visible:ring-ring motion-reduce:active:scale-100 disabled:opacity-40 ${
              isCamera()
                ? "aria-pressed:bg-on-camera hover:bg-on-camera/15"
                : "aria-pressed:bg-card hover:bg-accent/60"
            }`}
            style={transition("fast", "out")}
          >
            <Text
              class={`text-xs font-medium tabular-nums ${
                isCamera()
                  ? "text-on-camera group-aria-pressed:text-camera"
                  : "text-muted-foreground group-aria-pressed:text-foreground"
              }`}
            >
              {segment().label}
            </Text>
          </Toggle>
        )}
      </Each>
    </ToggleGroup>
  );
}

import { Toggle } from "nsh/base";
import { Icon, type IconName } from "./Icon";
import { transition } from "./motion";

export function IconToggle(props: {
  icon: IconName;
  label: string;
  pressed: boolean;
  onChange: (pressed: boolean) => void;
  disabled?: boolean;
  testID?: string;
}) {
  return (
    <Toggle
      testID={props.testID}
      pressed={props.pressed}
      disabled={props.disabled}
      onChange={(event) => props.onChange(event.pressed)}
      accessibilityLabel={props.label}
      class="size-12 items-center justify-center rounded-full bg-camera-surface transition active:scale-(--press-scale-icon) active:bg-camera-surface/80 aria-pressed:bg-on-camera focus-visible:ring-2 focus-visible:ring-ring motion-reduce:active:scale-100 disabled:opacity-40"
      style={transition("fast", "soft")}
    >
      <Icon name={props.icon} tone={props.pressed ? "camera" : "on-camera"} />
    </Toggle>
  );
}

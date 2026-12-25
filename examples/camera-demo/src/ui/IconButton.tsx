import { Button as BaseButton } from "nsh/base";
import { Icon, type IconName, type IconTone } from "./Icon";
import { transition } from "./motion";

export type IconButtonVariant = "camera" | "secondary";
export type IconButtonSize = "sm" | "md";

const variants: Record<IconButtonVariant, { class: string; tone: IconTone }> = {
  camera: {
    class: "bg-camera-surface hover:bg-camera-surface/90 active:bg-camera-surface/80",
    tone: "on-camera",
  },
  secondary: {
    class: "bg-secondary hover:bg-accent/60 active:bg-accent",
    tone: "secondary-foreground",
  },
};

const sizes: Record<IconButtonSize, { class: string; slop: number }> = {
  sm: { class: "size-10", slop: 4 },
  md: { class: "size-12", slop: 0 },
};

export function IconButton(props: {
  icon: IconName;
  label: string;
  onPress: () => void;
  variant?: IconButtonVariant;
  size?: IconButtonSize;
  disabled?: boolean;
  testID?: string;
}) {
  const look = () => variants[props.variant ?? "camera"];
  const size = () => sizes[props.size ?? "md"];
  return (
    <BaseButton
      testID={props.testID}
      onPress={props.onPress}
      disabled={props.disabled}
      accessibilityLabel={props.label}
      hitSlop={size().slop}
      class={`items-center justify-center rounded-full transition active:scale-(--press-scale-icon) focus-visible:ring-2 focus-visible:ring-ring motion-reduce:active:scale-100 disabled:opacity-40 ${look().class} ${size().class}`}
      style={transition("fast", "soft")}
    >
      <Icon name={props.icon} tone={look().tone} />
    </BaseButton>
  );
}

import { createMotion, Text, View } from "nsh";
import { Button } from "./Button";
import { Icon, type IconName } from "./Icon";
import { motion } from "./motion";

export type BannerTone = "error" | "warning" | "info";

export function Banner(props: {
  tone: BannerTone;
  title: string;
  description?: string;
  actionLabel?: string;
  onAction?: () => void;
  actionTestID?: string;
  testID?: string;
}) {
  const arrive = createMotion({ enter: motion.banner() });
  const icon = (): IconName => (props.tone === "error" ? "triangle-alert" : props.tone === "warning" ? "pause" : "camera");
  const iconTone = () => (props.tone === "error" ? "destructive" : props.tone === "warning" ? "warning" : "on-camera");
  return (
    <View
      testID={props.testID}
      class="flex-row items-center justify-between gap-3 rounded-(--radius) bg-camera-surface px-4 py-3"
      style={arrive.style}
    >
      <View class="flex-1 flex-row items-center gap-3">
        <Icon name={icon()} tone={iconTone()} />
        <View class="flex-1 gap-0.5">
          <Text class="text-sm font-semibold text-on-camera">{props.title}</Text>
          <If when={props.description}>
            {(text) => <Text class="text-xs text-on-camera/80">{text()}</Text>}
          </If>
        </View>
      </View>
      <If when={props.actionLabel && props.onAction}>
        <Button
          testID={props.actionTestID}
          variant="secondary"
          size="sm"
          onPress={() => props.onAction?.()}
        >
          {props.actionLabel ?? ""}
        </Button>
      </If>
    </View>
  );
}

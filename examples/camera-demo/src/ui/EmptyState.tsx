import { createMotion, type JSX, Text, View } from "nsh";
import { Icon, type IconName } from "./Icon";
import { motion } from "./motion";

export function EmptyState(props: {
  icon: IconName;
  title: string;
  description: string;
  action?: JSX.Element;
  testID?: string;
}) {
  const arrive = createMotion({ enter: motion.rise() });
  return (
    <View testID={props.testID} class="flex-1 items-center justify-center gap-6 bg-background p-6" style={arrive.style}>
      <View class="size-20 items-center justify-center rounded-full bg-muted">
        <Icon name={props.icon} size="xl" tone="muted-foreground" />
      </View>
      <View class="max-w-sm items-center gap-2">
        <Text role="header" class="text-center text-xl font-semibold text-foreground">
          {props.title}
        </Text>
        <Text class="text-center text-base text-muted-foreground">{props.description}</Text>
      </View>
      <If when={props.action}>{(action) => <View class="flex-row gap-3">{action()}</View>}</If>
    </View>
  );
}

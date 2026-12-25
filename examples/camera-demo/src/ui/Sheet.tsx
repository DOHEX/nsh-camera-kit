import { type JSX, Scroll, Text, View } from "nsh";
import { Sheet as BaseSheet } from "nsh/base";

export function Sheet(props: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  title: string;
  children: JSX.Element;
}) {
  return (
    <BaseSheet
      open={props.open}
      onOpenChange={(e) => props.onOpenChange(e.open)}
      side="bottom"
      closeOnSwipe
      grabber
      grabberClass="items-center py-3"
      grabberContent={<View class="h-1 w-10 rounded-full bg-border" />}
      grabberAccessibilityLabel="Drag to close"
      accessibilityLabel={props.title}
      backdropClass="bg-scrim"
      popupClass="max-h-[80%] rounded-t-(--radius-lg) bg-popover pb-[env(safe-area-inset-bottom)]"
    >
      <View class="gap-3 px-4 pb-4">
        <Text role="header" class="text-xl font-semibold text-popover-foreground">
          {props.title}
        </Text>
        <Scroll fadingEdgeLength={12} class="max-h-[460px]">
          <View class="gap-4 pb-4">{props.children}</View>
        </Scroll>
      </View>
    </BaseSheet>
  );
}

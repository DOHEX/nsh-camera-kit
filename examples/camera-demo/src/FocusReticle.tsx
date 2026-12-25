import { createMotion, Text, View } from "nsh";
import type { NormalizedPoint, ViewfinderGeometry, ViewPoint } from "nsh-camera-kit";
import { motion } from "./ui";

export interface FocusIndicator {
  id: number;
  viewPoint: ViewPoint;
  normalized: NormalizedPoint;
}

const RETICLE_SIZE = 64;

export function FocusReticle(props: {
  indicator: FocusIndicator;
  geometry: ViewfinderGeometry | null;
}) {
  const arrive = createMotion({ enter: motion.reticle() });
  const projected = (): ViewPoint =>
    props.geometry?.normalizedToView(props.indicator.normalized) ?? props.indicator.viewPoint;
  const left = () => Math.max(0, projected().x - RETICLE_SIZE / 2);
  const top = () => Math.max(0, projected().y - RETICLE_SIZE / 2);
  const coords = () =>
    `${props.indicator.normalized.x.toFixed(2)}, ${props.indicator.normalized.y.toFixed(2)}`;

  return (
    <View
      testID="focus-reticle"
      class="pointer-events-none absolute items-center gap-1"
      style={{ left: left(), top: top(), ...arrive.style }}
      accessibilityElementsHidden
    >
      <View class="size-16 items-center justify-center rounded-(--radius-sm) border-2 border-reticle">
        <View class="size-1.5 rounded-full bg-reticle" />
      </View>
      <View class="rounded-(--radius-sm) bg-camera-surface px-1.5 py-0.5">
        <Text testID="focus-reticle-coords" class="font-mono text-xs tabular-nums text-on-camera">
          {coords()}
        </Text>
      </View>
    </View>
  );
}

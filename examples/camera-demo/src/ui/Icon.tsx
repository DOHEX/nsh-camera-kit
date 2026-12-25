import { createMotion, effect, Image, signal, token, untracked } from "nsh";
import * as lucide from "./glyphs";
import { motion } from "./motion";

const glyphs = {
  camera: lucide.Camera,
  "camera-off": lucide.CameraOff,
  check: lucide.Check,
  "chevron-down": lucide.ChevronDown,
  flashlight: lucide.Flashlight,
  "flashlight-off": lucide.FlashlightOff,
  focus: lucide.Focus,
  lock: lucide.Lock,
  unlock: lucide.Unlock,
  pause: lucide.Pause,
  play: lucide.Play,
  "refresh-cw": lucide.RefreshCw,
  settings: lucide.Settings,
  sliders: lucide.SlidersHorizontal,
  "switch-camera": lucide.SwitchCamera,
  "triangle-alert": lucide.TriangleAlert,
  x: lucide.X,
};

export type IconName = keyof typeof glyphs;
export type IconSize = "sm" | "md" | "lg" | "xl";
export type IconTone =
  | "foreground"
  | "muted-foreground"
  | "primary"
  | "primary-foreground"
  | "secondary-foreground"
  | "camera"
  | "on-camera"
  | "destructive"
  | "destructive-foreground"
  | "warning"
  | "warning-foreground";

const sizes: Record<IconSize, string> = {
  sm: "size-4",
  md: "size-5",
  lg: "size-6",
  xl: "size-10",
};

export function Icon(props: { name: IconName; size?: IconSize; tone?: IconTone; label?: string }) {
  const shown = signal(props.name);
  const swap = createMotion();
  let version = 0;
  effect(() => {
    const next = props.name;
    if (untracked(shown) === next) return;
    const mine = ++version;
    void (async () => {
      await swap.play(motion.glyphOut());
      if (mine !== version) return;
      shown.set(next);
      await swap.play(motion.glyphIn());
    })();
  });
  return (
    <Image
      src={glyphs[shown()]}
      class={`shrink-0 ${sizes[props.size ?? "md"]}`}
      style={{ tintColor: token(props.tone ?? "foreground"), ...swap.style }}
      accessible={props.label !== undefined}
      accessibilityElementsHidden={props.label === undefined}
      accessibilityLabel={props.label}
      role="image"
    />
  );
}

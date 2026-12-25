import { type Easing, type MotionSpec, reduceMotion } from "nsh";

export const duration = { instant: 120, fast: 180, base: 240, slow: 360 } as const;

export const easing = {
  out: "easeOut",
  in: "easeIn",
  inOut: "easeInOut",
  soft: [0.22, 1, 0.36, 1],
} as const satisfies Record<string, Easing>;

const css = {
  out: "ease-out",
  in: "ease-in",
  inOut: "ease-in-out",
  soft: "cubic-bezier(0.22, 1, 0.36, 1)",
} as const;

export const distance = { sm: 4, md: 8, lg: 16 } as const;

export const scale = { glyph: 0.5, reticle: 1.24 } as const;

export function transition(token: keyof typeof duration, curve: keyof typeof css = "out") {
  return {
    transitionDuration: reduceMotion() ? 0 : duration[token],
    transitionTimingFunction: css[curve],
  } as const;
}

export const motion = {
  rise: (delay = 0): MotionSpec => ({
    duration: duration.slow,
    delay,
    easing: easing.out,
    keyframes: { opacity: [0, 1], translateY: [distance.md, 0] },
  }),
  banner: (): MotionSpec => ({
    duration: duration.base,
    easing: easing.out,
    keyframes: { opacity: [0, 1], translateY: [distance.md, 0] },
  }),
  reticle: (): MotionSpec => ({
    duration: duration.fast,
    easing: easing.soft,
    keyframes: { opacity: [0, 1], scale: [scale.reticle, 1] },
  }),
  glyphOut: (): MotionSpec => ({
    duration: duration.fast,
    easing: easing.in,
    keyframes: { opacity: [1, 0], scale: [1, scale.glyph] },
  }),
  glyphIn: (): MotionSpec => ({
    duration: duration.base,
    easing: easing.out,
    keyframes: { opacity: [0, 1], scale: [scale.glyph, 1] },
  }),
};

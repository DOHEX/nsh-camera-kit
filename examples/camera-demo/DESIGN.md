# Camera Demo: design standards

Cross-platform Phase 1 showcase for `nsh-camera-kit` targeting Mobile (iOS, Android) and Desktop (macOS, Linux, Windows). The live camera preview is the primary surface; hardware discovery, format selection, and runtime controls stay quiet, legible, and immediately reachable without obscuring the frame.

## Where things live

| What | Where |
| --- | --- |
| Color, radius, press scale tokens | `theme.json` (light and dark), consumed via token classes or `token()` |
| Duration, easing, distance, motion specs | `src/ui/motion.ts` |
| Lucide SVG glyphs | `src/ui/glyphs.ts` |
| Styled controls (wrap `nsh/base`) | `src/ui/`: `Icon`, `Button`, `IconButton`, `IconToggle`, `Segmented`, `Select`, `Slider`, `Sheet`, `EmptyState`, `Banner` |
| Pure domain formatting & presets | `src/cameraModel.ts` |
| Feature screens & overlays | `src/CameraDemo.tsx`, `src/ControlsPanel.tsx`, `src/FocusReticle.tsx` |

Feature files compose `src/ui/` and layout primitives (`View`, `Text`, `Scroll`); they never import interactive controls directly from `nsh/base` and never use raw hex colors or palette classes.

## Tokens

**Color roles.** Standard semantic roles (`background`, `foreground`, `card`, `popover`, `primary`, `secondary`, `muted`, `accent`, `destructive`, `border`, `input`, `ring`, each with `-foreground`) plus camera-specific roles:

| Role | Used for |
| --- | --- |
| `camera` | Backdrop behind `CameraView` before frames appear and in `contain` letterbox areas |
| `camera-surface` | Floating control pills, badges, and banners over the live preview |
| `on-camera` | Text and icons over the live preview |
| `scrim` | Backdrop behind sheets and modal popups |
| `reticle` | Tap-to-focus reticle ring and crosshair projected via `ViewfinderGeometry` |
| `warning` / `warning-foreground` | Interrupted and paused status emphasis |

**Typography.** System UI font (`font-sans`). `text-xl font-semibold` for empty-state titles and sheet titles, `text-base font-medium` for primary buttons and section titles, `text-sm` for controls and metadata, `text-xs font-mono tabular-nums` for numeric readouts (zoom, EV, geometry).

**Spacing & radii.** 4pt scale (`gap-1` inside a control, `gap-2` closely related controls, `gap-3` form rows, `gap-4` groups, `p-4`/`p-6` regions). Radii from theme tokens: `rounded-(--radius)` (12px) controls/cards, `rounded-(--radius-sm)` (6px) compact items/reticle, `rounded-(--radius-lg)` (24px) sheets, `rounded-full` circular icon buttons and pills.

**Target adaptation.**
- **Desktop (wide windows >= 900pt):** Two-column workspace — live `CameraView` stage (`flex-1 min-w-0`) on the start side and a scrollable `w-80` inspector sidebar on the end side.
- **Mobile & narrow windows (< 900pt):** Full-bleed `CameraView` with a top status pill, bottom floating camera toolbar (48pt touch targets), and a bottom `Sheet` for device/format/EV/torch-level/stabilization controls.

**Icons.** Single Lucide SVG icon set (`src/ui/glyphs.ts`) rendered through `Icon` and tinted from semantic tokens. No text characters or emoji are used as icons.

## Motion inventory: Camera Demo

Native tools only: CSS transitions on interactive states and `createMotion` on arriving/exiting surfaces and the focus reticle. Reduced motion (`reduceMotion()`, `motion-reduce:`) resolves every line below immediately.

| Change | Tool and tokens | Reduced motion |
| --- | --- | --- |
| Press on `Button` | Transition: scale to `press-scale` (0.97) and deeper fill, `fast` (180ms), `soft` | Fill deepens, no scale, instant |
| Hover on `Button` / `Select` trigger (pointer) | Transition: background wash, `instant` (120ms), `out` | Instant |
| Hover / press on `Slider` thumb | Transition: scale `1.05` / `1.10`, `instant` (120ms), `out` | No scale, instant |
| Press on `IconButton` / `IconToggle` | Transition: scale to `press-scale-icon` (0.95), `fast` (180ms), `soft` | No scale, instant |
| Torch / Pause glyph swap (`IconToggle`) | `Icon` `createMotion` `glyphOut` (`fast`, `in`) then `glyphIn` (`base`, `out`), plus fill transition `fast` | Instant glyph & fill change |
| Segmented selection (`fit`, `mirrored`, `stabilization`, zoom stops) | Transition: selected fill & text color, `fast` (180ms), `out` | Instant |
| Authorization / empty state arriving (`EmptyState`) | `createMotion`: `rise` (8pt up + fade in, `slow` 360ms, `out`) | At once |
| Error / Interrupted / Paused banner arriving (`Banner`) | `createMotion`: `rise` (8pt up + fade in, `base` 240ms, `out`) | At once |
| Tap-to-focus reticle appearing (`FocusReticle`) | `createMotion`: `reticle` (scale 1.24 → 1.0 + fade in, `fast` 180ms, `soft`) | At once |
| Controls sheet open / close (`Sheet`) | Native `Sheet` slide & backdrop fade | Native reduced-motion instant |
| `Select` popup open / close | `Select` `startingClass` / `endingClass` fade & slight rise (`fast`) | At once |
| Live camera preview | No motion: the live video feed is the motion | Same |

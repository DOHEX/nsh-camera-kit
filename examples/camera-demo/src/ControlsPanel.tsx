import { Text, View } from "nsh";
import type {
  CameraDevice,
  CameraFormat,
  CameraSessionState,
  CameraViewFit,
  CameraViewMirror,
  ExposureMode,
  FocusMode,
  StabilizationMode,
  TorchMode,
  ViewfinderGeometry,
} from "nsh-camera-kit";
import {
  formatDeviceOption,
  formatEv,
  formatFormatOption,
  formatGeometrySummary,
  formatKey,
  formatTorchLevel,
  formatZoom,
  zoomStopsFor,
} from "./cameraModel";
import { Button, type Segment, Segmented, Select, Slider } from "./ui";

const FIT_SEGMENTS: Segment<CameraViewFit>[] = [
  { value: "cover", label: "Cover", accessibilityLabel: "Fit cover" },
  { value: "contain", label: "Contain", accessibilityLabel: "Fit contain" },
];

const MIRROR_SEGMENTS: Segment<CameraViewMirror>[] = [
  { value: "auto", label: "Auto", accessibilityLabel: "Mirror auto" },
  { value: "on", label: "On", accessibilityLabel: "Mirror on" },
  { value: "off", label: "Off", accessibilityLabel: "Mirror off" },
];

const STAB_SEGMENTS: Segment<StabilizationMode>[] = [
  { value: "off", label: "Off", accessibilityLabel: "Stabilization off" },
  { value: "auto", label: "Auto", accessibilityLabel: "Stabilization auto" },
  { value: "standard", label: "Std", accessibilityLabel: "Stabilization standard" },
  { value: "cinematic", label: "Cine", accessibilityLabel: "Stabilization cinematic" },
];

export interface ControlsPanelProps {
  devices: CameraDevice[];
  activeDevice: CameraDevice | null;
  activeFormat: CameraFormat | null;
  sessionState: CameraSessionState;
  zoom: number;
  torch: TorchMode;
  torchLevel: number;
  exposureBias: number;
  focusMode: FocusMode;
  exposureMode: ExposureMode;
  stabilization: StabilizationMode;
  fit: CameraViewFit;
  mirrored: CameraViewMirror;
  geometry: ViewfinderGeometry | null;
  onSelectDevice: (deviceId: string) => void;
  onSelectFormat: (formatKey: string) => void;
  onZoomChange: (zoom: number) => void;
  onTorchToggle: (on: boolean) => void;
  onTorchLevelChange: (level: number) => void;
  onExposureBiasChange: (ev: number) => void;
  onToggleFocusLock: () => void;
  onToggleExposureLock: () => void;
  onStabilizationChange: (mode: StabilizationMode) => void;
  onFitChange: (fit: CameraViewFit) => void;
  onMirroredChange: (mirror: CameraViewMirror) => void;
  onTogglePause: () => void;
}

export function ControlsPanel(props: ControlsPanelProps) {
  const deviceOptions = () => props.devices.map(formatDeviceOption);
  const formatOptions = () => (props.activeDevice?.formats ?? []).map(formatFormatOption);
  const zoomStops = () => zoomStopsFor(props.activeDevice);
  const capturing = () => props.sessionState === "running" || props.sessionState === "paused";
  const hasZoomRange = () =>
    props.activeDevice !== null && props.activeDevice.maxZoom > props.activeDevice.minZoom;

  return (
    <View class="gap-4">
      <View class="gap-3">
        <Text role="header" class="text-base font-medium text-card-foreground">
          Hardware
        </Text>
        <Select
          testID="device-select"
          label="Camera"
          options={deviceOptions()}
          value={props.activeDevice?.id ?? null}
          placeholder="No camera selected"
          disabled={props.devices.length === 0}
          onChange={props.onSelectDevice}
        />
        <Select
          testID="format-select"
          label="Format"
          options={formatOptions()}
          value={props.activeFormat ? formatKey(props.activeFormat) : null}
          placeholder="Automatic format"
          disabled={formatOptions().length === 0}
          onChange={props.onSelectFormat}
        />
      </View>

      <View class="h-px bg-border" />

      <View class="gap-3">
        <Text role="header" class="text-base font-medium text-card-foreground">
          Optics & Exposure
        </Text>

        <If when={hasZoomRange()}>
          <View class="gap-2">
            <Slider
              testID="zoom-slider"
              label="Zoom"
              valueText={formatZoom(props.zoom)}
              value={props.zoom}
              min={props.activeDevice?.minZoom ?? 1}
              max={props.activeDevice?.maxZoom ?? 1}
              step={0.1}
              disabled={!capturing()}
              onChange={props.onZoomChange}
            />
            <If when={zoomStops().length > 1}>
              <Segmented
                testID="zoom-stops-panel"
                label="Zoom presets"
                segments={zoomStops()}
                value={Math.round(props.zoom * 10) / 10}
                disabled={!capturing()}
                onChange={props.onZoomChange}
              />
            </If>
          </View>
        </If>

        <If when={props.activeDevice?.hasTorch === true}>
          <View class="gap-2">
            <View class="flex-row items-center justify-between gap-2">
              <Text class="text-xs font-medium text-muted-foreground">Torch</Text>
              <Button
                testID="torch-panel-btn"
                variant={props.torch === "on" ? "primary" : "secondary"}
                size="sm"
                icon={props.torch === "on" ? "flashlight" : "flashlight-off"}
                disabled={!capturing()}
                onPress={() => props.onTorchToggle(props.torch !== "on")}
              >
                {props.torch === "on" ? "Torch On" : "Torch Off"}
              </Button>
            </View>
            <If when={props.activeDevice?.supportsTorchLevel === true}>
              <Slider
                testID="torch-level-slider"
                label="Torch Level"
                valueText={formatTorchLevel(props.torchLevel)}
                value={props.torchLevel}
                min={0}
                max={1}
                step={0.1}
                disabled={!capturing()}
                onChange={props.onTorchLevelChange}
              />
            </If>
          </View>
        </If>

        <If when={props.activeDevice?.exposureBiasRange !== null && props.activeDevice?.exposureBiasRange !== undefined}>
          <Slider
            testID="ev-slider"
            label="Exposure Bias"
            valueText={formatEv(props.exposureBias)}
            value={props.exposureBias}
            min={props.activeDevice?.exposureBiasRange?.min ?? -2}
            max={props.activeDevice?.exposureBiasRange?.max ?? 2}
            step={0.25}
            disabled={!capturing()}
            onChange={props.onExposureBiasChange}
          />
        </If>

        <View class="flex-row gap-2">
          <Button
            testID="focus-lock-btn"
            class="flex-1"
            variant={props.focusMode === "locked" ? "primary" : "secondary"}
            size="sm"
            icon={props.focusMode === "locked" ? "lock" : "unlock"}
            disabled={!capturing()}
            onPress={props.onToggleFocusLock}
          >
            {props.focusMode === "locked" ? "AF Locked" : "AF Auto"}
          </Button>
          <Button
            testID="exposure-lock-btn"
            class="flex-1"
            variant={props.exposureMode === "locked" ? "primary" : "secondary"}
            size="sm"
            icon={props.exposureMode === "locked" ? "lock" : "unlock"}
            disabled={!capturing()}
            onPress={props.onToggleExposureLock}
          >
            {props.exposureMode === "locked" ? "AE Locked" : "AE Auto"}
          </Button>
        </View>

        <If when={props.activeDevice?.supportsStabilization === true}>
          <View class="gap-1">
            <Text class="text-xs font-medium text-muted-foreground">Stabilization</Text>
            <Segmented
              testID="stabilization-segmented"
              label="Video stabilization"
              segments={STAB_SEGMENTS}
              value={props.stabilization}
              disabled={!capturing()}
              onChange={props.onStabilizationChange}
            />
          </View>
        </If>
      </View>

      <View class="h-px bg-border" />

      <View class="gap-3">
        <Text role="header" class="text-base font-medium text-card-foreground">
          Preview
        </Text>
        <View class="gap-1">
          <Text class="text-xs font-medium text-muted-foreground">Fit</Text>
          <Segmented
            testID="fit-segmented"
            label="Preview fit"
            segments={FIT_SEGMENTS}
            value={props.fit}
            onChange={props.onFitChange}
          />
        </View>
        <View class="gap-1">
          <Text class="text-xs font-medium text-muted-foreground">Mirroring</Text>
          <Segmented
            testID="mirror-segmented"
            label="Preview mirroring"
            segments={MIRROR_SEGMENTS}
            value={props.mirrored}
            onChange={props.onMirroredChange}
          />
        </View>
        <Button
          testID="pause-panel-btn"
          variant={props.sessionState === "paused" ? "primary" : "secondary"}
          size="sm"
          icon={props.sessionState === "paused" ? "play" : "pause"}
          disabled={!capturing()}
          onPress={props.onTogglePause}
        >
          {props.sessionState === "paused" ? "Resume Preview" : "Pause Freeze"}
        </Button>
        <View class="gap-0.5 rounded-(--radius-sm) bg-muted p-2.5">
          <Text class="text-xs font-medium text-muted-foreground">Viewfinder Geometry</Text>
          <Text testID="geometry-summary" class="font-mono text-xs tabular-nums text-foreground">
            {formatGeometrySummary(props.geometry)}
          </Text>
        </View>
      </View>
    </View>
  );
}

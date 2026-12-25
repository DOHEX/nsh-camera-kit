import {
  CameraErrorCodes,
  type CameraDevice,
  type CameraFormat,
  type InterruptionReason,
  type ViewfinderGeometry,
} from "nsh-camera-kit";
import type { Segment, SelectOption } from "./ui";

export function formatKey(format: CameraFormat): string {
  return `${format.width}x${format.height}@${format.minFps}-${format.maxFps}`;
}

export function formatLabel(format: CameraFormat): string {
  const fps =
    format.minFps === format.maxFps
      ? `${Math.round(format.maxFps)} fps`
      : `${Math.round(format.minFps)}–${Math.round(format.maxFps)} fps`;
  return `${format.width}×${format.height} · ${fps}`;
}

export function formatDeviceOption(device: CameraDevice): SelectOption {
  const details = [device.facing, device.lens].join(" · ");
  return {
    value: device.id,
    title: `${device.label} (${details})`,
  };
}

export function formatFormatOption(format: CameraFormat): SelectOption {
  return {
    value: formatKey(format),
    title: formatLabel(format),
  };
}

export function findFormatByKey(device: CameraDevice | null, key: string): CameraFormat | null {
  if (device === null) {
    return null;
  }
  return device.formats.find((format) => formatKey(format) === key) ?? null;
}

export function zoomStopsFor(device: CameraDevice | null): Segment<number>[] {
  if (device === null || device.maxZoom <= device.minZoom) {
    return [];
  }
  const candidates = new Set<number>();
  candidates.add(roundZoom(device.minZoom));
  if (device.minZoom <= 1 && device.maxZoom >= 1) {
    candidates.add(1);
  }
  for (const factor of device.opticalZoomSwitchFactors) {
    if (factor >= device.minZoom && factor <= device.maxZoom) {
      candidates.add(roundZoom(factor));
    }
  }
  for (const preset of [2, 3, 5]) {
    if (preset > device.minZoom && preset <= device.maxZoom && candidates.size < 4) {
      candidates.add(preset);
    }
  }
  if (candidates.size < 2) {
    candidates.add(roundZoom(device.maxZoom));
  }
  return [...candidates]
    .sort((a, b) => a - b)
    .slice(0, 4)
    .map((value) => ({
      value,
      label: formatZoom(value),
      accessibilityLabel: `Zoom ${formatZoom(value)}`,
    }));
}

function roundZoom(value: number): number {
  return Math.round(value * 10) / 10;
}

export function formatZoom(zoom: number): string {
  const rounded = roundZoom(zoom);
  return `${Number.isInteger(rounded) ? rounded.toFixed(0) : rounded.toFixed(1)}×`;
}

export function formatEv(ev: number): string {
  const rounded = Math.round(ev * 10) / 10;
  if (Math.abs(rounded) < 0.05) {
    return "0.0 EV";
  }
  return `${rounded > 0 ? "+" : ""}${rounded.toFixed(1)} EV`;
}

export function formatTorchLevel(level: number): string {
  return `${Math.round(level * 100)}%`;
}

export function formatGeometrySummary(geometry: ViewfinderGeometry | null): string {
  if (geometry === null) {
    return "Waiting for preview";
  }
  const upright = geometry.uprightFrameSize();
  return `${Math.round(geometry.viewWidth)}×${Math.round(geometry.viewHeight)} · ${upright.width}×${upright.height} · ${geometry.fit}${geometry.mirrored ? " · mirrored" : ""}`;
}

export function nextDeviceId(devices: CameraDevice[], currentId: string | null): string | null {
  if (devices.length < 2) {
    return null;
  }
  const index = devices.findIndex((device) => device.id === currentId);
  const nextIndex = index < 0 ? 0 : (index + 1) % devices.length;
  return devices[nextIndex].id;
}

export function errorCodeOf(error: unknown): string {
  if (typeof error === "object" && error !== null) {
    const record = error as { code?: unknown };
    if (typeof record.code === "string") {
      return record.code;
    }
  }
  return CameraErrorCodes.EIO;
}

export function describeError(code: string, fallbackMessage?: string): { title: string; description: string } {
  switch (code) {
    case CameraErrorCodes.EACCES:
      return {
        title: "Camera permission required",
        description: "Grant camera access before starting capture.",
      };
    case CameraErrorCodes.EBUSY:
      return {
        title: "Camera in use",
        description: "Another session or application currently holds this camera.",
      };
    case CameraErrorCodes.ENOENT:
      return {
        title: "Camera disconnected",
        description: "The selected camera is no longer available. Choose another device or reconnect it.",
      };
    case CameraErrorCodes.ERR_PERMISSION_UNDECLARED:
      return {
        title: "Camera permission undeclared",
        description: "Add the platform camera usage description and entitlements to app metadata.",
      };
    case CameraErrorCodes.ERR_FEATURE_UNAVAILABLE_ON_PLATFORM:
      return {
        title: "Camera unavailable",
        description: "Live camera capture is not available on this platform or device.",
      };
    case CameraErrorCodes.ERR_UNSUPPORTED:
      return {
        title: "Control unsupported",
        description: fallbackMessage ?? "The active camera does not support this hardware control.",
      };
    default:
      return {
        title: "Camera error",
        description: fallbackMessage ?? "An unexpected camera error occurred.",
      };
  }
}

export function describeInterruption(reason: InterruptionReason): string {
  switch (reason) {
    case "background":
      return "Capture paused while the app is in the background.";
    case "inUseByAnotherClient":
      return "Camera temporarily taken by another app.";
    case "system":
      return "Capture temporarily interrupted by the system.";
    default:
      return "Capture temporarily interrupted.";
  }
}

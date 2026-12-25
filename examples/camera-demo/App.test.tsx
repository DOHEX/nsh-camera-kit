import { expect, open, test } from "nsh/test";

const FAKE = "nsh-camera-kit/camera";

interface ActiveCaptureSnapshot {
  deviceId: string;
  format: { width: number; height: number; minFps: number; maxFps: number };
  fps: number;
  paused: boolean;
  zoom: number;
  torch: string;
  torchLevel: number;
  exposureBias: number;
  focusMode: string;
  exposureMode: string;
  focusPoint: { x: number; y: number } | null;
  exposurePoint: { x: number; y: number } | null;
  stabilization: string;
}

interface AttachedPreviewSnapshot {
  viewId: number;
  deviceId: string;
  fit: string;
  mirrored: boolean;
  active: boolean;
}

test("explicit authorization UX never auto-prompts and transitions from denied to live capture", async () => {
  const app = await open("./App.tsx", { platform: "ios" });
  await app.waitFor("text:Camera Access Needed");
  expect(await app.fake(FAKE, "authorizationRequestCount")).toBe(0);
  expect(await app.fake(FAKE, "captureStartCount")).toBe(0);

  await app.fake(FAKE, "setRequestAuthorizationOutcome", ["denied"]);
  await app.press("Allow Camera");
  await app.waitFor("text:Camera Access Denied");
  expect(await app.fake(FAKE, "authorizationRequestCount")).toBe(1);
  expect(await app.fake(FAKE, "captureStartCount")).toBe(0);

  await app.fake(FAKE, "setAuthorization", ["granted"]);
  await app.press("Check Again");
  await app.waitFor("id:live-camera-workspace");
  await app.waitFor("text:Fake Back Camera");
  expect(await app.fake(FAKE, "captureStartCount")).toBe(1);
});

test("authorization UX surfaces restricted state", async () => {
  const app = await open("./App.tsx", { platform: "ios" });
  await app.waitFor("text:Camera Access Needed");
  await app.fake(FAKE, "setRequestAuthorizationOutcome", ["restricted"]);
  await app.press("Allow Camera");
  await app.waitFor("text:Camera Access Restricted");
});

test("authorization UX surfaces undeclared state", async () => {
  const app = await open("./App.tsx", { platform: "macos" });
  await app.waitFor("text:Camera Access Needed");
  await app.fake(FAKE, "setRequestAuthorizationOutcome", ["undeclared"]);
  await app.press("Allow Camera");
  await app.waitFor("text:Camera Permission Undeclared");
});

test("authorization UX surfaces unavailable state on unsupported web platform", async () => {
  const app = await open("./App.tsx", { platform: "web" });
  await app.waitFor("text:No Camera Available");
  expect(await app.fake(FAKE, "authorizationRequestCount")).toBe(0);
});

test("desktop workspace supports device select, hotplug, format picker, runtime controls, tap-to-focus reticle, and preview options", async () => {
  const app = await open("./App.tsx", { platform: "macos", width: 1120, height: 720 });
  await app.waitFor("text:Camera Access Needed");
  await app.press("Allow Camera");
  await app.waitFor("id:desktop-inspector");
  await app.waitFor("text:Fake Back Camera");
  await app.waitFor("id:session-state-pill");

  const initialCaptures = (await app.fake(FAKE, "activeCaptures")) as ActiveCaptureSnapshot[];
  expect(initialCaptures).toHaveLength(1);
  expect(initialCaptures[0].deviceId).toBe("fake-back");

  await app.press("label:Format");
  await app.press("1280×720 · 15–60 fps");
  await app.waitUntil(() => app.texts("id:geometry-summary").some((t) => t.includes("1280×720")));
  let captures = (await app.fake(FAKE, "activeCaptures")) as ActiveCaptureSnapshot[];
  expect(captures[0].format).toEqual({ width: 1280, height: 720, minFps: 15, maxFps: 60 });
  expect(captures[0].fps).toBe(60);

  await app.press("id:zoom-stops-overlay >> label:Zoom 2×");
  await app.waitFor("text:2× · 0.0 EV");
  captures = (await app.fake(FAKE, "activeCaptures")) as ActiveCaptureSnapshot[];
  expect(captures[0].zoom).toBe(2);

  await app.drag("label:Zoom", { x: 80 });
  await app.waitUntil(() => !app.texts("id:telemetry-pill").includes("2× · 0.0 EV"));
  captures = (await app.fake(FAKE, "activeCaptures")) as ActiveCaptureSnapshot[];
  expect(captures[0].zoom).toBeGreaterThan(2);

  await app.press("id:zoom-stops-overlay >> label:Zoom 2×");
  await app.waitFor("text:2× · 0.0 EV");

  await app.press("id:torch-toggle-btn");
  await app.waitFor("text:Torch On");
  captures = (await app.fake(FAKE, "activeCaptures")) as ActiveCaptureSnapshot[];
  expect(captures[0].torch).toBe("on");
  expect(captures[0].torchLevel).toBe(1);

  await app.drag("label:Torch Level", { x: -80 });
  await app.waitUntil(() => !app.texts("id:desktop-inspector").includes("100%"));
  captures = (await app.fake(FAKE, "activeCaptures")) as ActiveCaptureSnapshot[];
  expect(captures[0].torchLevel).toBeLessThan(1);

  await app.drag("label:Exposure Bias", { x: 80 });
  await app.waitUntil(() => !app.texts("id:telemetry-pill").includes("2× · 0.0 EV"));
  captures = (await app.fake(FAKE, "activeCaptures")) as ActiveCaptureSnapshot[];
  expect(captures[0].exposureBias).toBeGreaterThan(0);

  await app.press("id:camera-view-tap-surface", { position: { x: 200, y: 180 } });
  await app.waitFor("id:focus-reticle");
  captures = (await app.fake(FAKE, "activeCaptures")) as ActiveCaptureSnapshot[];
  expect(captures[0].focusPoint).not.toBeNull();
  expect(captures[0].exposurePoint).not.toBeNull();

  await app.press("id:focus-lock-btn");
  await app.waitFor("text:AF Locked");
  await app.press("id:exposure-lock-btn");
  await app.waitFor("text:AE Locked");
  captures = (await app.fake(FAKE, "activeCaptures")) as ActiveCaptureSnapshot[];
  expect(captures[0].focusMode).toBe("locked");
  expect(captures[0].exposureMode).toBe("locked");

  await app.press("label:Stabilization cinematic");
  captures = (await app.fake(FAKE, "activeCaptures")) as ActiveCaptureSnapshot[];
  expect(captures[0].stabilization).toBe("cinematic");

  await app.press("label:Fit contain");
  await app.press("label:Mirror on");
  await app.waitUntil(() => app.texts("id:geometry-summary").some((t) => t.includes("contain · mirrored")));
  const previews = (await app.fake(FAKE, "attachedPreviews")) as AttachedPreviewSnapshot[];
  expect(previews).toHaveLength(1);
  expect(previews[0].fit).toBe("contain");
  expect(previews[0].mirrored).toBe(true);

  await app.press("id:pause-toggle-btn");
  await app.waitFor("id:paused-banner");
  captures = (await app.fake(FAKE, "activeCaptures")) as ActiveCaptureSnapshot[];
  expect(captures[0].paused).toBe(true);

  await app.press("id:resume-banner-btn");
  await app.waitFor("id:paused-banner", { state: "gone" });
  captures = (await app.fake(FAKE, "activeCaptures")) as ActiveCaptureSnapshot[];
  expect(captures[0].paused).toBe(false);

  await app.fake(FAKE, "plugDevice", [
    {
      id: "usb-webcam",
      label: "USB Studio Cam",
      facing: "external",
      lens: "external",
      isDefault: false,
      hasTorch: false,
      supportsTorchLevel: false,
      minZoom: 1,
      maxZoom: 3,
      opticalZoomSwitchFactors: [],
      supportsFocusPoint: false,
      supportsExposurePoint: false,
      exposureBiasRange: null,
      supportsStabilization: false,
      formats: [{ width: 1920, height: 1080, minFps: 30, maxFps: 30 }],
    },
  ]);

  await app.press("label:Camera");
  await app.press("USB Studio Cam (external · external)");
  await app.waitFor("text:USB Studio Cam");
  captures = (await app.fake(FAKE, "activeCaptures")) as ActiveCaptureSnapshot[];
  expect(captures[0].deviceId).toBe("usb-webcam");

  await app.fake(FAKE, "unplugDevice", ["usb-webcam"]);
  await app.waitFor("id:error-banner");
  await app.waitFor("text:Camera disconnected (ENOENT)");
});

test("mobile layout opens controls sheet, switches camera, and recovers from interruption and busy errors", async () => {
  const app = await open("./App.tsx", { platform: "ios", width: 390, height: 844 });
  await app.waitFor("text:Camera Access Needed");
  await app.press("Allow Camera");
  await app.waitFor("id:open-controls-btn");
  expect(app.shows("id:desktop-inspector")).toBe(false);

  await app.press("id:open-controls-btn");
  await app.waitFor("text:Camera Controls");
  await app.press("label:Fit contain");
  await app.waitUntil(() => app.texts("id:geometry-summary").some((t) => t.includes("contain")));
  await app.back();
  await app.waitFor("text:Camera Controls", { state: "gone" });

  await app.press("id:switch-camera-btn");
  await app.waitFor("text:Fake Front Camera");
  const captures = (await app.fake(FAKE, "activeCaptures")) as ActiveCaptureSnapshot[];
  expect(captures[0].deviceId).toBe("fake-front");

  await app.press("id:camera-view-tap-surface", { position: { x: 195, y: 360 } });
  await app.waitFor("text:Control unsupported (ERR_UNSUPPORTED)");
  await app.press("id:error-action-btn");
  await app.waitFor("id:error-banner", { state: "gone" });

  await app.setLifecycle("background");
  await app.waitFor("id:interrupted-banner");
  await app.waitFor("text:Session Interrupted");
  await app.setLifecycle("active");
  await app.waitFor("id:interrupted-banner", { state: "gone" });

  await app.fake(FAKE, "injectSessionError", [
    "fake-front",
    { kind: "busy", message: "camera taken by another app" },
  ]);
  await app.waitFor("text:Camera in use (EBUSY)");
});

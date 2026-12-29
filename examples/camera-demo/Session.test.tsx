import { expect, open, test } from "nsh/test";

const FAKE = "nsh-camera-kit/camera";

test("CameraSession start enforces ADR 0006 authorization errors without prompting", async () => {
  const app = await open("./SessionHarness.tsx");
  await app.waitFor(
    "text:snap:state=idle|dev=none|fmt=none|zoom=1|torch=off:0|ev=0|focus=continuousAuto@none|exp=continuousAuto@none|stab=off",
  );

  await app.press("id:start-btn");
  await app.waitFor("text:action:start:Error:EACCES:notDetermined");
  expect(await app.fake(FAKE, "authorizationRequestCount")).toBe(0);

  await app.fake(FAKE, "setAuthorization", ["denied"]);
  await app.press("id:start-btn");
  await app.waitFor("text:action:start:Error:EACCES:denied");
  expect(await app.fake(FAKE, "authorizationRequestCount")).toBe(0);

  await app.fake(FAKE, "setAuthorization", ["undeclared"]);
  await app.press("id:start-btn");
  await app.waitFor("text:action:start:Error:ERR_PERMISSION_UNDECLARED:undeclared");
  expect(await app.fake(FAKE, "authorizationRequestCount")).toBe(0);

  await app.fake(FAKE, "setAuthorization", ["granted"]);
  await app.fake(FAKE, "setAvailable", [false]);
  await app.press("id:start-btn");
  await app.waitFor(
    "text:action:start:Error:ERR_FEATURE_UNAVAILABLE_ON_PLATFORM:unavailable",
  );

  await app.fake(FAKE, "setAvailable", [true]);
  await app.press("id:start-missing-btn");
  await app.waitFor("text:action:start-missing:Error:ENOENT:deviceNotFound");
  expect(await app.fake(FAKE, "authorizationRequestCount")).toBe(0);
  expect(await app.fake(FAKE, "activeCaptures")).toEqual([]);
});

test("CameraSession covers lifecycle, explicit format, switchDevice, idempotent close, and dispose", async () => {
  const app = await open("./SessionHarness.tsx");
  await app.waitFor("text:action:ready");
  await app.fake(FAKE, "setAuthorization", ["granted"]);

  await app.press("id:start-btn");
  await app.waitFor("text:action:start:ok");
  await app.waitFor(
    "text:snap:state=running|dev=fake-back|fmt=1280x720@15-60|zoom=1|torch=off:0|ev=0|focus=continuousAuto@none|exp=continuousAuto@none|stab=off",
  );
  expect(await app.fake(FAKE, "activeCaptures")).toEqual([
    {
      deviceId: "fake-back",
      format: { width: 1280, height: 720, minFps: 15, maxFps: 60 },
      fps: 60,
      paused: false,
      zoom: 1,
      torch: "off",
      torchLevel: 0,
      exposureBias: 0,
      focusMode: "continuousAuto",
      exposureMode: "continuousAuto",
      focusPoint: null,
      exposurePoint: null,
      stabilization: "off",
      pixelFormat: null,
    },
  ]);

  await app.press("id:pause-btn");
  await app.waitFor("text:action:pause:ok");
  await app.waitFor(
    "text:snap:state=paused|dev=fake-back|fmt=1280x720@15-60|zoom=1|torch=off:0|ev=0|focus=continuousAuto@none|exp=continuousAuto@none|stab=off",
  );
  expect(await app.fake(FAKE, "activeCaptures")).toEqual([
    {
      deviceId: "fake-back",
      format: { width: 1280, height: 720, minFps: 15, maxFps: 60 },
      fps: 60,
      paused: true,
      zoom: 1,
      torch: "off",
      torchLevel: 0,
      exposureBias: 0,
      focusMode: "continuousAuto",
      exposureMode: "continuousAuto",
      focusPoint: null,
      exposurePoint: null,
      stabilization: "off",
      pixelFormat: null,
    },
  ]);

  await app.press("id:resume-btn");
  await app.waitFor("text:action:resume:ok");
  await app.waitFor(
    "text:snap:state=running|dev=fake-back|fmt=1280x720@15-60|zoom=1|torch=off:0|ev=0|focus=continuousAuto@none|exp=continuousAuto@none|stab=off",
  );

  await app.press("id:config-explicit-btn");
  await app.waitFor("text:action:configure-explicit:ok");
  await app.waitFor(
    "text:snap:state=running|dev=fake-back|fmt=1920x1080@15-30|zoom=1|torch=off:0|ev=0|focus=continuousAuto@none|exp=continuousAuto@none|stab=off",
  );
  expect(await app.fake(FAKE, "activeCaptures")).toEqual([
    {
      deviceId: "fake-back",
      format: { width: 1920, height: 1080, minFps: 15, maxFps: 30 },
      fps: 24,
      paused: false,
      zoom: 1,
      torch: "off",
      torchLevel: 0,
      exposureBias: 0,
      focusMode: "continuousAuto",
      exposureMode: "continuousAuto",
      focusPoint: null,
      exposurePoint: null,
      stabilization: "off",
      pixelFormat: null,
    },
  ]);

  await app.press("id:config-bad-btn");
  await app.waitFor("text:action:configure-bad:Error:ERR_UNSUPPORTED:unsupported");

  await app.press("id:switch-missing-btn");
  await app.waitFor("text:action:switch-missing:Error:ENOENT:deviceNotFound");

  await app.press("id:switch-front-btn");
  await app.waitFor("text:action:switch-front:ok");
  await app.waitFor(
    "text:snap:state=running|dev=fake-front|fmt=1280x720@15-30|zoom=1|torch=off:0|ev=0|focus=continuousAuto@none|exp=continuousAuto@none|stab=off",
  );

  await app.press("id:stop-btn");
  await app.waitFor("text:action:stop:ok");
  await app.waitFor(
    "text:snap:state=idle|dev=none|fmt=none|zoom=1|torch=off:0|ev=0|focus=continuousAuto@none|exp=continuousAuto@none|stab=off",
  );
  expect(await app.fake(FAKE, "activeCaptures")).toEqual([]);

  await app.press("id:dispose-btn");
  await app.waitFor("text:action:dispose:running|TypeError:NO_CODE:noKind|TypeError:NO_CODE:noKind");
  expect(await app.fake(FAKE, "activeCaptures")).toEqual([]);

  await app.press("id:close-btn");
  await app.waitFor("text:action:close:ok");
  await app.waitFor(
    "text:snap:state=closed|dev=none|fmt=none|zoom=1|torch=off:0|ev=0|focus=continuousAuto@none|exp=continuousAuto@none|stab=off",
  );
  await app.waitFor(
    "text:states:idle->starting,starting->running,running->paused,paused->running,running->idle,idle->closed",
  );

  await app.press("id:start-btn");
  await app.waitFor("text:action:start:Error:EIO:io");
});

test("CameraSession enforces EBUSY across competing sessions and surfaces ENOENT on unplug", async () => {
  const app = await open("./SessionHarness.tsx");
  await app.waitFor("text:action:ready");
  await app.fake(FAKE, "setAuthorization", ["granted"]);

  await app.press("id:start-btn");
  await app.waitFor("text:action:start:ok");

  await app.press("id:start-competitor-btn");
  await app.waitFor("text:action:competitor:Error:EBUSY:busy");
  expect(await app.fake(FAKE, "activeCaptures")).toHaveLength(1);

  await app.fake(FAKE, "unplugDevice", ["fake-back"]);
  await app.waitFor("text:errors:ENOENT:deviceNotFound");
  await app.waitFor(
    "text:snap:state=idle|dev=none|fmt=none|zoom=1|torch=off:0|ev=0|focus=continuousAuto@none|exp=continuousAuto@none|stab=off",
  );
  expect(await app.fake(FAKE, "activeCaptures")).toEqual([]);

  await app.fake(FAKE, "plugDevice", [
    {
      id: "fake-back",
      label: "Replugged Back",
      facing: "back",
      lens: "wide",
      isDefault: true,
      hasTorch: true,
      supportsTorchLevel: true,
      minZoom: 1,
      maxZoom: 8,
      opticalZoomSwitchFactors: [],
      supportsFocusPoint: true,
      supportsExposurePoint: true,
      exposureBiasRange: { min: -2, max: 2 },
      supportsStabilization: true,
      formats: [{ width: 1920, height: 1080, minFps: 15, maxFps: 30 }],
    },
  ]);

  await app.press("id:start-competitor-btn");
  await app.waitFor("text:action:competitor:ok");
  await app.press("id:stop-competitor-btn");
  await app.waitFor("text:action:stop-competitor:ok");
});

test("CameraSession honors pauseInBackground true vs false and unsubscribe stops events", async () => {
  const app = await open("./SessionHarness.tsx", { platform: "macos" });
  await app.waitFor("text:action:ready");
  await app.fake(FAKE, "setAuthorization", ["granted"]);

  await app.press("id:start-btn");
  await app.waitFor("text:action:start:ok");
  await app.press("id:start-keepalive-btn");
  await app.waitFor("text:keepalive:running");
  expect(await app.fake(FAKE, "activeCaptures")).toHaveLength(2);

  await app.setLifecycle("background");
  await app.waitFor("text:interrupts:true:background");
  await app.waitFor(
    "text:snap:state=interrupted|dev=fake-back|fmt=1280x720@15-60|zoom=1|torch=off:0|ev=0|focus=continuousAuto@none|exp=continuousAuto@none|stab=off",
  );
  expect(app.shows("text:keepalive:running")).toBe(true);
  expect(await app.fake(FAKE, "activeCaptures")).toEqual([
    {
      deviceId: "fake-front",
      format: { width: 1280, height: 720, minFps: 15, maxFps: 30 },
      fps: 30,
      paused: false,
      zoom: 1,
      torch: "off",
      torchLevel: 0,
      exposureBias: 0,
      focusMode: "continuousAuto",
      exposureMode: "continuousAuto",
      focusPoint: null,
      exposurePoint: null,
      stabilization: "off",
      pixelFormat: null,
    },
  ]);

  await app.setLifecycle("active");
  await app.waitFor("text:interrupts:true:background,false:background");
  await app.waitFor(
    "text:snap:state=running|dev=fake-back|fmt=1280x720@15-60|zoom=1|torch=off:0|ev=0|focus=continuousAuto@none|exp=continuousAuto@none|stab=off",
  );
  expect(await app.fake(FAKE, "activeCaptures")).toHaveLength(2);

  await app.press("id:unsub-state-btn");
  await app.waitFor("text:action:unsub-state:ok");
  await app.press("id:stop-btn");
  await app.waitFor("text:action:stop:ok");
  expect(
    app.shows("text:states:idle->starting,starting->running,running->interrupted,interrupted->running"),
  ).toBe(true);
});

test("CameraSession discards stale deferred start on stop and rejects on web", async () => {
  const app = await open("./SessionHarness.tsx");
  await app.waitFor("text:action:ready");
  await app.fake(FAKE, "setAuthorization", ["granted"]);
  await app.fake(FAKE, "setDeferStarts", [true]);

  await app.press("id:start-btn");
  await app.waitFor("text:states:idle->starting");
  expect(await app.fake(FAKE, "pendingStartCount")).toBe(1);

  await app.press("id:stop-btn");
  await app.waitFor("text:action:stop:ok");
  expect(await app.fake(FAKE, "completeNextStart")).toBe(true);
  await app.waitFor("text:action:start:Error:EIO:io");
  expect(await app.fake(FAKE, "activeCaptures")).toEqual([]);

  const webApp = await open("./SessionHarness.tsx", { platform: "web" });
  await webApp.waitFor("text:action:ready");
  await webApp.press("id:start-btn");
  await webApp.waitFor(
    "text:action:start:Error:ERR_FEATURE_UNAVAILABLE_ON_PLATFORM:unavailable",
  );
});

test("CameraSession runtime controls clamp, validate coords, fail with ERR_UNSUPPORTED, persist across pause/resume, and emit controls events", async () => {
  const app = await open("./SessionHarness.tsx");
  await app.waitFor("text:action:ready");
  await app.fake(FAKE, "setAuthorization", ["granted"]);

  await app.press("id:start-btn");
  await app.waitFor("text:action:start:ok");

  await app.press("id:zoom-high-btn");
  await app.waitFor("text:action:zoom-high:8");
  await app.press("id:zoom-low-btn");
  await app.waitFor("text:action:zoom-low:1");
  await app.press("id:zoom-high-btn");
  await app.waitFor("text:action:zoom-high:8");

  await app.press("id:ev-high-btn");
  await app.waitFor("text:action:ev-high:2");

  await app.press("id:torch-on-btn");
  await app.waitFor("text:action:torch-on:ok");
  await app.press("id:torch-level-btn");
  await app.waitFor("text:action:torch-level:0.4");

  await app.press("id:focus-at-btn");
  await app.waitFor("text:action:focus-at:ok");
  await app.press("id:focus-lock-btn");
  await app.waitFor("text:action:focus-lock:ok");

  await app.press("id:expose-at-btn");
  await app.waitFor("text:action:expose-at:ok");
  await app.press("id:expose-lock-btn");
  await app.waitFor("text:action:expose-lock:ok");

  await app.press("id:focus-bad-btn");
  await app.waitFor("text:action:focus-bad:Error:EINVAL:invalidArgument");
  await app.press("id:expose-bad-btn");
  await app.waitFor("text:action:expose-bad:Error:EINVAL:invalidArgument");

  await app.press("id:config-stab-btn");
  await app.waitFor("text:action:config-stab-cinematic:ok");
  await app.waitFor(
    "text:snap:state=running|dev=fake-back|fmt=1920x1080@15-30|zoom=8|torch=on:0.4|ev=2|focus=locked@0.25,0.75|exp=locked@0.4,0.6|stab=cinematic",
  );
  await app.waitFor(
    "text:controls:z=8/t=off:0/ev=0/f=continuousAuto/e=continuousAuto/s=off,z=1/t=off:0/ev=0/f=continuousAuto/e=continuousAuto/s=off,z=8/t=off:0/ev=0/f=continuousAuto/e=continuousAuto/s=off,z=8/t=off:0/ev=2/f=continuousAuto/e=continuousAuto/s=off,z=8/t=on:1/ev=2/f=continuousAuto/e=continuousAuto/s=off,z=8/t=on:0.4/ev=2/f=continuousAuto/e=continuousAuto/s=off,z=8/t=on:0.4/ev=2/f=continuousAuto/e=continuousAuto/s=off,z=8/t=on:0.4/ev=2/f=locked/e=continuousAuto/s=off,z=8/t=on:0.4/ev=2/f=locked/e=continuousAuto/s=off,z=8/t=on:0.4/ev=2/f=locked/e=locked/s=off,z=8/t=on:0.4/ev=2/f=locked/e=locked/s=cinematic",
  );

  await app.press("id:pause-btn");
  await app.waitFor("text:action:pause:ok");
  await app.waitFor(
    "text:snap:state=paused|dev=fake-back|fmt=1920x1080@15-30|zoom=8|torch=on:0.4|ev=2|focus=locked@0.25,0.75|exp=locked@0.4,0.6|stab=cinematic",
  );

  await app.press("id:resume-btn");
  await app.waitFor("text:action:resume:ok");
  await app.waitFor(
    "text:snap:state=running|dev=fake-back|fmt=1920x1080@15-30|zoom=8|torch=on:0.4|ev=2|focus=locked@0.25,0.75|exp=locked@0.4,0.6|stab=cinematic",
  );

  await app.press("id:torch-level-zero-btn");
  await app.waitFor("text:action:torch-level-zero:0");
  await app.press("id:focus-auto-btn");
  await app.waitFor("text:action:focus-auto:ok");
  await app.waitFor(
    "text:snap:state=running|dev=fake-back|fmt=1920x1080@15-30|zoom=8|torch=off:0|ev=2|focus=continuousAuto@none|exp=locked@0.4,0.6|stab=cinematic",
  );

  await app.press("id:switch-front-btn");
  await app.waitFor("text:action:switch-front:ok");
  await app.waitFor(
    "text:snap:state=running|dev=fake-front|fmt=1280x720@15-30|zoom=2|torch=off:0|ev=2|focus=continuousAuto@none|exp=locked@0.4,0.6|stab=off",
  );

  await app.press("id:torch-on-btn");
  await app.waitFor("text:action:torch-on:Error:ERR_UNSUPPORTED:unsupported");
  await app.press("id:torch-level-btn");
  await app.waitFor("text:action:torch-level:Error:ERR_UNSUPPORTED:unsupported");
  await app.press("id:focus-at-btn");
  await app.waitFor("text:action:focus-at:Error:ERR_UNSUPPORTED:unsupported");

  await app.fake(FAKE, "plugDevice", [
    {
      id: "fake-front",
      label: "Bare Front",
      facing: "front",
      lens: "wide",
      isDefault: false,
      hasTorch: false,
      supportsTorchLevel: false,
      minZoom: 1,
      maxZoom: 2,
      opticalZoomSwitchFactors: [],
      supportsFocusPoint: false,
      supportsExposurePoint: false,
      exposureBiasRange: null,
      supportsStabilization: false,
      formats: [{ width: 1280, height: 720, minFps: 15, maxFps: 30 }],
    },
  ]);

  await app.waitFor(
    "text:snap:state=running|dev=fake-front|fmt=1280x720@15-30|zoom=2|torch=off:0|ev=0|focus=continuousAuto@none|exp=locked@none|stab=off",
  );
  await app.press("id:expose-at-btn");
  await app.waitFor("text:action:expose-at:Error:ERR_UNSUPPORTED:unsupported");
  await app.press("id:ev-high-btn");
  await app.waitFor("text:action:ev-high:Error:ERR_UNSUPPORTED:unsupported");
});

test("Fake Camera pushFrame lends frames only to running sessions of the device and validates planes", async () => {
  const app = await open("./SessionHarness.tsx");
  await app.waitFor("text:action:ready");
  const frame = {
    width: 3,
    height: 2,
    pixelFormat: "yuv420",
    planes: [
      { data: [16, 32, 48, 0, 64, 80, 96], rowStride: 4, pixelStride: 1 },
      { data: [128, 0, 128], rowStride: 4, pixelStride: 2 },
      { data: [128, 0, 128], rowStride: 4, pixelStride: 2 },
    ],
    colorRange: "full",
    rotation: "clockwise270",
    timestampNanos: 33_000_000,
  };

  expect(await app.fake(FAKE, "pushFrame", ["fake-back", frame])).toBe(0);

  await app.fake(FAKE, "setAuthorization", ["granted"]);
  await app.press("id:start-btn");
  await app.waitFor("text:action:start:ok");
  expect(await app.fake(FAKE, "pushFrame", ["fake-back", frame])).toBe(1);
  expect(await app.fake(FAKE, "pushFrame", ["fake-front", frame])).toBe(0);

  await app.press("id:start-competitor-btn");
  await app.waitFor("text:action:competitor:Error:EBUSY:busy");
  expect(await app.fake(FAKE, "pushFrame", ["fake-back", frame])).toBe(1);

  await app.press("id:pause-btn");
  await app.waitFor("text:action:pause:ok");
  expect(await app.fake(FAKE, "pushFrame", ["fake-back", frame])).toBe(0);

  await app.press("id:resume-btn");
  await app.waitFor("text:action:resume:ok");
  expect(await app.fake(FAKE, "pushFrame", ["fake-back", frame])).toBe(1);

  await app.fake(FAKE, "injectInterruption", ["system"]);
  await app.waitFor("text:interrupts:true:system");
  expect(await app.fake(FAKE, "pushFrame", ["fake-back", frame])).toBe(0);
  await app.fake(FAKE, "endInterruption", ["system"]);
  await app.waitFor("text:interrupts:true:system,false:system");
  expect(await app.fake(FAKE, "pushFrame", ["fake-back", frame])).toBe(1);

  await expect(
    app.fake(FAKE, "pushFrame", ["fake-back", { ...frame, planes: frame.planes.slice(0, 2) }]),
  ).rejects.toThrow("pushFrame");
  await expect(
    app.fake(FAKE, "pushFrame", [
      "fake-back",
      { ...frame, planes: [{ data: [1, 2], rowStride: 4, pixelStride: 1 }, ...frame.planes.slice(1)] },
    ]),
  ).rejects.toThrow("pushFrame");

  await app.press("id:stop-btn");
  await app.waitFor("text:action:stop:ok");
  expect(await app.fake(FAKE, "pushFrame", ["fake-back", frame])).toBe(0);
});

test("CameraSession applies switchDevice accepted during a system interruption on recovery", async () => {
  const app = await open("./SessionHarness.tsx");
  await app.waitFor("text:action:ready");
  await app.fake(FAKE, "setAuthorization", ["granted"]);

  const frame = {
    width: 2,
    height: 2,
    pixelFormat: "bgra",
    planes: [{ data: new Array(16).fill(12), rowStride: 8, pixelStride: 4 }],
  };

  await app.press("id:start-btn");
  await app.waitFor("text:action:start:ok");
  await app.waitFor(
    "text:snap:state=running|dev=fake-back|fmt=1280x720@15-60|zoom=1|torch=off:0|ev=0|focus=continuousAuto@none|exp=continuousAuto@none|stab=off",
  );

  await app.fake(FAKE, "injectInterruption", ["system"]);
  await app.waitFor("text:interrupts:true:system");
  await app.press("id:switch-front-btn");
  await app.waitFor("text:action:switch-front:ok");

  await app.fake(FAKE, "endInterruption", ["system"]);
  await app.waitFor("text:interrupts:true:system,false:system");
  await app.waitFor(
    "text:snap:state=running|dev=fake-front|fmt=1280x720@15-30|zoom=1|torch=off:0|ev=0|focus=continuousAuto@none|exp=continuousAuto@none|stab=off",
  );
  const runningCaptures = (await app.fake(FAKE, "activeCaptures")) as Array<{
    deviceId: string;
    paused: boolean;
  }>;
  expect(runningCaptures).toHaveLength(1);
  expect(runningCaptures[0].deviceId).toBe("fake-front");
  expect(runningCaptures[0].paused).toBe(false);
  expect(await app.fake(FAKE, "pushFrame", ["fake-back", frame])).toBe(0);
  expect(await app.fake(FAKE, "pushFrame", ["fake-front", frame])).toBe(1);

  await app.press("id:pause-btn");
  await app.waitFor("text:action:pause:ok");
  await app.fake(FAKE, "injectInterruption", ["system"]);
  await app.waitFor("text:interrupts:true:system,false:system,true:system");
  await app.press("id:switch-back-btn");
  await app.waitFor("text:action:switch-back:ok");

  await app.fake(FAKE, "endInterruption", ["system"]);
  await app.waitFor("text:interrupts:true:system,false:system,true:system,false:system");
  await app.waitFor(
    "text:snap:state=paused|dev=fake-back|fmt=1280x720@15-60|zoom=1|torch=off:0|ev=0|focus=continuousAuto@none|exp=continuousAuto@none|stab=off",
  );
  const pausedCaptures = (await app.fake(FAKE, "activeCaptures")) as Array<{
    deviceId: string;
    paused: boolean;
  }>;
  expect(pausedCaptures).toHaveLength(1);
  expect(pausedCaptures[0].deviceId).toBe("fake-back");
  expect(pausedCaptures[0].paused).toBe(true);
  expect(await app.fake(FAKE, "pushFrame", ["fake-back", frame])).toBe(0);

  await app.press("id:resume-btn");
  await app.waitFor("text:action:resume:ok");
  expect(await app.fake(FAKE, "pushFrame", ["fake-back", frame])).toBe(1);
});

test("CameraSession preserves controls snapshots and exact event counts across pause, resume, background restore, switch, hotplug, and stop", async () => {
  const app = await open("./SessionHarness.tsx", { platform: "macos" });
  await app.waitFor("text:action:ready");
  await app.fake(FAKE, "setAuthorization", ["granted"]);

  await app.press("id:start-btn");
  await app.waitFor("text:action:start:ok");
  await app.waitFor("text:controls-count:0");

  await app.press("id:zoom-high-btn");
  await app.waitFor("text:action:zoom-high:8");
  await app.press("id:torch-level-btn");
  await app.waitFor("text:action:torch-level:0.4");
  await app.press("id:ev-high-btn");
  await app.waitFor("text:action:ev-high:2");
  await app.press("id:focus-at-btn");
  await app.waitFor("text:action:focus-at:ok");
  await app.press("id:focus-lock-btn");
  await app.waitFor("text:action:focus-lock:ok");
  await app.press("id:expose-at-btn");
  await app.waitFor("text:action:expose-at:ok");
  await app.press("id:expose-lock-btn");
  await app.waitFor("text:action:expose-lock:ok");
  await app.press("id:config-stab-btn");
  await app.waitFor("text:action:config-stab-cinematic:ok");
  await app.waitFor("text:controls-count:8");

  await app.press("id:config-stab-btn");
  await app.waitFor("text:action:config-stab-cinematic:ok");
  await app.waitFor("text:controls-count:8");

  await app.press("id:pause-btn");
  await app.waitFor("text:action:pause:ok");
  await app.waitFor("text:controls-count:8");
  await app.waitFor(
    "text:snap:state=paused|dev=fake-back|fmt=1920x1080@15-30|zoom=8|torch=on:0.4|ev=2|focus=locked@0.25,0.75|exp=locked@0.4,0.6|stab=cinematic",
  );

  await app.press("id:resume-btn");
  await app.waitFor("text:action:resume:ok");
  await app.waitFor("text:controls-count:8");

  await app.setLifecycle("background");
  await app.waitFor("text:interrupts:true:background");
  await app.waitFor("text:controls-count:8");
  expect(await app.fake(FAKE, "activeCaptures")).toEqual([]);

  await app.setLifecycle("active");
  await app.waitFor("text:interrupts:true:background,false:background");
  await app.waitFor("text:controls-count:8");
  expect(await app.fake(FAKE, "activeCaptures")).toEqual([
    {
      deviceId: "fake-back",
      format: { width: 1920, height: 1080, minFps: 15, maxFps: 30 },
      fps: 30,
      paused: false,
      zoom: 8,
      torch: "on",
      torchLevel: 0.4,
      exposureBias: 2,
      focusMode: "locked",
      exposureMode: "locked",
      focusPoint: { x: 0.25, y: 0.75 },
      exposurePoint: { x: 0.4, y: 0.6 },
      stabilization: "cinematic",
      pixelFormat: null,
    },
  ]);

  await app.press("id:switch-front-btn");
  await app.waitFor("text:action:switch-front:ok");
  await app.waitFor("text:controls-count:9");
  await app.waitFor(
    "text:snap:state=running|dev=fake-front|fmt=1280x720@15-30|zoom=2|torch=off:0|ev=2|focus=locked@none|exp=locked@0.4,0.6|stab=off",
  );
  expect(await app.fake(FAKE, "activeCaptures")).toEqual([
    {
      deviceId: "fake-front",
      format: { width: 1280, height: 720, minFps: 15, maxFps: 30 },
      fps: 30,
      paused: false,
      zoom: 2,
      torch: "off",
      torchLevel: 0,
      exposureBias: 2,
      focusMode: "locked",
      exposureMode: "locked",
      focusPoint: null,
      exposurePoint: { x: 0.4, y: 0.6 },
      stabilization: "off",
      pixelFormat: null,
    },
  ]);

  await app.fake(FAKE, "plugDevice", [
    {
      id: "fake-front",
      label: "Bare Front",
      facing: "front",
      lens: "wide",
      isDefault: false,
      hasTorch: false,
      supportsTorchLevel: false,
      minZoom: 1,
      maxZoom: 2,
      opticalZoomSwitchFactors: [],
      supportsFocusPoint: false,
      supportsExposurePoint: false,
      exposureBiasRange: null,
      supportsStabilization: false,
      formats: [{ width: 1280, height: 720, minFps: 15, maxFps: 30 }],
    },
  ]);
  await app.waitFor("text:controls-count:10");
  await app.waitFor(
    "text:snap:state=running|dev=fake-front|fmt=1280x720@15-30|zoom=2|torch=off:0|ev=0|focus=locked@none|exp=locked@none|stab=off",
  );

  await app.fake(FAKE, "plugDevice", [
    {
      id: "fake-front",
      label: "Bare Front Renamed",
      facing: "front",
      lens: "wide",
      isDefault: false,
      hasTorch: false,
      supportsTorchLevel: false,
      minZoom: 1,
      maxZoom: 2,
      opticalZoomSwitchFactors: [],
      supportsFocusPoint: false,
      supportsExposurePoint: false,
      exposureBiasRange: null,
      supportsStabilization: false,
      formats: [{ width: 1280, height: 720, minFps: 15, maxFps: 30 }],
    },
  ]);
  await app.waitFor("text:controls-count:10");

  await app.press("id:stop-btn");
  await app.waitFor("text:action:stop:ok");
  await app.waitFor("text:controls-count:11");
  await app.waitFor(
    "text:snap:state=idle|dev=none|fmt=none|zoom=1|torch=off:0|ev=0|focus=continuousAuto@none|exp=continuousAuto@none|stab=off",
  );

  await app.press("id:stop-btn");
  await app.waitFor("text:action:stop:ok");
  await app.waitFor("text:controls-count:11");
});

test("CameraSession preserves cross-kind event order, supports re-entrant unsubscribe, and suppresses events after dispose", async () => {
  const app = await open("./SessionHarness.tsx");
  await app.waitFor("text:action:ready");
  await app.fake(FAKE, "setAuthorization", ["granted"]);

  await app.press("id:start-btn");
  await app.waitFor("text:action:start:ok");
  await app.press("id:zoom-high-btn");
  await app.waitFor("text:action:zoom-high:8");

  await app.fake(FAKE, "injectInterruption", ["system"]);
  await app.waitFor("text:interrupts:true:system");
  await app.fake(FAKE, "endInterruption", ["system"]);
  await app.waitFor("text:interrupts:true:system,false:system");

  await app.fake(FAKE, "unplugDevice", ["fake-back"]);
  await app.waitFor(
    "text:ordered:s:idle->starting,s:starting->running,c:z=8,s:running->interrupted,i:true:system,s:interrupted->running,i:false:system,s:running->idle,c:z=1,e:ENOENT:deviceNotFound",
  );
  expect(
    app.shows(
      "text:states:idle->starting,starting->running,running->interrupted,interrupted->running,running->idle",
    ),
  ).toBe(true);
  expect(app.shows("text:interrupts:true:system,false:system")).toBe(true);
  expect(app.shows("text:controls-count:2")).toBe(true);
  expect(app.shows("text:errors:ENOENT:deviceNotFound")).toBe(true);

  await app.press("id:test-reentrant-btn");
  await app.waitFor("text:reentrant:self=1|sib2=no|stateAfter=0|seen=1.5@running:1.5");

  await app.press("id:test-dispose-events-btn");
  await app.waitFor("text:dispose-events:first=0|second=0");
});

test("CameraSession preserves snapshots and event order across failed start recovery, repeated calls, warm resume via start, and close during deferred start", async () => {
  const app = await open("./SessionHarness.tsx");
  await app.waitFor("text:action:ready");
  await app.fake(FAKE, "setAuthorization", ["granted"]);

  const frame = {
    width: 2,
    height: 2,
    pixelFormat: "bgra",
    planes: [{ data: new Array(16).fill(18), rowStride: 8, pixelStride: 4 }],
  };

  await app.press("id:stop-btn");
  await app.waitFor("text:action:stop:ok");
  await app.press("id:pause-btn");
  await app.waitFor("text:action:pause:Error:EIO:io");
  await app.press("id:resume-btn");
  await app.waitFor("text:action:resume:Error:EIO:io");
  expect(app.shows("text:states:none")).toBe(true);

  await app.fake(FAKE, "setStartError", [{ kind: "io", message: "transient open error" }]);
  await app.press("id:start-btn");
  await app.waitFor("text:action:start:Error:EIO:io");
  await app.waitFor("text:states:idle->starting,starting->idle");
  await app.waitFor("text:errors:EIO:io");
  await app.waitFor(
    "text:snap:state=idle|dev=none|fmt=none|zoom=1|torch=off:0|ev=0|focus=continuousAuto@none|exp=continuousAuto@none|stab=off",
  );
  expect(await app.fake(FAKE, "activeCaptures")).toEqual([]);

  await app.fake(FAKE, "setStartError", [null]);
  await app.press("id:start-btn");
  await app.waitFor("text:action:start:ok");
  await app.waitFor(
    "text:snap:state=running|dev=fake-back|fmt=1280x720@15-60|zoom=1|torch=off:0|ev=0|focus=continuousAuto@none|exp=continuousAuto@none|stab=off",
  );
  expect(await app.fake(FAKE, "captureStartCount")).toBe(1);
  expect(await app.fake(FAKE, "pushFrame", ["fake-back", frame])).toBe(1);

  await app.press("id:start-btn");
  await app.waitFor("text:action:start:ok");
  await app.press("id:resume-btn");
  await app.waitFor("text:action:resume:ok");
  expect(await app.fake(FAKE, "captureStartCount")).toBe(1);

  await app.press("id:pause-btn");
  await app.waitFor("text:action:pause:ok");
  await app.press("id:pause-btn");
  await app.waitFor("text:action:pause:ok");
  expect(await app.fake(FAKE, "captureStartCount")).toBe(1);
  expect(await app.fake(FAKE, "pushFrame", ["fake-back", frame])).toBe(0);

  await app.press("id:start-btn");
  await app.waitFor("text:action:start:ok");
  await app.waitFor(
    "text:snap:state=running|dev=fake-back|fmt=1280x720@15-60|zoom=1|torch=off:0|ev=0|focus=continuousAuto@none|exp=continuousAuto@none|stab=off",
  );
  expect(await app.fake(FAKE, "captureStartCount")).toBe(1);
  expect(await app.fake(FAKE, "pushFrame", ["fake-back", frame])).toBe(1);

  await app.press("id:stop-btn");
  await app.waitFor("text:action:stop:ok");
  await app.press("id:stop-btn");
  await app.waitFor("text:action:stop:ok");

  await app.fake(FAKE, "setDeferStarts", [true]);
  await app.press("id:start-btn");
  await app.waitFor(
    "text:states:idle->starting,starting->idle,idle->starting,starting->running,running->paused,paused->running,running->idle,idle->starting",
  );
  expect(await app.fake(FAKE, "pendingStartCount")).toBe(1);

  await app.press("id:close-btn");
  await app.waitFor("text:action:close:ok");
  expect(await app.fake(FAKE, "completeNextStart")).toBe(true);
  await app.waitFor("text:action:start:Error:EIO:io");
  await app.waitFor(
    "text:snap:state=closed|dev=none|fmt=none|zoom=1|torch=off:0|ev=0|focus=continuousAuto@none|exp=continuousAuto@none|stab=off",
  );
  expect(await app.fake(FAKE, "activeCaptures")).toEqual([]);
  await app.waitFor(
    "text:ordered:s:idle->starting,s:starting->idle,e:EIO:io,s:idle->starting,s:starting->running,s:running->paused,s:paused->running,s:running->idle,s:idle->starting,s:starting->closed",
  );
});

test("CameraSession coordinates paused in-place reconfigure, deferred switch with pause/resume, overlapping switches, and EBUSY/ENOENT retries", async () => {
  const app = await open("./SessionHarness.tsx");
  await app.waitFor("text:action:ready");
  await app.fake(FAKE, "setAuthorization", ["granted"]);

  const frame = {
    width: 2,
    height: 2,
    pixelFormat: "bgra",
    planes: [{ data: new Array(16).fill(22), rowStride: 8, pixelStride: 4 }],
  };

  await app.press("id:start-btn");
  await app.waitFor("text:action:start:ok");
  expect(await app.fake(FAKE, "captureStartCount")).toBe(1);

  await app.press("id:pause-btn");
  await app.waitFor("text:action:pause:ok");
  expect(await app.fake(FAKE, "pushFrame", ["fake-back", frame])).toBe(0);

  await app.press("id:config-explicit-btn");
  await app.waitFor("text:action:configure-explicit:ok");
  await app.waitFor(
    "text:snap:state=paused|dev=fake-back|fmt=1920x1080@15-30|zoom=1|torch=off:0|ev=0|focus=continuousAuto@none|exp=continuousAuto@none|stab=off",
  );
  expect(await app.fake(FAKE, "captureStartCount")).toBe(1);
  expect(await app.fake(FAKE, "activeCaptures")).toEqual([
    {
      deviceId: "fake-back",
      format: { width: 1920, height: 1080, minFps: 15, maxFps: 30 },
      fps: 24,
      paused: true,
      zoom: 1,
      torch: "off",
      torchLevel: 0,
      exposureBias: 0,
      focusMode: "continuousAuto",
      exposureMode: "continuousAuto",
      focusPoint: null,
      exposurePoint: null,
      stabilization: "off",
      pixelFormat: null,
    },
  ]);

  await app.press("id:switch-back-btn");
  await app.waitFor("text:action:switch-back:ok");
  expect(await app.fake(FAKE, "captureStartCount")).toBe(1);
  expect(await app.fake(FAKE, "pushFrame", ["fake-back", frame])).toBe(0);

  await app.press("id:start-keepalive-btn");
  await app.waitFor("text:action:keepalive-start:ok");

  await app.press("id:switch-front-btn");
  await app.waitFor("text:action:switch-front:Error:EBUSY:busy");
  await app.press("id:config-front-btn");
  await app.waitFor("text:action:config-front:Error:EBUSY:busy");
  await app.press("id:switch-missing-btn");
  await app.waitFor("text:action:switch-missing:Error:ENOENT:deviceNotFound");
  await app.press("id:config-missing-btn");
  await app.waitFor("text:action:config-missing:Error:ENOENT:deviceNotFound");
  await app.waitFor(
    "text:snap:state=paused|dev=fake-back|fmt=1920x1080@15-30|zoom=1|torch=off:0|ev=0|focus=continuousAuto@none|exp=continuousAuto@none|stab=off",
  );

  await app.press("id:stop-keepalive-btn");
  await app.waitFor("text:action:keepalive-stop:ok");

  await app.press("id:config-front-btn");
  await app.waitFor("text:action:config-front:ok");
  await app.waitFor(
    "text:snap:state=paused|dev=fake-front|fmt=1280x720@15-30|zoom=1|torch=off:0|ev=0|focus=continuousAuto@none|exp=continuousAuto@none|stab=off",
  );
  expect(await app.fake(FAKE, "pushFrame", ["fake-front", frame])).toBe(0);
  expect(await app.fake(FAKE, "pushFrame", ["fake-back", frame])).toBe(0);

  await app.press("id:resume-btn");
  await app.waitFor("text:action:resume:ok");
  expect(await app.fake(FAKE, "pushFrame", ["fake-front", frame])).toBe(1);
  expect(await app.fake(FAKE, "pushFrame", ["fake-back", frame])).toBe(0);

  await app.fake(FAKE, "plugDevice", [
    {
      id: "usb-cam",
      label: "USB Cam",
      facing: "external",
      lens: "external",
      isDefault: false,
      hasTorch: false,
      supportsTorchLevel: false,
      minZoom: 1,
      maxZoom: 1,
      opticalZoomSwitchFactors: [],
      supportsFocusPoint: false,
      supportsExposurePoint: false,
      exposureBiasRange: null,
      supportsStabilization: false,
      formats: [{ width: 640, height: 480, minFps: 15, maxFps: 30 }],
    },
  ]);

  await app.fake(FAKE, "setDeferStarts", [true]);
  await app.press("id:switch-back-btn");
  expect(await app.fake(FAKE, "pendingStartCount")).toBe(1);
  await app.press("id:pause-btn");
  await app.press("id:config-usb-btn");
  expect(await app.fake(FAKE, "pendingStartCount")).toBe(2);

  expect(await app.fake(FAKE, "completeNextStart")).toBe(true);
  await app.waitFor("text:action:switch-back:Error:EIO:io");
  expect(await app.fake(FAKE, "pushFrame", ["fake-back", frame])).toBe(0);

  expect(await app.fake(FAKE, "completeNextStart")).toBe(true);
  await app.waitFor(
    "text:snap:state=paused|dev=usb-cam|fmt=640x480@15-30|zoom=1|torch=off:0|ev=0|focus=continuousAuto@none|exp=continuousAuto@none|stab=off",
  );
  await app.waitFor("text:action-log:start:ok,pause:ok,configure-explicit:ok,switch-back:ok,keepalive-start:ok,switch-front:Error:EBUSY:busy,config-front:Error:EBUSY:busy,switch-missing:Error:ENOENT:deviceNotFound,config-missing:Error:ENOENT:deviceNotFound,keepalive-stop:ok,config-front:ok,resume:ok,switch-back:Error:EIO:io,config-usb:ok,pause:ok");
  expect(await app.fake(FAKE, "pushFrame", ["usb-cam", frame])).toBe(0);

  await app.fake(FAKE, "setDeferStarts", [false]);
  await app.press("id:resume-btn");
  await app.waitFor("text:action:resume:ok");
  expect(await app.fake(FAKE, "pushFrame", ["usb-cam", frame])).toBe(1);

  await app.fake(FAKE, "setDeferStarts", [true]);
  await app.press("id:switch-front-btn");
  expect(await app.fake(FAKE, "pendingStartCount")).toBe(1);
  await app.press("id:pause-btn");
  await app.press("id:resume-btn");
  await app.waitFor("text:action:pause:Error:EIO:io");

  expect(await app.fake(FAKE, "completeNextStart")).toBe(true);
  await app.waitFor(
    "text:snap:state=running|dev=fake-front|fmt=1280x720@15-30|zoom=1|torch=off:0|ev=0|focus=continuousAuto@none|exp=continuousAuto@none|stab=off",
  );
  await app.waitFor("text:action-log:start:ok,pause:ok,configure-explicit:ok,switch-back:ok,keepalive-start:ok,switch-front:Error:EBUSY:busy,config-front:Error:EBUSY:busy,switch-missing:Error:ENOENT:deviceNotFound,config-missing:Error:ENOENT:deviceNotFound,keepalive-stop:ok,config-front:ok,resume:ok,switch-back:Error:EIO:io,config-usb:ok,pause:ok,resume:ok,pause:Error:EIO:io,switch-front:ok,resume:ok");
  expect(await app.fake(FAKE, "pushFrame", ["fake-front", frame])).toBe(1);
  expect(await app.fake(FAKE, "pushFrame", ["usb-cam", frame])).toBe(0);
});

test("CameraSession applies configure format and device changes accepted during interruption on recovery", async () => {
  const app = await open("./SessionHarness.tsx");
  await app.waitFor("text:action:ready");
  await app.fake(FAKE, "setAuthorization", ["granted"]);

  const frame = {
    width: 2,
    height: 2,
    pixelFormat: "bgra",
    planes: [{ data: new Array(16).fill(29), rowStride: 8, pixelStride: 4 }],
  };

  await app.press("id:start-btn");
  await app.waitFor("text:action:start:ok");

  await app.fake(FAKE, "injectInterruption", ["system"]);
  await app.waitFor("text:interrupts:true:system");
  await app.press("id:config-explicit-btn");
  await app.waitFor("text:action:configure-explicit:ok");

  await app.fake(FAKE, "endInterruption", ["system"]);
  await app.waitFor("text:interrupts:true:system,false:system");
  await app.waitFor(
    "text:snap:state=running|dev=fake-back|fmt=1920x1080@15-30|zoom=1|torch=off:0|ev=0|focus=continuousAuto@none|exp=continuousAuto@none|stab=off",
  );
  expect(await app.fake(FAKE, "activeCaptures")).toEqual([
    {
      deviceId: "fake-back",
      format: { width: 1920, height: 1080, minFps: 15, maxFps: 30 },
      fps: 24,
      paused: false,
      zoom: 1,
      torch: "off",
      torchLevel: 0,
      exposureBias: 0,
      focusMode: "continuousAuto",
      exposureMode: "continuousAuto",
      focusPoint: null,
      exposurePoint: null,
      stabilization: "off",
      pixelFormat: null,
    },
  ]);
  expect(await app.fake(FAKE, "pushFrame", ["fake-back", frame])).toBe(1);

  await app.press("id:pause-btn");
  await app.waitFor("text:action:pause:ok");
  await app.fake(FAKE, "injectInterruption", ["system"]);
  await app.waitFor("text:interrupts:true:system,false:system,true:system");
  await app.press("id:config-front-btn");
  await app.waitFor("text:action:config-front:ok");

  await app.fake(FAKE, "endInterruption", ["system"]);
  await app.waitFor("text:interrupts:true:system,false:system,true:system,false:system");
  await app.waitFor(
    "text:snap:state=paused|dev=fake-front|fmt=1280x720@15-30|zoom=1|torch=off:0|ev=0|focus=continuousAuto@none|exp=continuousAuto@none|stab=off",
  );
  const captures = (await app.fake(FAKE, "activeCaptures")) as Array<{
    deviceId: string;
    paused: boolean;
  }>;
  expect(captures).toHaveLength(1);
  expect(captures[0].deviceId).toBe("fake-front");
  expect(captures[0].paused).toBe(true);
  expect(await app.fake(FAKE, "pushFrame", ["fake-front", frame])).toBe(0);
  expect(await app.fake(FAKE, "pushFrame", ["fake-back", frame])).toBe(0);

  await app.press("id:resume-btn");
  await app.waitFor("text:action:resume:ok");
  expect(await app.fake(FAKE, "pushFrame", ["fake-front", frame])).toBe(1);
});

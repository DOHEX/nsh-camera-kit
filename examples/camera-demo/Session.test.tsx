import { expect, open, test } from "nsh/test";

const FAKE = "nsh-camera-kit/camera";

test("CameraSession start enforces ADR 0006 authorization errors without prompting", async () => {
  const app = await open("./SessionHarness.tsx");
  await app.waitFor(
    "text:snap:state=idle|dev=none|fmt=none|zoom=1|torch=off|ev=0|focus=continuousAuto|exp=continuousAuto",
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
    "text:snap:state=running|dev=fake-back|fmt=1280x720@15-60|zoom=1|torch=off|ev=0|focus=continuousAuto|exp=continuousAuto",
  );
  expect(await app.fake(FAKE, "activeCaptures")).toEqual([
    {
      deviceId: "fake-back",
      format: { width: 1280, height: 720, minFps: 15, maxFps: 60 },
      fps: 60,
      paused: false,
    },
  ]);

  await app.press("id:pause-btn");
  await app.waitFor("text:action:pause:ok");
  await app.waitFor(
    "text:snap:state=paused|dev=fake-back|fmt=1280x720@15-60|zoom=1|torch=off|ev=0|focus=continuousAuto|exp=continuousAuto",
  );
  expect(await app.fake(FAKE, "activeCaptures")).toEqual([
    {
      deviceId: "fake-back",
      format: { width: 1280, height: 720, minFps: 15, maxFps: 60 },
      fps: 60,
      paused: true,
    },
  ]);

  await app.press("id:resume-btn");
  await app.waitFor("text:action:resume:ok");
  await app.waitFor(
    "text:snap:state=running|dev=fake-back|fmt=1280x720@15-60|zoom=1|torch=off|ev=0|focus=continuousAuto|exp=continuousAuto",
  );

  await app.press("id:config-explicit-btn");
  await app.waitFor("text:action:configure-explicit:ok");
  await app.waitFor(
    "text:snap:state=running|dev=fake-back|fmt=1920x1080@15-30|zoom=1|torch=off|ev=0|focus=continuousAuto|exp=continuousAuto",
  );
  expect(await app.fake(FAKE, "activeCaptures")).toEqual([
    {
      deviceId: "fake-back",
      format: { width: 1920, height: 1080, minFps: 15, maxFps: 30 },
      fps: 24,
      paused: false,
    },
  ]);

  await app.press("id:config-bad-btn");
  await app.waitFor("text:action:configure-bad:Error:ERR_UNSUPPORTED:unsupported");

  await app.press("id:switch-missing-btn");
  await app.waitFor("text:action:switch-missing:Error:ENOENT:deviceNotFound");

  await app.press("id:switch-front-btn");
  await app.waitFor("text:action:switch-front:ok");
  await app.waitFor(
    "text:snap:state=running|dev=fake-front|fmt=1280x720@15-30|zoom=1|torch=off|ev=0|focus=continuousAuto|exp=continuousAuto",
  );

  await app.press("id:stop-btn");
  await app.waitFor("text:action:stop:ok");
  await app.waitFor(
    "text:snap:state=idle|dev=none|fmt=none|zoom=1|torch=off|ev=0|focus=continuousAuto|exp=continuousAuto",
  );
  expect(await app.fake(FAKE, "activeCaptures")).toEqual([]);

  await app.press("id:dispose-btn");
  await app.waitFor("text:action:dispose:running|TypeError:NO_CODE:noKind|TypeError:NO_CODE:noKind");
  expect(await app.fake(FAKE, "activeCaptures")).toEqual([]);

  await app.press("id:close-btn");
  await app.waitFor("text:action:close:ok");
  await app.waitFor(
    "text:snap:state=closed|dev=none|fmt=none|zoom=1|torch=off|ev=0|focus=continuousAuto|exp=continuousAuto",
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
    "text:snap:state=idle|dev=none|fmt=none|zoom=1|torch=off|ev=0|focus=continuousAuto|exp=continuousAuto",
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
    "text:snap:state=interrupted|dev=fake-back|fmt=1280x720@15-60|zoom=1|torch=off|ev=0|focus=continuousAuto|exp=continuousAuto",
  );
  expect(app.shows("text:keepalive:running")).toBe(true);
  expect(await app.fake(FAKE, "activeCaptures")).toEqual([
    {
      deviceId: "fake-front",
      format: { width: 1280, height: 720, minFps: 15, maxFps: 30 },
      fps: 30,
      paused: false,
    },
  ]);

  await app.setLifecycle("active");
  await app.waitFor("text:interrupts:true:background,false:background");
  await app.waitFor(
    "text:snap:state=running|dev=fake-back|fmt=1280x720@15-60|zoom=1|torch=off|ev=0|focus=continuousAuto|exp=continuousAuto",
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

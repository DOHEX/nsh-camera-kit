import { expect, open, test } from "nsh/test";

const FAKE = "nsh-camera-kit/camera";

test("Camera exposes availability, full CameraDevice capabilities/formats, and stable error codes", async () => {
  const app = await open("./CameraHarness.tsx");
  await app.waitFor("text:camera:available");
  await app.waitFor("text:auth:notDetermined;requested:none");
  await app.waitFor("text:hotplug:0;subscribed:true;ids:fake-back,fake-front");
  expect(
    app.shows(
      "text:EACCES,EBUSY,EIO,ENOENT,ERR_FEATURE_UNAVAILABLE_ON_PLATFORM,ERR_PERMISSION_UNDECLARED,ERR_UNSUPPORTED",
    ),
  ).toBe(true);

  await app.fake(FAKE, "setDevices", [
    [
      {
        id: "ios-tri",
        label: "Back Triple Camera",
        facing: "back",
        lens: "multiCam",
        isDefault: true,
        hasTorch: true,
        supportsTorchLevel: true,
        minZoom: 0.5,
        maxZoom: 15,
        opticalZoomSwitchFactors: [1, 3],
        supportsFocusPoint: true,
        supportsExposurePoint: true,
        exposureBiasRange: { min: -8, max: 8 },
        supportsStabilization: true,
        formats: [
          { width: 1920, height: 1080, minFps: 1, maxFps: 60 },
          { width: 3840, height: 2160, minFps: 1, maxFps: 30 },
        ],
      },
      {
        id: "usb-desk",
        label: "USB Webcam",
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
        formats: [{ width: 1280, height: 720, minFps: 15, maxFps: 30 }],
      },
      {
        id: "uw",
        label: "Ultra Wide",
        facing: "back",
        lens: "ultraWide",
        isDefault: false,
        hasTorch: false,
        supportsTorchLevel: false,
        minZoom: 0.5,
        maxZoom: 2,
        opticalZoomSwitchFactors: [],
        supportsFocusPoint: true,
        supportsExposurePoint: true,
        exposureBiasRange: null,
        supportsStabilization: false,
        formats: [{ width: 1920, height: 1080, minFps: 15, maxFps: 30 }],
      },
      {
        id: "tele",
        label: "Telephoto",
        facing: "front",
        lens: "telephoto",
        isDefault: false,
        hasTorch: false,
        supportsTorchLevel: false,
        minZoom: 3,
        maxZoom: 15,
        opticalZoomSwitchFactors: [],
        supportsFocusPoint: true,
        supportsExposurePoint: true,
        exposureBiasRange: null,
        supportsStabilization: true,
        formats: [{ width: 1920, height: 1080, minFps: 15, maxFps: 30 }],
      },
      {
        id: "mystery",
        label: "Unknown Camera",
        facing: "unknown",
        lens: "unknown",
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
        formats: [],
      },
    ],
  ]);

  await app.waitFor("text:hotplug:1;subscribed:true;ids:ios-tri,usb-desk,uw,tele,mystery");
  await app.waitFor(
    "text:details:ios-tri|Back Triple Camera|back|multiCam|default=true|torch=true/true|zoom=0.5..15[1+3]|focus=true|exp=true|ev=-8..8|stab=true|fmt=1920x1080@1-60;3840x2160@1-30 || usb-desk|USB Webcam|external|external|default=false|torch=false/false|zoom=1..1[]|focus=false|exp=false|ev=none|stab=false|fmt=1280x720@15-30 || uw|Ultra Wide|back|ultraWide|default=false|torch=false/false|zoom=0.5..2[]|focus=true|exp=true|ev=none|stab=false|fmt=1920x1080@15-30 || tele|Telephoto|front|telephoto|default=false|torch=false/false|zoom=3..15[]|focus=true|exp=true|ev=none|stab=true|fmt=1920x1080@15-30 || mystery|Unknown Camera|unknown|unknown|default=false|torch=false/false|zoom=1..1[]|focus=false|exp=false|ev=none|stab=false|fmt=",
  );

  await app.fake(FAKE, "setAvailable", [false]);
  await app.press("id:refresh-btn");
  await app.waitFor("text:camera:unavailable");
});

test("Camera.onDevicesChange notifies on hotplug plug/unplug and stops after unsubscribe", async () => {
  const app = await open("./CameraHarness.tsx", { platform: "macos" });
  await app.waitFor("text:hotplug:0;subscribed:true;ids:fake-back,fake-front");

  const webcam = {
    id: "usb-1",
    label: "Studio Webcam",
    facing: "external",
    lens: "external",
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
    formats: [{ width: 1920, height: 1080, minFps: 15, maxFps: 30 }],
  };

  await app.fake(FAKE, "plugDevice", [webcam]);
  await app.waitFor("text:hotplug:1;subscribed:true;ids:fake-back,fake-front,usb-1");

  const removed = await app.fake(FAKE, "unplugDevice", ["usb-1"]);
  expect(removed).toBe(true);
  await app.waitFor("text:hotplug:2;subscribed:true;ids:fake-back,fake-front");

  const missing = await app.fake(FAKE, "unplugDevice", ["does-not-exist"]);
  expect(missing).toBe(false);
  expect(app.shows("text:hotplug:2;subscribed:true;ids:fake-back,fake-front")).toBe(true);

  await app.press("id:unsubscribe-btn");
  await app.waitFor("text:hotplug:2;subscribed:false;ids:fake-back,fake-front");

  await app.fake(FAKE, "plugDevice", [webcam]);
  expect(app.shows("text:hotplug:2;subscribed:false;ids:fake-back,fake-front")).toBe(true);

  await app.press("id:refresh-btn");
  await app.waitFor("text:hotplug:2;subscribed:false;ids:fake-back,fake-front,usb-1");
});

test("Camera.authorization is side-effect free and requestAuthorization handles all states", async () => {
  const app = await open("./CameraHarness.tsx");
  await app.waitFor("text:auth:notDetermined;requested:none");
  expect(await app.fake(FAKE, "authorizationRequestCount")).toBe(0);

  await app.press("id:refresh-btn");
  await app.waitFor("text:auth:notDetermined;requested:none");
  expect(await app.fake(FAKE, "authorizationRequestCount")).toBe(0);

  await app.press("id:request-auth-btn");
  await app.waitFor("text:auth:granted;requested:granted");
  expect(await app.fake(FAKE, "authorizationRequestCount")).toBe(1);

  for (const outcome of ["denied", "restricted", "undeclared", "unavailable", "granted"]) {
    await app.fake(FAKE, "setAuthorization", ["notDetermined"]);
    await app.fake(FAKE, "setRequestAuthorizationOutcome", [outcome]);
    await app.press("id:request-auth-btn");
    await app.waitFor(`text:auth:${outcome};requested:${outcome}`);
  }

  await app.fake(FAKE, "setRequestAuthorizationOutcome", ["granted"]);
  for (const terminal of ["denied", "restricted", "undeclared", "unavailable", "granted"]) {
    await app.fake(FAKE, "setAuthorization", [terminal]);
    await app.press("id:request-auth-btn");
    await app.waitFor(`text:auth:${terminal};requested:${terminal}`);
  }
});

test("Camera reports unavailable on web even when fake camera is registered", async () => {
  const app = await open("./CameraHarness.tsx", { platform: "web" });
  await app.waitFor("text:camera:unavailable");
  await app.waitFor("text:auth:unavailable;requested:none");
  await app.waitFor("text:hotplug:0;subscribed:true;ids:");

  await app.press("id:request-auth-btn");
  await app.waitFor("text:auth:unavailable;requested:unavailable");
  expect(await app.fake(FAKE, "authorizationRequestCount")).toBe(0);
});

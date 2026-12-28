import { expect, open, test } from "nsh/test";

const FAKE = "nsh-camera-kit/camera";

test("CameraView attaches to CameraSession, updates ViewfinderGeometry, and keeps overlay children interactive", async () => {
  const app = await open("./CameraViewHarness.tsx");
  await app.waitFor("text:state:idle;action:ready;taps:0");
  await app.waitFor("text:geo:none;main:0;overlay:0");
  expect(await app.fake(FAKE, "captureStartCount")).toBe(0);
  expect(await app.fake(FAKE, "attachedPreviews")).toEqual([]);
  expect(app.shows("label:Main camera preview")).toBe(true);

  await app.press("id:overlay-shutter");
  await app.waitFor("text:state:idle;action:ready;taps:1");

  await app.fake(FAKE, "setAuthorization", ["granted"]);
  await app.press("id:start-btn");
  await app.waitFor("text:state:running;action:start:ok;taps:1");
  await app.waitFor(
    "text:geo:400x300|1920x1080|upright|cover|false|-66.67,0.00,533.33,300.00;main:1;overlay:0",
  );
  await app.waitFor("text:proj:1920x1080|0.50,0.50|200.0,150.0|240,0,1440x1080|true/false");
  expect(await app.fake(FAKE, "captureStartCount")).toBe(1);
  const initialPreviews = (await app.fake(FAKE, "attachedPreviews")) as Array<{
    viewId: number;
    deviceId: string;
    fit: string;
    mirrored: boolean;
    active: boolean;
  }>;
  expect(initialPreviews).toHaveLength(1);
  expect(initialPreviews[0].deviceId).toBe("fake-back");
  expect(initialPreviews[0].fit).toBe("cover");
  expect(initialPreviews[0].mirrored).toBe(false);
  expect(initialPreviews[0].active).toBe(true);

  await app.press("id:fit-contain-btn");
  await app.waitFor(
    "text:geo:400x300|1920x1080|upright|contain|false|0.00,37.50,400.00,225.00;main:2;overlay:0",
  );

  await app.press("id:mirror-on-btn");
  await app.waitFor(
    "text:geo:400x300|1920x1080|upright|contain|true|0.00,37.50,400.00,225.00;main:3;overlay:0",
  );

  await app.press("id:mirror-off-btn");
  await app.waitFor(
    "text:geo:400x300|1920x1080|upright|contain|false|0.00,37.50,400.00,225.00;main:4;overlay:0",
  );

  await app.press("id:mirror-auto-btn");
  await app.press("id:resize-btn");
  await app.waitFor(
    "text:geo:300x600|1920x1080|upright|contain|false|0.00,215.63,300.00,168.75;main:5;overlay:0",
  );

  await app.press("id:reconfigure-btn");
  await app.waitFor("text:state:running;action:reconfigure:ok;taps:1");
  await app.waitFor(
    "text:geo:300x600|1280x720|upright|contain|false|0.00,215.63,300.00,168.75;main:6;overlay:0",
  );

  await app.fake(FAKE, "setPreviewRotation", ["clockwise90"]);
  await app.waitFor(
    "text:geo:300x600|1280x720|clockwise90|contain|false|0.00,33.33,300.00,533.33;main:7;overlay:0",
  );

  await app.press("id:switch-front-btn");
  await app.waitFor("text:state:running;action:switch-front:ok;taps:1");
  await app.waitFor(
    "text:geo:300x600|1280x720|clockwise90|contain|true|0.00,33.33,300.00,533.33;main:8;overlay:0",
  );

  await app.press("id:toggle-defaults-btn");
  await app.waitFor(
    "text:defaults:400x300|1280x720|clockwise90|cover|true|0.00,-205.56,400.00,711.11",
  );

  await app.press("id:overlay-shutter");
  await app.waitFor("text:state:running;action:switch-front:ok;taps:2");
});

test("CameraView hands off cleanly across overlapping mounts without restarting CameraSession", async () => {
  const app = await open("./CameraViewHarness.tsx");
  await app.waitFor("text:state:idle;action:ready;taps:0");
  await app.fake(FAKE, "setAuthorization", ["granted"]);

  await app.press("id:start-btn");
  await app.waitFor("text:state:running;action:start:ok;taps:0");
  await app.waitFor(
    "text:geo:400x300|1920x1080|upright|cover|false|-66.67,0.00,533.33,300.00;main:1;overlay:0",
  );
  await app.waitFor("text:proj:1920x1080|0.50,0.50|200.0,150.0|240,0,1440x1080|true/false");
  expect(await app.fake(FAKE, "captureStartCount")).toBe(1);

  await app.press("id:toggle-overlay-btn");
  await app.waitFor(
    "text:geo:400x300|1920x1080|upright|cover|false|-66.67,0.00,533.33,300.00;main:1;overlay:1",
  );
  const overlapping = (await app.fake(FAKE, "attachedPreviews")) as Array<{
    viewId: number;
    fit: string;
    mirrored: boolean;
    active: boolean;
  }>;
  expect(overlapping).toHaveLength(2);
  expect(overlapping[0].fit).toBe("cover");
  expect(overlapping[0].active).toBe(false);
  expect(overlapping[1].fit).toBe("contain");
  expect(overlapping[1].mirrored).toBe(true);
  expect(overlapping[1].active).toBe(true);
  expect(await app.fake(FAKE, "captureStartCount")).toBe(1);

  await app.press("id:toggle-main-btn");
  await app.waitFor("text:FullscreenOverlay");
  const afterMainUnmount = (await app.fake(FAKE, "attachedPreviews")) as Array<{
    viewId: number;
    fit: string;
    active: boolean;
  }>;
  expect(afterMainUnmount).toHaveLength(1);
  expect(afterMainUnmount[0].viewId).toBe(overlapping[1].viewId);
  expect(afterMainUnmount[0].active).toBe(true);
  expect(await app.fake(FAKE, "captureStartCount")).toBe(1);

  await app.press("id:toggle-main-btn");
  await app.waitFor("text:Shutter");
  await app.press("id:toggle-overlay-btn");
  const returnedToMain = (await app.fake(FAKE, "attachedPreviews")) as Array<{
    fit: string;
    active: boolean;
  }>;
  expect(returnedToMain).toHaveLength(1);
  expect(returnedToMain[0].fit).toBe("cover");
  expect(returnedToMain[0].active).toBe(true);
  expect(await app.fake(FAKE, "captureStartCount")).toBe(1);

  await app.press("id:toggle-main-btn");
  expect(await app.fake(FAKE, "attachedPreviews")).toEqual([]);
  expect(app.shows("text:state:running;action:start:ok;taps:0")).toBe(true);
  expect(await app.fake(FAKE, "captureStartCount")).toBe(1);
});

test("CameraView renders an empty container preserving overlaid children on unsupported web target", async () => {
  const app = await open("./CameraViewHarness.tsx", { platform: "web" });
  await app.waitFor("text:state:idle;action:ready;taps:0");
  expect(app.shows("label:Main camera preview")).toBe(true);

  await app.press("id:overlay-shutter");
  await app.waitFor("text:state:idle;action:ready;taps:1");
  expect(await app.fake(FAKE, "attachedPreviews")).toEqual([]);
});

test("CameraView rebinding detaches old session, ignores stale updates, and keeps overlays interactive", async () => {
  const app = await open("./CameraViewHarness.tsx");
  await app.waitFor("text:state:idle;action:ready;taps:0");
  await app.fake(FAKE, "setAuthorization", ["granted"]);

  await app.press("id:start-btn");
  await app.waitFor("text:state:running;action:start:ok;taps:0");
  await app.waitFor(
    "text:geo:400x300|1920x1080|upright|cover|false|-66.67,0.00,533.33,300.00;main:1;overlay:0",
  );
  await app.press("id:start-secondary-btn");
  await app.waitFor("text:state:running;action:start-secondary:ok;taps:0");
  expect(await app.fake(FAKE, "captureStartCount")).toBe(2);

  await app.press("id:overlay-shutter");
  await app.waitFor("text:state:running;action:start-secondary:ok;taps:1");

  await app.press("id:swap-session-btn");
  await app.waitFor(
    "text:geo:400x300|1280x720|upright|cover|true|-66.67,0.00,533.33,300.00;main:2;overlay:0",
  );

  await app.press("id:reconfigure-btn");
  await app.waitFor("text:state:running;action:reconfigure:ok;taps:1");
  await app.press("id:stop-btn");
  await app.waitFor("text:state:idle;action:stop:ok;taps:1");

  await app.fake(FAKE, "setPreviewRotation", ["clockwise90"]);
  await app.waitFor(
    "text:geo:400x300|1280x720|clockwise90|cover|true|0.00,-205.56,400.00,711.11;main:3;overlay:0",
  );

  await app.press("id:overlay-shutter");
  await app.waitFor("text:state:idle;action:stop:ok;taps:2");
  const previews = (await app.fake(FAKE, "attachedPreviews")) as Array<{
    deviceId: string;
    active: boolean;
  }>;
  expect(previews).toHaveLength(1);
  expect(previews[0].deviceId).toBe("fake-front");
  expect(previews[0].active).toBe(true);
});

test("Detached CameraView stops receiving updates during interruption recovery and session close", async () => {
  const app = await open("./CameraViewHarness.tsx");
  await app.waitFor("text:state:idle;action:ready;taps:0");
  await app.fake(FAKE, "setAuthorization", ["granted"]);

  await app.press("id:start-btn");
  await app.waitFor("text:state:running;action:start:ok;taps:0");
  await app.press("id:toggle-overlay-btn");
  await app.waitFor(
    "text:geo:400x300|1920x1080|upright|cover|false|-66.67,0.00,533.33,300.00;main:1;overlay:1",
  );

  await app.press("id:overlay-action-btn");
  await app.waitFor("text:overlayTaps:1");

  await app.fake(FAKE, "injectInterruption", ["system"]);
  await app.waitFor("text:state:interrupted;action:start:ok;taps:0");
  await app.press("id:toggle-main-btn");
  await app.press("id:switch-front-btn");
  await app.waitFor("text:state:interrupted;action:switch-front:ok;taps:0");
  await app.fake(FAKE, "endInterruption", ["system"]);
  await app.waitFor("text:state:running;action:switch-front:ok;taps:0");
  await app.waitFor(
    "text:geo:400x300|1920x1080|upright|cover|false|-66.67,0.00,533.33,300.00;main:1;overlay:2",
  );

  await app.press("id:overlay-action-btn");
  await app.waitFor("text:overlayTaps:2");

  const previews = (await app.fake(FAKE, "attachedPreviews")) as Array<{
    deviceId: string;
    active: boolean;
  }>;
  expect(previews).toHaveLength(1);
  expect(previews[0].deviceId).toBe("fake-front");
  expect(previews[0].active).toBe(true);

  await app.press("id:close-btn");
  await app.waitFor("text:state:closed;action:close:ok;taps:0");
  expect(await app.fake(FAKE, "attachedPreviews")).toEqual([]);
});

test("CameraView updates ViewfinderGeometry for in-place reconfigure and device switch while paused", async () => {
  const app = await open("./CameraViewHarness.tsx");
  await app.waitFor("text:state:idle;action:ready;taps:0");
  await app.fake(FAKE, "setAuthorization", ["granted"]);

  await app.press("id:start-btn");
  await app.waitFor("text:state:running;action:start:ok;taps:0");
  await app.waitFor(
    "text:geo:400x300|1920x1080|upright|cover|false|-66.67,0.00,533.33,300.00;main:1;overlay:0",
  );
  expect(await app.fake(FAKE, "captureStartCount")).toBe(1);

  await app.press("id:pause-btn");
  await app.waitFor("text:state:paused;action:pause:ok;taps:0");

  await app.press("id:reconfigure-btn");
  await app.waitFor("text:state:paused;action:reconfigure:ok;taps:0");
  await app.waitFor(
    "text:geo:400x300|1280x720|upright|cover|false|-66.67,0.00,533.33,300.00;main:2;overlay:0",
  );
  expect(await app.fake(FAKE, "captureStartCount")).toBe(1);

  await app.press("id:switch-front-btn");
  await app.waitFor("text:state:paused;action:switch-front:ok;taps:0");
  await app.waitFor(
    "text:geo:400x300|1280x720|upright|cover|true|-66.67,0.00,533.33,300.00;main:3;overlay:0",
  );
  expect(await app.fake(FAKE, "captureStartCount")).toBe(2);

  const captures = (await app.fake(FAKE, "activeCaptures")) as Array<{
    deviceId: string;
    paused: boolean;
  }>;
  expect(captures).toHaveLength(1);
  expect(captures[0].deviceId).toBe("fake-front");
  expect(captures[0].paused).toBe(true);

  await app.press("id:resume-btn");
  await app.waitFor("text:state:running;action:resume:ok;taps:0");
  expect(await app.fake(FAKE, "captureStartCount")).toBe(2);
});

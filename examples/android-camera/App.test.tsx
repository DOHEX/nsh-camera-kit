import { expect, open, test } from "nsh/test";

const STEP_TIMEOUT = 120_000;
const LIVE_FRAMES = 30;
const SETTLE_MS = 1_500;
const TOLERANCE = 0.001;

type App = Awaited<ReturnType<typeof open>>;

type DeviceSummary = {
  id: string;
  facing: string;
  isDefault: boolean;
  minZoom: number;
  maxZoom: number;
  formats: number;
  smallest: number | null;
};

type ActiveDevice = {
  id: string;
  facing: string;
  hasTorch: boolean;
  minZoom: number;
  maxZoom: number;
  supportsFocusPoint: boolean;
  supportsExposurePoint: boolean;
  exposureBiasRange: { min: number; max: number } | null;
};

type Format = { width: number; height: number; minFps: number; maxFps: number };

type Frames = {
  count: number;
  width: number;
  height: number;
  layout: string;
  lumaRowStride: number;
  chromaRowStride: number;
  chromaPixelStride: number;
  rotation: string | null;
  lumaVaried: boolean;
  timestampsIncrease: boolean;
};

type Preview = {
  width: number;
  height: number;
  shown: boolean;
  lumaMin: number;
  lumaMax: number;
  checksum: number;
  textureTimestamp: number;
};

type Geometry = { frameWidth: number; frameHeight: number; rotation: string; fit: string; mirrored: boolean };

function field(app: App, name: string): string {
  return app.storage()[name] ?? "";
}

async function reads(app: App, name: string, value: string): Promise<void> {
  await app.waitUntil(() => field(app, name) === value, { timeout: STEP_TIMEOUT });
}

function json<T>(app: App, name: string): T | null {
  const raw = field(app, name);
  return raw === "" ? null : (JSON.parse(raw) as T);
}

function required<T>(app: App, name: string): T {
  const value = json<T>(app, name);
  if (value === null) throw new Error(`the app has not published ${name}`);
  return value;
}

function frames(app: App): Frames {
  return json<Frames>(app, "frames") ?? {
    count: 0,
    width: 0,
    height: 0,
    layout: "",
    lumaRowStride: 0,
    chromaRowStride: 0,
    chromaPixelStride: 0,
    rotation: null,
    lumaVaried: false,
    timestampsIncrease: true,
  };
}

function previews(app: App): Preview[] {
  return json<Preview[]>(app, "previews") ?? [];
}

function painted(preview: Preview | undefined): boolean {
  return preview !== undefined && preview.shown && preview.lumaMax > preview.lumaMin;
}

function distance(applied: string, expected: number): number {
  return Math.abs(Number(applied) - expected);
}

async function act(app: App, id: string): Promise<string> {
  const before = Number(field(app, "action").split("|")[0]);
  await app.press(`id:${id}`);
  await app.waitUntil(() => Number(field(app, "action").split("|")[0]) > before, { timeout: STEP_TIMEOUT });
  return field(app, "action").split("|")[2];
}

async function previewAdvances(app: App, index: number): Promise<void> {
  const start = previews(app)[index]?.textureTimestamp ?? 0;
  await app.waitUntil(() => (previews(app)[index]?.textureTimestamp ?? 0) > start, { timeout: STEP_TIMEOUT });
}

async function framesGrow(app: App, by: number): Promise<void> {
  const start = frames(app).count;
  await app.waitUntil(() => frames(app).count >= start + by, { timeout: STEP_TIMEOUT });
}

test("the NDK Camera2 backend previews in a TextureView, lends frames, pauses, applies controls, hands off views and releases the camera", async () => {
  const app = await open("./App.tsx");
  await reads(app, "available", "true");
  await reads(app, "auth", "granted");
  await app.waitUntil(() => field(app, "devices").startsWith("[{"), { timeout: STEP_TIMEOUT });

  const devices = required<DeviceSummary[]>(app, "devices");
  const back = devices.find((device) => device.facing === "back");
  expect(back).toBeDefined();
  expect(back?.isDefault).toBe(true);
  for (const device of devices) {
    expect(device.formats).toBeGreaterThan(0);
    expect(device.minZoom).toBeLessThanOrEqual(device.maxZoom);
  }
  expect(field(app, "open")).toBe("none");

  expect(await act(app, "start")).toBe("ok");
  await reads(app, "state", "running");
  const active = required<ActiveDevice>(app, "active");
  expect(active.id).toBe(back?.id);
  await reads(app, "open", active.id);

  await framesGrow(app, LIVE_FRAMES);
  const format = required<Format>(app, "format");
  const lent = frames(app);
  expect(lent.width).toBe(format.width);
  expect(lent.height).toBe(format.height);
  expect(lent.layout.startsWith("yuv420:")).toBe(true);
  expect(lent.lumaRowStride).toBeGreaterThanOrEqual(lent.width);
  expect(lent.chromaRowStride * 2).toBeGreaterThanOrEqual(lent.width);
  expect(lent.lumaVaried).toBe(true);
  expect(lent.timestampsIncrease).toBe(true);

  await app.waitUntil(() => field(app, "geometry") !== "none", { timeout: STEP_TIMEOUT });
  const geometry = required<Geometry>(app, "geometry");
  expect(geometry.frameWidth).toBe(format.width);
  expect(geometry.frameHeight).toBe(format.height);
  expect(geometry.rotation).toBe(lent.rotation);
  expect(geometry.fit).toBe("cover");
  expect(geometry.mirrored).toBe(false);
  await app.waitUntil(() => painted(previews(app)[0]), { timeout: STEP_TIMEOUT });
  await previewAdvances(app, 0);

  expect(await act(app, "pause")).toBe("ok");
  await reads(app, "state", "paused");
  await app.wait(SETTLE_MS);
  const held = frames(app).count;
  const heldPicture = previews(app)[0];
  await app.wait(SETTLE_MS);
  expect(frames(app).count).toBe(held);
  expect(painted(previews(app)[0])).toBe(true);
  expect(previews(app)[0].checksum).toBe(heldPicture.checksum);
  expect(previews(app)[0].textureTimestamp).toBe(heldPicture.textureTimestamp);
  expect(field(app, "open")).toBe(active.id);

  expect(await act(app, "resume")).toBe("ok");
  await reads(app, "state", "running");
  await framesGrow(app, LIVE_FRAMES);
  await previewAdvances(app, 0);

  expect(distance(await act(app, "zoom-max"), active.maxZoom)).toBeLessThan(TOLERANCE);
  expect(distance(await act(app, "zoom-min"), active.minZoom)).toBeLessThan(TOLERANCE);
  if (active.exposureBiasRange === null) {
    expect(await act(app, "bias-max")).toBe("ERR_UNSUPPORTED");
  } else {
    expect(distance(await act(app, "bias-max"), active.exposureBiasRange.max)).toBeLessThan(TOLERANCE);
    expect(distance(await act(app, "bias-zero"), 0)).toBeLessThan(TOLERANCE);
  }
  expect(await act(app, "torch-on")).toBe(active.hasTorch ? "ok" : "ERR_UNSUPPORTED");
  expect(await act(app, "torch-off")).toBe(active.hasTorch ? "ok" : "ERR_UNSUPPORTED");
  expect(await act(app, "focus")).toBe(active.supportsFocusPoint ? "ok" : "ERR_UNSUPPORTED");
  expect(await act(app, "expose")).toBe(active.supportsExposurePoint ? "ok" : "ERR_UNSUPPORTED");
  const locked = await act(app, "lock-focus");
  if (active.supportsFocusPoint) {
    expect(locked).toBe("ok");
  } else {
    expect(["ok", "ERR_UNSUPPORTED"]).toContain(locked);
  }
  expect(await act(app, "auto-focus")).toBe("ok");
  await framesGrow(app, LIVE_FRAMES);

  expect(await act(app, "compete")).toBe("EBUSY");
  expect(field(app, "state")).toBe("running");

  await app.press("id:second-view");
  await app.waitUntil(() => previews(app).length === 2 && painted(previews(app)[1]), { timeout: STEP_TIMEOUT });
  await previewAdvances(app, 1);
  await app.wait(SETTLE_MS);
  const handedOff = previews(app);
  await framesGrow(app, LIVE_FRAMES);
  await previewAdvances(app, 1);
  expect(previews(app)[0].textureTimestamp).toBe(handedOff[0].textureTimestamp);
  expect(painted(previews(app)[0])).toBe(true);
  expect(field(app, "open")).toBe(active.id);
  expect(field(app, "state")).toBe("running");
  await app.press("id:second-view");
  await app.waitUntil(() => previews(app).length === 1, { timeout: STEP_TIMEOUT });
  await previewAdvances(app, 0);
  await framesGrow(app, LIVE_FRAMES);
  expect(painted(previews(app)[0])).toBe(true);
  expect(field(app, "open")).toBe(active.id);

  expect(await act(app, "close")).toBe("ok");
  await reads(app, "state", "closed");
  await reads(app, "open", "none");
  const closed = frames(app).count;
  await app.wait(SETTLE_MS);
  expect(frames(app).count).toBe(closed);
}, 20 * STEP_TIMEOUT);

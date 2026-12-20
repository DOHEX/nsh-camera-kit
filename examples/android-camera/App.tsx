import { cleanup, effect, mount, signal, Storage, Text, View } from "nsh";
import { Button } from "nsh/base";
import {
  Camera,
  CameraSession,
  CameraView,
  type CameraDevice,
  type CameraFormat,
  type CameraSessionState,
  type ViewfinderGeometry,
} from "nsh-camera-kit";
import { Probe, type FrameStats, type PreviewSample } from "camera-probe";

const REFRESH_MS = 250;

function errorCode(error: unknown): string {
  const record = error as { code?: unknown };
  return typeof record?.code === "string" ? record.code : String(error);
}

function errorMessage(error: unknown): string {
  const record = error as { message?: unknown };
  return typeof record?.message === "string" ? record.message : String(error);
}

function summarizeDevices(devices: CameraDevice[]): string {
  return JSON.stringify(
    devices.map((device) => ({
      id: device.id,
      facing: device.facing,
      lens: device.lens,
      isDefault: device.isDefault,
      hasTorch: device.hasTorch,
      minZoom: device.minZoom,
      maxZoom: device.maxZoom,
      supportsFocusPoint: device.supportsFocusPoint,
      supportsExposurePoint: device.supportsExposurePoint,
      exposureBiasRange: device.exposureBiasRange,
      formats: device.formats.length,
      smallest: device.formats.reduce(
        (smallest, format) => Math.min(smallest, format.width * format.height),
        Number.POSITIVE_INFINITY,
      ),
    })),
  );
}

function summarizeActive(device: CameraDevice | null): string {
  if (device === null) return "none";
  return JSON.stringify({
    id: device.id,
    facing: device.facing,
    hasTorch: device.hasTorch,
    minZoom: device.minZoom,
    maxZoom: device.maxZoom,
    supportsFocusPoint: device.supportsFocusPoint,
    supportsExposurePoint: device.supportsExposurePoint,
    exposureBiasRange: device.exposureBiasRange,
  });
}

function summarizeGeometry(geometry: ViewfinderGeometry | null): string {
  if (geometry === null) return "none";
  return JSON.stringify({
    frameWidth: geometry.frameWidth,
    frameHeight: geometry.frameHeight,
    rotation: geometry.rotation,
    fit: geometry.fit,
    mirrored: geometry.mirrored,
  });
}

function App() {
  const session = new CameraSession({ facing: "back", targetResolution: { width: 640, height: 480 } });
  const competitor = new CameraSession({ facing: "back", targetResolution: { width: 640, height: 480 } });
  const state = signal<CameraSessionState>(session.state);
  const available = signal<string>("pending");
  const authorization = signal<string>("pending");
  const devices = signal<string>("[]");
  const action = signal<string>("0|none|none");
  const actions = signal<number>(0);
  const failure = signal<string>("none");
  const frames = signal<FrameStats | null>(null);
  const previews = signal<PreviewSample[]>([]);
  const openCameras = signal<string>("none");
  const geometry = signal<ViewfinderGeometry | null>(null);
  const active = signal<CameraDevice | null>(null);
  const format = signal<CameraFormat | null>(null);
  const showSecond = signal<boolean>(false);

  Probe.watch(session);
  session.on("state", (event) => {
    state.set(event.state);
    active.set(session.device);
    format.set(session.format);
  });
  void Camera.available().then((value) => available.set(String(value)));
  void Camera.devices().then((list) => devices.set(summarizeDevices(list)));

  const refresh = setInterval(() => {
    frames.set(Probe.frames());
    const ids = Probe.openCameras();
    openCameras.set(ids.length === 0 ? "none" : ids.join(","));
    void Camera.authorization().then((value) => authorization.set(value));
    void Probe.previews().then((samples) => previews.set(samples));
  }, REFRESH_MS);
  cleanup(() => clearInterval(refresh));

  const published: [string, () => string][] = [
    ["available", available],
    ["auth", authorization],
    ["state", state],
    ["action", action],
    ["failure", failure],
    ["open", openCameras],
    ["devices", devices],
    ["active", () => summarizeActive(active())],
    ["format", () => JSON.stringify(format())],
    ["frames", () => JSON.stringify(frames())],
    ["geometry", () => summarizeGeometry(geometry())],
    ["previews", () => JSON.stringify(previews())],
  ];
  void Storage.clear();
  for (const [key, read] of published) {
    effect(() => {
      void Storage.setItem(key, read());
    });
  }

  const run = (tag: string, task: () => Promise<unknown>) => {
    const settle = (result: string) => {
      actions.update((count) => count + 1);
      action.set(`${actions()}|${tag}|${result}`);
    };
    void task()
      .then((value) => settle(value === undefined ? "ok" : String(value)))
      .catch((error: unknown) => {
        failure.set(`${tag}: ${errorMessage(error)}`);
        settle(errorCode(error));
      });
  };

  const maxBias = () => active()?.exposureBiasRange?.max ?? 99;

  return (
    <View class="flex-1 gap-1 bg-background p-2 pt-[env(safe-area-inset-top)]">
      <View class="h-[160px] flex-row gap-1">
        <CameraView
          session={session}
          accessibilityLabel="Main preview"
          class="flex-1"
          onGeometryChange={(next) => geometry.set(next)}
        />
        <If when={showSecond()}>
          <CameraView session={session} fit="contain" accessibilityLabel="Second preview" class="flex-1" />
        </If>
      </View>
      <View class="flex-row flex-wrap gap-1">
        <Button testID="start" onPress={() => run("start", () => session.start())}>
          <Text class="text-[10px]">Start</Text>
        </Button>
        <Button testID="pause" onPress={() => run("pause", () => session.pause())}>
          <Text class="text-[10px]">Pause</Text>
        </Button>
        <Button testID="resume" onPress={() => run("resume", () => session.resume())}>
          <Text class="text-[10px]">Resume</Text>
        </Button>
        <Button testID="zoom-max" onPress={() => run("zoom", () => session.setZoom(1000))}>
          <Text class="text-[10px]">Zoom max</Text>
        </Button>
        <Button testID="zoom-min" onPress={() => run("zoom", () => session.setZoom(0))}>
          <Text class="text-[10px]">Zoom min</Text>
        </Button>
        <Button testID="bias-max" onPress={() => run("bias", () => session.setExposureBias(maxBias() + 10))}>
          <Text class="text-[10px]">Bias max</Text>
        </Button>
        <Button testID="bias-zero" onPress={() => run("bias", () => session.setExposureBias(0))}>
          <Text class="text-[10px]">Bias zero</Text>
        </Button>
        <Button testID="torch-on" onPress={() => run("torch", () => session.setTorch("on"))}>
          <Text class="text-[10px]">Torch on</Text>
        </Button>
        <Button testID="torch-off" onPress={() => run("torch", () => session.setTorch("off"))}>
          <Text class="text-[10px]">Torch off</Text>
        </Button>
        <Button testID="focus" onPress={() => run("focus", () => session.focusAt(0.5, 0.5))}>
          <Text class="text-[10px]">Focus</Text>
        </Button>
        <Button testID="expose" onPress={() => run("expose", () => session.exposeAt(0.25, 0.75))}>
          <Text class="text-[10px]">Expose</Text>
        </Button>
        <Button testID="lock-focus" onPress={() => run("lockFocus", () => session.setFocusMode("locked"))}>
          <Text class="text-[10px]">Lock focus</Text>
        </Button>
        <Button testID="auto-focus" onPress={() => run("autoFocus", () => session.setFocusMode("continuousAuto"))}>
          <Text class="text-[10px]">Auto focus</Text>
        </Button>
        <Button testID="second-view" onPress={() => showSecond.update((shown) => !shown)}>
          <Text class="text-[10px]">Second view</Text>
        </Button>
        <Button testID="compete" onPress={() => run("compete", () => competitor.start())}>
          <Text class="text-[10px]">Compete</Text>
        </Button>
        <Button testID="stop" onPress={() => run("stop", () => session.stop())}>
          <Text class="text-[10px]">Stop</Text>
        </Button>
        <Button testID="close" onPress={() => run("close", () => session.close())}>
          <Text class="text-[10px]">Close</Text>
        </Button>
      </View>
      <Text testID="status" class="text-xs">{`state:${state()} action:${action()} open:${openCameras()} failure:${failure()}`}</Text>
    </View>
  );
}

mount(App);

import { cleanup, mount, signal, Text, View } from "nsh";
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

  const run = (tag: string, task: () => Promise<unknown>) => {
    const settle = (result: string) => {
      actions.update((count) => count + 1);
      action.set(`${actions()}|${tag}|${result}`);
    };
    void task()
      .then((value) => settle(value === undefined ? "ok" : String(value)))
      .catch((error: unknown) => settle(errorCode(error)));
  };

  const maxBias = () => active()?.exposureBiasRange?.max ?? 99;

  return (
    <View class="flex-1 gap-1 bg-background p-2 pt-[env(safe-area-inset-top)]">
      <View class="h-[200px] flex-row gap-1">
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
      <Text testID="available" class="text-xs">{`available:${available()}`}</Text>
      <Text testID="auth" class="text-xs">{`auth:${authorization()}`}</Text>
      <Text testID="state" class="text-xs">{`state:${state()}`}</Text>
      <Text testID="action" class="text-xs">{`action:${action()}`}</Text>
      <Text testID="open" class="text-xs">{`open:${openCameras()}`}</Text>
      <Text testID="devices" class="text-xs">{`devices:${devices()}`}</Text>
      <Text testID="active" class="text-xs">{`active:${summarizeActive(active())}`}</Text>
      <Text testID="format" class="text-xs">{`format:${JSON.stringify(format())}`}</Text>
      <Text testID="frames" class="text-xs">{`frames:${JSON.stringify(frames())}`}</Text>
      <Text testID="geometry" class="text-xs">{`geometry:${summarizeGeometry(geometry())}`}</Text>
      <Text testID="previews" class="text-xs">{`previews:${JSON.stringify(previews())}`}</Text>
      <View class="flex-row flex-wrap gap-1">
        <Button testID="start" onPress={() => run("start", () => session.start())}>
          <Text class="text-xs">Start</Text>
        </Button>
        <Button testID="pause" onPress={() => run("pause", () => session.pause())}>
          <Text class="text-xs">Pause</Text>
        </Button>
        <Button testID="resume" onPress={() => run("resume", () => session.resume())}>
          <Text class="text-xs">Resume</Text>
        </Button>
        <Button testID="zoom-max" onPress={() => run("zoom", () => session.setZoom(1000))}>
          <Text class="text-xs">Zoom max</Text>
        </Button>
        <Button testID="zoom-min" onPress={() => run("zoom", () => session.setZoom(0))}>
          <Text class="text-xs">Zoom min</Text>
        </Button>
        <Button testID="bias-max" onPress={() => run("bias", () => session.setExposureBias(maxBias() + 10))}>
          <Text class="text-xs">Bias max</Text>
        </Button>
        <Button testID="bias-zero" onPress={() => run("bias", () => session.setExposureBias(0))}>
          <Text class="text-xs">Bias zero</Text>
        </Button>
        <Button testID="torch-on" onPress={() => run("torch", () => session.setTorch("on"))}>
          <Text class="text-xs">Torch on</Text>
        </Button>
        <Button testID="torch-off" onPress={() => run("torch", () => session.setTorch("off"))}>
          <Text class="text-xs">Torch off</Text>
        </Button>
        <Button testID="focus" onPress={() => run("focus", () => session.focusAt(0.5, 0.5))}>
          <Text class="text-xs">Focus</Text>
        </Button>
        <Button testID="expose" onPress={() => run("expose", () => session.exposeAt(0.25, 0.75))}>
          <Text class="text-xs">Expose</Text>
        </Button>
        <Button testID="lock-focus" onPress={() => run("lockFocus", () => session.setFocusMode("locked"))}>
          <Text class="text-xs">Lock focus</Text>
        </Button>
        <Button testID="auto-focus" onPress={() => run("autoFocus", () => session.setFocusMode("continuousAuto"))}>
          <Text class="text-xs">Auto focus</Text>
        </Button>
        <Button testID="second-view" onPress={() => showSecond.update((shown) => !shown)}>
          <Text class="text-xs">Second view</Text>
        </Button>
        <Button testID="compete" onPress={() => run("compete", () => competitor.start())}>
          <Text class="text-xs">Compete</Text>
        </Button>
        <Button testID="stop" onPress={() => run("stop", () => session.stop())}>
          <Text class="text-xs">Stop</Text>
        </Button>
        <Button testID="close" onPress={() => run("close", () => session.close())}>
          <Text class="text-xs">Close</Text>
        </Button>
      </View>
    </View>
  );
}

mount(App);

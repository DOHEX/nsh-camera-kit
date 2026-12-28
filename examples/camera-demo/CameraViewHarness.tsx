import { mount, signal, Text, View } from "nsh";
import { Button } from "nsh/base";
import {
  CameraSession,
  CameraView,
  type CameraSessionState,
  type CameraViewFit,
  type CameraViewMirror,
  type ViewfinderGeometry,
} from "nsh-camera-kit";
import { Window } from "nsh/desktop";

function formatGeometry(geometry: ViewfinderGeometry | null): string {
  if (geometry === null) {
    return "none";
  }
  const rect = geometry.contentRect;
  return [
    `${geometry.viewWidth}x${geometry.viewHeight}`,
    `${geometry.frameWidth}x${geometry.frameHeight}`,
    geometry.rotation,
    geometry.fit,
    String(geometry.mirrored),
    `${rect.x.toFixed(2)},${rect.y.toFixed(2)},${rect.width.toFixed(2)},${rect.height.toFixed(2)}`,
  ].join("|");
}

function formatProjection(geometry: ViewfinderGeometry | null): string {
  if (geometry === null) {
    return "none";
  }
  const upright = geometry.uprightFrameSize();
  const center = { x: geometry.viewWidth / 2, y: geometry.viewHeight / 2 };
  const norm = geometry.viewToNormalized(center);
  const framePt = geometry.viewToFrame(center);
  const roundTrip = framePt ? geometry.frameToView(framePt) : null;
  const crop = geometry.viewRectToFrame({ x: 0, y: 0, width: geometry.viewWidth, height: geometry.viewHeight });
  const containsCenter = geometry.containsViewPoint(center);
  const containsOutside = geometry.containsViewPoint({ x: -10, y: -10 });
  return [
    `${upright.width}x${upright.height}`,
    norm ? `${norm.x.toFixed(2)},${norm.y.toFixed(2)}` : "null",
    roundTrip ? `${roundTrip.x.toFixed(1)},${roundTrip.y.toFixed(1)}` : "null",
    crop ? `${crop.x},${crop.y},${crop.width}x${crop.height}` : "null",
    `${containsCenter}/${containsOutside}`,
  ].join("|");
}

function CameraViewHarness() {
  const session = new CameraSession({
    deviceId: "fake-back",
    format: { width: 1920, height: 1080, minFps: 15, maxFps: 30 },
  });
  const secondarySession = new CameraSession({
    deviceId: "fake-front",
    format: { width: 1280, height: 720, minFps: 15, maxFps: 30 },
  });

  const sessionState = signal<CameraSessionState>(session.state);
  const useSecondary = signal<boolean>(false);
  const fit = signal<CameraViewFit | undefined>(undefined);
  const mirrored = signal<CameraViewMirror | undefined>(undefined);
  const tall = signal<boolean>(false);
  const showMain = signal<boolean>(true);
  const showOverlayView = signal<boolean>(false);
  const showDefaultsView = signal<boolean>(false);
  const mainGeo = signal<ViewfinderGeometry | null>(null);
  const defaultsGeo = signal<ViewfinderGeometry | null>(null);
  const mainGeoCount = signal<number>(0);
  const overlayGeoCount = signal<number>(0);
  const shutterTaps = signal<number>(0);
  const overlayTaps = signal<number>(0);
  const action = signal<string>("ready");

  session.on("state", (ev) => {
    sessionState.set(ev.state);
  });

  const runAction = (tag: string, fn: () => Promise<void>) => {
    void fn()
      .then(() => {
        action.set(`${tag}:ok`);
      })
      .catch((error: unknown) => {
        const record = error as { code?: unknown };
        const code = typeof record?.code === "string" ? record.code : String(error);
        action.set(`${tag}:${code}`);
      });
  };

  return (
    <View class="flex-1 gap-2 bg-background p-4">
      <Text testID="status" class="text-xs text-foreground">
        {`state:${sessionState()};action:${action()};taps:${shutterTaps()}`}
      </Text>
      <Text testID="overlay-taps" class="text-xs text-foreground">
        {`overlayTaps:${overlayTaps()}`}
      </Text>
      <Text testID="geometry" class="text-xs text-foreground">
        {`geo:${formatGeometry(mainGeo())};main:${mainGeoCount()};overlay:${overlayGeoCount()}`}
      </Text>
      <Text testID="defaults-geometry" class="text-xs text-foreground">
        {`defaults:${formatGeometry(defaultsGeo())}`}
      </Text>
      <Text testID="projection" class="text-xs text-foreground">
        {`proj:${formatProjection(mainGeo())}`}
      </Text>

      <If when={showMain()}>
        <CameraView
          session={useSecondary() ? secondarySession : session}
          fit={fit()}
          mirrored={mirrored()}
          accessibilityLabel="Main camera preview"
          class={tall() ? "h-[600px] w-[300px]" : "h-[300px] w-[400px]"}
          onGeometryChange={(geometry) => {
            mainGeo.set(geometry);
            mainGeoCount.update((n) => n + 1);
          }}
        >
          <Button
            testID="overlay-shutter"
            class="rounded-(--radius) bg-primary px-3 py-2"
            onPress={() => shutterTaps.update((n) => n + 1)}
          >
            <Text class="text-sm text-primary-foreground">Shutter</Text>
          </Button>
        </CameraView>
      </If>

      <If when={showOverlayView()}>
        <CameraView
          session={session}
          fit="contain"
          mirrored="on"
          accessibilityLabel="Fullscreen camera preview"
          class="h-[240px] w-[320px]"
          onGeometryChange={() => {
            overlayGeoCount.update((n) => n + 1);
          }}
        >
          <Button
            testID="overlay-action-btn"
            onPress={() => overlayTaps.update((n) => n + 1)}
          >
            <Text>FullscreenOverlay</Text>
          </Button>
        </CameraView>
      </If>

      <If when={showDefaultsView()}>
        <CameraView
          session={session}
          class="h-[300px] w-[400px]"
          onGeometryChange={(geometry) => {
            defaultsGeo.set(geometry);
          }}
        >
          <Text>DefaultsOverlay</Text>
        </CameraView>
      </If>

      <View class="flex-row flex-wrap gap-1">
        <Button testID="start-btn" onPress={() => runAction("start", () => session.start())}>
          <Text>Start</Text>
        </Button>
        <Button testID="pause-btn" onPress={() => runAction("pause", () => session.pause())}>
          <Text>Pause</Text>
        </Button>
        <Button testID="resume-btn" onPress={() => runAction("resume", () => session.resume())}>
          <Text>Resume</Text>
        </Button>
        <Button testID="stop-btn" onPress={() => runAction("stop", () => session.stop())}>
          <Text>Stop</Text>
        </Button>
        <Button testID="fit-contain-btn" onPress={() => fit.set("contain")}>
          <Text>Contain</Text>
        </Button>
        <Button testID="fit-cover-btn" onPress={() => fit.set("cover")}>
          <Text>Cover</Text>
        </Button>
        <Button testID="mirror-on-btn" onPress={() => mirrored.set("on")}>
          <Text>Mirror On</Text>
        </Button>
        <Button testID="mirror-off-btn" onPress={() => mirrored.set("off")}>
          <Text>Mirror Off</Text>
        </Button>
        <Button testID="mirror-auto-btn" onPress={() => mirrored.set("auto")}>
          <Text>Mirror Auto</Text>
        </Button>
        <Button testID="resize-btn" onPress={() => tall.update((v) => !v)}>
          <Text>Resize</Text>
        </Button>
        <Button
          testID="reconfigure-btn"
          onPress={() =>
            runAction("reconfigure", () =>
              session.configure({
                deviceId: "fake-back",
                format: { width: 1280, height: 720, minFps: 15, maxFps: 60 },
              }),
            )
          }
        >
          <Text>Reconfigure</Text>
        </Button>
        <Button
          testID="switch-front-btn"
          onPress={() => runAction("switch-front", () => session.switchDevice("fake-front"))}
        >
          <Text>Switch Front</Text>
        </Button>
        <Button testID="toggle-main-btn" onPress={() => showMain.update((v) => !v)}>
          <Text>Toggle Main</Text>
        </Button>
        <Button testID="toggle-overlay-btn" onPress={() => showOverlayView.update((v) => !v)}>
          <Text>Toggle Overlay</Text>
        </Button>
        <Button testID="toggle-defaults-btn" onPress={() => showDefaultsView.update((v) => !v)}>
          <Text>Toggle Defaults</Text>
        </Button>
        <Button
          testID="start-secondary-btn"
          onPress={() => runAction("start-secondary", () => secondarySession.start())}
        >
          <Text>Start Secondary</Text>
        </Button>
        <Button testID="swap-session-btn" onPress={() => useSecondary.update((v) => !v)}>
          <Text>Swap Session</Text>
        </Button>
        <Button testID="close-btn" onPress={() => runAction("close", () => session.close())}>
          <Text>Close</Text>
        </Button>
      </View>
    </View>
  );
}

mount(() => <Window id="main">{CameraViewHarness}</Window>);

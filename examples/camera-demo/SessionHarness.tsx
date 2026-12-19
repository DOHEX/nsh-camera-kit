import { mount, signal, Text, View } from "nsh";
import { Button } from "nsh/base";
import {
  CameraSession,
  type CameraErrorEvent,
  type CameraInterruptedEvent,
  type CameraSessionConfig,
  type CameraSessionState,
  type CameraStateEvent,
} from "nsh-camera-kit";
import { Window } from "nsh/desktop";

function describeError(error: unknown): string {
  if (typeof error === "object" && error !== null) {
    const record = error as { code?: unknown; kind?: unknown; name?: unknown; message?: unknown };
    const code = typeof record.code === "string" ? record.code : "NO_CODE";
    const kind = typeof record.kind === "string" ? record.kind : "noKind";
    const name = typeof record.name === "string" ? record.name : "Error";
    return `${name}:${code}:${kind}`;
  }
  return String(error);
}

function formatSnapshot(session: CameraSession): string {
  const dev = session.device ? session.device.id : "none";
  const fmt = session.format
    ? `${session.format.width}x${session.format.height}@${session.format.minFps}-${session.format.maxFps}`
    : "none";
  return [
    `state=${session.state}`,
    `dev=${dev}`,
    `fmt=${fmt}`,
    `zoom=${session.zoom}`,
    `torch=${session.torch}`,
    `ev=${session.exposureBias}`,
    `focus=${session.focusMode}`,
    `exp=${session.exposureMode}`,
  ].join("|");
}

function SessionHarness() {
  const primary = new CameraSession({
    facing: "back",
    targetResolution: { width: 1280, height: 720 },
    targetFps: 60,
  });
  const desktopKeepAlive = new CameraSession({
    deviceId: "fake-front",
    pauseInBackground: false,
  });
  const competitor = new CameraSession({ deviceId: "fake-back" });
  const missingSession = new CameraSession({ deviceId: "missing-device" });

  const snapshot = signal<string>(formatSnapshot(primary));
  const keepAliveState = signal<CameraSessionState>(desktopKeepAlive.state);
  const stateTrail = signal<string>("none");
  const errorTrail = signal<string>("none");
  const interruptedTrail = signal<string>("none");
  const lastAction = signal<string>("ready");

  const append = (sig: typeof stateTrail, entry: string) => {
    sig.update((current) => (current === "none" ? entry : `${current},${entry}`));
  };

  let stopState: (() => void) | null = primary.on("state", (ev: CameraStateEvent) => {
    append(stateTrail, `${ev.previous}->${ev.state}`);
    snapshot.set(formatSnapshot(primary));
  });
  primary.on("error", (ev: CameraErrorEvent) => {
    append(errorTrail, `${ev.code}:${ev.kind}`);
    snapshot.set(formatSnapshot(primary));
  });
  primary.on("interrupted", (ev: CameraInterruptedEvent) => {
    append(interruptedTrail, `${ev.interrupted}:${ev.reason}`);
    snapshot.set(formatSnapshot(primary));
  });
  desktopKeepAlive.on("state", (ev: CameraStateEvent) => {
    keepAliveState.set(ev.state);
  });

  const runAction = (tag: string, fn: () => Promise<void>) => {
    void fn()
      .then(() => {
        snapshot.set(formatSnapshot(primary));
        lastAction.set(`${tag}:ok`);
      })
      .catch((error: unknown) => {
        snapshot.set(formatSnapshot(primary));
        lastAction.set(`${tag}:${describeError(error)}`);
      });
  };

  const configureExplicit = () => {
    const config: CameraSessionConfig = {
      deviceId: "fake-back",
      format: { width: 1920, height: 1080, minFps: 15, maxFps: 30 },
      fps: 24,
    };
    runAction("configure-explicit", () => primary.configure(config));
  };

  const configureBadFormat = () => {
    const config: CameraSessionConfig = {
      deviceId: "fake-back",
      format: { width: 9999, height: 9999, minFps: 15, maxFps: 30 },
      fps: 24,
    };
    runAction("configure-bad", () => primary.configure(config));
  };

  const testDisposeAndSymbolDispose = () => {
    void (async () => {
      const disposable = new CameraSession({ deviceId: "fake-front" });
      await disposable.start();
      const startedState = disposable.state;
      disposable.dispose();
      let disposedThrew = "no";
      try {
        void disposable.state;
      } catch (err: unknown) {
        disposedThrew = describeError(err);
      }

      const symDisposable = new CameraSession({ deviceId: "fake-front" });
      await symDisposable.start();
      symDisposable[Symbol.dispose]();
      let symThrew = "no";
      try {
        void symDisposable.state;
      } catch (err: unknown) {
        symThrew = describeError(err);
      }

      lastAction.set(`dispose:${startedState}|${disposedThrew}|${symThrew}`);
    })().catch((err: unknown) => {
      lastAction.set(`dispose:err:${describeError(err)}`);
    });
  };

  return (
    <View class="flex-1 gap-2 bg-background p-4">
      <Text testID="snapshot" class="text-xs text-foreground">
        {`snap:${snapshot()}`}
      </Text>
      <Text testID="keepalive" class="text-xs text-foreground">
        {`keepalive:${keepAliveState()}`}
      </Text>
      <Text testID="states" class="text-xs text-foreground">
        {`states:${stateTrail()}`}
      </Text>
      <Text testID="errors" class="text-xs text-foreground">
        {`errors:${errorTrail()}`}
      </Text>
      <Text testID="interrupts" class="text-xs text-foreground">
        {`interrupts:${interruptedTrail()}`}
      </Text>
      <Text testID="action" class="text-xs text-foreground">
        {`action:${lastAction()}`}
      </Text>
      <View class="flex-row flex-wrap gap-1">
        <Button testID="start-btn" onPress={() => runAction("start", () => primary.start())}>
          <Text>Start</Text>
        </Button>
        <Button testID="stop-btn" onPress={() => runAction("stop", () => primary.stop())}>
          <Text>Stop</Text>
        </Button>
        <Button testID="pause-btn" onPress={() => runAction("pause", () => primary.pause())}>
          <Text>Pause</Text>
        </Button>
        <Button testID="resume-btn" onPress={() => runAction("resume", () => primary.resume())}>
          <Text>Resume</Text>
        </Button>
        <Button testID="config-explicit-btn" onPress={configureExplicit}>
          <Text>Config Explicit</Text>
        </Button>
        <Button testID="config-bad-btn" onPress={configureBadFormat}>
          <Text>Config Bad</Text>
        </Button>
        <Button
          testID="switch-front-btn"
          onPress={() => runAction("switch-front", () => primary.switchDevice("fake-front"))}
        >
          <Text>Switch Front</Text>
        </Button>
        <Button
          testID="switch-missing-btn"
          onPress={() => runAction("switch-missing", () => primary.switchDevice("does-not-exist"))}
        >
          <Text>Switch Missing</Text>
        </Button>
        <Button
          testID="close-btn"
          onPress={() =>
            runAction("close", async () => {
              await primary.close();
              await primary.close();
            })
          }
        >
          <Text>Close</Text>
        </Button>
        <Button
          testID="start-missing-btn"
          onPress={() => runAction("start-missing", () => missingSession.start())}
        >
          <Text>Start Missing</Text>
        </Button>
        <Button
          testID="start-competitor-btn"
          onPress={() => runAction("competitor", () => competitor.start())}
        >
          <Text>Start Competitor</Text>
        </Button>
        <Button
          testID="stop-competitor-btn"
          onPress={() => runAction("stop-competitor", () => competitor.stop())}
        >
          <Text>Stop Competitor</Text>
        </Button>
        <Button
          testID="start-keepalive-btn"
          onPress={() => runAction("keepalive-start", () => desktopKeepAlive.start())}
        >
          <Text>Start KeepAlive</Text>
        </Button>
        <Button
          testID="unsub-state-btn"
          onPress={() => {
            if (stopState !== null) {
              stopState();
              stopState = null;
              lastAction.set("unsub-state:ok");
            }
          }}
        >
          <Text>Unsub State</Text>
        </Button>
        <Button testID="dispose-btn" onPress={testDisposeAndSymbolDispose}>
          <Text>Test Dispose</Text>
        </Button>
      </View>
    </View>
  );
}

mount(() => <Window id="main">{SessionHarness}</Window>);

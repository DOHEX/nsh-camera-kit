import { mount, signal, Text, View } from "nsh";
import { Button } from "nsh/base";
import {
  CameraSession,
  type CameraControlsEvent,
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

function formatPoint(point: { x: number; y: number } | null): string {
  return point ? `${point.x},${point.y}` : "none";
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
    `torch=${session.torch}:${session.torchLevel}`,
    `ev=${session.exposureBias}`,
    `focus=${session.focusMode}@${formatPoint(session.focusPoint)}`,
    `exp=${session.exposureMode}@${formatPoint(session.exposurePoint)}`,
    `stab=${session.stabilization}`,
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
  const controlsTrail = signal<string>("none");
  const controlsCount = signal<number>(0);
  const orderedTrail = signal<string>("none");
  const reentrantResult = signal<string>("none");
  const disposeEventsResult = signal<string>("none");
  const lastAction = signal<string>("ready");
  const actionLog = signal<string>("none");

  const append = (sig: typeof stateTrail, entry: string) => {
    sig.update((current) => (current === "none" ? entry : `${current},${entry}`));
  };

  let stopState: (() => void) | null = primary.on("state", (ev: CameraStateEvent) => {
    append(stateTrail, `${ev.previous}->${ev.state}`);
    append(orderedTrail, `s:${ev.previous}->${ev.state}`);
    snapshot.set(formatSnapshot(primary));
  });
  primary.on("error", (ev: CameraErrorEvent) => {
    append(errorTrail, `${ev.code}:${ev.kind}`);
    append(orderedTrail, `e:${ev.code}:${ev.kind}`);
    snapshot.set(formatSnapshot(primary));
  });
  primary.on("interrupted", (ev: CameraInterruptedEvent) => {
    append(interruptedTrail, `${ev.interrupted}:${ev.reason}`);
    append(orderedTrail, `i:${ev.interrupted}:${ev.reason}`);
    snapshot.set(formatSnapshot(primary));
  });
  primary.on("controls", (ev: CameraControlsEvent) => {
    controlsCount.update((count) => count + 1);
    append(
      controlsTrail,
      `z=${ev.zoom}/t=${ev.torch}:${ev.torchLevel}/ev=${ev.exposureBias}/f=${ev.focusMode}/e=${ev.exposureMode}/s=${ev.stabilization}`,
    );
    append(orderedTrail, `c:z=${ev.zoom}`);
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
        append(actionLog, `${tag}:ok`);
      })
      .catch((error: unknown) => {
        snapshot.set(formatSnapshot(primary));
        const desc = `${tag}:${describeError(error)}`;
        lastAction.set(desc);
        append(actionLog, desc);
      });
  };

  const runValueAction = (tag: string, fn: () => Promise<number>) => {
    void fn()
      .then((value) => {
        snapshot.set(formatSnapshot(primary));
        lastAction.set(`${tag}:${value}`);
      })
      .catch((error: unknown) => {
        snapshot.set(formatSnapshot(primary));
        lastAction.set(`${tag}:${describeError(error)}`);
      });
  };

  const configureStabilizationCinematic = () => {
    const config: CameraSessionConfig = {
      deviceId: "fake-back",
      stabilization: "cinematic",
    };
    runAction("config-stab-cinematic", () => primary.configure(config));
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

  const testReentrantUnsubscribe = () => {
    void (async () => {
      const local = new CameraSession({ deviceId: "fake-front" });
      await local.start();
      let selfHits = 0;
      let sibSaw2 = false;
      let stateAfterUnsub = 0;
      let seen = "none";
      let stopSelf: (() => void) | null = null;
      let stopSibling: (() => void) | null = null;
      let stopLocalState: (() => void) | null = null;
      let resolveFirst: (() => void) | null = null;
      const firstSeen = new Promise<void>((resolve) => {
        resolveFirst = resolve;
      });
      stopSelf = local.on("controls", (ev: CameraControlsEvent) => {
        selfHits += 1;
        seen = `${ev.zoom}@${local.state}:${local.zoom}`;
        stopSelf?.();
        stopSelf = null;
        stopSibling?.();
        stopSibling = null;
        stopLocalState?.();
        stopLocalState = null;
        resolveFirst?.();
      });
      stopSibling = local.on("controls", (ev: CameraControlsEvent) => {
        if (ev.zoom === 2) {
          sibSaw2 = true;
        }
      });
      stopLocalState = local.on("state", () => {
        stateAfterUnsub += 1;
      });
      await local.setZoom(1.5);
      await firstSeen;
      await local.setZoom(2.0);
      await local.pause();
      await local.stop();
      await new Promise((resolve) => setTimeout(resolve, 25));
      await local.close();
      reentrantResult.set(
        `self=${selfHits}|sib2=${sibSaw2 ? "yes" : "no"}|stateAfter=${stateAfterUnsub}|seen=${seen}`,
      );
    })().catch((err: unknown) => {
      reentrantResult.set(`err:${describeError(err)}`);
    });
  };

  const testDisposeSuppressesEvents = () => {
    void (async () => {
      const first = new CameraSession({ deviceId: "fake-front" });
      await first.start();
      await first.setZoom(1.5);
      let firstAfter = 0;
      const stopFirstState = first.on("state", () => {
        firstAfter += 1;
      });
      const stopFirstControls = first.on("controls", () => {
        firstAfter += 1;
      });
      const stopFirstInterrupted = first.on("interrupted", () => {
        firstAfter += 1;
      });
      const stopFirstError = first.on("error", () => {
        firstAfter += 1;
      });
      first.dispose();
      stopFirstState();
      stopFirstControls();
      stopFirstInterrupted();
      stopFirstError();

      const second = new CameraSession({ deviceId: "fake-front" });
      await second.start();
      await second.setZoom(1.5);
      let secondAfter = 0;
      const stopSecondState = second.on("state", () => {
        secondAfter += 1;
      });
      const stopSecondControls = second.on("controls", () => {
        secondAfter += 1;
      });
      const stopSecondInterrupted = second.on("interrupted", () => {
        secondAfter += 1;
      });
      const stopSecondError = second.on("error", () => {
        secondAfter += 1;
      });
      second[Symbol.dispose]();
      stopSecondState();
      stopSecondControls();
      stopSecondInterrupted();
      stopSecondError();

      await new Promise((resolve) => setTimeout(resolve, 25));
      disposeEventsResult.set(`first=${firstAfter}|second=${secondAfter}`);
    })().catch((err: unknown) => {
      disposeEventsResult.set(`err:${describeError(err)}`);
    });
  };

  return (
    <View class="flex-1 gap-1 bg-background p-2">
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
      <Text testID="controls" class="text-xs text-foreground">
        {`controls:${controlsTrail()}`}
      </Text>
      <Text testID="controls-count" class="text-xs text-foreground">
        {`controls-count:${controlsCount()}`}
      </Text>
      <Text testID="ordered" class="text-xs text-foreground">
        {`ordered:${orderedTrail()}`}
      </Text>
      <Text testID="reentrant" class="text-xs text-foreground">
        {`reentrant:${reentrantResult()}`}
      </Text>
      <Text testID="dispose-events" class="text-xs text-foreground">
        {`dispose-events:${disposeEventsResult()}`}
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
          testID="config-front-btn"
          onPress={() => runAction("config-front", () => primary.configure({ deviceId: "fake-front" }))}
        >
          <Text>Config Front</Text>
        </Button>
        <Button
          testID="config-missing-btn"
          onPress={() =>
            runAction("config-missing", () => primary.configure({ deviceId: "does-not-exist" }))
          }
        >
          <Text>Config Missing</Text>
        </Button>
        <Button
          testID="config-usb-btn"
          onPress={() => runAction("config-usb", () => primary.configure({ deviceId: "usb-cam" }))}
        >
          <Text>Config USB</Text>
        </Button>
        <Button
          testID="switch-front-btn"
          onPress={() => runAction("switch-front", () => primary.switchDevice("fake-front"))}
        >
          <Text>Switch Front</Text>
        </Button>
        <Button
          testID="switch-back-btn"
          onPress={() => runAction("switch-back", () => primary.switchDevice("fake-back"))}
        >
          <Text>Switch Back</Text>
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
          testID="stop-keepalive-btn"
          onPress={() => runAction("keepalive-stop", () => desktopKeepAlive.stop())}
        >
          <Text>Stop KeepAlive</Text>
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
        <Button testID="test-reentrant-btn" onPress={testReentrantUnsubscribe}>
          <Text>Test Reentrant</Text>
        </Button>
        <Button testID="test-dispose-events-btn" onPress={testDisposeSuppressesEvents}>
          <Text>Test Dispose Events</Text>
        </Button>
        <Button testID="zoom-high-btn" onPress={() => runValueAction("zoom-high", () => primary.setZoom(15))}>
          <Text>Zoom High</Text>
        </Button>
        <Button testID="zoom-low-btn" onPress={() => runValueAction("zoom-low", () => primary.setZoom(0.2))}>
          <Text>Zoom Low</Text>
        </Button>
        <Button testID="ev-high-btn" onPress={() => runValueAction("ev-high", () => primary.setExposureBias(5))}>
          <Text>EV High</Text>
        </Button>
        <Button testID="torch-on-btn" onPress={() => runAction("torch-on", () => primary.setTorch("on"))}>
          <Text>Torch On</Text>
        </Button>
        <Button
          testID="torch-level-btn"
          onPress={() => runValueAction("torch-level", () => primary.setTorchLevel(0.4))}
        >
          <Text>Torch Level</Text>
        </Button>
        <Button
          testID="torch-level-zero-btn"
          onPress={() => runValueAction("torch-level-zero", () => primary.setTorchLevel(-1))}
        >
          <Text>Torch Zero</Text>
        </Button>
        <Button
          testID="focus-at-btn"
          onPress={() => runAction("focus-at", () => primary.focusAt(0.25, 0.75))}
        >
          <Text>Focus At</Text>
        </Button>
        <Button
          testID="focus-bad-btn"
          onPress={() => runAction("focus-bad", () => primary.focusAt(1.5, 0.5))}
        >
          <Text>Focus Bad</Text>
        </Button>
        <Button
          testID="focus-lock-btn"
          onPress={() => runAction("focus-lock", () => primary.setFocusMode("locked"))}
        >
          <Text>Focus Lock</Text>
        </Button>
        <Button
          testID="focus-auto-btn"
          onPress={() => runAction("focus-auto", () => primary.setFocusMode("continuousAuto"))}
        >
          <Text>Focus Auto</Text>
        </Button>
        <Button
          testID="expose-at-btn"
          onPress={() => runAction("expose-at", () => primary.exposeAt(0.4, 0.6))}
        >
          <Text>Expose At</Text>
        </Button>
        <Button
          testID="expose-bad-btn"
          onPress={() => runAction("expose-bad", () => primary.exposeAt(-0.1, 0.5))}
        >
          <Text>Expose Bad</Text>
        </Button>
        <Button
          testID="expose-lock-btn"
          onPress={() => runAction("expose-lock", () => primary.setExposureMode("locked"))}
        >
          <Text>Expose Lock</Text>
        </Button>
        <Button testID="config-stab-btn" onPress={configureStabilizationCinematic}>
          <Text>Stab Cinematic</Text>
        </Button>
      </View>
      <Text testID="action-log" class="text-xs text-foreground">
        {`action-log:${actionLog()}`}
      </Text>
    </View>
  );
}

mount(() => <Window id="main">{SessionHarness}</Window>);

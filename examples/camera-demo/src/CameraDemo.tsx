import { cleanup, computed, effect, lifecycle, safeArea, Scroll, signal, Text, untracked, View, windowSize } from "nsh";
import { AppSettings } from "nsh/mobile";
import {
  Camera,
  CameraSession,
  CameraView,
  type Authorization,
  type CameraDevice,
  type CameraFormat,
  type CameraSessionState,
  type CameraViewFit,
  type CameraViewMirror,
  type ExposureMode,
  type FocusMode,
  type InterruptionReason,
  type StabilizationMode,
  type TorchMode,
  type ViewfinderGeometry,
  type ViewPoint,
} from "nsh-camera-kit";
import {
  describeError,
  describeInterruption,
  errorCodeOf,
  findFormatByKey,
  formatEv,
  formatZoom,
  nextDeviceId,
  zoomStopsFor,
} from "./cameraModel";
import { ControlsPanel } from "./ControlsPanel";
import { type FocusIndicator, FocusReticle } from "./FocusReticle";
import { Banner, Button, EmptyState, IconButton, IconToggle, Segmented, Sheet } from "./ui";

type Phase = "checking" | "unavailable" | "notDetermined" | "denied" | "restricted" | "undeclared" | "live";

const WIDE_BREAKPOINT = 900;

function phaseFor(available: boolean, auth: Authorization): Phase {
  if (!available || auth === "unavailable") {
    return "unavailable";
  }
  switch (auth) {
    case "granted":
      return "live";
    case "notDetermined":
      return "notDetermined";
    case "denied":
      return "denied";
    case "restricted":
      return "restricted";
    case "undeclared":
      return "undeclared";
    default:
      return "unavailable";
  }
}

export function CameraDemo() {
  const session = new CameraSession({ facing: "back", pauseInBackground: true });

  const phase = signal<Phase>("checking");
  const canOpenSettings = signal<boolean>(false);
  const devices = signal<CameraDevice[]>([]);
  const activeDevice = signal<CameraDevice | null>(session.device);
  const activeFormat = signal<CameraFormat | null>(session.format);
  const sessionState = signal<CameraSessionState>(session.state);
  const zoom = signal<number>(session.zoom);
  const torch = signal<TorchMode>(session.torch);
  const torchLevel = signal<number>(session.torchLevel);
  const exposureBias = signal<number>(session.exposureBias);
  const focusMode = signal<FocusMode>(session.focusMode);
  const exposureMode = signal<ExposureMode>(session.exposureMode);
  const stabilization = signal<StabilizationMode>(session.stabilization);
  const fit = signal<CameraViewFit>("cover");
  const mirrored = signal<CameraViewMirror>("auto");
  const geometry = signal<ViewfinderGeometry | null>(null);
  const focusIndicator = signal<FocusIndicator | null>(null);
  const notice = signal<{ code: string; title: string; description: string } | null>(null);
  const interruptionReason = signal<InterruptionReason | null>(null);
  const sheetOpen = signal<boolean>(false);

  const isWide = computed(() => windowSize().width >= WIDE_BREAKPOINT);
  const quickZoomStops = computed(() => zoomStopsFor(activeDevice()));
  const canSwitchDevice = computed(() => devices().length > 1);
  const isCapturing = computed(() => sessionState() === "running" || sessionState() === "paused");

  let nextReticleId = 1;

  const syncFromSession = () => {
    sessionState.set(session.state);
    activeDevice.set(session.device);
    activeFormat.set(session.format);
    zoom.set(session.zoom);
    torch.set(session.torch);
    torchLevel.set(session.torchLevel);
    exposureBias.set(session.exposureBias);
    focusMode.set(session.focusMode);
    exposureMode.set(session.exposureMode);
    stabilization.set(session.stabilization);
  };

  const reportError = (error: unknown) => {
    const code = errorCodeOf(error);
    const message =
      typeof error === "object" && error !== null && typeof (error as { message?: unknown }).message === "string"
        ? (error as { message: string }).message
        : undefined;
    const described = describeError(code, message);
    notice.set({ code, ...described });
  };

  const startCapture = async () => {
    notice.set(null);
    try {
      await session.start();
      syncFromSession();
    } catch (error: unknown) {
      syncFromSession();
      reportError(error);
    }
  };

  const refreshState = async () => {
    const [available, auth, list, settingsSupported] = await Promise.all([
      Camera.available(),
      Camera.authorization(),
      Camera.devices(),
      AppSettings.available().catch(() => false),
    ]);
    canOpenSettings.set(settingsSupported);
    devices.set(list);
    const nextPhase = phaseFor(available, auth);
    phase.set(nextPhase);
    if (nextPhase === "live" && session.state === "idle") {
      await startCapture();
    }
  };

  const stopDevices = Camera.onDevicesChange((updated) => {
    devices.set(updated);
    if (session.device !== null) {
      activeDevice.set(session.device);
    }
  });

  const stopState = session.on("state", (event) => {
    sessionState.set(event.state);
    activeDevice.set(session.device);
    activeFormat.set(session.format);
    if (event.state === "running") {
      interruptionReason.set(null);
    }
  });

  const stopControls = session.on("controls", (event) => {
    zoom.set(event.zoom);
    torch.set(event.torch);
    torchLevel.set(event.torchLevel);
    exposureBias.set(event.exposureBias);
    focusMode.set(event.focusMode);
    exposureMode.set(event.exposureMode);
    stabilization.set(event.stabilization);
  });

  const stopInterrupted = session.on("interrupted", (event) => {
    interruptionReason.set(event.interrupted ? event.reason : null);
  });

  const stopError = session.on("error", (event) => {
    const described = describeError(event.code, event.message);
    notice.set({ code: event.code, ...described });
    syncFromSession();
  });

  cleanup(() => {
    stopDevices();
    stopState();
    stopControls();
    stopInterrupted();
    stopError();
    void session.close();
  });

  void refreshState();

  effect(() => {
    if (lifecycle() === "active" && untracked(phase) === "denied") {
      void refreshState();
    }
  });

  const requestAccess = async () => {
    const result = await Camera.requestAuthorization();
    const available = await Camera.available();
    const list = await Camera.devices();
    devices.set(list);
    const nextPhase = phaseFor(available, result);
    phase.set(nextPhase);
    if (nextPhase === "live") {
      await startCapture();
    }
  };

  const selectDevice = (deviceId: string) => {
    if (deviceId === activeDevice()?.id && session.state !== "idle") {
      return;
    }
    notice.set(null);
    focusIndicator.set(null);
    const task =
      session.state === "idle"
        ? session.configure({ deviceId }).then(() => session.start())
        : session.switchDevice(deviceId);
    void task.then(syncFromSession).catch((error: unknown) => {
      syncFromSession();
      reportError(error);
    });
  };

  const selectFormat = (key: string) => {
    const device = activeDevice();
    const chosen = findFormatByKey(device, key);
    if (device === null || chosen === null) {
      return;
    }
    notice.set(null);
    void session
      .configure({
        deviceId: device.id,
        format: chosen,
        fps: chosen.maxFps,
        stabilization: stabilization(),
      })
      .then(syncFromSession)
      .catch(reportError);
  };

  const setZoomValue = (next: number) => {
    void session
      .setZoom(next)
      .then((applied) => {
        zoom.set(applied);
        notice.set(null);
      })
      .catch(reportError);
  };

  const setTorchEnabled = (on: boolean) => {
    void session
      .setTorch(on ? "on" : "off")
      .then(() => {
        syncFromSession();
        notice.set(null);
      })
      .catch(reportError);
  };

  const setTorchLevelValue = (level: number) => {
    void session
      .setTorchLevel(level)
      .then((applied) => {
        torchLevel.set(applied);
        torch.set(applied > 0 ? "on" : "off");
        notice.set(null);
      })
      .catch(reportError);
  };

  const setEvValue = (ev: number) => {
    void session
      .setExposureBias(ev)
      .then((applied) => {
        exposureBias.set(applied);
        notice.set(null);
      })
      .catch(reportError);
  };

  const toggleFocusLock = () => {
    const next: FocusMode = focusMode() === "locked" ? "continuousAuto" : "locked";
    void session
      .setFocusMode(next)
      .then(() => {
        syncFromSession();
        if (next === "continuousAuto") {
          focusIndicator.set(null);
        }
        notice.set(null);
      })
      .catch(reportError);
  };

  const toggleExposureLock = () => {
    const next: ExposureMode = exposureMode() === "locked" ? "continuousAuto" : "locked";
    void session
      .setExposureMode(next)
      .then(() => {
        syncFromSession();
        notice.set(null);
      })
      .catch(reportError);
  };

  const setStabilizationValue = (mode: StabilizationMode) => {
    const device = activeDevice();
    if (device === null) {
      return;
    }
    void session
      .configure({
        deviceId: device.id,
        format: activeFormat(),
        stabilization: mode,
      })
      .then(syncFromSession)
      .catch(reportError);
  };

  const togglePause = () => {
    notice.set(null);
    const task = sessionState() === "paused" ? session.resume() : session.pause();
    void task.then(syncFromSession).catch(reportError);
  };

  const cycleDevice = () => {
    const nextId = nextDeviceId(devices(), activeDevice()?.id ?? null);
    if (nextId !== null) {
      selectDevice(nextId);
    }
  };

  const handleCameraViewTap = (point: ViewPoint) => {
    if (sessionState() !== "running") {
      return;
    }
    const geo = geometry();
    if (geo === null || !geo.containsViewPoint(point)) {
      return;
    }
    const normalized = geo.viewToNormalizedClamped(point);
    if (normalized === null) {
      return;
    }
    const device = activeDevice();
    const id = nextReticleId++;
    void session
      .focusAt(normalized.x, normalized.y)
      .then(() => {
        focusIndicator.set({ id, viewPoint: point, normalized });
        notice.set(null);
        if (device?.supportsExposurePoint) {
          return session.exposeAt(normalized.x, normalized.y).catch(() => undefined);
        }
        return undefined;
      })
      .then(syncFromSession)
      .catch(reportError);
  };

  const renderControls = () => (
    <ControlsPanel
      devices={devices()}
      activeDevice={activeDevice()}
      activeFormat={activeFormat()}
      sessionState={sessionState()}
      zoom={zoom()}
      torch={torch()}
      torchLevel={torchLevel()}
      exposureBias={exposureBias()}
      focusMode={focusMode()}
      exposureMode={exposureMode()}
      stabilization={stabilization()}
      fit={fit()}
      mirrored={mirrored()}
      geometry={geometry()}
      onSelectDevice={selectDevice}
      onSelectFormat={selectFormat}
      onZoomChange={setZoomValue}
      onTorchToggle={setTorchEnabled}
      onTorchLevelChange={setTorchLevelValue}
      onExposureBiasChange={setEvValue}
      onToggleFocusLock={toggleFocusLock}
      onToggleExposureLock={toggleExposureLock}
      onStabilizationChange={setStabilizationValue}
      onFitChange={(next) => fit.set(next)}
      onMirroredChange={(next) => mirrored.set(next)}
      onTogglePause={togglePause}
    />
  );

  const renderLive = () => (
    <View testID="live-camera-workspace" class="flex-1 flex-row bg-camera">
      <View class="relative min-w-0 flex-1 bg-camera">
        <CameraView
          testID="camera-view"
          session={session}
          fit={fit()}
          mirrored={mirrored()}
          accessibilityLabel="Live camera preview"
          class="flex-1"
          onGeometryChange={(next) => geometry.set(next)}
        >
          <View
            testID="camera-view-tap-surface"
            accessibilityLabel="Tap to focus camera"
            class="absolute inset-0"
            onPress={(event) => handleCameraViewTap(event.position)}
          />

          <If when={focusIndicator()}>
            {(indicator) => <FocusReticle indicator={indicator()} geometry={geometry()} />}
          </If>

          <View
            class="pointer-events-none absolute inset-x-0 top-0 gap-2 px-4"
            style={{ paddingTop: safeArea().top + 12 }}
          >
            <View class="flex-row items-center justify-between gap-2">
              <View class="flex-row items-center gap-2 rounded-full bg-camera-surface px-3.5 py-1.5">
                <Text testID="active-device-pill" class="text-xs font-medium text-on-camera">
                  {activeDevice()?.label ?? "Idle"}
                </Text>
                <Text testID="session-state-pill" class="font-mono text-xs uppercase tabular-nums text-on-camera/75">
                  {sessionState()}
                </Text>
              </View>

              <View class="flex-row items-center gap-2 rounded-full bg-camera-surface px-3 py-1.5">
                <Text testID="telemetry-pill" class="font-mono text-xs tabular-nums text-on-camera">
                  {`${formatZoom(zoom())} · ${formatEv(exposureBias())}`}
                </Text>
              </View>
            </View>

            <If when={interruptionReason()}>
              {(reason) => (
                <View class="pointer-events-auto">
                  <Banner
                    testID="interrupted-banner"
                    tone="warning"
                    title="Session Interrupted"
                    description={describeInterruption(reason())}
                  />
                </View>
              )}
            </If>

            <If when={sessionState() === "paused" && interruptionReason() === null}>
              <View class="pointer-events-auto">
                <Banner
                  testID="paused-banner"
                  tone="warning"
                  title="Preview Paused"
                  description="Capture hardware stays warm while frame lending is halted."
                  actionLabel="Resume"
                  actionTestID="resume-banner-btn"
                  onAction={togglePause}
                />
              </View>
            </If>

            <If when={notice()}>
              {(current) => (
                <View class="pointer-events-auto">
                  <Banner
                    testID="error-banner"
                    tone="error"
                    title={`${current().title} (${current().code})`}
                    description={current().description}
                    actionLabel={sessionState() === "idle" ? "Retry" : "Dismiss"}
                    actionTestID="error-action-btn"
                    onAction={() => {
                      if (sessionState() === "idle") {
                        void startCapture();
                      } else {
                        notice.set(null);
                      }
                    }}
                  />
                </View>
              )}
            </If>
          </View>

          <View
            class="absolute inset-x-0 bottom-0 items-center gap-3 px-4"
            style={{ paddingBottom: safeArea().bottom + 16 }}
          >
            <If when={quickZoomStops().length > 1}>
              <Segmented
                testID="zoom-stops-overlay"
                tone="camera"
                label="Quick zoom stops"
                segments={quickZoomStops()}
                value={Math.round(zoom() * 10) / 10}
                disabled={!isCapturing()}
                onChange={setZoomValue}
              />
            </If>

            <View class="flex-row items-center justify-center gap-3">
              <If when={activeDevice()?.hasTorch === true}>
                <IconToggle
                  testID="torch-toggle-btn"
                  icon={torch() === "on" ? "flashlight" : "flashlight-off"}
                  label={torch() === "on" ? "Turn torch off" : "Turn torch on"}
                  pressed={torch() === "on"}
                  disabled={!isCapturing()}
                  onChange={setTorchEnabled}
                />
              </If>

              <IconToggle
                testID="pause-toggle-btn"
                icon={sessionState() === "paused" ? "play" : "pause"}
                label={sessionState() === "paused" ? "Resume preview" : "Pause preview"}
                pressed={sessionState() === "paused"}
                disabled={!isCapturing()}
                onChange={() => togglePause()}
              />

              <If when={canSwitchDevice()}>
                <IconButton
                  testID="switch-camera-btn"
                  icon="switch-camera"
                  label="Switch camera"
                  onPress={cycleDevice}
                />
              </If>

              <If when={!isWide()}>
                <IconButton
                  testID="open-controls-btn"
                  icon="sliders"
                  label="Camera controls"
                  onPress={() => sheetOpen.set(true)}
                />
              </If>
            </View>
          </View>
        </CameraView>
      </View>

      <If when={isWide()}>
        <View testID="desktop-inspector" class="w-80 border-l border-border bg-card">
          <Scroll fadingEdgeLength={12} class="flex-1">
            <View class="gap-4 p-4">
              <Text role="header" class="text-xl font-semibold text-card-foreground">
                Camera Controls
              </Text>
              {renderControls()}
            </View>
          </Scroll>
        </View>
      </If>

      <If when={!isWide()}>
        <Sheet open={sheetOpen()} onOpenChange={(open) => sheetOpen.set(open)} title="Camera Controls">
          {renderControls()}
        </Sheet>
      </If>
    </View>
  );

  const renderPhase = () => {
    switch (phase()) {
      case "checking":
        return <View testID="checking-state" class="flex-1 bg-background" />;
      case "notDetermined":
        return (
          <EmptyState
            testID="auth-not-determined"
            icon="camera"
            title="Camera Access Needed"
            description="Allow camera access to preview live video, pick hardware formats, and test optics controls."
            action={
              <Button testID="allow-camera-btn" icon="camera" onPress={() => void requestAccess()}>
                Allow Camera
              </Button>
            }
          />
        );
      case "denied":
        return (
          <EmptyState
            testID="auth-denied"
            icon="lock"
            title="Camera Access Denied"
            description="Enable camera access for Camera Demo in system settings, then return here."
            action={
              <>
                <If when={canOpenSettings()}>
                  <Button
                    testID="open-settings-btn"
                    icon="settings"
                    onPress={() => {
                      void AppSettings.open().catch(() => undefined);
                    }}
                  >
                    Open Settings
                  </Button>
                </If>
                <Button
                  testID="recheck-auth-btn"
                  variant="secondary"
                  icon="refresh-cw"
                  onPress={() => void refreshState()}
                >
                  Check Again
                </Button>
              </>
            }
          />
        );
      case "restricted":
        return (
          <EmptyState
            testID="auth-restricted"
            icon="lock"
            title="Camera Access Restricted"
            description="Camera use is restricted by device policy or parental controls."
          />
        );
      case "undeclared":
        return (
          <EmptyState
            testID="auth-undeclared"
            icon="triangle-alert"
            title="Camera Permission Undeclared"
            description="This build is missing its required platform camera usage description or entitlements."
          />
        );
      case "unavailable":
        return (
          <EmptyState
            testID="auth-unavailable"
            icon="camera-off"
            title="No Camera Available"
            description="Live camera capture is unavailable on this platform or device."
          />
        );
      case "live":
        return renderLive();
    }
  };

  return <View class="flex-1 bg-background">{renderPhase()}</View>;
}

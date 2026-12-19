import { mount, signal, Text, View } from "nsh";
import { Button } from "nsh/base";
import {
  Camera,
  CameraErrorCodes,
  CameraSession,
  type Authorization,
  type CameraDevice,
  type CameraSessionState,
} from "nsh-camera-kit";
import { Window } from "nsh/desktop";

function formatDeviceSummary(device: CameraDevice): string {
  const ev = device.exposureBiasRange
    ? `${device.exposureBiasRange.min}..${device.exposureBiasRange.max}`
    : "none";
  const switches = device.opticalZoomSwitchFactors.join("+");
  const formats = device.formats
    .map((fmt) => `${fmt.width}x${fmt.height}@${fmt.minFps}-${fmt.maxFps}`)
    .join(";");
  return [
    device.id,
    device.label,
    device.facing,
    device.lens,
    `default=${device.isDefault}`,
    `torch=${device.hasTorch}/${device.supportsTorchLevel}`,
    `zoom=${device.minZoom}..${device.maxZoom}[${switches}]`,
    `focus=${device.supportsFocusPoint}`,
    `exp=${device.supportsExposurePoint}`,
    `ev=${ev}`,
    `stab=${device.supportsStabilization}`,
    `fmt=${formats}`,
  ].join("|");
}

function App() {
  const availability = signal<string>("checking");
  const devices = signal<CameraDevice[]>([]);
  const hotplugCount = signal<number>(0);
  const auth = signal<Authorization | "checking">("checking");
  const lastRequestedAuth = signal<Authorization | "none">("none");
  const subscribed = signal<boolean>(true);
  const session = new CameraSession();
  const sessionState = signal<CameraSessionState>(session.state);

  session.on("state", (event) => {
    sessionState.set(event.state);
  });

  let stopHotplug: (() => void) | null = Camera.onDevicesChange((updated) => {
    devices.set(updated);
    hotplugCount.update((count) => count + 1);
  });

  const refresh = async () => {
    const [supported, list, status] = await Promise.all([
      Camera.available(),
      Camera.devices(),
      Camera.authorization(),
    ]);
    availability.set(supported ? "available" : "unavailable");
    devices.set(list);
    auth.set(status);
  };

  void refresh();

  const requestAuth = async () => {
    const next = await Camera.requestAuthorization();
    lastRequestedAuth.set(next);
    auth.set(next);
  };

  const unsubscribe = () => {
    if (stopHotplug !== null) {
      stopHotplug();
      stopHotplug = null;
      subscribed.set(false);
    }
  };

  const errorCodes = [
    CameraErrorCodes.EACCES,
    CameraErrorCodes.EBUSY,
    CameraErrorCodes.EIO,
    CameraErrorCodes.ENOENT,
    CameraErrorCodes.ERR_FEATURE_UNAVAILABLE_ON_PLATFORM,
    CameraErrorCodes.ERR_PERMISSION_UNDECLARED,
    CameraErrorCodes.ERR_UNSUPPORTED,
  ].join(",");

  return (
    <View class="flex-1 items-center justify-center gap-2 bg-background p-6">
      <Text class="text-lg font-semibold text-foreground">Camera Kit</Text>
      <Text testID="availability-status" class="text-sm text-muted-foreground">
        {`camera:${availability()}`}
      </Text>
      <Text testID="auth-status" class="text-sm text-muted-foreground">
        {`auth:${auth()};requested:${lastRequestedAuth()}`}
      </Text>
      <Text testID="hotplug-status" class="text-sm text-muted-foreground">
        {`hotplug:${hotplugCount()};subscribed:${subscribed()};ids:${devices()
          .map((device) => device.id)
          .join(",")}`}
      </Text>
      <Text testID="device-details" class="text-xs text-muted-foreground">
        {`details:${devices().map(formatDeviceSummary).join(" || ")}`}
      </Text>
      <Text testID="error-codes" class="text-xs text-muted-foreground">
        {errorCodes}
      </Text>
      <Text testID="session-state" class="text-xs text-muted-foreground">
        {`session:${sessionState()}`}
      </Text>
      <View class="flex-row gap-2">
        <Button
          testID="refresh-btn"
          class="rounded-(--radius) bg-primary px-3 py-2"
          onPress={() => {
            void refresh();
          }}
        >
          <Text class="text-sm text-primary-foreground">Refresh</Text>
        </Button>
        <Button
          testID="request-auth-btn"
          class="rounded-(--radius) bg-primary px-3 py-2"
          onPress={() => {
            void requestAuth();
          }}
        >
          <Text class="text-sm text-primary-foreground">Request Auth</Text>
        </Button>
        <Button
          testID="unsubscribe-btn"
          class="rounded-(--radius) bg-secondary px-3 py-2"
          onPress={unsubscribe}
        >
          <Text class="text-sm text-secondary-foreground">Unsubscribe</Text>
        </Button>
      </View>
    </View>
  );
}

mount(() => <Window id="main">{App}</Window>);

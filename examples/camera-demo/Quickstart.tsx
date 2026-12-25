import { cleanup, mount, signal, Text, View } from "nsh";
import { Button } from "nsh/base";
import {
  Camera,
  CameraSession,
  CameraView,
  type Authorization,
  type CameraSessionState,
} from "nsh-camera-kit";
import { Window } from "nsh/desktop";

export function Quickstart() {
  const session = new CameraSession({ facing: "back", pauseInBackground: true });
  const available = signal<boolean | null>(null);
  const authorization = signal<Authorization>("notDetermined");
  const sessionState = signal<CameraSessionState>(session.state);
  const errorMessage = signal<string | null>(null);

  const stopState = session.on("state", (event) => {
    sessionState.set(event.state);
  });
  const stopError = session.on("error", (event) => {
    errorMessage.set(`${event.code}: ${event.message}`);
  });

  cleanup(() => {
    stopState();
    stopError();
    void session.close();
  });

  const startLiveCapture = async () => {
    errorMessage.set(null);
    try {
      await session.start();
    } catch (error: unknown) {
      const code =
        typeof error === "object" && error !== null && "code" in error
          ? String((error as { code?: unknown }).code)
          : "EIO";
      errorMessage.set(code);
    }
  };

  void (async () => {
    const isAvailable = await Camera.available();
    available.set(isAvailable);
    if (!isAvailable) {
      return;
    }
    const auth = await Camera.authorization();
    authorization.set(auth);
    if (auth === "granted") {
      await startLiveCapture();
    }
  })();

  const requestAccess = () => {
    void (async () => {
      const next = await Camera.requestAuthorization();
      authorization.set(next);
      if (next === "granted") {
        await startLiveCapture();
      }
    })();
  };

  return (
    <View class="flex-1 gap-3 bg-background p-4">
      <Text testID="status">
        {`available=${String(available())}|auth=${authorization()}|state=${sessionState()}`}
      </Text>
      {() => {
        if (available() === false) {
          return <Text testID="unavailable">Camera is unavailable on this platform.</Text>;
        }
        if (authorization() !== "granted") {
          return (
            <Button testID="grant-btn" onPress={requestAccess}>
              <Text>Allow Camera</Text>
            </Button>
          );
        }
        return (
          <View class="flex-1 gap-2">
            <CameraView
              session={session}
              fit="cover"
              mirrored="auto"
              class="flex-1 rounded-lg bg-black"
            />
            <Button testID="stop-btn" onPress={() => void session.stop()}>
              <Text>Stop</Text>
            </Button>
          </View>
        );
      }}
      {() => (errorMessage() ? <Text testID="error">{errorMessage()}</Text> : null)}
    </View>
  );
}

mount(() => <Window id="main">{Quickstart}</Window>);

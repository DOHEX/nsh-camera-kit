import { mount, resource, Text, View } from "nsh";
import { Camera, CameraErrorCodes } from "nsh-camera-kit";
import { Window } from "nsh/desktop";

function App() {
  const availability = resource(() => Camera.available());
  const status = () => {
    if (availability.error() !== undefined) return "error";
    const supported = availability();
    if (supported === undefined) return "checking";
    return supported ? "available" : "unavailable";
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
        {`camera:${status()}`}
      </Text>
      <Text testID="unavailable-code" class="text-xs text-muted-foreground">
        {`code:${CameraErrorCodes.ERR_FEATURE_UNAVAILABLE_ON_PLATFORM}`}
      </Text>
      <Text testID="error-codes" class="text-xs text-muted-foreground">
        {errorCodes}
      </Text>
    </View>
  );
}

mount(() => <Window id="main">{App}</Window>);

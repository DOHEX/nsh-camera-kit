import { mount, nativeComponent, signal, Text, View } from "nsh";
import { Button } from "nsh/base";

type Plane = { rowStride: number; pixelStride: number; length: number };

type SpikeReport = {
  status: "idle" | "waitingForSurface" | "running" | "released" | "failed";
  previewFrames: number;
  yuvFrames: number;
  invalidFrames: number;
  lumaVaried: boolean;
  lastInvalid: string | null;
  frame: {
    width: number;
    height: number;
    timestampNs: number;
    lumaMin: number;
    lumaMax: number;
    planes: Plane[];
  } | null;
  camera: {
    id: string;
    width: number;
    height: number;
    backFacing: boolean;
    hardwareLevel: number;
    sensorOrientation: number;
  } | null;
  error: { code: string; message: string } | null;
  liveHandles: { handle: string; count: number }[];
};

const LIVE_FRAMES = 30;

const AndroidSpike = nativeComponent<{ running: boolean }, { report: SpikeReport }>(
  "nsh-camera-kit/android-spike",
  { props: ["running"], events: ["report"] },
);

function previewVerdict(report: SpikeReport | null): string {
  if (!report) return "preview:waiting";
  return report.previewFrames >= LIVE_FRAMES ? "preview:live" : "preview:waiting";
}

function yuvVerdict(report: SpikeReport | null): string {
  if (!report) return "yuv:waiting";
  if (report.invalidFrames > 0) return `yuv:invalid:${report.lastInvalid}`;
  if (report.yuvFrames < LIVE_FRAMES || !report.frame) return "yuv:waiting";
  return report.lumaVaried ? "yuv:valid" : "yuv:flat";
}

function releaseVerdict(report: SpikeReport | null): string {
  if (!report || report.status !== "released") return "release:pending";
  if (report.liveHandles.length === 0) return "release:clean";
  return `release:leaked:${report.liveHandles.map((h) => `${h.handle}=${h.count}`).join(",")}`;
}

function strides(report: SpikeReport | null): string {
  const frame = report?.frame;
  if (!frame) return "strides:none";
  const planes = frame.planes.map((p) => `${p.rowStride}/${p.pixelStride}/${p.length}`).join(" ");
  return `strides:${frame.width}x${frame.height} ${planes} luma=${frame.lumaMin}..${frame.lumaMax}`;
}

function App() {
  const running = signal(true);
  const report = signal<SpikeReport | null>(null);
  return (
    <View class="flex-1 gap-2 bg-background p-4 pt-[env(safe-area-inset-top)]">
      <AndroidSpike
        testID="spike-view"
        running={running()}
        onReport={(next) => report.set(next)}
        style={{ height: 320 }}
      />
      <Text testID="status">{`status:${report()?.status ?? "none"}`}</Text>
      <Text testID="error">{`error:${report()?.error?.code ?? "none"}`}</Text>
      <Text testID="preview">{previewVerdict(report())}</Text>
      <Text testID="yuv">{yuvVerdict(report())}</Text>
      <Text testID="release">{releaseVerdict(report())}</Text>
      <Text testID="details" class="text-xs">
        {`frames:preview=${report()?.previewFrames ?? 0} yuv=${report()?.yuvFrames ?? 0} camera=${report()?.camera?.id ?? "none"} level=${report()?.camera?.hardwareLevel ?? "none"}`}
      </Text>
      <Text testID="strides" class="text-xs">{strides(report())}</Text>
      <View class="flex-row gap-2">
        <Button testID="start-btn" class="rounded-(--radius) bg-primary px-3 py-2" onPress={() => running.set(true)}>
          <Text class="text-sm text-primary-foreground">Start</Text>
        </Button>
        <Button testID="stop-btn" class="rounded-(--radius) bg-primary px-3 py-2" onPress={() => running.set(false)}>
          <Text class="text-sm text-primary-foreground">Stop</Text>
        </Button>
      </View>
    </View>
  );
}

mount(App);

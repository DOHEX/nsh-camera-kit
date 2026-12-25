# Performance Baselines and Measurement Procedures

This document defines two distinct measurement surfaces for `nsh-camera-kit`:

1. **Synthetic (hardware-independent) frame-pipeline benchmark** (`benches/frame_pipeline.rs`): measures the CPU cost of synchronous `Frame` lending, fixed luma ROI cropping, and full-frame RGBA conversion in isolation using deterministic synthetic NV12 buffers at 720p and 1080p.
2. **Physical-device (opt-in) capture procedure**: measures real camera pipeline overhead comparing the same `CameraDevice` and `CameraFormat` with `<CameraView>` detached versus attached.

Measuring performance introduces **no mandatory per-frame copy, instrumentation, or queue** in normal capture paths (ADR 0003). Routine `cargo test` runs remain completely hardware-independent.

---

## 1. Synthetic Frame-Pipeline Benchmark (Hardware-Independent)

### What is measured

`benches/frame_pipeline.rs` opens a `FakeCamera` `CameraSession` and pushes deterministic, 64-byte row-padded NV12 `Frame` buffers (`ColorRange::Limited`, `Rotation::Upright`) through `FakeCamera::push_frame` into a registered Rust `Frame Consumer` (`session.on_frame(...)`).

Three workloads are measured separately at **720p (`1280×720`)** and **1080p (`1920×1080`)**:

| Workload | Description | Input Layout & Strides | Work Verification |
| --- | --- | --- | --- |
| `lend_minimal_consumer` | Synchronous zero-copy `Frame` lend to a minimal consumer that reads `width`, `height`, and the first/last luma byte via `std::hint::black_box` | 720p NV12 (`y_row_stride=1344`, `y_pixel_stride=1`, `uv_row_stride=1344`, `uv_pixel_stride=2`); 1080p NV12 (`y_row_stride=1984`, `y_pixel_stride=1`, `uv_row_stride=1984`, `uv_pixel_stride=2`) | Asserts every iteration delivered (`count == 1`), total callback count equals `iterations`, and non-zero `black_box` checksum |
| `lend_and_luma_crop` | Synchronous `Frame` lend + `Frame::crop_luma_into` of a centered `640×360` ROI (`@(320, 180)` for 720p; `@(640, 360)` for 1080p) into a pre-allocated buffer | Same NV12 inputs | Verifies exact byte sum against the synthetic source before timing, consumes output via `black_box`, and asserts delivery count and non-zero checksum |
| `lend_and_full_rgba` | Synchronous `Frame` lend + full-frame `Frame::rgba_into` (BT.601 limited-range NV12 → packed RGBA) into a pre-allocated buffer | Same NV12 inputs | Verifies opaque alpha (`255`) on first and last pixel before timing, consumes output via `black_box`, and asserts delivery count and non-zero checksum |

### Commands

```bash
# Run the full optimized release benchmark (recommended for baseline comparisons)
cargo bench --bench frame_pipeline

# Quick smoke run with a custom iteration count
cargo bench --bench frame_pipeline -- --iterations 50

# Compile-check without running (used by routine CI checks)
cargo test --no-run --benches
```

---

## 2. Opt-In Physical-Device Capture Procedure (Preview Detached vs Attached)

Use this procedure on physical hardware to compare the cost of a running `CameraSession` **without** a mounted `<CameraView>` (preview detached) against the **same `CameraDevice` and `CameraFormat`** **with** a mounted `<CameraView>` (preview attached).

### Preconditions

1. Build in `--release` profile (`nsh run --release` or release host binary) with the device unplugged from debuggers that distort CPU/power readings where possible.
2. Lock both runs to the **exact same `CameraDevice` ID** and **exact same explicit `CameraFormat` + `fps`** (e.g., `1280×720 @ 30 fps` and `1920×1080 @ 30 fps`), with identical controls (`zoom = 1.0`, `torch = off`, `stabilization = off`) and stable ambient lighting so auto-exposure frame duration does not drift.
3. Keep the `Frame Consumer` minimal (increment frame counter, record first-frame timestamp and `Frame::timestamp()` inter-frame deltas without per-frame allocations or logging).

### Measurement protocol

For each configuration (**Detached** and **Attached**):

1. **Time to first `Frame` (ms)**: record `Instant::now()` immediately before `session.start().await` and record elapsed ms when the first `on_frame` callback fires. Repeat 5 cold starts (after `session.stop().await`) and report median and max.
2. **Warmup**: run capture for **5 seconds** before collecting steady-state metrics.
3. **Measurement interval**: run sustained capture for **60 seconds** and record:
   - **Sustained delivery rate (fps)**: `frames_delivered / elapsed_seconds`.
   - **Frame gaps**: using monotonic `Frame::timestamp()` deltas between consecutive frames, record maximum inter-frame gap (ms) and count of dropped-frame gaps exceeding `1.5 × (1000 / nominal_fps)` ms.
   - **CPU usage (%)**: average process CPU % over the 60 s window.
   - **Memory (RSS, MiB)**: steady-state resident memory at the start and end of the 60 s window (flagging any monotonic growth).
   - **Power / energy**: record where the platform exposes it; explicitly record `N/A` with reason when unsupported by the host or OS permissions.

### Platform profiling tools

| Platform | CPU & Memory | Power / Energy |
| --- | --- | --- |
| **iOS** | Xcode Instruments (*Time Profiler*, *Allocations* / *VM Tracker*) | Xcode Instruments *Energy Log* / *Power Profiler* (on physical device) |
| **macOS** | Instruments or `ps -o %cpu,rss -p <pid>` / `top -pid <pid>` | `sudo powermetrics --samplers tasks --show-process-energy` (where privileged) |
| **Android** | `adb shell top -b -d 1 -p <pid>` and `adb shell dumpsys meminfo <pkg>` | Perfetto power rails / `adb shell dumpsys batterystats --reset` before run + `dumpsys batterystats <pkg>` after run (where supported by device PMIC) |
| **Linux** | `pidstat -u -r -p <pid> 1 60` | `powerstat` / Intel RAPL (`/sys/class/powercap`) where exposed; otherwise `N/A` |
| **Windows** | Windows Performance Recorder (WPR) / Performance Monitor (`% Processor Time`, `Working Set - Private`) | Windows Performance Analyzer / `powercfg /srumutil` (where supported); otherwise `N/A` |

---

## 3. Initial Recorded Baseline

### Environment & Revision

- **Measured revision**: `c3080df` (`main`, PR #34 introducing `benches/frame_pipeline.rs`)
- **Date**: 2026-12-25
- **Toolchain**: `rustc 1.100.1 (20ddd0171 2026-11-25)` (`rust-toolchain.toml` pinned)
- **Host OS**: `Linux 7.4.0-rc4-1-cachyos-rc x86_64`
- **CPU / RAM**: `Intel(R) Core(TM) i7-14650HX` (24 logical CPUs), `31 GiB` RAM
- **Build profile**: `release` (`cargo bench --bench frame_pipeline`)

### Synthetic Baseline Results (Hardware-Independent)

Command:

```bash
cargo bench --bench frame_pipeline
```

| Resolution & Layout | Strides & Crop | Workload | Iterations | Total (ms) | Mean (µs) | p50 (µs) | p95 (µs) | Throughput (fps) | Checksum |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `1280×720` NV12 (Limited) | `Y: 1344/1`, `UV: 1344/2`, crop `640×360@(320,180)` | `lend_minimal_consumer` | 50,000 | 7.53 | 0.15 | 0.10 | 0.10 | 6,639,042.1 | 111250000 |
| `1280×720` NV12 (Limited) | `Y: 1344/1`, `UV: 1344/2`, crop `640×360@(320,180)` | `lend_and_luma_crop` | 2,000 | 12.53 | 6.26 | 6.14 | 6.60 | 159,650.1 | 596000 |
| `1280×720` NV12 (Limited) | `Y: 1344/1`, `UV: 1344/2`, crop `640×360@(320,180)` | `lend_and_full_rgba` | 200 | 861.85 | 4,309.26 | 4,139.00 | 6,025.79 | 232.1 | 62800 |
| `1920×1080` NV12 (Limited) | `Y: 1984/1`, `UV: 1984/2`, crop `640×360@(640,360)` | `lend_minimal_consumer` | 50,000 | 7.81 | 0.16 | 0.10 | 0.10 | 6,401,204.5 | 155250000 |
| `1920×1080` NV12 (Limited) | `Y: 1984/1`, `UV: 1984/2`, crop `640×360@(640,360)` | `lend_and_luma_crop` | 2,000 | 12.75 | 6.38 | 6.14 | 7.17 | 156,841.9 | 716000 |
| `1920×1080` NV12 (Limited) | `Y: 1984/1`, `UV: 1984/2`, crop `640×360@(640,360)` | `lend_and_full_rgba` | 200 | 2,337.04 | 11,685.19 | 10,363.43 | 17,393.65 | 85.6 | 53200 |

Key takeaways from the synthetic baseline:

- Zero-copy synchronous lending (`lend_minimal_consumer`) costs ~0.15–0.16 µs per frame regardless of resolution because no pixel buffer is copied.
- Copying a fixed `640×360` luma ROI (`crop_luma_into`) costs ~6.3–6.4 µs per frame (~0.04% of a 30 fps 33.3 ms frame budget).
- Full-frame CPU NV12→RGBA conversion (`rgba_into`) costs ~4.31 ms at 720p and ~11.69 ms at 1080p, reinforcing ADR 0003's guidance to prefer `luma_plane()` or `crop_luma_into()` on the capture thread rather than converting full frames.

### Physical-Device Baseline Results (Hardware Measurements)

*Synthetic and physical measurements are intentionally recorded in separate tables.*

| Platform | Device / OS / CameraFormat | Mode | Time to First Frame (ms) | Sustained FPS | Max Frame Gap / Drops | CPU (%) | RSS (MiB) | Power / Energy | Status |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| **iOS** | Not attached in headless Linux CI/dev host | Detached / Attached | `N/A` (unavailable on this host) | `N/A` | `N/A` | `N/A` | `N/A` | `N/A` | Pending physical-device run (`#33`) |
| **Android** | Not attached in headless Linux CI/dev host | Detached / Attached | `N/A` (unavailable on this host) | `N/A` | `N/A` | `N/A` | `N/A` | `N/A` | Pending physical-device run (`#33`) |
| **macOS** | Not attached in headless Linux CI/dev host | Detached / Attached | `N/A` (unavailable on this host) | `N/A` | `N/A` | `N/A` | `N/A` | `N/A` | Pending physical-device run (`#33`) |
| **Linux (V4L2)** | No `/dev/video*` capture device verified in this run | Detached / Attached | `N/A` (no physical V4L2 camera captured) | `N/A` | `N/A` | `N/A` | `N/A` | `N/A` | Pending physical V4L2 webcam run |
| **Windows (MF + D2D)** | Not attached in headless Linux CI/dev host | Detached / Attached | `N/A` (unavailable on this host) | `N/A` | `N/A` | `N/A` | `N/A` | `N/A` | Pending physical Windows webcam run |

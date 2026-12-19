# Lend frames synchronously without built-in copying or pause rewind

Live frames are lent synchronously as `&Frame` on the platform capture thread and reclaimed when the consumer callback returns; `nsh-camera-kit` does not copy full frames into an internal queue or own a consumer worker thread. Similarly, `paused` performs a lightweight native preview freeze that stops lending frames with zero per-frame memory copy during live capture, rather than caching full YUV/RGBA history for rewind.

## Considered Options

- **Owned `Arc<Frame>` over a built-in drop-oldest channel**: Easier for callers that want to move frames straight onto another thread, but forces a full-frame copy (~1.4 MB at 720p) even when a consumer only needs a small luma crop (like a barcode `ScanArea`) or is currently busy.
- **Keep per-frame full YUV caching for 500 ms pause rewind (as `nsh-scanner` ADR 0006 did)**: Pays a continuous memory and copy tax for every camera user solely for barcode-specific UX.

## Consequences

- Consumers must keep their `&Frame` callback fast and non-blocking (e.g., `try_lock` and copy only the ROI they need into their own worker thread, or drop the frame immediately when busy).
- If `nsh-scanner` still wants to rewind 500 ms to an earlier code-bearing frame on pause, it owns that snapshot and overlay itself rather than imposing it on all `nsh-camera-kit` users.

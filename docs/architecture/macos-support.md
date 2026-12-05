# macOS support design note

Status: proposal for [#193](https://github.com/soyuo/wallpaper-lite/issues/193). Nothing here is
implemented, and none of it has been verified on macOS. Phase 0-8 scope stays Windows-only;
this note only plans the work and the follow-up issues.

## Current Windows coupling

| Area | Where | Windows dependency |
| --- | --- | --- |
| Desktop host window | `crates/desktop` (`shell.rs`, `window.rs`, `lifecycle.rs`) | Progman/WorkerW discovery, parenting a window behind icons, Explorer restart detection |
| Rendering | `crates/renderer` (`image.rs`) | Direct3D 11 device, swap chain, HLSL shaders; placement/color math in `placement.rs` and `color.rs` is portable |
| Media decode | `crates/media` (`wic.rs`, `video.rs`, `gif.rs`, `audio_engine.rs`) | WIC images/GIF, Media Foundation H.264 and its audio-only clock engine |
| Displays | `crates/display` (`windows.rs`) | Win32 monitor enumeration; `profiles.rs` and the model types are portable |
| IPC | `crates/ipc` | Named pipes (`\\.\pipe\wallpaper-lite`), `windows-sys` error codes |
| Shell app | `apps/ui/src-tauri` (`autostart.rs`, `tray.rs`, `host_process.rs`) | Run-key autostart, tray, host process launch, NSIS installer hooks |
| Storage | `crates/media` stores, host | `%LOCALAPPDATA%`/`%APPDATA%` environment paths |

Portable already: `crates/core` (errors, settings models, policies), the playback scheduler and
frame queue (`crates/media/src/playback.rs`, `frame_queue.rs`), library/catalog logic, and the
React UI. The UI talks to the host only through IPC, which keeps the platform split small.

## Proposed macOS design

- **Desktop window:** one borderless `NSWindow` per display at the desktop window level
  (`kCGDesktopWindowLevel`, below desktop icons), joined to all Spaces, ignoring mouse events.
  Display add/remove and wake use `NSApplicationDidChangeScreenParameters` and workspace
  notifications. The host must run as a regular AppKit process with its own main thread.
- **Renderer:** Metal. Reuse `placement.rs`/`color.rs` for fit modes and transforms so preview and
  desktop use the same rules (product invariant). Port the shaders to MSL.
- **Media:** AVFoundation (`AVAssetReader`) for H.264 video and audio, ImageIO for PNG/JPEG/BMP and
  GIF frames. The GIF compositing in `gif.rs` is mostly portable; only frame decode is WIC.
- **IPC:** a Unix domain socket under the user's runtime directory behind the existing
  `Request`/`Response` protocol; only the transport changes.
- **Shell:** Tauri tray and a Login Item for autostart; a `.dmg` or signed `.app` bundle instead of NSIS.

## Platform boundary

Introduce traits in the portable crates, with the current code becoming the Windows backend:

1. `DesktopHost` (create/attach/destroy wallpaper window per display, shell-restart events).
2. `ImageDecoder` and `VideoSource` backends (the `SourceBackend` enum in `crates/media/src/lib.rs`
   already selects a backend per file and is the natural seam).
3. `RenderBackend` (present a decoded frame with a placement/transform).
4. `DisplayEnumerator` and `IpcTransport`.
5. A `platform` module for config/data directories and autostart.

Keep the trait surface small and add a method only when a second backend needs it.

## Open decisions

- Whether macOS is in scope after the Windows release, and the minimum macOS version.
- Hardware to verify on (Apple silicon, external monitors, multiple Spaces).
- Whether to render with Metal directly or through a shared cross-platform layer such as `wgpu`.
- Fullscreen-app, battery and sleep/resume policies need macOS equivalents of the Windows signals.

## Proposed follow-up issues

1. Introduce platform traits and move the Windows code behind them, with no behavior change.
2. Add macOS CI that builds the portable crates (compile and unit tests, no GUI).
3. macOS desktop host window per display.
4. Metal renderer with shared placement and color rules.
5. AVFoundation/ImageIO media sources.
6. Unix socket IPC transport.
7. Tray, Login Item autostart and macOS bundle.
8. Display change, sleep/resume and fullscreen handling on macOS.

Real playback can only be verified on a real macOS device; CI alone cannot show it.

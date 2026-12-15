# Rewriting wair-pods in Rust with Rune

Status: planning, branch `feat/rune-rewrite`. Rune pinned at `anomalyco/rune` `dev` rev `d17de1e` (2026-12-14).

## Goal

Replace the whole app with Rust: the C# tray app (`src/WPods`, about 20.5k lines), the C# service
(`src/WPods.Service`, about 10k lines), the C++ helper DLL (`native/`, about 3.2k lines) and the
TypeScript/WebView2 interface (`ui/`, about 10k lines). The interface is rebuilt with
[Rune](https://github.com/anomalyco/rune), with liquid glass (Rune's `rune-light` glass and backdrop blur)
in place of the web UI. liquidGL is not used: it only works in web pages.

What stays the same for users: features, the settings file, the pipe protocol between app and service
until both sides are Rust, the installer (Inno Setup), the AppId, and the `WPods` internal identifiers,
so an update replaces an installed WPods/wair-pods in place.

## What Rune gives us, and what it doesn't

| Need | Rune |
| --- | --- |
| Tray icon and menu | `App::tray`, `Tx::popup_menu` |
| Nearby popup and OSD (topmost, no focus steal) | `App::overlay` (`WS_EX_NOACTIVATE` tool windows) |
| Global hotkeys | `App::shortcuts` (check it covers user-recorded chords; else keep `RegisterHotKey`) |
| Single instance, launch at login | `App::single_instance`, `rune::login_item` |
| Mica/Acrylic, blur, glass | `El::system_material`, `El::backdrop_blur`, `rune-light` `Glass` |
| Headless tests and PNG snapshots | built in (`--snap`, `--tree`, `--script`, `Runtime` in `cargo test`) |
| **Video playback on Windows** | **none** (rune-media plays video on macOS, Linux and Android only) |

The 3D device animations therefore become frame sequences (already rendered from Blender) played
through `Pixels`, or are drawn live from the glTF models on the GPU. Phase 0 decides which.

Rune is pre-release: pin a rev, expect API changes on bumps, and it takes no pull requests (issues only).

## Architecture

One Cargo workspace at the repository root:

| Crate | Replaces | Contents |
| --- | --- | --- |
| `crates/wair-ipc` | `Protocol.cs` (both sides), `Pipes.cs`, `ServicePipes.cs` | Pipe names and byte-exact message codecs, shared by app and service |
| `crates/wair-win` | P/Invoke in `Native.cs`, `NativeUi.cs`, `wpods_native.cpp` | Thin safe wrappers over the `windows` crate: SetupAPI/CM, Bluetooth APIs, DPAPI, WinRT BLE watcher, GSMTC, IKsControl BtAudio, MMCSS, EcoQoS |
| `crates/wair-core` | `src/WPods/Core`, `Nearby` | AAP codec and session, device state, models, connection manager, settings (same `settings.json`), localization (same `locales/*.json`), proximity decryption |
| `crates/wair-audio` | `src/WPods/Audio`, `native/mixer.cpp`, `lc3.cpp` | WASAPI mixer and loopback, mic pipeline, DSP, enhancement, codecs, noise-suppression models |
| `crates/wair-app` | `src/WPods/Ui`, `ui/` | The Rune app: tray, main window, popup, OSD, all pages; builds `WPods.exe` |
| `crates/wair-service` | `src/WPods.Service`, `native/jitter.cpp` | Windows service: radio takeover, WinUSB, USB/IP server, HCI proxy, RFCOMM/HFP AG, virtual mic, updater; builds `WPods.Service.exe` |

Library choices (to confirm per phase): `windows` for Win32/COM/WinRT; `windows-service` for the
service; `ort` for ONNX Runtime 1.31; DeepFilterNet's own Rust crate (libDF); `nnnoiseless` or FFI for
RNNoise; FFI for FFmpeg (AAC-ELD, mSBC, SBC), liblc3 and webrtc-audio-processing; `aes` for proximity
crypto; `serde_json` for settings and locales; `ureq` or `reqwest` plus `sha2` for the updater.

## Phases

Each phase ends with something that runs, so the rewrite can stop or pause at any phase boundary.
The pipe protocol stays byte-compatible, so a Rust app can run against the C# service until phase 5.

0. **Spike (go/no-go).** A Rune app in the workspace with: a glass main window, a tray icon, the nearby
   popup as an overlay playing one 3D animation, and headless snapshots. Measure startup time, memory,
   GPU use while idle, and the animation's frame cost. Decide frames versus live 3D.
1. **Foundations.** `wair-ipc` with round-trip tests against captures from the C# app; `wair-win`;
   settings and locales loading the existing files unchanged.
2. **App core.** AAP codec and session (with golden tests from captured AAP traffic), Bluetooth link
   and connection manager, nearby BLE and proximity decryption. Runs headless against the C# service.
3. **Interface.** Every screen in Rune, with liquid glass: home, controls, noise control, hearing,
   mic modes, enhancement, mixer, hotkeys, Windows settings, language, first run, legal, popup, OSD,
   tray glyph. At the end of this phase the Rust `WPods.exe` replaces the C# one and talks to the C#
   service: first usable release candidate.
4. **Audio.** Mic pipeline, models, enhancement, mixer, sounds, ducking, ear pause, low-latency
   keep-alive, HD voice codecs. Compare output against the C# pipeline on recorded input.
5. **Service.** The highest-risk part: radio takeover, WinUSB (including isochronous SCO), USB/IP
   server, HCI proxy, RFCOMM/HFP AG, virtual mic, session launcher, updater. Before porting, record
   HCI/USB-IP traces from the C# service on real hardware and turn them into replay tests, since that
   code has no tests today.
6. **Installer and cleanup.** Inno Setup no longer installs .NET or WebView2; `build.ps1` builds with
   Cargo; remove the C#, C++ helper and TypeScript code; new screenshots and README.

## Phase 0 results (2026-12-14)

The spike is `crates/wair-app` (mock data, no Bluetooth). It has a main window with glass cards over a
colour field, a segmented noise-control pill and switches on springs, the nearby popup as an overlay,
and the tray icon with a menu.

| Check | Result |
| --- | --- |
| Build | Rune and its vendored forks build on Windows with stable Rust; release build about 4.5 min cold, exe 44 MB |
| Glass | `backdrop_blur` + translucent fill + hairline rim renders well inside a window |
| Glass over the desktop (popup) | Needs `windows-system-material` (Acrylic). **That feature does not compile at the pinned rev** (`Self` used in a nested `static`, `system_material/windows.rs:223` and `:253`). Report it upstream; until then the popup is a translucent white card |
| 3D animation | Animated WebP (converted from the WebM, 448×224, 180 frames, 1.2 MB) plays with alpha. Eager decode holds 90 MB; with `ImageLimits::with_stream_animations_over` it holds 1.6 MB. **Decision: frames (animated WebP), not live 3D** |
| Startup | Window up in under 0.5 s (release) |
| Idle | 0% CPU when nothing animates (Rune draws nothing at rest); about 9% of one core while the animation plays |
| Memory | 157 MB working set / 176 MB private with the window open, no animation (mostly the DX12 driver); about 30 MB more with the animation. The C# app with WebView2 uses about 199 MB private |
| Headless snapshots | `--snap`, `--window "wair-pods popup"`, `--at`; animations need `--realtime` to advance |

The popup has every view of the current app with simulated data (case open, nearby offer,
connecting, connected, failed, several nearby, AirPods Max), light and dark themes, and the timed
flows; the tray's "Popup demo" items start them. Still missing there: Esc and Ctrl+O (the popup never
takes focus), translations, and Acrylic behind the card.

Go: continue with phase 1.

## Phase 1 results (2026-12-14)

| Crate | What it has | Checked by |
| --- | --- | --- |
| `wair-ipc` | Codecs for every message on `WPods.Aap`, `WPods.Mic` and `WPods.Service`, both directions | 14 round-trip and edge-case tests, built from `Protocol.cs` and `ServicePipes.cs` (no captured traffic yet) |
| `wair-core` | `settings.json` and `keys.bin` (same files, same layout, CRLF, .NET enum and escaping rules), legacy `device_settings.jsonl` import, atomic save; `locales/*.json` with the C# pick order and en-US fill | 22 tests: a .NET-style fixture round-trips byte for byte, bad values fall back one by one, all 54 repo locales load |
| `wair-win` | DPAPI, the service pipe client (message mode, overlapped, server must be `WPodsService`), the Windows display language | 8 tests with an in-process pipe server; 2 ignored live tests (`cargo test -p wair-win -- --ignored live`) |

Checked against this machine's real files and service, read-only: the real `settings.json` loads
without warnings and writes back the same values; the C# `keys.bin` decrypts with the Rust DPAPI;
the installed C# service's `WPods.Service` pipe connects, passes the owner check, and its state and
update messages decode.

Differences from the C# app, on purpose: a bad value (an unknown `micMode`, a field of the wrong
type) falls back alone, where the C# reader resets the whole file. `wair-win` uses `windows-sys`
(already in the tree through Rune) rather than `windows`; the Bluetooth, SetupAPI, BLE and media
wrappers come with the phases that use them.

## Phase 2 results (2026-12-14)

| Piece | Where | Checked by |
| --- | --- | --- |
| AAP codec and device state (`Aap.cs`, `DeviceState.cs`, `Models.cs`) | `wair-core::aap`, `device`, `models` | 13 packet tests, one per opcode family |
| Proximity adverts (`Proximity.cs`) | `wair-core::proximity`, AES-128 through CNG in `wair-win::aes` | FIPS-197 vector, the Bluetooth spec `ah` sample, an encrypted advert |
| AAP session (`AapSession.cs`): attach sequence, read loop, commands, listening-mode bookkeeping, Hearing Assist ordering, heart rate, coalesced saves | `wair-core::session`, behind a `Transport` and a `Persist` trait | 15 tests against a fake pair with timings scaled to 1% |
| Opening a channel (`ServicePipes.OpenAap`), the pipe as a transport | `wair-win::aap` | ignored live test `live_open_aap` (`WAIR_AAP_ADDRESS`) |
| Settings shared between threads, pairing dates as .NET writes them | `wair-core::profile` | 2 tests; this PC's install date formats exactly as the C# app stored it |
| Connection manager (`ConnectionManager.cs`): attach order, retries, give-up and slow retries, re-attach after no report, follow the default output, user connect and disconnect, re-pair detection, Hands-Free on attach, HD voice | `wair-core::connection`, one worker thread with a command queue, Windows behind a `Platform` trait | 15 tests against fake Windows and fake pairs |
| Bluetooth link (`BluetoothLink.cs`), Hands-Free, install dates | `wair-win::link`, `bluetooth`, `platform` | 2 ignored live tests listing this PC's pairs |
| Nearby popup logic (`NearbyService.cs`): offers on lid opening, dismissal, gone after 45 s, connect with a 10 s budget, case-opened edge | `wair-core::nearby`, behind a `NearbyHost` trait | 14 tests with a XOR stand-in for AES and scaled timings |
| BLE watcher (`wpn_ble_start`) | `wair-win::ble`, the `windows` crate's `BluetoothLEAdvertisementWatcher`, passive, filtered to Apple type 0x07 | ignored live test `live_ble_hears_proximity_adverts` |
| Default output, audio one-shot connect and disconnect (`wpn_audio_is_default_output`, `wpn_bt_connect_audio`, `wpn_bt_disconnect_audio`) | `wair-win::audio` (Core Audio, device topology, `IKsControl`), container ID from `bluetooth::container_id` | ignored live test: finds this PC's pair's container and its A2DP filter |
| Following the default output (`DefaultOutputWatcher.cs`) | `wair-win::default_output` (`IMMNotificationClient`), decision in `runtime` | build only; needs two linked pairs |
| Everything wired together | `wair-win::runtime`: one `AppEvent` stream for the app | the headless example |

Live, read-only: the `WPods.Aap` pipe connects, passes the owner check and answers the hello; with
the pair away the service answered 1167. A live session needs the pair connected and the C# app
not holding the channel (it answers 170 while it does), so it waits for the connection manager.

The session adds `Event::Ended` (the C# owner learns of the end from its read task) and a pipe
cancel that also fails calls started after it.

`cargo run -p wair-win --example headless` runs the whole core (link, manager, nearby logic, BLE
scan) against the installed service on a copy of the profile, logging Hands-Free changes instead
of making them. On this PC it finds the paired pair with its link down and opens nothing (no paging).

The helper DLL calls the core needed are now Rust; `wpods_native.dll` keeps only the media pause
and resume, the Hands-Free mic check and FTZ/DAZ, which belong to the audio phase.

## Phase 3 progress (2026-12-14)

The app runs on the real core. `wair-app::backend` starts `wair_win::runtime`, marks a snapshot dirty
on every core event and builds it 40 ms later on its own thread (core events can arrive from inside
the core's locks), then hands it to the main window and the popup. Blocking commands (connect,
disconnect, AAP writes) run on threads of their own.

| Piece | Where | Checked by |
| --- | --- | --- |
| User Connect (`ConnectCoreAsync`, `ConnectAudioAsync`): wait for a disconnect under way, through the nearby offer, Bluetooth off, page again after 6 s, 10 s budget, cancel | `wair-win::runtime::Runtime::connect` | build; needs the pair away from its other device |
| Case card policy (`CasePopupState.cs`) | `wair-app::case_popup` | 4 tests |
| Main window on live data: the pair, its status, batteries, noise control, three toggles, Connect / Disconnect / Cancel, failure toasts | `wair-app` `main.rs` | `wair-pods --live --snap main.png --at 3 --realtime` shows this PC's pair |
| Popup on live data: offers, Connecting / Connected / Failed, several pairs, the case card; Not now dismisses. A live offer shows as the case card for 3 s, so Windows' own reconnect never flashes the buttons | `wair-app::popup::live` | live, AirPods Pro 2 |
| Status per pair, as `TrayApp.Conn` picks it | `wair-app::backend` | live |
| Translations from `src/WPods/locales` (settings' language or Windows'), `--lang` for snapshots | `wair-app::i18n` | it-IT snapshots |
| Custom 48 pt titlebar; pages below home show back and their title | `wair-app` `main.rs` | snapshots |
| Home: noise control, microphone side, five feature switches, More | `wair-app::pages` | `--demo` snapshots |
| Controls: double-press speed, hold duration, press-and-hold cycle, conversation awareness, tone volume | `wair-app::pages::controls` | `--demo --page controls` snapshots |

Live test (2026-12-14, AirPods Pro 2, WPods app closed, its service running): the BLE scan decrypts
the case adverts (batteries, lid, bud in case) and makes the offer on lid open; the app attaches
through the service (handshake, Ready, settings applied, keys matching); the link drops on lid close
as expected. While the C# app runs it keeps the channel and our attach gets Win32 error 170.

Until this app replaces the C# one it works on a copy of the profile (`--real-profile` for the real
one). `--demo` shows a connected pair with simulated settings. Dependencies build at opt-level 2 in
dev, since unoptimized the popup lagged.

| Hearing Assistance: Hearing Aid, Media Assist (music, calls); off and dimmed until hearing is set up on an iPhone | `wair-app::pages::hearing` | `--demo --page hearing`; live shows them off (not set up) |
| Windows settings: Hands-Free per pair, Start with Windows (HKCU Run `wair-pods`, also a tray check item), case popup, language | `wair-app::pages::windows`, `wair-win::startup` | `--demo --page windows` |
| Language: every locale by its own name; picking one redraws the window and tray at once | `wair-app::pages::language` | `--demo --page language` |
| Legal page and home's footer; notices and licence open in the default viewer | `wair-app::pages::legal` | `--demo --page legal` |
| First run (Start with Windows, terms), empty state (Bluetooth settings, pairing), pair guide, pair picker | `wair-app::pages` | `--demo --first-run`, `--no-pairs`, `--page pair`, `--two-pairs` |

Added on 2026-12-14/15:

| Piece | Where | Checked by |
| --- | --- | --- |
| Tray icon with the battery (after `TrayIconRenderer.cs`): ring, arc (green while charging), wair-pods' mark inside so the icon is recognisable, light and dark taskbar, 16 to 48 px; tooltip with every level. Optional percentage inside the ring from 20 px (issue #15). The popup demos are in its menu only with `--demo` | `wair-app::tray_glyph` | glyph sheets (`dump_glyphs`); seen in the real tray (before the mark) |
| Global hotkeys (`Hotkeys.cs`): the 22 actions that need no audio pipeline, defaults, conflicts, taken keys, the notification card (`osd.tsx`) | `wair-app::hotkeys`, `wair-app::osd` | 5 tests, OSD scenes; not yet pressed live |
| Dark theme and the Theme setting (light, dark, auto) | `wair-app::ui`, Windows page | snapshots in both themes |
| Interface after Apple's HIG (apple-design-skill): grouped background, solid inset-grouped surfaces with hairlines, system colours, green switches, the listening modes with icons; Liquid Glass only on the floating bar (Rune's backdrop blur, 24 pt, 1.4x saturation, 72 % veil), as the HIG keeps glass off content. Replaces the per-card lens, which the user found heavy | `wair-app::ui`, `pages`, `main` | snapshots in both themes, scrolled; not yet seen in the real window |
| Heart rate row: switch, reading, note | `wair-app::pages` | `--demo` snapshot |
| Connect when the case opens (issue #55), opt-in | Windows page, `backend::connect_on_case_open` | build; needs AirPods and a phone |
| `state.json` and `--listening-mode` for other apps (issue #54); the app now runs once | `wair-app::external` | second launch handed over, file written |

Upstream issues and pull requests are triaged in `docs/upstream-triage.md`; what this branch already
fixed is listed at its end.

Still to port: with phase 4, the mic modes, mixer, HD voice, latency, enhancement, the hotkeys that
need them (mic, mixer, low latency), hotkey sounds and the first run's microphone line; the Hotkeys
settings page (shortcut capture); with the service, the unsupported adapter and restart pages. The
popup and the notification stay solid: Acrylic (`windows-system-material`) does not build at the
pinned Rune revision, and a lens needs a backdrop those transparent windows don't have.

## Phases 4 to 6 progress (2026-12-15)

All ported, checked by build, clippy and tests only: nothing below has run on real AirPods or the
real adapter yet.

| Piece | Where | Checked by |
| --- | --- | --- |
| DSP, enhancement chains, ONNX/DeepFilterNet/RNNoise/WebRTC stages, model catalog | `wair-audio::{dsp,enhance,models}` | tests, real DLLs from `.build\native\bin` |
| AAC-ELD decoder, HD voice decoder/encoder (mSBC, CVSD, LC3) | `wair-audio::codec` | tests; LC3 round trip |
| liblc3 1.1.3 vendored and built with `cc` (was in `wpods_native.dll`) | `crates/wair-audio/liblc3`, `build.rs` | LC3 tests |
| Mixer engine, loopback (Rust WASAPI), ear pause, ducking, low-latency keep-alive | `wair-audio::{mixer,media}`, `wair-app::audio` | tests, demo snapshots |
| Mic pipeline (`MicPipeline.cs`), virtual mic client (`VirtualMic.cs`) | `wair-audio::{pipeline,virtual_mic}` | 42 tests with fakes |
| Mic UI: home group, Mic modes, Voice enhancement, HD voice, low mic latency, mic hotkeys | `wair-app::pages` | demo snapshots |
| Jitter buffer (`jitter.cpp`) | `wair-core::jitter` | tests |
| Service: HCI proxy, AVDTP hold, HD voice link, RFCOMM, HFP AG | `wair-service::{hci,rfcomm,hfp_ag}` | byte-exact tests |
| Service host, CLI, log, pipes, updater, session launcher, WinUSB, usbip, radio driver | `wair-service` | tests (pipes end to end) |
| Engine, radio link, virtual mic device | `wair-service::{engine,radio_link,mic_device}` | tests with fake platform/device |
| Installer without .NET/WebView2, upgrade from the C# install by `--stop` handover | `installer/wair-pods.iss`, `build.ps1` | ISCC compile on a dummy tree |
| Icon, version info, manifest | `build.rs` of app and service | exe properties |

`wpods_native.dll` is no longer used by anything. Since then:

- The Rust service runs on the real adapter: takeover, usbip attach, virtual mic, AAP, listening
  modes, ear pause and a Google Meet call. With the release app the mic conceals 0.15 % of the
  audio (2 dropouts in 39 s, 71 ms delay); a debug build conceals about 13 %.
- The C#, C++ helper and TypeScript code are removed (phase 6).
- Hotkeys keep the layout's virtual keys and register through the active layout's scan codes;
  punctuation keycaps show the layout's characters; "Also runs" lists use ICU's list format; no
  nearby offers while the adapter is unsupported.
- The README screenshots come from the Rust app (`--demo` and the overlay scenes, at 2x).

## Risks

- **Service rewrite (phase 5):** timing-sensitive Bluetooth and USB code with no tests. Mitigation:
  trace-based replay tests first; keep the C# service shippable until the Rust one matches it.
- **Rune churn:** pre-release API. Mitigation: pin one rev per phase; bump between phases only.
- **Video:** no Windows player in Rune (see above).
- **Native audio libraries:** FFmpeg, liblc3, webrtc-apm and ONNX Runtime stay native DLLs behind FFI;
  they keep their licences (FFmpeg LGPL) and SHA-256 pins in `native/PROVENANCE.txt`.
- **Hardware:** most of phases 2, 4 and 5 can only be verified with real AirPods and a supported USB
  Bluetooth adapter.

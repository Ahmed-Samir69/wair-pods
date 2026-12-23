# Upstream triage: open issues and pull requests

Snapshot of the upstream C# WPods repository on 2026-12-14: 36 open issues (#3 to #61) and 5 open
pull requests (#28, #46, #48, #49, #50), read with their comments and full diffs, and checked against
the Rust rewrite on `feat/rune-rewrite`.

**Important baseline note.** Our C# reference under `src/` is upstream `c250800` (before v0.4.5).
Upstream `main` has five commits we don't have: `ab64181` (usbip low-latency receive mode),
`27509a1` (newer MediaTek register requests), `c29eb77` (Hands-Free turned off only after the
audio is set up), `c372f0d` (mic unplugged when idle, A2DP restart after the mic stops, dead radios
handed back, AVDTP channel tracking), and `30dc36d` (the case battery popup, which came from this
fork and is already in Rust). Phase 5 should be ported from upstream `main`, not from our `src/`.
Of these, only `c29eb77` touches code we have already ported (`wair-core::connection`).

Status keys used below: **Same bug** (the Rust port has the same defect), **Not handled**,
**Partly**, **Handled**, **Not ported** (the code lives in a phase we haven't started).
Effort: S = under a day, M = a few days, L = a week or more or open-ended.

## Summary

### Pull requests

| # | Title | Area | Phase | Status in Rust | Effort |
| --- | --- | --- | --- | --- | --- |
| 28 | feat: native Windows on Arm (Arm64) build and installer | build/installer | 4, 5, 6 | Not ported | M |
| 46 | fix(service): finish the stream restart when the AirPods refuse it | service (AVDTP) | 5 | Ported: commit 1 only, with upstream `c372f0d` | M |
| 48 | fix: address concurrency, resource lifetime, protocol, and UI state bugs | all | 3, 4, 5 | 3 fixes apply to ported code (Same bug) | S (ported part) / M |
| 49 | Heart rate overlay | UI | 3 | Not handled | M-L |
| 50 | feat(service): optionally keep Bluetooth off a Zigbee channel | service (HCI) | 5 | Not ported | S |

### Issues

| # | Title | Area | Phase | Status in Rust | Effort |
| --- | --- | --- | --- | --- | --- |
| 3 | adapter compatibility issue | audio/mic | 4 | Not ported | needs info |
| 4 | AirPods Max 1 microphone silent in WPods v0.4.2 on Intel AX211 (8087:0033) | audio/mic | 4 | Partly (model flag) | L |
| 7 | Mic not detecting | audio/mic | 4 | Partly (model flag) | L |
| 8 | problem z BT po restarcie (Bluetooth gone after restart) | service/adapter | 5 | Not ported | M |
| 10 | one ear stops working after leaving any type of call aka; discord call- Airpods Pro 3 | service (AVDTP) + audio | 4, 5 | Not ported | M-L |
| 11 | Unable to get Airpods connected as HEADSET | conn (Hands-Free) | 3 (core) | **Same bug** | S |
| 13 | I wanted to tip you on Koffi but PayPal payments are broken | non-code | - | n/a | - |
| 15 | Battery % on task bar | UI/tray | 3 | Partly (ring + tooltip) | S-M |
| 17 | MediaTek MT6639 (0489:E13A) support & stereo recovery after Discord calls | service/adapter | 5 | Not ported | L |
| 18 | Auto Connect | conn/audio | 3 (core) | Partly (needs #11) | S |
| 20 | CSR8510 A10 (0A12:0001) / AirPods 4 ANC: stereo output missing after case reconnect | service/audio endpoint | 5 | Not ported | L |
| 21 | [Realtek 0BDA:4852] AirPods Pro 2 (Type-C) connect to Windows but get stuck connecting in WPods | service (takeover) | 5 | Not ported | M |
| 23 | MediaTek adapter (USB 0489:E111): Bluetooth stops working after WinUSB takeover (BTHUSB code 10) | service/adapter | 5 | Not ported (fixed upstream) | S |
| 25 | BSOD PFN_LIST_CORRUPT (0x4E) in BTHport.sys a few seconds after connecting AirPods Pro 2 (MediaTek 13D3:3567) | service/usbip (BSOD) | 5 | Not ported (fixed upstream, unconfirmed) | S |
| 26 | Repeated BSOD: PFN_LIST_CORRUPT (0x4E) after installing WPods | service/usbip (BSOD) | 5 | Not ported (fixed upstream, unconfirmed) | S |
| 27 | Bluetooth doesnt work | service/adapter | 5 | Not ported | M |
| 29 | Audio is not playing in airpods pro 3 | audio endpoint + service | 3/4, 5, 6 | Not handled | M |
| 34 | One AirPod stops working when closing a game (Valorant, Fortnite) | audio/service + settings | 3, 4, 5 | Not handled | S (setting) / M-L |
| 35 | Service turns off USB auto-suspend on the Bluetooth adapter, keeping the xHCI controller active in Modern Standby | service/power | 5 | Not ported | M |
| 36 | Xbox Wireless Controller (BLE) pairs but gets no input through the usbip virtual adapter - HID service (0x1812) never enumerated | service (HCI proxy) | 5 | Not ported | M-L |
| 37 | Can pair Airpods Pro 2 Usb c fine but trying to connect after connecting to my phone does not work | UI message + link | 3, 5 | Not handled | S-M |
| 38 | MediaTek MT7922 (13D3:3567) stops answering USB control requests (Win32 error 121) mid-session, and only a cold boot brings Bluetooth back | service/adapter | 5 (+3 page) | Not ported | M |
| 40 | Feature idea: option to turn the WPods microphone off completely | audio/mic + service | 4, 5 (+3 toggle) | Not handled | M |
| 44 | Airpods 2 pro | conn/audio | 3 (core) | Partly (needs #11) | S |
| 45 | Installing WPods makes TP-Link Archer TBE552E Wi-Fi/BT PCI-E card with MediaTek MT7927 combo chipset stop working | service/adapter | 5 | Not ported | M |
| 51 | [MediaTek Bluetooth Adapter] disconnects bluetooth mouse and requires uninstall/reboot to recover | service/adapter | 5 | Not ported | M |
| 52 | Bluetooth isn't working | service/installer | 5, 6 | Not ported | M |
| 53 | Heart rate does not resume after taking AirPods out and putting them back in (UI keeps the last value) | protocol/AAP | 3 (core) | **Same bug** | S-M |
| 54 | Expose AirPods state to other apps (I built a companion widget on top of the log) | UI/app IPC | 3 | Not handled | M |
| 55 | Autoconnect on Case Open | BLE/nearby + conn | 3 (core) | Not handled | M |
| 56 | Intel Dual Band Wireless-AC 826x + AP Pro 3 - Adapter Report | conn/audio | 3 (core) | Partly (needs #11) | S |
| 57 | Conversation awareness control other audio devices | audio (ducking) | 4 | Not ported | S |
| 58 | Not connecting | service (AAP attach, 0.4.5 regression) | 5 | Not ported | M |
| 59 | Stereo mic always silent (peak 0) on AirPods Pro 2 with TP-Link UB500 (2357:0604); AAP channel reopens every 60 s | protocol/AAP | 2/3 (core) | **Same behaviour** | M |
| 60 | Not suitable for Windows to go - system restore | installer/service | 5, 6 | Not ported | S |
| 61 | Nearby popup flickers on and off several times a second while the case is open with a bud in it (pair not connected to the PC) | BLE/nearby + popup | 3 (core) | **Same bug** | S |

## Pull requests

### #28 feat: native Windows on Arm (Arm64) build and installer

**What it changes.** `build.ps1 -Arch x64|arm64`, `Directory.Build.props` driving the RID and the
native-DLL folder, every native build script taking `-Arch` (FFmpeg cross-built with
`--disable-asm`, RNNoise with clang-cl and NEON, WebRTC APM through a meson machine file and
clang-cl, DeepFilterNet as `aarch64-pc-windows-msvc` with a 30-line clang-cl wrapper for tract's
NEON assembly, ONNX Runtime and usbip-win2 Arm64 builds pinned by hash), the Inno Setup script
taking `/DArch`, the updater picking `WPods-Setup-arm64.exe` in an Arm64 process, and
`wpn_fp_set_ftz_daz` setting FPCR.FZ on Arm64 instead of MXCSR.

**Sound?** Careful work, numerically checked (Arm64 vs x64 DSP output compared). Not run with
AirPods on Arm64 at all; the upstream maintainer fixed three build problems on the branch and will
not merge without a hardware test. Risks: FFmpeg without assembly (fine for AAC/SBC sizes), the
tract wrapper depends on the exact `cc` crate behaviour, and most Arm64 laptops have UART
Bluetooth that the takeover cannot use (the PR documents this).

**Porting to Rust.**
- The C#-specific parts (RID, .NET runtime download, hard-coded struct offsets) disappear in Rust.
- Add `aarch64-pc-windows-msvc` to CI once phase 3 ships; first check that Rune and its vendored
  forks build for it (phase 0 only measured x64).
- Phase 4: the native DLLs stay FFI, so reuse the PR's build scripts for FFmpeg, liblc3, WebRTC
  APM, ONNX Runtime and DeepFilterNet. Using `nnnoiseless` (pure Rust) for RNNoise would remove
  one cross-build. The FTZ/DAZ call becomes a `cfg(target_arch)` helper: MXCSR `0x8040` on x86-64,
  FPCR bit 24 (FZ) through `asm!` on aarch64.
- Phase 5: the updater picks its asset by `cfg!(target_arch = "aarch64")`.
- Phase 6: the installer's `/DArch` and the Arm64 usbip-win2 package.

### #46 fix(service): finish the stream restart when the AirPods refuse it

**What it changes** (`HciProxy.Avdtp.cs` only). Commit 1: the reject's error code is read from
`l2data[3]` (byte 2 is `ACP SEID << 2`, so the old log printed `0x08` for SEID 2); `BAD_STATE`
(0x31) counts as done; a rejected SUSPEND of a post-mic restart, or a rejected START while Windows
plays, is resent after 300 ms up to twice; our back-to-back commands get different transaction
labels (`LastWindowsLabel + 8 + (sent & 3)`), and an answer must match both label and signal.
Commit 2: an *unanswered* START is resent too.

**Sound?** Commit 1 is correct per the AVDTP spec and is covered by the author's 13-case harness.
Commit 2 is a trade, not a fix: on hardware the retries made Windows rebuild the A2DP channels,
which gave about 43 s of silence on both buds instead of one silent bud. The author proposes
dropping it, and so do we. Small risk: with 4 rotating labels near Windows' last label, a burst of
Windows commands can still reuse one of ours. The A2DP hold stays on while a SUSPEND retry waits,
so the gap can grow to about 1 s.

**Porting to Rust (phase 5).** In the future `wair-service` HCI proxy's AVDTP module, model "our
command" as `{ label, signal, retries_left, id }`, parse START/SUSPEND rejects as
`[hdr, sig, seid<<2, err]`, treat `0x31` as done, retry rejects only, and match answers on
`(label, signal)`. Turn the author's simulation cases into replay tests. Port it with upstream
`c372f0d` (the restart itself), which our `src/` lacks. The real fix for #10 (don't STOP the mic
while a worn bud plays) belongs to the phase 4 mic pipeline.

### #48 fix: address concurrency, resource lifetime, protocol, and UI state bugs

One audit PR split by subsystem. Each fix below has a verdict and a place in Rust. **Fixes that
apply to code we have already ported are in bold.**

Service (`WPods.Service`), phase 5, nothing ported yet:

1. `WinUsb.cs` `IsoPipe`: a `SemaphoreSlim(Slots)` keeps `Submit` from reusing a slot whose
   OVERLAPPED is still in flight. The bug is real. Risk: `_slots.Wait()` blocks *inside RadioLink's
   iso lock*, so a slow completer stalls every iso submission. If `Free()` disposes the semaphore
   while a `Submit` waits, it throws. In Rust, use a slot pool with a non-blocking acquire that
   fails the URB when full.
2. `HciProxy.FeedEventsLocked`: adds `_eventsOut.End()` after each event. **Important**: the
   `ByteQueue` doc says one transfer must never carry two packets ("Windows' stack relies on it"),
   but events never got the end marker, so queued events could be merged into one interrupt IN
   transfer. That is a plausible cause of #36 (BLE GATT discovery stalls after the first service)
   and worth testing there. In Rust: one HCI event per interrupt transfer.
3. `HciProxy.Voice`: `RestartWanted` when an HD voice start arrives while the link is stopping.
   Sound.
4. `HciProxy.Avdtp`: (a) track L2CAP Disconnection Request/Response so a reopened media channel is
   not taken for signaling. The CID offsets are right for both directions. (b) Defer the forged
   answers to Windows until the whole multi-packet transfer is known to be dropped. Both sound.
5. `RadioLink.CloseIso`: stop the voice pipes when `SET_INTERFACE` changes their alternate setting.
   Sound.
6. `Pipes.cs`: bounded per-client channels with `DropOldest` instead of blocking writes under a
   lock. Good idea. For the status pipe, though, `DropOldest` can drop a state message. In Rust,
   coalesce to "latest state + latest update" per client rather than drop.
7. `UsbIp.cs`: usbip.exe's PID becomes a `TaskCompletionSource`, so a fast loopback connection
   isn't refused before the PID is known. Sound.
8. `Updater.cs`: rerun when "Update now" arrives during a check, guard the timer after dispose,
   dispose registry keys. Sound but a large rewrite of the loop; port the behaviour, not the code.
9. `Engine.AttachMic`: store `mic.Product` (with the `A2DP, ` / `HD, ` prefix) so switching
   A2DP/HD refreshes the endpoint name. Sound.
10. `Rfcomm.Credits`: bounds check. Sound; in Rust `slice.get()` covers it.
11. `RadioDriver.RestoreNative` (**not in the PR description**): removes WPods' function interface
    GUID from the device's `DeviceInterfaceGUIDs` when handing the adapter back. Probably correct
    cleanup, but it edits the device's registry key; verify on hardware before porting.

Native helper, phase 4:

12. `mixer.cpp`: unsigned underflow of `m_head - m_pos`. Real bug; in Rust use signed or checked
    arithmetic (an unchecked `u64` subtraction would panic in debug builds).
13. `mixer.cpp`: event handles declared before the `IAudioClient` so they outlive it, plus `Stop()`
    in destructors. **Note for Rust: struct fields drop in declaration order, the reverse of C++
    destruction order**, so declare the client *before* the event handle to keep the same lifetime.
14. `mixer.cpp`: NaN gain sanitized before the clamp. Same need in Rust (`f32::clamp` keeps NaN).
15. `wpods_native.cpp`: RAII lock guard. Not applicable in Rust (`MutexGuard`).

App audio, phase 4:

16. `ConversationDucker.Dispose`: unsubscribe, release the enumerator, guard the timer. Sound; a
    `Drop` impl in Rust.
17. `AacDecoder` double free, 18. `VoiceEncoder` leaked wait handle: not applicable with owned
    Rust types.
19. `VoiceDecoder`: grows its buffers for large AAC-ELD units. Fixes an overflow but grows without
    limit on malformed input; in Rust cap the unit size and drop oversized ones.
20. `Sounds.cs`: clear `_playing` before `Start()`. Sound; port with the sound cues.

App core and UI:

21. **`NearbyService.OnExpiry` resets `BudInCase`**. Applies: `crates/wair-core/src/nearby.rs:699-700`
    resets `present` and `lid_open` but not `bud_in_case`, so the first advert after a 45 s absence
    can miss the "bud left the case" edge or fake one. S.
22. **`NearbyService`: the case-opened edge uses the advert's model (`model.SingleBattery`)**.
    Applies: `nearby.rs:312` looks the model up from `pair.model_number`, which is empty until a
    session reported it, so an AirPods Max seen before its first attach raises `CaseOpened`. Use
    `model.single_battery` (already in scope at line 301). S.
23. `NearbyService.Refresh` guarded after dispose. Minor in Rust: `Nearby::refresh` (around
    `nearby.rs:371`) doesn't check `st.stopped`; harmless but cheap to add.
24. **`AapSession.DisposeAsync` / `SetHeartRateAsync` race**. Applies in another form:
    `Session::close` (`crates/wair-core/src/session.rs:277-295`) takes and joins the heart-rate run,
    but `set_heart_rate` (`session.rs:875-903`) can still spawn a new `aap-heart-rate` thread after
    that, which nobody joins. Check a closing flag under the `heart_rate` lock. S. (The C# fix
    awaits the write gate in `finally`, which can hang if a write is stuck; our 5 s write timeout
    avoids that.)
25. `TrayApp.Commands`: catch `IOException` / `UnauthorizedAccessException` from settings saves.
    Already handled in Rust: settings writes return `io::Result` and `backend.rs` logs or toasts
    them (`set_hands_free_off`, `save_ui`).
26. `TrayApp.Hotkeys`: resend the OSD `init` when a parked OSD wakes. Remember it when porting the
    OSD (phase 3; an uncommitted `crates/wair-app/src/osd.rs` appeared while this was written).
27. `home.tsx` / `state.ts`: clear the optimistic "disconnecting" mask on Connect. Not applicable:
    the Rust app has no optimistic mask (`backend.rs:403-410` reads the manager's state).

### #49 Heart rate overlay

**What it changes.** A topmost, per-pixel-alpha layered window drawn with GDI+ (`HeartOverlay.cs`,
about 600 lines) that shows the AirPods Pro 3 BPM over games: click-through when locked, drag and
wheel-resize when unlocked, position presets, three styles (heart + number, number, live graph),
fixed or zone colour, opacity, size, backdrop, "hide when no reading", and auto-start of heart rate
on connect. Settings live in `settings.json` under `heartOverlay` with clamping (`Normalize`). A
new settings page and an entry on the Windows settings page come with it.

**Sound?** Reasonable design, not tested on hardware, English strings only. Points to watch: a
33 ms frame timer runs while the heart animates (some CPU while gaming), every wheel step saves
`settings.json`, and re-asserting topmost every 2 s can fight other topmost windows. Exclusive
fullscreen hides it (a Windows limit). It also answers most of #54's request.

**Porting to Rust (phase 3; data from `wair-core::session` heart rate, already ported).**
- `wair-core::settings`: a `HeartOverlay` struct with the same JSON names and clamping, so a file
  written by an upstream build round-trips. Today unknown top-level keys are dropped on save.
- The window: Rune's `App::overlay` gives a `WS_EX_NOACTIVATE` tool window. Check that it can be
  click-through (`WS_EX_TRANSPARENT | WS_EX_LAYERED`). If not, a small raw layered window drawn
  with `tiny-skia` (already used by `tray_glyph.rs`) and `UpdateLayeredWindow` is cheaper than a
  Rune surface while a game runs.
- `backend.rs`: auto-start heart rate once per attach when the overlay is on.
- `pages.rs`: an overlay page and a row on the Windows page (`pages.rs:424`).
- Do it after the #53 fix, or the overlay shows a stale value as "live".

### #50 feat(service): optionally keep Bluetooth off a Zigbee channel

**What it changes.** If `HKLM\SOFTWARE\WPods\Service\AfhAvoidZigbeeChannel` holds 11-26, the
service sends `Set_AFH_Host_Channel_Classification` (0x0C3F) after each ACL connection, marking the
Bluetooth channels within 4 MHz of that Zigbee channel as bad (9 of 79). README section with the
`reg add` line. The measured gain is from an earlier hard-coded build; this form is untested.

**Sound?** The command and channel map are right (bit 79 stays 0; 70 channels left, well above the
minimum of 20). Risks: the service has **one** own-command slot (`_ownOpcode`, upstream
`HciProxy.Voice.cs:78`). Sending this at every link-up can overwrite a pending own command (a
voice-link or QoS command), and that command's status would then be forwarded to Windows, which
never sent it. Sending it per connection is also redundant: the classification is
controller-wide, and only an HCI_Reset clears it. Finally, Windows' own stack can send its own
0x0C3F, which overrides ours.

**Porting to Rust (phase 5).** In the HCI proxy, keep own commands in a queue keyed by opcode
instead of a single slot. Send the classification once after controller init and again after
every Windows HCI_Reset. Read the same registry value for compatibility. A UI toggle can come
later on the Windows settings page. S.

## Issues

Each entry: area; what upstream did; Rust status with pointers; the Rust work and its phase;
hardware needs.

### #3 adapter compatibility issue
- Area: audio/mic (Intel 8087:0A2B, AirPods Pro 2, A2DP mic records silence, v0.4.1).
- Upstream: asked for logs twice, then for a retest on the latest version; many mic fixes since. No reply.
- Rust: the virtual mic is still the C# service's; app mic pipeline not ported.
- Work: nothing specific; covered by phase 4 parity. Treat as stale until a retest.
- Hardware: Intel 0A2B adapter.

### #4 AirPods Max 1 microphone silent in WPods v0.4.2 on Intel AX211 (8087:0033)
- Area: audio/mic.
- Upstream: older models (AirPods 1-3, Pro 1, Max 1) have no stereo-mic path; an "Unsupported"
  state was added, plus experimental HD voice (0.4.3); AAC-ELD work is ongoing. Label "waiting for
  hardware".
- Rust: Partly. `wair-core::models::has_stereo_mic` (`models.rs:87`) flags these models and the
  backend carries it (`backend.rs` `Pair.stereo_mic`); the mic UI and HD voice come with phase 4.
- Work: phase 4: HD voice codecs, then the AAC-ELD path once upstream has a working one.
- Hardware: AirPods Max 1 (we don't have one).

### #7 Mic not detecting
- Area: audio/mic (AirPods Pro 1). Same cause as #4. A later comment about no sound on Pro 2
  belongs to #11.
- Upstream/Rust/work: as #4. Hardware: AirPods Pro 1.

### #8 problem z BT po restarcie (Bluetooth gone after restart)
- Area: service/adapter (Intel 8087:0AAA).
- Upstream: 0.4.4 stopped usbip-win2's shutdown task from unplugging the virtual adapter; 0.4.5
  hands the adapter back after 3 failed starts in 10 minutes (`c372f0d`). Waiting for logs.
- Rust: Not ported.
- Work (phase 5): keep both behaviours; port from upstream `main`.
- Hardware: an adapter that fails after reboot.

### #10 one ear stops working after leaving any type of call aka; discord call- Airpods Pro 3
- Area: service (AVDTP) and audio (mic START/STOP policy). Seen on Intel, Realtek and MediaTek,
  AirPods Pro 2/3, AirPods 4 ANC and 5.
- Upstream: 0.4.5 restarts A2DP (SUSPEND/START) when the AirPods report their mic off. It still
  reproduces: a rejected SUSPEND ended the restart, and the error byte was misread. PR #46
  addresses that. A commenter proposes not sending STOP at all while a worn bud plays: keep the
  uplink for 60 s after the last capture, then STOP only when no bud is worn or the sink is
  suspended, with the restart only as a fallback.
- Rust: Service part ported: the restart from `c372f0d` with #46 commit 1 (`hci/avdtp.rs`). The
  mic pipeline's linger is not.
- Work: Phase 4: the linger and playback gate in the
  app's mic pipeline (it knows capture state; the sink state must come from the service, so the
  pipe protocol may need a "sink streaming" flag). This is also the fix for #34.
- Hardware: yes; reproducible with a dictation app opening the mic every few seconds while music
  plays.

### #11 Unable to get Airpods connected as HEADSET
- Area: conn (Hands-Free toggling); also a Qualcomm adapter that stops answering after a service
  restart without reboot.
- Upstream: root cause found from a user's logs: turning Hands-Free off during the first connect,
  while Windows sets up the audio endpoints, leaves "Headphones" broken. **Fixed in 0.4.5 by
  `c29eb77`**: if Hands-Free must go off and is on in Windows, wait 10 s, keep waiting while call
  audio is on, then recheck that the session is the same and the setting still wants it off. One
  reporter still can't get Hands-Free off to work (logs pending).
- Rust: **Same bug.** `crates/wair-core/src/connection.rs:947-971` (`hands_free_on_attach`) applies
  the policy at once on attach.
- Work (now, S): port `c29eb77`. Add `fn hands_free_enabled(&self, address) -> bool` to the
  `Platform` trait (`connection.rs:36-57`), backed by the existing private
  `wair_win::bluetooth::hands_free_enabled` (`bluetooth.rs:144`). In `hands_free_on_attach`, wait
  `timings.ms(10_000)` in a loop while `session.call_audio()` (`session.rs:252`), then recheck
  that the attached session is unchanged and the setting still wants it off. Add tests in
  `connection/tests.rs` with scaled timings. The Qualcomm restart problem is phase 5.
- Hardware: any AirPods for the check; the original failure needs a fresh pairing.

### #13 I wanted to tip you on Koffi but PayPal payments are broken
- Non-code (donations). Answered upstream. Nothing for us.

### #15 Battery % on task bar
- Area: UI/tray.
- Upstream: declined for now (ring plus tooltip; a number is hard to read at tray size).
- Rust: Partly. `crates/wair-app/src/tray_glyph.rs` draws the ring (`render`, line 204) and the
  tooltip with every level (`for_snapshot`, lines 259-300).
- Work (phase 3, S-M, optional): an opt-in "number in the tray icon" setting: draw the lower bud's
  percentage with tiny-skia for the 16/20/24/32 px renditions, and fall back to the ring under 20 px.
- Hardware: none.

### #17 MediaTek MT6639 (0489:E13A) support & stereo recovery after Discord calls
- Area: service/adapter, plus the stereo recovery of #10.
- Upstream: 0.4.5 has the A2DP restart and the newer MediaTek register forms; the reporter was asked
  to try the stock driver path before upstream considers the fork's firmware loader (loading the BT
  firmware from the installed MediaTek driver through WinUSB). Also open: a second Bluetooth
  device (a video editing controller) fails to read its battery while WPods is active.
- Rust: Not ported.
- Work (phase 5): port `27509a1`; consider a firmware-loader path for MT6639/MT7927 if the stock
  path stalls at HCI_Reset.
- Hardware: MT6639/MT7927.

### #18 Auto Connect
- Area: conn/audio: no sound after the AirPods connect on their own, fine after a manual
  Disconnect + Connect. A sound-routing app (SteelSeries Sonar) may be involved.
- Upstream: points to #11 (fixed in 0.4.5) or to Windows not connecting the audio; logs requested.
- Rust: Partly: the #11 fix is missing.
- Work (now): the #11 port. Optional follow-up if logs show the A2DP endpoint never activates: after
  attach, if the pair's render endpoint isn't active within some seconds, issue the one-shot
  reconnect (`wair_win::audio::connect`, `audio.rs:61`), which the user Connect path already uses.
- Hardware: yes.

### #20 CSR8510 A10 (0A12:0001) / AirPods 4 ANC: stereo output missing after case reconnect
- Area: service (AVDTP channel tracking) and Windows audio endpoint.
- Upstream: 0.4.5 took part of the reporter's analysis (pending/refused L2CAP responses, AVDTP
  setup inside combined signaling packets) and declined an endpoint repair script. After 0.4.5 the
  output still stays "Unplugged" for over 90 s after a single-bud case reconnect, even after
  renaming the pair away from an `@` name. Native Windows Bluetooth works on the same adapter.
  Cause unknown.
- Rust: Not ported.
- Work (phase 5): record a failing reconnect as a replay test before porting the AVDTP tracking;
  PR #48 item 4a (L2CAP disconnect tracking) is a candidate fix.
- Hardware: CSR8510 and AirPods 4 ANC.

### #21 [Realtek 0BDA:4852] AirPods Pro 2 (Type-C) connect to Windows but get stuck connecting in WPods
- Area: service (takeover timing).
- Upstream: root cause from `setupapi.dev.log`: takeovers started about 16 s after boot; Realtek's
  old driver took 73-75 s to unload, but WPods gave up after about 69 s and restored it. Upstream is
  "working on waiting longer" (not in `main` yet). It later worked by itself.
- Rust: Not ported.
- Work (phase 5, M): in the Rust takeover, wait for pending device installs to finish
  (`CMP_WaitNoPendingInstallEvents`) before binding WinUSB, and give the old driver's unload a
  budget well over 75 s. Same pattern as #33 upstream.
- Hardware: Realtek 0BDA:4852 for the real check; the timing logic itself is testable.

### #23 MediaTek adapter (USB 0489:E111): Bluetooth stops working after WinUSB takeover (BTHUSB code 10)
- Area: service/adapter (MT7925).
- Upstream: **fixed in 0.4.5** (`27509a1`: the `0x5E`/`0xDE` register-request forms are handled
  like `0x42`/`0xC2`), confirmed by the reporter; plus the automatic hand-back after 3 failures. The
  issue can be closed upstream.
- Rust: Not ported.
- Work (phase 5, S): port `27509a1` and the hand-back logic from `c372f0d`.
- Hardware: MT7925 for confirmation.

### #25 BSOD PFN_LIST_CORRUPT (0x4E) in BTHport.sys a few seconds after connecting AirPods Pro 2 (MediaTek 13D3:3567)
- Area: service/usbip (kernel crash), on every adapter family.
- Upstream: likely cause is usbip-win2 0.9.8.1's zero-copy receive completing transfers while their
  buffer is still locked (usbip-win2 issue #209). **0.4.5 attaches in low-latency mode**
  (`ab64181`: `--receive-mode low-latency` when usbip-win2 is at least 0.9.8.0). Waiting for
  confirmation. Upstream #47 later showed that this mode doesn't increase mic dropouts.
- Rust: Not ported.
- Work (phase 5, S): always attach with `--receive-mode low-latency` (version-gated), pin the
  usbip-win2 version in the installer, and watch the driver project for a real fix.
- Hardware: not reproducible on demand.

### #26 Repeated BSOD: PFN_LIST_CORRUPT (0x4E) after installing WPods
- Same as #25 (CSR, Intel AX210 and others; one report only while a game with kernel anti-cheat
  runs). Same work.

### #27 Bluetooth doesnt work
- Area: service/adapter (MT7927, AirPods Max). "Partially fixed": possibly the same as #23, and
  0.4.5 hands the adapter back after 3 failures. No logs.
- Rust: Not ported. Work: phase 5 as #23. Hardware: MT7927.

### #29 Audio is not playing in airpods pro 3
- Area: audio endpoint and service. Several reporters (MediaTek 13D3:3608, MT7922, a Realtek UB500).
- Upstream: suggested the #11 workaround (no effect for one reporter) and asked for logs. A commenter
  then found a concrete cause on their machine: **the endpoint's stored device format was 48 kHz
  while the A2DP link ran at 44.1 kHz**, so shared-mode `IAudioClient::Initialize` failed with
  `AUDCLNT_E_UNSUPPORTED_FORMAT` (0x88890008). Setting the device format to 44.1 kHz with
  `IPolicyConfig::SetDeviceFormat` brought sound back without reconnecting. Upstream hasn't replied
  to that. Another reporter has no sound even after uninstalling (leftover USBip devices and the
  same stored format).
- Rust: Not handled.
- Work:
  - Phase 3/4, M: in `wair-win::audio` (Core Audio is already there, `audio.rs`), after attach
    open the pair's render endpoint. If shared `Initialize` with its mix format fails with
    0x88890008, probe `IsFormatSupported` (exclusive) at 44.1/48 kHz and log the mismatch. Later,
    behind a setting, fix it with `IPolicyConfig::SetDeviceFormat`, an undocumented COM
    interface; upstream was reluctant to change endpoints in #20.
  - Phase 5: log the codec and sample rate negotiated in AVDTP SET_CONFIGURATION.
  - Phase 6: the uninstaller removes hidden USBip host controllers and orphaned virtual adapters.
- Hardware: AirPods and an adapter that negotiates 44.1 kHz.

### #34 One AirPod stops working when closing a game (Valorant, Fortnite)
- Area: audio/service (as #10: a game opened the AirPods mic, and closing it sent STOP) plus a
  settings gap: the heart-rate switch isn't saved across restarts.
- Upstream: diagnosed as #10; suggested workarounds; "changing it so heart rate is saved" (not
  in `main`).
- Rust: Not handled. No heart-rate field in `settings.rs` (`HostSettings`, lines 87-98).
- Work:
  - Now, S: persist the heart-rate switch per pair (a new `heartRate` field; the C# app drops
    unknown fields when it saves, which is acceptable) and start it on attach through the existing
    resume path (`session.rs:214`, `624-628`).
  - Phases 4 and 5: the #10 work.
- Hardware: AirPods Pro 3 for heart rate.

### #35 Service turns off USB auto-suspend on the Bluetooth adapter, keeping the xHCI controller active in Modern Standby
- Area: service/power (`WinUsb_SetPowerPolicy(AUTO_SUSPEND, 0)` and a held 1 ms timer).
- Upstream: not convinced auto-suspend is the cause (WinUSB ignores it without `DeviceIdleEnabled`,
  and some adapters lose firmware when suspended). Asked for three sleep-study runs. No fix.
- Rust: Not ported.
- Work (phase 5, M): don't hold `timeBeginPeriod(1)` while no audio streams; release it on suspend
  and take it again on resume. Measure before changing the power policy.
- Hardware: a Modern Standby laptop.

### #36 Xbox Wireless Controller (BLE) pairs but gets no input through the usbip virtual adapter - HID service (0x1812) never enumerated
- Area: service (HCI proxy). A BLE keyboard fails too; it worked before WPods on the same adapter.
- Upstream: nothing in WPods rewrites LE traffic; suspects event/ACL ordering between the interrupt
  and bulk pipes; has logs, no fix. Declined a "give the adapter back" setting.
- Rust: Not ported.
- Work (phase 5, M-L): (1) frame **one HCI event per interrupt transfer** (PR #48 item 2: the C#
  proxy can merge queued events into one transfer, contrary to its own invariant; a lost
  Encryption Change or LE event would stall GATT discovery exactly like this). (2) Keep the order
  between an event and the ACL data that follows it for the same handle. Test with an LE HID device.
- Hardware: a BLE HID gamepad or keyboard.

### #37 Can pair Airpods Pro 2 Usb c fine but trying to connect after connecting to my phone does not work
- Area: UI message and link. The logs show the link closing at once with an authentication
  failure (HCI reason 0x05), not the pair being busy with the phone. Re-pairing fixes it for
  hours.
- Upstream: "changing the message" (not in `main`); asked whether it fails without the phone.
- Rust: Not handled. `crates/wair-app/src/backend.rs:301-303` shows "Connected to another device"
  whenever the pair advertises nearby with its link down, and a failed Connect toasts a generic
  failure (`wair-win/src/runtime.rs:42-51`, `Connected::Failed`).
- Work: now (S-M): in `Runtime::connect`, tell "the link came up and dropped within about 2 s" apart
  from "no link" (a new `Connected::Dropped`). Toast "the connection closed right away; try removing
  and pairing again". The real reason (0x05) needs the service to report HCI disconnect reasons on
  the status pipe (phase 5, plus a `wair-ipc` message).
- Hardware: hard to reproduce.

### #38 MediaTek MT7922 (13D3:3567) stops answering USB control requests (Win32 error 121) mid-session, and only a cold boot brings Bluetooth back
- Area: service/adapter: the chip hangs; even the native driver times out; only a full power-off
  brings it back. The app kept showing "Connected" for minutes.
- Upstream: no reply yet.
- Rust: Not ported.
- Work: phase 5 (M): count error 121 on control transfers. After a few in a row, stop retrying,
  report a new service state ("adapter not responding, shut the PC down fully"), and show it on
  the adapter/restart page (phase 3, waiting for the service). A MediaTek subsystem reset like
  Linux's is possible but risky.
- Hardware: MT7922.

### #40 Feature idea: option to turn the WPods microphone off completely
- Area: audio/mic and service: a per-pair switch so no virtual mic is plugged in and no mic
  START/STOP is ever sent. That also avoids #10 and #34 for people with another mic.
- Upstream: no reply; one supporting comment.
- Rust: Not handled.
- Work: phase 3 can add the setting (`HostSettings`, `settings.rs:87`) and the switch on the
  Windows page (`pages.rs:424`), but it has no effect until the service stops plugging in the mic
  (upstream `Engine.AttachMic`; a pipe message, or phase 5) and the phase 4 mic pipeline skips
  START/STOP. M overall.
- Hardware: any AirPods.

### #44 Airpods 2 pro
- No sound after boot-time auto-connect until a manual reconnect. Same as #18 and #56; probably #11
  or #29. Work: the #11 port, then logs. S.

### #45 Installing WPods makes TP-Link Archer TBE552E Wi-Fi/BT PCI-E card with MediaTek MT7927 combo chipset stop working
- Area: service/adapter (0489:E116). No reply; log attached (0.4.5).
- Rust: Not ported. Work: phase 5: same MediaTek family as #23/#27/#17; check the hand-back path
  works. Hardware: MT7927.

### #51 [MediaTek Bluetooth Adapter] disconnects bluetooth mouse and requires uninstall/reboot to recover
- Area: service/adapter (0489:E0F6): after the takeover a paired mouse was forgotten and wouldn't
  pair again. No reply, no logs.
- Rust: Not ported. Work (phase 5): check that link keys survive the switch to the virtual adapter
  (same address, same key store); add a test with a non-AirPods device to the takeover checks.
  Hardware: MediaTek E0F6.

### #52 Bluetooth isn't working
- Area: service and installer (Intel AX210): Bluetooth missing from Device Manager after a restart,
  and still missing after uninstalling, restoring and reformatting, which points to a chip or
  firmware state (compare #38, where only a full power-off helped).
- Upstream: no reply.
- Rust: Not ported. Work: phase 6: the uninstaller restores the native driver and removes the
  virtual devices; document "shut down fully, power off for 10 s". Hardware: AX210.

### #53 Heart rate does not resume after taking AirPods out and putting them back in (UI keeps the last value)
- Area: protocol/AAP (session). The pair ends the stream when both buds leave the ears and needs a
  new stream request; the app neither notices nor marks the value stale.
- Upstream: no reply.
- Rust: **Same bug.** `crates/wair-core/src/session.rs:912-932` (`run_heart_rate`) returns after the
  first reading, and nothing watches the stream afterwards. `DeviceState` keeps the last
  `heart_rate_bpm` (`device.rs:169-173`).
- Work (now, S-M): keep the heart-rate thread alive while the status is Streaming. If no reading
  arrives for about 5 s, or the ear state changes back to in-ear (`Change::EAR`, `device.rs:24`),
  send the stream start again (`send_heart_rate_start`, `session.rs:935`) with backoff. Clear or
  mark the reading stale when readings stop (a `HeartRateStatus` variant, `device.rs:112`). Test
  with the fake pair in `session/tests.rs`.
- Hardware: AirPods Pro 3 for the real check (our test pair is a Pro 2).

### #54 Expose AirPods state to other apps (I built a companion widget on top of the log)
- Area: UI/app IPC. A third-party widget parses `wpods.log` and presses hotkeys today. It asks
  for a state file or pipe, a way to set the listening mode, or a built-in compact view (#49
  covers part of that).
- Upstream: no reply.
- Rust: Not handled.
- Work (phase 3, M): the backend already builds a snapshot after every change (`backend.rs`).
  Write a small JSON state file atomically (for example `%LOCALAPPDATA%\WPods\state.json`):
  connection, batteries, listening mode, heart rate. Accept `--listening-mode <mode>` through
  single-instance argument forwarding. A named pipe in `wair-ipc` can come later. Keep the field
  names stable and documented.
- Hardware: none for the file; AirPods to test.

### #55 Autoconnect on Case Open
- Area: BLE/nearby and conn: an option to take the AirPods from another device (iPhone) as soon as
  the case opens.
- Upstream: no reply.
- Rust: Not handled. Nearby offers a Connect on lid open when the link is down (`nearby.rs:635-646`),
  and `ConnectionManager::on_case_opened` (`connection.rs:301`) only acts when the link is already
  up.
- Work (now, M): a setting (per pair or global) and, in `wair-win::runtime` where `CaseOpened` is
  handled (`runtime.rs:197-200`), call `Runtime::connect` when the link is down and the pair is
  nearby. Debounce it with the #61 fix, or the flicker would start connects.
- Hardware: AirPods and an iPhone.

### #56 Intel Dual Band Wireless-AC 826x + AP Pro 3 - Adapter Report
- Adapter report; the one failure is no playback after auto-reconnect until a manual reconnect.
  Same as #18/#44. Work: the #11 port. S.

### #57 Conversation awareness control other audio devices
- Area: audio (ducking). Media on a Bluetooth speaker was ducked when the AirPods detected speech.
- Upstream: no reply. One comment in the thread warns about a third party asking reporters to run a
  malicious command; nothing to act on.
- Cause (C#): `ConversationDucker.TryOpenEndpoint` ducks Windows' **default** render endpoint
  without checking that it is the AirPods (`src/WPods/Audio/ConversationDucker.cs`, around line 307).
- Rust: Not ported (phase 4).
- Work (phase 4, S): duck only when `wair_win::audio::is_default_output(address)` (`audio.rs:48`)
  is true, or open the pair's own render endpoint by container ID.
- Hardware: AirPods with conversation awareness and a second output device.

### #58 Not connecting
- Area: service (AAP attach). An ASUS USB-BT400 (Broadcom) shows "Couldn't connect / Connect once
  to enable nearby detection", which means AAP never attached. A second user says 0.4.4 works and
  0.4.5 doesn't. Likely a **0.4.4 to 0.4.5 regression**.
- Upstream: no reply.
- Rust: our app attaches through whatever C# service is installed, so it inherits this.
- Work (phase 5, M): when porting from upstream `main`, review the 0.4.5 service changes (`c372f0d`,
  `ab64181`, `27509a1`) against a Broadcom adapter; a replay test from a failing log would pin it.
- Hardware: Broadcom BCM20702 adapter.

### #59 Stereo mic always silent (peak 0) on AirPods Pro 2 with TP-Link UB500 (2357:0604); AAP channel reopens every 60 s
- Area: protocol/AAP. The pair answers the handshake and pushes its own changes but ignores every
  host write (no 0x09 echo, no mic-on after START). It never sends 0x2B or 0x0C, so it doesn't seem
  to treat the PC as an in-use host. Possibly newer firmware with a newer handshake (the LibrePods
  project has a report).
- Upstream: no reply; the reporter offers to run experiment builds.
- Rust: **Same behaviour**: identical handshake and feature flags (`wair-core/src/aap.rs:51-52`), the
  same 60 s "no 0x09 setting" close (`session.rs:110`, `663`), and the same give-up after 3 sessions
  (`connection.rs:116`).
- Work (M, research): log when no 0x2B arrives after the handshake; try the newer handshake
  variant and skipping 0x4D behind a debug flag; consider not reopening every 60 s when the pair
  answers but ignores writes. Our live test pair attaches fine, so this needs the affected
  firmware.
- Hardware: AirPods Pro 2 on the affected firmware.

### #60 Not suitable for Windows to go - system restore
- Area: installer/service. On a Windows To Go (USB-booted) install, the PC no longer saw its boot
  SSD after install and reboot; a system restore was needed. No logs.
- Upstream: no reply.
- Rust: Not ported.
- Work (S): phase 6: the installer refuses, or warns, when
  `HKLM\SYSTEM\CurrentControlSet\Control\PortableOperatingSystem` is 1 or the system disk is on
  USB. Phase 5: the service never re-plugs or resets a USB port or hub that also carries the boot
  disk.
- Hardware: a Windows To Go drive.

### #61 Nearby popup flickers on and off several times a second while the case is open with a bud in it (pair not connected to the PC)
- Area: BLE/nearby and popup. While buds are taken out, adverts alternate between "lid open" and
  "lid closed", both with a bud in the case, so the not-connected offer is created and removed up
  to 74 times a minute. The connected path upstream already ignores this.
- Upstream: no reply.
- Rust: **Same bug, in two places.**
  - `crates/wair-core/src/nearby.rs:610-646` (`update`): every advert's lid flag removes the offer
    (line 624) or creates a new one (line 640). The case-opened edge at line 313 also feeds
    `ConnectionManager::on_case_opened`.
  - `crates/wair-app/src/case_popup.rs:23-37` (`observe`): for a connected pair, a "lid closed, bud
    in case" advert dismisses the card and the next "lid open" presents it again.
- Work (now, S): debounce the lid-closed edge. Remove the offer or card only after the flag has
  stayed closed for about 1 s, or after the closing burst with both buds in (`in_closed_case`,
  `nearby.rs:622`). Alternatively, trust the lid flag only from adverts of a bud that is itself in
  the case (status bit 6, `proximity.rs:42-43`). Add tests that replay the alternating sequence in
  `nearby/tests.rs` and `case_popup.rs` tests. Do it together with PR #48 items 21 and 22.
- Hardware: none for the fix; AirPods to confirm.

## What to do, in order

### Now: phase 3 and code that is already ported (`wair-core`, `wair-win`, `wair-app`)

1. **#11 (also #18, #44, #56)**: port upstream `c29eb77`, Hands-Free off only after 10 s and not
   during a call. `wair-core/src/connection.rs:947-971`, plus a `Platform::hands_free_enabled`. S.
2. **#61**: debounce the lid-closed edge in `wair-core/src/nearby.rs:603-647` and
   `wair-app/src/case_popup.rs:23-37`, with replay tests. S.
3. **PR #48 items 21-22**: reset `bud_in_case` on expiry (`nearby.rs:699-700`) and take the
   case-opened model from the advert (`nearby.rs:312`). S.
4. **#53**: heart-rate watchdog and restart, plus a stale reading (`wair-core/src/session.rs:912-961`,
   `device.rs:112`). S-M.
5. **PR #48 item 24**: no heart-rate thread after `Session::close` (`session.rs:277-295`, `875-903`). S.
6. **#34 (part)**: persist the heart-rate switch per pair and resume it on attach. S.
7. **#37**: tell "dropped at once" apart from "no link" in `Runtime::connect` and toast accordingly
   (`wair-win/src/runtime.rs:42-51`, `wair-app/src/backend.rs:388-399`). S-M.
8. **#29**: detect the endpoint sample-rate mismatch after attach in `wair-win/src/audio.rs`; log
   first, repair behind a setting later. M.
9. **#55**: optional "connect when the case opens", after the #61 debounce. M.
10. **#54**: JSON state file and a `--listening-mode` argument. M.
11. **PR #49**: heart-rate overlay (settings struct first, then the window and page), after #53. M-L.
12. **#15**: optional percentage in the tray icon. S-M.
13. **#59**: protocol research behind a debug flag, if we can get the affected firmware. M.

### Waits for phase 4 (audio)

- #57: duck only the AirPods' own endpoint (S).
- #10 and #34: mic linger and playback gate in the mic pipeline (M), together with the service side.
- #40: "no microphone" per pair (M; also needs the service).
- #4, #7 (and #3): older-model mic path, HD voice and AAC-ELD (L; hardware we don't have).
- PR #48 items 12-20 (mixer underflow, NaN gain, handle lifetimes, decoder bounds, sounds).
- PR #28: FTZ on Arm64 and the native-DLL cross-builds.

### Waits for phase 5 (service), ported from upstream `main`

- Upstream 0.4.5 commits first: `ab64181` (#25, #26), `27509a1` (#23, #27, #17, #45), `c372f0d`
  (#8, #10, the hand-back).
- PR #46 commit 1 (not commit 2); PR #48 items 1-11 (item 2 is the lead for #36); PR #50 with an
  own-command queue.
- #21 (takeover wait), #35 (timer and power), #36 (event framing and ordering), #38 (error-121
  detection and a new state), #51, #58 (0.4.5 regression on Broadcom), #20 (CSR), #37 (disconnect
  reason on the status pipe).
- Phase 3 pages that depend on these: unsupported adapter, restart, and the new "adapter not
  responding" state.

### Waits for phase 6 (installer and cleanup)

- #60: refuse or warn on Windows To Go.
- #29 and #52: the uninstaller removes USBip leftovers and restores the native driver; document a
  full power-off.
- PR #28: Arm64 installer and asset name.

### Done on `feat/rune-rewrite` (2026-12-15)

Not pushed. Each needs the live check named; "done" marks the ones checked on 2026-12-15 with AirPods Pro 2.

| Item | Commit | Live check |
| --- | --- | --- |
| #11, #18, #44, #56: Hands-Free off only after 10 s and not during a call (upstream `c29eb77`) | `fix(conn): turn Hands-Free off only after the audio is set up` | done: connected with Hands-Free on, turned off 10 s later, link stayed up, stereo played |
| #61: lid-closed edge debounced (1 s, or at once with both buds in); PR #48 items 21-22 | `fix(nearby): debounce the lid-closed edge` | done: buds out of an open case, one change, no flicker |
| #53: heart-rate stream watched and requested again; PR #48 item 24 | `fix(session): keep the heart-rate stream going` | AirPods Pro 3 |
| #34 (settings part): heart-rate switch remembered per pair | `feat(session): remember the heart-rate switch per pair` | AirPods Pro 3 |
| #37: "closed right away" told apart from "no link" | `fix(connect): tell a link that closed at once from no link` | hard to reproduce |
| #15: optional percentage in the tray icon | `feat(tray): optional battery percentage in the tray icon` | look at the tray |
| #55: optional connect when the case opens | `feat(nearby): optional connect when the case opens` | AirPods and a phone |
| #54: `state.json` and `--listening-mode` | `feat(app): state file and --listening-mode for other apps` | done: `--listening-mode anc` from a second launch, `state.json` written |
| #29: speaker endpoint format check, logged | `feat(audio): log a speaker endpoint whose stored format does not open` | logs `Ok` here (44.1 kHz, 48 kHz with Hands-Free on); the mismatch needs a machine that has it |
| Heart rate row in Features (the C# app has it) | `feat(pages): heart rate switch and reading` | AirPods Pro 3 |
| PR #49: heart-rate overlay, top right, click-through; `heartOverlay` with upstream's names. The unlocked mode (drag, position) and the size came later. Not ported: the graph style, resizing with the wheel | `feat(app): heart-rate overlay` | AirPods Pro 3, over a game |

Left from the "now" list: #59 (needs the affected firmware).

### Not actionable

- #13 (donations).
- #3 (stale, v0.4.1, no logs).
- #44 and #56 beyond the #11 port, until logs arrive.
- #52's unrecoverable machine (hardware state, outside our code).
- The malicious-command warning in #57's thread.

# AirPods case popup prototype

This recreates the case-opening presentation in WPods using its existing WinForms/WebView2 window. The current local build uses the same prerendered device animations as AirPodsDesktop, converted to transparent WebM/PNG. The original CSS illustration remains a fallback; no Qt dependency or interactive 3D engine is introduced. Asset provenance and the unresolved redistribution status are recorded under web/assets/device-animations.

## Try the built preview

Open `dist/popup-preview/app/WPods.exe`. This dedicated preview build opens the popup directly, even without arguments, and never starts WPods' Bluetooth/audio service. Keep the executable together with the rest of its `app` directory. It needs .NET Desktop Runtime 10 x64 and WebView2, already present on the development machine.

The preview is labelled as simulated data. It shows 85% / 90% / 65%, closes with the X or Esc after keyboard focus, and exits automatically after 12 seconds. It is a separate process and may run beside an installed WPods. The standalone preview takes keyboard focus; automatic production popups still do not. The normal full build also accepts `WPods.exe --popup-preview`; its tray menu has **Anteprima popup AirPods / Preview AirPods popup**.

Images are in `dist/popup-preview/popup-light.png`, `popup-dark.png`, and `popup-native.png` (the actual Windows WebView2 renderer).

## Real device behavior

- Already connected pairs: a validated BLE advertisement with the lid open and a bud in the case starts the informational card. Battery changes update the existing card.
- Reliable lid closure, manual dismissal, disconnect, or a 12-second deadline hides it. Repeated advertisements do not reset the deadline or reopen a dismissed card. A new close/open cycle, or arrival after 45 seconds without advertisements, can show it again.
- Lid bits with both buds outside the case are ignored, matching the limitations of the proximity signal.
- Existing nearby connection offers take priority. Their Connect, Cancel, Retry and multiple-pair selection remain available with the new artwork.
- Animations match recognized models, including separate Pro/Pro2/Pro3. AirPods5 uses4ANC artwork; Max2 uses the default Max render. Playback is silent and pauses when hidden. Reduced motion uses a still poster; missing media falls back safely.
- Unknown batteries stay absent. AirPods Max use the default Max animation with the existing nearby triggers because they have no case-opening signal.
- In Windows settings, **Popup custodia AirPods / AirPods case popup** enables or disables connected informational cards. Existing nearby connection offers and explicit previews remain available. Missing preferences from older settings mean enabled.
- Light/dark themes, existing localization fallback, non-activating production window behavior, keyboard dismissal and reduced motion are retained. All new popup/settings strings are translated in all 54 supported locales, with live switching and RTL support verified.

Real advertisements require paired AirPods with proximity keys acquired by WPods. Automatic hardware triggering has not been verified with physical AirPods in this environment.

## Build

```powershell
cd ui
npm ci
npm run build
cd ..
dotnet publish src/WPods/WPods.csproj -c Release -p:PopupPreviewOnly=true --self-contained false -o dist/popup-preview/app
```

`PopupPreviewOnly` excludes native audio binaries and voice model files and forces preview startup. It is explicitly an interface preview distribution, not a complete WPods installation. For a full build with real Bluetooth integration, use the upstream `build.ps1` procedure, which prepares the native dependencies and audio models; do not set `PopupPreviewOnly`.

## Verification

```powershell
dotnet run --project tests/CasePopup.Tests
npm install --prefix .build/popup-tests --no-package-lock --no-audit --no-fund playwright
node tools/test-case-popup.mjs
node tools/test-native-popup.mjs --default-startup
node tools/test-native-popup.mjs --escape
node tools/test-native-popup.mjs --timeout
node tools/test-native-popup.mjs --broken-page
```

Browser tests use the installed Microsoft Edge and local routes, not an external website. Native tests briefly launch the published executable with a dedicated WebView2 profile under `.build` and a local debugging port; they exit the preview afterwards.

Verified: 44 lifecycle, production serialization and settings-compatibility assertions; renderer states information, offer, connecting, connected, failed, multi-pair and empty; live batteries; repeated preview and real opening animation restart; switching pairs without restarting battery-only updates; X/Esc; reduced motion; light/dark; cancellation of stale connection-confirmation timers. The actual published Windows executable was exercised through WebView2, including rendering, explicit keyboard focus, clean exit status, real timeout duration and a missing-bundle startup watchdog. Each native test uses a unique profile and local debugging port.

The frontend build passes. The managed preview build passes with zero warnings and errors. A full normal app and service distribution is now available at `dist/wpods-full-test-v6` (version `0.4.4-popup.6`), using the compatible native/audio assets copied from the local installed WPods 0.4.4. This full test folder uses the already installed WPods service; it is not a standalone installer. See `case-popup-review.md` for provenance and the hardware test checklist.

The v5 media conversion preserves native dimensions, uses VP9 CRF 10, and smooths only the transparency mask to soften jagged silhouettes. All nine clips, transparency, fallback behavior and real Windows WebView2 playback were checked again. The source renders still define the available detail.

The v6 main app hero shares the same model-specific animation player, including hidden-page pause, reduced-motion posters and media fallbacks. Run `node tools/test-main-device-animation.mjs` to exercise its integration.

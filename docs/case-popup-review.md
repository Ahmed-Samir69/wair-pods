# WPods popup: full test build and review

Date: 2026-11-29. Base: `c250800c522607b3ae3057e16110b7584b1395aa`. Local branch: `feat/case-popup-prototype`. No upstream contribution, PR, push or changes to the installed application/service have been made.

## Full build

`dist/wpods-full-test-v3/WPods.exe` is the normal full application, version `0.4.4-popup.3`, with the popup integration and all native libraries and voice models. `WPods.Service.exe` is also rebuilt and included. This is a test folder for the existing WPods 0.4.4 installation, not an installer: use its already registered/running service, and launch only the app executable.

The existing machine lacks some pinned native build prerequisites (SDK 10.0.28000.0, MSYS2 and Rust). The eight native libraries, DFN model archive and ten ONNX models were therefore copied from `C:\Program Files\WPods`, whose application version identifies upstream commit `2352b1e8de0e8b4af7bd881e288ef0177018d95b` / WPods 0.4.4. Git comparison against the checkout shows no changes to native sources, service sources or the service pipe protocol. This is reuse of compatible installed dependencies, not a claim that the native libraries were rebuilt from source.

Evidence: all 19 copied assets match a SHA-256 manifest; all eight native libraries load successfully; all nine directly downloaded ONNX models independently match the upstream pinned SHA-256 hashes. The exported NSNet2 model and DFN archive are identified by the installed-asset manifest. `NATIVE-ASSETS.json` in the full test folder records every asset's size and digest; `NATIVE-PROVENANCE.txt` contains upstream source/build provenance.

App and service were published in Release mode with `PopupPreviewOnly=false` for the app and `Version=0.4.4-popup.3`. The dedicated smaller preview uses `PopupPreviewOnly=true` and still supports double-click startup. Both variants were checked; the full application's `--popup-preview` path was exercised without starting service/Bluetooth operations.

## Review findings and corrections

Three independent read-only review passes covered backend/event sequencing, frontend/accessibility, and distribution/tests, followed by re-review of the corrections. Additional root-agent checks covered the native assets, compiler/linter and generated settings deserializer.

| Finding | Correction and evidence |
| --- | --- |
| P1: value-equal nearby and informational records could hide Connect | `PopupContent` classifies the selected source explicitly. Tests serialize real production types with equal record values and assert nearby offers keep connection mode. |
| Real openings and same-model device switches could reuse completed artwork | Each genuine opening has a presentation identity, included with device ID in the artwork key. Battery-only updates preserve that identity. Browser tests cover both. |
| Preview could stay invisible indefinitely if the script failed to load | Ten-second startup watchdog, failure exit code, closed-state guard. A deliberately broken isolated distribution fails cleanly with status 1. |
| Synchronous failure before Application.Run could miss context shutdown | Initialization is queued on the window until the message loop starts. |
| Standalone preview had no keyboard focus path | Explicitly launched preview focuses a control; native Esc test checks focus and clean process exit. Automatic production popups remain nonactivating. |
| Informational screen-reader label still prompted Connect | Separate localized informational description; preview announces simulated data. Decorative Max artwork is hidden from assistive technology. |
| Native tests could mistake crashes for timeout success | Unique debugging port/profile, captured exit status and elapsed-time checks. The process must survive until near its configured deadline and exit with status 0. |
| Escape assertion could pass using an earlier Done message | Verify a new message and its type after Escape. |
| Missing new settings field incorrectly deserialized to disabled | Nullable persisted preference: absent/null means enabled, explicit false remains disabled. Tests use the actual source-generated settings serializer. |
| Dedicated preview double-click behavior lacked coverage | Separate no-argument native test, restricted to the dedicated preview distribution. |

No further actionable defects were reported in the final review. This statement is bounded by the checks below and does not replace physical-device testing.

## Verification performed

- 39 C# assertions against the production assembly: lifecycle, absence/rearrival, multi-pair state, production JSON classification, real presentation identity and legacy/new preference persistence.
- TypeScript compilation and bundled frontend build.
- Project-configured type-aware Oxlint over the entire UI: zero warnings/errors.
- Release publish of dedicated preview, normal full app, and service.
- Browser renderer tests: information/offer/connecting/connected/failed/multi/empty, live battery values, repeated preview and real opening animation, device switch, reduced motion, themes, accessibility description, new Done/Esc messages, stale confirmation timer cancellation.
- Real Windows WebView2 preview: no-argument dedicated startup, explicit preview in the full build, focused keyboard dismissal, Done, actual 12-second automatic exit and ten-second failed-page cleanup. Successful completions require status 0; failed startup requires status 1.
- Native asset hashes, independent downloaded-model hashes and DLL load checks.
- `git diff --check`.

## Test with the user's AirPods

1. Choose **Quit/Esci** from the currently installed WPods tray menu. Keep its Windows service running. Closing only the main window leaves the original app in the tray, so the new executable would merely activate it.
2. Open `dist/wpods-full-test-v3/WPods.exe`. It uses the existing service and user settings. In Windows settings, check that **Popup custodia AirPods** is enabled. The tray preview is available without touching the earbuds.
3. With the AirPods already connected to this PC, close and reopen the case with at least one earbud inside. Expect one informational popup, real available batteries, no Connect action and no focus stealing.
4. Keep the case open. Battery advertisements should update values without repeatedly reopening/reanimating the card. Dismiss it, then check that it stays dismissed until the next close/open cycle.
5. Close and reopen again. Expect a new animation. Closing the lid with an earbud still inside should hide the popup; if the closing signal is unavailable, the 12-second deadline still hides it.
6. While linked to the phone rather than this PC, open the case. The normal nearby card must retain Connect. Try connect, cancel/retry if needed, and verify normal audio/mic behavior.
7. Toggle the new option off. Connected informational cards should stop; the existing nearby connection feature and explicit preview should remain usable. Turn it on and perform a new close/open cycle. Restart the test app to check persistence.
8. If available, test two pairs, sleep/resume, Bluetooth off/on, dark/light, and the actual monitor scaling used day to day.

Physical BLE triggering, actual AirPods battery readings, radio recovery and audio/microphone behavior have not been validated with a user-operated case-opening cycle in this environment. These remain the acceptance checks before preparing any upstream contribution.

To return to the installed version, quit the test app and open WPods from the usual shortcut. The installed application and service binaries were not replaced.

## Connection continuity and main-window shortcut update

Hardware feedback identified the original nearby flow dropping its offer on Windows link-up. The popup now keeps that same offer as Connected, including artwork and batteries, and gives it a 12-second inspection interval after connection. Connected battery advertisements update the same card. Reliable case closure still dismisses it; a closure received while Connecting is rechecked when the attach finishes, and a link lost before completion cannot produce a false Connected result.

The full app popup now offers **Apri wpods / Open WPods** and **Ctrl+O** while the popup has keyboard focus (Win+Shift+A focuses the automatic popup). These are explicit main-window actions. The standalone visual demo has no main-window capability and hides that command.

The local log also showed that installed WPods 0.4.4 was still running and receiving second-instance activations during the reported tests. `Avvia-WPods.cmd` / `Start-WPodsTest.ps1` checks the running executable path, refuses a different installation with a clear message, and starts this distribution with `--startup` in the tray. Background second instances no longer request main-window activation. No running installed process was stopped or replaced automatically.

New regression coverage: automatic Offer/Failed-to-Connected transitions, pending explicit attach, retained battery values and popup eligibility, reliable versus ambiguous closure, closure during connect, link loss before completion, connected artwork/batteries beyond the old 2.5-second confirmation period, no spontaneous main-window command, explicit button and Ctrl+O. Total C# assertions: 39. Frontend build, type-aware lint, renderer and native preview checks pass.

For the next hardware check, close the currently running WPods through its tray menu, then launch **Avvia-WPods.cmd** from `dist/wpods-full-test-v3`. Open the AirPods case and allow automatic connection: the same card should remain visible. Try the explicit Open WPods button afterwards.

## Verified failures from the v2 hardware feedback

The user's running process was confirmed as `0.4.4-popup.2`. Its log showed `popupDismiss` about 12 milliseconds after the automatic link-up, and showed that Open WPods messages were received even though the created main HWND stayed hidden. These were two defects in the prototype, not an old-installation mix-up.

1. The CSS minifier converted the token `12000ms` to `12s`. JavaScript `parseFloat` read 12 and scheduled a 12-millisecond timeout. The lifetime is now a JavaScript millisecond constant independent of CSS animation tokens. The renderer regression checks the actual dismissal message count after 2.8 seconds and uses a controlled browser clock to assert no dismissal at 11 seconds and exactly one beyond 12 seconds. The earlier DOM-only assertion did not model the host responding to dismissal, so it missed the bug; it has been strengthened.
2. The test launcher supplied `Start-Process -WindowStyle Hidden` to the GUI app. Its startup SW_HIDE overrode the first normal main-window show, leaving native visibility false while managed bookkeeping said shown. An isolated WinExe regression reproduced that failure without initializing Bluetooth or the service. The child GUI launch no longer uses WindowStyle Hidden; --startup alone keeps it in the tray. Production `MainWindow.ShowAndActivate` also explicitly repairs native visibility on opening or reopening. The native test verifies initial visibility under hidden startup, repeated opening after native hide and restore after minimization.

Commands: `dotnet build tests/PopupWindow.Tests`, then `node tools/test-popup-window.mjs`; these complement the 39 existing C# assertions, renderer tests, lint and real WebView2 checks. The updated package is `dist/wpods-full-test-v3`, version `0.4.4-popup.3`. The running v2 process has not been stopped or modified automatically.

## Complete popup localization

All nine new popup/settings labels are now translated across all 54 supported locales. The 52 previously missing locales received 468 translations, matching existing regional terminology. The obsolete popup.done label was removed from English and Italian after the redundant button was retired. Existing translations and locale metadata are preserved.

Verified with tools/check-popup-locales.mjs: all 26 current popup/settings labels exist in all 54 locales, placeholders match, UTF-8 is valid and Ctrl+O is preserved. tools/test-popup-locales.mjs exercises live language switching on the actual bundled popup across all 54 locales, checking visible labels, shortcut hint, close action, information/connected announcements, simulated preview notice, RTL and the open-command width. Packaged full-v3 and standalone-preview locale directories pass the same coverage checks. Restart the app after updating resource files; it loads locale dictionaries at process startup.

## Local v4: original AirPodsDesktop animations

The user approved reuse of the original prerendered animations after the asset provenance discussion. Version0.4.4-popup.4 is packaged separately in dist/wpods-full-test-v4; the running app and installed service are not replaced. Nine source animations from commit bc5c1224963ebb2a00b9eb4bcb6a17851ee3ec9a are converted to local alpha VP9 WebM and PNG posters. Source URLs, SHA-256 hashes, conversion parameters, upstream license and the unresolved Apple asset rights status are included in web/assets/device-animations. No upstream publication was performed.

Model selection now distinguishes AirPods1/2/3/4/4ANC/Pro/Pro2/Pro3 and the default Max appearance;5uses4ANC and Max2usesMax as documented fallbacks. Playback loops silently only in a visible single-device card. Hide, other views, reduced motion and document visibility pause playback; replacing artwork releases the old video and listeners. A play-generation guard ignores obsolete aborted play promises after rapid hide/show. Reduced motion, playback failure and missing files have poster/prototype fallbacks. Popup CSP permits only self-hosted image/media assets. Runtime never fetches these assets from the internet.

Validation:44C# assertions; TypeScript/frontend build and type-aware lint; all9clips decode with alpha in Chromium; transparent corners verified on all180frames of each final6-second clip; published media hashes match provenance; dark/light rendering; connection continuity without player replacement; hide/resume/reduced motion; stale play-promise race; disposal and missing video/poster; original popup regression suite; live54locale suite and translation coverage; native main-window visibility test. Real Windows WebView2 playback and alpha transparency were verified in both standalone preview and the full v4 executable.

The asset preparation task completed the first conversion/QA pass. Final spill cleanup, lifecycle review and runtime verification were performed directly in this chat. A separate agent review attempt could not complete, so these media-specific changes should receive another independent review before any future upstream contribution. Physical case-opening acceptance remains the user's next check.

## Local v5: smoother animation edges

The previous conversion reduced the earbud sources from 896 to 600 pixels wide before keying and used VP9 CRF 24. The new conversion keeps every source at native dimensions, uses CRF 10, and gently smooths the alpha mask after spill cleanup. Larger sources receive a one-pixel mask contraction followed by sigma 0.65 blur; the smaller Max source receives only sigma 0.35 blur. Product RGB detail is not blurred. Videos and first-frame posters share the same per-asset filter, recorded in provenance.json.

Version 0.4.4-popup.5 is in dist/wpods-full-test-v5, separate from v4. Verification after the power interruption: all nine native dimensions; alpha contour comparison for a Pro 2 frame at twice popup scale; all nine playback/transparency and lifecycle media tests; actual full-v5 Windows WebView2 playback at 896px with transparent corners and clean exit; coverage of all 54 packaged locales; git diff --check. The contour metric is a regression check on one sample, not a general percentage image-quality claim. A before/after enlarged screenshot is included in the local test folder. No Bluetooth or connection logic was changed for this refinement.

## Local v6: shared animations in the main app

The home hero now uses the same local device-animation player and v5 media as the popup. Main device serialization includes the model-specific animation key; switching between Pro generations replaces and disposes the old player, while connection/battery updates retain it. The existing 240x132 hero slot and controls are preserved. The main page CSP now permits self-hosted images and media.

A small optional page visibility hook pauses the home player immediately on host hide, and resumes it on show. Leaving home pauses it; returning resumes it. The shared player also handles document visibility, reduced motion and media failures. No connection, audio or Bluetooth behavior is changed.

Verification: a main-app browser test first failed because no hero video existed, then passed after integration. It checks native-resolution playback, connection continuity, host hide/show, settings navigation/back, reduced motion, model replacement/disposal and an empty device list. A production serialization assertion checks the animation key sent to the main app. Existing popup renderer/media tests and type-aware lint were rerun. The full build is 0.4.4-popup.6 in dist/wpods-full-test-v6.

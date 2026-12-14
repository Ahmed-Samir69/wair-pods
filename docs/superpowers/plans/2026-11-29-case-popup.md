# Case popup implementation plan

> Execute inline in the fresh WPods checkout on `feat/case-popup-prototype`.

**Goal:** Deliver an animated case-opening popup and a usable hardware-free preview.

**Architecture:** NearbyService publishes immutable, validated case snapshots. A small UI-independent lifecycle policy gates repeated advertisements, dismissal and expiry. TrayApp combines informational presentations with the existing connection offers. WebView2 renders the simplified animation and existing battery components.

**Tech stack:** C#/.NET 10, WinForms, WebView2, TypeScript JSX-to-DOM, CSS.

- [x] Add a dependency-free console regression suite in `tests/CasePopup.Tests`, linked to `CasePopupState.cs`. Test opening, updates, close/reopen, dismissal, timeout, multiple pairs, and buds-out lid ambiguity. Run it before implementing the lifecycle policy, then after.
- [x] Implement `src/WPods/Ui/CasePopupState.cs`, publish case snapshots from `NearbyService.cs`, and wire `TrayApp.CasePopup.cs` to the UI thread. Preserve connection-offer priority; clear presentations on disconnect or unsupported adapter; dispose the timer/subscription on exit.
- [x] Add the animated case illustration and informational state to `ui/src/popup`, retaining existing connection, retry, multi-pair and keyboard flows. Use native theme tokens and reduced-motion handling.
- [x] Add a localized tray preview action and standalone preview context before normal app/service startup. Preview uses the same popup assets and visibly simulated batteries, with no device actions.
- [x] Build UI with `npm run build`, build managed app with `dotnet build src/WPods/WPods.csproj`, run lifecycle tests, and exercise renderer states through a local browser harness. Record exact commands and hardware limitations in `docs/case-popup-prototype.md`.

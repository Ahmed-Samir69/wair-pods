# AirPodsDesktop device animations

The user approved using the same prerendered assets as AirPodsDesktop after discussion of their Apple SharingDeviceAssets provenance and unresolved redistribution permissions. Integrate them for a local prototype, with pinned-source attribution and provenance. No upstream publication is authorized.

Use transparent VP9 WebM and PNG posters derived from the pinned AVI renders. Keep the existing popup lifecycle, buttons, translations, focus and Bluetooth behavior. Select the specific model instead of treating every Pro as Pro2. Support known AirPods1/2/3/4/4ANC/Pro/Pro2/Pro3 and a default Max appearance; use4ANC artwork for5 and default Max forMax2 where no exact upstream asset exists. Unknown hardware retains the existing illustration.

Media plays silently in a loop only while the popup's single-device view is visible. Pause on hide, multi/failure view, document hiding and reduced motion. Dispose replaced players and listeners. Reduced motion and playback failures show a transparent still; if all assets fail, retain the original CSS/SVG fallback. All media is local, explicitly allowed by popup CSP.

Verify actual browser and Windows WebView2 playback, alpha transparency on light/dark, all model keys, reduced motion, hide/reopen, battery update without restart, missing files,54locales, and existing lifecycle/window regressions. Ship a separate versioned full local build using the existing compatible native assets/service.

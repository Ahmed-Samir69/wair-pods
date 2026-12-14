# Device animation implementation plan

**Goal:** Replace the prototype illustration with the original AirPodsDesktop device animations in the local test build.

**Architecture:** Pinned AVIs are converted offline to alpha VP9/PNG. The host supplies a model-specific animation key. A small renderer owns one silent video, poster and fallback and explicitly follows popup visibility/reduced-motion preferences. Runtime never downloads media.

- [x] Prepare9converted assets, reproducible conversion command, hashes, upstream license copy and provenance. Check alpha at frame corners and local media sizes.
- [x] Add failing model/serialization assertions, then implement animation selection and host protocol field.
- [x] Add browser regression for video playback/transparency/visibility/reduced motion/model replacement/failure. Implement a disposable renderer, retaining CSS/SVG fallback, and wire it to the existing popup lifecycle.
- [x] Copy media through UI build, allow only self-hosted image/media in CSP, and preserve local provenance files in the distribution.
- [x] Run frontend build/lint, C# regressions, media/browser54locale tests, native window/WebView2 checks and focused code review. Publish version0.4.4-popup.4 to a separate folder, retaining installed service and settings.

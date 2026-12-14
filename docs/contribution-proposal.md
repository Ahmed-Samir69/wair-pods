# Contribution proposal: extend the existing nearby popup

Status: local draft for review; not posted. Checked against upstream main `c250800c522607b3ae3057e16110b7584b1395aa` on 2026-11-29. This is a proposal for extracting a focused contribution from the local prototype, not a claim that the current working tree is ready to submit unchanged.

## Suggested PR title

Extend the nearby popup to connected AirPods and preserve it through automatic connection

## Suggested PR description

WPods already includes a nearby connection popup. This change extends that flow with an optional informational card when an already-connected pair's case opens, and keeps the existing card visible briefly when Windows connects automatically. Available battery readings stay on the same card. Opening the main app becomes an explicit action from the popup, also available through Ctrl+O while the popup has keyboard focus.

On my machine, I did not see the existing popup during my usual case-opening workflow, which motivated this work. I later found the existing nearby feature. That observation is not a confirmed diagnosis of a detection defect: the documented nearby popup targets paired AirPods whose Windows link is down, and the original implementation intentionally excludes already-connected pairs. This proposal extends that behavior rather than introducing the first popup to WPods.

The nearby Connect/Cancel/Retry and multiple-pair flows remain available. Connected informational cards can be disabled in settings; older settings default to enabled. Cards have a bounded lifetime and respect dismissal and reliable case closure. No automatic main-window activation is required. New labels are translated across all 54 locale files in this checkout.

Validation of the current local implementation includes 45 managed lifecycle/serialization/settings assertions, renderer coverage, actual Windows WebView2 popup playback, native main-window visibility checks, locale checks and frontend build/type-aware lint. The attached contribution should list only checks rerun on its final extracted diff. Physical-device observations are from one user's machine; do not imply validation across all AirPods or adapters.

### Scope for submission

Submit the popup behavior, explicit main-window action, accessibility/localization changes and relevant regression coverage as the first contribution. Preserve the repository's existing artwork in the submitted version. Treat the animated home illustration and media player as a separate proposal once asset distribution is resolved.

The local prototype uses prerendered animations sourced through AirPodsDesktop. Redistribution permission for the underlying Apple assets has not been established. Do not attach local binary packages, derived WebM/PNG files or screenshots containing those renders to the proposed PR/issue. The focused code contribution must build and pass its checks without those assets; merely omitting the files from the current working tree is insufficient because the current build/player tests depend on them.

## Issue decision

No separate bug issue is needed solely because a popup does not appear while the AirPods are already connected to this PC: that matches the original trigger policy. The enhancement can be discussed in the PR itself.

If the original, unmodified release also fails while the Windows link is down, the pair has proximity keys, and the case is opened with at least one earbud inside, collect that reproduction separately before reporting a detection bug. Record the installed release, Windows build, exact AirPods model, adapter ID, whether the link was down at opening, and sanitized logs from that same run. Do not attribute defects introduced and fixed in popup.2/popup.3 test builds to upstream.

The public issue search (open and closed issue titles/bodies containing popup, nearby or case open) found no matching standalone report of this case-opening symptom. The only matching issue was #25, about a BSOD after a working popup connection; it is unrelated and should not be linked as a duplicate. Upstream's open PR #28 concerns Arm64 builds and is also unrelated.

## References

- Existing feature and trigger description: https://github.com/FPNDev/wpods#why-wpods
- Existing nearby service at the checked revision: https://github.com/FPNDev/wpods/blob/c250800c522607b3ae3057e16110b7584b1395aa/src/WPods/Nearby/NearbyService.cs
- Bug-report template: https://github.com/FPNDev/wpods/blob/c250800c522607b3ae3057e16110b7584b1395aa/.github/ISSUE_TEMPLATE/bug_report.yml

## Remaining preparation

1. Extract the focused behavior contribution into an isolated branch/check-out while preserving the full local v6 prototype.
2. Remove media-specific runtime/build/test dependencies from that contribution and retain upstream artwork.
3. Review the resulting diff, rerun the applicable checks and update the PR validation paragraph with those exact results.
4. Publish the focused PR with the wording above, adjusted to its final implementation.

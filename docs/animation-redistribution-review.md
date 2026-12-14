# Animation redistribution review

Checked: 2026-11-29. Scope: the nine AirPodsDesktop-derived animations currently used by the local WPods prototype, including converted WebM videos and PNG posters.

## Result

Redistribution permission for the underlying Apple renders has **not been established**. Do not mark these assets cleared for the proposed upstream contribution. This is a finding about the available evidence, not a legal ruling that every possible use is prohibited. No permission request has been sent and no third party has been contacted.

## Evidence

1. AirPodsDesktop publishes a GPL-3.0 license. The license is real, but its presence does not establish that the repository's contributors can license Apple-owned source material. It should not be treated as a separate Apple grant.
   - https://github.com/SpriteOvO/AirPodsDesktop/blob/main/LICENSE

2. The exact revision used by our converter explicitly attributes every model animation to Apple's SharingDeviceAssets renders. These are converted upstream assets, not independently created models.
   - https://github.com/SpriteOvO/AirPodsDesktop/commit/bc5c1224963ebb2a00b9eb4bcb6a17851ee3ec9a

3. A historical asset README identifies Apple's catalog and the source IDs for AirPods 4, 4 ANC and Pro 3. It explicitly instructs distributors to confirm redistribution rights before publishing binaries or source archives containing those assets. PR #207 also identifies the Apple source and potential intellectual-property restrictions.
   - https://github.com/SpriteOvO/AirPodsDesktop/blob/5202a7b6962a4c1be15ab35ae008d608f506e7c2/Source/Resource/Video/README.md
   - https://github.com/SpriteOvO/AirPodsDesktop/pull/207

4. Repository history contains a removal over unresolved rights, followed by restoration because the older animations shared the same provenance. The restoration explains consistency with existing assets; it does not cite a newly obtained Apple permission. A later change stops tracking the asset note. Neither restoring the assets nor removing the note establishes permission.
   - https://github.com/SpriteOvO/AirPodsDesktop/commit/7eb30f17e1070ad0ff18a8d44cdaf9c8ac36335a
   - https://github.com/SpriteOvO/AirPodsDesktop/commit/5202a7b6962a4c1be15ab35ae008d608f506e7c2
   - https://github.com/SpriteOvO/AirPodsDesktop/commit/073ff86002aad5942729e7a7ef44202769015b82

5. In the pinned repository tree, license/notice filenames identify the root license and two font licenses. No separate license grant for the videos was found. Searches of public issues/PRs and the relevant animation discussions did not produce an Apple redistribution grant. This search cannot rule out a private agreement.

6. Apple's public trademark/copyright guidelines are not a general license to redistribute SharingDeviceAssets inside Windows software. Their product-image compatibility provision concerns promotional/advertising use and cannot simply be extended to this runtime use. Apple provides a Rights and Permissions channel for copyrighted footage and other materials.
   - https://www.apple.com/legal/intellectual-property/guidelinesfor3rdparties.html
   - https://www.apple.com/legal/contact/rights-permissions.html

## What would clear the question

Obtain an applicable Apple license or written permission that covers these exact source assets, conversion (matte removal, resizing/encoding and posters), public repository inclusion, and Windows binary redistribution. For a GPL project, also clarify whether downstream recipients may copy, modify and redistribute the resulting assets on compatible terms. A maintainer's confirmation is useful only if it identifies the underlying authorization and its scope; their personal approval alone cannot settle Apple's rights.

Attribution, GPL notices, a non-affiliation disclaimer, public download availability, format conversion and use by another application do not by themselves establish this missing permission. A downloader would require its own review and is not assumed to resolve it. The label "local prototype" likewise is not a legal exemption.

## Proposed clarification to the AirPodsDesktop maintainers (not sent)

We are evaluating reuse of the AirPods animations from commit bc5c1224963ebb2a00b9eb4bcb6a17851ee3ec9a in the GPL-3.0 Windows application WPods. The commit and historical asset README identify Apple SharingDeviceAssets as the source. Is there an Apple license or written authorization covering third-party redistribution and modification of those renders? If so, could you point us to its terms and clarify whether it covers downstream projects, public source repositories and packaged Windows binaries? We would convert the clips to transparent WebM and PNG posters and retain appropriate notices. We are checking the rights before submitting any derived assets upstream.

## Contribution impact

Keep the local prototype intact while the question is unresolved. Do not publish its media or binary packages as part of the contribution. The popup behavior can be contributed separately using existing upstream artwork, or animated assets can be independently created/procured with verified rights. No code, media, running process or installation was changed by this review.

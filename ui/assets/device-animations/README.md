# Device animations

Each model key has a 6 s, 30 fps loop with a transparent background (VP9 alpha
`.webm`) and a poster of its first frame (`.png`). The popup picks the files by
`offer.animation`. If the files are missing or fail to load, it falls back to the
static case illustration.

The files come from two different sources.

## Own renders (`tools/device-renders`)

| Key | Source model | Status |
| --- | --- | --- |
| `airpods-pro` | AirPods Pro by jedlas012, CC BY 4.0 | Can be distributed, with credit |
| `airpods-max` | Airpods max by yarik.chilin, CC BY 4.0, recoloured silver | Can be distributed, with credit |
| `airpods-4`, `airpods-4-anc` | AirPods 4 by 3dFalah (Sketchfab) | **Placeholder**: the source looks Apple-derived |
| `airpods-pro-3`, `airpods-pro-2` | AirPods Pro 3 by apple-user (Sketchfab) | **Placeholder**: the source looks Apple-derived |

These are renders made with Blender from the models listed above; the lids are
closed, the parts are re-posed and re-lit. Links, licences and the render steps
are in `tools/device-renders/README.md`. The CC BY 4.0 works are credited to
their authors there. No Apple affiliation is claimed.

The two placeholders render uploads that look like conversions of Apple's own
AR files. Their self-declared Sketchfab licence cannot grant rights the uploader
never had. Replace them before distributing binaries or assets.

## AirPodsDesktop conversions (`airpods-1`, `airpods-2`, `airpods-3`)

These animations and posters are still derived from SpriteOvO's
[AirPodsDesktop](https://github.com/SpriteOvO/AirPodsDesktop), pinned to revision
[`bc5c1224963ebb2a00b9eb4bcb6a17851ee3ec9a`](https://github.com/SpriteOvO/AirPodsDesktop/commit/bc5c1224963ebb2a00b9eb4bcb6a17851ee3ec9a).
That upstream revision states that the animations were converted from Apple's
SharingDeviceAssets renders.

The upstream repository's GPL-3.0 licence is copied verbatim in
`LICENSE.upstream.txt`. That licence does **not** establish redistribution
rights for Apple's underlying assets, which remain unresolved. These three files
are local-prototype placeholders until own renders replace them.

`provenance.json` records, for these three only:

- the pinned source URLs;
- the SHA-256 hashes of each source and output;
- the original dimensions;
- the conversion settings;
- the transparency checks.

To reproduce them, run
`powershell -ExecutionPolicy Bypass -File tools/prepare-device-animations.ps1`
from the repository. It needs FFmpeg/FFprobe, and network access for any missing
sources. `-ForceDownload` refreshes the pinned sources and licence. Source AVIs
and verification buffers stay in the ignored `.build/airpodsdesktop/`.

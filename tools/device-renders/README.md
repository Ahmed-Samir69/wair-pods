# Device turntable renders

Blender scripts that turn downloaded 3D models into the popup animations in
`ui/assets/device-animations/`: a 6 s, 30 fps, one-turn loop with a transparent
background (VP9 alpha WebM plus a PNG poster of the first frame).

- Earbuds (`render_model.py`): 896×448. The bud pair stands on the left with the
  stems down and L/R facing the camera. The closed case is on the right.
- AirPods Max (`render_max.py`): 320×432, one headphone. `silver` turns the
  model's own colour into a neutral finish. `original` keeps the model's sage
  green. An `r,g,b` value tints it to any colour.

## Source models

The models themselves are not in the repository. Download each one from Sketchfab
into a folder of your own, using these names:

| File in the model folder | Used for | Model | Author | Licence |
| --- | --- | --- | --- | --- |
| `airpods_pro.glb` | `airpods-pro` | [AirPods Pro](https://sketchfab.com/3d-models/airpods-pro-3f84ddc3d87a4ec0a5e5f379abfecd9c) | [jedlas012](https://sketchfab.com/jedlas012) | CC BY 4.0 |
| `airpods_pro_2/scene.gltf` (unzipped glTF) | not used: kept in `CFG` as an alternative Pro 2 | [Airpods pro 2 -](https://sketchfab.com/3d-models/airpods-pro-2-ab832f1595f44ecbb25c44047ae1a0a0) | [agustin.burgues](https://sketchfab.com/agustin.burgues) | CC BY 4.0 |
| `airpods_max.glb` | `airpods-max` | [Airpods max](https://sketchfab.com/3d-models/airpods-max-05181e126a6341668ca95f2d98324d30) | [yarik.chilin](https://sketchfab.com/yarik.chilin) | CC BY 4.0 |
| `airpods_4.glb` | `airpods-4`, `airpods-4-anc` | [AirPods 4](https://sketchfab.com/3d-models/airpods-4-e44730974131402eb496352cab19c82e) | 3dFalah | CC BY 4.0 as listed; see the warning below |
| `airpods_pro_3.glb` | `airpods-pro-3`, `airpods-pro-2` | [AirPods Pro 3](https://sketchfab.com/3d-models/airpods-pro-3-2209c17723a54331985cc080eda35266) | apple-user | Free Standard as listed; see the warning below |

> **Placeholders.** The AirPods 4 and AirPods Pro 3 uploads look like conversions
> of Apple's own AR Quick Look files: they have obfuscated 15-letter object names
> and exact real-world dimensions. A Sketchfab licence is self-declared by the
> uploader, so it cannot grant rights the uploader never had. Treat these two
> renders as local placeholders, and replace them before any public release.

## Render

Requirements: Blender 4.2 with a GPU for Cycles (OptiX or CUDA), plus FFmpeg on
`PATH`. To render everything:

```powershell
powershell -ExecutionPolicy Bypass -File tools/device-renders/render-device-animations.ps1 -ModelDir C:\path\to\models
```

`-Only airpods-pro,airpods-max` renders some keys only. `-MaxColour original`
keeps the Max model's own colour. The frames go to the ignored
`.build/device-renders/`.

To try a change, render a few frames at low quality first:

```powershell
& 'C:\Program Files\Blender Foundation\Blender 4.2\blender.exe' -b --factory-startup -P tools/device-renders/render_model.py -- airpods-pro C:\path\to\models C:\tmp\out 1,46,91,136 head=100
```

## How a model is prepared

The `CFG` table in `render_model.py` holds the settings for each model:

- **`buds`**: the parts that make up the earbuds. They are split into two buds by
  loose parts.
- **Bud pose**: each bud is stood upright from the principal axis of its stem.
  `head` sets the yaw: how far each head turns from "towards the other bud" to
  "towards the camera". `sep` is the distance between the two stems, in mm.
- **`case`**: the parts that make up the case.
- **`lid`**: how the lid is closed. There are three ways:
  - `reset`: clear the lid's rotation (used for the Apple-derived files);
  - `anim`: use an animation frame in which the lid is already closed;
  - `hinge`: search the hinge angle at which the lid's footprint matches the
    base, then sit the lid on the base.
- **`width`**: the case width on screen, in scene mm.
- **`case_rot`**: turns the case so its front (with the LED) faces the camera.
- **`bud_scale`**: corrects buds that are modelled out of scale with their case.

Camera, lights and colour management match the framing of the earlier
animations: case centred at about 75% of the width, buds at about 20%.

## Credits

The renders are derived from the CC BY 4.0 models above; credit for each goes to
its author, as listed. The renders are modified versions: the lids are closed,
the parts are re-posed and re-lit, and the Max colour is changed.

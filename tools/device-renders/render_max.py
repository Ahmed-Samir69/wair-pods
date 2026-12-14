"""Turntable render of the AirPods Max model: one headphone, 320x432 portrait.

blender -b -P render_max.py -- <glb> <out_dir> <colour> [preview_frames_csv]
colour: original | silver | <r,g,b> tint (0-1), applied to the shell textures.
"""
import bpy, sys, math
from mathutils import Vector, Matrix

argv = sys.argv[sys.argv.index("--") + 1:]
glb, out_dir, colour = argv[0], argv[1].rstrip("/\\"), argv[2]
preview = [int(x) for x in argv[3].split(",")] if len(argv) > 3 else None

bpy.ops.wm.read_factory_settings(use_empty=True)
scene = bpy.context.scene
bpy.ops.import_scene.gltf(filepath=glb)
meshes = [o for o in scene.objects if o.type == "MESH"]
mats = {o.name: o.matrix_world.copy() for o in meshes}
for o in meshes:
    o.parent = None
    o.matrix_world = mats[o.name]
for o in list(scene.objects):
    if o.type != "MESH":
        bpy.data.objects.remove(o, do_unlink=True)
bpy.ops.object.select_all(action="SELECT")
bpy.context.view_layer.objects.active = meshes[0]
bpy.ops.object.transform_apply(location=True, rotation=True, scale=True)

pts = [o.matrix_world @ Vector(c) for o in meshes for c in o.bound_box]
lo = Vector((min(p.x for p in pts), min(p.y for p in pts), min(p.z for p in pts)))
hi = Vector((max(p.x for p in pts), max(p.y for p in pts), max(p.z for p in pts)))
S = 100.0 / (hi.z - lo.z)  # 100 mm tall in scene units
for o in meshes:
    o.data.transform(Matrix.Scale(S, 4) @ Matrix.Translation(-(lo + hi) / 2))
    o.data.update()

piv = bpy.data.objects.new("pivot", None); scene.collection.objects.link(piv)
for o in meshes:
    o.parent = piv
scene.frame_start, scene.frame_end = 1, 180
scene.render.fps = 30
piv.rotation_euler = (0, 0, 0); piv.keyframe_insert("rotation_euler", index=2, frame=1)
piv.rotation_euler = (0, 0, 2 * math.pi); piv.keyframe_insert("rotation_euler", index=2, frame=181)
for fc in piv.animation_data.action.fcurves:
    for kp in fc.keyframe_points:
        kp.interpolation = "LINEAR"

# ---- colour: desaturate + tint the coloured textures (everything but the mesh fabric stays) ----
if colour != "original":
    tint = (0.86, 0.86, 0.87) if colour == "silver" else tuple(float(x) for x in colour.split(","))
    for m in bpy.data.materials:
        nt = m.node_tree
        bsdf = nt.nodes.get("Principled BSDF")
        if not bsdf or not bsdf.inputs["Base Color"].is_linked:
            continue
        src = bsdf.inputs["Base Color"].links[0].from_socket
        bw = nt.nodes.new("ShaderNodeRGBToBW")
        mul = nt.nodes.new("ShaderNodeMix"); mul.data_type = "RGBA"; mul.blend_type = "MULTIPLY"
        mul.inputs["Factor"].default_value = 1.0
        mul.inputs[7].default_value = (*tint, 1)
        # lift the greyscale so a light finish stays light
        gain = nt.nodes.new("ShaderNodeMath"); gain.operation = "MULTIPLY_ADD"
        gain.inputs[1].default_value = 1.15; gain.inputs[2].default_value = 0.08
        nt.links.new(src, bw.inputs[0])
        nt.links.new(bw.outputs[0], gain.inputs[0])
        nt.links.new(gain.outputs[0], mul.inputs[6])
        nt.links.new(mul.outputs[2], bsdf.inputs["Base Color"])

cam_data = bpy.data.cameras.new("cam"); cam_data.lens = 100; cam_data.sensor_width = 36
cam = bpy.data.objects.new("cam", cam_data); scene.collection.objects.link(cam)
dist, elev = 375.0, math.radians(7)
cam.location = (0, -dist * math.cos(elev), dist * math.sin(elev))
cam.rotation_euler = (math.pi / 2 - elev, 0, 0)
scene.camera = cam

world = bpy.data.worlds.new("w"); scene.world = world; world.use_nodes = True
bg = world.node_tree.nodes["Background"]
bg.inputs[0].default_value = (0.82, 0.83, 0.86, 1); bg.inputs[1].default_value = 0.55


def area(name, loc, size, power):
    d = bpy.data.lights.new(name, "AREA"); d.size = size; d.energy = power
    o = bpy.data.objects.new(name, d); scene.collection.objects.link(o)
    o.location = loc
    o.rotation_euler = (-Vector(loc).normalized()).to_track_quat("-Z", "Y").to_euler()


area("key", (-180, -260, 260), 260, 9.0e5)
area("fill", (260, -200, 60), 300, 4.0e5)
area("rim", (0, 260, 200), 220, 5.0e5)
area("top", (0, 0, 320), 300, 3.5e5)

r = scene.render
r.engine = "CYCLES"
r.resolution_x, r.resolution_y, r.resolution_percentage = 320, 432, 100
r.film_transparent = True
r.image_settings.file_format = "PNG"; r.image_settings.color_mode = "RGBA"; r.image_settings.color_depth = "8"
scene.view_settings.view_transform = "AgX"
scene.view_settings.look = "AgX - Medium High Contrast"
scene.view_settings.exposure = 0.35
scene.cycles.samples = 96
scene.cycles.use_denoising = True
scene.cycles.device = "GPU"
prefs = bpy.context.preferences.addons["cycles"].preferences
for backend in ("OPTIX", "CUDA"):
    try:
        prefs.compute_device_type = backend
        prefs.get_devices()
        if any(d.type == backend for d in prefs.devices):
            for d in prefs.devices:
                d.use = d.type == backend
            break
    except Exception as e:
        print("backend fail", backend, e)

if preview is not None:
    scene.cycles.samples = 32
    for f in preview:
        scene.frame_set(f)
        r.filepath = f"{out_dir}/preview_{f:03d}.png"
        bpy.ops.render.render(write_still=True)
else:
    r.filepath = f"{out_dir}/frame_"
    bpy.ops.render.render(animation=True)
bpy.ops.wm.save_as_mainfile(filepath=f"{out_dir}/scene.blend")

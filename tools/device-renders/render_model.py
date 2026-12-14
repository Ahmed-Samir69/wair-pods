"""Turntable render of a downloaded earbud model: bud pair on the left, closed case on the right.

blender -b -P render_model.py -- <model_key> <model_dir> <out_dir> [preview_frames_csv [key=value overrides...]]
Output: 896x448 RGBA PNG frames, 180 frames (6 s at 30 fps), one full turn.
"""
import bpy, sys, math
import numpy as np
from mathutils import Vector, Matrix, Quaternion

argv = sys.argv[sys.argv.index("--") + 1:]
key, model_dir, out_dir = argv[0], argv[1].rstrip("/\\"), argv[2].rstrip("/\\")
preview = [int(x) for x in argv[3].split(",")] if len(argv) > 3 else None

# buds/case: root object names (their whole subtree is taken)
# lid: (object, mode) mode = reset (clear rotation) | anim (frame already closed) | hinge (search angle)
# width: case width in scene mm (fixes on-screen size); case_rot: degrees about Z to face the case front to -Y
# head: angle (deg) of each bud's head from "pointing at the other bud" towards the camera
CFG = {
    "airpods-pro": dict(glb="airpods_pro.glb", frame=0, buds=["Airpods"], case=["Case_1"],
                        lid=("Lid", "anim"), width=56, case_rot=0, head=120, sep=27.0, bud_scale=1.0, swap=False),
    "airpods-pro-2": dict(glb="airpods_pro_2/scene.gltf", frame=1, buds=["Object_2", "Object_6"],
                          case=["Object_3", "Object_4", "Object_5"], lid=("Object_5", "hinge"),
                          width=56, case_rot=-90, head=80, sep=27.0, bud_scale=1.35, swap=False),
    "airpods-4": dict(glb="airpods_4.glb", frame=1, buds=["NwGGgfiOhfXuluV"], case=["PxcMCoFCCTCdsTC"],
                      lid=("nJoEOlgGwcdXBHJ", "reset"), width=53, case_rot=0, head=80, sep=27.0, bud_scale=1.0, swap=False),
    "airpods-pro-3": dict(glb="airpods_pro_3.glb", frame=1, buds=["fwcKmOLafQNsvRr.001_92"],
                          case=["fwcKmOLafQNsvRr_35"], lid=("kpaqGvvhsGowTJD_8", "reset"),
                          width=56, case_rot=0, head=80, sep=27.0, bud_scale=1.0, swap=False),
}
for kv in argv[4:]:
    k, v = kv.split("=")
    CFG[key][k] = type(CFG[key][k])(v) if not isinstance(CFG[key][k], bool) else v == "1"
cfg = CFG[key]

bpy.ops.wm.read_factory_settings(use_empty=True)
scene = bpy.context.scene
bpy.ops.import_scene.gltf(filepath=f"{model_dir}/{cfg['glb']}")
scene.frame_set(cfg["frame"])
bpy.context.view_layer.update()
O = bpy.data.objects


def subtree_meshes(names):
    out = []
    for n in names:
        for o in [O[n]] + list(O[n].children_recursive):
            if o.type == "MESH" and o not in out:
                out.append(o)
    return out


def wbox(objs):
    for o in objs:
        o.data.update()
    bpy.context.view_layer.update()
    pts = [o.matrix_world @ Vector(c) for o in objs for c in o.bound_box]
    return (Vector((min(p.x for p in pts), min(p.y for p in pts), min(p.z for p in pts))),
            Vector((max(p.x for p in pts), max(p.y for p in pts), max(p.z for p in pts))))


def vbox(objs):
    """Exact world AABB from the vertices (bound_box is the local box and inflates under rotation)."""
    bpy.context.view_layer.update()
    allp = []
    for o in objs:
        co = np.empty(len(o.data.vertices) * 3); o.data.vertices.foreach_get("co", co)
        co = co.reshape(-1, 3)
        Mw = np.array(o.matrix_world)
        allp.append(co @ Mw[:3, :3].T + Mw[:3, 3])
    a = np.concatenate(allp)
    return Vector(a.min(0).tolist()), Vector(a.max(0).tolist())


def biggest(objs):
    def vol(o):
        lo, hi = wbox([o]); d = hi - lo
        return d.x * d.y * d.z
    return max(objs, key=vol)


bud_meshes = subtree_meshes(cfg["buds"])
case_meshes = [o for o in subtree_meshes(cfg["case"]) if o not in bud_meshes]

# ---------------- close the lid (in import space) ----------------
lid_name, lid_mode = cfg["lid"]
lid_meshes = subtree_meshes([lid_name])
base_meshes = [o for o in case_meshes if o not in lid_meshes]
lid_obj = O[lid_name]


def move_lid(M):
    """Left-multiply the lid's world matrix by M."""
    lid_obj.matrix_world = M @ lid_obj.matrix_world
    bpy.context.view_layer.update()


if lid_mode == "reset":
    lid_obj.rotation_mode = "QUATERNION"
    lid_obj.rotation_quaternion = Quaternion((1, 0, 0, 0))
    bpy.context.view_layer.update()
elif lid_mode == "hinge":
    blo, bhi = vbox(base_meshes)
    bd = bhi - blo
    # width axis = longer horizontal side of the base; depth axis = the other one
    wa, da = (0, 1) if bd.x >= bd.y else (1, 0)
    llo, lhi = vbox(lid_meshes)
    back = 1 if (llo + lhi)[da] / 2 > (blo + bhi)[da] / 2 else -1
    pivot = (blo + bhi) / 2
    pivot[da] = bhi[da] if back > 0 else blo[da]
    pivot.z = bhi.z
    axis = Vector((0, 0, 0)); axis[wa] = 1
    M0 = lid_obj.matrix_world.copy()
    cands = []
    for deg in range(-180, 180):
        R = Matrix.Translation(pivot) @ Matrix.Rotation(math.radians(deg), 4, axis) @ Matrix.Translation(-pivot)
        lid_obj.matrix_world = R @ M0
        lo, hi = vbox(lid_meshes)
        # orientation: lid footprint matches the base depth and the lid is as flat as it gets
        dims_err = abs((hi - lo)[da] - bd[da]) + (hi - lo).z
        above = (lo.z + hi.z) / 2 > bhi.z
        cands.append((dims_err, deg, above))
    m = min(c[0] for c in cands)
    ok = [c for c in cands if c[2] and c[0] < m + 0.05 * bd[da]]
    best = min(ok or cands)
    print("HINGE best angle", best)
    lid_obj.matrix_world = Matrix.Translation(pivot) @ Matrix.Rotation(math.radians(best[1] + cfg.get('lid_flip', 0)), 4, axis) @ Matrix.Translation(-pivot) @ M0
    bpy.context.view_layer.update()

if lid_mode in ("reset", "hinge"):
    # snap: lid shell sits on the base body, centred over it in plan
    bb_lo, bb_hi = vbox([biggest(base_meshes)])
    lb_lo, lb_hi = vbox([biggest(lid_meshes)])
    d = Vector(((bb_lo.x + bb_hi.x - lb_lo.x - lb_hi.x) / 2,
                (bb_lo.y + bb_hi.y - lb_lo.y - lb_hi.y) / 2,
                bb_hi.z - lb_lo.z))
    print("LID snap", tuple(round(v, 5) for v in d))
    move_lid(Matrix.Translation(d))

# ---------------- bake to plain world-space meshes ----------------
keep = set(bud_meshes + case_meshes)
mats = {o.name: o.matrix_world.copy() for o in keep}
for o in list(scene.objects):
    o.animation_data_clear()
for o in keep:
    o.parent = None
    o.matrix_world = mats[o.name]
for o in list(scene.objects):
    if o not in keep:
        bpy.data.objects.remove(o, do_unlink=True)
bpy.ops.object.select_all(action="DESELECT")
for o in keep:
    o.select_set(True)
bpy.context.view_layer.objects.active = next(iter(keep))
bpy.ops.object.make_single_user(object=True, obdata=True)
bpy.ops.object.transform_apply(location=True, rotation=True, scale=True)


def join(objs, name):
    bpy.ops.object.select_all(action="DESELECT")
    for o in objs:
        o.select_set(True)
    bpy.context.view_layer.objects.active = objs[0]
    if len(objs) > 1:
        bpy.ops.object.join()
    o = bpy.context.view_layer.objects.active
    o.name = name
    return o


# ---------------- case: orient, scale, centre ----------------
case = join(case_meshes, "case")
case.rotation_mode = "XYZ"
case.rotation_euler = (0, 0, math.radians(cfg["case_rot"]))
bpy.context.view_layer.update()
bpy.ops.object.select_all(action="DESELECT"); case.select_set(True)
bpy.context.view_layer.objects.active = case
bpy.ops.object.transform_apply(location=False, rotation=True, scale=False)
lo, hi = wbox([case])
S = cfg["width"] / (hi.x - lo.x)
print("SCALE", S, "case dims", tuple(round(v * S, 2) for v in hi - lo))

# ---------------- buds: split into two, orient each ----------------
budall = join(bud_meshes, "budall")
bpy.ops.object.select_all(action="DESELECT"); budall.select_set(True)
bpy.context.view_layer.objects.active = budall
bpy.ops.object.mode_set(mode="EDIT")
bpy.ops.mesh.select_all(action="SELECT")
bpy.ops.mesh.separate(type="LOOSE")
bpy.ops.object.mode_set(mode="OBJECT")
parts = [o for o in scene.objects if o.type == "MESH" and o is not case]


def verts(o):
    co = np.empty(len(o.data.vertices) * 3); o.data.vertices.foreach_get("co", co)
    return co.reshape(-1, 3)


cent = np.array([verts(p).mean(0) for p in parts])
wts = np.array([len(p.data.vertices) for p in parts], float)
# 2-means along the axis of largest spread
ax = np.argmax(cent.max(0) - cent.min(0))
c0, c1 = cent[:, ax].min(), cent[:, ax].max()
for _ in range(20):
    lab = np.abs(cent[:, ax] - c0) > np.abs(cent[:, ax] - c1)
    c0 = np.average(cent[~lab, ax], weights=wts[~lab]); c1 = np.average(cent[lab, ax], weights=wts[lab])
budA = join([p for p, l in zip(parts, lab) if not l], "budA")
budB = join([p for p, l in zip(parts, lab) if l], "budB")


def orient(o, target_dir):
    """Stem along -Z (head up); head offset pointing along target_dir (xy)."""
    v = verts(o)
    c = v.mean(0)
    w, e = np.linalg.eigh(np.cov((v - c).T))
    a = e[:, np.argmax(w)]
    t = (v - c) @ a
    lo_t, hi_t = t.min(), t.max()
    span = hi_t - lo_t
    rad = np.linalg.norm((v - c) - np.outer(t, a), axis=1)
    lo_end = rad[t < lo_t + 0.3 * span].mean(); hi_end = rad[t > hi_t - 0.3 * span].mean()
    if lo_end > hi_end:  # head is at the low end: flip
        a = -a; t = -t; lo_t, hi_t = -hi_t, -lo_t
    # refine stem direction from the stem half only
    stem = v[t < lo_t + 0.45 * span]
    ws, es = np.linalg.eigh(np.cov((stem - stem.mean(0)).T))
    s = es[:, np.argmax(ws)]
    if s @ a < 0:
        s = -s
    R1 = Vector(s.tolist()).rotation_difference(Vector((0, 0, 1))).to_matrix()
    v1 = (np.array(R1) @ (v - c).T).T
    z = v1[:, 2]
    head = v1[z > z.max() - 0.3 * (z.max() - z.min())].mean(0)
    stemc = v1[z < z.min() + 0.3 * (z.max() - z.min())].mean(0)
    h = head - stemc
    ang = math.atan2(target_dir[1], target_dir[0]) - math.atan2(h[1], h[0])
    R = Matrix.Rotation(ang, 3, "Z") @ R1
    o.data.transform(Matrix.Translation(Vector(-c)))
    o.data.transform(R.to_4x4())
    o.data.update()
    o.location = (0, 0, 0)


phi = math.radians(cfg["head"])
left_bud, right_bud = (budB, budA) if cfg["swap"] else (budA, budB)
# right-hand bud (screen right) points its head left (towards the other) and towards the camera (-Y)
orient(right_bud, (-math.cos(phi), -math.sin(phi)))
orient(left_bud, (math.cos(phi), -math.sin(phi)))

for o, f in ((case, 1.0), (left_bud, cfg["bud_scale"]), (right_bud, cfg["bud_scale"])):
    o.data.transform(Matrix.Scale(S * f, 4))
    o.data.update()

# centre case on origin
lo, hi = wbox([case]); case.data.transform(Matrix.Translation(-(lo + hi) / 2)); case.data.update()
for b, side in ((left_bud, -1), (right_bud, 1)):
    lo, hi = wbox([b])
    v = verts(b)
    st = v[v[:, 2] < v[:, 2].min() + 0.3 * (v[:, 2].max() - v[:, 2].min())].mean(0)  # stem bottom
    shift = Vector((side * cfg["sep"] / 2 - st[0], -st[1], -(lo.z + hi.z) / 2))
    b.data.transform(Matrix.Translation(shift)); b.data.update()
bpy.context.view_layer.update()
blo, bhi = wbox([left_bud, right_bud])
print("BUDS pair dims", tuple(round(v, 2) for v in bhi - blo))


def make_pivot(name, members):
    piv = bpy.data.objects.new(name, None)
    scene.collection.objects.link(piv)
    for o in members:
        o.parent = piv
    return piv


buds = make_pivot("buds_pivot", [left_bud, right_bud])
casep = make_pivot("case_pivot", [case])
buds.location = Vector((-38.0, 0, 0))
casep.location = Vector((32.0, 0, 0))

scene.frame_start, scene.frame_end = 1, 180
scene.render.fps = 30
for piv in (buds, casep):
    piv.rotation_euler = (0, 0, 0)
    piv.keyframe_insert("rotation_euler", index=2, frame=1)
    piv.rotation_euler = (0, 0, 2 * math.pi)
    piv.keyframe_insert("rotation_euler", index=2, frame=181)
    for fc in piv.animation_data.action.fcurves:
        for kp in fc.keyframe_points:
            kp.interpolation = "LINEAR"

# ---------------- camera ----------------
cam_data = bpy.data.cameras.new("cam"); cam_data.lens = 100; cam_data.sensor_width = 36
cam = bpy.data.objects.new("cam", cam_data); scene.collection.objects.link(cam)
dist, elev = 375.0, math.radians(7)
cam.location = (0, -dist * math.cos(elev), dist * math.sin(elev))
cam.rotation_euler = (math.pi / 2 - elev, 0, 0)
scene.camera = cam

# ---------------- lights: soft studio ----------------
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

# ---------------- render settings ----------------
r = scene.render
r.engine = "CYCLES"
r.resolution_x, r.resolution_y, r.resolution_percentage = 896, 448, 100
r.film_transparent = True
r.image_settings.file_format = "PNG"; r.image_settings.color_mode = "RGBA"; r.image_settings.color_depth = "8"
scene.view_settings.view_transform = "AgX"
scene.view_settings.look = "AgX - Medium High Contrast"
scene.view_settings.exposure = float(cfg.get("exposure", 0.35))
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

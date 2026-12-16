"""The quick-start smoke's Docker guard (ops/quickstart/smoke.sh).

The smoke shares the Docker engine with whatever else runs on the machine,
so it cannot ask "did anything change?". It asks two narrower questions:

1. Is anything of the smoke's own left? Ours is: a container, volume or
   network labelled com.docker.compose.project=<project> or named with the
   project's prefix; a container labelled lanternfish.smoke.run=<run id>
   (every direct `docker run` of the smoke carries it); when the smoke
   built its image, a container of that image and the built tag itself;
   and any volume that one of our containers mounted (the Docker event
   stream names the container of every mount: that is how an anonymous
   volume, which has no label and a random name, is tied to the smoke).
   Anything of ours already in the before snapshot is also a failure: the
   cleanup removes it, and it may be someone's real data.
2. Is anything that was there before gone, or a tag that was there before
   moved to another image? The smoke could do either (a removal, a pull).
   One exception, since other projects' CI comes and goes on a shared
   engine: a container, volume or network that carried another project's
   owner label (com.docker.compose.project or any *.project label, whose
   value is neither the smoke's project nor lanternfish*), and whose
   destroy event is in the stream, is a NOTE. The smoke removes only by its
   own project, run label, network name and built tag, so it cannot remove
   those. Unlabelled objects, anonymous volumes, anything of a lanternfish
   project and every image tag or id stay failures.

Besides those, a pull is a failure when it is of a lanternfish/* image or
of an image a container of ours ran, and a container of ours that ran an
image not present before (pulled, by whatever path) is a failure.

Everything else that differs is a NOTE, not a failure: objects that
appeared and are not ours, foreign containers that changed state, pulls of
images that no container of ours ran.

Input, in --dir: before/ and after/ (containers, images, volumes, networks:
the tab-separated lists smoke.sh's snapshot() writes) and events (the
`docker events --format '{{json .}}'` stream recorded from before the first
action to after the last). A missing file fails: no guard is a failure.

  smoke_guard.py check       --dir D --project P --image I --built 0|1 --run R
      [--min-ours N]: FAIL and NOTE lines; exit 1 on any FAIL, else 0.
      --min-ours: a run that started containers passes 1, so an event
      stream that records nothing fails rather than ties nothing.
  smoke_guard.py ours --snap S --dir D --project P --image I --built 0|1 --run R
      the smoke's own objects in snapshot S, one per line; exit 1 if any
      (smoke.sh refuses to start then), 2 if S is incomplete.
  smoke_guard.py our-volumes --dir D --project P --image I --built 0|1 --run R
      the volumes our containers mounted, other than project-named ones
      (for the mid-run "no anonymous volume left" checks); needs only events.
"""

import argparse
import json
import os
import sys

RUN_LABEL = "lanternfish.smoke.run"
PROJECT_LABEL = "com.docker.compose.project"
KINDS = ("containers", "images", "volumes", "networks")


class Missing(Exception):
    pass


def labels_of(s):
    out = {}
    for part in s.split(","):
        if "=" in part:
            k, v = part.split("=", 1)
            out[k] = v
    return out


def read_lines(path):
    if not os.path.isfile(path):
        raise Missing(path)
    with open(path, encoding="utf-8", errors="replace") as f:
        return [line.rstrip("\n") for line in f if line.strip()]


def read_snapshot(d):
    snap = {}
    for kind in KINDS:
        rows = []
        for line in read_lines(os.path.join(d, kind)):
            rows.append(line.split("\t"))
        snap[kind] = rows
    containers = {}
    for r in snap["containers"]:
        r += [""] * (5 - len(r))
        containers[r[0]] = {"name": r[1], "image": r[2], "state": r[3], "labels": labels_of(r[4])}
    images = {}  # tag -> id
    image_ids = set()
    for r in snap["images"]:
        r += [""] * (2 - len(r))
        image_ids.add(r[0])
        if not r[1].endswith(":<none>") and not r[1].startswith("<none>"):
            images[r[1]] = r[0]
    volumes = {}
    for r in snap["volumes"]:
        r += [""] * (2 - len(r))
        volumes[r[0]] = labels_of(r[1])
    networks = {}
    for r in snap["networks"]:
        r += [""] * (3 - len(r))
        networks[r[0]] = {"name": r[1], "labels": labels_of(r[2])}
    return {"containers": containers, "images": images, "image_ids": image_ids,
            "volumes": volumes, "networks": networks}


def read_events(d):
    events = []
    for line in read_lines(os.path.join(d, "events")):
        try:
            e = json.loads(line)
        except ValueError:
            continue
        actor = e.get("Actor") or {}
        events.append({
            "type": e.get("Type", ""),
            "action": (e.get("Action") or "").split(":")[0],
            "id": actor.get("ID", ""),
            "attrs": actor.get("Attributes") or {},
        })
    return events


def owner_of(labels):
    """The project an object's labels say owns it, or None."""
    if labels.get(PROJECT_LABEL):
        return labels[PROJECT_LABEL]
    for k in sorted(labels):
        if k.endswith(".project") and labels[k]:
            return labels[k]
    return None


def norm_ref(ref):
    """docker.io/library/alpine -> alpine:latest; a digest or id unchanged."""
    if ref.startswith("sha256:"):
        return ref
    for prefix in ("docker.io/library/", "docker.io/", "index.docker.io/library/"):
        if ref.startswith(prefix):
            ref = ref[len(prefix):]
            break
    last = ref.rsplit("/", 1)[-1]
    if "@" not in ref and ":" not in last:
        ref += ":latest"
    return ref


class Guard:
    def __init__(self, a):
        self.p = a.project
        self.image = a.image
        self.built = a.built == "1"
        self.run = a.run
        self.min_ours = a.min_ours

    def named_ours(self, name):
        return name.startswith(self.p + "-") or name.startswith(self.p + "_")

    def container_ours(self, name, image, labels):
        return (labels.get(PROJECT_LABEL) == self.p
                or labels.get(RUN_LABEL) == self.run
                or self.named_ours(name)
                or (self.built and norm_ref(image) == norm_ref(self.image)))

    def ours_from_events(self, events):
        """(container ids, {container id: image}, volume names) of ours."""
        cids, images = set(), {}
        for e in events:
            if e["type"] == "container" and e["action"] == "create":
                at = e["attrs"]
                if self.container_ours(at.get("name", ""), at.get("image", ""), at):
                    cids.add(e["id"])
                    images[e["id"]] = at.get("image", "")
        vols = set()
        for e in events:
            if e["type"] == "volume" and e["action"] == "mount" and e["attrs"].get("container") in cids:
                vols.add(e["id"])
        return cids, images, vols

    def foreign_owner(self, labels):
        o = owner_of(labels)
        if o is None or o == self.p or o.startswith("lanternfish"):
            return None
        return o

    def ours_in(self, snap):
        """Descriptions of the smoke's own objects in one snapshot."""
        out = []
        for cid, c in sorted(snap["containers"].items()):
            if self.container_ours(c["name"], c["image"], c["labels"]):
                out.append("container %s (%s, %s)" % (c["name"], cid[:12], c["state"]))
        for v, lab in sorted(snap["volumes"].items()):
            if lab.get(PROJECT_LABEL) == self.p or self.named_ours(v):
                out.append("volume %s" % v)
        for nid, n in sorted(snap["networks"].items()):
            if n["labels"].get(PROJECT_LABEL) == self.p or self.named_ours(n["name"]):
                out.append("network %s" % n["name"])
        if self.built and self.image in snap["images"]:
            out.append("image %s" % self.image)
        return out

    def our_volumes(self, d):
        _, _, vols = self.ours_from_events(read_events(d))
        return sorted(v for v in vols if not self.named_ours(v))

    def check(self, d):
        fails, notes = [], []
        try:
            before = read_snapshot(os.path.join(d, "before"))
            after = read_snapshot(os.path.join(d, "after"))
        except Missing as m:
            return ["no Docker snapshot %s: the guard cannot run" % m], []
        try:
            events = read_events(d)
        except Missing:
            return ["no Docker event stream: the guard cannot tie volumes or pulls to the smoke"], []
        cids, cimages, mounted = self.ours_from_events(events)
        for what in self.ours_in(before):
            fails.append("before the run: %s of the smoke's was already here; the cleanup would remove it" % what)
        destroyed = {(e["type"], e["id"]) for e in events if e["action"] == "destroy"}

        def gone(kind, key, what, labels):
            o = self.foreign_owner(labels)
            if o is not None and (kind, key) in destroyed:
                notes.append("%s (project %s, not ours) that was here before was removed" % (what, o))
            else:
                fails.append("%s that was here before is gone" % what)
        notes.append("%d events; %d containers of the smoke's; %d volumes they mounted"
                     % (len(events), len(cids), len(mounted)))
        if len(cids) < self.min_ours:
            fails.append("the event stream recorded %d containers of the smoke's (wanted %d or more): "
                         "it is not recording, so nothing can be tied to the smoke" % (len(cids), self.min_ours))

        # 1. Nothing of ours is left.
        for cid, c in sorted(after["containers"].items()):
            if cid in cids or self.container_ours(c["name"], c["image"], c["labels"]):
                fails.append("container %s (%s, %s) of the smoke's is left" % (c["name"], cid[:12], c["state"]))
        for v, lab in sorted(after["volumes"].items()):
            if v in mounted or lab.get(PROJECT_LABEL) == self.p or self.named_ours(v):
                fails.append("volume %s of the smoke's is left" % v)
        for nid, n in sorted(after["networks"].items()):
            if n["labels"].get(PROJECT_LABEL) == self.p or self.named_ours(n["name"]):
                fails.append("network %s of the smoke's is left" % n["name"])
        if self.built and self.image in after["images"]:
            fails.append("image %s, built by the smoke, is left" % self.image)

        # 2. What was there before (and is not ours) is still there, unchanged.
        for cid, c in sorted(before["containers"].items()):
            if self.container_ours(c["name"], c["image"], c["labels"]):
                continue
            if cid not in after["containers"]:
                gone("container", cid, "container %s (%s)" % (c["name"], cid[:12]), c["labels"])
            elif after["containers"][cid]["state"] != c["state"]:
                notes.append("container %s (not ours) %s -> %s" % (c["name"], c["state"], after["containers"][cid]["state"]))
        for v, lab in sorted(before["volumes"].items()):
            if lab.get(PROJECT_LABEL) == self.p or self.named_ours(v):
                continue
            if v not in after["volumes"]:
                gone("volume", v, "volume %s" % v, lab)
        for nid, n in sorted(before["networks"].items()):
            if n["labels"].get(PROJECT_LABEL) == self.p or self.named_ours(n["name"]):
                continue
            if nid not in after["networks"]:
                gone("network", nid, "network %s" % n["name"], n["labels"])
        for tag, iid in sorted(before["images"].items()):
            if self.built and tag == self.image:
                continue
            now = after["images"].get(tag)
            if now is None:
                fails.append("tag %s that was here before is gone" % tag)
            elif now != iid:
                fails.append("tag %s moved from %s to %s (pulled or built over?)" % (tag, iid[:19], now[:19]))
        for iid in sorted(before["image_ids"] - after["image_ids"]):
            fails.append("image %s that was here before is gone" % iid[:19])

        # 3. No pull for the smoke.
        ran = {norm_ref(i) for i in cimages.values()}
        for e in events:
            if e["type"] == "image" and e["action"] == "pull":
                ref = norm_ref(e["id"])
                if ref in ran or ref.startswith("lanternfish/") or ref == norm_ref(self.image):
                    fails.append("pull of %s while the smoke ran" % e["id"])
                else:
                    notes.append("pull of %s (no container of the smoke's ran it)" % e["id"])
        present = {norm_ref(t) for t in before["images"]} | before["image_ids"]
        if self.built:
            present.add(norm_ref(self.image))
        for cid, img in sorted(cimages.items()):
            if norm_ref(img) not in present:
                fails.append("container %s of the smoke's ran %s, which was not here before (pulled?)" % (cid[:12], img))

        # Notes: what appeared and is not ours.
        for cid, c in sorted(after["containers"].items()):
            if cid not in before["containers"] and cid not in cids and not self.container_ours(c["name"], c["image"], c["labels"]):
                notes.append("container %s (not ours) appeared" % c["name"])
        for v, lab in sorted(after["volumes"].items()):
            if v not in before["volumes"] and v not in mounted and lab.get(PROJECT_LABEL) != self.p and not self.named_ours(v):
                notes.append("volume %s (not ours) appeared" % v)
        for nid, n in sorted(after["networks"].items()):
            if nid not in before["networks"] and not self.named_ours(n["name"]) and n["labels"].get(PROJECT_LABEL) != self.p:
                notes.append("network %s (not ours) appeared" % n["name"])
        for tag in sorted(set(after["images"]) - set(before["images"])):
            if not (self.built and tag == self.image):
                notes.append("image %s (not ours) appeared" % tag)
        return fails, notes


def main(argv):
    ap = argparse.ArgumentParser(prog="smoke_guard.py")
    ap.add_argument("command", choices=("check", "our-volumes", "ours"))
    ap.add_argument("--snap", help="ours: the snapshot directory to look in")
    ap.add_argument("--dir", required=True)
    ap.add_argument("--project", required=True)
    ap.add_argument("--image", required=True)
    ap.add_argument("--built", required=True, choices=("0", "1"))
    ap.add_argument("--run", required=True)
    ap.add_argument("--min-ours", type=int, default=0,
                    help="fail unless the events show this many containers of the smoke's")
    a = ap.parse_args(argv)
    g = Guard(a)
    if a.command == "ours":
        try:
            found = g.ours_in(read_snapshot(a.snap or ""))
        except Missing as m:
            print("smoke_guard.py: no Docker snapshot %s" % m, file=sys.stderr)
            return 2
        for what in found:
            print(what)
        return 1 if found else 0
    if a.command == "our-volumes":
        try:
            for v in g.our_volumes(a.dir):
                print(v)
        except Missing as m:
            print("smoke_guard.py: no Docker event stream (%s)" % m, file=sys.stderr)
            return 1
        return 0
    fails, notes = g.check(a.dir)
    for n in notes:
        print("NOTE guard: " + n)
    for f in fails:
        print("FAIL guard: " + f)
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))

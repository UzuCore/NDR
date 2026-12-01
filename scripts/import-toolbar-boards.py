"""Import the supplied regenerated 11-icon NDR toolbar sets.

Usage: python scripts/import-toolbar-boards.py D:/NDRworks/assets/regenerated-video
Preserve the exact PNG bytes of every source atlas, including complete
redraws in redraw-05-28 (numbered by the published display order).
Never recolor, move, resample, or overwrite source artwork.
"""
from pathlib import Path
import argparse
import hashlib
import json
from PIL import Image

NAMES = [
    "Fluent", "Outline", "Filled", "Rounded", "Geometric", "Minimal",
    "Glossy", "Subtle Gradient", "Monochrome", "High Contrast",
    "Neon Line", "Soft Pastel", "Glassmorphism", "Skeuomorphic", "Pixel",
    "Duotone", "Metallic", "Ribbon", "Technical", "Accent Block",
    "Claymorphism", "Origami", "Holographic", "Stencil", "Isometric",
    "Cut Paper", "Sticker", "Blueprint", "Crystal", "Soft Shadow",
]
ORDER = ["back", "forward", "desktop", "documents", "pictures", "music",
         "videos", "downloads", "recyclebin", "favorites", "addpath"]
CELL = 32

# Original source 04 is displayed as 05 after the Isometric promotion.
# Redraw directories use the published numbers, not the original IDs.
REDRAW_IDS = {4: 5, 28: 28}


def load_source(source):
    records = []
    distinct = set()
    for i, name in enumerate(NAMES, 1):
        input_id = REDRAW_IDS.get(i, i)
        folder = source / f"{i:02d}"
        if i in REDRAW_IDS:
            folder = source / "redraw-05-28" / f"{input_id:02d}"
        manifest = json.loads((folder / "manifest.json").read_text(encoding="utf-8-sig"))
        asset = folder / f"{input_id:02d}-dark.png"
        data = asset.read_bytes()
        digest = hashlib.sha256(data).hexdigest()
        if (manifest["id"] != input_id or manifest["cell"] != [CELL, CELL]
                or manifest["order"] != ORDER or manifest["asset"] != asset.name
                or manifest["sha256"] != digest or digest in distinct):
            raise ValueError(f"Invalid source manifest or duplicate artwork: {asset}")
        distinct.add(digest)
        icons = []
        with Image.open(asset) as im:
            if im.mode != "RGBA" or im.size != (CELL * len(ORDER), CELL):
                raise ValueError(f"Invalid RGBA atlas dimensions: {asset}")
            for j, kind in enumerate(ORDER):
                mask = im.crop((j*CELL, 0, (j+1)*CELL, CELL)).getchannel("A")
                bounds = mask.getbbox()
                expected = manifest["icons"][j]
                if (not bounds or mask.getextrema()[1] < 128
                        or min(bounds[:2]) < 3 or max(bounds[2:]) > CELL-3
                        or expected != {"name": kind, "bounds": list(bounds)}):
                    raise ValueError(f"Invalid artwork or bounds: {asset} / {kind}")
                icons.append(expected)
        record = {"id": i, "name": name, "asset": f"{i:02d}.png",
                  "sha256": digest, "icons": icons}
        if i in REDRAW_IDS:
            record["redraw_id"] = input_id
            record["source_asset"] = asset.relative_to(source).as_posix()
        records.append((record, data))
    # Source numbers remain unchanged; only the published display order
    # changes. Keep source provenance for repeatable packaging.
    ordered = [records[24], *records[:24], *records[25:]]
    for i, (record, _) in enumerate(ordered, 1):
        record["source_id"] = record["id"]
        record["id"] = i
        record["asset"] = f"{i:02d}.png"
    return ordered

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path)
    parser.add_argument("--output", type=Path, default=Path(__file__).resolve().parents[1]/"Resources/Skins/toolbar-sets")
    args = parser.parse_args()
    source, out = args.source.resolve(), args.output.resolve()
    if out == source or source.is_relative_to(out) or out.is_relative_to(source):
        raise ValueError("Source and output directories must not overlap")
    records = load_source(source)
    out.mkdir(parents=True, exist_ok=True)
    allowed = {"manifest.json"} | {f"{i:02d}{suffix}.png" for i in range(1,31) for suffix in ("", "-dark", "-light")}
    for p in out.iterdir():
        if p.name not in allowed or not p.is_file() or p.is_symlink():
            raise ValueError(f"Unexpected output entry: {p}")
    for record, data in records:
        (out / record["asset"]).write_bytes(data)
    manifest = {"schema": 2, "order_version": 2, "cell": [CELL, CELL], "order": ORDER,
                "sets": [record for record, _ in records]}
    (out / "manifest.json").write_text(json.dumps(manifest, indent=2)+"\n", encoding="utf-8")
    # Only retire the known old generated variants; original source is untouched.
    for i in range(1,31):
        for variant in ("dark", "light"):
            (out / f"{i:02d}-{variant}.png").unlink(missing_ok=True)
    print(f"Imported {len(records)} shared atlases / {len(records)*len(ORDER)} icons, including two complete redraws; exact source bytes.")

if __name__ == "__main__":
    main()

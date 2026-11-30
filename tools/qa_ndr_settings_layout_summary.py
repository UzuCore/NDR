"""Count every text row in the focused settings layout audit (no PS array coercion)."""
import argparse
import collections
import json
from pathlib import Path

def summarize(root: Path) -> dict:
    result = collections.Counter()
    locales = collections.Counter()
    for report in root.rglob("*.layout.json"):
        rows = json.loads(report.read_text(encoding="utf-8-sig"))
        if not isinstance(rows, list) or not all(isinstance(r, dict) for r in rows):
            raise ValueError(f"Invalid layout report: {report}")
        result["files"] += 1
        locales[report.parent.name] += 1
        result["empty"] += not rows
        size = "normal" if "1400x850" in report.name else "compact"
        result[size] += len(rows)
        for key in ("clipped", "elided", "missing"):
            result[size + key.title()] += sum(bool(r.get(key)) for r in rows)
    result["locales"] = len(locales)
    if len(locales) != 40 or any(n != 45 for n in locales.values()) or result["empty"]:
        raise ValueError(f"Incomplete 40 x 9 x 5 sweep: {dict(result)}")
    return dict(result)

if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("root", type=Path)
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    report = json.dumps(summarize(args.root), indent=2, sort_keys=True)
    if args.output:
        args.output.write_text(report + "\n", encoding="utf-8")
    print(report)

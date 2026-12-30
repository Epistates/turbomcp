"""Render the five dispatch_instructions cases from Gungraun schema 7."""
import json
from pathlib import Path
import sys

CASES = {
    ("dispatch", "tools_call"),
    ("dispatch", "tools_call_authenticated"),
    ("dispatch", "tools_call_wide_schema"),
    ("encode", "tools_call"),
    ("decode", "tools_call"),
}


def collect(summaries, paired):
    rows = {}
    for item in summaries:
        if item["version"] != "7":
            raise ValueError("Unexpected Gungraun schema")
        key = (item["function_name"], item["id"])
        if key not in CASES or key in rows:
            raise ValueError("Unexpected or duplicate benchmark")
        profile, = [p for p in item["profiles"] if p["tool"] == "Callgrind"]
        data = profile["data"]
        metrics = data["total"]["metrics"]
        if not metrics:
            part, = data["parts"]
            metrics = part["metrics"]
        values = metrics["Ir"]["values"]
        if set(values) != ({"new", "old"} if paired else {"new"}):
            raise ValueError("Expected matching comparison sides")
        if any(type(v) is not int or not 0 < v < 2**64 for v in values.values()):
            raise ValueError("Invalid instruction count")
        rows[key] = values
    if rows.keys() != CASES:
        raise ValueError("Incomplete benchmark set")
    return rows


def report(rows):
    print("### Instructions per benchmark batch")
    print("| Case | Base | Current | Change |")
    print("| --- | ---: | ---: | ---: |")
    for (name, case), values in sorted(rows.items()):
        old, new = values.get("old"), values["new"]
        delta = f"{new / old - 1:+.2%}" if old else "—"
        print(f"| {name} / {case} | {old or '—'} | {new} | {delta} |")


if __name__ == "__main__":
    files = Path("target/gungraun").rglob("summary.json")
    report(collect((json.loads(p.read_text()) for p in files), "--paired" in sys.argv))

"""Compare KiCad error types and affected objects against reviewed project baselines."""
from collections import Counter
import json
from pathlib import Path
import re
import sys


def findings(report):
    data = json.loads(report.read_text())
    if report.stem.endswith("-erc"):
        return [v for sheet in data["sheets"] for v in sheet["violations"]]
    return data["violations"] + data["unconnected_items"] + data["schematic_parity"]


errors = []
for board in ("controller", "leds"):
    for check in ("erc", "drc"):
        name = f"{board}-{check}"
        for error in findings(Path(sys.argv[1]) / f"{name}.json"):
            objects = sorted(item["uuid"] for item in error["items"])
            # KiCad can choose different endpoints for the same disconnected net.
            if error["type"] == "unconnected_items":
                nets = {net for item in error["items"]
                        for net in re.findall(r"\[([^]]+)\]", item["description"])}
                if nets:
                    objects = sorted(nets)
            errors.append(" ".join([name, error["type"], *objects]))
            print(name, error["description"], [i["description"] for i in error["items"]])

baseline = Path(__file__).with_name("pcb-errors.txt")
if sys.argv[2:] == ["--write-baseline"]:
    baseline.write_text("".join(line + "\n" for line in sorted(errors)))
else:
    known = Counter(baseline.read_text().splitlines())
    new = Counter(errors) - known
    if new:
        sys.exit("New KiCad errors:\n" + "\n".join(new.elements()))
    if known - Counter(errors):
        sys.exit("Remove resolved errors from scripts/pcb-errors.txt after reviewing the reports.")

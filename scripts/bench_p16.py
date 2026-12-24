"""Run the unchanged P15 mounted workload against v2 and P16 only.

Usage: python scripts/bench_p16.py EXE NEW_DIR --long --lifecycle
Add --rounds N to alternate the order, or use --quick --stress / --quick --soak.
"""
from pathlib import Path
import sys

# P15 is frozen and starts its own three-way driver at import time. Load
# only the definitions before that driver; fail if the boundary changes.
script = Path(__file__).with_name("bench_p15.py")
workload, boundary, _ = script.read_text(encoding="utf8").partition("\norders = ")
if not boundary:
    raise RuntimeError("unexpected P15 benchmark layout")
benchmark = {}
exec(compile(workload, str(script), "exec"), benchmark)
rounds = int(sys.argv[sys.argv.index("--rounds") + 1]) if "--rounds" in sys.argv else 1
for index in range(rounds):
    for mode in (("v2", "p16") if index % 2 == 0 else ("p16", "v2")):
        benchmark["trial"](mode, index)

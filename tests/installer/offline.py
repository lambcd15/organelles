"""Lists the inputs of the derivations given before --, including those of any
input that the derivations after it do not share, as { path: { drv, output } }"""
import json, re, sys
from functools import cache
from pathlib import Path


@cache
def inputs(drv):
    found = re.findall(r'\("(/nix/store/[^"]+\.drv)",\[([^]]*)\]\)', Path(drv).read_text())
    return {path: re.findall(r'"([^"]+)"', outputs) for path, outputs in found}


@cache
def output_paths(drv):
    listed = Path(drv).read_text().split("],[", 1)[0]
    return dict(re.findall(r'\("([^"]+)","(/nix/store/[^"]+)"', listed))


def closure(drvs):
    seen, queue = set(), list(drvs)
    while queue:
        if (drv := queue.pop()) not in seen:
            seen.add(drv)
            queue.extend(inputs(drv))
    return seen


split = sys.argv.index("--")
roots, known = sys.argv[1:split], closure(sys.argv[split + 1:])
needed, seen, queue = {}, set(), list(roots)
while queue:
    if (drv := queue.pop()) in seen:
        continue
    seen.add(drv)
    for path, outputs in inputs(drv).items():
        if path in known:
            needed |= {output_paths(path)[output]: {"drv": path, "output": output} for output in outputs}
        else:
            queue.append(path)
json.dump(needed, sys.stdout)
print(f"{len(seen)} derivations differ, {len(needed)} go into them", file=sys.stderr)

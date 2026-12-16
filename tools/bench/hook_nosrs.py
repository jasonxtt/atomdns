import json, os, sys
root = os.environ["ROOT"]
for name in sys.argv[1:]:
    p = os.path.join(root, "srs", name)
    d = json.load(open(p))
    for e in d: e["enabled"] = False
    json.dump(d, open(p, "w"))

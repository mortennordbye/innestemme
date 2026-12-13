"""How many texts each word filter says yes to in one intent_corpus output and not the other:
shapes.py <base.txt> <other.txt>. The filters are the `shape:` line of each text; a text without
one has none.
"""

import sys


def shapes(path):
    found, text = {}, None
    with open(path, encoding="utf-8") as lines:
        for line in lines:
            line = line.rstrip("\n")
            if not line.startswith("  "):
                text = line
                found.setdefault(text, set())
            elif line.startswith("  shape: ") and text is not None:
                found[text].update(line[len("  shape: ") :].split())
    return found


base, other = shapes(sys.argv[1]), shapes(sys.argv[2])
names = sorted(set().union(*base.values(), *other.values()))
for name in names:
    now = sum(1 for t, s in other.items() if name in s and name not in base.get(t, set()))
    gone = sum(1 for t, s in base.items() if name in s and name not in other.get(t, set()))
    for count, word in ((gone, "no longer"), (now, "now")):
        if count:
            print(f"  {name}: {count} text{'s' if count != 1 else ''} {word}")

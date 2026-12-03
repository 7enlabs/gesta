
#!/usr/bin/env python3
"""A tree shaped like the one the slow status was measured on.

The 7.9 s number came from a shallow clone of the Linux kernel: 97,284 files, 6,337 directories,
375 `.gitignore` files and 129 distinct patterns after merging, 13 of them negations. That clone does
not fit in this container's memory, so this builds the same shape instead - the cost being measured
is the ignore matcher's work per entry, which depends on the pattern set and the file count, not on
what the files contain.

    python3 bench/ignore_tree.py <dir>
"""
import os, sys

ROOT = sys.argv[1] if len(sys.argv) > 1 else "/tmp/ignoretree"

# The pattern set the kernel's .gitignore files reduce to, in the proportions that mattered: mostly
# suffixes, a few names, and 13 negations, which are what made the ordered loop unavoidable.
PATTERNS = (
    ["*.o", "*.ko", "*.cmd", "*.mod", "*.mod.c", "*.a", "*.so", "*.d", "*.i", "*.s", "*.lst"]
    + ["*.log", "*.tmp", "*.swp", "*.orig", "*.rej", "*.bak", "*.pyc", "*.class", "*.jar"]
    + [".*.cmd", ".*.d", "*.o.d", "*.tmp.o"]
    + ["/build/", "/dist/", "/target/", "/node_modules/", "/.cache/", "/.venv/"]
    + ["core", "vmlinux", "System.map", "modules.order", "Module.symvers", "cscope.out", "tags"]
    + ["!scripts/*.cmd", "!tools/*.cmd", "!arch/x86/*.o", "!keep.log", "!*.tmp.o.keep"]
    + [f"*.gen{i}" for i in range(20)]
    + [f"/dir{i}/generated/" for i in range(10)]
    + [f"pattern{i}*" for i in range(20)]
)
NEGATIONS = 5


def main() -> int:
    os.makedirs(ROOT, exist_ok=True)
    # At the root, not in the subdirectories: the walk reads `.gitignore` and `.zenignore` from the
    # repository root only. A fixture that scatters them measures the default rules alone, which is
    # how a first attempt at this blamed the matcher and then failed to see it (see ignore_time.py).
    with open(os.path.join(ROOT, ".gitignore"), "w") as f:
        f.write("\n".join(PATTERNS) + "\n")
    files = 0
    for g in range(40):
        for s in range(50):
            d = os.path.join(ROOT, f"g{g:02d}", f"s{s:02d}")
            os.makedirs(d, exist_ok=True)
            # One .gitignore per directory group, not per directory: 375 files over 2,000
            # directories is the kernel's ratio.
            if s == 0:
                with open(os.path.join(d, ".gitignore"), "w") as f:
                    f.write("\n".join(PATTERNS) + "\n")
            for k in range(50):
                name = f"f{k:02d}.c" if k % 10 else f"f{k:02d}.o"
                with open(os.path.join(d, name), "w") as f:
                    f.write("int x;\n")
                files += 1
    print(f"{ROOT}: {files} files, {len(PATTERNS)} patterns, {NEGATIONS} negations")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

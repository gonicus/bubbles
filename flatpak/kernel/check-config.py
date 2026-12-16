#!/usr/bin/env python3
"""Fail the build if an option of our fragment did not end up in .config as requested."""
import sys


def read_options(path):
    """Map each option to its value; kconfig writes disabled options as '# CONFIG_X is not set'."""
    options = {}
    for line in open(path):
        line = line.strip()
        if line.startswith("CONFIG_"):
            name, value = line.split("=", 1)
            options[name] = value
        elif line.startswith("# CONFIG_") and line.endswith(" is not set"):
            options[line.removeprefix("# ").removesuffix(" is not set")] = "n"
    return options


fragment, config = sys.argv[1], sys.argv[2]
requested = read_options(fragment)
actual = read_options(config)

failed = False
for name, value in requested.items():
    if name not in actual:
        print(f"{name}={value}: missing from .config (misspelled, or its dependencies are off)")
        failed = True
    elif actual[name] != value:
        print(f"{name}={value}: .config has {actual[name]}")
        failed = True

sys.exit(1 if failed else 0)

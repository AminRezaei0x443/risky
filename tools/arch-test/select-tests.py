#!/usr/bin/env python3
"""Select riscv-arch-test sources for Risky the way RISCOF would.

Usage: select-tests.py <riscv-test-suite dir> <exclusions.tsv>

Mirrors riscof/framework/test.py (generate_test_pool, eval_cond, prod_isa)
for the DUT ISA string below: a test is applicable when every `check` in at
least one RVTEST_CASE part holds, and it is compiled with the first
RVTEST_ISA entry whose extensions the DUT implements. Collected `def`s
become -D macros, plus XLEN and FLEN exactly as RISCOF adds them.

Tests whose active parts define a trap routine must be listed, with a
reason, in exclusions.tsv; anything unlisted or stale is an error so the
exclusion list stays exact for the pinned revision.

Prints one tab-separated line per applicable, non-excluded test:
    suite  name  source  march  macros
"""
import re
import sys
from pathlib import Path

DUT_ISA = "RV64IMAFDCZicsr_Zifencei"
# Platform facts RISCOF reads from the platform/ISA YAML. Risky traps on
# misaligned data accesses instead of performing them.
PLATFORM = {"hw_data_misaligned_support": False}
TRAP_ROUTINES = ("rvtest_mtrap_routine", "rvtest_strap_routine", "rvtest_vtrap_routine")

CASE_RE = re.compile(r'^\s*RVTEST_CASE\(\s*\d+\s*,\s*"([^"]*)"', re.MULTILINE)
ISA_RE = re.compile(r'^\s*RVTEST_ISA\(\s*"([^"]*)"\s*\)', re.MULTILINE)


def extensions(isa: str) -> tuple[int, set[str]]:
    match = re.fullmatch(r"RV(32|64)([A-Z]*?)((?:_?[ZSX][a-z0-9]+)*)", isa.strip(), re.IGNORECASE)
    if not match:
        raise SystemExit(f"cannot parse ISA string {isa!r}")
    single = set(match.group(2).upper())
    multi = {part.capitalize() for part in re.findall(r"[ZSXzsx][a-z0-9]+", match.group(3))}
    return int(match.group(1)), single | multi


DUT_XLEN, DUT_EXTS = extensions(DUT_ISA)


def condition_holds(check: str) -> bool:
    check = check.strip()
    if ":=" in check:
        key, value = (part.strip() for part in check.split(":=", 1))
        if key == "ISA":
            regex = re.fullmatch(r"regex\((.*)\)", value)
            if not regex:
                return value == DUT_ISA
            return re.match(regex.group(1), DUT_ISA) is not None
        if key in PLATFORM:
            return str(PLATFORM[key]) == value
    # range_writable/islegal/unknown spec nodes: RISCOF returns False when
    # the node is absent from the DUT spec, and Risky publishes none.
    return False


def select(path: Path) -> tuple[str, list[str]] | None:
    text = path.read_text()
    macros: list[str] = []
    for case in CASE_RE.findall(text):
        checks, defines = [], []
        for item in case.lstrip("/").split(";"):
            item = item.strip()
            if item.startswith("check"):
                checks.append(item[len("check"):])
            elif item.startswith("def"):
                defines.append(item[len("def"):].strip())
        if all(condition_holds(c) for c in checks):
            macros.extend(defines)
    if not macros:
        return None
    isas = ISA_RE.findall(text)
    if len(isas) != 1:
        raise SystemExit(f"{path}: expected one RVTEST_ISA, found {len(isas)}")
    for isa in isas[0].split(","):
        xlen, exts = extensions(isa)
        if xlen == DUT_XLEN and exts <= DUT_EXTS:
            break
    else:
        return None
    macros.append(f"XLEN={xlen}")
    if re.match(r"^[^(Z,z)]+D.*$", isa):
        macros.append("FLEN=64")
    elif re.match(r"^[^(Z,z)]+F.*$", isa):
        macros.append("FLEN=32")
    return isa.lower(), macros


def main() -> None:
    suite_dir = Path(sys.argv[1])
    exclusions: dict[str, str] = {}
    for line in Path(sys.argv[2]).read_text().splitlines():
        if line.strip() and not line.startswith("#"):
            source, reason = line.split("\t", 1)
            exclusions[source] = reason
    seen_excluded: set[str] = set()
    names: dict[tuple[str, str], str] = {}
    errors: list[str] = []
    for path in sorted(suite_dir.glob("rv*_m/**/*.S")):
        source = path.relative_to(suite_dir).as_posix()
        selected = select(path)
        if selected is None:
            continue
        march, macros = selected
        if source in exclusions:
            seen_excluded.add(source)
            continue
        if any(m.split("=")[0] in TRAP_ROUTINES for m in macros):
            errors.append(f"{source}: needs a trap handler; add it to exclusions with a reason")
            continue
        suite = path.relative_to(suite_dir).parts[1]
        key = (suite, path.stem)
        if key in names:
            errors.append(f"{source}: name collides with {names[key]}")
        names[key] = source
        print("\t".join([suite, path.stem, source, march, " ".join(macros)]))
    errors += [f"{s}: listed in exclusions but not selected" for s in sorted(set(exclusions) - seen_excluded)]
    if errors:
        raise SystemExit("\n".join(errors))


if __name__ == "__main__":
    main()

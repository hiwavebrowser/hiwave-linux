#!/usr/bin/env python3
"""Fail when a DisplayCommand variant is only ever constructed from dead code.

Prometheus's N3, and #41 is the case study. I added
`DisplayCommand::BoxShadow` and called the emitter from `render_box` - which
is marked `#[allow(dead_code)]` and labelled "legacy method". It compiled,
every existing test stayed green, and the reaching test stayed red with NO
ERROR ANYWHERE, because a dead function accepts calls perfectly well. I lost
a debugging round to it while holding wireability.py, which exists to detect
exactly that shape.

This is the mechanical version of that lesson. A paint command constructed
only inside dead code is a display-list variant that can never appear in a
display list - a dead wire that looks like a feature.

WHAT IT IS NOT. It does not prove a variant reaches the screen: the renderer
still has to handle it, and the emitter still has to be called with data that
passes its gates. It rules out one specific silent failure, which is worth
saying because a check that oversells itself is the thing this fleet keeps
deleting.
"""
from __future__ import annotations

import re
import sys
from pathlib import Path

LAYOUT = Path("crates/rustkit-layout/src")
BASELINE = Path(__file__).with_name("dead_emit_baseline.json")


def _production_source(src: str) -> str:
    """Drop every `#[cfg(test)]` item, leaving production code.

    NOT `src[:src.find("#[cfg(test)]")]`: layout/lib.rs declares
    `#[cfg(test)] mod flex_item_relayout_tests;` on line 27, so cutting at the
    first marker scanned 27 lines of an 8000-line file, saw no construction
    of SolidColor or Text, and reported both as dead-only. The attribute
    guards one item, which ends at the first `;` (a `mod x;` or `use`) or at
    the matching `}` of the first block, whichever comes first.
    """
    out, i = [], 0
    while True:
        m = re.compile(r"#\[cfg\(test\)\]").search(src, i)
        if not m:
            out.append(src[i:])
            return "".join(out)
        out.append(src[i:m.start()])
        semi, brace = src.find(";", m.end()), src.find("{", m.end())
        if semi != -1 and (brace == -1 or semi < brace):
            i = semi + 1
            continue
        if brace == -1:
            i = m.end()
            continue
        depth, k = 0, brace
        while k < len(src):
            if src[k] == "{":
                depth += 1
            elif src[k] == "}":
                depth -= 1
                if depth == 0:
                    break
            k += 1
        i = k + 1


def _fn_spans(src: str) -> list[tuple[str, int, int, bool]]:
    """(name, start, end, is_dead) for each fn, with its attributes inspected."""
    out = []
    for m in re.finditer(r"(?:^|\n)([ \t]*)(?:pub(?:\([^)]*\))?\s+)?fn\s+([a-z_0-9]+)", src):
        name = m.group(2)
        # attributes immediately above the fn
        head = src[max(0, m.start() - 400):m.start()]
        is_dead = "#[allow(dead_code)]" in head.split("fn ")[-1] or head.rstrip().endswith(
            "#[allow(dead_code)]"
        )
        brace = src.find("{", m.end())
        if brace < 0:
            continue
        depth, k = 0, brace
        while k < len(src):
            if src[k] == "{":
                depth += 1
            elif src[k] == "}":
                depth -= 1
                if depth == 0:
                    break
            k += 1
        out.append((name, brace, k, is_dead))
    return out


def _is_pattern(src: str, m: "re.Match[str]") -> bool:
    """True when `DisplayCommand::X {..}` at `m` is a PATTERN, not a construction.

    A `match` arm, an or-pattern, an `if let`/`let` target or a `matches!` argument names a variant to
    TAKE APART. Counting it as a construction made `tint_mask_commands` (which matches FillRect, Line,
    Polyline, StrokePolygon and StrokeRect to recolour them) look like the only place those five are
    built, and that function is reachable only from the engine, so the check called five live commands
    dead (2026-11-09, red on every Linux PR after macOS #997). The commands are built elsewhere (the
    SVG path), not in layout.

    Decided by what FOLLOWS the variant's own braces: `=>` (arm), `|` (or-pattern), a single `=`
    (`let PAT = value`), or `if` (arm guard) make it a pattern; so does a preceding `matches!(`.
    """
    open_at = m.end() - 1
    close_of = {"{": "}", "(": ")"}[src[open_at]]
    depth, k = 0, open_at
    while k < len(src):
        if src[k] == src[open_at]:
            depth += 1
        elif src[k] == close_of:
            depth -= 1
            if depth == 0:
                break
        k += 1
    after = src[k + 1:k + 40].lstrip()
    if after.startswith("=>") or after.startswith("|") or re.match(r"=(?!=)", after) or re.match(r"if\b", after):
        return True
    line_start = src.rfind("\n", 0, m.start()) + 1
    return "matches!(" in src[line_start:m.start()]



def _layout_files() -> list:
    """Every production source file of the layout crate, subdirectories included.

    The crate was one directory of files with their tests inline; since the 2026-12 split it has
    `paint/` and test modules in files of their own (`#[cfg(test)] mod x_tests;`). A flat glob missed
    the first (every command built under `paint/` read as dead) and would read the second as
    production code. A file is a test file when some file declares its module under `#[cfg(test)]`.
    """
    files = sorted(LAYOUT.rglob("*.rs"))
    test_mods = set()
    for path in files:
        test_mods |= set(re.findall(r"#\[cfg\(test\)\]\s*(?:pub(?:\([a-z]+\))?\s+)?mod\s+([a-z_0-9]+)\s*;", path.read_text()))
    return [p for p in files if p.stem not in test_mods and "tests" not in p.relative_to(LAYOUT).parts[:-1]]


def analyse() -> dict:
    variants: dict[str, list[tuple[str, bool]]] = {}
    for path in _layout_files():
        src = path.read_text()
        # ignore test modules: a variant constructed only in tests is a
        # different (and much louder) problem than one constructed only in
        # dead production code.
        prod = _production_source(src)
        spans = _fn_spans(prod)
        for m in re.finditer(r"DisplayCommand::([A-Z][A-Za-z0-9]*)\s*[{(]", prod):
            if _is_pattern(prod, m):
                continue
            v = m.group(1)
            owner = next(
                ((n, dead) for n, s, e, dead in spans if s <= m.start() <= e), ("<top-level>", False)
            )
            variants.setdefault(v, []).append(owner)

    # TRANSITIVE reachability, not "is the constructing function itself dead".
    #
    # My first version asked only whether the fn holding the construction
    # carried #[allow(dead_code)]. It did NOT fire when I reproduced the exact
    # #41 mistake, because BoxShadow is constructed inside render_box_shadows -
    # an ordinary function - which was merely CALLED from the dead render_box.
    # One level too shallow, in a checker written about depth, after learning
    # that same lesson twice (one-level callers, per-family reference check).
    #
    # So: a variant is dead-only if NONE of its constructing functions is
    # reachable from a live entry point.
    graph, live = _reachability()
    dead_only = {}
    for v, sites in variants.items():
        owners = {n for n, _ in sites}
        if owners and not (owners & live):
            dead_only[v] = sorted(owners)
    return {"variants_constructed": len(variants), "dead_only": dead_only, "live_fns": len(live)}


ENTRY_POINTS = {"build", "render_stacking_context", "layout"}


def _reachability() -> tuple[dict[str, set[str]], set[str]]:
    """Call graph over production layout code, and the set reachable from entries.

    Entry points are the display-list and layout roots the engine actually
    calls. A function only reachable via #[allow(dead_code)] paths never
    appears in `live`.
    """
    srcs = []
    for path in _layout_files():
        src = path.read_text()
        srcs.append(_production_source(src))

    all_fns: set[str] = set()
    spans_by_src = []
    for src in srcs:
        spans = _fn_spans(src)
        spans_by_src.append((src, spans))
        all_fns |= {n for n, _, _, _ in spans}

    graph: dict[str, set[str]] = {f: set() for f in all_fns}
    for src, spans in spans_by_src:
        for m in re.finditer(r"\b([a-z_0-9]+)\s*\(", src):
            callee = m.group(1)
            if callee not in all_fns:
                continue
            if src[max(0, m.start() - 3):m.start()].endswith("fn "):
                continue
            owner = next((n for n, s, e, dead in spans if s <= m.start() <= e and not dead), None)
            # calls made FROM a dead function do not propagate liveness
            if owner and owner != callee:
                graph.setdefault(owner, set()).add(callee)

    live = {f for f in ENTRY_POINTS if f in all_fns}
    stack = list(live)
    while stack:
        for callee in graph.get(stack.pop(), ()):
            if callee not in live:
                live.add(callee)
                stack.append(callee)
    return graph, live


def main() -> int:
    import json

    r = analyse()
    # Baseline, same asymmetry as the reachability ratchet: a variant may only
    # LEAVE this file. The three entries here are pre-existing and genuine -
    # forms.rs and images.rs are re-exported but never called, so Border,
    # Image and BackgroundImage cannot appear in a display list on this tree.
    # Failing CI on them today would just teach everyone to ignore the check.
    known = set()
    if BASELINE.exists():
        known = set(json.loads(BASELINE.read_text())["dead_only_variants"])
    fresh = {v: fns for v, fns in r["dead_only"].items() if v not in known}
    fixed = sorted(known - set(r["dead_only"]))
    print(f"DisplayCommand variants constructed in production code: {r['variants_constructed']}")
    if fixed:
        print()
        print(f"NOW REACHABLE ({len(fixed)}): {', '.join(fixed)} - remove from "
              f"scripts/dead_emit_baseline.json.")
    if fresh:
        print()
        print(f"NEWLY CONSTRUCTED ONLY FROM DEAD CODE ({len(fresh)}):")
        for v, fns in sorted(fresh.items()):
            print(f"   DisplayCommand::{v}  <- constructed only in {', '.join(fns)}, "
                  f"none reachable from a live entry point")
        print()
        print("A paint command emitted only from dead code can never appear in a "
              "display list. Either call the emitter from a live path, or delete "
              "the variant.")
        return 1
    print(f"SUMMARY: {len(r['dead_only'])} variant(s) constructed only from dead "
          f"code, all baselined; 0 new.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

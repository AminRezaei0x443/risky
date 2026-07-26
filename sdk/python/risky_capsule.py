"""risky-capsule Python SDK (M33) — author a tool, emit its manifest.

A tool author writes an ordinary Python function and decorates it with the
capabilities it needs. The decorator records a declarative permission manifest;
`emit_manifest` writes the friendly JSON that `capsule build` turns into a
signed capsule embedding exactly those caps. The handler runs inside real
CPython under risky; the host owns transport, secrets, and OAuth.

    from risky_capsule import tool, emit_manifest

    @tool(
        network=["api.github.com:443"],
        secrets=["github.readonly"],
        files={"read": ["/input"], "write": ["/output"]},
        fuel=5_000_000,
    )
    def search_repositories(args):
        ...

    emit_manifest(search_repositories, "manifest.json")
"""

from __future__ import annotations

import json
from typing import Any, Callable, Dict, List, Optional


def tool(
    *,
    network: Optional[List[str]] = None,
    secrets: Optional[List[str]] = None,
    files: Optional[Dict[str, List[str]]] = None,
    fuel: int = 10_000_000,
    mem_bytes: int = 0,
    seed: Optional[int] = None,
    time_resolution_ns: int = 1_000_000,
    name: Optional[str] = None,
) -> Callable[[Callable], Callable]:
    """Declare a tool's capabilities. Attaches `._capsule_manifest` (a dict
    matching the `capsule build` authoring JSON) to the wrapped function."""

    def decorate(fn: Callable) -> Callable:
        caps: List[Dict[str, Any]] = [
            {"kind": "cycles", "max": int(fuel)},
            {"kind": "time", "resolution_ns": int(time_resolution_ns)},
            {"kind": "rng", "seed": seed},
        ]

        f = files or {}
        read = list(f.get("read", []))
        write = list(f.get("write", []))
        for p in sorted(set(read) | set(write)):
            caps.append(
                {
                    "kind": "file",
                    "paths": [p],
                    "read": p in read,
                    "write": p in write,
                }
            )

        dial = []
        for endpoint in network or []:
            host, _, port = endpoint.partition(":")
            dial.append({"host": host, "port": int(port) if port else 443})
        if dial:
            caps.append({"kind": "net", "dial": dial})

        fn._capsule_manifest = {  # type: ignore[attr-defined]
            "name": name or fn.__name__,
            "fuel": int(fuel),
            "mem_bytes": int(mem_bytes),
            "caps": caps,
            # `secrets` are host-brokered handles (M32); recorded for the host,
            # never embedded as values.
            "secrets": list(secrets or []),
        }
        return fn

    return decorate


def manifest_dict(fn: Callable) -> Dict[str, Any]:
    """The declared manifest dict for a `@tool`-decorated function."""
    m = getattr(fn, "_capsule_manifest", None)
    if m is None:
        raise ValueError(f"{fn!r} is not decorated with @tool")
    return m


def emit_manifest(fn: Callable, path: str) -> None:
    """Write the tool's authoring-JSON manifest to `path` for `capsule build`."""
    # `secrets` is a host-side concern, not part of the signed cap grammar.
    m = dict(manifest_dict(fn))
    m.pop("secrets", None)
    with open(path, "w") as fh:
        json.dump(m, fh, indent=2, sort_keys=True)


if __name__ == "__main__":  # tiny self-check
    @tool(network=["api.github.com:443"], files={"read": ["/input"]}, fuel=5_000_000)
    def demo(args):
        return args

    d = manifest_dict(demo)
    assert d["name"] == "demo"
    kinds = sorted(c["kind"] for c in d["caps"])
    assert kinds == ["cycles", "file", "net", "rng", "time"], kinds
    print(json.dumps(d, indent=2, sort_keys=True))

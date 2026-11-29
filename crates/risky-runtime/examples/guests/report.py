"""Summarize a small dataset inside the RISC-V CPython guest."""
import json

requests = [
    {"route": "/api/search", "duration_ms": 32},
    {"route": "/api/search", "duration_ms": 48},
    {"route": "/api/status", "duration_ms": 4},
]
print(json.dumps({
    "requests": len(requests),
    "total_ms": sum(item["duration_ms"] for item in requests),
    "slowest_route": max(requests, key=lambda item: item["duration_ms"])["route"],
}, sort_keys=True))

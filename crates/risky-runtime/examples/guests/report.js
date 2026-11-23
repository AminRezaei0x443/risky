// Summarize a small dataset inside the RISC-V QuickJS guest.
const requests = [
  { route: "/api/search", duration_ms: 32 },
  { route: "/api/search", duration_ms: 48 },
  { route: "/api/status", duration_ms: 4 },
];
const slowest = requests.reduce((a, b) => a.duration_ms > b.duration_ms ? a : b);
console.log(JSON.stringify({
  requests: requests.length,
  total_ms: requests.reduce((sum, item) => sum + item.duration_ms, 0),
  slowest_route: slowest.route,
}));

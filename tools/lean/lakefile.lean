import Lake
open Lake DSL

-- Proofs about Rust code translated by Aeneas (see README.md). The Aeneas
-- commit must match the `aeneas` binary that generated `Risky/Regions/*.lean`.
require aeneas from git
  "https://github.com/AeneasVerif/aeneas.git" @ "0a8562fa5bf989a4ecfd7d89af51f6b70509142b" / "backends/lean"

package «risky» where

@[default_target] lean_lib «Risky» {}

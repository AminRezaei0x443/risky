import Risky.Regions.Funs

/-!
# Specification of the guest memory map

Definitions used to state what `crates/risky-memory/src/regions.rs` does.
Addresses are natural numbers; a region `r` covers `[r.start, r.end)`.
-/

open Aeneas Aeneas.Std Result

namespace risky_memory.regions

deriving instance Inhabited for Region

/-- `a` lies in `r`. -/
def Region.contains (r : Region) (a : Nat) : Prop := r.start.val ≤ a ∧ a < r.end.val

instance (r : Region) (a : Nat) : Decidable (r.contains a) := by
  unfold Region.contains; infer_instance

/-- Some region of `rs` contains `a`. -/
def mapped (rs : List Region) (a : Nat) : Prop := ∃ r ∈ rs, r.contains a

/-- The table is well formed for the window `[base, limit)`: regions lie in the
window, are sorted by start, and non-empty regions do not overlap. -/
def wf (rs : List Region) (base limit : Nat) : Prop :=
  base ≤ limit ∧
  (∀ r ∈ rs, base ≤ r.start.val ∧ r.start.val ≤ r.end.val ∧ r.end.val ≤ limit) ∧
  rs.Pairwise (fun r s => r.start.val ≤ s.start.val ∧
    (r.start.val < r.end.val → s.start.val < s.end.val → r.end.val ≤ s.start.val))

/-- The permission of the region containing `a`, if any. -/
def pa (rs : List Region) (a : Nat) : Option Nat :=
  (rs.find? (fun r => decide (r.contains a))).map (·.perm.val)

/-- `want`'s bits are all set in `have`. -/
def grants (hv want : U8) : Prop := hv.val &&& want.val = want.val

/-- One region contains all of `[addr, addr + len)` and grants `want`. -/
def accessible (rs : List Region) (addr len : Nat) (want : U8) : Prop :=
  ∃ r ∈ rs, r.start.val ≤ addr ∧ addr + len ≤ r.end.val ∧ grants r.perm want

/-! ## Basic facts -/

@[simp] theorem U64_MAX_val : core.num.U64.MAX.val = U64.max := by
  simp [core.num.U64.MAX, U64.rMax, U64.max, U64.numBits]

/-- Extend "every index below `j`" by one. -/
theorem forall_lt_succ {P : Nat → Prop} {j : Nat} (hk : ∀ k (_ : k < j), P k) (hj : P j) :
    ∀ k (_ : k < j + 1), P k := by
  intro k hk1
  rcases Nat.lt_succ_iff_lt_or_eq.mp hk1 with h | rfl
  · exact hk k h
  · exact hj

theorem getElem!_of_lt {rs : List Region} {i : Nat} (h : i < rs.length) : rs[i]! = rs[i] := by
  simp [List.getElem!_eq_getElem?_getD, List.getElem?_eq_getElem h]

/-- In a well-formed table at most one region contains an address. -/
theorem wf_unique {rs : List Region} {base limit a : Nat} (h : wf rs base limit)
    {r s : Region} (hr : r ∈ rs) (hs : s ∈ rs) (ha : r.contains a) (hb : s.contains a) :
    r = s := by
  obtain ⟨-, -, hp⟩ := h
  clear base limit
  induction rs with
  | nil => simp at hr
  | cons x xs ih =>
    simp only [List.pairwise_cons] at hp
    simp only [List.mem_cons] at hr hs
    unfold Region.contains at ha hb
    rcases hr with rfl | hr <;> rcases hs with rfl | hs
    · rfl
    · have := (hp.1 s hs).2 (by omega) (by omega); omega
    · have := (hp.1 r hr).2 (by omega) (by omega); omega
    · exact ih hr hs hp.2

theorem wf_sorted {rs : List Region} {base limit : Nat} (h : wf rs base limit)
    {i j : Nat} (hij : i < j) (hj : j < rs.length) :
    rs[i]!.start.val ≤ rs[j]!.start.val := by
  have hi : i < rs.length := by omega
  rw [getElem!_of_lt hi, getElem!_of_lt hj]
  exact (List.pairwise_iff_getElem.mp h.2.2 i j hi hj hij).1

theorem wf_disjoint {rs : List Region} {base limit : Nat} (h : wf rs base limit)
    {i j : Nat} (hij : i < j) (hj : j < rs.length)
    (hne1 : rs[i]!.start.val < rs[i]!.end.val) (hne2 : rs[j]!.start.val < rs[j]!.end.val) :
    rs[i]!.end.val ≤ rs[j]!.start.val := by
  have hi : i < rs.length := by omega
  rw [getElem!_of_lt hi, getElem!_of_lt hj] at *
  exact (List.pairwise_iff_getElem.mp h.2.2 i j hi hj hij).2 hne1 hne2

theorem wf_bounds {rs : List Region} {base limit : Nat} (h : wf rs base limit)
    {i : Nat} (hi : i < rs.length) :
    base ≤ rs[i]!.start.val ∧ rs[i]!.start.val ≤ rs[i]!.end.val ∧ rs[i]!.end.val ≤ limit := by
  rw [getElem!_of_lt hi]; exact h.2.1 _ (List.getElem_mem hi)

/-- `pa` is the permission of any region containing the address. -/
theorem pa_of_mem {rs : List Region} {base limit a : Nat} (h : wf rs base limit)
    {r : Region} (hr : r ∈ rs) (ha : r.contains a) : pa rs a = some r.perm.val := by
  unfold pa
  obtain ⟨s, hs⟩ : ∃ s, rs.find? (fun r => decide (r.contains a)) = some s := by
    cases hf : rs.find? (fun r => decide (r.contains a)) with
    | none => simp [List.find?_eq_none] at hf; exact absurd ha (hf r hr)
    | some s => exact ⟨s, rfl⟩
  have hsm := List.mem_of_find?_eq_some hs
  have hsa : s.contains a := by simpa using List.find?_some hs
  rw [hs, wf_unique h hsm hr hsa ha]
  rfl

theorem pa_of_not_mapped {rs : List Region} {a : Nat} (h : ¬ mapped rs a) : pa rs a = none := by
  unfold pa mapped at *
  simp only [Option.map_eq_none_iff, List.find?_eq_none, decide_eq_true_eq]
  intro r hr ha; exact h ⟨r, hr, ha⟩

end risky_memory.regions

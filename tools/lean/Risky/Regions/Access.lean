import Risky.Regions.Spec

/-!
# Lookup and access checks

`find`, `check_access`, and `is_executable`.
-/

open Aeneas Aeneas.Std Result

namespace risky_memory.regions

theorem not_contains_succ {rs : List Region} {a j : Nat}
    (hk : ∀ k (_ : k < j), ¬ rs[k]!.contains a) (hj : ¬ rs[j]!.contains a) :
    ∀ k (_ : k < j + 1), ¬ rs[k]!.contains a := by
  intro k hk1
  rcases Nat.lt_succ_iff_lt_or_eq.mp hk1 with h | rfl
  · exact hk k h
  · exact hj

/-- The scan in `find`, from index `i`, where no earlier region contains
`addr`. -/
theorem find_loop0_spec (rs : alloc.vec.Vec Region) (addr : U64) (i : Usize)
    (hi : i.val ≤ rs.length) (hprev : ∀ j (_ : j < i.val), ¬ rs.val[j]!.contains addr.val) :
    find_loop0 rs addr i ⦃ res =>
      match res with
      | some (k, r) => k.val < rs.length ∧ rs.val[k.val]! = r ∧ r.contains addr.val
      | none => ¬ mapped rs.val addr.val ⦄ := by
  unfold find_loop0
  apply loop.spec_decr_nat (fun i => rs.length - i.val)
    (fun j => j.val ≤ rs.length ∧ ∀ k (_ : k < j.val), ¬ rs.val[k]!.contains addr.val)
  · intro j ⟨hj, hk⟩
    unfold find_loop0.body
    dsimp only
    split
    · step as ⟨ r, hr ⟩
      have hjl : j.val < rs.length := by scalar_tac
      have hrj : rs.val[j.val]! = r := by simp_all
      split
      · split
        · simp only [WP.spec_ok, Region.contains]
          exact ⟨hjl, hrj, by scalar_tac, by scalar_tac⟩
        · step as ⟨ j1, hj1 ⟩
          have hn : ¬ rs.val[j.val]!.contains addr.val := by
            rw [hrj]; simp only [Region.contains]; scalar_tac
          have := not_contains_succ hk hn
          simp only [hj1]
          exact ⟨by scalar_tac, this, by scalar_tac⟩
      · step as ⟨ j1, hj1 ⟩
        have hn : ¬ rs.val[j.val]!.contains addr.val := by
          rw [hrj]; simp only [Region.contains]; scalar_tac
        have := not_contains_succ hk hn
        simp only [hj1]
        exact ⟨by scalar_tac, this, by scalar_tac⟩
    · simp only [WP.spec_ok, mapped, not_exists, not_and]
      intro r hr hc
      obtain ⟨k, hk', rfl⟩ := List.getElem_of_mem hr
      have := hk k (by scalar_tac)
      simp_all
  · exact ⟨hi, hprev⟩

-- Aeneas emits one copy of the loop per path into it; they are the same.
theorem find_loop1_eq : find_loop1 = find_loop0 := by
  funext rs addr i; rfl
theorem find_loop2_eq : find_loop2 = find_loop0 := by
  funext rs addr i; rfl

/-- `find` returns the region containing `addr`, or `none` if no region does. -/
@[step]
theorem find_spec (rs : alloc.vec.Vec Region) (addr : U64) (hint : Usize) :
    find rs addr hint ⦃ res =>
      match res with
      | some (k, r) => k.val < rs.length ∧ rs.val[k.val]! = r ∧ r.contains addr.val
      | none => ¬ mapped rs.val addr.val ⦄ := by
  have h0 := find_loop0_spec rs addr 0#usize (by simp) (by simp)
  unfold find
  rw [find_loop1_eq, find_loop2_eq]
  dsimp only
  split
  · step as ⟨ r, hr ⟩
    split
    · split
      · simp only [WP.spec_ok, Region.contains]
        have hl : hint.val < rs.val.length := by scalar_tac
        exact ⟨by scalar_tac, by rw [getElem!_of_lt hl]; simp_all, by scalar_tac, by scalar_tac⟩
      · exact h0
    · exact h0
  · exact h0

/-- `check_access` (every guest load, store, and fetch) succeeds exactly when
one region contains the whole access and grants `want`; the offset keeps the
access inside the window. -/
@[step]
theorem check_access_spec (rs : alloc.vec.Vec Region) (base limit : U64) (addr len : U64)
    (want : U8) (hint : Usize) (hwf : wf rs.val base.val limit.val)
    (hwin : limit.val - base.val ≤ Usize.max) (hlen : 1 ≤ len.val) :
    check_access rs base addr len want hint ⦃ res =>
      match res with
      | .Ok (off, idx) =>
          accessible rs.val addr.val len.val want ∧ off.val = addr.val - base.val ∧
          off.val + len.val ≤ limit.val - base.val ∧ idx.val < rs.length ∧
          rs.val[idx.val]!.contains addr.val
      | .Err .Overflow => addr.val + len.val > U64.max
      | .Err (.Denied hv) =>
          addr.val + len.val ≤ U64.max ∧ ¬ accessible rs.val addr.val len.val want ∧
          hv.val = (pa rs.val addr.val).getD 0 ⦄ := by
  have hmax := U64_MAX_val
  unfold check_access
  step as ⟨ m, hm ⟩
  split
  · simp only [WP.spec_ok]; scalar_tac
  · step as ⟨ e, he ⟩
    step as ⟨ o, ho ⟩
    rcases o with _ | ⟨k, r⟩
    · -- unmapped
      simp only [WP.spec_ok]
      refine ⟨by scalar_tac, ?_, by simp [pa_of_not_mapped ho]⟩
      rintro ⟨r, hr, h1, h2, -⟩
      exact ho ⟨r, hr, by simp only [Region.contains]; scalar_tac⟩
    · obtain ⟨hk, hkr, hc⟩ := ho
      have hmem : r ∈ rs.val := by rw [← hkr, getElem!_of_lt hk]; simp
      have hpa := pa_of_mem hwf hmem hc
      -- the region containing `addr` is unique
      have huniq : ∀ s ∈ rs.val, s.start.val ≤ addr.val → addr.val + len.val ≤ s.end.val → s = r := by
        intro s hs h1 h2
        exact wf_unique hwf hs hmem (by simp only [Region.contains]; scalar_tac) hc
      show WP.spec (ite (e > r.end) _ _) _
      split
      · simp only [WP.spec_ok]
        refine ⟨by scalar_tac, ?_, by simp [hpa]⟩
        rintro ⟨s, hs, h1, h2, -⟩
        have := huniq s hs h1 h2; subst this; scalar_tac
      · step as ⟨ b, hb ⟩
        split
        · simp only [WP.spec_ok]
          refine ⟨by scalar_tac, ?_, by simp [hpa]⟩
          rintro ⟨s, hs, h1, h2, hg⟩
          have := huniq s hs h1 h2; subst this
          unfold grants at hg
          simp_all
        · have hbase : base.val ≤ addr.val := by
            have := hwf.2.1 r hmem; simp only [Region.contains] at hc; omega
          have hend : addr.val + len.val ≤ limit.val := by
            have := hwf.2.1 r hmem; scalar_tac
          step as ⟨ d, hd ⟩
          step as ⟨ c, hc' ⟩
          have hd2 : d.val + len.val ≤ limit.val - base.val := by omega
          have hcv : c.val = d.val := by
            rw [hc']; apply UScalar.cast_val_mod_pow_of_inBounds_eq
            have hm := Usize.max_def
            have hb : UScalarTy.Usize.numBits = Usize.numBits := Usize.numBits_def.symm
            rw [hb]; omega
          try simp only [WP.spec_ok]
          refine ⟨⟨r, hmem, by simp only [Region.contains] at hc; omega, by scalar_tac, ?_⟩,
            by scalar_tac, by scalar_tac, hk, by rw [hkr]; exact hc⟩
          simp only [grants]; simp_all

/-- The scan in `is_executable`. -/
theorem is_executable_loop_spec (rs : alloc.vec.Vec Region) (addr «end» : U64) (i : Usize)
    (hi : i.val ≤ rs.length)
    (hprev : ∀ k (_ : k < i.val), ¬ (rs.val[k]!.start.val ≤ addr.val ∧ «end».val ≤ rs.val[k]!.end.val ∧
      grants rs.val[k]!.perm 4#u8)) :
    is_executable_loop rs addr «end» i ⦃ res =>
      res = true ↔ ∃ r ∈ rs.val, r.start.val ≤ addr.val ∧ «end».val ≤ r.end.val ∧ grants r.perm 4#u8 ⦄ := by
  unfold is_executable_loop
  apply loop.spec_decr_nat (fun i => rs.length - i.val)
    (fun j => j.val ≤ rs.length ∧ ∀ k (_ : k < j.val), ¬ (rs.val[k]!.start.val ≤ addr.val ∧
      «end».val ≤ rs.val[k]!.end.val ∧ grants rs.val[k]!.perm 4#u8))
  · intro j ⟨hj, hk⟩
    unfold is_executable_loop.body
    dsimp only
    split
    · step as ⟨ r, hr ⟩
      have hjl : j.val < rs.length := by scalar_tac
      have hrj : rs.val[j.val]! = r := by rw [getElem!_of_lt hjl]; simp_all
      have hmem : r ∈ rs.val := by rw [← hrj, getElem!_of_lt hjl]; simp
      -- the next index, when region `j` does not qualify
      have next : ¬ (r.start.val ≤ addr.val ∧ «end».val ≤ r.end.val ∧ grants r.perm 4#u8) →
          ∀ j1 : Usize, j1.val = j.val + 1 →
          j1.val ≤ rs.length ∧ (∀ k (_ : k < j1.val), ¬ (rs.val[k]!.start.val ≤ addr.val ∧
            «end».val ≤ rs.val[k]!.end.val ∧ grants rs.val[k]!.perm 4#u8)) ∧
          rs.length - j1.val < rs.length - j.val := by
        intro hn j1 hj1
        refine ⟨by scalar_tac, ?_, by scalar_tac⟩
        rw [hj1]; exact forall_lt_succ hk (by rw [hrj]; exact hn)
      split
      · split
        · step as ⟨ b, hb ⟩
          split
          · simp only [WP.spec_ok, true_iff]
            exact ⟨r, hmem, by scalar_tac, by scalar_tac, by unfold grants; simp_all⟩
          · step as ⟨ j1, hj1 ⟩
            exact next (by unfold grants; simp_all) j1 hj1
        · step as ⟨ j1, hj1 ⟩
          exact next (by scalar_tac) j1 hj1
      · step as ⟨ j1, hj1 ⟩
        exact next (by scalar_tac) j1 hj1
    · simp only [WP.spec_ok, Bool.false_eq_true, false_iff, not_exists, not_and]
      intro r hr h1 h2 h3
      obtain ⟨k, hk', rfl⟩ := List.getElem_of_mem hr
      exact hk k (by scalar_tac) (by rw [getElem!_of_lt hk']; exact ⟨h1, h2, h3⟩)
  · exact ⟨hi, hprev⟩

/-- `is_executable` holds exactly when one region contains the whole range and
grants execute. -/
@[step]
theorem is_executable_spec (rs : alloc.vec.Vec Region) (addr len : U64) :
    is_executable rs addr len ⦃ res =>
      res = true ↔ addr.val + len.val ≤ U64.max ∧ accessible rs.val addr.val len.val 4#u8 ⦄ := by
  have hmax := U64_MAX_val
  unfold is_executable
  step as ⟨ m, hm ⟩
  split
  · simp only [WP.spec_ok, Bool.false_eq_true, false_iff, not_and]
    intro h; scalar_tac
  · step as ⟨ e, he ⟩
    have := is_executable_loop_spec rs addr e 0#usize (by simp) (by simp)
    apply WP.spec_mono this
    intro res hres
    rw [hres]; unfold accessible
    constructor
    · rintro ⟨r, hr, h1, h2, h3⟩; exact ⟨by scalar_tac, r, hr, h1, by scalar_tac, h3⟩
    · rintro ⟨-, r, hr, h1, h2, h3⟩; exact ⟨r, hr, h1, by scalar_tac, h3⟩

end risky_memory.regions

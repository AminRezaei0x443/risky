import Risky.Regions.Access

/-!
# Coverage, mapping, and permission changes

`check_covered`, `map_region`, `push_merge`, and `protect_range_regions`.
-/

open Aeneas Aeneas.Std Result

namespace risky_memory.regions

/-- The scan in `check_covered`: `[addr, cur)` is covered, and every earlier
non-empty region ends at or before `cur`. -/
theorem check_covered_loop_spec (rs : alloc.vec.Vec Region) (base limit : Nat)
    (hwf : wf rs.val base limit) (addr «end» cur : U64) (i : Usize)
    (hi : i.val ≤ rs.length) (hc : addr.val ≤ cur.val ∧ cur.val < «end».val)
    (hcov : ∀ a, addr.val ≤ a → a < cur.val → mapped rs.val a)
    (hprev : ∀ k (_ : k < i.val), rs.val[k]!.start = rs.val[k]!.end ∨ rs.val[k]!.end.val ≤ cur.val) :
    check_covered_loop rs «end» cur i ⦃ res =>
      match res with
      | .Ok () => ∀ a, addr.val ≤ a → a < «end».val → mapped rs.val a
      | .Err c => addr.val ≤ c.val ∧ c.val < «end».val ∧ ¬ mapped rs.val c.val ∧
          ∀ a, addr.val ≤ a → a < c.val → mapped rs.val a ⦄ := by
  unfold check_covered_loop
  apply loop.spec_decr_nat (fun p => rs.length - p.2.val)
    (fun p => p.2.val ≤ rs.length ∧ addr.val ≤ p.1.val ∧ p.1.val < «end».val ∧
      (∀ a, addr.val ≤ a → a < p.1.val → mapped rs.val a) ∧
      ∀ k (_ : k < p.2.val), rs.val[k]!.start = rs.val[k]!.end ∨ rs.val[k]!.end.val ≤ p.1.val)
  · rintro ⟨c, j⟩ ⟨hj, hac, hce, hcv, hk⟩
    unfold check_covered_loop.body
    dsimp only
    -- `cur` is not in any region at or after `j` that starts above it, nor
    -- in an earlier one.
    have hnot : ∀ j0 : Nat, j0 ≤ rs.length → (∀ k (_ : k < j0), rs.val[k]!.start = rs.val[k]!.end ∨
        rs.val[k]!.end.val ≤ c.val) → (∀ k, j0 ≤ k → k < rs.length → c.val < rs.val[k]!.start.val) →
        ¬ mapped rs.val c.val := by
      intro j0 _ hlo hhi ⟨r, hr, h1, h2⟩
      obtain ⟨k, hk', rfl⟩ := List.getElem_of_mem hr
      rw [← getElem!_of_lt hk'] at h1 h2
      by_cases hkj : k < j0
      · rcases hlo k hkj with h | h
        · rw [h] at h1; omega
        · omega
      · have := hhi k (by omega) hk'; omega
    split
    · step as ⟨ r, hr ⟩
      have hjl : j.val < rs.length := by scalar_tac
      have hrj : rs.val[j.val]! = r := by rw [getElem!_of_lt hjl]; simp_all
      have hmem : r ∈ rs.val := by rw [← hrj, getElem!_of_lt hjl]; simp
      split
      · -- the region ends before `cur`: skip it
        step as ⟨ j1, hj1 ⟩
        refine ⟨by scalar_tac, hac, hce, hcv, ?_, by scalar_tac⟩
        rw [hj1]; exact forall_lt_succ hk (by rw [hrj]; right; scalar_tac)
      · split
        · -- an empty region: skip it
          step as ⟨ j1, hj1 ⟩
          refine ⟨by scalar_tac, hac, hce, hcv, ?_, by scalar_tac⟩
          rw [hj1]; exact forall_lt_succ hk (by rw [hrj]; left; assumption)
        · split
          · -- a gap at `cur`
            simp only [WP.spec_ok]
            refine ⟨hac, hce, hnot j.val (by omega) hk ?_, hcv⟩
            intro k hjk hk'
            rcases Nat.lt_or_eq_of_le hjk with h | h
            · have := wf_sorted hwf h hk'; rw [hrj] at this; scalar_tac
            · subst h; rw [hrj]; scalar_tac
          · -- extend `cur` to the region's end
            have hext : ∀ a, addr.val ≤ a → a < r.end.val → mapped rs.val a := by
              intro a h1 h2
              by_cases ha : a < c.val
              · exact hcv a h1 ha
              · exact ⟨r, hmem, by scalar_tac, h2⟩
            split
            · simp only [WP.spec_ok]
              intro a h1 h2; exact hext a h1 (by scalar_tac)
            · step as ⟨ j1, hj1 ⟩
              refine ⟨by scalar_tac, by scalar_tac, by scalar_tac, hext, ?_, by scalar_tac⟩
              rw [hj1]
              apply forall_lt_succ
              · intro k hk1
                rcases hk k hk1 with h | h
                · left; exact h
                · right; scalar_tac
              · rw [hrj]; right; scalar_tac
    · simp only [WP.spec_ok]
      refine ⟨hac, hce, hnot j.val hj hk ?_, hcv⟩
      intro k h1 h2; scalar_tac
  · exact ⟨hi, hc.1, hc.2, hcov, hprev⟩

/-- `check_covered`: `Ok` exactly when every byte of `[addr, end)` is mapped,
otherwise an unmapped byte of the range with everything before it mapped. -/
@[step]
theorem check_covered_spec (rs : alloc.vec.Vec Region) (base limit : Nat)
    (hwf : wf rs.val base limit) (addr «end» : U64) (h : addr.val < «end».val) :
    check_covered rs addr «end» ⦃ res =>
      match res with
      | .Ok () => ∀ a, addr.val ≤ a → a < «end».val → mapped rs.val a
      | .Err c => addr.val ≤ c.val ∧ c.val < «end».val ∧ ¬ mapped rs.val c.val ∧
          ∀ a, addr.val ≤ a → a < c.val → mapped rs.val a ⦄ := by
  unfold check_covered
  exact check_covered_loop_spec rs base limit hwf addr «end» addr 0#usize (by simp)
    ⟨le_refl _, h⟩ (fun a h1 h2 => absurd h2 (by omega)) (by simp)

/-! ## `map` -/

theorem insertIdx_eq_take_drop {α : Type} (l : List α) (x : α) :
    ∀ i, i ≤ l.length → l.insertIdx i x = l.take i ++ x :: l.drop i := by
  induction l with
  | nil => intro i h; simp at h; subst h; simp
  | cons y ys ih =>
    intro i h
    cases i with
    | zero => simp
    | succ i => simp [List.insertIdx_succ_cons, ih i (by simp at h; omega)]

/-- Inserting `x` at `pos`, where every region before `pos` starts at or below
`x.start`, every region from `pos` on starts above it, and no region
overlaps `x`, keeps the table well formed and changes the permission of
exactly the addresses in `x`. -/
theorem wf_insert {rs : List Region} {base limit : Nat} (hwf : wf rs base limit)
    (x : Region) (pos : Nat) (hpos : pos ≤ rs.length)
    (hx : base ≤ x.start.val ∧ x.start.val ≤ x.end.val ∧ x.end.val ≤ limit)
    (hlo : ∀ k (_ : k < pos), rs[k]!.start.val ≤ x.start.val)
    (hhi : ∀ k (_ : pos ≤ k) (_ : k < rs.length), x.start.val < rs[k]!.start.val)
    (hno : ∀ k (_ : k < rs.length), rs[k]!.end.val ≤ x.start.val ∨ x.end.val ≤ rs[k]!.start.val) :
    wf (rs.take pos ++ x :: rs.drop pos) base limit ∧
    ∀ a, pa (rs.take pos ++ x :: rs.drop pos) a =
      if x.start.val ≤ a ∧ a < x.end.val then some x.perm.val else pa rs a := by
  -- membership in the pieces, by index
  have htake : ∀ r ∈ rs.take pos, ∃ k, k < pos ∧ k < rs.length ∧ rs[k]! = r := by
    intro r hr
    obtain ⟨k, hk, rfl⟩ := List.getElem_of_mem hr
    simp only [List.length_take] at hk
    exact ⟨k, by omega, by omega, by rw [getElem!_of_lt (by omega)]; simp⟩
  have hdrop : ∀ r ∈ rs.drop pos, ∃ k, pos ≤ k ∧ k < rs.length ∧ rs[k]! = r := by
    intro r hr
    obtain ⟨k, hk, rfl⟩ := List.getElem_of_mem hr
    simp only [List.length_drop] at hk
    exact ⟨pos + k, by omega, by omega, by rw [getElem!_of_lt (by omega)]; simp⟩
  have hsplit : rs = rs.take pos ++ rs.drop pos := (List.take_append_drop pos rs).symm
  have hp := hwf.2.2
  rw [hsplit, List.pairwise_append] at hp
  have hwf' : wf (rs.take pos ++ x :: rs.drop pos) base limit := by
    refine ⟨hwf.1, ?_, ?_⟩
    · intro r hr
      simp only [List.mem_append, List.mem_cons] at hr
      rcases hr with hr | rfl | hr
      · exact hwf.2.1 r (List.mem_of_mem_take hr)
      · exact hx
      · exact hwf.2.1 r (List.mem_of_mem_drop hr)
    · rw [List.pairwise_append, List.pairwise_cons]
      refine ⟨hp.1, ⟨?_, hp.2.1⟩, ?_⟩
      · intro b hb
        obtain ⟨k, hk1, hk2, rfl⟩ := hdrop b hb
        have h1 := hhi k hk1 hk2
        refine ⟨by omega, fun _ hne => ?_⟩
        rcases hno k hk2 with h | h
        · have := (wf_bounds hwf hk2).2.1; omega
        · exact h
      · intro a ha b hb
        simp only [List.mem_cons] at hb
        obtain ⟨k, hk1, hk2, rfl⟩ := htake a ha
        rcases hb with rfl | hb
        · refine ⟨hlo k hk1, fun hne1 hne2 => ?_⟩
          rcases hno k hk2 with h | h
          · exact h
          · have := hlo k hk1; omega
        · exact hp.2.2 _ ha _ hb
  refine ⟨hwf', fun a => ?_⟩
  have hxmem : x ∈ rs.take pos ++ x :: rs.drop pos := by simp
  split
  · exact pa_of_mem hwf' hxmem (by simpa [Region.contains] using ‹_›)
  · rename_i hna
    have hmem : ∀ r, r ∈ rs → r ∈ rs.take pos ++ x :: rs.drop pos := by
      intro r hr; rw [hsplit] at hr
      simp only [List.mem_append, List.mem_cons] at hr ⊢; tauto
    by_cases hm : mapped rs a
    · obtain ⟨r, hr, hc⟩ := hm
      rw [pa_of_mem hwf' (hmem r hr) hc, pa_of_mem hwf hr hc]
    · rw [pa_of_not_mapped hm, pa_of_not_mapped]
      rintro ⟨r, hr, hc⟩
      simp only [List.mem_append, List.mem_cons] at hr
      rcases hr with hr | rfl | hr
      · exact hm ⟨r, List.mem_of_mem_take hr, hc⟩
      · exact hna hc
      · exact hm ⟨r, List.mem_of_mem_drop hr, hc⟩

/-- What `map` guarantees: on success the table stays well formed and exactly
the bytes of `[addr, addr + len)` get `perm`; on failure it is unchanged. -/
def map_post (rs : List Region) (base limit : Nat) (addr len : Nat) (perm : U8)
    (res : core.result.Result Unit MapError × alloc.vec.Vec Region) : Prop :=
  match res.1 with
  | .Ok () => base ≤ addr ∧ addr + len ≤ limit ∧ wf res.2.val base limit ∧
      ∀ a, pa res.2.val a = if addr ≤ a ∧ a < addr + len then some perm.val else pa rs a
  | .Err _ => res.2.val = rs

theorem map_region_loop_spec (rs : alloc.vec.Vec Region) (base limit : U64)
    (hwf : wf rs.val base.val limit.val) (hsize : rs.length < Usize.max)
    (addr «end» : U64) (perm : U8) (hrange : base.val ≤ addr.val ∧ addr.val ≤ «end».val ∧ «end».val ≤ limit.val)
    (i pos : Usize) (hi : pos.val ≤ i.val ∧ i.val ≤ rs.length)
    (hno : ∀ k (_ : k < i.val), rs.val[k]!.end.val ≤ addr.val ∨ «end».val ≤ rs.val[k]!.start.val)
    (hlo : ∀ k (_ : k < pos.val), rs.val[k]!.start.val ≤ addr.val)
    (hhi : ∀ k (_ : pos.val ≤ k) (_ : k < i.val), addr.val < rs.val[k]!.start.val) :
    map_region_loop rs addr perm «end» i pos ⦃ res =>
      map_post rs.val base.val limit.val addr.val («end».val - addr.val) perm res ⦄ := by
  unfold map_region_loop
  apply loop.spec_decr_nat (fun p => rs.length - p.1.val)
    (fun p => p.2.val ≤ p.1.val ∧ p.1.val ≤ rs.length ∧
      (∀ k (_ : k < p.1.val), rs.val[k]!.end.val ≤ addr.val ∨ «end».val ≤ rs.val[k]!.start.val) ∧
      (∀ k (_ : k < p.2.val), rs.val[k]!.start.val ≤ addr.val) ∧
      (∀ k (_ : p.2.val ≤ k) (_ : k < p.1.val), addr.val < rs.val[k]!.start.val))
  · rintro ⟨j, q⟩ ⟨hqj, hj, hk, hl, hh⟩
    simp only at hqj hj hk hl hh
    unfold map_region_loop.body
    dsimp only
    split
    · step as ⟨ r, hr ⟩
      have hjl : j.val < rs.length := by scalar_tac
      have hrj : rs.val[j.val]! = r := by rw [getElem!_of_lt hjl]; simp_all
      -- the next state, when region `j` does not overlap
      have next : (r.end.val ≤ addr.val ∨ «end».val ≤ r.start.val) → ∀ (j1 q1 : Usize),
          j1.val = j.val + 1 → (q1.val = if r.start.val ≤ addr.val then j.val + 1 else q.val) →
          q1.val ≤ j1.val ∧ j1.val ≤ rs.length ∧
          (∀ k (_ : k < j1.val), rs.val[k]!.end.val ≤ addr.val ∨ «end».val ≤ rs.val[k]!.start.val) ∧
          (∀ k (_ : k < q1.val), rs.val[k]!.start.val ≤ addr.val) ∧
          (∀ k (_ : q1.val ≤ k) (_ : k < j1.val), addr.val < rs.val[k]!.start.val) ∧
          rs.length - j1.val < rs.length - j.val := by
        intro hn j1 q1 hj1 hq1
        refine ⟨by split at hq1 <;> scalar_tac, by scalar_tac, ?_, ?_, ?_, by scalar_tac⟩
        · rw [hj1]; exact forall_lt_succ hk (by rw [hrj]; exact hn)
        · intro k hk1
          split at hq1
          · rcases Nat.lt_succ_iff_lt_or_eq.mp (hq1 ▸ hk1) with h | rfl
            · by_cases hkq : k < q.val
              · exact hl k hkq
              · -- between the old `pos` and `j`: starts above `addr`, yet
                -- `j` starts at or below it, contradicting sortedness
                have := hh k (by omega) h
                have := wf_sorted hwf h hjl; rw [hrj] at this; scalar_tac
            · rw [hrj]; assumption
          · exact hl k (by omega)
        · intro k hk1 hk2
          split at hq1
          · scalar_tac
          · rcases Nat.lt_succ_iff_lt_or_eq.mp (hj1 ▸ hk2) with h | rfl
            · exact hh k (by omega) h
            · rw [hrj]; scalar_tac
      split
      · split
        · -- overlap: unchanged
          simp only [WP.spec_ok, map_post]
        · have hn : r.end.val ≤ addr.val ∨ «end».val ≤ r.start.val := by right; scalar_tac
          split
          · step as ⟨ q1, hq1 ⟩
            step as ⟨ j1, hj1 ⟩
            exact next hn j1 q1 hj1 (by rw [ite_eq_left (by scalar_tac)]; omega)
          · step as ⟨ j1, hj1 ⟩
            exact next hn j1 q (by omega) (by rw [ite_eq_right (by scalar_tac)])
      · have hn : r.end.val ≤ addr.val ∨ «end».val ≤ r.start.val := by left; scalar_tac
        split
        · step as ⟨ q1, hq1 ⟩
          step as ⟨ j1, hj1 ⟩
          exact next hn j1 q1 hj1 (by rw [ite_eq_left (by scalar_tac)]; omega)
        · step as ⟨ j1, hj1 ⟩
          exact next hn j1 q (by omega) (by rw [ite_eq_right (by scalar_tac)])
    · -- every region checked: insert at `pos`
      have hjeq : j.val = rs.length := by scalar_tac
      have hins := wf_insert hwf ⟨addr, «end», perm⟩ q.val (by scalar_tac) ⟨hrange.1, hrange.2.1, hrange.2.2⟩
        hl (fun k h1 h2 => hh k h1 (by scalar_tac)) (fun k h => hk k (by scalar_tac))
      have hfin : ∀ (rs1 : alloc.vec.Vec Region),
          rs1.val = rs.val.take q.val ++ ⟨addr, «end», perm⟩ :: rs.val.drop q.val →
          map_post rs.val base.val limit.val addr.val («end».val - addr.val) perm (.Ok (), rs1) := by
        intro rs1 h1
        simp only [map_post, h1]
        refine ⟨hrange.1, by omega, hins.1, fun a => ?_⟩
        rw [hins.2 a]; congr 1; simp only [eq_iff_iff]; omega
      split
      · step as ⟨ rs1, hrs1 ⟩
        apply hfin; rw [hrs1]
        have : q.val = rs.val.length := by scalar_tac
        rw [this]; simp
      · step as ⟨ rs1, hrs1 ⟩
        apply hfin; rw [hrs1]
        exact insertIdx_eq_take_drop _ _ _ (by scalar_tac)
  · exact ⟨hi.1, hi.2, hno, hlo, hhi⟩

/-- `map_region`: fails, leaving the table unchanged, when the range
overflows, leaves the window, or overlaps a region; otherwise gives exactly
the bytes of the range `perm` and keeps the table well formed. -/
@[step]
theorem map_region_spec (rs : alloc.vec.Vec Region) (base limit : U64)
    (hwf : wf rs.val base.val limit.val) (hsize : rs.length < Usize.max)
    (addr len : U64) (perm : U8) :
    map_region rs base limit addr len perm ⦃ res =>
      map_post rs.val base.val limit.val addr.val len.val perm res ⦄ := by
  have hmax := U64_MAX_val
  unfold map_region
  step as ⟨ m, hm ⟩
  split
  · simp [map_post]
  · step as ⟨ e, he ⟩
    split
    · simp [map_post]
    · split
      · simp [map_post]
      · have := map_region_loop_spec rs base limit hwf hsize addr e perm
          ⟨by scalar_tac, by scalar_tac, by scalar_tac⟩ 0#usize 0#usize (by simp) (by simp) (by simp) (by simp)
        apply WP.spec_mono this
        intro res h
        have : e.val - addr.val = len.val := by scalar_tac
        rwa [this] at h

/-! ## `push_merge` -/

/-- Every region of `out` is non-empty. -/
def nonempty_all (out : List Region) : Prop := ∀ s ∈ out, s.start.val < s.end.val

/-- Appending a non-empty region that starts at or after every region's end. -/
theorem wf_push {out : List Region} {base limit : Nat} (hwf : wf out base limit)
    (r : Region) (hr : base ≤ r.start.val ∧ r.start.val < r.end.val ∧ r.end.val ≤ limit)
    (hafter : ∀ s ∈ out, s.end.val ≤ r.start.val) :
    wf (out ++ [r]) base limit ∧
    ∀ a, pa (out ++ [r]) a = if r.contains a then some r.perm.val else pa out a := by
  have hwf' : wf (out ++ [r]) base limit := by
    refine ⟨hwf.1, ?_, ?_⟩
    · intro s hs
      simp only [List.mem_append, List.mem_singleton] at hs
      rcases hs with hs | rfl
      · exact hwf.2.1 s hs
      · exact ⟨hr.1, by omega, hr.2.2⟩
    · rw [List.pairwise_append]
      refine ⟨hwf.2.2, by simp, ?_⟩
      intro a ha b hb
      simp only [List.mem_singleton] at hb; subst hb
      have h1 := hafter a ha
      have h2 := (hwf.2.1 a ha).2.1
      exact ⟨by omega, fun _ _ => h1⟩
  refine ⟨hwf', fun a => ?_⟩
  split
  · exact pa_of_mem hwf' (by simp) ‹_›
  · rename_i hna
    by_cases hm : mapped out a
    · obtain ⟨s, hs, hc⟩ := hm
      rw [pa_of_mem hwf' (by simp [hs]) hc, pa_of_mem hwf hs hc]
    · rw [pa_of_not_mapped hm, pa_of_not_mapped]
      rintro ⟨s, hs, hc⟩
      simp only [List.mem_append, List.mem_singleton] at hs
      rcases hs with hs | rfl
      · exact hm ⟨s, hs, hc⟩
      · exact hna hc

/-- Extending the last region `last` to cover `r`, which starts where `last`
ends and has the same permission. -/
theorem wf_merge {init : List Region} {base limit : Nat} (last r : Region)
    (hwf : wf (init ++ [last]) base limit) (hne : nonempty_all (init ++ [last]))
    (hadj : last.end = r.start) (hperm : last.perm = r.perm)
    (hr : r.start.val ≤ r.end.val ∧ r.end.val ≤ limit) :
    wf (init ++ [⟨last.start, r.end, r.perm⟩]) base limit ∧
    ∀ a, pa (init ++ [⟨last.start, r.end, r.perm⟩]) a =
      if r.contains a then some r.perm.val else pa (init ++ [last]) a := by
  set m : Region := ⟨last.start, r.end, r.perm⟩ with hm
  have hlast := hwf.2.1 last (by simp)
  have hlne := hne last (by simp)
  have hp := hwf.2.2
  rw [List.pairwise_append] at hp
  have hwf' : wf (init ++ [m]) base limit := by
    refine ⟨hwf.1, ?_, ?_⟩
    · intro s hs
      simp only [List.mem_append, List.mem_singleton] at hs
      rcases hs with hs | rfl
      · exact hwf.2.1 s (by simp [hs])
      · simp only [hm]; rw [hadj] at hlast; exact ⟨hlast.1, by omega, hr.2⟩
    · rw [List.pairwise_append]
      refine ⟨hp.1, by simp, ?_⟩
      intro a ha b hb
      simp only [List.mem_singleton] at hb; subst hb
      have := hp.2.2 a ha last (by simp)
      exact ⟨this.1, fun h1 _ => this.2 h1 hlne⟩
  refine ⟨hwf', fun a => ?_⟩
  have hmem : m ∈ init ++ [m] := by simp
  by_cases hma : m.contains a
  · rw [pa_of_mem hwf' hmem hma]
    split
    · rfl
    · rename_i hra
      have hla : last.contains a := by
        simp only [Region.contains, hm] at hma hra ⊢; rw [hadj] at *; omega
      rw [pa_of_mem hwf (by simp) hla, hperm]
  · have hra : ¬ r.contains a := by
      simp only [Region.contains, hm] at hma ⊢; rw [hadj] at hlast; omega
    have hla : ¬ last.contains a := by
      simp only [Region.contains, hm] at hma ⊢; rw [hadj] at *; omega
    rw [ite_eq_right hra]
    by_cases hmi : mapped init a
    · obtain ⟨s, hs, hc⟩ := hmi
      rw [pa_of_mem hwf' (by simp [hs]) hc, pa_of_mem hwf (by simp [hs]) hc]
    · rw [pa_of_not_mapped, pa_of_not_mapped]
      · rintro ⟨s, hs, hc⟩
        simp only [List.mem_append, List.mem_singleton] at hs
        rcases hs with hs | rfl
        · exact hmi ⟨s, hs, hc⟩
        · exact hla hc
      · rintro ⟨s, hs, hc⟩
        simp only [List.mem_append, List.mem_singleton] at hs
        rcases hs with hs | rfl
        · exact hmi ⟨s, hs, hc⟩
        · exact hma hc

theorem set_last_eq {α : Type} (l : List α) (m : α) (h : 0 < l.length) :
    l.set (l.length - 1) m = l.dropLast ++ [m] := by
  induction l with
  | nil => simp at h
  | cons x xs ih =>
    cases xs with
    | nil => simp
    | cons y ys =>
      have := ih (by simp)
      simp only [List.length_cons, Nat.add_sub_cancel] at this ⊢
      simp [List.set_cons_succ, this]

theorem eq_dropLast_append {α : Type} [Inhabited α] (l : List α) (h : 0 < l.length) :
    l = l.dropLast ++ [l[l.length - 1]!] := by
  have hne : l ≠ [] := by intro h'; simp [h'] at h
  conv_lhs => rw [← List.dropLast_append_getLast hne]
  congr 2
  rw [List.getLast_eq_getElem, getElem!_pos l _ (by omega)]

/-- `push_merge` appends `r` (or extends the last region with it), keeping the
table well formed and giving exactly the addresses of `r` its permission. -/
@[step]
theorem push_merge_spec (out : alloc.vec.Vec Region) (base limit : Nat) (r : Region)
    (hwf : wf out.val base limit) (hne : nonempty_all out.val)
    (hr : base ≤ r.start.val ∧ r.start.val ≤ r.end.val ∧ r.end.val ≤ limit)
    (hafter : ∀ s ∈ out.val, s.end.val ≤ r.start.val) (hsize : out.length < Usize.max) :
    push_merge out r ⦃ out' =>
      wf out'.val base limit ∧ nonempty_all out'.val ∧ (∀ s ∈ out'.val, s.end.val ≤ r.end.val) ∧
      out'.length ≤ out.length + 1 ∧
      ∀ a, pa out'.val a = if r.contains a then some r.perm.val else pa out.val a ⦄ := by
  unfold push_merge
  split
  · simp only [WP.spec_ok]
    refine ⟨hwf, hne, fun s hs => by have := hafter s hs; omega, by omega, fun a => ?_⟩
    rw [ite_eq_right]; simp only [Region.contains]; rename_i h; rw [h]; omega
  · have hrne : r.start.val < r.end.val := by
      rename_i h; have : r.start.val ≠ r.end.val := fun e => h (UScalar.eq_of_val_eq e); omega
    -- appending `r`
    have hpush : ∀ out' : alloc.vec.Vec Region, out'.val = out.val ++ [r] →
        wf out'.val base limit ∧ nonempty_all out'.val ∧ (∀ s ∈ out'.val, s.end.val ≤ r.end.val) ∧
        out'.length ≤ out.length + 1 ∧
        ∀ a, pa out'.val a = if r.contains a then some r.perm.val else pa out.val a := by
      intro out' h
      have := wf_push hwf r ⟨hr.1, hrne, hr.2.2⟩ hafter
      rw [h]
      refine ⟨this.1, ?_, ?_, by simp [alloc.vec.Vec.length, h], this.2⟩
      · intro s hs; simp only [List.mem_append, List.mem_singleton] at hs
        rcases hs with hs | rfl
        · exact hne s hs
        · exact hrne
      · intro s hs; simp only [List.mem_append, List.mem_singleton] at hs
        rcases hs with hs | rfl
        · have := hafter s hs; omega
        · exact le_refl _
    dsimp only
    split
    · step as ⟨ i, hi ⟩
      step as ⟨ r1, hr1 ⟩
      split
      next hc1 =>
        step as ⟨ r2, hr2 ⟩
        split
        next hc2 =>
          step as ⟨ last, hlast ⟩
          step as ⟨ x, back, hx, hback ⟩
          have hn : 0 < out.val.length := by scalar_tac
          have hiv : i.val = out.val.length - 1 := by scalar_tac
          have hlast' : last = out.val[out.val.length - 1]! := by
            rw [hlast, ← hiv, getElem!_of_lt (by scalar_tac)]
          have hdecomp := eq_dropLast_append out.val hn
          rw [← hlast'] at hdecomp
          have he1 : last = r1 := by rw [hlast, hr1]
          have he2 : last = r2 := by rw [hlast, hr2]
          have hadj : last.end = r.start := by rw [he1]; exact hc1
          have hperm : last.perm = r.perm := by rw [he2]; exact hc2
          have hm := wf_merge last r (hdecomp ▸ hwf) (hdecomp ▸ hne) hadj hperm ⟨hr.2.1, hr.2.2⟩
          have hval : (back { r with start := last.start }).val =
              out.val.dropLast ++ [⟨last.start, r.end, r.perm⟩] := by
            rw [hback]; simp only [alloc.vec.Vec.set_val_eq]; rw [hiv, set_last_eq _ _ hn]
          rw [hval]
          refine ⟨hm.1, ?_, ?_, by simp only [alloc.vec.Vec.length, hval, List.length_append,
            List.length_dropLast, List.length_singleton]; omega, ?_⟩
          · intro s hs; simp only [List.mem_append, List.mem_singleton] at hs
            rcases hs with hs | rfl
            · exact hne s (List.mem_of_mem_dropLast hs)
            · have := hne last (by rw [hdecomp]; simp); rw [hadj] at this; simp only; omega
          · intro s hs; simp only [List.mem_append, List.mem_singleton] at hs
            rcases hs with hs | rfl
            · have := hafter s (List.mem_of_mem_dropLast hs); omega
            · exact le_refl _
          · intro a; rw [hm.2 a, ← hdecomp]
        · step as ⟨ out', h' ⟩; exact hpush out' h'
      · step as ⟨ out', h' ⟩; exact hpush out' h'
    · step as ⟨ out', h' ⟩; exact hpush out' h'

/-! ## `protect_range` -/

open Classical

/-- One of the first `i` regions contains `a`. -/
def mapped_prefix (rs : List Region) (i a : Nat) : Prop :=
  ∃ k, k < i ∧ k < rs.length ∧ rs[k]!.contains a

/-- The permission `protect_range` gives `a`. -/
def prot_perm (rs : List Region) (addr «end» : Nat) (perm : U8) (a : Nat) : Option Nat :=
  if addr ≤ a ∧ a < «end» ∧ pa rs a ≠ none then some perm.val else pa rs a

/-- The loop invariant of `protect_range` after the first `i` regions. -/
def prot_inv (rs : List Region) (base limit addr «end» : Nat) (perm : U8)
    (out : List Region) (i : Nat) : Prop :=
  wf out base limit ∧ nonempty_all out ∧ out.length ≤ 3 * i ∧
  (∀ s ∈ out, ∀ k, i ≤ k → k < rs.length → rs[k]!.start.val < rs[k]!.end.val →
    s.end.val ≤ rs[k]!.start.val) ∧
  ∀ a, pa out a = if mapped_prefix rs i a then prot_perm rs addr «end» perm a else none

theorem mapped_prefix_succ_of_not {rs : List Region} {i a : Nat} (h : ¬ rs[i]!.contains a) :
    mapped_prefix rs (i + 1) a ↔ mapped_prefix rs i a := by
  constructor
  · rintro ⟨k, hk1, hk2, hk3⟩
    rcases Nat.lt_succ_iff_lt_or_eq.mp hk1 with h' | rfl
    · exact ⟨k, h', hk2, hk3⟩
    · exact absurd hk3 h
  · rintro ⟨k, hk1, hk2, hk3⟩; exact ⟨k, by omega, hk2, hk3⟩

theorem mapped_prefix_succ_of {rs : List Region} {i a : Nat} (hi : i < rs.length)
    (h : rs[i]!.contains a) : mapped_prefix rs (i + 1) a :=
  ⟨i, by omega, hi, h⟩

/-- The value of `prot_perm` inside region `i`. -/
theorem prot_perm_in {rs : List Region} {base limit addr «end» : Nat} {perm : U8}
    (hwf : wf rs base limit) {i a : Nat} (hi : i < rs.length) (h : rs[i]!.contains a) :
    prot_perm rs addr «end» perm a =
      if addr ≤ a ∧ a < «end» then some perm.val else some rs[i]!.perm.val := by
  have hmem : rs[i]! ∈ rs := by rw [getElem!_of_lt hi]; simp
  have := pa_of_mem hwf hmem h
  unfold prot_perm; rw [this]; split <;> simp_all

/-- While region `i` (= `r`) is being split: the pieces pushed so far cover
`[r.start, f)`, and `out` holds at most `3 * i + c` regions. -/
def piece_inv (rs : List Region) (base limit addr «end» : Nat) (perm : U8)
    (i : Nat) (r : Region) (out : List Region) (f c : Nat) : Prop :=
  wf out base limit ∧ nonempty_all out ∧ out.length ≤ 3 * i + c ∧
  (∀ s ∈ out, s.end.val ≤ f) ∧
  ∀ a, pa out a = if mapped_prefix rs i a ∨ (r.start.val ≤ a ∧ a < f)
    then prot_perm rs addr «end» perm a else none

/-- Pushing the next piece `p = [f, f')` of region `r`, whose addresses all get
`p.perm` from `protect_range`, advances the frontier to `f'`. -/
theorem push_piece {rs : List Region} {base limit addr «end» : Nat} {perm : U8}
    (hwf : wf rs base limit) {i : Nat} (hi : i < rs.length) {r : Region} (hr : rs[i]! = r)
    {out : alloc.vec.Vec Region} {f c : Nat}
    (hinv : piece_inv rs base limit addr «end» perm i r out.val f c)
    (hsize : 3 * i + c < Usize.max) (p : Region)
    (hp : p.start.val = f ∧ f ≤ p.end.val ∧ p.end.val ≤ r.end.val ∧ r.start.val ≤ f)
    (hval : ∀ a, p.contains a → prot_perm rs addr «end» perm a = some p.perm.val) :
    push_merge out p ⦃ out' =>
      piece_inv rs base limit addr «end» perm i r out'.val p.end.val (c + 1) ⦄ := by
  obtain ⟨h1, h2, h3, h4, h5⟩ := hinv
  have hb := wf_bounds hwf hi
  rw [hr] at hb
  have := push_merge_spec out base limit p h1 h2 ⟨by omega, by omega, by omega⟩
    (fun s hs => by have := h4 s hs; omega) (by scalar_tac)
  apply WP.spec_mono this
  rintro out' ⟨g1, g2, g3, g4, g5⟩
  refine ⟨g1, g2, by scalar_tac, g3, fun a => ?_⟩
  rw [g5 a, h5 a]
  by_cases hpa : p.contains a
  · rw [ite_eq_left hpa, ite_eq_left (Or.inr ⟨by simp only [Region.contains] at hpa; omega,
      by simp only [Region.contains] at hpa; omega⟩), hval a hpa]
  · rw [ite_eq_right hpa]
    congr 1
    simp only [Region.contains] at hpa
    apply propext; constructor
    · rintro (h | ⟨h, h'⟩)
      · exact Or.inl h
      · exact Or.inr ⟨h, by omega⟩
    · rintro (h | ⟨h, h'⟩)
      · exact Or.inl h
      · exact Or.inr ⟨h, by omega⟩

theorem piece_inv_mono {rs : List Region} {base limit addr «end» : Nat} {perm : U8}
    {i : Nat} {r : Region} {out : List Region} {f c c' : Nat}
    (h : piece_inv rs base limit addr «end» perm i r out f c)
    (hc : c ≤ c') : piece_inv rs base limit addr «end» perm i r out f c' :=
  ⟨h.1, h.2.1, by have := h.2.2.1; omega, h.2.2.2⟩

/-- Starting region `i`: no pieces yet. -/
theorem piece_inv_start {rs : List Region} {base limit addr «end» : Nat} {perm : U8}
    {i : Nat} {r : Region} {out : List Region} (hi : i < rs.length) (hr : rs[i]! = r)
    (hne : r.start.val < r.end.val)
    (h : prot_inv rs base limit addr «end» perm out i) :
    piece_inv rs base limit addr «end» perm i r out r.start.val 0 := by
  obtain ⟨h1, h2, h3, h4, h5⟩ := h
  refine ⟨h1, h2, by omega, fun s hs => ?_, fun a => ?_⟩
  · have := h4 s hs i (le_refl _) hi (by rw [hr]; exact hne); rw [hr] at this; exact this
  · rw [h5 a]; congr 1; apply propext; constructor
    · intro h; exact Or.inl h
    · rintro (h | ⟨h, h'⟩); exact h; omega

/-- Finishing region `i`: the pieces cover it. -/
theorem piece_inv_finish {rs : List Region} {base limit addr «end» : Nat} {perm : U8}
    (hwf : wf rs base limit) {i : Nat} {r : Region} {out : List Region} (hi : i < rs.length)
    (hr : rs[i]! = r) (hne : r.start.val < r.end.val)
    (h : piece_inv rs base limit addr «end» perm i r out r.end.val 3) :
    prot_inv rs base limit addr «end» perm out (i + 1) := by
  obtain ⟨h1, h2, h3, h4, h5⟩ := h
  refine ⟨h1, h2, by omega, ?_, fun a => ?_⟩
  · intro s hs k hk1 hk2 hk3
    have := wf_disjoint hwf (show i < k by omega) hk2 (by rw [hr]; exact hne) hk3
    rw [hr] at this
    have := h4 s hs; omega
  · rw [h5 a]; congr 1; apply propext; constructor
    · rintro (⟨k, hk1, hk2, hk3⟩ | ⟨h, h'⟩)
      · exact ⟨k, by omega, hk2, hk3⟩
      · exact mapped_prefix_succ_of hi (by rw [hr]; exact ⟨h, h'⟩)
    · intro h
      by_cases hc : rs[i]!.contains a
      · rw [hr] at hc; exact Or.inr hc
      · exact Or.inl ((mapped_prefix_succ_of_not hc).mp h)

/-- The loop of `protect_range`: afterwards `out` is well formed and gives every
address the permission `protect_range` promises. -/
theorem protect_range_regions_loop_spec (rs : alloc.vec.Vec Region) (base limit : U64)
    (hwf : wf rs.val base.val limit.val) (hsize : 3 * rs.length < Usize.max)
    (addr «end» : U64) (haddr : addr.val ≤ «end».val) (perm : U8) (out : alloc.vec.Vec Region)
    (i : Usize) (hi : i.val ≤ rs.length)
    (hinv : prot_inv rs.val base.val limit.val addr.val «end».val perm out.val i.val) :
    protect_range_regions_loop rs addr perm «end» out i ⦃ out' =>
      wf out'.val base.val limit.val ∧
      ∀ a, pa out'.val a = prot_perm rs.val addr.val «end».val perm a ⦄ := by
  unfold protect_range_regions_loop
  apply loop.spec_decr_nat (fun p => rs.length - p.2.val)
    (fun p => p.2.val ≤ rs.length ∧
      prot_inv rs.val base.val limit.val addr.val «end».val perm p.1.val p.2.val)
  · rintro ⟨o, j⟩ ⟨hj, hinv⟩
    simp only at hj hinv
    unfold protect_range_regions_loop.body
    dsimp only
    split
    · step as ⟨ r, hr ⟩
      have hjl : j.val < rs.length := by scalar_tac
      have hjl' : j.val < rs.val.length := by scalar_tac
      have hrj : rs.val[j.val]! = r := by rw [getElem!_of_lt hjl']; simp_all
      have hb := wf_bounds hwf hjl'
      rw [hrj] at hb
      have hsz : ∀ c, c ≤ 2 → 3 * j.val + c < Usize.max := by intro c hc; scalar_tac
      split
      · -- an empty region
        step as ⟨ j1, hj1 ⟩
        obtain ⟨h1, h2, h3, h4, h5⟩ := hinv
        refine ⟨by scalar_tac, ⟨h1, h2, by scalar_tac, ?_, fun a => ?_⟩, by scalar_tac⟩
        · intro s hs k hk1 hk2 hk3; exact h4 s hs k (by scalar_tac) hk2 hk3
        · rw [h5 a, hj1]
          have : ¬ rs.val[j.val]!.contains a := by
            rw [hrj]; simp only [Region.contains]; rename_i h; rw [h]; omega
          rw [mapped_prefix_succ_of_not this]
      · rename_i hne0
        have hne : rs.val[j.val]!.start.val < rs.val[j.val]!.end.val := by
          rw [hrj]; have : r.start.val ≠ r.end.val := fun e => hne0 (UScalar.eq_of_val_eq e); omega
        rw [hrj] at hne
        have hstart := piece_inv_start hjl' hrj hne hinv
        -- the region's pieces, whatever the case, end in this state
        suffices hbody : (if r.end ≤ addr then push_merge o r else if r.start ≥ «end» then push_merge o r
            else if r.perm = perm then push_merge o r
            else do
              let out2 ← if r.start < addr then push_merge o { r with «end» := addr } else ok o
              let mid_start ← if r.start > addr then ok r.start else ok addr
              let mid_end ← if r.end < «end» then ok r.end else ok «end»
              let out3 ← push_merge out2 { start := mid_start, «end» := mid_end, perm }
              if r.end > «end» then push_merge out3 { r with start := «end» } else ok out3) ⦃ out1 =>
            piece_inv rs.val base.val limit.val addr.val «end».val perm j.val r out1.val r.end.val 3 ⦄ by
          apply WP.spec_bind hbody
          intro out1 hout1
          step as ⟨ j1, hj1 ⟩
          refine ⟨by scalar_tac, ?_, by scalar_tac⟩
          rw [hj1]; exact piece_inv_finish hwf hjl' hrj hne hout1
        -- an untouched region is pushed whole
        have hwhole : (∀ a, r.contains a → prot_perm rs.val addr.val «end».val perm a = some r.perm.val) →
            push_merge o r ⦃ out1 =>
              piece_inv rs.val base.val limit.val addr.val «end».val perm j.val r out1.val r.end.val 3 ⦄ := by
          intro hv
          have := push_piece hwf hjl' hrj hstart (hsz 0 (by omega)) r
            ⟨rfl, by omega, le_refl _, le_refl _⟩ hv
          apply WP.spec_mono this
          intro out1 h; exact piece_inv_mono h (by omega)
        have hval : ∀ a, r.contains a → prot_perm rs.val addr.val «end».val perm a =
            if addr.val ≤ a ∧ a < «end».val then some perm.val else some r.perm.val := by
          intro a ha; rw [← hrj] at ha ⊢; exact prot_perm_in hwf hjl' ha
        split
        · apply hwhole; intro a ha; rw [hval a ha, ite_eq_right]
          simp only [Region.contains] at ha; scalar_tac
        · split
          · apply hwhole; intro a ha; rw [hval a ha, ite_eq_right]
            simp only [Region.contains] at ha; scalar_tac
          · split
            · rename_i hp; apply hwhole; intro a ha; rw [hval a ha]; simp only [hp, ite_self]
            · -- split the region at `addr` and `end`
              rename_i hc1 hc2 hc3
              have hlow : (if r.start < addr then push_merge o { r with «end» := addr } else ok o) ⦃ out2 =>
                  piece_inv rs.val base.val limit.val addr.val «end».val perm j.val r out2.val
                    (max r.start.val addr.val) 1 ⦄ := by
                split
                · have := push_piece hwf hjl' hrj hstart (hsz 0 (by omega))
                    { r with «end» := addr } ⟨rfl, by simp only; scalar_tac, by simp only; scalar_tac, le_refl _⟩
                    (by intro a ha; simp only [Region.contains] at ha; rw [hval a ⟨ha.1, by scalar_tac⟩,
                      ite_eq_right]; scalar_tac)
                  apply WP.spec_mono this
                  intro out2 h; have : max r.start.val addr.val = addr.val := by scalar_tac
                  rw [this]; exact h
                · simp only [WP.spec_ok]
                  have : max r.start.val addr.val = r.start.val := by scalar_tac
                  rw [this]; exact piece_inv_mono hstart (by omega)
              apply WP.spec_bind hlow
              intro out2 hout2
              have hms : (if r.start > addr then ok r.start else ok addr : Result U64) =
                  ok (if r.start > addr then r.start else addr) := by split <;> rfl
              have hme : (if r.end < «end» then ok r.end else ok «end» : Result U64) =
                  ok (if r.end < «end» then r.end else «end») := by split <;> rfl
              simp only [hms, hme]
              set ms := (if r.start > addr then r.start else addr) with hms'
              set me := (if r.end < «end» then r.end else «end») with hme'
              have hmsv : ms.val = max r.start.val addr.val := by rw [hms']; split <;> scalar_tac
              have hmev : me.val = min r.end.val «end».val := by rw [hme']; split <;> scalar_tac
              rw [← hmsv] at hout2
              have hmid := push_piece hwf hjl' hrj hout2
                (hsz 1 (by omega)) { start := ms, «end» := me, perm }
                ⟨rfl, by simp only; scalar_tac, by simp only; scalar_tac, by scalar_tac⟩
                (by intro a ha; simp only [Region.contains] at ha
                    rw [hval a ⟨by scalar_tac, by scalar_tac⟩, ite_eq_left]; scalar_tac)
              step with hmid as ⟨ out3, hout3 ⟩
              split
              · have := push_piece hwf hjl' hrj hout3 (hsz 2 (by omega)) { r with start := «end» }
                  ⟨by simp only; scalar_tac, by simp only; scalar_tac, le_refl _, by scalar_tac⟩
                  (by intro a ha; simp only [Region.contains] at ha
                      rw [hval a ⟨by scalar_tac, ha.2⟩, ite_eq_right]; scalar_tac)
                exact this
              · simp only [WP.spec_ok]
                have : me.val = r.end.val := by scalar_tac
                rw [← this]; exact piece_inv_mono hout3 (by omega)
    · -- every region done
      simp only [WP.spec_ok]
      obtain ⟨h1, h2, h3, h4, h5⟩ := hinv
      refine ⟨h1, fun a => ?_⟩
      rw [h5 a]
      have hj' : j.val = rs.val.length := by scalar_tac
      by_cases hm : mapped rs.val a
      · rw [ite_eq_left]
        obtain ⟨r, hr, hc⟩ := hm
        obtain ⟨k, hk, rfl⟩ := List.getElem_of_mem hr
        exact ⟨k, by omega, hk, by rw [getElem!_of_lt hk]; exact hc⟩
      · rw [ite_eq_right]
        · unfold prot_perm; rw [pa_of_not_mapped hm]; simp
        · rintro ⟨k, -, hk, hc⟩; exact hm ⟨_, by rw [getElem!_of_lt hk]; simp, hc⟩
  · exact ⟨hi, hinv⟩

/-- What `protect_range` guarantees. On success: every byte of the range was
mapped, the table stays well formed, and exactly the bytes of the range get
`perm`. On failure the table is unchanged. -/
def protect_post (rs : List Region) (base limit addr len : Nat) (perm : U8)
    (res : core.result.Result Unit ProtectError × alloc.vec.Vec Region) : Prop :=
  match res.1 with
  | .Ok () => (∀ a, addr ≤ a → a < addr + len → mapped rs a) ∧ wf res.2.val base limit ∧
      ∀ a, pa res.2.val a = if addr ≤ a ∧ a < addr + len then some perm.val else pa rs a
  | .Err .Overflow => res.2.val = rs ∧ addr + len > U64.max
  | .Err (.Unmapped at') => res.2.val = rs ∧ addr ≤ at'.val ∧ at'.val < addr + len ∧ ¬ mapped rs at'.val
  | .Err .TooMany => res.2.val = rs

@[step]
theorem protect_range_regions_spec (rs : alloc.vec.Vec Region) (base limit : U64)
    (hwf : wf rs.val base.val limit.val) (hsize : 3 * rs.length < Usize.max)
    (addr len : U64) (perm : U8) :
    protect_range_regions rs addr len perm ⦃ res =>
      protect_post rs.val base.val limit.val addr.val len.val perm res ⦄ := by
  have hmax := U64_MAX_val
  unfold protect_range_regions
  split
  · simp only [WP.spec_ok, protect_post]
    rename_i h; have : len.val = 0 := by scalar_tac
    refine ⟨fun a h1 h2 => by omega, hwf, fun a => ?_⟩
    rw [ite_eq_right (by omega)]
  · step as ⟨ m, hm ⟩
    split
    · simp only [WP.spec_ok, protect_post]; scalar_tac
    · step as ⟨ e, he ⟩
      have hcov := check_covered_spec rs base.val limit.val hwf addr e (by scalar_tac)
      step with hcov as ⟨ c, hc ⟩
      rcases c with ⟨⟩ | at'
      · have hloop := protect_range_regions_loop_spec rs base limit hwf hsize addr e (by scalar_tac)
          perm (alloc.vec.Vec.new Region) 0#usize (by simp)
          ⟨by refine ⟨hwf.1, by simp, by simp⟩, by simp [nonempty_all], by simp,
            by simp, fun a => by simp [pa, mapped_prefix]⟩
        apply WP.spec_bind hloop
        intro out hout
        split
        · simp only [WP.spec_ok, protect_post]
        · simp only [WP.spec_ok, protect_post]
          refine ⟨fun a h1 h2 => hc a h1 (by scalar_tac), hout.1, fun a => ?_⟩
          rw [hout.2 a]; unfold prot_perm
          by_cases ha : addr.val ≤ a ∧ a < addr.val + len.val
          · obtain ⟨r, hr, hcr⟩ := hc a ha.1 (by scalar_tac)
            rw [ite_eq_left ha, ite_eq_left ⟨ha.1, by scalar_tac, by rw [pa_of_mem hwf hr hcr]; simp⟩]
          · rw [ite_eq_right ha, ite_eq_right]; intro h; exact ha ⟨h.1, by scalar_tac⟩
      · simp only [WP.spec_ok, protect_post]
        exact ⟨trivial, hc.1, by scalar_tac, hc.2.2.1⟩

end risky_memory.regions

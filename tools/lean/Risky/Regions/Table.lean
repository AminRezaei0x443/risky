import Risky.Regions.Map

/-!
# Native-engine spans, snapshot validation, and the table

`scan_window`, `valid_layout`, and the `RegionTable` methods.
-/

open Aeneas Aeneas.Std Result

namespace risky_memory.regions

/-! ## Native-engine spans -/

/-- Some region contains `a` and grants `want`. -/
def granted (rs : List Region) (a : Nat) (want : U8) : Prop :=
  ∃ r ∈ rs, r.contains a ∧ grants r.perm want

/-- `[s, e)` lies in the window and every byte of it is granted `want`. -/
def span_ok (rs : List Region) (base limit s e : Nat) (want : U8) : Prop :=
  base ≤ s ∧ s ≤ e ∧ e ≤ limit ∧ ∀ a, s ≤ a → a < e → granted rs a want

/-- The scan state only ever describes runs of granted bytes. -/
def scan_inv (rs : List Region) (base limit : Nat) (want : U8) (st : Scan) : Prop :=
  (st.has_cur = true → span_ok rs base limit st.cur_start.val st.cur_end.val want) ∧
  (st.has_best = true → span_ok rs base limit st.best_start.val (st.best_start.val + st.best_span.val) want)

/-- Close a goal `ok x ⦃ P ⦄` or `P x`, given the two parts of `P x`, whatever
shape `step` and `simp` left the conjunction in. -/
macro "finish2" a:term:max b:term:max : tactic =>
  `(tactic| first
    | exact (WP.spec_ok _).mpr ⟨⟨$a, $b⟩, rfl⟩
    | exact ⟨⟨$a, $b⟩, rfl⟩
    | exact ⟨$a, $b, rfl⟩
    | exact ⟨$a, $b⟩)

theorem scan_close_spec (rs : List Region) (base limit : Nat) (want : U8) (st : Scan)
    (h : scan_inv rs base limit want st) :
    scan_close st ⦃ st' => scan_inv rs base limit want st' ∧ st'.has_cur = st.has_cur ⦄ := by
  unfold scan_close
  obtain ⟨hc, hb⟩ := h
  have key : ∀ d : U64, st.has_cur = true → d.val = st.cur_end.val - st.cur_start.val →
      span_ok rs base limit st.cur_start.val (st.cur_start.val + d.val) want := by
    intro d hcur hd; have hs := hc hcur; rw [hd, Nat.add_sub_cancel' hs.2.1]; exact hs
  split
  · rename_i hcur
    have hle := (hc hcur).2.1
    split
    · step as ⟨ d, hd ⟩
      split
      · finish2 hc (fun _ => key d hcur hd)
      · finish2 hc hb
    · step as ⟨ d, hd ⟩
      finish2 hc (fun _ => key d hcur hd)
  · finish2 hc hb

theorem scan_step_spec (rs : List Region) (base limit : Nat) (want : U8) (st : Scan) (r : Region)
    (h : scan_inv rs base limit want st) (hr : r ∈ rs)
    (hb : base ≤ r.start.val ∧ r.start.val ≤ r.end.val ∧ r.end.val ≤ limit) :
    scan_step st r want ⦃ st' => scan_inv rs base limit want st' ⦄ := by
  unfold scan_step
  step as ⟨ g, hg ⟩
  -- every byte of `r` is granted when `r` grants `want`
  have hrun : g = want → span_ok rs base limit r.start.val r.end.val want := by
    intro hgw
    refine ⟨hb.1, hb.2.1, hb.2.2, fun a h1 h2 => ⟨r, hr, ⟨h1, h2⟩, ?_⟩⟩
    unfold grants; rw [← UScalar.val_and, ← hg, hgw]
  have hcl := scan_close_spec rs base limit want st h
  split
  · rename_i hgw
    split
    · split
      · rename_i hcur hadj
        have hs := h.1 hcur
        have hs2 := hrun hgw
        refine (WP.spec_ok _).mpr ⟨fun _ => ⟨hs.1, ?_, hs2.2.2.1, fun a h1 h2 => ?_⟩, h.2⟩
        · have := hs.2.1; have := hs2.2.1; simp only at *; rw [← hadj] at *; omega
        · by_cases ha : a < st.cur_end.val
          · exact hs.2.2.2 a h1 ha
          · exact hs2.2.2.2 a (by rw [← hadj]; omega) h2
      · apply WP.spec_bind hcl
        rintro cl ⟨hcl1, _⟩
        exact (WP.spec_ok _).mpr ⟨fun _ => hrun hgw, hcl1.2⟩
    · apply WP.spec_bind hcl
      rintro cl ⟨hcl1, _⟩
      exact (WP.spec_ok _).mpr ⟨fun _ => hrun hgw, hcl1.2⟩
  · apply WP.spec_bind hcl
    rintro cl ⟨hcl1, _⟩
    exact (WP.spec_ok _).mpr ⟨fun h' => by simp at h', hcl1.2⟩

/-- `scan_window`: a reported span lies in the window, and every byte of it is
mapped by a region granting `want`. -/
@[step]
theorem scan_window_spec (rs : alloc.vec.Vec Region) (base limit : Nat)
    (hb : ∀ r ∈ rs.val, base ≤ r.start.val ∧ r.start.val ≤ r.end.val ∧ r.end.val ≤ limit) (want : U8) :
    scan_window rs want ⦃ res =>
      match res with
      | some (s, span) => span_ok rs.val base limit s.val (s.val + span.val) want
      | none => True ⦄ := by
  unfold scan_window scan_window_loop
  apply WP.spec_bind (loop.spec_decr_nat (fun p => rs.length - p.2.val)
    (fun p => p.2.val ≤ rs.length ∧ scan_inv rs.val base limit want p.1)
    (fun st => scan_inv rs.val base limit want st) _ _ ?_ ⟨by simp, fun h => by simp at h, fun h => by simp at h⟩)
  · intro st hst
    apply WP.spec_bind (scan_close_spec rs.val base limit want st hst)
    rintro st1 ⟨hst1, _⟩
    split
    · exact (WP.spec_ok _).mpr (hst1.2 ‹_›)
    · exact (WP.spec_ok _).mpr trivial
  · rintro ⟨st, j⟩ ⟨hj, hinv⟩
    simp only at hj hinv
    unfold scan_window_loop.body
    dsimp only
    split
    · step as ⟨ r, hr ⟩
      have hmem : r ∈ rs.val := by rw [hr]; simp
      step with scan_step_spec rs.val base limit want st r hinv hmem (hb r hmem) as ⟨ st1, hst1 ⟩
      step as ⟨ j1, hj1 ⟩
      exact ⟨by scalar_tac, hst1, by scalar_tac⟩
    · simp only [WP.spec_ok]; exact hinv

/-! ## Snapshot validation -/

theorem valid_layout_loop_spec (rs : alloc.vec.Vec Region) (base limit : U64)
    (ps pe : U64) (i : Usize) (hi : i.val ≤ rs.length)
    (hinv : wf (rs.val.take i.val) base.val limit.val ∧ base.val ≤ ps.val ∧ base.val ≤ pe.val ∧
      (∀ k (_ : k < i.val), rs.val[k]!.start.val ≤ ps.val) ∧
      (∀ k (_ : k < i.val), rs.val[k]!.start.val < rs.val[k]!.end.val → rs.val[k]!.end.val ≤ pe.val)) :
    valid_layout_loop rs limit ps pe i ⦃ ok' => ok' = true → wf rs.val base.val limit.val ⦄ := by
  unfold valid_layout_loop
  apply loop.spec_decr_nat (fun p => rs.length - p.2.2.val)
    (fun p => p.2.2.val ≤ rs.length ∧ wf (rs.val.take p.2.2.val) base.val limit.val ∧
      base.val ≤ p.1.val ∧ base.val ≤ p.2.1.val ∧
      (∀ k (_ : k < p.2.2.val), rs.val[k]!.start.val ≤ p.1.val) ∧
      (∀ k (_ : k < p.2.2.val), rs.val[k]!.start.val < rs.val[k]!.end.val → rs.val[k]!.end.val ≤ p.2.1.val))
  · rintro ⟨s0, e0, j⟩ ⟨hj, hw, hbs, hbe, hks, hke⟩
    simp only at hj hw hbs hbe hks hke
    unfold valid_layout_loop.body
    dsimp only
    split
    · step as ⟨ r, hr ⟩
      have hjl : j.val < rs.val.length := by scalar_tac
      have hrj : rs.val[j.val]! = r := by rw [getElem!_of_lt hjl]; simp_all
      have htake : rs.val.take (j.val + 1) = rs.val.take j.val ++ [r] := by
        rw [List.take_add_one, List.getElem?_eq_getElem hjl]; simp_all
      -- appending `r`, which passed the checks, keeps the prefix well formed
      have hext : base.val ≤ r.start.val → r.start.val ≤ r.end.val → r.end.val ≤ limit.val →
          s0.val ≤ r.start.val → (r.start.val < r.end.val → e0.val ≤ r.start.val) →
          wf (rs.val.take (j.val + 1)) base.val limit.val := by
        intro h1 h2 h3 h4 h5
        rw [htake]
        refine ⟨hw.1, ?_, ?_⟩
        · intro x hx; simp only [List.mem_append, List.mem_singleton] at hx
          rcases hx with hx | rfl
          · exact hw.2.1 x hx
          · exact ⟨h1, h2, h3⟩
        · rw [List.pairwise_append]
          refine ⟨hw.2.2, by simp, ?_⟩
          intro a ha b hb
          simp only [List.mem_singleton] at hb; subst hb
          obtain ⟨k, hk, rfl⟩ := List.getElem_of_mem ha
          simp only [List.length_take] at hk
          have hk' : k < j.val := by omega
          have e1 : (rs.val.take j.val)[k] = rs.val[k]! := by
            rw [getElem!_of_lt (by omega)]; simp
          rw [e1]
          refine ⟨by have := hks k hk'; omega, fun hne1 hne2 => ?_⟩
          have := hke k hk' hne1; have := h5 hne2; omega
      split
      · simp only [WP.spec_ok]; intro h; cases h
      · split
        · simp only [WP.spec_ok]; intro h; cases h
        · split
          · simp only [WP.spec_ok]; intro h; cases h
          · split
            · split
              · simp only [WP.spec_ok]; intro h; cases h
              · step as ⟨ j1, hj1 ⟩
                have hw' := hext (by scalar_tac) (by scalar_tac) (by scalar_tac) (by scalar_tac)
                  (fun _ => by scalar_tac)
                refine ⟨by scalar_tac, by rw [hj1]; exact hw', by scalar_tac, by scalar_tac, ?_, ?_, by scalar_tac⟩
                · rw [hj1]; apply forall_lt_succ
                  · intro k hk; have := hks k hk; scalar_tac
                  · rw [hrj]
                · rw [hj1]; apply forall_lt_succ
                  · intro k hk hne; have := hke k hk hne; scalar_tac
                  · rw [hrj]; intro _; exact le_refl _
            · step as ⟨ j1, hj1 ⟩
              have hw' := hext (by scalar_tac) (by scalar_tac) (by scalar_tac) (by scalar_tac)
                (fun h => by scalar_tac)
              refine ⟨by scalar_tac, by rw [hj1]; exact hw', by scalar_tac, hbe, ?_, ?_, by scalar_tac⟩
              · rw [hj1]; apply forall_lt_succ
                · intro k hk; have := hks k hk; scalar_tac
                · rw [hrj]
              · rw [hj1]; apply forall_lt_succ
                · exact hke
                · rw [hrj]; intro h; scalar_tac
    · simp only [WP.spec_ok]
      intro _
      have : j.val = rs.val.length := by scalar_tac
      rw [this, List.take_length] at hw; exact hw
  · exact ⟨hi, hinv⟩

/-- `valid_layout`: if it accepts, the window does not overflow and the regions
form a well-formed table for it. -/
@[step]
theorem valid_layout_spec (rs : alloc.vec.Vec Region) (base size : U64) :
    valid_layout rs base size ⦃ ok' =>
      ok' = true → base.val + size.val ≤ U64.max ∧ wf rs.val base.val (base.val + size.val) ⦄ := by
  have hmax := U64_MAX_val
  unfold valid_layout
  step as ⟨ m, hm ⟩
  split
  · simp only [WP.spec_ok]; intro h; cases h
  · step as ⟨ l, hl ⟩
    have := valid_layout_loop_spec rs base l base base 0#usize (by simp)
      ⟨⟨by scalar_tac, by simp, by simp⟩, le_refl _, le_refl _, by simp, by simp⟩
    apply WP.spec_mono this
    intro ok' h h'
    exact ⟨by scalar_tac, by rw [← hl]; exact h h'⟩

/-! ## The table -/

/-- Turn a goal `ok x ⦃ P ⦄` into `P x`, if it has that form. -/
macro "spec_post" : tactic => `(tactic| first | refine (WP.spec_ok _).mpr ?_ | skip)

/-- Cloning the region list returns it unchanged. -/
@[step]
theorem clone_regions_spec (v : alloc.vec.Vec Region) :
    alloc.vec.CloneVec.clone Region.Insts.CoreCloneClone v ⦃ v' => v' = v ⦄ := by
  unfold alloc.vec.CloneVec.clone
  apply WP.spec_bind (Slice.clone_spec (fun x _ => rfl))
  intro sl hsl
  exact (WP.spec_ok _).mpr (by cases v; simp_all)

/-- The invariant every `RegionTable` keeps: its regions form a well-formed
table for its window, and the window fits in a `usize` (it is one host
allocation). -/
abbrev RegionTable.inv (t : RegionTable) : Prop :=
  wf t.regions.val t.base.val t.limit.val ∧ t.limit.val - t.base.val ≤ Usize.max

theorem wrapping_succ_ne (g : U64) : (core.num.U64.wrapping_add g 1#u64) ≠ g := by
  intro h
  have h1 := congrArg UScalar.val h
  rw [core.num.U64.wrapping_add_val_eq] at h1
  have hs : UScalar.size .U64 = 18446744073709551616 := by
    simp [UScalar.size, U64.size_def, U64.numBits]
  have h2 : (1#u64).val = 1 := rfl
  rw [hs, h2] at h1
  have hg : g.val ≤ 18446744073709551615 := by have := g.hBounds; simp [UScalarTy.numBits] at this; omega
  omega

theorem usize_le_u64 (x : Usize) : x.val ≤ U64.max := by
  have : x.val ≤ Usize.max := by scalar_tac
  rcases Usize.bounds_eq with hb | hb <;> rw [hb] at this <;> scalar_tac

theorem cast_u64_val (x : Usize) : (UScalar.cast .U64 x).val = x.val := by
  apply UScalar.cast_val_mod_pow_of_inBounds_eq
  have := usize_le_u64 x
  have : U64.max = 2 ^ 64 - 1 := by simp [U64.max, U64.numBits]
  simp only [UScalarTy.numBits]; omega

/-- `new` builds an empty table, which keeps the invariant. -/
@[step]
theorem RegionTable.new_spec (base : U64) (size : Usize) :
    RegionTable.new base size ⦃ res =>
      match res with
      | some t => t.inv ∧ t.base = base ∧ t.limit.val = base.val + size.val ∧ t.regions.val = [] ∧
          t.generation = 0#u64
      | none => base.val + size.val > U64.max ⦄ := by
  have hmax := U64_MAX_val
  unfold RegionTable.new
  have hsz := usize_le_u64 size
  have hc := cast_u64_val size
  step as ⟨ c, hc1 ⟩
  step as ⟨ m, hm ⟩
  split
  · spec_post
    scalar_tac
  · step as ⟨ c2, hc2 ⟩
    step as ⟨ l, hl ⟩
    spec_post
    and_intros <;> first | rfl | trivial | scalar_tac | simp

/-- `from_layout` accepts only layouts that keep the invariant. -/
@[step]
theorem RegionTable.from_layout_spec (base : U64) (size : Usize) (rs : alloc.vec.Vec Region) (g : U64) :
    RegionTable.from_layout base size rs g ⦃ res =>
      match res with
      | some t => t.inv ∧ t.base = base ∧ t.limit.val = base.val + size.val ∧ t.regions = rs ∧
          t.generation = g
      | none => True ⦄ := by
  unfold RegionTable.from_layout
  have hc := cast_u64_val size
  step as ⟨ c, hc1 ⟩
  step as ⟨ b, hb ⟩
  split
  · rename_i hbt
    obtain ⟨h1, h2⟩ := hb hbt
    step as ⟨ c2, hc2 ⟩
    step as ⟨ l, hl ⟩
    spec_post
    have hlv : l.val = base.val + c.val := by rw [hl, hc2, hc1]
    and_intros <;> first
      | rfl | trivial | scalar_tac | exact h2.2.2
      | (rw [hlv]; exact h2.1) | (rw [hlv]; exact h2.2.1)
      | (rw [hlv, hc1, hc])
  · spec_post; trivial

/-- The table's access check: as `check_access_spec`, and a zero-length
access is denied. -/
@[step]
theorem RegionTable.check_access_spec (t : RegionTable) (h : t.inv) (addr len : U64) (want : U8)
    (hint : Usize) :
    t.check_access addr len want hint ⦃ res =>
      match res with
      | .Ok (off, idx) =>
          accessible t.regions.val addr.val len.val want ∧ off.val = addr.val - t.base.val ∧
          off.val + len.val ≤ t.limit.val - t.base.val ∧ idx.val < t.regions.length ∧
          t.regions.val[idx.val]!.contains addr.val
      | .Err .Overflow => addr.val + len.val > U64.max
      | .Err (.Denied hv) => len.val = 0 ∨
          (addr.val + len.val ≤ U64.max ∧ ¬ accessible t.regions.val addr.val len.val want ∧
            hv.val = (pa t.regions.val addr.val).getD 0) ⦄ := by
  unfold RegionTable.check_access
  split
  · spec_post
    left; scalar_tac
  · have := _root_.risky_memory.regions.check_access_spec t.regions t.base t.limit addr len want hint
      h.1 h.2 (by scalar_tac)
    apply WP.spec_mono this
    rintro (⟨off, idx⟩ | (_ | hv)) hr
    · exact hr
    · exact hr
    · exact Or.inr hr

/-- Host-side offsets stay in the window. -/
@[step]
theorem RegionTable.window_offset_spec (t : RegionTable) (h : t.inv) (addr len : U64) :
    t.window_offset addr len ⦃ res =>
      match res with
      | some off => t.base.val ≤ addr.val ∧ addr.val + len.val ≤ t.limit.val ∧ off.val = addr.val - t.base.val
      | none => True ⦄ := by
  have hmax := U64_MAX_val
  unfold RegionTable.window_offset
  step as ⟨ m, hm ⟩
  split
  · spec_post; trivial
  · split
    · spec_post; trivial
    · step as ⟨ e, he ⟩
      split
      · spec_post; trivial
      · step as ⟨ d, hd ⟩
        step as ⟨ c, hc ⟩
        have hcv : c.val = d.val := by
          rw [hc]; apply UScalar.cast_val_mod_pow_of_inBounds_eq
          have hm' := Usize.max_def; have := h.2
          have hb : UScalarTy.Usize.numBits = Usize.numBits := Usize.numBits_def.symm
          rw [hb]; scalar_tac
        spec_post
        exact ⟨by scalar_tac, by scalar_tac, by scalar_tac⟩

/-- `map` keeps the invariant; on success exactly the bytes of the range get
`perm` and the generation changes; on failure nothing changes. -/
@[step]
theorem RegionTable.map_spec (t : RegionTable) (h : t.inv) (hsize : t.regions.length < Usize.max)
    (addr len : U64) (perm : U8) :
    t.map addr len perm ⦃ res =>
      res.2.inv ∧ res.2.base = t.base ∧ res.2.limit = t.limit ∧
      match res.1 with
      | .Ok () => res.2.generation ≠ t.generation ∧
          ∀ a, pa res.2.regions.val a =
            if addr.val ≤ a ∧ a < addr.val + len.val then some perm.val else pa t.regions.val a
      | .Err _ => res.2 = t ⦄ := by
  unfold RegionTable.map
  step as ⟨ rs, hrs ⟩
  rw [hrs]
  have hm := map_region_spec t.regions t.base t.limit h.1 hsize addr len perm
  apply WP.spec_bind hm
  rintro ⟨r, rs1⟩ hpost
  step as ⟨ b, hb ⟩
  rcases r with ⟨⟩ | e
  · simp only [map_post] at hpost
    have hbt : b = true := by rw [hb]; rfl
    rw [ite_eq_left hbt]
    step as ⟨ g, hg ⟩
    spec_post
    have hne : g ≠ t.generation := by rw [hg]; exact wrapping_succ_ne _
    have hw := hpost.2.2.1
    and_intros <;> first
      | rfl | trivial | exact h.2 | exact hw.1 | exact hw.2.1 | exact hw.2.2 | exact hne
      | exact hpost.2.2.2
  · simp only [map_post] at hpost
    have hbf : b = false := by rw [hb]; rfl
    rw [ite_eq_right (by rw [hbf]; simp)]
    spec_post
    and_intros <;> first | rfl | trivial | exact h.1.1 | exact h.1.2.1 | exact h.1.2.2 | exact h.2

/-- `protect_range` keeps the invariant; see `protect_post`. The generation
changes exactly when the table does. -/
@[step]
theorem RegionTable.protect_range_spec (t : RegionTable) (h : t.inv)
    (hsize : 3 * t.regions.length < Usize.max) (addr len : U64) (perm : U8) :
    t.protect_range addr len perm ⦃ res =>
      res.2.inv ∧ res.2.base = t.base ∧ res.2.limit = t.limit ∧
      match res.1 with
      | .Ok () => (len.val > 0 → res.2.generation ≠ t.generation) ∧
          (∀ a, addr.val ≤ a → a < addr.val + len.val → mapped t.regions.val a) ∧
          ∀ a, pa res.2.regions.val a =
            if addr.val ≤ a ∧ a < addr.val + len.val then some perm.val else pa t.regions.val a
      | .Err _ => res.2 = t ⦄ := by
  unfold RegionTable.protect_range
  step as ⟨ rs, hrs ⟩
  rw [hrs]
  have hm := protect_range_regions_spec t.regions t.base t.limit h.1 hsize addr len perm
  apply WP.spec_bind hm
  rintro ⟨r, rs1⟩ hpost
  step as ⟨ b, hb ⟩
  rcases r with ⟨⟩ | e
  · simp only [protect_post] at hpost
    have hbt : b = true := by rw [hb]; rfl
    rw [ite_eq_left hbt]
    have hw := hpost.2.1
    split
    · step as ⟨ g, hg ⟩
      spec_post
      have hne : g ≠ t.generation := by rw [hg]; exact wrapping_succ_ne _
      and_intros <;> first
        | rfl | trivial | exact h.2 | exact hw.1 | exact hw.2.1 | exact hw.2.2 | exact hpost.1
        | exact hpost.2.2 | (intro _; exact hne) | exact hne
    · spec_post
      have hz : len.val = 0 := by scalar_tac
      and_intros <;> first
        | rfl | trivial | exact h.1.1 | exact h.1.2.1 | exact h.1.2.2 | exact h.2 | exact hpost.1
        | (intro hl'; omega)
        | (intro a; rw [ite_eq_right (by omega)])
  · have hbf : b = false := by rw [hb]; rfl
    rw [ite_eq_right (by rw [hbf]; simp)]
    spec_post
    and_intros <;> first | rfl | trivial | exact h.1.1 | exact h.1.2.1 | exact h.1.2.2 | exact h.2

/-- Changing one region's permission keeps the table well formed. -/
theorem wf_set_perm {rs : List Region} {base limit : Nat} (h : wf rs base limit) (k : Nat)
    (hk : k < rs.length) (p : U8) :
    wf (rs.set k { rs[k]! with perm := p }) base limit := by
  have same : ∀ j (hj : j < (rs.set k { rs[k]! with perm := p }).length),
      (rs.set k { rs[k]! with perm := p })[j].start = rs[j]!.start ∧
      (rs.set k { rs[k]! with perm := p })[j].end = rs[j]!.end := by
    intro j hj
    simp only [List.length_set] at hj
    rw [List.getElem_set]
    split
    · subst_vars; simp
    · rw [getElem!_of_lt hj]; simp
  refine ⟨h.1, ?_, ?_⟩
  · intro r hr
    obtain ⟨j, hj, rfl⟩ := List.getElem_of_mem hr
    have := same j hj
    have := wf_bounds h (by simpa using hj)
    rw [(same j hj).1, (same j hj).2]; exact this
  · rw [List.pairwise_iff_getElem]
    intro i j hi hj hij
    rw [(same i hi).1, (same i hi).2, (same j hj).1, (same j hj).2]
    simp only [List.length_set] at hi hj
    exact ⟨wf_sorted h hij hj, fun h1 h2 => wf_disjoint h hij hj h1 h2⟩

/-- `addr + len` modulo 2^64, as `wrapping_add` computes it. -/
def wrapped_add (a b : Nat) : Nat := (a + b) % 2 ^ 64

theorem RegionTable.protect_loop_spec (t : RegionTable) (addr perm_ : U64) (perm : U8) («end» : U64)
    (i : Usize) (hi : i.val ≤ t.regions.length) :
    RegionTable.protect_loop t addr perm «end» i ⦃ res =>
      (res.1 = true → ∃ k, k < t.regions.length ∧ t.regions.val[k]!.start = addr ∧
        t.regions.val[k]!.end = «end» ∧ res.2.1 = t.base ∧ res.2.2.1 = t.limit ∧
        res.2.2.2.1.val = t.regions.val.set k { t.regions.val[k]! with perm := perm } ∧
        res.2.2.2.2 = core.num.U64.wrapping_add t.generation 1#u64) ∧
      (res.1 = false → res.2 = (t.base, t.limit, t.regions, t.generation)) ⦄ := by
  unfold RegionTable.protect_loop
  apply loop.spec_decr_nat (fun j => t.regions.length - j.val) (fun j => j.val ≤ t.regions.length)
  · intro j hj
    unfold RegionTable.protect_loop.body
    dsimp only
    split
    · step as ⟨ r, hr ⟩
      have hjl : j.val < t.regions.val.length := by scalar_tac
      have hrj : t.regions.val[j.val]! = r := by rw [getElem!_of_lt hjl]; simp_all
      split
      · split
        · rename_i hs he
          step as ⟨ rs, hrs ⟩
          step as ⟨ x, back, hx, hback ⟩
          step as ⟨ g, hg ⟩
          spec_post
          have hset : (back { r with perm }).val =
              t.regions.val.set j.val { t.regions.val[j.val]! with perm := perm } := by
            rw [hback, hrs]; simp only [alloc.vec.Vec.set_val_eq]; rw [hrj]
          and_intros <;> first
            | (intro h'; simp at h'; done)
            | (intro _; refine ⟨j.val, ?_⟩; and_intros <;> first
                | scalar_tac | rfl | exact hg | exact hset
                | (rw [hrj]; exact hs) | (rw [hrj]; exact he))
            | (refine ⟨j.val, ?_⟩; and_intros <;> first
                | scalar_tac | rfl | exact hg | exact hset
                | (rw [hrj]; exact hs) | (rw [hrj]; exact he))
        · step as ⟨ j1, hj1 ⟩
          exact ⟨by scalar_tac, by scalar_tac⟩
      · step as ⟨ j1, hj1 ⟩
        exact ⟨by scalar_tac, by scalar_tac⟩
    · spec_post
      exact ⟨fun h => by simp at h, fun _ => rfl⟩
  · exact hi

/-- `protect` changes the permission of exactly one region whose bounds are
`[addr, addr + len)` (the end modulo 2^64), or nothing; it keeps the
invariant and changes the generation exactly when it changes the table. -/
@[step]
theorem RegionTable.protect_spec (t : RegionTable) (h : t.inv) (addr len : U64) (perm : U8) :
    t.protect addr len perm ⦃ res =>
      res.2.inv ∧ res.2.base = t.base ∧ res.2.limit = t.limit ∧
      (res.1 = true → res.2.generation ≠ t.generation ∧ ∃ k, k < t.regions.length ∧
        t.regions.val[k]!.start = addr ∧ t.regions.val[k]!.end.val = wrapped_add addr.val len.val ∧
        res.2.regions.val = t.regions.val.set k { t.regions.val[k]! with perm := perm }) ∧
      (res.1 = false → res.2 = t) ⦄ := by
  have hmax := U64_MAX_val
  unfold RegionTable.protect
  step as ⟨ m, hm ⟩
  -- the wrapped end, computed without overflow
  refine WP.spec_bind (Pₘ := fun e : U64 => e.val = wrapped_add addr.val len.val) ?_ ?_
  · split
    · step as ⟨ m1, hm1 ⟩
      step as ⟨ m2, hm2 ⟩
      step as ⟨ e, he ⟩
      unfold wrapped_add; scalar_tac
    · step as ⟨ e, he ⟩
      unfold wrapped_add; rw [Nat.mod_eq_of_lt (by scalar_tac)]; scalar_tac
  · intro e he
    apply WP.spec_bind (RegionTable.protect_loop_spec t addr addr perm e 0#usize (by simp))
    rintro ⟨b, i1, i2, v, i3⟩ ⟨hT, hF⟩
    apply (WP.spec_ok _).mpr
    cases b
    · have := hF rfl
      simp only [Prod.mk.injEq] at this
      obtain ⟨rfl, rfl, rfl, rfl⟩ := this
      and_intros <;> first
        | rfl | exact h.1.1 | exact h.1.2.1 | exact h.1.2.2 | exact h.2
        | (intro _; rfl) | (intro h'; simp at h'; done)
    · obtain ⟨k, hk, hs, he', rfl, rfl, hv, rfl⟩ := hT rfl
      have hw : wf v.val t.base.val t.limit.val := by
        rw [hv]; exact wf_set_perm h.1 k (by scalar_tac) perm
      and_intros <;> first
        | rfl | exact hw.1 | exact hw.2.1 | exact hw.2.2 | exact h.2
        | (intro h'; simp at h'; done)
        | (intro _; exact ⟨wrapping_succ_ne _, k, hk, hs, by rw [he', he], hv⟩)

/-- `covered_offset` (`zero_range`): succeeds only if every byte of the range is
mapped, with an offset inside the window. -/
@[step]
theorem RegionTable.covered_offset_spec (t : RegionTable) (h : t.inv) (addr len : U64) :
    t.covered_offset addr len ⦃ res =>
      match res with
      | .Ok off => off.val = addr.val - t.base.val ∧ off.val + len.val ≤ t.limit.val - t.base.val ∧
          ∀ a, addr.val ≤ a → a < addr.val + len.val → mapped t.regions.val a
      | .Err _ => True ⦄ := by
  have hmax := U64_MAX_val
  unfold RegionTable.covered_offset
  have hcast : ∀ d : U64, d.val ≤ t.limit.val - t.base.val →
      (UScalar.cast .Usize d).val = d.val := by
    intro d hd; apply UScalar.cast_val_mod_pow_of_inBounds_eq
    have hm' := Usize.max_def; have := h.2
    have hb : UScalarTy.Usize.numBits = Usize.numBits := Usize.numBits_def.symm
    rw [hb]; scalar_tac
  step as ⟨ m, hm ⟩
  split
  · spec_post; trivial
  · split
    · split
      · spec_post; trivial
      · split
        · spec_post; trivial
        · step as ⟨ d, hd ⟩
          step as ⟨ c, hc ⟩
          spec_post
          have := hcast d (by scalar_tac)
          refine ⟨by rw [hc]; scalar_tac, by rw [hc]; scalar_tac, fun a h1 h2 => by scalar_tac⟩
    · step as ⟨ e, he ⟩
      have hcov := check_covered_spec t.regions t.base.val t.limit.val h.1 addr e (by scalar_tac)
      apply WP.spec_bind hcov
      rintro (_ | at') hc
      · -- every byte is mapped, so the range lies in the window
        have hlo := hc addr.val (le_refl _) (by scalar_tac)
        have hhi := hc (addr.val + len.val - 1) (by scalar_tac) (by scalar_tac)
        obtain ⟨r1, hr1, hc1⟩ := hlo
        obtain ⟨r2, hr2, hc2⟩ := hhi
        have hb1 := h.1.2.1 r1 hr1
        have hb2 := h.1.2.1 r2 hr2
        simp only [Region.contains] at hc1 hc2
        step as ⟨ d, hd ⟩
        step as ⟨ c, hcc ⟩
        spec_post
        have := hcast d (by scalar_tac)
        refine ⟨by rw [hcc]; scalar_tac, by rw [hcc]; scalar_tac, fun a h1 h2 => hc a h1 (by scalar_tac)⟩
      · spec_post; trivial

/-- `is_executable` on the table: as `is_executable_spec`. -/
@[step]
theorem RegionTable.is_executable_spec (t : RegionTable) (addr len : U64) :
    t.is_executable addr len ⦃ res =>
      res = true ↔ addr.val + len.val ≤ U64.max ∧ accessible t.regions.val addr.val len.val 4#u8 ⦄ := by
  unfold RegionTable.is_executable
  exact _root_.risky_memory.regions.is_executable_spec t.regions addr len

/-- The native-engine spans lie in the window, and every byte of the store
span is mapped read-write and of the load span readable. -/
@[step]
theorem RegionTable.windows_spec (t : RegionTable) (h : t.inv) :
    t.windows ⦃ res =>
      (match res.1 with
        | some (s, span) => span_ok t.regions.val t.base.val t.limit.val s.val (s.val + span.val) 3#u8
        | none => True) ∧
      (match res.2 with
        | some (s, span) => span_ok t.regions.val t.base.val t.limit.val s.val (s.val + span.val) 1#u8
        | none => True) ⦄ := by
  unfold RegionTable.windows
  have hb := h.1.2.1
  apply WP.spec_bind (scan_window_spec t.regions t.base.val t.limit.val hb 3#u8)
  intro o1 h1
  apply WP.spec_bind (scan_window_spec t.regions t.base.val t.limit.val hb 1#u8)
  intro o2 h2
  exact (WP.spec_ok _).mpr ⟨h1, h2⟩

/-- `replace` accepts only layouts that keep the invariant, and changes the
generation when it does. -/
@[step]
theorem RegionTable.replace_spec (t : RegionTable) (h : t.inv) (rs : alloc.vec.Vec Region) :
    t.replace rs ⦃ res =>
      res.2.inv ∧ res.2.base = t.base ∧ res.2.limit = t.limit ∧
      (res.1 = true → res.2.regions = rs ∧ res.2.generation ≠ t.generation) ∧
      (res.1 = false → res.2 = t) ⦄ := by
  unfold RegionTable.replace
  step as ⟨ d, hd ⟩
  step as ⟨ b, hb ⟩
  split
  · rename_i hbt
    obtain ⟨-, h2⟩ := hb hbt
    step as ⟨ g, hg ⟩
    spec_post
    have : t.base.val + d.val = t.limit.val := by scalar_tac
    rw [this] at h2
    have hne : g ≠ t.generation := by rw [hg]; exact wrapping_succ_ne _
    and_intros <;> first
      | rfl | trivial | exact h2.1 | exact h2.2.1 | exact h2.2.2 | exact h.2 | exact hne
      | (intro _; exact hne) | (intro _; rfl) | (intro h'; simp at h'; done)
  · spec_post
    and_intros <;> first
      | rfl | trivial | exact h.1.1 | exact h.1.2.1 | exact h.1.2.2 | exact h.2
      | (intro _; rfl) | (intro h'; simp at h'; done)

end risky_memory.regions

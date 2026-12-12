import Risky

/-! The main theorems and the axioms they depend on (checked by scripts/lean-check.sh). -/
open risky_memory.regions
#print axioms check_access_spec
#print axioms is_executable_spec
#print axioms check_covered_spec
#print axioms map_region_spec
#print axioms push_merge_spec
#print axioms protect_range_regions_spec
#print axioms scan_window_spec
#print axioms valid_layout_spec
#print axioms RegionTable.new_spec
#print axioms RegionTable.from_layout_spec
#print axioms RegionTable.check_access_spec
#print axioms RegionTable.window_offset_spec
#print axioms RegionTable.covered_offset_spec
#print axioms RegionTable.is_executable_spec
#print axioms RegionTable.map_spec
#print axioms RegionTable.protect_spec
#print axioms RegionTable.protect_range_spec
#print axioms RegionTable.windows_spec
#print axioms RegionTable.replace_spec

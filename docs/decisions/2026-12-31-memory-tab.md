# Memory tab: fragmentation and waits for memory (2026-12-31)

**Problem.** Free memory can be plentiful and still useless for a large request, because it lies in
small blocks. The kernel then moves pages together or pushes them out, and the program that asked
waits. The window showed only how much is free.

**Decision.**
- A separate tab, the last one, so that the other tabs and Ctrl+1 to Ctrl+4 stay where they were.
  Performance → Memory is unchanged. The blocks of the tab do not depend on each other.
  All of them stay (2027-01-02, after a run on a real machine).
- The backend sends what the kernel reports: free blocks per zone (`/proc/buddyinfo`), counters
  since boot (`/proc/vmstat`, `/proc/pressure/memory`) and its own clock at the moment of reading.
  Rates are computed from that clock, because snapshots can be skipped or paused.
- A request is served from one zone, so the table shows each zone. The sums over zones (header,
  histogram, both histories) are for an overview only.
- The width of Free in the bar comes from `MemFree`, the block list gives only the proportions:
  pages in per-CPU lists are in no block, and the files are read at different moments.
- Size classes are bounds in bytes, not orders: the page is 16 KiB on some ARM machines.
- Waits for compaction and waits for freed memory are two graphs. `allocstall_*` also grows when
  memory is simply short, so their sum would blame fragmentation for it.
- Files read again after they were dropped (`workingset_refault_file`, 2027-01-02) have a graph of
  their own: swap traffic can be zero while programs wait for their own code to be read again. The
  part in active use (`workingset_restore_file`) is the harmful one, the rest is normal for a cache.
- Shares say how much of the free memory is available for a request, not how much is too
  fragmented for it (2027-01-02): "94%" under "too small for" was read as occupied memory.
- Unknown is not zero: the first sample, a counter that went back and an old backend leave gaps.

**Rejected for now.**
- A button for `vm.compact_memory` and a slider for `vm.compaction_proactiveness`: both need root
  and change the system. The level is only shown.
- `/proc/pagetypeinfo` and `extfrag/*` in debugfs: root only, and the share they give can be
  computed from `buddyinfo`.

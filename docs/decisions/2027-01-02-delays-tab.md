# Delays tab: who waited, and for what (2027-01-02)

**Problem.** A program that stutters often uses little CPU: it waits for a core, for memory or for a
disk. No tab showed waits, and the system totals on the Memory and CPU tabs do not say whose they
are.

**Decision.**
- The source is the kernel's pressure counters (PSI): `/proc/pressure/*` for the system and
  `{cpu,memory,io}.pressure` in the control group of each systemd unit. They need no root.
- The application reads them, not the backend: it already knows the control group of each process.
  The unit is the first part of that path that is not a slice or a user's manager; groups inside it
  (tabs of a terminal, containers) are included by the kernel.
- Shares are computed from the counter `total` and the application's own clock. The averages in the
  same files (`avg10`, `avg60`) are not used: for a group that waited 0.3 to 1.2 % of every second
  they stayed at 0.00 (measured on Linux 7.4).
- All units are read with every snapshot while the window is not hidden, whichever tab is shown: a
  stutter is over when the tab is opened, so its history has to be there already. That takes
  3 to 5.5 ms of CPU time for 96 units (release build, one snapshot per second).
- "Something waited" is the number shown; "nothing could go on" is in the tooltip and dashed in the
  graphs. Waits of two programs overlap, so they are never added up.
- A minute is kept as a strip: an average alone hides a stall of half a second. The average covers
  the whole strip, and the time before a program started counts as no wait, otherwise one that
  started a second ago would be on top.

**Limits.**
- Desktops that do not start programs in units of their own have one row for the whole session.
- Programs are not read while the window is hidden, and the table starts anew after that; the
  graphs of the system go on.
- Flatpak has no table, as the sandbox does not show the control groups of the host (not tested).
- "Programs that wait for a core most" on the CPU tab adds up the waits of all threads, so its
  numbers and its order differ from this tab.

**Rejected.**
- Delays of each process (taskstats, `/proc/<pid>/stat`): need `kernel.task_delayacct`, which is off by
  default; taskstats needs root as well.
- Waits for the GPU: the kernel has no such counters.

# Timeline — Track T747: WHAT happens at guest ~1090 s?

All times AEDT, Saturday 21 November 2026 (UTC = AEDT − 11 h).

- 20:31–22:10 — Driver launch prep (driver): brief track747-1090-window.md
  written (14,320 B, SHA d82875d4; brief-gate READY); G747-1/2 registered
  UNCHECKED in goal GATES.md; worktree /Users/Shared/wt-track747-1090-window
  created (branch t747, base 4979b93); 7 T729-era guest-inputs hardlinked;
  5 flown inputs + 2 T746 scripts restored from the box via the two-stage
  rsync relay through /srv; all 7 SHAs verified on the Mac worktree;
  brief synced to box briefs/ (SHA d82875d4 verified).
- 22:10:54 — T747 LAUNCHED (agent 316ed621-327e-430a-b95a-4b052760dbf6).
  Wedge 01:10:54 AEDT 22 Nov.
- 22:12 — Step 2 mining begins on the box: /tmp/t747-mining.py reads
  flights 22–24 UARTs (bytes/latin1, split on \n; guest times interpolated
  between bracketing kernel [t] lines).
- 22:12–22:13 — UART relay to the Mac starts; first attempt fails (rsync
  remote→remote unsupported); fixed to the two-stage relay
  (/tmp/t747-uart-relay.sh, pid 3817). A bare `pkill -f t747-uart-relay.sh`
  self-matched and SIGTERM'd the lane shell (bracket-trick lesson).
- 22:15 — Relay stage 1: f22 complete on /srv; f23 uart.log ~54%; f24
  not started; stage 2 not started.
- ~22:30 — Step 2 mining DONE. Headline: init starts service `bootanim`
  0.3–0.8 s before ALL FOUR zygote-signal-9 events (f22: 1089.634 →
  1090.914; f24: 1089.632 → 1090.410; f23: 503.965 → 504.272, 952.069 →
  952.368). Boot-offset hypothesis refuted (46.6/588.3/40.3/488.3 s).
  JobScheduler/AlarmManager ruled out (0 firings). Binder shedding
  precedes every event. Outputs on the box: /tmp/t747-mine-f22.txt
  (60 lines), /tmp/t747-mine-f24.txt (104 lines), /tmp/t747-mine-f23.txt
  (307 lines).
- 22:2x — Follow-up mining: the bootanim starter is NAMED — SurfaceFlinger
  (pid 655 f22 / 580 f23 / 582 f24) via ctl.start, processed by init
  0.012–0.161 s before every reap (4/4). SF logs no reason for the
  restart; no display hotplug in any window (0 lines); SF never restarts
  (pid constant per flight). The f24 restart at g=536.609 produced NO
  event (4/5 restarts). Event anatomy nailed: reap line, then init
  group-kill 0.0004–0.013 s LATER (post-mortem cleanup). Kill-verb grep:
  f22 1 line (victim 1885), f23 20 lines, f24 10 lines — all routine.
  API sendSignal lines naming the zygote: 0 in all flights.
- 22:14:32 — Relay stage 2 first run DONE but transferred NOTHING
  ("skipping directory ." — rsync dir source without -r). Stage 1 files
  complete on /srv (f22 7.8M, f23 32M, f24 27M).
- 22:23:22–22:24:27 — Relay2 (with -r fix, pid 4784) completes stage 2.
  Mac flights-archive/ verified: f22 uart 9653b78c, f23 868ff855, f24
  8a554c38 (all match T744/T745/T746 records). Kernel t720-Image
  70d3859d verified on the Mac. QEMU 8e5c46dc verified (Step 1 closed).
- 22:24 — t747-mining-record.md written to the Mac worktree (14,949 B).
  progress-t747.txt + heartbeat.json (RUNNING) written.
- 22:2x — Step 3: supervisor_t747.py (23,361 B) + analyze_t747.py
  (70,836 B) built from the T746 pair (transformation script
  /tmp/t747-build.py); new dense ~1090 s window tap (i) in the supervisor;
  new ~1090 s window-reconstruction + crash-file TIMESTAMP check sections
  in the analyzer. Both py_compile OK on sandbox + Mac; SHAs verified.
- 22:27:11 — REGRESSION launched on the Mac (pid 43603): analyze_t747.py
  on f24, f23, f22.
- 22:27 — REGRESSION DONE. PASS: every count reproduces exactly
  (f24: boot 502.087, T723_PROBE 27, boot_completed 11, dup 0/999.8 s,
  0xd1008403 1, 0x8893 12, NPE 2, last-670 L17260, last-2143 L65118,
  last-2009 L65764; f23: boot 464.019, last-667 L17305, last-2118 L58582;
  f22: boot 1044.345, boot_completed 22, last-731 L15668, kill-verb 1).
  New sections verified: crash-file TIMESTAMP CHECK mechanically confirms
  the T746 driver correction (670 file delta 1.1 s, IN window) and the
  T745 667 finding (delta 2.8 s, IN window).
- 22:30:39 — FLIGHT-25 LAUNCHED (supervisor pid 43820, QEMU pid 43824).
  Disk gate OPEN (81%, 40,364,316 KiB free). All 9 taps live incl. the
  new 1090s-window tap.
- 22:40:16 — Flight in progress: host 570.8 s, guest 569.4 s. UART
  2,549,548 B. Zygote-sender tap 43 lines; 1090s-window tap 1 line
  (header only — guest time below 1080).
- 22:50:27 — Flight in progress: host 1187.2 s, guest 1186.7 s. UART
  10,139,854 B.
- 22:55:43 — FLIGHT-25 COMPLETE: guest target reached (1502.0 s >=
  1500 s). Host 1503.31 s, guest 1501.962 s, QEMU exit 0. UART 117,448
  lines / 16,081,252 B, SHA 844c44a7. 1090s-window tap 361,515 B.
- 22:56:49–22:57 — Analysis launched on the Mac (pid 44724); done 22:57
  (analysis-t747.txt, 87,096 B).
- 22:58 — Adjudication: zygote event 5th recurrence (506 @ guest
  552.622 s, L16765) — NOT at ~1090 s; exactly ONE bootanim start in the
  whole flight (L16740 g=552.153), 0.469 s before the event; SF ctl.start
  L16744 g=552.421. 1090s-window tap quiet (2,328 lines, bootanim 0,
  event 0). System_server death 673 @ g=565.024 — GateKeeper-NPE self-kill,
  6th recurrence (crash file delta 5.0 s, IN window). Trigger PARTIAL
  (0x8893 14, NPE 1, 0xd1008403 0). Sender UNNAMED 5th time. All holds met.
- 22:5x — Findings written: the verdict is FAIL (SF named as the actor,
  not the sender; 731's killer still unnamed). DEATH_NOTE-T747.md written.
  Deliverables synced to box t747/ with SHAs verified.

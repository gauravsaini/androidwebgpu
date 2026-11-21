# Findings — Track T747: WHAT happens at guest ~1090 s?

Verdict: FAIL

## The question

Name the killer of system_server pid 731 (SIGKILL, flight-22 L16111–16112,
guest ~1145.27 s). Four flights, no killer named. T747 hunted WHAT happens
at guest ~1090 s, where the zygote-signal-9 event recurred twice
(1090.914 s in flight-22, 1090.410 s in flight-24).

## The answer in one paragraph

Flight-25 flew the full 1500 s and the pattern recurred a fifth time — but
NOT at ~1090 s. The zygote-signal-9 event fired at guest 552.622 s, and
the whole flight contained exactly ONE bootanim start, 0.469 s before it.
SurfaceFlinger is now confirmed as the ~1090 s actor (5/5 events preceded
by its ctl.start for bootanim within 0.3–1.3 s, 1:1 in flight-25), and the
~1090 s framing itself is dead: the event follows the bootanim restart,
not the clock. But SurfaceFlinger is NOT the sender — it runs as uid 1000
and cannot kill the uid-0 zygote, ctl.start sends no signal, and the
f24 restart at g=536.609 produced no event. No line in five flights names
the sender. The killer of 731 is still unidentified, so the track fails
by its own contract. The wall stays OPEN.

## Flight-25 facts (driver-verified from the UART + analysis)

- Launched 22:30:39 AEDT 21 Nov 2026 (supervisor pid 43820, QEMU pid
  43824). Ended 22:55:43 AEDT. Guest 1501.962 s; host 1503.31 s.
  QEMU exit 0. UART 117,448 lines / 16,081,252 B, SHA 844c44a7.
  Stop reason: guest target reached (1502.0 s >= 1500 s).
- Boot first firing guest 512.663 s; sys.boot_completed 11 lines;
  presenting time 989.3 s. T723_PROBE 27 lines.
- Dup-fail 0 on a presenting-time basis (rate 0.000 per 1000 s — below
  both T722 baselines 4.058 / 6.660).
- Inputs verified by the supervisor preflight (kernel 70d3859d, QEMU
  8e5c46dc, DTB 4ecab141, CPIO c1203336, system.img af40403a, vendor.img
  fe0bc359). Nothing rebuilt, repacked, or changed.

## The fifth zygote-signal-9 event (the deciding evidence)

- Zygote pid 506 @ guest 552.622 s (L16765 reap):
  `[ 552.621818] init: Service 'zygote' (pid 506) received signal 9`.
  Init group-kill L16766, 0.000462 s later (post-reap cleanup, as in all
  four prior events). Cgroup-kill L16767 (libprocessgroup, 84 ms).
- Bootanim: exactly ONE "starting service 'bootanim'" line in the WHOLE
  flight — L16740 g=552.153. SurfaceFlinger ctl.start L16744 g=552.421
  (SF pid 582, the same SF pid as flight-24). Event 0.469 s after the
  start, 0.201 s after ctl.processed.
- Binder shedding around the event (3 lines): L16731 g=551.893 (before),
  L16779/L16780 g=553.426 (after). The precursor holds 5/5.
- System_server death 12.4 s after the event: pid 673 @ g=565.024
  (L17651) — GateKeeper-NPE self-kill, 6th recurrence (see below).
- Android-API `Sending signal. PID: 506 SIG: 9` lines: 0. The only
  "Sending signal" line naming 506 is init's post-reap group-kill.
  Sender UNNAMED — fifth time. The live zygote-sender tap caught the
  event in real time (34th/35th lines: group-kill 552.622280, cgroup-kill
  552.707244) with no sender line.

## The ~1090 s framing is dead

Events now sit at guest 1090.914 (f22), 504.272 (f23), 952.368 (f23),
1090.410 (f24), 552.622 (f25) — no fixed guest time, no fixed offset
from boot (46.6 / 588.3 / 40.3 / 488.3 / 40.0 s). The new supervisor's
dense ~1090 s window tap ran as designed and captured 2,328 lines for
guest [1080, 1100] — with bootanim 0, zygote-signal-9 0, SF ctl.start 0.
The [1080, 1100] window was quiet in flight-25; the event happened at
552.6 s. The watch was aimed at the wrong guest time because the event
is not tied to 1090 s. Lesson for the successor: trigger the watch on
the bootanim restart itself (event-driven), not on a clock window.

## SurfaceFlinger: the actor, not the sender

Step 2 named SF from flights 22–24; flight-25 confirms it and sharpens
it to 1:1 (one bootanim start in 1500 s, one event 0.47 s later). The
full tally: 5/5 events preceded by an SF ctl.start for bootanim
(0.299–1.280 s from the "starting" line; 0.012–0.201 s from
ctl.processed). But the PASS contract requires the actor IS the sender,
with a timing + mechanism chain with no gap. The chain has a gap:

- SF runs as uid 1000 (system); the zygote runs as uid 0. kill() from
  uid 1000 to uid 0 is EPERM. bootanim runs as user graphics — same bar.
- ctl.start sends no signal to the zygote. No line shows SF, bootanim,
  or any actor sending signal 9 to the zygote in any of the five flights.
- SF logs no reason for the restart (no hotplug, no power-mode change,
  no SF restart in any event window; 0 hotplug lines in every window).
- The f24 restart at g=536.609 produced NO following event (4/5 restarts
  across f22–f24; f25 is 1/1). SF-start is necessary-but-not-sufficient.
- The refined sequence in all five cases: system_server binder fails
  (1–3 s before) → SF restarts bootanim → zygote dies of signal 9 →
  system_server death reported (1.5–55 s after). The zygote death and
  the SF restart are plausibly BOTH downstream of the system_server's
  binder failure — a common upstream cause — but that does not name the
  zygote's killer.

Naming an actor that merely logs in the window, without the link showing
it IS the sender, is NOT a pass (the T745 lesson). SF is named; the
sender is not.

## The 673 death — GateKeeper-NPE self-kill, 6th recurrence

- System_server pid 673 died @ guest 565.024 s (L17651). The crash-file
  TIMESTAMP check (new in T747) finds the system_server_crash file
  @1699658745034 (6 mentions, L16119–L16202) at delta 5.0 s — IN the
  death window. KillApplicationHandler 1 line (L16122); NPE at
  LockSettingsService.java:3394 (`reportDeviceSetupComplete()` on null
  IGateKeeperService) 2 lines (L16126). 673 is the 6th recurrence of the
  known mode (678, 1960/1970, 667, 670, 673). It is the ONLY
  system_server death in flight-25 (Exit-zygote pids: ['673']).
- The wall covers ONE unidentified instance (731) again. No new
  731-class instance appeared in flight-25.

## The T744 trigger in flight-25 — PARTIAL recurrence

- RenderThread 0x8893 fault-addr lines: 14 (f22: 0, f23: 13, f24: 12).
  The launcher RenderThread cluster recurred.
- connectionToken NPE lines: 1 (f21: 1, f23: 0, f24: 2). The frequent
  companion is present.
- Binder-thread SIGSEGV at 0xd1008403: 0 (f21: 1, f23: 1, f24: 1). The
  terminal fault did NOT fire. Fatal signal 11 binder lines: 0.
- The trigger chain did NOT complete in flight-25: RenderThread deaths
  + NPE without the binder SIGSEGV. The fault address remains the
  stable signature when the chain completes (3/4 flights with a
  completed chain); the NPE remains a frequent companion, not a
  necessary link (present in 3/4 chains, absent in 1).

## Exclusion table — extended (all counts from flight-25 + regression)

- GateKeeper-NPE self-kill RULED OUT for 731 (0 crash files in f22;
  the mode recurred as 673 in f25 — common, not the answer).
- Watchdog RULED OUT (WATCHDOG KILLING 0 in f25; 0 in f22, f23, f24).
- OOM / LMK RULED OUT (Killed process 0 in the f25 kmsg stream; the
  T744/T745/T746 counts stand).
- init RULED OUT as the sender (the group-kill line follows the reap by
  0.000462 s in f25 — post-mortem cleanup; kill-first/reap-second
  ordering would be required for init to be the killer).
- ActivityManager RULED OUT (kill-verb grep: 9 lines in f25, all routine
  app/bluetooth/phone kills by 673/2181, none naming the zygote; f22: 1,
  f23: 20, f24: 10 — same).
- Android-API sendSignal RULED OUT (0 lines naming 506 in f25; 0 naming
  537/505/2001/2009 in f22–f24).
- Self-kill REFUTED 5th time; group-kill REFUTED 5th time (ordering +
  survival + the post-reap position of the group-kill line).
- SurfaceFlinger RULED OUT as the sender (uid/EPERM, no signal path, no
  kill line; f24-536.609 counterexample). SF is the ~1090 s actor, not
  the sender.
- bootanim RULED OUT as the sender (user graphics, non-root; it merely
  starts in the window).
- Boot-phase timer REFUTED (offsets 46.6/588.3/40.3/488.3/40.0 s).
  Wall-clock REFUTED (events at wall 23:29:11, 23:25:03, 23:32:07,
  23:32:54, 23:25:50 — no cluster). JobScheduler/AlarmManager RULED OUT
  (0 firings in any event window). Display hotplug RULED OUT (0 lines).

## Holds — ALL MET

T720_PROBE DONE status=PASS 1; T720_PROBE DONE status=FAIL 0; T721
fence log 1 (L15934, `I/T721 ( 509): T721 fd=10 tl=9`); Invalid present
fence 0; REJECT 0; EPERM 0; simplefb: mapped 1; sys.boot_completed 11
(first firing guest 512.663 s); Kernel panic / Oops / BUG 0;
T723_PROBE 27; [T737] hooks 9; [T739] hooks 7; [T740] hooks 3;
post-handoff spam 0/0; RenderEngine dup-fail 0 on a presenting-time
basis (989.3 s presenting, rate 0.000 — below both T722 baselines
4.058 / 6.660). Watchdog KILLING 0 (recorded, not a hold).

## Regression (Step 3 — BEFORE the flight was adjudicated)

analyze_t747.py reproduced the T746 (flight-24), T745 (flight-23) and
T744 (flight-22) counts exactly: boot first-firings 502.087 / 464.019 /
1044.345 s; sys.boot_completed 11 / 14 / 22; T723_PROBE 27 in all three;
dup-fail 0 in 999.8 / 1036.9 / 456.2 s presenting; 0xd1008403 1 / 1 / 0;
0x8893 12 / 13 / 0; connectionToken NPE 2 / 0 / 0; last-670 L17260,
last-2143 L65118, last-2009 L65764, last-667 L17305, last-2118 L58582,
last-731 L15668; kill-verb f22 exactly 1 (L15411). The new sections
reproduced the mining on all three flights (1090S WINDOW + crash-file
TIMESTAMP CHECK, incl. the mechanical confirmation of the T746 driver
correction: 670's file @1699658745442, delta 1.1 s, IN window; and the
T745 667 finding: file @1699658714930, delta 2.8 s, IN window).
Regression files: analysis-t747-regression-flight24.txt (93,051 B),
analysis-t747-regression-flight23.txt (111,399 B),
analysis-t747-regression-flight22.txt (58,490 B).

## WALL-TYPE-TAG

Wall SYSTEM_SERVER-SIGKILL-731-KILLER-UNIDENTIFIED stays OPEN (fifth
flight, killer still unnamed). Wall type: UNIDENTIFIED-SENDER — the
kill signal's sender is not named by any log stream in five full
flights; the exclusion table now covers GateKeeper, Watchdog, OOM/LMK,
init, ActivityManager, Android-API sendSignal, self-kill, group-kill,
SurfaceFlinger, bootanim, boot-phase timer, wall-clock timer,
JobScheduler/AlarmManager, and display hotplug. The remaining
candidate class is a raw syscall / kernel / unlogged path — no log
names it. The T744 trigger wall (SYSTEM_SERVER-SIGSEGV-BINDER-THREAD)
stays CLOSED as named (trigger chain, flight-21 mining) with a PARTIAL
recurrence in flight-25 (RenderThread + NPE, no terminal SIGSEGV).

Rust par bhi lagu — the verdict applies to the Rust emulator the same
way it applies to the QEMU scaffold: the 731 SIGKILL is a guest-OS
behavior (init/system_server/zygote interaction under QEMU), not a
QEMU artifact and not a host-side artifact, so a Rust emulator booting
the same guest image would face the same unidentified sender; the
exclusion table and the SF-bootanim timing lead carry over unchanged,
and the recommended next evidence (GDB stub on the live zygote) is
available on the Rust side only if the Rust emulator exposes an
equivalent debug stub — otherwise the hunt stays log-bound there too.

## What the flight did and did not rule out

DID: confirmed SF as the ~1090 s actor (5/5, 1:1 in f25); killed the
~1090 s framing (event at 552.6 s; the [1080,1100] tap was quiet);
confirmed the binder-shedding precursor 5/5; confirmed the GateKeeper
mode as the only system_server death (6th recurrence); showed the T744
trigger can stall mid-chain (RenderThread + NPE, no SIGSEGV); extended
the exclusion table with SF and bootanim as ruled-out senders.
DID NOT: name the sender of signal 9 to the zygote (5/5 unnamed);
explain WHY SF restarts bootanim (SF logs no reason); resolve the T746
paradox (2009's fork lines after its reap — recorded, not re-litigated
here); capture a /proc sample of the live zygote (not achievable on the
identical stack — documented honestly in the supervisor).

## Successor direction (recommendation, not a launch)

The UART is exhausted as a sender source (5/5 unnamed). The next
evidence must come from a new source: (1) the QEMU GDB stub — the
flight command already carries `-gdb tcp:127.0.0.1:1270`; a successor
could attach GDB, break on the zygote's death (or watch the zygote's
signal handling), and read the killer's identity from the live process
state instead of the logs; (2) an event-driven watch — trigger the
dense tap on the bootanim restart itself, not on a clock window, since
the event follows the restart at whatever guest time it happens; (3)
disassemble surfaceflinger / libSurfaceFlingerProp.so to find the
callers of startBootAnim — WHY SF restarts bootanim is the upstream
question now. None of these change the guest image, kernel, vendor,
CPIO, or DTB.

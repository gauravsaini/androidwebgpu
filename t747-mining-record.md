# T747 mining record — WHAT happens at guest ~1090 s (flights 22–24)

Method: UARTs read as bytes, decoded latin1, split on `\n` only
(grep -n numbering). Guest times interpolated linearly between bracketing
kernel `[t]` lines (same method as t746-mining.py); bootanim / init /
SurfaceFlinger lines below carry EXACT kernel `[t]` values, not
interpolations. Wall timestamps are logcat flush order — non-monotonic
vs line order (f23-505: 13.7 s inversion) — ordering verdicts use the
guest clock only.

## The headline: the ~1090 s actor is NAMED — SurfaceFlinger

SurfaceFlinger issues `ctl.start` for `bootanim`, and init processes it,
0.012–0.161 s before EVERY zygote-signal-9 reap, in all four instances:

| flight | event (reap) | bootanim "starting" | SF ctl.start processed | gap start→reap | gap ctl→reap |
|--------|--------------|---------------------|------------------------|----------------|--------------|
| f22 | 537 @ g=1090.914 (L15094) | L15078 g=1089.634 | L15092 g=1090.822 (SF pid 655) | 1.280 s | 0.092 s |
| f24 | 2009 @ g=1090.410 (L61549) | L61473 g=1089.632 | L61521 g=1090.249 (SF pid 582) | 0.778 s | 0.161 s |
| f23 | 505 @ g=504.272 (L16605) | L16579 g=503.965 | L16603 g=504.259 (SF pid 580) | 0.307 s | 0.012 s |
| f23 | 2001 @ g=952.368 (L57062) | L57036 g=952.069 | L57050 g=952.332 (SF pid 580) | 0.299 s | 0.036 s |

Whole-flight bootanim starts: f22: 2 (g=288.515 pid 713, g=1089.634 pid
2315); f23: 3 (g=75.193 pid 627, g=503.965 pid 1992, g=952.069 pid 4624);
f24: 2 by "starting service" grep (g=536.609 pid 1993, g=1089.632 pid
5159) — PLUS f24's first bootanim pid 630, which PROVABLY RAN
(BootAnimation StartTiming wall 00:01:23.578, exit g=500.146) but whose
"starting service" kernel line is ABSENT from the UART (lost to the
binary DropBox-dump region / flood — KMSG-FLOOD-LOSS note; count the
f24 first start as PROVEN-RAN, line-unlocated).

The FIRST start in each flight is SF's init sequence ("SurfaceFlinger is
starting" / "main thread ready to run. Initializing graphics H/W..."
within seconds). The LATER starts have NO accompanying SF log line in
±15 s (only SELinux audit denials) — SF logs no reason for the restart.
SF's pid is constant per flight (655 f22, 580 f23, 582 f24) — SF never
restarts. SF stops bootanim between starts (`sf_stop_bootanim` values,
ms since boot: f22 967293, 1439793; f23 462372, 664358, 1143426; f24
500211, 726114, 1299766); each stop is followed ~immediately by
bootanim's exit (status 0; init logs the exit within 0.04–0.07 s,
except f22 pid 713: 9.6 s — reaping/flush delay).

### Why SF is the actor but NOT the sender (mechanism gap — NOT a PASS)

- SF runs as uid 1000 (system); the zygote runs as uid 0. A uid-1000
  process cannot kill a uid-0 process (EPERM). bootanim runs as user
  `graphics` — same bar.
- `ctl.start` sends no signal to the zygote. No line shows SF (or
  bootanim, or any actor) sending signal 9 to the zygote.
- The f24 restart at g=536.609 produced NO following zygote event
  (next event 553 s later) — the SF→event link is 4/5 restarts, not
  5/5. SF-start is necessary-but-not-sufficient in these flights.
- SF logs no reason for the restart. WHY SF restarts bootanim at those
  moments is still unknown.

Per the Step 5 verdict contract, naming an actor that merely logs in
the window, without the link showing it IS the sender, is NOT a PASS.
SF is named as the ~1090 s actor; the sender of signal 9 to the zygote
is STILL UNNAMED. The hunt moves from "what happens at ~1090 s"
(answered: SF restarts bootanim) to "why does SF restart bootanim, and
what kills the zygote in the same ~100 ms" — the flight-25 dense tap
is the next evidence.

## Event anatomy (all four — exact kernel [t])

Reap line, then init's group-kill line 0.0004–0.013 s LATER:

- f22: L15094 reap g=1090.913725 → L15095 group-kill g=1090.914595
  (0.00087 s). f23-505: L16605 g=504.271844 → L16606 g=504.272290
  (0.00045 s). f23-2001: L57062 g=952.367554 → L57063 g=952.380236
  (0.01268 s). f24: L61549 g=1090.409872 → L61550 g=1090.410246
  (0.00037 s).
- The group-kill FOLLOWS the reap: it is init's post-mortem cleanup of
  the zygote's process group, not the cause of a death already
  reported. Group-kill REFUTED (5th confirmation incl. this mining).
- `init: Sending signal 9 to service 'zygote'` counts: f22: 1 (L15095,
  post-reap); f23: 2 (L16606, L57063, post-reap); f24: 1 (L61550,
  post-reap). All post-reap cleanup. Init did NOT initiate the death
  (kill-first/reap-second ordering would be required).
- Android-API `Sending signal. PID: N SIG: 9` lines naming the zygote:
  0 in all flights. f22: 3 API lines, all self-kills (2099, 2281,
  2223). f23: 7 API lines, none naming 505/2001 (includes 667's own
  self-kill L17305). f24: 5 API lines, none naming 2009. Self-kill
  REFUTED (5th).
- Kill-verb grep (`Killing `, whole UART): f22: 1 line (L15411, Killing
  1885 by 731, "bg anr"). f23: 20 lines, all routine app/bluetooth/
  phone kills by 667/2118/4778, none the zygote. f24: 10 lines, all
  routine, none the zygote. ActivityManager RULED OUT as the zygote's
  killer.

## Precursor (4/4) and follower (4/4)

- The current system_server's binder is failing 1–3 s BEFORE every
  event: 731 (f22, release 731:886, undelivered transactions,
  transaction failed 29189, g=1087.9–1089.6); 667 (f23-505, binder_alloc
  no vma, undelivered, "process died", from g=501.2); 2118 (f23-2001,
  release 2118:2250 "still active", g=951.089); 2143 (f24, release
  2143:..., binder_alloc no vma, undelivered, g=1088.751–1090.153).
  Symptom or cause is unresolved.
- A system_server death is reported 1.5–55 s AFTER every event: 731
  reported ~1145.27 (f22); 667 reported g=518.219 (f23-505; its NPE was
  at ~502.3, crash file dumped L16212–16248); 2118 SIGSEGV 0xd1008403
  g=953.852 (f23-2001, L57125); 2143 SIGSEGV 0xd1008403 g=1124.395
  (f24). The death REPORT lags the fault; the fault/NPE is near the
  event in the 667/2118 cases.
- Refined sequence in all four cases: system_server binder fails
  (1–3 s before) → SF ctl.start bootanim (0.3–1.3 s before; processed
  0.012–0.161 s before the reap) → zygote dies of signal 9 (sender
  unknown) → system_server death reported (1.5–55 s after). The
  zygote death and the SF restart are BOTH plausibly downstream of the
  system_server's binder failure / death — a common upstream cause —
  but that does not name the zygote's killer.

## Window enumerations

### Flight-22, guest 1080–1100 s (631 lines)

Event 537 L15094 @ g=1090.914; boot offset +46.569 s (boot 1044.345);
nearest wall 23:29:11.205. Categories: logcat-other 478,
composer-graphics 78, kmsg-kernel 25, binder 24, init-service 15,
system_server 8, zygote 2, jobscheduler-alarm-timer 1.
Contents: logcat_streamer audit denials on the system_server_watchdog
DropBox file; 731's watchdog dump activity (libdebuggerd_client dumping
731, g=1083.5–1084.1); fingerprint HAL service 2023 SIGABRT g=1083.534
(L14863, binder:2023_2); zygote forks 2099 g=1085.373; 731's binder
shedding (release 731:886, undelivered transactions, transaction failed
29189) g=1087.9–1089.6; bootanim start g=1089.634; SF ctl.start
processed g=1090.822; event g=1090.914; onrestart block g=1094.4–1097.7
(vdc abort_fuse, power/state FAILED, wake_lock, restart media). The 1
JobScheduler line (L14808) is a "Slow dispatch took 12239ms...
JobSchedulerService$JobHandler" complaint, not a job firing.

### Flight-24, guest 1080–1100 s (3,508 lines — much busier)

Event 2009 L61549 @ g=1090.410; boot offset +588.323 s (boot 502.087);
nearest wall 23:32:54. Categories: logcat-other 3085,
composer-graphics 274, kmsg-kernel 55, binder 48, zygote 23,
init-service 13, system_server 6, process-lifecycle 2, watchdog 1,
lmkd-oom 1, jobscheduler-alarm-timer 0.
Contents: 2009 forks 4138 g=1080.903, 4062 exited signal 9; AM kills
3728 (systemui, "user request after error") g=1082.262; launcher3
(3762) binder-thread crash backtraces g=1083.5–1083.8; launcher3 3939
exited signal 11 (RenderThread SIGSEGV) g=1084.746; WindowState
DeathRecipient.binderDied g=1085.879 (T744 trigger chain starting);
2009 forks 4174/4184, 3728 + 4138 + 3869 exited signal 9; 2143's binder
failing (release 2143:..., binder_alloc no vma, undelivered)
g=1088.751–1090.153; libhwui LatticeOp NonAALatticeOp F/DEBUG line
g=1090.060; bootanim start g=1089.632; SF ctl.start processed
g=1090.249; event g=1090.410; onrestart block g=1093.2–1093.6
(audioserver + cameraserver restarts); 2009 keeps forking after (4374,
4385, 4399…); netd starts g=1098.714, vendor.audio-hal g=1099.464.

### Flight-23, guest 490–520 s (2,322 lines)

Event 505 L16605 @ g=504.272; boot offset +40.253 s (boot 464.019);
wall 23:25:03.856 (before) / 23:25:17.536 (after — 13.7 s inversion,
logcat flush disorder). Contents: 667's binder failing from g=501.2
(binder_alloc no vma, transaction failed 29189, undelivered
transactions, "process died"); 667's system_server_crash file
L16212–16248 (@1699658714930, GateKeeper NPE); idmap2d + mdnsd starts;
bootanim start L16579 g=503.965; SF ctl.start processed L16603
g=504.259; event g=504.272; init restarts zygote fast (2001 @
g=507.097, 2.8 s after); 667 dies g=518.219 (GateKeeper self-kill, 4th
recurrence). 1 jobscheduler-alarm-timer line (L16311,
`ssm.onUnlockingUser-0_...AlarmManagerService` timing line, not a
firing).

### Flight-23, guest 940–970 s (2,808 lines)

Event 2001 L57062 @ g=952.368; boot offset +488.349 s (boot 464.019);
wall 23:32:07.970 / 23:32:45.260. Contents: phone (3828) died, 2001
forking (4310, 4342, 4361, 4410, 4437), launcher3 4190 SIGSEGV
g=948.648, AM kills 4310 (phone, "timeout publishing content
providers") g=949.564, 2118's binder failing (release 2118:2250)
g=951.089, bootanim start L57036 g=952.069, SF ctl.start processed
L57050 g=952.332, 2001 forks 4476 g=952.353 (0.015 s before event),
event g=952.368; 2118 SIGSEGV 0xd1008403 L57125 g=953.852 (~1.5 s after
event, tid 3593); onrestart block g=954.7–955.1 (audioserver,
cameraserver, media restarts); 2 jobscheduler-alarm-timer lines (one is
an AlarmManager "Unrecognized alarm listener" complaint L57553, not a
firing).

## Ruled out (with counts)

- Boot-phase timer: offsets from boot completion are 46.569 s (f22),
  588.323 s (f24), 40.253 s (f23-505), 488.349 s (f23-2001) — no fixed
  offset fits more than one instance. REFUTED on arithmetic alone.
- Wall-clock clustering: events at wall 23:29:11 (f22), 23:25:03
  (f23-505), 23:32:07 (f23-2001), 23:32:54 (f24) — no cluster. The
  pattern follows guest time, not wall time.
- JobScheduler / AlarmManager: 0 firing lines in any event window
  (f22: 1 slow-dispatch complaint; f24: 0 lines; f23 windows: 1 timing
  line + 1 unrecognized-listener complaint). Whole-flight counts: f22
  52, f23 89, f24 87 lines mentioning JobScheduler/AlarmManager — all
  background noise, none in the windows. RULED OUT as the ~1090 s
  actor.
- Display hotplug: 0 hotplug lines in any event window. Whole-flight
  "Display device added" lines (f22 g=320.146, 1241.914; f23 g=124.065,
  569.334, 1030.001; f24 g=122.64, 619.112, 1174.236) come from
  system_server's DisplayDeviceRepository shortly after each new
  system_server starts — they track system_server restarts, not
  display hotplugs. The ShellDragAndDrop "Display added: 0" lines are
  app-level noise. RULED OUT.
- init as the sender: the group-kill line follows the reap in all four
  (0.0004–0.013 s) — post-mortem cleanup, not the cause.
- Android-API sendSignal: 0 lines naming the zygote in any flight
  (see Event anatomy). Self-kill REFUTED 5th time; group-kill REFUTED
  5th time.
- ActivityManager: kill-verb grep finds only routine kills (f22: 1,
  f23: 20, f24: 10 lines), none naming the zygote. RULED OUT.

## The T744 trigger in these windows

The trigger chain sits INSIDE the f24 window: launcher3 RenderThread
death (3939, signal 11, g=1084.746) → binderDied (g=1085.879) → 2143's
binder failing → event (g=1090.410) → 2143 SIGSEGV 0xd1008403
(g=1124.395, 34 s later). The event sits inside the trigger chain's
window in f24, and inside 667's crash-file window in f23-505. Whether
the event is a step in the chain or a fellow traveler is unresolved —
no line names a sender. In f23-2001 the chain's SIGSEGV (2118) fires
1.5 s AFTER the event, so the event precedes the chain's terminal
fault there.

## Open threads for flight-25

1. WHY does SurfaceFlinger restart bootanim at those moments? SF logs
   no reason; no hotplug, no power-mode change, no SF restart in the
   windows. The supervisor's dense ~1090 s tap must capture what the
   UART cannot: the live process list + init service state at 1 s
   intervals across guest 1080–1100 s. (Honest limit, same class as the
   T743 meminfo note: the harness serial is output-only — no monitor,
   no guest-side writer without an image change — so a literal
   /proc/<pid>/status sample of the live zygote is NOT achievable on
   the identical stack. The tap is a dense live window tap, not a
   /proc sample.)
2. The T746 paradox is recorded, NOT resolved here: 2009's fork lines
   after its reap (L61618–L64994) vs the reap at L61549. Possibly
   logcat flush disorder (the f23-505 window shows a 13.7 s wall-time
   inversion); the live tap captured the event in real time. The
   paradox does not change the sender verdict (unnamed).
3. The f24-536.609 bootanim restart with no following event is the
   control case: whatever distinguishes it from the other four
   restarts is part of the answer. Flight-25's tap should watch for a
   bootanim restart WITHOUT an event as well as one with.

## Step 2 verdicts (summary)

- The ~1090 s actor is NAMED: SurfaceFlinger, via ctl.start for
  bootanim (4/4 events, ctl.processed 0.012–0.161 s before the reap).
- The actor is NOT the sender: mechanism gap (uid 1000 vs uid 0,
  EPERM; ctl.start sends no signal; SF logs no kill) + the f24-536.609
  counterexample (4/5 restarts). Does NOT satisfy the Step 5 PASS
  contract.
- The killer of system_server pid 731 is STILL UNNAMED.
- Boot-phase timer REFUTED (arithmetic). Wall-clock REFUTED (no
  cluster). JobScheduler/AlarmManager RULED OUT (0 firings).
  Display hotplug RULED OUT (0 lines). init/API/AM/self/group-kill
  all REFUTED/RULED OUT with exact counts above.
- Strongest remaining precursor: the current system_server's binder
  fails 1–3 s before every event (4/4). Strongest remaining question:
  why SF restarts bootanim, and what kills the zygote in the same
  ~100 ms.

Mining outputs on the box: /tmp/t747-mine-f22.txt (60 lines),
/tmp/t747-mine-f24.txt (104 lines), /tmp/t747-mine-f23.txt (307 lines);
scripts /tmp/t747-mining.py, /tmp/t747-bootanim.py, /tmp/t747-sf.py,
/tmp/t747-final.py. UART relay: /srv/t747-mine/ (stage 1 complete;
stage 2 to Mac flights-archive/ re-run with -r fix, relay2 pid 4784).

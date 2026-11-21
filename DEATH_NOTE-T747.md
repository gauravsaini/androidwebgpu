# DEATH_NOTE-T747.md

## What died

Two things died in T747. First, the ~1090 s hypothesis as a timer: the
zygote-signal-9 event fired at guest 552.622 s in flight-25, and the
dense [1080, 1100] watch captured a quiet window (2,328 lines, no
bootanim, no event, no SF ctl.start). The event follows the bootanim
restart, not the clock. Second, the fifth attempt to name the killer of
system_server pid 731: after a full 1500 s flight with the exclusion
table extended by two more ruled-out senders (SurfaceFlinger, bootanim),
no line in five flights names the sender of signal 9 to the zygote.

## What was learned (the durable gains)

1. SurfaceFlinger IS the ~1090 s actor — 5/5 events preceded by its
   ctl.start for bootanim (0.299–1.280 s from the "starting" line,
   0.012–0.201 s from ctl.processed), 1:1 in flight-25 (one bootanim
   start in 1500 s, one event 0.47 s later). This is the sharpest timing
   lead in the chain's history.
2. SF is NOT the sender (uid 1000 vs uid 0, EPERM; ctl.start sends no
   signal; f24-536.609 counterexample). The mechanism gap is now the
   question, not the timing.
3. The refined sequence in all five cases: system_server binder fails
   (1–3 s before) → SF restarts bootanim → zygote dies of signal 9 →
   system_server death reported (1.5–55 s after). The event and the SF
   restart are plausibly both downstream of the system_server's binder
   failure.
4. The crash-file TIMESTAMP check works: it mechanically confirmed the
   T746 driver correction (670, delta 1.1 s), the T745 667 finding
   (delta 2.8 s), and the 6th GateKeeper recurrence (673, delta 5.0 s),
   and it confirmed 731 has no crash file (f22: 0 in the whole UART).
   Any future "no crash file" claim without this check is void.
5. The T744 trigger can stall mid-chain (flight-25: RenderThread 14× +
   NPE 1, terminal 0xd1008403 0). The fault address stays the stable
   signature when the chain completes.
6. The clock-window watch design is wrong for this hunt: aim the watch
   at the bootanim restart (event-driven), not at a guest-time window.

## What was NOT learned

- WHY SurfaceFlinger restarts bootanim (SF logs no reason; no hotplug,
  no power-mode change, no SF restart in any window).
- WHO sends signal 9 to the zygote (5/5 unnamed in every stream).
- The T746 paradox (2009's fork lines after its reap) — recorded, not
  resolved.

## Reflection (standing rule)

Root cause of the track's failure to pass: the verdict contract demands
a sender with a mechanism chain with no gap, and the evidence
delivered timing without mechanism. The mining was correct to follow
the timing (it produced the sharpest lead yet), but timing alone cannot
close a sender question — the T745 lesson, re-learned. What changes:
the successor must use a NEW evidence source (the QEMU GDB stub on
port 1270, already in the flight command; or disassembly of SF's
startBootAnim callers), not a sixth re-read of the same UART streams.
The UART is exhausted as a sender source — five full flights, zero
sender lines. A sixth flight on the same streams would be motion, not
progress, unless it carries the GDB attach or the event-driven watch.

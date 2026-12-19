\* SPDX-License-Identifier: MIT
\* Copyright (c) 2026 Cua AI, Inc.
---- MODULE desktop_state ----
\* One desktop lane, one admitted target, at most two native sends. Start
\* with the native activation proof (or an armed background guard). A second
\* send can be a new SDK operation, a loop iteration or a caught-error retry.
\* Workers may outlive their caller. Time advances even while native code
\* runs. Expiry revokes permission immediately. Physical cleanup must drain.
EXTENDS Naturals
CONSTANT Mutation
VARIABLES mode, phase, worker, sends, age, idle, cause,
          published, epoch, ticket, focus, menu, priorSafe, painted,
          used, delivered, request, result
clock == <<age, idle>>
lane == <<mode, phase, worker, sends, clock, cause>>
desktop == <<published, epoch, focus, menu, priorSafe, painted>>
audit == <<used, delivered, request, result>>
vars == <<lane, desktop, ticket, audit>>
Open == phase \in {"Ready", "Checked", "Sent"}
Prior == IF mode = "active" THEN "target" ELSE "prior"
BackgroundOwner == focus \in {"target","dialog"}
                   \/ (focus = "redirect" /\ cause # "end")
Owes == focus # Prior /\ priorSafe /\ ~menu
        /\ (mode # "background" \/ BackgroundOwner)
Wall == 3
Gap == 2
Init ==
    /\ mode \in {"active", "borrowed", "background"}
    /\ phase = "Ready" /\ worker = FALSE /\ sends = 0
    /\ age = 0 /\ idle = 0 /\ cause = ""
    /\ published = 0 /\ epoch = 0 /\ ticket = 0
    /\ focus = IF mode = "background" THEN "prior" ELSE "target"
    /\ menu = FALSE /\ priorSafe = TRUE /\ painted = FALSE
    /\ used = "none" /\ delivered = "none" /\ request = 0 /\ result = ""

\* A delivered feeder event, including a transient theft followed by a
\* return. A modal over the *prior* blocks a restore to that prior. A switch
\* to a third app retires the passive guard. During an in-flight request a
\* confirmed programmatic redirect with no intervening user activity can
\* require compensation. Unknown or active users are always "steal".
Publish(e) ==
    /\ phase \in {"Ready","Checked","Sent","Yield","Watching"} /\ published < 2
    /\ e # "redirect" \/ mode = "background"
    /\ published' = published + 1
    /\ epoch' = IF Mutation = "skip_event" THEN epoch ELSE epoch + 1
    /\ focus' = CASE e = "steal" -> "other"
                  [] e = "redirect" -> "redirect"
                  [] e = "modal" -> "dialog"
                  [] e = "target" -> "target"
                  [] OTHER -> focus
    /\ menu' = (e = "menu" \/ (menu /\ e # "dismiss"))
    /\ priorSafe' = (priorSafe /\ e # "closed" /\ ~(e = "modal" /\ mode = "active"))
    /\ LET loss == e \in {"steal","redirect","modal","disconnect","menu"}
                   \/ (e = "target" /\ mode = "background")
       IN /\ cause' = IF cause = "" /\ loss THEN e ELSE cause
          /\ phase' = IF loss /\ ((e = "menu") \/ Mutation # e) THEN "Yield"
                      ELSE IF e = "target" /\ cause # "" /\ Mutation = "retry"
                      THEN "Ready" ELSE phase
    /\ delivered' = IF phase = "Sent" /\ e = "modal" THEN "owned" ELSE delivered
    /\ UNCHANGED <<mode, worker, sends, clock, ticket, painted, used, request, result>>
Damage ==
    /\ Open /\ ~painted /\ painted' = TRUE
    /\ delivered' = IF Mutation = "damage_receipt" THEN "paint" ELSE delivered
    /\ UNCHANGED <<lane, published, epoch, focus, menu, priorSafe, ticket, used, request, result>>

\* Check is a fresh native read. Queuing is deliberately separate from
\* sending. Only a native send resets idle. Neither checks nor paints do.
Check ==
    /\ phase = "Ready" /\ phase' = "Checked" /\ worker' = TRUE
    /\ ticket' = epoch
    /\ UNCHANGED <<mode, sends, clock, cause, desktop, audit>>
Send ==
    /\ phase = "Checked" \/ (phase = "Yield" /\ worker /\ Mutation = "send_after_drop")
    /\ ticket = epoch \/ Mutation = "skip_recheck"
    /\ phase' = (IF phase = "Yield" THEN "Yield" ELSE "Sent") /\ sends' = sends + 1 /\ idle' = 0
    /\ used' = IF phase = "Yield" THEN "revoked" ELSE IF ticket # published THEN "stale" ELSE "fresh"
    /\ UNCHANGED <<mode, worker, age, cause, desktop, ticket, delivered, request, result>>
Refuse ==
    /\ phase = "Checked" /\ ticket # epoch
    /\ phase' = "Yield" /\ cause' = "stale"
    /\ UNCHANGED <<mode, worker, sends, clock, desktop, ticket, audit>>
Drain ==
    /\ worker /\ phase \in {"Sent","Yield"} /\ worker' = FALSE
    /\ phase' = IF phase = "Yield" \/ sends = 2 THEN "Yield" ELSE "Ready"
    /\ UNCHANGED <<mode, sends, clock, cause, desktop, ticket, audit>>
Stop(reason) ==
    /\ Open /\ cause = "" /\ cause' = reason
    /\ phase' = IF Mutation = reason THEN phase
                ELSE IF mode = "background" /\ reason = "end" /\ ~worker /\ sends > 0
                     THEN "Watching" ELSE "Yield"
    /\ UNCHANGED <<mode, worker, sends, clock, desktop, ticket, audit>>
\* A quiet background action can return without occupying the input lane.
\* A new action, user intent or expiry disarms the passive reaction. An
\* already delivered focus loss instead goes through the normal drain.
Retire ==
    /\ phase = "Watching" /\ result' = "retired"
    /\ phase' = IF Mutation = "reuse_guard" THEN "Yield" ELSE "Done"
    /\ UNCHANGED <<mode, worker, sends, clock, cause, desktop, ticket,
                   used, delivered, request>>
Tick ==
    /\ Open /\ mode = "borrowed" /\ age < Wall
    /\ age' = age + 1 /\ idle' = idle + 1
    /\ phase' = IF (age' >= Wall /\ Mutation # "reset_clock")
                   \/ (idle' >= Gap /\ Mutation # "heartbeat")
                THEN "Yield" ELSE phase
    /\ UNCHANGED <<mode, worker, sends, cause, desktop, ticket, audit>>

\* The last worker (including key-up / button-up) hands off to cleanup.
\* In the menu case the application owns focus and the loan ends here.
Cleanup ==
    /\ phase = "Yield" /\ (~worker \/ Mutation = "early_cleanup")
    /\ LET restore == (Owes /\ Mutation # "forget_prior")
                      \/ (menu /\ Mutation = "menu")
                      \/ (~priorSafe /\ Mutation = "unsafe_prior")
                      \/ (mode = "background" /\ focus = "other" /\ Mutation = "foreign")
                      \/ (focus = "redirect" /\ cause = "end" /\ Mutation = "passive_redirect")
       IN /\ phase' = IF restore THEN "Restoring" ELSE "Done"
          /\ request' = epoch
          /\ result' = IF restore THEN "" ELSE "yielded"
    /\ UNCHANGED <<mode, worker, sends, clock, cause, desktop, ticket, used, delivered>>
\* A positive readback or matching focus notification after the request.
\* An unrelated event may precede confirmation. Timeout is never success.
Reply(f) ==
    /\ phase = "Restoring" /\ published < request + 2
    /\ focus' = f /\ published' = published + 1 /\ epoch' = epoch + 1
    /\ phase' = IF f = Prior \/ Mutation = "wrong_event" THEN "Done" ELSE phase
    /\ result' = IF phase' = "Done" THEN "confirmed" ELSE ""
    /\ UNCHANGED <<mode, worker, sends, clock, cause, menu, priorSafe, painted,
                   ticket, used, delivered, request>>
Timeout ==
    /\ phase = "Restoring" /\ phase' = "Done"
    /\ result' = IF Mutation \in {"timeout_success","stale_ack"} THEN "confirmed" ELSE "timeout"
    /\ focus' = IF Mutation = "stale_ack" THEN Prior ELSE focus
    /\ UNCHANGED <<mode, worker, sends, clock, cause, published, epoch, menu, priorSafe,
                   painted, ticket, used, delivered, request>>
\* Only a joined cancellation can give an affirmative stop receipt. The
\* outer transport can disconnect without a receipt. A timeout is unknown.
Acknowledge ==
    /\ cause = "cancel" /\ result # "stopped"
    /\ (phase = "Done" /\ result # "timeout")
       \/ (Mutation = "ack_busy" /\ worker)
    /\ result' = "stopped"
    /\ UNCHANGED <<lane, desktop, ticket, used, delivered, request>>
Done == phase = "Done" /\ UNCHANGED vars
Next == Check \/ Retire \/ Send \/ Refuse \/ Drain \/ Damage \/ Tick
        \/ Stop("cancel") \/ Stop("error") \/ Stop("end")
        \/ (\E e \in {"steal","redirect","target","modal","menu","dismiss","closed","structure","disconnect"} : Publish(e))
        \/ Cleanup \/ Reply(Prior) \/ Reply("other") \/ Timeout \/ Acknowledge \/ Done
Spec == Init /\ [][Next]_vars

MonotoneEpoch == epoch = published
FreshAtSend == used # "stale"
DamageIsNotDelivery == delivered # "paint"
WallBound == Open /\ mode = "borrowed" => age < Wall
IdleBound == Open /\ mode = "borrowed" => idle < Gap
InterruptionLatched == cause # "" => ~Open
NoLateInput == used # "revoked"
DrainBeforeCleanup == phase \in {"Watching","Restoring","Done"} => ~worker
RestoreOwed == result = "yielded" => ~Owes
ProtectMenu == phase = "Restoring" => ~menu
ProtectPrior == phase = "Restoring" => priorSafe
MatchingConfirmation == result = "confirmed" => focus = Prior /\ epoch > request
BackgroundGuard == phase = "Restoring" /\ request = epoch /\ mode = "background" => BackgroundOwner
RetiredGuardIsInert == result = "retired" => phase = "Done"
CancellationDrained == result = "stopped" => phase = "Done" /\ ~worker
====

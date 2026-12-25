------------------------ MODULE SubscriptionFailover ------------------------
(***************************************************************************)
(* One logical client request over a pool of subscriptions whose usage     *)
(* windows run out.  The gateway may switch accounts, hold the request,    *)
(* ask a WebSocket client to replay (close 1012) or answer an error; the   *)
(* client obeys whatever recovery time that error advertises.              *)
(*                                                                         *)
(* `Fixes` selects the design: a name in it turns one gap of the audited   *)
(* code (main@cfb8d15) into the intended behaviour.  AllFixes must satisfy *)
(* every property; removing one name must break the property it maps to    *)
(* (check.py runs that matrix).  README.md maps properties to Rust tests.  *)
(*                                                                         *)
(* Time is a small countdown: 1 tick is within the hold budget             *)
(* (`cooldown_wait_secs`), 2 is a short recovery beyond it, 4 is "5h/7d".  *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets

CONSTANTS
    Acc,          \* accounts of the pool
    Fixes,        \* subset of AllFixes
    Hold,         \* longest total hold of one request, in ticks
    Long          \* largest recovery time, in ticks

AllFixes == {"ws_inc", "final_err", "sse_hold", "cold_pick",
             "scope", "reset_hdr", "usage_poll", "pool_meter"}

ASSUME Fixes \subseteq AllFixes /\ Hold \in Nat /\ Long \in Nat /\ Hold < Long

Models == {"m1", "m2"}   \* the request uses m1; m2 shows the cooldown scope
Req    == "m1"
Fixed(f) == f \in Fixes

VARIABLES
    \* Upstream truth, not visible to the gateway.
    left,       \* [Acc -> 0..Long] ticks until the exhausted window resets, 0 = serves
    credits,    \* [Acc -> BOOLEAN] window is 100% used, purchased credits still serve
    errform,    \* [Acc -> form] how this account words an exhausted-quota error
    flaky,      \* [Acc -> 0..1] transient failures (5xx / connection) still to come
    \* Router belief.
    cool,       \* [Acc -> [Models -> 0..Long]] remaining cooldown
    whyquota,   \* [Acc -> BOOLEAN] the cooldown is a usage limit
    sup,        \* [Acc -> {"yes","unknown","no"}] model support known from memory
    told,       \* [Acc -> BOOLEAN] upstream told the gateway that the window is used up
    full,       \* [Acc -> BOOLEAN] what selection believes about a used-up window
    confirmed,  \* [Acc -> BOOLEAN] a quota refusal with a usable reset was processed
    \* The request.
    phase, tr, pin, tried, held, best, out, wait,
    badpick     \* history: a used-up account was picked over a usable one

upstream == <<credits, errform, sup>>
router   == <<cool, whyquota, told, full, confirmed>>
vars == <<left, credits, errform, flaky, cool, whyquota, sup, told, full,
          confirmed, phase, tr, pin, tried, held, best, out, wait, badpick>>

Forms      == {"body", "header", "credits"}
\* "body": usage_limit_reached with resets_at.  "header": the same code, the reset only in
\* x-codex-*-reset-at.  "credits": insufficient_quota / credit_balance_exhausted / ...
Transports == {"http", "sse", "ws_full", "ws_inc"}
None       == "none"
NoOut      == [kind |-> None, adv |-> 0, meter |-> FALSE]
Kinds      == {None, "ok", "usage_limit", "cooling", "transient", "replay"}

Min(S)    == CHOOSE x \in S : \A y \in S : x <= y
Max2(x,y) == IF x > y THEN x ELSE y

-----------------------------------------------------------------------------
(* Pool views.  An account known not to have the model can never serve it. *)

Eligible    == {a \in Acc : sup[a] # "no"}
Free(a)     == cool[a][Req] = 0
Usable(S)   == {a \in S : Free(a)}
Untried     == Eligible \ tried
\* First recovery of the pool as the router knows it; 0 when an account is usable now.
PoolMin(S)  == Min({cool[a][Req] : a \in S})
\* A request error computed from the pool instead of from one account.
PoolError(S) ==
    LET m == PoolMin(S) IN
    [kind  |-> IF \E a \in S : cool[a][Req] = m /\ whyquota[a]
               THEN "usage_limit" ELSE "cooling",
     adv   |-> m,
     meter |-> FALSE]
Raw(adv) == [kind |-> "usage_limit", adv |-> adv, meter |-> FALSE]
Transient == [kind |-> "transient", adv |-> 0, meter |-> FALSE]
Replay    == [kind |-> "replay", adv |-> 0, meter |-> FALSE]

(* `best`: the remembered raw 429 of one account; 0 = none. *)
FinalPool ==
    IF Fixed("final_err") \/ best = 0 THEN PoolError(Eligible) ELSE Raw(best)
FinalTransient ==
    \* The WS handshake policy keeps the latest error, so only HTTP ranks the 429 higher.
    IF Fixed("final_err") \/ best = 0 \/ tr = "ws_full" THEN Transient ELSE Raw(best)

-----------------------------------------------------------------------------
\* Legal starting states of one account, built directly so TLC never filters a product.
Start0(l, cr, form, fl, c, q, t, cf) ==
    {[left |-> l, credits |-> cr, errform |-> form, flaky |-> fl, cool |-> c,
      whyquota |-> q, told |-> t, confirmed |-> cf, sup |-> s]
        : s \in {"yes", "unknown", "no"}}

AccountStates ==
    \* healthy, possibly cooling for capacity, possibly about to fail once
    UNION {Start0(0, FALSE, "body", fl, c, FALSE, FALSE, FALSE) :
              fl \in 0..1, c \in {0, 1, 2}}
    \* window used up, purchased credits keep serving
    \cup UNION {Start0(0, TRUE, "body", 0, 0, FALSE, t, FALSE) : t \in BOOLEAN}
    \* exhausted, the gateway does not know yet
    \cup UNION {Start0(l, FALSE, form, 0, 0, FALSE, FALSE, FALSE) :
              l \in {1, 2, Long}, form \in Forms}
    \* exhausted, learned from an earlier request
    \cup UNION {Start0(l, FALSE, "body", 0, l, TRUE, TRUE, TRUE) : l \in {2, Long}}

Init ==
    /\ \E s \in [Acc -> AccountStates] :
         /\ left      = [a \in Acc |-> s[a].left]
         /\ credits   = [a \in Acc |-> s[a].credits]
         /\ errform   = [a \in Acc |-> s[a].errform]
         /\ flaky     = [a \in Acc |-> s[a].flaky]
         /\ cool      = [a \in Acc |-> [m \in Models |-> s[a].cool]]
         /\ whyquota  = [a \in Acc |-> s[a].whyquota]
         /\ sup       = [a \in Acc |-> s[a].sup]
         /\ told      = [a \in Acc |-> s[a].told]
         /\ full      = [a \in Acc |-> s[a].told]
         /\ confirmed = [a \in Acc |-> s[a].confirmed]
    /\ phase = "idle"
    /\ tr \in Transports
    /\ pin \in Acc
    /\ sup[pin] # "no"                  \* also: some account can serve the model
    /\ tr # "ws_inc" => pin = CHOOSE a \in Acc : sup[a] # "no"
    /\ tried = {} /\ held = 0 /\ best = 0 /\ out = NoOut /\ wait = 0
    /\ badpick = FALSE

-----------------------------------------------------------------------------
(* Background GET /wham/usage: `limit_reached` may come with a window that *)
(* still reads below 100%.                                                 *)
Poll(a) ==
    /\ phase = "idle" /\ left[a] > 0 /\ ~told[a]
    /\ told' = [told EXCEPT ![a] = TRUE]
    /\ \E pct100 \in BOOLEAN :
         full' = [full EXCEPT ![a] = pct100 \/ Fixed("usage_poll")]
    /\ UNCHANGED <<left, upstream, flaky, cool, whyquota, confirmed, phase, tr, pin,
                   tried, held, best, out, wait, badpick>>

Start ==
    /\ phase = "idle"
    /\ phase' = IF tr = "ws_inc" THEN "admit" ELSE "select"
    /\ UNCHANGED <<left, upstream, flaky, router, tr, pin, tried, held, best, out,
                   wait, badpick>>

Finish(o) == phase' = "done" /\ out' = o

(* An incremental WS turn (`previous_response_id`) lives on one upstream   *)
(* connection: it can run on `pin`, be closed for a replay, or be refused. *)
Admit ==
    /\ phase = "admit"
    /\ UNCHANGED <<left, upstream, flaky, router, tr, pin, tried, held, best, wait, badpick>>
    /\ LET others == Eligible \ {pin}
           known  == {a \in others : sup[a] = "yes"}
           refuse == IF Fixed("ws_inc")
                     THEN IF PoolMin(Eligible) <= Hold THEN Replay
                          ELSE PoolError(Eligible)
                     ELSE IF Usable(known) # {} THEN Replay
                          ELSE PoolError(known \cup {pin})
       IN  IF ~Free(pin) THEN Finish(refuse)
           ELSE IF full[pin] /\ \E a \in Usable(others) : ~full[a]
           THEN Finish(Replay)
           ELSE phase' = "dial" /\ UNCHANGED out

Dialable ==
    LET usable == Usable(Untried)
        proven == {a \in usable : sup[a] = "yes"}
        pool   == IF Fixed("cold_pick") \/ proven = {} THEN usable ELSE proven
        fresh  == {a \in pool : ~full[a]}
        near   == IF fresh = {} THEN pool ELSE fresh
        first  == {a \in near : sup[a] = "yes"}
    IN  IF first = {} THEN near ELSE first

Select ==
    /\ phase = "select"
    /\ UNCHANGED <<left, upstream, flaky, router, tr, tried, held, best, wait>>
    /\ IF Usable(Untried) # {}
       THEN \E a \in Dialable :
              /\ pin' = a /\ phase' = "dial" /\ UNCHANGED out
              /\ badpick' = (badpick \/ (told[a] /\ \E b \in Usable(Untried) : ~told[b]))
       ELSE /\ UNCHANGED <<pin, badpick>>
            /\ IF Untried # {} /\ PoolMin(Untried) <= Hold - held
               THEN phase' = "hold" /\ UNCHANGED out
               ELSE Finish(FinalPool)

(* The router's reaction to an exhausted-quota error of `a`. *)
Learn(a) ==
    LET inStream == tr \in {"sse", "ws_inc", "ws_full"}
        reset == IF errform[a] = "body" \/ Fixed("reset_hdr") THEN left[a] ELSE 1
        scope == IF errform[a] = "credits" /\ ~inStream /\ ~Fixed("scope")
                 THEN {Req} ELSE Models
    IN  /\ cool' = [cool EXCEPT ![a] =
              [m \in Models |-> IF m \in scope THEN Max2(@[m], reset) ELSE @[m]]]
        /\ whyquota' = [whyquota EXCEPT ![a] = TRUE]
        /\ told' = [told EXCEPT ![a] = TRUE]
        /\ full' = [full EXCEPT ![a] = TRUE]
        /\ confirmed' = [confirmed EXCEPT ![a] = TRUE]

DialOk ==
    /\ phase = "dial" /\ flaky[pin] = 0 /\ left[pin] = 0
    /\ LET shown == credits[pin] /\
                    (~Fixed("pool_meter") \/
                     \A b \in Eligible \ {pin} : credits[b] \/ ~Free(b))
       IN  Finish([kind |-> "ok", adv |-> 0, meter |-> shown])
    /\ told' = [told EXCEPT ![pin] = @ \/ credits[pin]]
    /\ full' = [full EXCEPT ![pin] = @ \/ credits[pin]]
    /\ UNCHANGED <<left, upstream, flaky, cool, whyquota, confirmed, tr, pin, tried,
                   held, best, wait, badpick>>

DialQuota ==
    /\ phase = "dial" /\ flaky[pin] = 0 /\ left[pin] > 0
    /\ Learn(pin)
    /\ tried' = tried \cup {pin}
    /\ UNCHANGED <<left, upstream, flaky, tr, pin, held, wait, badpick>>
    /\ IF tr = "ws_inc" THEN Finish(Replay) /\ UNCHANGED best
       ELSE IF tr = "sse"
       THEN \* 200 + usage_limit_reached before any output
            /\ UNCHANGED best
            /\ IF Fixed("sse_hold") \/ Usable(Untried \ {pin}) # {}
               THEN phase' = "select" /\ UNCHANGED out
               ELSE Finish(Raw(left[pin]))
       ELSE phase' = "select" /\ best' = left[pin] /\ UNCHANGED out

DialFlaky ==
    /\ phase = "dial" /\ flaky[pin] > 0
    /\ flaky' = [flaky EXCEPT ![pin] = @ - 1]
    /\ tried' = tried \cup {pin}
    /\ UNCHANGED <<left, upstream, router, tr, pin, held, best, wait, badpick>>
    /\ IF tr # "ws_inc" /\ Usable(Untried \ {pin}) # {}
       THEN phase' = "select" /\ UNCHANGED out
       ELSE Finish(FinalTransient)

-----------------------------------------------------------------------------
Dec(n) == IF n = 0 THEN 0 ELSE n - 1
Elapse ==
    /\ left' = [a \in Acc |-> Dec(left[a])]
    /\ cool' = [a \in Acc |-> [m \in Models |-> Dec(cool[a][m])]]
    /\ LET over(a) == left[a] = 1 IN
         /\ told' = [a \in Acc |-> told[a] /\ ~over(a)]
         /\ full' = [a \in Acc |-> full[a] /\ ~over(a)]
         /\ confirmed' = [a \in Acc |-> confirmed[a] /\ ~over(a)]
    /\ whyquota' = [a \in Acc |-> whyquota[a] /\ cool[a][Req] > 1]
    /\ UNCHANGED <<upstream, flaky>>

HoldTick ==
    /\ phase = "hold" /\ Elapse
    /\ held' = held + 1 /\ phase' = "select"
    /\ UNCHANGED <<tr, pin, tried, best, out, wait, badpick>>

(* The client: success ends it, 1012 reconnects with the full input at     *)
(* once, an error is retried after the advertised recovery (at least 1).   *)
ClientReacts ==
    /\ phase = "done"
    /\ UNCHANGED <<left, upstream, flaky, router, pin, badpick>>
    /\ tried' = {} /\ held' = 0 /\ best' = 0
    /\ tr' = IF tr = "ws_inc" THEN "ws_full" ELSE tr
    /\ out' = NoOut
    /\ CASE out.kind = "ok"     -> phase' = "served" /\ wait' = 0
         [] out.kind = "replay" -> phase' = "select" /\ wait' = 0
         [] OTHER               -> phase' = "backoff" /\ wait' = Max2(out.adv, 1)

Backoff ==
    /\ phase = "backoff" /\ Elapse
    /\ wait' = wait - 1
    /\ phase' = IF wait = 1 THEN "select" ELSE "backoff"
    /\ UNCHANGED <<tr, pin, tried, held, best, out, badpick>>

Served == phase = "served" /\ UNCHANGED vars

Next ==
    \/ \E a \in Acc : Poll(a)
    \/ Start \/ Admit \/ Select
    \/ DialOk \/ DialQuota \/ DialFlaky
    \/ HoldTick \/ ClientReacts \/ Backoff \/ Served

Spec == Init /\ [][Next]_vars /\ WF_vars(Next)

-----------------------------------------------------------------------------
TypeOK ==
    /\ left \in [Acc -> 0..Long] /\ flaky \in [Acc -> 0..1]
    /\ cool \in [Acc -> [Models -> 0..Long]]
    /\ phase \in {"idle", "admit", "select", "dial", "hold", "done", "backoff", "served"}
    /\ tr \in Transports /\ pin \in Acc /\ tried \subseteq Acc
    /\ held \in 0..Hold /\ best \in 0..Long /\ wait \in 0..Long
    /\ out.kind \in Kinds /\ out.adv \in 0..Long /\ out.meter \in BOOLEAN

Done == phase = "done"

(* I1: "usage limit reached" means the pool, not one of its accounts. *)
NoQuotaErrorWhileUsable ==
    Done /\ out.kind = "usage_limit" => Usable(Eligible) = {}

(* I2: the client is never told to stay away longer than the pool needs. *)
RecoveryIsPoolMin ==
    Done /\ out.adv > 0 => out.adv <= PoolMin(Eligible)

(* I3: no refusal while an account not yet tried recovers within the hold budget. *)
NoRefusalWithinHold ==
    Done /\ out.kind \in {"usage_limit", "cooling"} =>
        LET rest == Eligible \ tried IN rest = {} \/ PoolMin(rest) > Hold - held

(* I1+I2 seen from the client: it is not parked while the pool can serve it. *)
ClientNotParked ==
    phase = "backoff" /\ wait > 1 => Usable(Eligible) = {}

(* I4: a confirmed exhausted window cools the whole account until it resets. *)
CooldownCoversQuota ==
    \A a \in Acc : confirmed[a] => \A m \in Models : cool[a][m] >= left[a]

(* I5: selection leaves an account known to be used up while another is usable. *)
PickAvoidsExhausted == ~badpick

(* I6 (pool-level contract, a product decision): a served response shows a  *)
(* used-up window only when no other account has quota.                     *)
MeterIsPoolLevel ==
    Done /\ out.kind = "ok" /\ out.meter =>
        \A b \in Eligible \ {pin} : credits[b] \/ ~Free(b)

(* Liveness: every hold/switch/replay chain ends, and the request is served *)
(* once windows reset, whichever transport it started on.                  *)
EventuallyAnswered == (phase = "select") ~> (phase \in {"done", "served"})
EventuallyServed   == <>(phase = "served")
=============================================================================

# Zero-lag reconciliation — the change→reconcile path is event-driven by default

> **The law (operator, 2026-12-07):** *by default there is absolutely no time
> between when a change happens and pangea-operator begins working on it.*
> A poll anywhere in that path is a typed deviation — a `pending-zero-lag:`
> row naming what is polled and why, never a silent cadence.

Pattern: the reactive nervous system — typed ingest (webhook → event) →
durable bus (NATS JetStream) → a controller-subscriber that converges
desired↔observed. Controllers, not runbooks: the event closes the gap, the
cadence only watches the watch. This doc applies that pattern to
pangea-operator on plo.

## The chain today (measured 2026-12-07, the six-bidama declaration)

```mermaid
flowchart LR
    A[org.yaml commit] -->|push| B[nix pin bump]
    B -->|push| C[sentinela poll<br/>🔴 CADENCE]
    C --> D[rebuild renders CRs<br/>generation bumps]
    D -->|watch — REAL-TIME ✅| E[pangea-operator<br/>reconcile begins]
    E --> F[GitHub repo exists]
```

| Hop | Mechanism | Lag |
|---|---|---|
| declaration → nix pin | agent + push | minutes, by choice |
| nix push → plo deploy | **sentinela polls main** | 🔴 the big chunk |
| deploy → CR generation | rebuild render | minutes |
| generation → operator | watch, generation-filtered | ✅ seconds |
| reconcile → applied | provider API | ✅ seconds |

The operator itself is already live — it stares at a CR that only changes when
a poll upstream ticks. End-to-end measurement in flight: ~1h (the 2026-10-18
figure). **Nothing in the chain needs to be faster except the polls.**

## The design — every poll hop becomes an event hop

```mermaid
flowchart LR
    GH[git push] -->|GitHub App webhook<br/>ALREADY lands on plo| ING[ingest: typed PushEvent<br/>pleme.git.push.<org>.<repo>]
    ING --> BUS[NATS JetStream<br/>durable, debounce window]
    BUS --> TRIG[trigger vigy<br/>render affected leaves<br/>patch CRs]
    TRIG -->|generation bump| OP[pangea-operator watch<br/>fires immediately]
    BUS -->|fast-lane event| SEN[sentinela: control-plane<br/>nodes deploy on event]
```

1. **Ingest (exists, extend).** The GitHub App webhooks already push org events
   to plo (the CI telemetry ingress). Extend the ingress to publish a typed
   `PushEvent` per org push onto JetStream — subject
   `pleme.git.push.<org>.<repo>`. No new GitHub surface; the App is already
   installed fleet-wide.
2. **Transport (exists).** NATS JetStream on plo; `feixe` subject matching so
   the trigger taps exactly the posture-relevant repos.
3. **React (net-new, the one organ to build).** A `defvigy` trigger: consume
   the stream, debounce (ack window folds N pushes into one final-state
   reconcile), render ONLY the affected leaves, patch the CRs. The CR
   generation moves; the operator's existing watch fires. **The operator's
   trust model is untouched** — the event accelerates when the CR learns the
   world, never what the operator does with it.
4. **Fast lane for sentinela.** Control-plane nodes deploy on the nix-push
   event; every other node keeps cadence. The event fires the *plan*; the
   gates still gate — a red eval deploys no faster for being noticed sooner
   (a bad eval pinning a node at an old commit stays exactly that).
5. **Self-clean.** Event retention per enjulho-style policy; the bus prunes.

## Storm safety (named, from receipts)

| Risk | Backstop |
|---|---|
| push flood → reconcile storm | JetStream ack-window debounce: one reconcile of final state |
| trigger racing the operator's session advisory lock | trigger patches CRs only; it never calls the operator — the lock keeps its meaning (self-deadlock receipt stands) |
| webhook delivery failure | JetStream durability + the tick remains as the fallback watchdog, demoted to `pending-zero-lag: fallback-tick` |
| malicious/forged push events | events carry the App's signature; the trigger verifies before rendering |

## Tier honesty

Shipped today: webhook ingress to plo, NATS/Vector transport patterns, the
operator's generation-filtered watch, per-tick HEAD observation
([source-freshness.md](./source-freshness.md) A+B+C). Net-new: the typed
`PushEvent` publication, the `defvigy` trigger with leaf-delta rendering, the
sentinela fast lane. **The destination is seconds-from-push; the design's
claim is only that no hop needs to be a poll.**

## Staged plan

- **Z1** Publish `PushEvent` from the existing webhook ingress onto JetStream
  (typed, signed, retained). Gate: a push to a scratch repo lands on the
  subject within 5 s.
- **Z2** The trigger vigy: render affected leaves → patch CRs. Gate: an
  org.yaml leaf change reaches `generation+1` within 30 s of push.
- **Z3** Sentinela fast lane for control-plane nodes. Gate: nix main push →
  plo switch begun within 60 s, promotion gates unchanged.
- **Z4** Demote every remaining cadence in the path to a typed
  `pending-zero-lag:` row; the tick becomes the watchdog, not the driver.
- **Z5** Fold the alert into atalaia: `ReconcileLag` fires when
  change→reconcile exceeds one minute anywhere on the path — the day the law
  is broken becomes visible the moment it is broken.

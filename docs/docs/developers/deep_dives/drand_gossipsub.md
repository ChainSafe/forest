---
title: Drand over Gossipsub
sidebar_position: 2
---

Forest listens to the `drand` relays over `gossipsub`, verifies every round it receives and caches the ones a block can carry. Block production then reads its rounds from the cache instead of fetching them over HTTP, and block validation skips the signature check for a cached round. HTTP remains the fallback for a cache miss.

Five views, from the outside in: who Forest talks to, what runs inside it, how the network service is put together, when a verdict is decided, and what happens to one gossiped round.

## The overall view

Only the `drand` relays publish rounds. Every other peer on the mesh, Lotus or Forest, forwards the rounds it verifies, so Forest passes rounds on to its peers as well as consuming them.

```mermaid
flowchart TB
  subgraph mesh["Drand GossipSub Mesh<br><i>Carries each quicknet round on a gossipsub topic</i>"]
    direction LR
    relays["Drand Relays<br><i>Publish each round</i>"]
    lotus["Lotus Peers<br><i>Forward the rounds they verify</i>"]
    peers["Forest Peers<br><i>Forward the rounds they verify</i>"]
  end
  http["Drand HTTP API<br><i>Provides rounds on request, the fallback for rounds the cache doesn't have</i>"]
  forest["Forest<br><i>Holds a cache of Drand rounds and answers round lookups from it</i>"]

  mesh -- "Delivers rounds" --> forest
  forest -- "Forwards verified rounds" --> mesh
  forest -- "Fetches a round on a cache miss" --> http

  style peers stroke-dasharray: 5 5
```

## Zoom-in on Forest

Two parts of Forest take part. The network service talks to the mesh and reports every verdict. The beacon's `DrandGossip` service verifies and caches the rounds the service hands it, and sends the verdicts back; the beacon also talks to the HTTP API. Block validation reads the same cache.

```mermaid
flowchart LR
  mesh["Drand GossipSub Mesh<br><i>Drand relays publish the rounds. Lotus peers and eventually other Forest nodes forward them</i>"]
  http["Drand HTTP API<br><i>The fallback for rounds the cache doesn't have</i>"]

  subgraph forest["Forest<br><i>Holds a cache of Drand rounds and answers round lookups from it</i>"]
    direction TB
    libp2p["Libp2p Service<br><i>Subscribes to the drand topic. Receives rounds from the mesh, reports a verdict for each, forwards the accepted ones</i>"]
    beacon["Beacon<br><i>Its gossip service verifies rounds against the Drand public key and caches the verified ones. Fetches over HTTP on a cache miss</i>"]
    libp2p -- "Verify & cache this round" --> beacon
    beacon -- "Verdict" --> libp2p
  end

  mesh -- "Delivers rounds" --> libp2p
  libp2p -- "Forwards accepted rounds" --> mesh
  beacon -- "Fetches a round on a cache miss" --> http
```

## Components of the `libp2p` service

The service touches `DrandGossip` at two points: a bounded channel in, fed by the gossip handler, and the service's own message channel out, carrying the verdict. Everything `drand`-specific lives in `beacon::gossipsub`.

```mermaid
flowchart LR
  mesh["Drand GossipSub Mesh [System]<br><i>Drand relays publish the rounds. Lotus peers and eventually other Forest nodes forward them</i>"]
  beacon["Beacon [Component]<br><i>Verifies rounds against the Drand public key and caches the verified ones. Fetches over HTTP on a cache miss</i>"]

  subgraph libp2p["Libp2p Service [Component]<br><i>Subscribes to the drand topic. Receives rounds from the mesh, reports a verdict for each, forwards the accepted ones</i>"]
    direction TB
    gs["Gossipsub Behaviour<br><i>Keeps the mesh and delivers each message once. Holds a message until a verdict is reported, then forwards or drops it. Scores peers</i>"]
    handler["Gossip event handler<br><i>Dispatches each message by topic. The Drand topic goes to the Drand Gossip queue</i>"]
    gs -- "Gossipsub message goes to the event handler" --> handler
  end

  gossip["Drand Gossip [Component, beacon::gossipsub]<br><i>Runs the cheap checks, verifies against the beacon, records the verdict metric and sends the verdict back</i>"]

  mesh -- "Delivers rounds" --> gs
  handler -- "Round, over a bounded channel" --> gossip
  gossip -- "Verdict, reported by the service loop" --> gs
  gossip -- "Verifies & caches this entry" --> beacon
```

## When the verdict is decided

The `gossipsub` behaviour holds every message until a verdict is reported. A `drand` round is queued for `DrandGossip`, which runs the cheap checks and one BLS verification on its own task and sends the verdict back; a later `select!` iteration reports it. When the queue is full the round is ignored.

```mermaid
flowchart TB
  subgraph gs["Gossipsub Behaviour"]
    direction LR
    rx["Message arrives from a peer"]
    hold["Hold it until a verdict is reported"]
    report["report_message_validation_result"]
    rx --> hold
  end

  subgraph loop["Service Event Loop [select!]"]
    direction LR
    event["Gossip message event<br>[handle_gossip_event]"]
    topic{"Which topic"}
    decode["Decode & emit to chain sync or mpool"]
    offer["Queue it for Drand Gossip<br>[try_send]"]
    verdict["Verdict arrives<br>[GossipVerdict message]"]
    event --> topic
    topic -- "/fil/blocks or /fil/msgs" --> decode
    topic -- "/drand/pubsub/..." --> offer
  end

  subgraph drand["Drand Gossip [beacon::gossipsub task]"]
    direction LR
    run["Next round<br>[run]"]
    checks["Cheap checks"]
    verify["Verify against the beacon"]
    decided["Verdict sent back"]
    run --> checks
    checks --> verify
    checks -- "if an early check fails" --> decided
    verify --> decided
  end

  hold --> event
  offer -- "bounded channel" --> run
  decided -- "network message channel" --> verdict
  verdict --> report
  decode -- "Some(Verdict)" --> report

  style report fill:#fff3bf,stroke:#f0a500
```

## Verdicts

| Verdict | Forwarded | Sender penalised | Used for                                                                   |
| ------- | --------- | ---------------- | -------------------------------------------------------------------------- |
| Accept  | yes       | no               | a round that verifies against the chain's public key and wasn't cached yet |
| Ignore  | no        | no               | anything an honest peer may send that we can't use: stale, duplicate       |
| Reject  | no        | yes              | what no honest peer sends: undecodable payloads, bad or forged signatures  |

Only unchained networks (`quicknet`) are gossiped. As in Lotus there is no time window: a round only has to be newer than the last one accepted, so a slow local clock never loses a round, and a forged one is rejected by its signature.

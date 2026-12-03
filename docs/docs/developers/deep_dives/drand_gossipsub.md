---
title: Drand over Gossipsub
sidebar_position: 2
---

Forest listens to the `drand` relays over `gossipsub`. It verifies and caches the rounds a block can carry and ignores the others. Block production then reads its rounds from the cache instead of fetching them over HTTP, and block validation skips the signature check for a cached round. HTTP remains the fallback for a cache miss.

Five views, from the outside in: who Forest talks to, what runs inside it, how the network service is put together, when a verdict is decided, and what happens to one gossiped round.

## The overall view

Only the `drand` relays publish rounds. Every other peer on the mesh, Lotus or Forest, forwards the rounds it verifies, so Forest passes rounds on to its peers as well as consuming them.

```mermaid
flowchart TB
    subgraph mesh["Drand GossipSub Mesh<br><i>Every peer subscribed to the quicknet topic</i>"]
        direction TB
        relays["Drand Relays<br><i>The only publishers of new rounds</i>"]
        subgraph nodes["Subscribers<br><i>Forward only the rounds they verify</i>"]
            direction LR
            lotus["Lotus Peers<br><i>Keep the verified rounds</i>"]
            forest["Forest<br><i>Verifies and caches only the rounds a block can carry</i>"]
            others["Other Peers<br><i>Any other subscriber</i>"]
            lotus <-- "Forward verified rounds" --> forest
            forest <-- "Forward verified rounds" --> others
        end
        relays -- "Publish each round to the peers connected to them" --> nodes
    end
    http["Drand HTTP API<br><i>Returns any round on request</i>"]
    nodes -- "Forest and Lotus fetch a round on a cache miss" --> http
```

## Zoom-in on Forest

Two parts of Forest take part. The libp2p service talks to the mesh and reports every verdict. The beacon's `DrandGossip` service verifies and caches the rounds a block can carry, ignores the others, and sends the verdicts back; the beacon also talks to the HTTP API. Block validation reads the same cache.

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

The `gossipsub` behaviour holds every message until a verdict is reported. A `drand` round is queued for `DrandGossip`, which runs the cheap checks and, when they pass, one BLS verification on its own task and sends the verdict back. When the queue is full the round is ignored.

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

| Verdict | Forwarded | Sender penalised | Used for                                                                                          |
| ------- | --------- | ---------------- | ------------------------------------------------------------------------------------------------- |
| Accept  | yes       | no               | a round that verifies against the chain's public key and wasn't cached yet                        |
| Ignore  | no        | no               | what an honest peer may send that we can't use: rounds no block can carry, stale ones, duplicates |
| Reject  | no        | yes              | what no honest peer sends: undecodable payloads, bad or forged signatures                         |

Forest only listens to its unchained network (`quicknet`). As in Lotus there is no time window: a round only has to be newer than the last one accepted, so a slow local clock never loses a round, and a forged one is rejected by its signature.

## Connecting to the relays

Receiving rounds only requires being in the libp2p gossipsub mesh of the `drand` topic, where every peer forwards the rounds it verifies. Connecting to the relays is optional.

The relays are listed in the `drand` network config, under `relays`. For `quicknet` the default is `/dnsaddr/api.drand.sh`, `/dnsaddr/api2.drand.sh` and `/dnsaddr/api3.drand.sh`. `FOREST_DRAND_QUICKNET_CONFIG` can override the list.

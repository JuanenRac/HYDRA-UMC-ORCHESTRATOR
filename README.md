<!-- =============================================================================
HYDRA-UMC-ORCHESTRATOR - Mission coordinator
Copyright (C) JuanenRac (Electro Hobby 3D) <electrohobby3d@gmail.com>
GPL-3.0-or-later - see LICENSE
============================================================================= -->

<p align="center">
  <img src="images/HYDRA_UMC_BANNER.svg" alt="HYDRA-UMC-ORCHESTRATOR banner" width="100%">
</p>

# 🕸️ HYDRA-UMC-ORCHESTRATOR

<p align="center">🇺🇸 <b>English</b> | <a href="README_spa.md">🇪🇸 Español</a> | <a href="README_fra.md">🇫🇷 Français</a> | <a href="README_ita.md">🇮🇹 Italiano</a> | <a href="README_deu.md">🇩🇪 Deutsch</a> | <a href="README_zho.md">🇨🇳 简体中文</a> | <a href="README_jpn.md">🇯🇵 日本語</a> | <a href="README_por.md">🇵🇹 Português</a></p>

### 🤖 Distributed Swarm Manager & Multi-Node Coordinator

<p align="center">
  <img src="https://img.shields.io/badge/License-GPL%203.0--or--later-blue.svg" alt="GPL 3.0 or later">
  <img src="https://img.shields.io/badge/Language-Rust-orange.svg" alt="Language">
  <img src="https://img.shields.io/badge/Architecture-Distributed%20Edge-blue.svg" alt="Architecture">
  <img src="https://img.shields.io/badge/Sync-JSON%2FHTTP-yellow.svg" alt="Sync">
  <img src="https://img.shields.io/badge/Tests-363%20passing-2ea44f.svg" alt="Tests">
  <img src="https://img.shields.io/badge/Version-0.3.1-0f6cbd.svg" alt="Version">
  <img src="https://img.shields.io/badge/Maturity-functional-0F6CBD.svg" alt="Maturity">
</p>

---

**Honesty check - what actually runs today:** the mission state machine (`src/mission.rs`: `Mission`/`MissionRegistry`, every `Pending -> Dispatched -> InProgress -> Completed`/`Cancelled`/`Failed` transition, idempotent cancel, node-failure recovery), its own disk persistence (`MissionRegistry::load`/`persist`, `data/missions.json`), the durable pending-remote-close outbox (`src/outbox.rs`), the real HTTP client to HYDRA-UMC-JOB-DISPATCHER (`src/job_dispatcher.rs`), and the plain JSON/HTTP server exposing all of it (`src/server.rs`, `tiny_http`, no async runtime) are real and tested (363 tests, `cargo test`). The `mission-demo` CLI subcommand runs a real end-to-end scenario against that same `MissionRegistry` - not a mock. What is still aspirational: the "Planned internal layers" in section 3 below (API layer, PTP-synced dispatch, fleet health aggregation as a standing service) describe design intent, not code that exists yet; there is no gRPC wiring from this repo to a live JOB-DISPATCHER or NODE-HEALING process, no PATH-PLANNER-3D integration, the push of the mission registry to SWARM-SYNC (`src/swarm_push.rs`, off unless `--swarm-sync-url` is given) has only been tested against a stand-in node, not a live swarm, and no live multi-node fleet has ever run against this binary - `docker-compose.yml` builds and starts the 3 sibling services together, but that has not been exercised against real robot hardware. See `CHANGELOG.md` for exactly what has shipped so far, and the ROADMAP below for what remains open.

---

> **Safety and security status:** this ecosystem is not a certified safety system. There is no hardware E-STOP path, no firmware-enforced limits or interlocks; motion commands have moved real machines only on a 3D printer and a pick and place machine (not on a CNC or a laser), and no stop here is a safety function; firmware images are checked with CRC-32 and an Ed25519 signature, and a release build refuses the published development keys (the URTC bootloaders behind the relay no longer take a shared key: the main board verifies an Ed25519 record against a table of public keys, and an expansion board installs an image only when the main board has confirmed that exact image to it); TLS and mutual TLS are optional and off by default; no custom board has been populated or tested yet. Read the [security baseline](https://github.com/JuanenRac/HYDRA-UMC-DOCS/blob/main/docs/SECURITY_BASELINE.md) and the [threat model](https://github.com/JuanenRac/HYDRA-UMC-DOCS/blob/main/docs/THREAT_MODEL.md) before relying on any statement here for the safety of a person.

---

## 📋 At a glance

| | |
|---|---|
| Version | `0.3.1` |
| Maturity | Functional |
| Tests | 363 (`cargo test`) |
| Stack | Rust / tiny_http / ureq / JSON/HTTP |
| Target | The Raspberry Pi CM5 of a HYDRA-UMC cell |
| On real hardware | Simulated only: tested against emulators, fakes or simulators; no run on real hardware is recorded for this version |

**Jump to:** [Overview](#-overview) · [Architecture](#-architecture) · [Quick start](#-quick-start) · [Testing](#-testing) · [Repository Structure](#-repository-structure) · [Related Projects](#-related-projects)

## 🚦 Project status

Each line is one part of this repository and the light says how far it is today. It is written from what the repository can show (tests, builds, runs), not from what is planned.

🟢 Done and verified · 🟡 Works, with known limits · 🟠 Partly done or not verified yet · 🔴 Not done or not working

| Area | State | What it means here |
|---|---|---|
| Software | 🟡 | Works for its main purpose; the honesty check of this README lists what is still missing |
| Tests | 🟢 | 363 automated tests, run on every change |
| Real hardware | 🟠 | Simulated only: tested against emulators, fakes or simulators; no run on real hardware is recorded for this version |
| Interface and protocols | 🟡 | The routes or messages it offers are documented and tested with a client; not every client has used them yet |
| Integration | 🟠 | Its messages and routes are checked against the shared contracts of the SDK; it has not run together with the real equipment |
| Security | 🟡 | Access control, input limits or signatures are implemented and tested on a computer; nobody outside the project has reviewed them |
| Deployment | 🟡 | Installed as a service on the CM5 test bench with its installer and unit; restarted on every update |
| Operation | 🟡 | Offers /metrics in the Prometheus text format with a health summary once the configuration file enables it (off by default); it is not wired to a monitoring dashboard yet |
| Updates | 🟡 | Updated through HYDRA-UMC-UPDATER (signed trains, backups and rollback tested on a computer) |
| Stop and safety | 🔴 | The stop command exists, but nothing connects it to the equipment or to its source of status yet; a stop has to come from another part of the system |
| Documentation | 🟢 | README in eight languages, checked against the manifest on every change |

## 🎯 Overview

**HYDRA-UMC-ORCHESTRATOR** is the high-level coordination layer of the HYDRA-UMC ecosystem. It is meant to manage multiple HydraNodes (Kinematic Brains, Vision Nodes, and Cognitive Nodes) as a single, unified swarm.

Planned: global mission planning, load balancing across the fleet, and real-time synchronization between robots to prevent physical collisions. Today it tracks missions through a state machine and hands them to JOB-DISPATCHER; it does not synchronise robots, prevent collisions or guarantee any precision.

### Key Features:
* 🧭 **One owner of the assignment:** with `--job-dispatcher-url` configured, JOB-DISPATCHER decides which robot gets a mission and this orchestrator owns the mission itself (its life cycle, close-out and recovery). `POST /missions/:id/dispatch` (a node chosen by hand) is then refused with 409 and points to `POST /missions/:id/auto-dispatch`; without a job-dispatcher the manual dispatch works as before. *(implemented)*
* 📜 **A written contract with the job-dispatcher, checked with both real processes:** `docs/JOB_DISPATCHER_CONTRACT.md` says who owns what (the dispatcher the assignment of work to robots, this orchestrator the mission: its life cycle, its closing and its recovery) and what each side promises the other, step by step. `tools/verify_dispatcher_contract.py` starts the real dispatcher (Go, from its sibling checkout) and the real orchestrator and drives missions through them: a mission is a pending job, a manual dispatch is refused, the dispatcher chooses the robot, complete and fail close the job, and recovering a node takes its work back and fences a late report of the lost attempt. It skips (exit 0) when Go, the dispatcher or the built orchestrator is missing. *(implemented, 23 checks)*
* 🕸️ **Swarm Coordination:** Orchestrates up to 32+ independent robot arms across multiple controllers. *(planned)*
* ⚖️ **Load Balancing:** Automatically assigns missions to the most available or best-equipped robot.
* 🛡️ **Centralized Safety:** Fleet-wide health monitoring *(planned)*; the global stop (`POST /estop`) already exists, see below.
* 📡 **Unified API:** Provides a single entry point for APPs and Studios to interact with the entire factory. *(planned)*
* 🧩 **Real v0 - Mission State Machine:** `mission.rs` tracks every mission through `Pending -> Dispatched -> InProgress -> Completed` (plus `Cancelled`/`Failed` terminal states), with idempotent cancellation and real recovery when a node is reported unreachable/invalid - see `mission-demo` below. Pure in-memory logic - no live JOB-DISPATCHER/NODE-HEALING gRPC peer needed to run or test it.
* 🧱 **Safe by default, and a late report cannot overwrite a handover (v0):** the API listens on `127.0.0.1:8114` unless told otherwise; another address needs a bearer token (`--token` / `ORCHESTRATOR_TOKEN`; every route but `GET /health` then demands it) or an explicit `--allow-anonymous`, and request bodies over 64 KB are refused with `413`. Every dispatch bumps the mission's `attempt`; a `start`/`complete`/`fail` that carries a stale `attempt` (or the name of a node that no longer holds the mission) is refused with `409` without touching the mission, so a node that was declared unavailable and comes back from a network partition cannot overwrite the node the mission was handed to (`--require-attempt` makes the field mandatory). The mission registry and the outbox are forced to disk before they replace the previous file, the shipped systemd unit now gives the process a writable state directory (before, `ProtectSystem=strict` made the default `data` directory read-only and nothing survived a restart), and `docker-compose.yml` now starts real services (`serve` commands, health checks, required tokens, pinned images, only the orchestrator published and only on the host loopback). *(implemented)*
* 🔭 **Readable operation (optional):** `GET /stats` also shows how old the oldest unconfirmed close is (`oldestPendingCloseAgeSeconds`) and the last success and failure of the calls to JOB-DISPATCHER; `--log-format json` writes one JSON object per log line; `--keep-finished N` forgets the oldest finished missions whose close was confirmed, so `missions.json` does not grow for ever; the file carries a `schema_version` and one written by a newer version is refused; a close tells JOB-DISPATCHER which attempt it is closing. All off or unchanged by default. *(implemented)*
* 🔐 **Leases for the healer and a replicated registry (optional):** `POST /leases/{name}/acquire|renew|release` keeps a lease per cell (`healer-of-<cell>`) with a token that only goes up, and a recovery request is accepted only from the holder (`--require-healer-lease` refuses every other one); `--swarm-sync-url` pushes the records of `GET /replica` to HYDRA-UMC-SWARM-SYNC every few seconds so a second orchestrator can take the registry over. Not tried with two machines.
* 🛑 **Global stop, always available:** `POST /estop` (an operator or an administrator, no confirmation) engages a latch before anything else, forwards the stop to HYDRA-UMC-SERVER (`/api/stop-all`) and lists the missions that were moving. Repeating it changes nothing, every stop and release goes to an audit file, the latch survives a restart (a saved state that cannot be read counts as engaged) and only `POST /estop/release` by an administrator ends it. While it is engaged, dispatching, auto-dispatching and starting a mission answer `423`; closing a mission stays possible. It is software: the controller and the actuator keep the last word.
* 📥 **Signed events of the job dispatcher (off by default):** with the `job_events` section of the configuration file, `POST /events/job-dispatcher` takes the events of HYDRA-UMC-JOB-DISPATCHER (HMAC-SHA256 over the timestamp and the body, secret from an environment variable, limited clock skew, constant-time comparison): an `assigned` event moves a pending mission to dispatched, so an assignment made by a pass nobody here asked for is no longer missed; the other types are only counted in `GET /stats`.
* 🩺 **Health service over gRPC (off by default):** with the `health_grpc` section of the configuration file, `Check()` and the streaming `Watch()` of the shared `HealthService` answer on loopback (another address needs a bearer token): OK while the mission registry can be read and the global stop is not engaged, degraded while the stop is engaged, unhealthy when the registry is unusable. Connections and open streams are limited and every stream ends with its client. Tested with a real gRPC client against the real server; never against a live watchdog, a robot or a cell. See [`docs/HEALTH_GRPC.md`](docs/HEALTH_GRPC.md).
* 🪪 **The identity of HYDRA-UMC-SERVER, off by default:** `serve --identity-key-file FILE` (or `ORCHESTRATOR_IDENTITY_KEY_FILE=FILE`) makes the service accept the signed token that the server issues at login, next to its own token: a viewer may read but not change, and a request with no credential is refused even on loopback. Without the switch nothing changes.

## 🧩 Role in HYDRA-UMC

**HYDRA-UMC-ORCHESTRATOR** is the mission coordinator: a Rust service that tracks missions in a state machine, hands them to `HYDRA-UMC-JOB-DISPATCHER` and takes the missions back when `HYDRA-UMC-NODE-HEALING` reports a node as unreachable. It does not synchronise robots or prevent collisions.

> **Platform:** where this README says CM5, it means the pilot bench that runs today; the target platform of HYDRA-UMC is an NVIDIA Jetson Orin NX 16 GB, a design that has not been built or tested.

## 🏛️ Architecture

<p align="center">
  <img src="images/architecture.svg" alt="HYDRA-UMC-ORCHESTRATOR architecture" width="100%">
</p>

<details>
<summary>Text version of the diagram (Mermaid)</summary>

```mermaid
flowchart TB
    API["External API (Studios / Apps)"] --> ORCH["HYDRA-ORCHESTRATOR"]
    ORCH <--> JOB["JOB-DISPATCHER (Mission Queue)"]
    JOB -.-> PATH["PATH-PLANNER-3D (Collision Check)"]
    PATH -.-> SYNC["SWARM-SYNC (PTP Synchronization)"]
    SYNC -.-> NODE1["HydraNode 1 (H757)"]
    SYNC -.-> NODE2["HydraNode 2 (H757)"]
    HEAL["NODE-HEALING (Failover)"] --> ORCH
```

</details>

### ORCHESTRATION ARCHITECTURE

> Solid arrows exist today (the HTTP API, JOB-DISPATCHER, and NODE-HEALING calling `POST /nodes/:node/recover`). Dotted arrows are planned, not implemented: no code calls PATH-PLANNER-3D or SWARM-SYNC.

### ARCHITECTURE & DESIGN DECISIONS

> The internal layers below are the planned design for the logic that will
> sit behind this entry point - see "🔧 BUILD & RUN" further down for what
> actually runs today: a real, pure in-memory mission state machine
> (`mission.rs`), still without any live network peer to talk to.

**Planned internal layers**, to be built out incrementally on top of the
real state machine that already exists:
* **API layer** — receives high-level mission requests from Studios/Apps
  and translates them into fleet-level actions.
* **Mission queue integration** — real now, not planned: hands accepted
  missions off to JOB-DISPATCHER over the same real HTTP/JSON transport
  `server.rs` itself uses (`src/job_dispatcher.rs`'s own `submit_job`/
  `close_job`/`requeue_job`/`run_dispatch`, wired into every real
  mission-lifecycle handler), and tracks their lifecycle across the
  fleet using the real `Mission`/`MissionRegistry` state machine in
  `mission.rs`, durable across a real process restart (`--data-dir`,
  `data/missions.json` by default - a mission reloaded mid-flight
  becomes `Unknown`: with Job-Dispatcher configured the robot it names keeps it,
  otherwise it is requeued to `Pending`; it is never silently assumed complete). This layer never used gRPC and was never planned to -
  `proto/hydra_common.proto`'s own shared `HealthService` contract is a
  separate concern (HYDRA-UMC-NODE-HEALING's own real fleet-health
  probe), not this repo's own JOB-DISPATCHER hand-off.
* **PTP-synced dispatch** — coordinates timing with SWARM-SYNC so multiple
  robots executing the same mission stay collision-free per
  PATH-PLANNER-3D's checks.
* **Fleet health aggregation** — consumes NODE-HEALING's per-node signals
  into a single fleet-wide view and calls `MissionRegistry::recover_node_unavailable()`
  (already real) once each signal arrives; this is also the path a global
  E-STOP would travel through to reach every node at once.

### Why Rust for this specific service
This process is the one with the most authority over the fleet: it is what
would issue a global E-STOP and arbitrate which robot gets which mission.
That role needs deterministic, low-latency coordination — no garbage
collector pauses that could delay a safety-critical stop — and
compile-time memory/type safety, since a crash or a data race here does
not stay local: it can leave the whole swarm without its coordinator
mid-mission. Two of this orchestrator's own children (JOB-DISPATCHER,
NODE-HEALING) use Go instead, a good fit for their simpler, more isolated
jobs; it is not the trade-off this particular "brain" process needs.

### Design decisions
* **Only process with a family-wide `docker-compose.yml`.** As the
  integration parent of SWARM-SYNC, PATH-PLANNER-3D, JOB-DISPATCHER and
  NODE-HEALING, this repository is the natural place to describe how the
  whole family runs together — each child's own repo stays focused on
  itself.
* **Exposes a "Unified API" for Apps/Studios.** Rather than every client
  (mobile apps, desktop Studios) talking to 4 separate child services
  directly, they talk to one stable entry point here, which stays free to
  route to whichever child implementation changes underneath it.
* **Why `cancel()` is idempotent instead of erroring on an already-cancelled mission.** A cancel request can legitimately arrive twice - a client retrying after a dropped response, an operator clicking cancel again before seeing confirmation. Treating the second call as a success (`AlreadyCancelled`, not an error) means the caller never has to distinguish "my cancel worked" from "someone else's cancel already worked" - both are the same good outcome. Cancelling a `Completed`/`Failed` mission is still refused: that is a genuinely different, non-idempotent situation (undoing finished work), not a retry.
* **Why node-failure recovery requeues to `Pending` instead of failing the mission outright.** A node reporting `UNREACHABLE` might be mid-restart rather than permanently gone (see `HYDRA-UMC-NODE-HEALING`'s own bounded-retry logic, which already absorbs transient blips before ever reporting a node down at all) - so a mission caught on that node gets a fresh shot at a different node via `Pending`, rather than being marked `Failed` on the first sign of trouble. `fail()` still exists for when redispatch genuinely runs out of options.

For every real `mission-demo`/CLI example (captured from an actual built binary), see [`docs/CLI_REFERENCE.md`](docs/CLI_REFERENCE.md). For the shared `hydra.common.v1` gRPC contract itself - what it defines, why it lives in this repo, and how each language generates its own bindings from it - see [`proto/README.md`](proto/README.md).

**Missions from an Operation.** `POST /missions` also takes the common Operation of the SDK (a body with `operation_id`), which is what the semantic planner hands over: the id of the operation is the id of the mission, and the `priority`, `required_tool`, `location` and `depends_on` of its `params` are the ones of the job. Only an operation in the state `received` is taken, and posting the same operation again is the same mission.

## 🖼️ Screenshots

Captured on a test bench with made-up sample data and no real installation behind them.

<p align="center">
  <img src="images/screenshots/mission.png" alt="Mission recovery demo" width="100%">
</p>

<p align="center"><em>`mission-demo` shows missions being dispatched and put back in the queue when a node stops answering.</em></p>

## 🚀 Quick start

Requires the stable Rust toolchain (edition 2021) with `cargo`.

```bash
./build.sh             # Linux, macOS (build.bat on Windows)
./run.sh mission-demo  # a real scenario of the mission state machine
cargo test
```

## 🧪 Testing

363 automated tests run with `cargo test`. They need no hardware and nothing outside this machine.

The CI runs `HYDRA_UMC_CI=1 python tools/ci_validate.py`, which checks the manifest, the documents, the eight READMEs and the pictures.

## 🏗️ Build & Release

Bare invocation stays a minimal skeleton (prints identity, exits 0); the
real mission state machine is exercisable today via `mission-demo`.

```bash
# Windows
build.bat
run.bat
run.bat mission-demo

# Linux / macOS
./build.sh
./run.sh
./run.sh mission-demo
```

`build.sh`/`build.bat` never change the version (only `python tools/hydra_project_tool.py bump` raises it) and then run `cargo build --release`.
`run.sh`/`run.bat` execute the resulting binary directly.

`mission-demo` runs a real scenario end-to-end against `mission.rs`'s
`MissionRegistry` and prints every real transition:

```text
[orchestrator] mission-1: dispatched -> InProgress(node=node-a)
[orchestrator] mission-2: dispatched -> Dispatched(node=node-a)
[orchestrator] mission-3: dispatched -> InProgress(node=node-b)
[orchestrator] node-a reported UNREACHABLE by NODE-HEALING - recovering its missions
[orchestrator] mission-1: requeued -> Pending
[orchestrator] mission-2: requeued -> Pending
[orchestrator] mission-3: unaffected (different node) -> InProgress(node=node-b)
[orchestrator] mission-2: cancel() -> Cancelled -> Cancelled
[orchestrator] mission-2: cancel() again (idempotent) -> AlreadyCancelled -> Cancelled
[orchestrator] mission-3: complete() -> Completed(node=node-b)
[orchestrator] mission-4: fail() -> Failed(no healthy node accepted redispatch after 3 attempts)
[orchestrator] final registry state:
  mission-1: Pending (terminal=false)
  mission-2: Cancelled (terminal=true)
  mission-3: Completed(node=node-b) (terminal=true)
  mission-4: Failed(no healthy node accepted redispatch after 3 attempts) (terminal=true)
```

```bash
cargo test   # 363 tests: mission.rs's transitions/invalid-transition
             # rejections/idempotent cancel/node-failure recovery, plus
             # outbox.rs's crash-safe persistence, job_dispatcher.rs's
             # real HTTP client, and server.rs's HTTP handlers
```

As the ecosystem's integration parent, this repo also ships a real
`docker-compose.yml` that builds and runs itself together with its 3
children (SWARM-SYNC, JOB-DISPATCHER, NODE-HEALING; PATH-PLANNER-3D, a command-line tool, stays behind the `tools` profile),
checked out as sibling folders:

```bash
docker compose up --build
```

## 📂 Repository Structure

<p align="center">
  <img src="images/repository-structure.svg" alt="Repository structure of HYDRA-UMC-ORCHESTRATOR" width="100%">
</p>

<details>
<summary>Text version of the tree</summary>

```text
HYDRA-UMC-ORCHESTRATOR/
├── tools/                              source code
│   ├── build_test.py                   Non-versioning build/compile check
│   ├── ci_validate.py                  Manifest/CHANGELOG/docs validation used by CI
│   ├── verify_dispatcher_contract.py   Runs the real job-dispatcher and the real orchestrator against each other and checks the contract
│   ├── verify_compose.py               Static checks of docker-compose.yml (commands, pinned images, loopback ports, required tokens)
│   ├── _doc_policy.py                  Documentation rules shared by the family (a copy of HYDRA-UMC-SDK's, kept in sync)
│   ├── _readme_parity.py               Check that the eight READMEs share one structure (a copy of HYDRA-UMC-SDK's, kept in sync)
│   └── hydra_project_tool.py           The same commands in every repository: validate, test, ci, version, status, bump
├── src/                                source code
├── proto/                              Shared gRPC contract for node-to-node traffic
├── docs/                               Documentation and architecture guides
├── images/                             README banner and screenshots
├── tests/                              cli_modes.rs: the identity banner, the mission demo transcript and the fatal start-up refusals of serve
├── vendor/                             tiny_http with limits on what a client can make it hold
├── systemd/                            service unit
├── .github/                            CI workflow and issue templates
├── Cargo.toml                          Rust package manifest (name, version, deps)
├── build.rs                            Build script: generates the gRPC bindings of the shared contract
├── bump_version.py                     explicit version bump
├── bump_manifest_version.py            Syncs hydra-umc.project.json's version to the native one (--sync)
├── docker-compose.yml                  Integrates this repo with its 3 real children
├── nodes.compose.json                  Node registry NODE-HEALING uses inside the compose stack
├── .env.example                        Tokens the compose stack requires (copy to .env)
├── CHANGELOG.md                        what changed in each version
├── build-test.sh                       non-mutating build check
├── build.sh                            builds and checks; never changes the version
├── hydra-umc.project.json              manifest: version, maturity, family
├── run.sh                              starts the program
└── test.sh                             runs the tests
```

</details>

## 🗺️ Roadmap & Known limits

**Known limits today**

* **Phase 1:** Deterministic swarm synchronization over TSN and sub-ms jitter reduction.
* **Phase 2:** 3D Path planning with dynamic obstacle avoidance in multi-robot cells.
* **Phase 3:** Multi-robot job dispatching optimization using real-time resource availability.
* **Phase 4:** High-availability failover cluster implementation and heterogeneous robot support.

## 🌍 Languages

This README and the documents of the repository exist in eight languages: English, Spanish, German, French, Italian, Japanese, Chinese and Portuguese (Portugal). They are written together and checked in the CI so that the eight files have the same sections and the same links. This repository has no screen or message catalogue of its own, so there are no interface strings to translate.

## 🔗 Related Projects

This project is part of the HYDRA-UMC robotics ecosystem by the same author (JuanenRac / Electro Hobby 3D). Worth knowing about, since a request might actually be about one of these rather than this repository.

**Child Projects** — each one is a service this orchestrator coordinates or feeds directly
- **[HYDRA-UMC-SWARM-SYNC](https://github.com/JuanenRac/HYDRA-UMC-SWARM-SYNC)** — real CRDT LWW-Element-Map state sync, property-tested for multi-cell convergence.
- **[HYDRA-UMC-PATH-PLANNER-3D](https://github.com/JuanenRac/HYDRA-UMC-PATH-PLANNER-3D)** — real RRT-based 3D path planner with real obstacle/workspace collision validation.
- **[HYDRA-UMC-JOB-DISPATCHER](https://github.com/JuanenRac/HYDRA-UMC-JOB-DISPATCHER)** — real priority-based job queue with deduplication, over a real HTTP API.
- **[HYDRA-UMC-NODE-HEALING](https://github.com/JuanenRac/HYDRA-UMC-NODE-HEALING)** — real gRPC-based fleet health watchdog with retry/backoff and identity-mismatch detection.

**Directly Related**
- **[HYDRA-UMC-SERVER](https://github.com/JuanenRac/HYDRA-UMC-SERVER)** — the real headless backend (REST/WebSocket) every control client actually talks to; this orchestrator coordinates multiple instances of it.
- **[HYDRA-UMC-COGNITIVE-NODE](https://github.com/JuanenRac/HYDRA-UMC-COGNITIVE-NODE)** — integration hub for the Hailo-10 cognitive pipeline (LLM/VLA/voice orchestration); it receives mission-level orders from here.
- **[HYDRA-UMC-SUITE](https://github.com/JuanenRac/HYDRA-UMC-SUITE)** — desktop (PySide6) swarm command center for multiple servers at once, packaged as a standalone executable; the swarm command center this orchestrator backs.

**Also Part of the Ecosystem**

*Core Hardware & Platform*
- **[HYDRA-UMC](https://github.com/JuanenRac/HYDRA-UMC)** — the robot-arm motherboard design: NVIDIA Jetson Orin NX host + dual-core STM32H757 (the CM5 stays as the pilot bench), meant to orchestrate up to 8 tool arms over CAN-OTA/SPI-OTA (firmware at an early stage; no populated board yet).
- **[HYDRA-UMC-OS](https://github.com/JuanenRac/HYDRA-UMC-OS)** — reproducible Raspberry Pi OS product layer for the CM5: read-only agent, validated config/profiles, WiFi first-contact provisioning.
- **[HYDRA-UMC-SDK](https://github.com/JuanenRac/HYDRA-UMC-SDK)** — the shared JSON-Schema contract and software job-gate boundary every bridge validates its commands against (not a certified safety function).
- **[HYDRA-UMC-CONNECTOR-HUB](https://github.com/JuanenRac/HYDRA-UMC-CONNECTOR-HUB)** — declarative adapter-manifest registry and validator for external-machine connectors; extends the SDK's own contract idea to external machines without replacing the industrial-gateway projects.

*Core Backend & Clients*
- **[HYDRA-UMC-STUDIO](https://github.com/JuanenRac/HYDRA-UMC-STUDIO)** — web control dashboard with real-time multi-robot 3D visualization.
- **[HYDRA-UMC-ANDROID-CONTROL](https://github.com/JuanenRac/HYDRA-UMC-ANDROID-CONTROL)** — native Android control app with biometric login and a paired Wear OS companion.
- **[HYDRA-UMC-IOS-CONTROL](https://github.com/JuanenRac/HYDRA-UMC-IOS-CONTROL)** — iOS/iPadOS control app (SwiftUI) with real-time WebSocket sync.
- **[HYDRA-UMC-DSI](https://github.com/JuanenRac/HYDRA-UMC-DSI)** — native touch UI for the onboard 7" DSI touchscreen, embedded on the CM5 itself.
- **[HYDRA-UMC-EDITOR-URDF](https://github.com/JuanenRac/HYDRA-UMC-EDITOR-URDF)** — desktop graphical URDF creator/editor that pushes finished models into STUDIO's own catalog.
- **[HYDRA-UMC-EDITOR-STL](https://github.com/JuanenRac/HYDRA-UMC-EDITOR-STL)** — desktop STL model editor, transforming/replacing/removing/adding real parts in the same model catalog HYDRA-UMC-EDITOR-URDF also edits.
- **[HYDRA-UMC-BRIDGE-AMR](https://github.com/JuanenRac/HYDRA-UMC-BRIDGE-AMR)** — coordination boundary for AGV/AMR fleets via a VDA 5050 MQTT publisher (tested against an emulated fleet only).
- **[HYDRA-UMC-BRIDGE-CNC](https://github.com/JuanenRac/HYDRA-UMC-BRIDGE-CNC)** — high-level CNC-cell coordinator with GRBL status/control-byte access (tested against an emulator only).
- **[HYDRA-UMC-BRIDGE-DROIDS](https://github.com/JuanenRac/HYDRA-UMC-BRIDGE-DROIDS)** — coordination boundary for legged/humanoid droids, with a Boston Dynamics Spot command sender (tested against an emulator only).
- **[HYDRA-UMC-BRIDGE-LASER](https://github.com/JuanenRac/HYDRA-UMC-BRIDGE-LASER)** — laser-cell coordinator reading 3 key/enclosure/interlock GPIO signals (tested against a fake chip only; it cannot arm or fire a laser).
- **[HYDRA-UMC-BRIDGE-OPENPNP](https://github.com/JuanenRac/HYDRA-UMC-BRIDGE-OPENPNP)** — safe high-level board-flow coordinator for OpenPnP pick-and-place.
- **[HYDRA-UMC-BRIDGE-PRINTER3D](https://github.com/JuanenRac/HYDRA-UMC-BRIDGE-PRINTER3D)** — safe coordination boundary for Moonraker/Klipper 3D printers, with real gated job commands.
- **[HYDRA-UMC-BRIDGE-ROS2](https://github.com/JuanenRac/HYDRA-UMC-BRIDGE-ROS2)** — coordinator with a lazily imported rclpy ROS 2 transport (not yet run against a ROS 2 installation).
- **[HYDRA-UMC-BRIDGE-UAV](https://github.com/JuanenRac/HYDRA-UMC-BRIDGE-UAV)** — coordination boundary for camera-equipped UAVs, with a MAVLink command sender (tested against an emulator only).

*URTC Tool Platform*
- **[URTC](https://github.com/JuanenRac/URTC)** — firmware for the physical Universal Robot Tool Controller PCB, 25+ tool profiles over CAN bus.
- **[URTC-FLASHER](https://github.com/JuanenRac/URTC-FLASHER)** — desktop GUI flashing tool for URTC boards, CAN-OTA plus full-chip SWD/JTAG.
- **[URTC-TESTER](https://github.com/JuanenRac/URTC-TESTER)** — desktop live CAN-bus diagnostic tool for URTC boards, one panel per tool profile.
- **[URTC-WEB-STUDIO](https://github.com/JuanenRac/URTC-WEB-STUDIO)** — browser-based alternative to URTC-TESTER via the Web Serial API, no local install needed.
- **[URTC-GATEWAY](https://github.com/JuanenRac/URTC-GATEWAY)** — gateway in front of the URTC CAN bus: an allowed list of identifiers, a rate limit and a session key; software tested on a computer, not yet on a real bus.

*Vision AI Node (Hailo-8)*
- **[HYDRA-UMC-VISION-NODE](https://github.com/JuanenRac/HYDRA-UMC-VISION-NODE)** — integration hub for the Hailo-8 vision pipeline, with a real per-stage hardware-readiness check.
- **[HYDRA-UMC-DETECTION-HEF](https://github.com/JuanenRac/HYDRA-UMC-DETECTION-HEF)** — real compiled-model registry with Hailo-architecture/checksum safe-load verification.
- **[HYDRA-UMC-VISION-STREAMER](https://github.com/JuanenRac/HYDRA-UMC-VISION-STREAMER)** — real GStreamer pipeline + MediaMTX config generator with a real HailoRT integration boundary.
- **[HYDRA-UMC-VISUAL-SERVOING-API](https://github.com/JuanenRac/HYDRA-UMC-VISUAL-SERVOING-API)** — Position-Based Visual Servoing correction law with authorisation gated on the zone state; no camera pose estimation yet.
- **[HYDRA-UMC-SAFETY-ZONES](https://github.com/JuanenRac/HYDRA-UMC-SAFETY-ZONES)** — v0 zone-breach, calibration-freshness and E-STOP-request logic that takes object positions from a file; no detector feeds it and no physical E-STOP is wired to it yet.

*Cognitive AI Node (Hailo-10)*
- **[HYDRA-UMC-VLA-ENGINE](https://github.com/JuanenRac/HYDRA-UMC-VLA-ENGINE)** — real action-token encoding/decoding and trajectory generation for a Vision-Language-Action model.
- **[HYDRA-UMC-VOICE-UI](https://github.com/JuanenRac/HYDRA-UMC-VOICE-UI)** — real voice front-end (VAD + intent parser) with a bounded, confirmation-gated Watch relay.
- **[HYDRA-UMC-SEMANTIC-PLANNER](https://github.com/JuanenRac/HYDRA-UMC-SEMANTIC-PLANNER)** — real rule-based task decomposition and semantic error recovery over MCU error codes.
- **[HYDRA-UMC-DOCS-QA](https://github.com/JuanenRac/HYDRA-UMC-DOCS-QA)** — real stdlib-only TF-IDF document search over this ecosystem's own Markdown docs.
- **[HYDRA-UMC-LOCAL-TECHNICIAN](https://github.com/JuanenRac/HYDRA-UMC-LOCAL-TECHNICIAN)** — local, policy-gated AI maintenance technician for the ecosystem itself - observes, diagnoses and proposes fixes; the two highest risk levels are deliberately not implemented yet.

*Digital Twin & Simulation*
- **[HYDRA-UMC-TWIN](https://github.com/JuanenRac/HYDRA-UMC-TWIN)** — integration hub for the digital-twin engine, with a real version-compatibility sync contract.
- **[HYDRA-UMC-HIL-BRIDGE](https://github.com/JuanenRac/HYDRA-UMC-HIL-BRIDGE)** — hardware-in-the-loop router with a software collision interlock between simulation and real hardware (tested without real hardware).
- **[HYDRA-UMC-PHYSICS-REPLICA](https://github.com/JuanenRac/HYDRA-UMC-PHYSICS-REPLICA)** — real forward kinematics and joint-limit validation over a real URDF subset.
- **[HYDRA-UMC-SYNTHETIC-DATA-GEN](https://github.com/JuanenRac/HYDRA-UMC-SYNTHETIC-DATA-GEN)** — real procedural 2D scene generator with YOLO/COCO annotation export.

*Data & Analytics*
- **[HYDRA-UMC-DATALAKE](https://github.com/JuanenRac/HYDRA-UMC-DATALAKE)** — real sqlite3-backed time-series store with a real ingest/query HTTP API.
- **[HYDRA-UMC-ANOMALY-DETECTOR](https://github.com/JuanenRac/HYDRA-UMC-ANOMALY-DETECTOR)** — real FFT + statistical baseline anomaly detector with drift monitoring.
- **[HYDRA-UMC-PRODUCTION-REPORTS](https://github.com/JuanenRac/HYDRA-UMC-PRODUCTION-REPORTS)** — real OEE/availability calculation over DATALAKE history, with reproducible CSV export.
- **[HYDRA-UMC-TELEMETRY-COLLECTOR](https://github.com/JuanenRac/HYDRA-UMC-TELEMETRY-COLLECTOR)** — real CAN/WebSocket ingestion pipeline into DATALAKE, with sequence deduplication.

*Industrial Gateway*
- **[HYDRA-UMC-GATEWAY-INDUSTRIAL](https://github.com/JuanenRac/HYDRA-UMC-GATEWAY-INDUSTRIAL)** — integration hub relaying to industrial protocols, with a real command allowlist/backpressure layer.
- **[HYDRA-UMC-OPCUA-SERVER](https://github.com/JuanenRac/HYDRA-UMC-OPCUA-SERVER)** — real OPC-UA address space, verified with a real binary-protocol client session.
- **[HYDRA-UMC-MQTT-BROKER](https://github.com/JuanenRac/HYDRA-UMC-MQTT-BROKER)** — real MQTT broker with optional per-client authentication and topic ACLs.
- **[HYDRA-UMC-MTCONNECT-ADAPTER](https://github.com/JuanenRac/HYDRA-UMC-MTCONNECT-ADAPTER)** — real MTConnect `/probe` and `/current` XML endpoints with degraded-mode output.

*Complementary Tools & Ecosystem Operations*
- **[HYDRA-UMC-DASHBOARD-AI](https://github.com/JuanenRac/HYDRA-UMC-DASHBOARD-AI)** — Smart Summaries and Anomaly Highlighting panels over DATALAKE/ANOMALY-DETECTOR, with an honest statistical fallback.
- **[HYDRA-UMC-TOOL-CLI](https://github.com/JuanenRac/HYDRA-UMC-TOOL-CLI)** — fleet CLI with a real, stable exit-code contract, a genuine live client of HYDRA-UMC-SERVER's own API.
- **[HYDRA-UMC-WATCH](https://github.com/JuanenRac/HYDRA-UMC-WATCH)** — WearOS companion app with haptic alert patterns and a paired-phone voice relay (not yet run on a physical watch).
- **[URTC-SMART-RACK](https://github.com/JuanenRac/URTC-SMART-RACK)** — firmware for a board-mounting rack with real tool-ID decoding and Smart Idle pre-heating logic.
- **[URTC-VISION-TOOL](https://github.com/JuanenRac/URTC-VISION-TOOL)** — firmware plus a real Python vision companion for a thermal/RGB inspection tool head.
- **[HYDRA-UMC-UPDATER](https://github.com/JuanenRac/HYDRA-UMC-UPDATER)** — administrative desktop tool that discovers, clones and updates every repo in this ecosystem.
- **[HYDRA-UMC-OS-REBUILDER](https://github.com/JuanenRac/HYDRA-UMC-OS-REBUILDER)** — Windows/Linux desktop tool that builds a ready-to-flash CM5 image pre-loaded with the ecosystem's most current versions, with Raspberry-Pi-Imager-style first-boot Wi-Fi/user/SSH configuration.
- **[HYDRA-UMC-OPS-AGENT](https://github.com/JuanenRac/HYDRA-UMC-OPS-AGENT)** — maintenance-incident coordinator: a low-privilege edge role collects a sanitized inventory/health snapshot, a control-plane role renders it read-only and asks an AI provider to suggest a diagnosis - never applies a patch or deploys anything.
- **[HYDRA-UMC-DEV-SERVER](https://github.com/JuanenRac/HYDRA-UMC-DEV-SERVER)** — reproducible development host (Raspberry Pi 5 / CM5) that stores the ecosystem's source and runs bounded build/test tasks under a durable queue; a dedicated dev role, explicitly not an operational CM5.

## 📚 Documentation

Where to read more:

* [Security baseline of the ecosystem](https://github.com/JuanenRac/HYDRA-UMC-DOCS/blob/main/docs/SECURITY_BASELINE.md)
* [Threat model of the ecosystem](https://github.com/JuanenRac/HYDRA-UMC-DOCS/blob/main/docs/THREAT_MODEL.md)
* [Changelog of this repository](CHANGELOG.md)
* [License of this repository](LICENSE.md)

## 🤝 Contributing & Community

* Before a pull request run `HYDRA_UMC_CI=1 py -3 tools/ci_validate.py` (or `HYDRA_UMC_CI=1 python3 tools/ci_validate.py`): it must print `CI_VALIDATION=PASS`. Do not run `build.sh` or `build.bat` for this check; building is not a check.
* The eight READMEs are written from one source in HYDRA-UMC-DOCS; do not edit them by hand. Change the source and write them again with `tools/make_readmes.py`.
* Do not state in a README what has not run: say "simulated" or "not tried on hardware" where that is the truth.
* See [CONTRIBUTING.md](CONTRIBUTING.md), the [code of conduct](CODE_OF_CONDUCT.md), [SECURITY.md](SECURITY.md) and [SUPPORT.md](SUPPORT.md).

## 👤 AUTHOR

**JuanenRac (Electro Hobby 3D)** · electrohobby3d@gmail.com

## 📜 LICENSE

GPL-3.0-or-later - [LICENSE](LICENSE).

# Changelog

All notable changes to this project are documented here.

## [Unreleased]

### Security

- An operation whose `params.requires_approval` is set becomes a mission only with `params.approval_proof`, signed by the
  planner with the key named by `HYDRA_UMC_RELEASE_KEY_FILE`, for that task and plan, and not expired. With no key
  configured every such operation is refused.

- READMEs: the number of automated tests is the one of the last run on GitHub (371).
- Addresses that start with `https://` are refused at start: this build cannot reach them.

### Fixed

- A stop engaged while a dispatch waits for the network or for the registry is honoured, and what was assigned meanwhile is handed back.
- A signed assignment that arrives during the stop can be sent again after the release.
- With only an administrator token, the stop can be engaged without a credential; releasing still needs it.
- Posting a plan again no longer sends its finished stages to the job-dispatcher.
- `/health` answers `503` and names the fault when the registry is unusable or cannot be written; `POST /missions` says whether it was saved.
- The state of the stop is flushed to disk, and its status says whether it was saved.
- Mission lists are written with the registry free.
- A warning at start when the stop is not forwarded to the server.

### Fixed

- **A request that announces a huge body no longer brings the node down:** above 1 MiB it is answered `413` and the connection closed before the body is read.
- **Slow or stalled connections no longer hold up the stop:** `/estop` and `/health` are served apart from the other routes, a stop engages without waiting for a large body, and a connection that sends or takes nothing for 30 seconds is closed.
- **A mission in doubt after a takeover is no longer put back in the queue by the next start of `serve`:** it stays `Unknown` until Job-Dispatcher names who holds it or a person cancels or fails it.
- **After a restart, a mission in flight stays with the robot Job-Dispatcher says holds it,** so the report of that robot is accepted. While the dispatcher cannot be asked it stays `Unknown`. An `auto-dispatch` whose answer was lost takes the robot already assigned.

## [0.3.2] - Global stop is confirmed only when every robot stopped

### Changed

- The README files in the eight languages state the current number of automated tests, 363.

### Fixed

- **Repeating the global stop sends it again** to the server and to the job dispatcher, also when the previous one was confirmed: they are released on their own side.
- **A stop that arrives while a release is being saved stays engaged,** so nothing is dispatched or started after it.
- **A stop that failed on some robot is no longer reported as confirmed:** the answer of the server is read, the number of robots that did not stop is said and the call is repeated.

### Added

- A screenshot in the README, in the eight languages, from a real run with made-up sample data.

- READMEs: the safety note says which real machines motion commands have moved (a 3D printer and a pick and place machine, not a CNC or a laser).

## [0.3.1] - Camera and grip sensor grasp check (off by default) and start-up tests

### Added

- **Tests of the binary when it starts:** integration tests that start `serve` on a free loopback port and read it over a real socket (the health route as it is configured, a route that does not exist, and the port closed once the node is stopped); no behaviour changes.

- **Tests of the reasons a signed token is refused:** one test gives the exact reason for each defect of the token of the SERVER (malformed parts, a character outside the alphabet, a header or a body that is not an object, the algorithm, the signature, an expiry that is absent, null or already reached, text in the not-before and issued-at claims, the edges that are accepted, no user and no role).

### Changed

- The lock of the shared tools records the current text of `tools/status_lights.py` and `tools/universal_readme_check.py`.
- The name and e-mail of the author are now in the file headers.

- **The grasp step can ask the camera and the grip sensor together (off by default):** with `grasp_verification.camera_and_sensor` set to `true` and both a `camera` block and the settings of the grip sensor (`planner_url`, `datalake_url`, `kind`, `fields`), a grip is `verified` only when the camera sees the part held and the sensor readings, judged by the planner, agree. Either one calling the grip failed fails it, and anything else (no answer, an old frame or reading, a doubt on one side) is `unverified` with `stop`. The answer names the evidence of each side (`camera:...` and `sensor:...` reasons, `camera_...` and `sensor_...` readings). Without the switch a camera mixed with sensor settings still stops the start. Tested with stand-in services and a stand-in camera (evidence: simulator); no real camera, model or gripper sensor has been used, and the check on a real cell is pending.
- **The shared project tool and validator are refreshed:** `doctor` counts a CHANGELOG note written right under the version heading, and the ecosystem release check reports a clear problem when `repositories` is not a list.
- **The README is regenerated from its source:** the iOS app is listed as SwiftUI in the related repositories, in the eight languages.

- **Tests of the configuration the start refuses and a higher coverage floor:** the settings of the grip step are tested for an address that is not http(s), a missing address, a token variable that is not set, a source name that cannot go in a query, a camera mixed with telemetry settings and a camera with no robots, plus a robot with no usable source and a grip time in the future; the job-event section is tested with its secret and its limits on the clock skew, and a configuration file is read from disk. The floor of the line coverage goes from 94.4 to 94.8.

## [0.3.0] - Grip verified by camera and hardening

- **The shared tool lock no longer names the removed workflow:** `tools/shared_tools.lock.json` drops `dashboard-dispatch.yml`, which is not part of the repository any more.

- **No workflow runs on a timer any more:** the scheduled triggers (and the notice sent to the central dashboard, where there was one) are removed, so GitHub Actions only works on the software of this repository when it changes or when a person starts it.

- **A web page can no longer use this service through the browser of its own machine:** with no token configured, a page opened on the same computer could point its domain at 127.0.0.1 (DNS rebinding) and read from and post to the API. While the service listens on loopback with no token, a request whose `Host` or `Origin` header does not name this machine now gets `421`; `HYDRA_UMC_ORCHESTRATOR_ALLOWED_HOSTS` lists other names to accept (comma separated). A service with a token is not affected.
- **The grasp step can take its reading from the camera:** with `grasp_verification.camera` in the configuration file the orchestrator asks the `GET /detections` of the HYDRA-UMC-VISION-NODE that watches the robot and verifies the grip only when the part is seen held with at least `min_confidence` (0.8), in a frame taken after the grip and at most `max_age_ms` old, and the gripper is not also seen empty. No camera for the robot, no answer, an old frame, a low or ambiguous reading or an answer it does not understand is not a verified grip. `tools/grasp_camera_sim.py` plays the camera. Tested with the simulated camera only; no real camera or model has been used.

- **A mission is completed only with a verified grip (on by default, behaviour change):** `POST /missions/{id}/complete` answers `409` until `POST /missions/{id}/grasp-verify` has answered `verified` for the current attempt. With no source of gripper readings configured it fails on the safe side: no mission can be completed, it stays in progress until it is failed or cancelled, and the start logs a warning. Set `grasp_verification.require_for_completion` to `false` in a cell that has no gripper readings. Tests added.
- **A grasp step reads the gripper telemetry of the robot and asks the planner whether the grip worked (off by default):** with `grasp_verification.enabled` in the configuration file, `POST /missions/{id}/grasp-verify` reads from HYDRA-UMC-DATALAKE the readings of the robot that holds the mission, taken after the grip and not older than `max_age_ms`, and sends them to `POST /grasp/verify` of HYDRA-UMC-SEMANTIC-PLANNER. A missing, old or unreadable reading, a service that does not answer or a mission that changed meanwhile is `unverified` with the action `stop`; the step changes no mission and moves nothing. Tested with stand-in services (evidence: simulator).
- **A global stop can also hold the queue of the job dispatcher:** with `estop.hold_dispatcher_url` (and `hold_dispatcher_token_env`) in the configuration file, `POST /estop` asks `POST /dispatch/hold` of HYDRA-UMC-JOB-DISPATCHER at the same time as it calls the server, repeats it until it is confirmed and reports it as `dispatcher`; releasing here releases nothing there. Not set by default. The contract is the fixture of HYDRA-UMC-SDK. Tests added.

## [0.2.9] - Built again with the Rust compiler of the CM5

- **The program installs on the CM5 again:** it is built with Rust 1.85, the compiler of Debian trixie that the installer uses on the device. The gRPC libraries go back to the last release that builds with 1.85 (tonic 0.14.5); the minimum Rust version of the crate is 1.85 again and CI builds and tests with it.

## [0.2.8] - Confirmed global stop, takeover proofs checked and secret files with a byte order mark

- **Key and token files saved with a byte order mark are read:** a file written by an editor of Windows as "UTF-8 with BOM" kept the mark in front of the secret, so the tokens of the server were refused. The mark is dropped now; a file in another encoding (UTF-16) is refused.
- **A global stop the server did not confirm is asked again until it does:** while the latch is engaged and `POST /api/stop-all` has not succeeded, also after a restart, the call is repeated in the background with a wait that doubles from 1 s to 30 s (`estop.retry_server`, on by default; `estop.retry_initial_seconds`, `estop.retry_max_seconds`). `GET /estop` says `server_retry`. Unit tests.
- **A takeover checks its proofs with the job dispatcher, and a job event is taken once:** with a job dispatcher configured, `POST /replica/takeover` counts only the stop proofs the dispatcher also holds (`takeover.verify_with_dispatcher`, on by default; a mission without one stays `Unknown`). A signed event delivered again (same `id` and `attempt`, last 1024) changes nothing, and neither does an assignment of an attempt the mission has left behind. Unit and route tests.
- **The Rust toolchain of the build is 1.88.0, and the gRPC libraries move to their newest patch:** the pinned compiler of the workflows and the minimum Rust version of the crate go from 1.85 to 1.88.
- **The HTTP client library moves to its third major version:** the calls to the job dispatcher, the primary, the swarm-sync node and the server go through one small client layer that keeps what the callers rely on (no proxy from the environment, a connect and a total timeout, a status of 400 or more as an error that still carries its body).

## [0.2.7]

- **The SDK pin and the shared tools are up to date:** the SDK dependency names the newest release tag, and the shared tools are the canonical copies again.
- **Comments describe what the code does, not what it used to do:** four comments in `main.rs`, `outbox.rs` and `server.rs` (and the test notes that go with them) say the present behaviour and the reason for it. Comments only: no behaviour changes.
- **The shared tools and the CI jobs have time limits:** the project tool, the validators and the build test pass a timeout to every child process (`HYDRA_UMC_GIT_TIMEOUT_S`, 120 s by default, and `HYDRA_UMC_COMMAND_TIMEOUT_S`, 3600 s by default; a value that is not a positive number means the default), and the baseline and notify jobs of the workflows carry `timeout-minutes`, so a stuck step ends with a message instead of holding a runner.
- **The push of the mission records to swarm-sync is tested against a stand-in node:** the reading of the newest time of its map (the largest one, zero for an empty or unlabelled map, an error for text that is not JSON, a server error or a node that is not there), the token on the request, a round that sends only what changed, and a refusal that keeps the records for the next round. The floor of the coverage job rises to 94.4 % of the lines.
- **A simulation bench and a coverage floor on CI:** the workflow `Simulation bench` runs `src/simulation_bench.rs`: a simulated primary whose registry keeps changing, whose answers are cut in runs (a partition) and whose records sometimes cannot be read, and simulated robots, some of which never confirm a stop, face the real standby from a fixed seed (40 runs of the timing, 60 of the takeover). The standby acts only after the limit of silent answers in a row and exactly once; a mission that was in flight is requeued with a higher attempt only on the proof of its own robot and otherwise stays `Unknown`; nothing taken over is trusted to be in flight; a mission the standby already held is not touched, a second takeover changes nothing, and a forged record is rejected without stopping the others. The workflow `Coverage` measures the line coverage with `cargo llvm-cov` and fails under a floor. The tests of `tests/serve_refusals.rs` cover the refusals of `serve` for the identity key, the replication to swarm-sync (address, interval, name) and the lease limit. 10 new tests.
- **A table in the configuration file joins the node NODE-HEALING watches with the robot its missions were dispatched to (`node_robots`):** NODE-HEALING dials `POST /nodes/{node}/recover` with the name of the service it watches, while the missions carry the id of the robot the job-dispatcher chose, so in a deployment where the two differ no recovery ever matched a mission. With `"node_robots": {"hydra-umc-bridge-cnc": "arm-1"}` a recovery for that name requeues the missions of `arm-1`, tells the job-dispatcher about `arm-1` and answers `robot` with the id it used. Several nodes may name the same robot, a node that is not in the table is its own robot exactly as before, and an empty name, one over 128 characters or one with control characters stops the start; a misspelt key is still an error. No switch is needed: without the table nothing changes. `config.rs`, `docs/CLI_REFERENCE.md`, four tests.
- **README: the platform statement:** a note says that where the README speaks of the CM5 it means the pilot bench that runs today, and that the target platform of HYDRA-UMC, an NVIDIA Jetson Orin NX 16 GB, is a design that has not been built or tested.
- **The standby can read the proof of a stop from the job-dispatcher (off unless `--dispatcher-url` is given):** `standby --dispatcher-url URL [--dispatcher-token TOKEN]` reads the kept stop acknowledgements (`GET /jobs/stop-acks`) once at the takeover; a mission in flight goes back to pending with a newer attempt only when the same robot acknowledged the same job and attempt, and every other one stays `Unknown`. A list that cannot be read proves nothing. Tested with a fake dispatcher (the request, the token, one fetch for any number of missions, each failure, the takeover with and without proof, the options). Simulation only: evidence is the simulator.
- **A `standby` command runs the decision of the standby orchestrator against a real primary:** `hydra-umc-orchestrator standby --primary-url URL` polls `GET /health` of the primary (with the bearer token of `--primary-token` or `ORCHESTRATOR_PRIMARY_TOKEN` when there is one), keeps the newest readable `GET /replica?owner=NAME` and, after `--misses` silent rounds in a row (3 by default, 1 to 1000, every `--interval-s` seconds, 5 by default), takes the copy into the registry of `--data-dir` once, reports it and exits 0 so that `serve` can be started on the same data. No robot can acknowledge a stop yet, so the stop source proves nothing: every mission that was in flight stays `Unknown` and is not dispatched a second time. Off unless the command is run. Tested with a fake primary over a real socket (the token, the owner, a 503, a refused connection, an answer that is not JSON, a primary that dies after its first round) and through the real binary (every refused option, a primary that never answers).
- **The decision of a standby orchestrator, tested with a fake primary and a fake robot (`src/failover.rs`):** the standby counts the answers the primary misses in a row (any answer resets the count, a limit of 0 is refused), keeps the newest readable copy of the records of `GET /replica`, and only when the limit is reached asks the robot that held each in-flight mission whether it stopped, turns the answers into proofs (holder, mission and attempt must all match) and takes the registry over once. A mission whose robot does not confirm stays `Unknown` and is not dispatched again. Not wired to the network yet: the HTTP side and the stop acknowledgement of a real robot are still to do. 8 tests.

- Build version synchronized with `hydra-umc.project.json` and the repository-native version source.

## [0.2.6] - GET /nodes/:node/jobs reads the jobs the dispatcher holds for one robot: it asks JOB-DISPATCHER with GET /jobs?robot=<id> instead of downloading the whole queue (an older dispatcher that ignores the filter is cut down here to... (and 6 more changes)

- **`GET /nodes/:node/jobs` reads the jobs the dispatcher holds for one robot:** it asks JOB-DISPATCHER with `GET /jobs?robot=<id>` instead of downloading the whole queue (an older dispatcher that ignores the filter is cut down here to the same answer). Read-only; `503` with no dispatcher configured and `502` when it cannot be asked. 5 tests.

- **The build test of the repository compiles only on CI or when allowed:** for the stacks that compile (`rust`, `go`, `android`, `flutter`, `firmware-c`), `tools/build_test.py` prints `BUILD_TEST=SKIPPED` with exit status 2 on a plain PC, never a pass; `ALLOW_LOCAL_BUILD=1` allows it and a CI runner always may. The `python` and `node` stacks are not locked.

- **The gRPC health service accepts the identity of the server:** with `--identity-key-file` set, `Check` and `Watch` take the signed token of HYDRA-UMC-SERVER as a bearer token next to the token of their own (which keeps working), a call with no credential is refused even on loopback, and an address reachable from the network needs no token of its own. Without the key file nothing changes.

- **The dispatcher contract check does not build Go on a plain PC:** `tools/verify_dispatcher_contract.py` asks `tools/local_build.py` first (a CI runner, or `ALLOW_LOCAL_BUILD=1`, may build) and says SKIPPED anywhere else.

- **The identity of HYDRA-UMC-SERVER, off by default (`serve --identity-key-file FILE`, or `ORCHESTRATOR_IDENTITY_KEY_FILE`):** the service verifies the signed token (HS256 JWT with `exp`, `username` and `role`) that the server issues at login and accepts it next to its own token. A viewer may read but not change, and a request with no credential is refused even on loopback, `GET /health` and `GET /stats` included: nothing is open. An address that is not loopback no longer needs a token of the service. The key is the signing key of the server, read from a file that only the group of the service may read, at least 32 characters; without the switch nothing changes.

- **`GET /metrics` is off by default and loopback-only:** the new `metrics` section of the configuration file (`{"metrics": {"enabled": true}}`) opens it. Closed, the route answers `404`; open, it answers a caller on this machine, or any caller with the bearer token when the API has one.

- **The manifest declares the gRPC health port:** the `service` block of `hydra-umc.project.json` names `grpc_port` (50114) and `grpc_service` (`hydra.common.v1.HealthService`), so the registry of ports of the SDK lists the loopback gRPC health service next to the HTTP port and a clash between the two is caught.

## [0.2.5] - A gRPC health service with a streaming watch, loopback by default and a token outside it, with the states of the mission registry and of the emergency stop

- **The health service over gRPC, off by default:** with the `health_grpc` section of the configuration file the orchestrator serves `Check()` and the new streaming `Watch()` of the shared `HealthService`, so HYDRA-UMC-NODE-HEALING can follow it without polling `GET /health`. It listens on loopback unless told otherwise (an address reachable from the network needs a bearer token, or the service does not start), says OK only while the mission registry can be read and the global stop is not engaged (DEGRADED while the stop is engaged, UNHEALTHY when the registry is unusable), limits connections and open streams, pings idle clients, and frees every stream task when its client goes away or the service stops. `proto/hydra_common.proto` now declares `rpc Watch(Empty) returns (stream HealthReport)` and spells out how its states read next to the standard gRPC health protocol; the bindings are generated at build time (`build.rs`, with a packaged `protoc`, nothing to install). See `docs/HEALTH_GRPC.md`. Tested with a real gRPC client against the real server; never against a live watchdog, a robot or a cell.

- **A global stop that is always available:** `POST /estop` (an operator or an administrator, no confirmation) engages a latch before anything else, forwards the stop to HYDRA-UMC-SERVER (`/api/stop-all`) and lists the missions that were moving. It never waits for the registry, answers even to a body it cannot read, is idempotent, writes every stop and release to an audit file, survives a restart (a saved state that cannot be read counts as engaged) and does not clear by itself: only `POST /estop/release` by an administrator does. While it is engaged dispatching, auto-dispatching and starting a mission answer `423`. `GET /estop` and `GET /stats` show its state. 15 new tests.

- **Signed events of the job-dispatcher, off by default:** with the `job_events` section of the new configuration file (`--config`), `POST /events/job-dispatcher` accepts the events of the job dispatcher when the HMAC-SHA256 signature and the timestamp are right; an `assigned` event moves a pending mission to dispatched, so an assignment made by a pass nobody here asked for is not missed. The secret is read from an environment variable and the signature is checked with a small HMAC-SHA256 written for this and tested against the published vectors. The bearer token of the API is not what lets an event in. 17 new tests.

## [0.2.4] - GET /metrics in the Prometheus text format, healer leases so that only the holder of the lease of a cell may ask for a recovery and the mission registry can be pushed to SWARM-SYNC

- **`GET /metrics` in the text format of Prometheus:** the version, the uptime, the responses by class of status (2xx to 5xx) and the health, the aggregate of the checks of the service (the mission registry is readable); only numbers about the service, never a mission, a node, a path, an address or a token. Behind the token when the service has one (`401` without it). The code is the canonical `service_metrics.rs` of HYDRA-UMC-SDK, copied byte for byte.

- **Healer leases: only the holder of the lease of a cell may ask for a recovery.** `POST /leases/{name}/acquire`, `renew` and `release` and `GET /leases` keep named leases (one holder at a time, a time limit, and a token that is higher than every token handed out before, never lower than the clock in milliseconds). A recovery request (`POST /nodes/{node}/recover`) that shows a lease (`X-Healer-Lease`, `X-Healer-Id`, `X-Healer-Token`) is accepted only from its current holder; a request without a lease is refused with `409` while any healer lease is held, and always with `--require-healer-lease` (or `ORCHESTRATOR_REQUIRE_HEALER_LEASE=1`). Without any lease held, a recovery without one works as before. `--lease-max-ttl-ms` caps the lease time a caller may ask for.
- **The mission registry can be pushed to HYDRA-UMC-SWARM-SYNC.** With `--swarm-sync-url` (and `--swarm-sync-token` or `SWARM_SYNC_TOKEN`, `--swarm-sync-interval-s`, `--orchestrator-name`) the records of `GET /replica` are sent every few seconds to `POST /reconcile` of a swarm-sync node, only the ones that changed, with a clock that starts past the newest time already in the map and the generation `attempt + 1`; a push that fails is tried again at the next round. Off by default. The automatic takeover by the second orchestrator still needs the robot to confirm that it stopped.
## [0.2.3] - A second orchestrator can take the registry over with the stop confirmed, off by default

- **A second orchestrator can take the registry over, with the stop confirmed, off by default:** `POST /replica/takeover` (only with `--takeover`) takes the records of `GET /replica` into the registry. A mission that was in flight goes back to `Pending` with its attempt raised only if the request proves, with the holder, the mission and the attempt, that the robot stopped it (its acknowledgement of the stop request of the job-dispatcher); without a proof it stays `Unknown` and is not dispatched again. A mission already held is never overwritten, and a body with an unknown field or more than 5000 records is refused.

## [0.2.2] - The locked dependencies build with the Rust of the CM5

- **The locked dependencies build with the Rust of the CM5:** the lock file picks, for every library, the newest release that still builds with Rust 1.85 (the version declared by the project), so the service builds and installs on the CM5 again; the address-parsing library keeps its patched release.

## [0.2.1] - Multi-stage plans, the registry as replicable records and an updated address-parsing library

- **The address-parsing library is updated:** the URL library moves to its patched release inside the same major version, which brings the maintained internationalised-domain-name library in place of the one with a reported weakness; only the lock file changes.
- **Multi-stage plans.** `POST /plans` takes a graph of stages and turns each one into a mission `<plan>.<stage>` whose `dependsOn` names the stages before it, after checking it once (ids, no repeated stage, every predecessor exists, no cycle, at most 64 stages). `GET /plans/{id}` shows every stage, the stages that a failed or cancelled one holds back (`Blocked`) and the state of the plan; a failed stage does not fail the rest, and without a job-dispatcher a stage cannot be dispatched by hand until its predecessors completed (`src/plan.rs`).
- **The registry as replicable records.** `GET /replica` exports every mission as the `mission/<id>` record of HYDRA-UMC-SWARM-SYNC (status, owner, attempt, with the generation `attempt + 1`), and `src/replica.rs` rebuilds missions from such records for a node that takes over: a mission that was in flight goes back to `Pending` with a higher attempt only when its old holder confirmed it stopped, and stays `Unknown` otherwise. No route runs the takeover yet.

## [0.2.0] - Missions that take the common Operation of the SDK, the test count out of the manifest notes and the universal README

- **`POST /missions` takes the common Operation of the SDK:** a body with `operation_id` (what the semantic planner hands over) becomes a mission whose id is the id of the operation, with the `priority`, `required_tool`, `location` and `depends_on` of its `params`; posting it again is the same mission. Only an operation with `schema_version` `1.0` in the state `received` is taken (anything else is a `400`). A plain mission body is read as before.
- **The notes of the project manifest no longer carry a hand-written test count:** the counts went out of date at every change; the number of tests is stated by the README, which is checked against the code.
- **README in the universal layout:** the README and its seven translations follow the layout that the four families share (22 sections in a fixed order), with an architecture picture and a repository-structure picture drawn from `docs/architecture.json` and `docs/structure.json`; the CI validator checks both pictures and the file tree.

- **The layout of the README is checked in the CI:** the validator runs `tools/universal_readme_check.py` and lists, as a warning, what differs from the universal layout of the README.

## [0.1.9] - The job-dispatcher owns the assignment

### Firmware and protocol

- The manifest declares the health path of the service (`service.health_path: /health`), so the ecosystem status and the service registry of the SDK can probe it over HTTP and not only by its port.

### Tests, builds and checks

- **A written contract with the job-dispatcher, checked with both real processes.** `docs/JOB_DISPATCHER_CONTRACT.md` says who owns what (the dispatcher the assignment of work to robots, the orchestrator the mission: life cycle, closing and recovery) and what each side promises the other, including a dispatcher that is down. `tools/verify_dispatcher_contract.py` starts the real dispatcher (Go, from its sibling checkout) and the real orchestrator on free loopback ports and checks 23 points across them: a mission is a pending job, a manual dispatch is refused with 409 and names the owner, `auto-dispatch` lets the dispatcher choose the robot, complete and fail close the job as done and failed and free the robot, and recovering a node requeues the job, holds the robot and fences a late report of the lost attempt. It skips (exit 0) without Go, the checkout or the built orchestrator.
- Building no longer changes the version; raising it is the explicit `bump` command (`python tools/hydra_project_tool.py bump`). The build scripts only report the version they built, and CI fails if a build script runs a bump.
- Added `tools/hydra_project_tool.py`: the same `validate`, `test`, `version`, `status` and `bump` commands in every repository. The checks run with `HYDRA_UMC_CI=1` and fail if the version changes; only `bump` changes it.
- CI now runs `tools/verify_compose.py` (every token and secret of the stack is required with `${VAR:?}`, including the swarm-sync shared secret; published ports stay on the loopback interface) and, when Docker Compose is available on the runner, `docker compose config`; a separate advisory job builds and starts the whole stack and probes `/health` of the orchestrator, then tears it down. The advisory job cannot turn the baseline red.
- The README counters say 143 tests.

### Other changes

- **The job-dispatcher owns the assignment.** With `--job-dispatcher-url` configured, `POST /missions/:id/dispatch` (a node chosen by hand) is refused with 409 and points to `auto-dispatch`: a node picked here never reached the job-dispatcher, which kept the job pending and gave it to another robot, leaving the mission in two places. The orchestrator keeps the mission itself. Without a job-dispatcher the manual dispatch works as before.
- `GET /stats` shows how long the oldest unconfirmed close has waited (`oldestPendingCloseAgeSeconds`) and the last success and last error of the calls to JOB-DISPATCHER.
- `--log-format json` writes each log line as one JSON object; the default text format is unchanged.
- `--keep-finished N` forgets the oldest finished missions whose close was confirmed so `missions.json` stops growing; the default keeps everything. The file now carries a `schema_version` and one written by a newer version is refused instead of being read wrongly.
- Closing a job tells JOB-DISPATCHER which attempt is being closed, so a job reassigned in between answers 409 and the close is retried.
- The banner follows the animated style of the ecosystem banners, with the name, the kind and the technologies of the project.

## [0.1.8]

- Maturity is functional: nothing here has been verified on real hardware yet.
- The READMEs say, in the eight languages, what is planned and what has only been tested against fakes, emulators or fixtures, and carry a short safety and security status note.

## [0.1.7]

- Build version synchronized with `hydra-umc.project.json` and the repository-native version source.
- The licence is written as GPL-3.0-or-later in every header and in the package metadata.

## [0.1.6] - The chain with JOB-DISPATCHER works against the real binary

- **Closing a mission now reaches JOB-DISPATCHER.** Every `POST /jobs/complete` was refused (`robotId` is required there), so completed, cancelled and failed missions left their robot reserved for ever and the outbox grew without end. Closing now looks the job up (`GET /jobs/{id}`) and acts on what the dispatcher holds: work nobody was given is withdrawn with `/jobs/cancel` (so a later dispatch pass cannot hand cancelled work to a robot), work a robot holds is completed naming that robot, and a job that is gone or already over counts as closed. Conflicts and unknown statuses are errors that keep the close pending.
- **Node recovery reaches JOB-DISPATCHER.** `POST /nodes/:node/recover` asks for `/jobs/requeue` naming the lost robot, which puts the job back in the queue and holds that robot unavailable until it reports in again; a dispatcher that lost the job gets it submitted again. Before, the recovery was silently a no-op against the real dispatcher.
- **A late report cannot fail a requeued mission.** The `attempt` number now also goes up when a mission is taken from a node (a node declared unavailable, or a restart that left it `Unknown`), so everything the old node says while the mission waits in `Pending` is stale (`409`).
- **A slow peer cannot freeze the API.** Requests are served by eight worker threads, every call to JOB-DISPATCHER has a 3 s connect and 10 s total timeout, and a body that announces more than 64 KB is refused before it is read. `GET /health` keeps answering while a client uploads slowly or JOB-DISPATCHER does not answer.
- **A close is recorded before it is attempted.** The registry is saved with `remote_close_confirmed: false` in the same write as the terminal state and the outbox entry is written before JOB-DISPATCHER is asked, so a crash in between no longer forgets the close; at startup a terminal mission left unconfirmed is picked up again. The flag is saved when it changes. Failed closes are retried after 30 s, 1 min, 2 min ... up to 30 min instead of every 30 s for ever.
- **Work handed out for a closed mission is handed back.** When a dispatch pass assigns a job whose mission is already cancelled, failed or completed here, the job is closed there and its robot freed instead of only logging it.
- **Re-posting a finished mission is `409`** and is not sent to JOB-DISPATCHER again (a failed job resubmitted there is reset and would run). Re-posting an open mission submits it again, and `auto-dispatch` submits a pending mission first, so a mission whose first submission never got through is no longer stuck.
- **Routing hints:** `POST /missions` accepts `priority`, `requiredTool`, `location` and `dependsOn` and forwards them, so JOB-DISPATCHER's tool-aware and multi-stage routing is used. Mission ids are limited to 1 to 128 of `A-Z a-z 0-9 . _ -`.
- A registry file written by an older version (without `attempt` or `remote_close_confirmed`) still loads. Path segments are percent-decoded, so a node name with a space or a slash matches. `GET /missions` takes `?state=`, `?limit=` and `?offset=`; `GET /stats` adds counts per state and the number of closes still pending.
- A contract test runs the whole chain against the real JOB-DISPATCHER binary (`HYDRA_UMC_JOB_DISPATCHER_BIN`), and a separate workflow builds that binary and runs it together with the compose check. 111 tests.
- Documentation: the diagram and the feature list now say what is planned and what exists, the compose stack is described as three services plus one tool, `docs/CLI_REFERENCE.md` is current, and the manifest lists the real technologies.

## [0.1.5] - Starts on loopback again

- **Fix:** 0.1.4 refused to start even on `127.0.0.1` without a token, because the address handed to the loopback check still carried its port (`127.0.0.1:8114`) and was not recognised as loopback. The check now accepts a host with or without a port (`127.0.0.1`, `127.0.0.1:8114`, `localhost:8114`, `[::1]:8114`), and the tests cover the `host:port` form main passes. Verified with the real binary: loopback starts without a token, `0.0.0.0` without a token is refused, `0.0.0.0` with `ORCHESTRATOR_TOKEN` starts.

## [0.1.4] - A late report cannot overwrite a handover; token, body limit and a compose that starts services

- **Fencing by attempt:** `start`, `complete` and `fail` accept the `attempt` a mission was dispatched with (and the `node` reporting). A report with a stale attempt, or from a node that no longer holds the mission, is refused with `409` and a `fence` object and does not touch the mission. Before this, a node declared unavailable that came back from a partition could complete or fail a mission that had been handed to another node. `--require-attempt` makes the attempt mandatory (`400` without it) once every node sends it; without the flag a request that omits these fields still works.
- **Access control:** `--token` (or `ORCHESTRATOR_TOKEN`) makes every route except the new `GET /health` demand `Authorization: Bearer`. On a non-loopback `--addr` the process refuses to start without a token unless `--allow-anonymous` is given. `--job-dispatcher-token` (or `JOB_DISPATCHER_TOKEN`) is sent on every call to JOB-DISPATCHER. Request bodies over 64 KB are refused with `413` instead of being read into memory.
- **Durable writes:** the mission registry and the outbox are written to a temp file, forced to disk and renamed over the real file, so a power cut cannot leave a truncated registry.
- **systemd unit:** the process now gets `StateDirectory=hydra-umc-orchestrator` and `--data-dir /var/lib/hydra-umc-orchestrator`. With `ProtectSystem=strict` the default relative `data` directory was read-only, persistence failed with a log line, and nothing survived a restart. An optional `EnvironmentFile` carries the tokens.
- **docker-compose.yml starts real services:** `serve` commands (a bare invocation prints the identity and exits), health checks, required tokens (`${VAR:?}`), a non-root user, named volumes, pinned image tags, only the orchestrator published and only on the host loopback, and `depends_on` waiting for health. PATH-PLANNER-3D is a command-line tool and moves behind the `tools` profile. `nodes.compose.json` is the registry NODE-HEALING uses inside the stack, `.env.example` lists the tokens, and `tools/verify_compose.py` checks all of that without Docker.
- `docs/CLI_REFERENCE.md` documents the access options and the fencing fields and corrects the description of `POST /missions/:id/dispatch`. 12 new tests (93 in all).

## [0.1.3] - Restart and cancellation semantics are pinned by tests

- Four new tests pin what a restart does to each mission state: a cancelled mission stays
  cancelled and is never reopened by recovery, a failed mission keeps its reason, a
  cancellation made right after a restart is durable, and an unknown mission stays unknown
  (attempt count intact) until recovery decides. Together with the existing tests every
  state is now covered across a restart.

## [0.1.2] - Doc fix: the mission-to-JOB-DISPATCHER hand-off was already real, README×7 still called it "missing gRPC wiring"

The "Planned internal layers" section's own "Mission queue integration"
bullet said the hand-off to JOB-DISPATCHER was still waiting on gRPC
wiring - stale since well before this version: `src/job_dispatcher.rs`'s
real `submit_job`/`complete_job`/`requeue_job`/`run_dispatch` were
already wired into every real mission-lifecycle handler in `server.rs`
(confirmed by `grep`), over the same real HTTP/JSON transport the
top-of-file "Honesty check" paragraph already correctly described as
real and tested. That paragraph and the "Planned internal layers"
section had quietly drifted apart, contradicting each other about the
same feature. Fixed across all 7 languages: the hand-off is now
described as real, not planned, and clarified that it never used gRPC
at all - `proto/hydra_common.proto`'s shared `HealthService` contract is
a separate concern (HYDRA-UMC-NODE-HEALING's own fleet-health probe),
unrelated to this repo's own JOB-DISPATCHER integration. No code
changed; 77/77 tests still passing.

## [0.1.1] - a pending job survived cancellation, /fail never told JOB-DISPATCHER, and a fatal crash exited 0

- `complete_job()`'s 400-disambiguation logic treated `pending`/
  `blocked`/`unreachable` job statuses exactly like `done`/`failed` -
  "already terminal, nothing real to close". A pending/blocked job is
  NOT terminal: it is still sitting live in JOB-DISPATCHER's own queue
  and can still be assigned to a real robot on a future dispatch pass.
  Cancelling a mission whose job was still pending there left that real
  remote job completely unaffected - it could still be dispatched after
  the mission was already marked Cancelled locally. Now only `done`/
  `failed` are treated as safely closed; every other status (including
  `assigned`, already handled) is reported as a real failure.
- `handle_fail` (`POST /missions/:id/fail`) only ever updated
  the local mission registry - unlike `handle_cancel`/`handle_complete`,
  it never confirmed the terminal outcome to JOB-DISPATCHER at all, so a
  failed mission's own job/robot reservation there was never released or
  reconciled. Now mirrors `handle_cancel`'s exact real-confirmation and
  outbox-fallback behavior.
- every fatal startup failure in `run_serve()` (data
  directory/mission registry unreadable, or the port already bound)
  printed `[orchestrator] fatal: ...` and then exited `0` - a process
  supervisor watching the exit code could never tell a real crash apart
  from a clean shutdown. `run_serve()` now returns whether startup
  actually succeeded, and `main()` exits `1` on a real failure - verified
  live against a real bind-failure (two instances on the same port).
- **Docs:** `CLI_REFERENCE.md` claimed "there is no real
  gRPC/network layer yet", omitting the real `serve` subcommand
  entirely - a genuine HTTP/JSON API (`tiny_http`) with real, tested
  JOB-DISPATCHER integration (`ureq`) and a real inbound endpoint
  NODE-HEALING's own `OrchestratorReactor` already calls. Added a full
  `### serve` section (real flags, real route table, a real captured
  startup banner) and corrected "Not yet wired in" to describe what
  genuinely remains unimplemented (no gRPC transport at all; no outbound
  call to NODE-HEALING/SWARM-SYNC from this side) instead of denying
  capability that exists.
- 4 new regression tests. `cargo fmt --check`/`clippy -D warnings`/
  `test --all-targets` all clean; the bind-failure fix additionally verified live
  (a real bind conflict now exits 1, confirmed not 0).

## [0.1.0] - MissionRegistry itself now survives a real restart

A revalidation pass found the one durability gap `outbox.rs`
(0.0.9) deliberately did not cover: `MissionRegistry` itself was still
purely in-memory, so a real restart forgot every mission's own state,
history and node assignment - only the pending remote-close *intent*
survived, not the mission itself.

Added:

- `MissionRegistry::load(path)`/`persist()` - the same real "one JSON
  file, load-or-empty, temp+rename write" shape `outbox.rs` already
  established and tested for its own pending-close outbox, reused here
  rather than a second mechanism or a new dependency
  (`data/missions.json` by default, `--data-dir` to change it, same
  convention as the outbox).
- A first-class `MissionState::Unknown { last_node }` - what a mission
  that was `Dispatched`/`InProgress` at the last real persist becomes on
  reload, since this process has no fresh evidence for what actually
  happened to it while it was down. Never silently kept as
  `Dispatched`/`InProgress` (a stale claim with no evidence behind it)
  and never silently marked `Completed`/`Failed` (an equally unfounded
  guess) - `MissionRegistry::recover_unknown_missions()`, called once by
  `main.rs` right after load, requeues it to `Pending` for a fresh
  attempt instead.
- `Mission.attempt: u32` - a real per-attempt counter, incremented on
  every real `dispatch()` and never reset by a later requeue, so a
  caller can tell a fresh mission from a retried one.
- Every mutating HTTP handler (`dispatch`/`auto-dispatch`/`start`/
  `complete`/`cancel`/`fail`/`recover`) now persists the registry before
  responding - a real mission created or transitioned through this
  server's own API is durable, not only the ones `mission-demo`'s fixed
  in-memory script happens to run in one process lifetime.

No new dependency, no gRPC/network I/O added to `mission.rs` itself -
this is real local file durability for state that already existed,
following the exact pattern already proven in this same crate.

## [0.0.9] - the pending remote-close reconciliation now survives a real restart

A second review pass found `reconcile_pending_remote_closes()`'s
own honest, previously-documented limit was real: `MissionRegistry` is
purely in-memory, so a process restart between a mission's local
terminal transition and Job-Dispatcher's own ACK lost the pending intent
entirely - a real orphaned robot reservation with no path back to
consistency short of a human noticing. Also found: `job_dispatcher::complete_job()`
treated ANY 400 from `POST /jobs/complete` as a confirmed close, even
though Job-Dispatcher returns that exact status for both a genuinely
benign case (job never submitted, or already done/failed) and a real
failure (the job is still `assigned` there).

Fixed:

- New `outbox.rs` (`RemoteCloseOutbox`) - a small, real, crash-safe JSON
  file (`data/pending_remote_closes.json` by default, `--data-dir` to
  change it) recording exactly which missions still need a remote-close
  confirmation and which outcome (`success`) to report, independent of
  `MissionRegistry`'s own ephemeral state. `reconcile_pending_remote_closes()`
  now walks THIS as its real worklist (both once immediately at startup
  and on its usual 30s retry), not `MissionRegistry`'s own in-memory
  list - so a fresh incarnation with an empty registry still correctly
  retries confirming a mission it has otherwise completely forgotten.
- `job_dispatcher::complete_job()` now disambiguates a 400 with a real
  `GET /jobs` lookup of that job's own current status instead of
  guessing: still `assigned` is now a real, reported failure; not found,
  or found already terminal/never-dispatched, stays the honest "nothing
  real to close"; and a remote state that cannot even be verified fails
  closed rather than assuming success.

## [0.0.8] - real regression found by independent revalidation

A review pass reproduced a real gap in v0.0.7's own
fix (against a real fake Job-Dispatcher, no mocked HTTP):

- `handle_complete()`/`handle_cancel()` commit a
  mission's terminal state locally first, then make a best-effort
  attempt to confirm it to Job-Dispatcher (this project's own real
  integration) - a failed confirmation (a transient network error,
  Job-Dispatcher briefly unreachable) used to be only logged, with the
  mission looking identical to a genuinely confirmed one. Job-Dispatcher
  could then keep believing the job - and its robot's reservation - was
  still active indefinitely, with no real path back to consistency.
  Fixed: `Mission` gained a real `remote_close_confirmed` field,
  distinguishing "terminal locally" from "terminal AND confirmed
  remotely"; a new background thread (`reconcile_pending_remote_closes`,
  spawned in `run()` only when Job-Dispatcher integration is configured)
  retries the exact same confirmation call every 30s for every mission
  still pending one, until it actually succeeds - safe because
  `job_dispatcher::complete_job()` is itself idempotent.
  **Honest limit, stated explicitly:** this closes the gap within this
  Orchestrator process's own lifetime only - `MissionRegistry` is still
  purely in-memory, so a real process restart loses the pending list
  along with every other mission this process knew about. Real crash/
  restart durability needs a persistence layer this project does not
  have yet - real, separate future work, not attempted here.
- 5 new regression tests, `cargo fmt`/`cargo clippy -D warnings` clean.

## [0.0.7] - /02/03: reconcile every assignment, confirm completion, fix a real test race

- 
  `handle_auto_dispatch()` ran a real, global `/dispatch` pass on
  Job-Dispatcher, but only reconciled the ONE assignment matching the
  caller's own requested mission id - any OTHER mission the same pass
  assigned (Job-Dispatcher's own algorithm can assign several jobs in one
  pass) stayed looking "Pending" locally while its robot was genuinely
  already reserved on Job-Dispatcher's side. Every returned assignment is
  now reconciled against the local registry, not only the requested one.
- **(found in the same review pass, P1):** `handle_complete`/
  `handle_cancel()` only ever updated the local mission registry - Job-
  Dispatcher could keep believing a job (and its robot's reservation) was
  still active for a mission this Orchestrator had already closed out
  locally. New `job_dispatcher::complete_job()` confirms the real terminal
  outcome (`POST /jobs/complete {id, success}`) right after each local
  transition succeeds; cancel only confirms on a FRESH cancellation
  (`CancelOutcome::Cancelled`), never on a no-op re-cancel of an
  already-cancelled mission. Best-effort, same reasoning as every other
  job_dispatcher.rs call - dropped the registry lock first.
- **(found in the same review pass, P1):** `server.rs`'s own
  `fake_job_dispatcher` test helper captured an incoming request with a
  single, non-looping `stream.read()` call - the identical race
  `job_dispatcher.rs`'s own `fake_server` helper was already fixed for in
  0.0.6, reintroduced in this sibling helper that never got the same fix.
  `read_full_request()` now loops until it has actually seen the full
  request (headers, plus every declared `Content-Length` body byte)
  before answering. Verified with 8 consecutive full-suite runs (default
  and `--test-threads=16`), not just one green run.
- 5 new regression tests reproduce each finding's own exact scenario:
  reconciling a second mission's assignment from the same dispatch pass,
  confirming a real completion/cancellation to Job-Dispatcher (captured
  via a request-capturing fake), and a no-op re-cancel NOT re-notifying
  it. `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`,
  and `cargo test --all-targets` (51/51) all pass.

- **New `job_dispatcher::requeue_job()`, called from `handle_recover()`**
  - found on code review:
  `POST /nodes/:node/recover` only ever updated the local in-memory
  mission registry, never Job-Dispatcher - so Job-Dispatcher could keep
  believing a job was still assigned to a node that just went
  unreachable. Uses Job-Dispatcher's own existing, documented contract,
  no new endpoint needed on that side: `POST /jobs/complete
  {success: false}` marks the job "failed" (only valid from its real
  "assigned" state - exactly the state a job whose robot just went
  unreachable should be in), then `POST /jobs/submit` with the same
  `dedupKey` `submit_job()` already used (the mission's own id) hits the
  real, documented "retried" path - resetting the job to "pending" under
  its original id, eligible for the next real `POST /dispatch` pass.
  Best-effort, same reasoning as `submit_job()`: a mission with no
  matching job on Job-Dispatcher's side (never submitted there, or
  already finished on its own) is a real, benign no-op, not a failure.
  Dropped the mission-registry lock before making this network call, so
  a slow/unreachable Job-Dispatcher can never stall another request that
  only needs the registry. New tests cover the real two-request sequence
  in isolation and `handle_recover()`'s own graceful degradation when
  Job-Dispatcher is configured but unreachable. 47/47 tests pass
  (cargo fmt/clippy/test, 3 consecutive runs).

## [0.0.6]

- **Fixed CI**: `cargo fmt --check` was failing on `src/job_dispatcher.rs`
  (unwrapped lines), and `cargo clippy -- -D warnings` was failing on
  `std::io::Error::new(ErrorKind::Other, e)` (now `std::io::Error::other`,
  clippy's own suggested idiom).
- **Fixed a real flaky-test bug found while verifying the above**:
  `job_dispatcher.rs`'s own test-only `fake_server` captured an incoming
  HTTP request with a single, non-looping `stream.read()` call. `ureq`'s
  `send_string()` can write request headers and body as separate TCP
  writes, and a loopback stack is free to deliver those as separate
  readable chunks - the single read intermittently captured only the
  headers (`Content-Length` correctly declared, body not there yet),
  reproducing deterministically in this environment. `fake_server` now
  reads in a loop until it has seen the full header block and, when
  `Content-Length` is present, that many declared body bytes too. No
  behavior change to `submit_job()`/`run_dispatch()` themselves - `cargo
  test`: 42/42 passing throughout, including 5/5 repeat runs of the
  affected test to confirm the fix is not itself flaky.

## [0.0.5] - The real "full chain": Job-Dispatcher wired in

- **`src/job_dispatcher.rs`** (new) - a real, minimal client for
  `HYDRA-UMC-JOB-DISPATCHER`'s own real HTTP API (`docs/API.md` in that
  repo): `submit_job()` (`POST /jobs/submit`, using the mission id as
  both id and `dedupKey` - a retried `POST /missions` call here must
  never double-submit) and `run_dispatch()` (`POST /dispatch`, that
  project's own real tool-aware/fairness routing pass - `mission.rs`
  never had any matching logic of its own, it only ever recorded
  whatever node a caller told it to). Uses `ureq` (new dependency,
  `default-features = false` - no TLS needed for loopback-only HTTP),
  the real HTTP *client* counterpart to `tiny_http` (server-only).
- **`server.rs`** - `POST /missions` now also submits the new mission to
  Job-Dispatcher when `--job-dispatcher-url` is configured (best-effort:
  a down Job-Dispatcher doesn't stop a mission existing here, this
  registry is the source of truth for mission STATE either way; the
  real outcome is reported back in the response, never silently
  swallowed). New `POST /missions/:id/auto-dispatch` runs one real
  Job-Dispatcher dispatch pass and adopts whichever robot it actually
  assigned into this mission's local state - the manual
  `POST /missions/:id/dispatch {node}` (caller-supplied node) stays
  unchanged as a direct-assignment override.
- **`main.rs`** - new `--job-dispatcher-url` flag for `serve`; omitted,
  behavior is unchanged from before this existed (missions stay
  local-only, `auto-dispatch` answers `503`).
- **`systemd/hydra-umc-orchestrator.service`** - wired to the real
  Job-Dispatcher instance already on this CM5 (`127.0.0.1:8090`), soft-
  ordered `After=` it (not `Requires=` - this integration degrades
  honestly, it doesn't need Job-Dispatcher to be up to start).
- 11 new tests (`job_dispatcher.rs`'s own `#[cfg(test)]` module against
  a real raw-socket fake server, plus 6 new `server.rs` tests covering
  both the best-effort submit and the full auto-dispatch path,
  including the honest "no robot matched this pass" outcome) - 42 total.

## [0.0.4] - Real v0: JSON/HTTP server mode, plus CM5 deployment

- **`mission.rs`** - `MissionState`/`TransitionError`/`CancelOutcome`/
  `RecoveryOutcome`/`Mission` gained a `Serialize` derive (behavior-
  preserving, additive only) so `server.rs` can hand them straight to
  `serde_json` without a second, parallel JSON shape.
- **`server.rs`** (new) - `POST /missions`, `GET /missions`,
  `GET /missions/:id`, `POST /missions/:id/{dispatch,start,complete,
  cancel,fail}`, and `POST /nodes/:node/recover` reach the exact same
  `MissionRegistry`/`Mission` methods `mission-demo` already exercised
  against its own fixed, hardcoded scenario - now reachable with a real
  caller-supplied mission id and node name, over a real `tiny_http`
  server (blocking, no async runtime - same convention as
  `HYDRA-UMC-TWIN`'s own `server.rs`). Unlike this ecosystem's other
  Rust services' `server.rs` (all stateless computations), the
  `MissionRegistry` is real shared, mutable state that must persist
  across requests - `Arc<Mutex<MissionRegistry>>`, one lock per request.
  Still purely in-memory bookkeeping: no real gRPC wiring to
  `HYDRA-UMC-JOB-DISPATCHER`/`HYDRA-UMC-NODE-HEALING` exists, and there
  is no real E-STOP-sending code anywhere in this repository to expose -
  this does not grant any new physical authority, it makes the exact
  same state machine reachable over a real API instead of only a fixed
  demo script.
- **`main.rs`** - new `serve` subcommand (`--addr`/`--port`, default
  `127.0.0.1:8114`).
- **`systemd/hydra-umc-orchestrator.service`** (new) - loopback-only
  unit for `HYDRA-UMC-OS/provisioning/install_orchestrator.sh` (new,
  that repo), compiled as a release binary, same pattern as
  `install_twin.sh`. State resets on every restart (no persistence yet)
  - a real, known limitation, documented in the unit itself, not
  silently hidden.
- 9 new tests (`server.rs`'s own `#[cfg(test)]` module, real end-to-end
  HTTP over a raw `TcpStream`) - 31 total.

## [0.0.3] - Real v0: mission state machine, idempotent cancellation, node-failure recovery

- **`src/mission.rs`** (new) - the real logic behind "arbitrating which robot gets which mission": `Mission` (`Pending -> Dispatched -> InProgress -> Completed`, with `Cancelled`/`Failed` as separate terminal states) and `MissionRegistry` (tracks every mission by id, `BTreeMap`-backed for deterministic iteration). Pure in-memory state machine, no gRPC/network I/O yet - the same "real logic before real transport" sequencing already used by this ecosystem's other v0 passes.
- `Mission::cancel()` is idempotent by design: cancelling an already-`Cancelled` mission returns `CancelOutcome::AlreadyCancelled` (success, not an error) so a retried cancel request never gets a different answer the second time. Cancelling out of `Completed`/`Failed` is refused - finished or already-failed work cannot be retroactively cancelled.
- `Mission::recover_from_unavailable_node()` / `MissionRegistry::recover_node_unavailable()` - the real reaction to a node health report going bad (see `HYDRA-UMC-NODE-HEALING`'s `watchdog::Status::Unreachable`/`Invalid`): a `Dispatched`/`InProgress` mission on the affected node is requeued to `Pending` for redispatch elsewhere; a mission already in a terminal state is left untouched.
- `Mission::fail()` - the real way a mission reaches the `Failed` terminal state (e.g. no healthy node accepted redispatch after repeated recovery attempts), valid from any non-terminal state.
- **`main.rs`** - new `mission-demo` subcommand runs the full scenario end-to-end (dispatch 3 missions across 2 nodes, one node goes `UNREACHABLE`, recovery requeues its missions, one requeued mission is cancelled twice to demonstrate idempotency, the unaffected mission completes, a fourth mission is marked `Failed`) against a real `MissionRegistry`, printing every real transition.
- 22 tests covering every transition (including every invalid-transition rejection) and both `MissionRegistry::recover_node_unavailable` paths (only the affected node's missions requeue; a node with no missions is a safe no-op).
- Fixed `build.sh`: called `bump_manifest_version.py` (no `--sync`) before `bump_version.py`, double-bumping the native version one step ahead of the manifest - reordered to match `build.bat`'s already-correct native-bump-then-sync sequence (same fix already applied to `HYDRA-UMC-HIL-BRIDGE` and `HYDRA-UMC-NODE-HEALING`).

## [0.0.2]
- New `proto/hydra_common.proto` - the shared gRPC schema for node-to-node
  traffic across the ecosystem's Vision AI Node, Cognitive AI Node,
  Orchestration & Swarm, and Digital Twin & Simulation families. Defines
  `NodeIdentity`, `HealthReport`, and `HealthService` - the one contract
  every node is expected to implement, so HYDRA-UMC-NODE-HEALING can probe
  any node in the ecosystem uniformly instead of each family inventing its
  own ad-hoc health check. Per-family business services (detections,
  intents, job dispatch, physics stepping, ...) are deliberately not
  defined yet - see `proto/README.md` for why.
- New `proto/README.md` documenting the file, why it lives here instead of
  a dedicated repo, and how each language (Python/Rust/Go/Node) generates
  its own bindings from it.
- `README.md` (all 7 languages) directory-structure section updated to
  list `proto/`.
- Verified for real: compiled with `grpc_tools.protoc` (Python target,
  `python -m grpc_tools.protoc -I proto --python_out=... proto/hydra_common.proto`)
  with a clean exit code, then used the generated stub to build a real
  `HealthReport` message, serialize it to bytes, and parse it back -
  `identity.name` and a custom `metrics` entry both round-tripped exactly.
  Not just written to look plausible - genuinely valid protobuf3.
- Copyright headers on `run.bat` and `run.sh`, matching the header already
  present on `src/main.rs`, `bump_version.py`, `build.bat` and `build.sh`.
- Inline "why" comments across `src/main.rs`, `bump_version.py`, `build.bat`,
  `build.sh`, `run.bat` and `run.sh` explaining non-obvious decisions: why
  Rust for this specific orchestrator, why the entry point is a deliberately
  inert skeleton for now, why the version bump runs before
  every real build, and why `run.*` checks `build/` before `target/release/`.
- Expanded `README.md` (and its 4 translations) with an advanced technical
  section (internal architecture, Rust rationale, design decisions), a
  detailed build/run walkthrough with a troubleshooting subsection, and a
  new "🔗 Related Projects" section (directly related repos plus the rest
  of the ecosystem grouped by category).
- This `CHANGELOG.md`.

- Roadmap section reworded from calendar quarters to phase labels
  (Phase 1-4), across all 5 README languages.

## [0.0.0]
- Initial Rust skeleton: `Cargo.toml`, `src/main.rs` (prints identity and
  role, exits 0).
- GPL-3.0 copyright headers on source and build scripts.
- Version bump (`bump_version.py`), wired into `build.bat`
  and `build.sh` ahead of `cargo build --release`.
- `run.bat` / `run.sh` to launch the compiled binary.
- Multi-language `README.md` (English, Spanish, French, Italian, German).
- `docker-compose.yml` integrating this repository with its 4 children
  (SWARM-SYNC, PATH-PLANNER-3D, JOB-DISPATCHER, NODE-HEALING) as sibling
  checkouts on one shared network.

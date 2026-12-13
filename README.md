# Waypoint delivery API

Local Rust service implementing the eight operations in [`openapi.yaml`](openapi.yaml). It runs on loopback with a built-in planner. No database installation, external routing service or API key is required.

## Run locally

From this directory with a current stable Rust toolchain, run

```sh
cargo run --locked
```

The base URL is `http://127.0.0.1:8080/api/v1`. Try a request in a second terminal.

```sh
curl -H 'Authorization: Bearer driver-demo' http://127.0.0.1:8080/api/v1/drivers/me/schedule
```

A new driver gets `{"revision":0,"trips":[]}`. Stop the service with Ctrl+C. The service saves changes to `data/waypoint.json` using atomic file replacement. Use one process per data file. The default data directory is ignored by Git.

### Try both delivery methods

Start a separate demo on port 8081. This freezes the clock before the example shifts and gives the demo its own fresh data file.

```sh
WAYPOINT_PORT=8081 WAYPOINT_NOW=2026-12-12T04:00:00Z \
  WAYPOINT_DATA="$(mktemp -d)/waypoint.json" cargo run --locked
```

In a second terminal, from the repository root, run

```sh
WAYPOINT_PORT=8081 sh examples/demo.sh
```

The script registers a truck and a warehouse, then prints the driver's schedule after each booking. The first trip takes auto parts from Kanazawa to Nagaoka. The second booking adds a pickup at Hakusan and a final delivery in Niigata. Each run submits new bookings.

## Frontend integration

The local tokens in [`local.json`](local.json) are `shipper-demo`, `shipper-2`, `driver-demo` and `driver-2`. These are public development credentials for simulated data. Browser requests from localhost and loopback origins are enabled. Set `WAYPOINT_CONFIG` to another JSON file to use different accounts or traffic conditions.

Send JSON under `/api/v1` with `Authorization: Bearer <access_token>`. The token identifies the shipper or driver. Each account can only access its own records.

| User | Request | Purpose |
| --- | --- | --- |
| Shipper | `PUT /warehouses/{warehouseId}` | Register a warehouse or replace its location, capacity and vacancy windows. |
| Shipper | `GET /warehouses` | Select or edit a registered warehouse. |
| Shipper | `POST /bookings` | Register a package and start planning. |
| Shipper | `GET /bookings` | List the business's loads with their current status. |
| Shipper | `GET /bookings/{bookingId}` | Read one load's details and planning result. |
| Driver | `PUT /drivers/me` | Set truck capacity, shifts, starting locations and optional on-shift position. |
| Driver | `GET /drivers/me` | Load current inputs for editing. |
| Driver | `GET /drivers/me/schedule` | Receive the complete plan and subsequent changes. |

## Register a delivery

A booking represents one package or load. Use a shipper-chosen warehouse code like `{"warehouseId":"WH-hakusan"}` for a registered site. For any other location, supply `name` and `lngLat` in longitude, latitude order. Send UTC times ending in `Z`, dimensions in centimeters and loads in pallets. Pallets may be fractional.

The backend combines driver, warehouse and package inputs with road and risk data using internal spatio-temporal IDs. It chooses the delivery method and assigns drivers automatically. Changes to those inputs trigger replanning.

After `201`, follow the `Location` header to check the booking. The local planner runs during each write, so a booking usually returns `scheduled` or `unassigned` immediately. For `scheduled`, show the assigned method and pickup and delivery times. For `unassigned`, show the reason. New inputs may make the delivery feasible later. A `422` means the submission needs correction.

## Display the driver's schedule

1. Fetch `GET /drivers/me/schedule`. Render trips, stops and actions in array order. Use `trip.loads[action.bookingId]` for the cargo and pallet count. The first and last stops give the route endpoints.
2. To receive changes, long-poll the same URL with the last revision, for example `?after=7`. On `200`, replace the entire snapshot, including when `trips` is empty. On `204` after 25 seconds, keep the current plan and repeat with the same revision.
3. On reconnect, resume with the last revision for that driver. Discard cached data when the account changes.

The schema includes a two-stop conventional trip, a four-stop waypoint trip and an empty schedule. The backend validates time ordering, capacity, warehouse availability and load balance across stops.

## Local planner and spatial IDs

The planner builds in-memory indexes with AirBee's [spatial-id](https://github.com/AirBee-Project/spatial-id) Rust crate and its `temporal_id` feature. It indexes shift origins, package pickups, warehouse vacancies and road conditions at zoom 14, altitude zero, using UTC seconds. Each key can hold multiple records. The original coordinates, account, warehouse code and precise time windows distinguish records in the same cell. Indexes are rebuilt from the saved inputs. Only the index clamps polar latitudes to Web Mercator's limits.

- The planner tries pickup and delivery insertions in deadline order. It keeps up to 48 candidate plans, first minimizing missed deliveries and then driving time, distance, risk and handling costs. This bounded search targets small local datasets and can miss the global optimum.
- Each stop takes five minutes. The planner counts travel to the pickup, checks refrigeration and pallet capacity, and reserves warehouse space during handling. Package dimensions are recorded, while truck capacity is measured in pallets. A started trip stays with its driver. Completed trips leave the driver schedule, and the booking retains its assigned times.
- Offline travel estimates use great-circle distance multiplied by 1.25 at a default 50 km/h. To simulate slower roads or risk, add records like the following to the `conditions` array in the config file and restart. The planner samples the start, midpoint and end cells at departure. The slowest speed and highest risk apply. Speed is 1–50 km/h, risk is 0–1, and 1 blocks the leg.

```json
{
  "lngLat": [137.341, 36.765],
  "startsAt": "2026-12-12T04:00:00Z",
  "endsAt": "2026-12-12T09:00:00Z",
  "speedKph": 30,
  "risk": 0.4
}
```

Use actual future times in normal mode. For the OpenAPI example that includes a live driver position, set `WAYPOINT_NOW=2026-12-12T05:35:00Z` so the observation falls inside the active shift.

## Migrating from the prototype

Version 0.2 replaces separate trip, current-trip, stop and notification requests with one driver schedule. Use the first stop's `departsAt` for departure and each stop's `actions` for instructions. The prototype's dispatcher and chat screens are outside this contract. The shipper view uses bookings.

## Verify the backend

```sh
cargo fmt --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
```

## Validate the schema and generate TypeScript

```sh
npx --yes @redocly/cli@1.34.3 lint openapi.yaml
npx --yes --package=typescript@5.9.3 --package=@hey-api/openapi-ts@0.90.9 \
  openapi-ts -i openapi.yaml -o target/waypoint-api -p @hey-api/typescript
```

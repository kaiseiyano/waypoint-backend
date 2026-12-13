# Waypoint delivery API

[`openapi.yaml`](openapi.yaml) defines the OpenAPI 3.1 contract. The Rust service and planner are still pending implementation.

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

After `201`, follow the `Location` header to check the booking. Poll with backoff while `pending`. For `scheduled`, show the assigned method and pickup and delivery times. For `unassigned`, show the reason. New inputs may make the delivery feasible later. A `422` means the submission needs correction.

## Display the driver's schedule

1. Fetch `GET /drivers/me/schedule`. Render trips, stops and actions in array order. Use `trip.loads[action.bookingId]` for the cargo and pallet count. The first and last stops give the route endpoints.
2. To receive changes, long-poll the same URL with the last revision, for example `?after=7`. On `200`, replace the entire snapshot, including when `trips` is empty. On `204` after 25 seconds, keep the current plan and repeat with the same revision.
3. On reconnect, resume with the last revision for that driver. Discard cached data when the account changes.

The schema includes a two-stop conventional trip, a four-stop waypoint trip and an empty schedule. The backend validates time ordering, capacity, warehouse availability and load balance across stops.

## Migrating from the prototype

Version 0.2 replaces separate trip, current-trip, stop and notification requests with one driver schedule. Use the first stop's `departsAt` for departure and each stop's `actions` for instructions. The prototype's dispatcher and chat screens are outside this contract. The shipper view uses bookings.

## Validate and generate TypeScript

```sh
npx --yes @redocly/cli@1.34.3 lint openapi.yaml
npx --yes --package=typescript@5.9.3 --package=@hey-api/openapi-ts@0.90.9 \
  openapi-ts -i openapi.yaml -o target/waypoint-api -p @hey-api/typescript
```

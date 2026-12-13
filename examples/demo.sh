#!/bin/sh
# Use the isolated demo server and frozen date in README.md.
set -eu
base="http://127.0.0.1:${WAYPOINT_PORT:-8080}/api/v1"

request() {
  curl --fail-with-body --silent --show-error -H "Authorization: Bearer $1" \
    -H 'Content-Type: application/json' -X "$2" "$base$3" --data-binary @-
  printf '\n'
}

schedule() {
  curl --fail-with-body --silent --show-error -H 'Authorization: Bearer driver-demo' \
    "$base/drivers/me/schedule"
  printf '\n'
}

echo 'Registering a driver and a warehouse'
request driver-demo PUT /drivers/me <<'JSON'
{
  "truckType": "dry",
  "capacityPallets": 6,
  "availability": [{
    "startsAt": "2026-12-12T05:00:00Z",
    "endsAt": "2026-12-12T13:00:00Z",
    "startPlace": {"name": "Kanazawa depot", "lngLat": [136.656, 36.578]}
  }]
}
JSON

request shipper-demo PUT /warehouses/WH-hakusan <<'JSON'
{
  "place": {"name": "Hakusan base", "lngLat": [137.341, 36.765]},
  "capacityPallets": 80,
  "vacancies": [{
    "startsAt": "2026-12-12T04:00:00Z",
    "endsAt": "2026-12-12T09:00:00Z",
    "availablePallets": 12.5
  }]
}
JSON

echo 'Booking auto parts for a direct trip'
request shipper-demo POST /bookings <<'JSON'
{
  "cargo": "Auto parts", "pallets": 2, "chilled": false,
  "dimensionsCm": {"length": 220, "width": 110, "height": 85},
  "pickup": {"name": "Kanazawa depot", "lngLat": [136.656, 36.578]},
  "dropoff": {"name": "Nagaoka", "lngLat": [138.851, 37.446]},
  "readyAt": "2026-12-12T05:00:00Z", "deliverBy": "2026-12-12T12:00:00Z"
}
JSON
schedule

echo 'Booking peaches for pickup along the route'
request shipper-demo POST /bookings <<'JSON'
{
  "cargo": "Peaches", "pallets": 1, "chilled": false,
  "dimensionsCm": {"length": 110, "width": 110, "height": 95},
  "pickup": {"warehouseId": "WH-hakusan"},
  "dropoff": {"name": "Niigata market", "lngLat": [139.036, 37.916]},
  "readyAt": "2026-12-12T05:00:00Z", "deliverBy": "2026-12-12T13:00:00Z"
}
JSON
schedule

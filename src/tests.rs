use super::{Config, api, auth::Auth, model::parse_time, spatial};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, header},
};
use serde_json::{Value, json};
use std::time::Duration;
use tempfile::TempDir;
use tower::ServiceExt;

mod supabase;

const SHIPPER: &str = "shipper-demo";
const DRIVER: &str = "driver-demo";
const ME: &str = "/drivers/me";
const SCHEDULE: &str = "/drivers/me/schedule";
const NOW: &str = "2026-12-12T04:00:00Z";
const START: &str = "2026-12-12T05:00:00Z";
const END: &str = "2026-12-12T13:00:00Z";

fn server(dir: &TempDir, now: &str, conditions: Value) -> Router {
    let config: Config = serde_json::from_str(include_str!("../local.json")).unwrap();
    api::router(
        dir.path().join("db.json"),
        serde_json::from_value(conditions).unwrap(),
        Some(parse_time(now).unwrap()),
        Auth::new(config.accounts, None, None).unwrap(),
    )
    .unwrap()
}

async fn request(
    app: &Router,
    token: &str,
    method: &str,
    path: &str,
    body: Value,
    status: u16,
) -> Value {
    let mut req = Request::builder()
        .uri(format!("/api/v1{path}"))
        .method(method)
        .header(header::CONTENT_TYPE, "application/json");
    if !token.is_empty() {
        req = req.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let result = app
        .clone()
        .oneshot(req.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let (parts, body) = result.into_parts();
    let bytes = to_bytes(body, usize::MAX).await.unwrap();
    assert_eq!(parts.status.as_u16(), status, "{method} {path} {bytes:?}");
    if bytes.is_empty() {
        assert!(matches!(status, 201 | 204));
        return Value::Null;
    }
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    if status >= 400 {
        assert!(value["code"].is_string() && value["message"].is_string());
    }
    if method == "POST" && status == 201 {
        assert_eq!(
            parts.headers[header::LOCATION],
            format!("/api/v1/bookings/{}", value["id"].as_str().unwrap())
        );
    }
    value
}

async fn get(app: &Router, token: &str, path: &str) -> Value {
    request(app, token, "GET", path, Value::Null, 200).await
}
async fn book(app: &Router, load: Value) -> Value {
    request(app, SHIPPER, "POST", "/bookings", load, 201).await
}

fn place(x: u32) -> Value {
    json!({"name":format!("P{x}"),"lngLat":[139.4+f64::from(x)*0.05,35.5]})
}
fn driver() -> Value {
    json!({"truckType":"dry","capacityPallets":4.0,
        "availability":[{"startsAt":START,"endsAt":END,"startPlace":place(0)}]})
}
fn warehouse() -> Value {
    json!({"place":place(1),"capacityPallets":10,"vacancies":[
        {"startsAt":START,"endsAt":END,"availablePallets":4}]})
}
fn load(from: u32, to: u32) -> Value {
    json!({"cargo":"Rice","pallets":2,"dimensionsCm":{"length":100,"width":100,"height":100},
        "pickup":place(from),"dropoff":place(to),"readyAt":START,"deliverBy":END,"chilled":false})
}

#[tokio::test]
async fn shared_trip_updates_both_views_and_survives_restart() {
    let dir = TempDir::new().unwrap();
    let app = server(&dir, NOW, json!([]));
    let first = book(&app, load(0, 2)).await;
    assert_eq!(first["status"], "unassigned");
    request(&app, DRIVER, "PUT", ME, driver(), 201).await;
    assert_eq!(get(&app, DRIVER, ME).await, driver());
    let direct = get(&app, DRIVER, SCHEDULE).await;
    assert_eq!(direct["trips"][0]["method"], "conventional");
    assert_eq!(direct["trips"][0]["stops"].as_array().unwrap().len(), 2);
    let wait = request(
        &app,
        DRIVER,
        "GET",
        "/drivers/me/schedule?after=1",
        Value::Null,
        200,
    );
    let change = async {
        tokio::time::sleep(Duration::from_millis(10)).await;
        request(&app, DRIVER, "PUT", ME, driver(), 204).await;
        assert_eq!(get(&app, DRIVER, SCHEDULE).await, direct);
        book(&app, load(1, 3)).await
    };
    let (snapshot, second) =
        tokio::time::timeout(Duration::from_secs(2), async { tokio::join!(wait, change) })
            .await
            .unwrap();
    assert_eq!(second["status"], "scheduled");
    assert_eq!(snapshot["revision"], 2);
    let trip = &snapshot["trips"][0];
    assert_eq!(trip["method"], "waypoint");
    let stops = trip["stops"].as_array().unwrap();
    assert_eq!(stops.len(), 4);
    for (index, stop) in stops.iter().enumerate() {
        assert_eq!(stop["place"], place(index as u32));
        assert_eq!(
            stop["actions"][0]["type"],
            if index < 2 { "load" } else { "unload" }
        );
        assert_eq!(
            &stop["actions"][0]["bookingId"],
            if index % 2 == 0 {
                &first["id"]
            } else {
                &second["id"]
            }
        );
        assert_eq!(stop.get("incomingLeg").is_some(), index != 0);
    }
    let detail = get(&app, SHIPPER, "/bookings/B-0002").await;
    assert_eq!(detail["assignment"]["pickupAt"], stops[1]["arrivesAt"]);
    assert_eq!(detail["assignment"]["dropoffAt"], stops[3]["arrivesAt"]);
    assert_eq!(get(&app, SHIPPER, "/bookings").await[0]["id"], second["id"]);
    drop(app);
    let restarted = server(&dir, NOW, json!([]));
    assert_eq!(get(&restarted, DRIVER, SCHEDULE).await, snapshot);
    let mut off = driver();
    off["availability"] = json!([]);
    request(&restarted, DRIVER, "PUT", ME, off, 204).await;
    assert_eq!(
        get(&restarted, DRIVER, SCHEDULE).await,
        json!({"revision":3,"trips":[]})
    );
    assert_eq!(
        get(&restarted, SHIPPER, "/bookings/B-0001").await["status"],
        "unassigned"
    );
}

#[tokio::test]
async fn authorization_and_input_validation_are_scoped_and_atomic() {
    let dir = TempDir::new().unwrap();
    let app = server(&dir, NOW, json!([]));
    for (token, path, code) in [
        ("", ME, 401),
        ("unknown", ME, 401),
        (DRIVER, "/bookings", 403),
        (SHIPPER, ME, 403),
        (DRIVER, ME, 404),
        (DRIVER, "/drivers/me/schedule?after=-1", 400),
    ] {
        request(&app, token, "GET", path, Value::Null, code).await;
    }
    request(&app, SHIPPER, "PUT", "/warehouses/W", warehouse(), 201).await;
    assert_eq!(get(&app, "shipper-2", "/warehouses").await, json!([]));
    let mut order = load(1, 2);
    order["pickup"] = json!({"warehouseId":"W"});
    request(&app, "shipper-2", "POST", "/bookings", order.clone(), 422).await;
    book(&app, order).await;
    request(
        &app,
        "shipper-2",
        "GET",
        "/bookings/B-0001",
        Value::Null,
        404,
    )
    .await;
    assert_eq!(get(&app, "shipper-2", "/bookings").await, json!([]));
    for (field, value) in [
        (
            "pickup",
            json!({"warehouseId":"W","name":"X","lngLat":[12,34]}),
        ),
        ("dropoff", json!({"name":"X","lngLat":[12,99]})),
        ("pallets", json!(0)),
        ("readyAt", json!(END)),
        ("readyAt", json!("2026-12-12T09:00:00+09:00")),
        ("requestedMethod", json!("conventional")),
        ("shipperId", json!("S-02")),
    ] {
        let mut invalid = load(0, 2);
        invalid[field] = value;
        request(&app, SHIPPER, "POST", "/bookings", invalid, 422).await;
    }
    assert_eq!(
        get(&app, SHIPPER, "/bookings")
            .await
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let mut invalid = driver();
    invalid["availability"] = json!([driver()["availability"][0], driver()["availability"][0]]);
    request(&app, DRIVER, "PUT", ME, invalid, 422).await;
    let mut invalid = warehouse();
    invalid["vacancies"][0]["availablePallets"] = json!(11);
    request(&app, SHIPPER, "PUT", "/warehouses/W", invalid, 422).await;
    assert_eq!(
        get(&app, SHIPPER, "/warehouses").await[0]["capacityPallets"],
        10.0
    );
}

#[tokio::test]
async fn warehouse_capacity_is_shared_across_drivers_and_replanned() {
    let dir = TempDir::new().unwrap();
    let app = server(&dir, NOW, json!([]));
    let mut w = warehouse();
    w["vacancies"] = json!([{"startsAt":"2026-12-12T06:00:00Z","endsAt":"2026-12-12T06:05:00Z","availablePallets":2}]);
    request(&app, SHIPPER, "PUT", "/warehouses/W", w.clone(), 201).await;
    for token in [DRIVER, "driver-2"] {
        let mut d = driver();
        d["capacityPallets"] = json!(2);
        request(&app, token, "PUT", ME, d, 201).await;
    }
    let mut order = load(1, 2);
    order["pickup"] = json!({"warehouseId":"W"});
    book(&app, order.clone()).await;
    book(&app, order).await;
    let list = get(&app, SHIPPER, "/bookings").await;
    assert_eq!(
        list.as_array()
            .unwrap()
            .iter()
            .filter(|b| b["status"] == "scheduled")
            .count(),
        1
    );
    w["vacancies"][0]["endsAt"] = json!("2026-12-12T06:10:00Z");
    request(&app, SHIPPER, "PUT", "/warehouses/W", w, 204).await;
    let mut times = vec![];
    for token in [DRIVER, "driver-2"] {
        let schedule = get(&app, token, SCHEDULE).await;
        times.push(
            schedule["trips"][0]["stops"][0]["arrivesAt"]
                .as_str()
                .unwrap()
                .to_owned(),
        );
    }
    times.sort();
    assert_eq!(times, ["2026-12-12T06:00:00Z", "2026-12-12T06:05:00Z"]);
}

#[tokio::test]
async fn chilled_load_waits_for_an_eligible_truck_and_deadlines_are_hard() {
    let dir = TempDir::new().unwrap();
    let app = server(&dir, NOW, json!([]));
    request(&app, DRIVER, "PUT", ME, driver(), 201).await;
    let mut cold = load(0, 1);
    cold["chilled"] = json!(true);
    assert_eq!(book(&app, cold).await["status"], "unassigned");
    let mut d = driver();
    d["truckType"] = json!("chilled");
    request(&app, "driver-2", "PUT", ME, d, 201).await;
    assert_eq!(
        get(&app, "driver-2", SCHEDULE).await["trips"][0]["method"],
        "conventional"
    );
    assert_eq!(get(&app, DRIVER, SCHEDULE).await["trips"], json!([]));
    let mut late = load(0, 1);
    late["deliverBy"] = json!("2026-12-12T05:02:00Z");
    assert_eq!(book(&app, late).await["status"], "unassigned");
    let mut heavy = load(0, 1);
    heavy["pallets"] = json!(4.5);
    assert_eq!(book(&app, heavy).await["status"], "unassigned");
}

#[tokio::test]
async fn active_trips_are_preserved_and_completed_ones_expire() {
    let dir = TempDir::new().unwrap();
    let app = server(&dir, NOW, json!([]));
    request(&app, DRIVER, "PUT", ME, driver(), 201).await;
    book(&app, load(0, 1)).await;
    let snapshot = get(&app, DRIVER, SCHEDULE).await;
    drop(app);
    let active = server(&dir, "2026-12-12T05:01:00Z", json!([]));
    let mut d = driver();
    d["availability"] = json!([]);
    request(&active, DRIVER, "PUT", ME, d, 204).await;
    assert_eq!(get(&active, DRIVER, SCHEDULE).await, snapshot);
    drop(active);
    let later = server(&dir, END, json!([]));
    assert_eq!(
        get(&later, DRIVER, SCHEDULE).await,
        json!({"revision":2,"trips":[]})
    );
    assert_eq!(
        get(&later, SHIPPER, "/bookings/B-0001").await["status"],
        "scheduled"
    );
}

#[tokio::test]
async fn road_risk_is_scoped_by_airbee_cell_and_time() {
    let dir = TempDir::new().unwrap();
    let condition = json!({"lngLat":place(1)["lngLat"],"startsAt":START,"endsAt":"2026-12-12T06:00:00Z","risk":1.0,"speedKph":20});
    let app = server(&dir, NOW, json!([condition]));
    request(&app, DRIVER, "PUT", ME, driver(), 201).await;
    assert_eq!(book(&app, load(0, 1)).await["status"], "unassigned");
    let mut late = load(0, 1);
    late["readyAt"] = json!("2026-12-12T06:00:00Z");
    assert_eq!(book(&app, late).await["status"], "scheduled");
    assert_ne!(spatial::cell([139.4, 35.5]), spatial::cell([139.45, 35.5]));
}

#[tokio::test]
async fn last_delivery_and_live_position_override_shift_origin() {
    let dir = TempDir::new().unwrap();
    let app = server(&dir, NOW, json!([]));
    request(&app, DRIVER, "PUT", ME, driver(), 201).await;
    book(&app, load(0, 5)).await;
    drop(app);

    // After delivery at P5 there is no time to get back to P0.
    let now = "2026-12-12T07:00:00Z";
    let app = server(&dir, now, json!([]));
    let mut rush = load(0, 1);
    rush["readyAt"] = json!("2026-12-12T07:01:00Z");
    rush["deliverBy"] = json!("2026-12-12T07:22:00Z");
    assert_eq!(book(&app, rush).await["status"], "unassigned");

    let mut d = driver();
    d["location"] = json!({"lngLat":place(0)["lngLat"],"observedAt":now});
    request(&app, DRIVER, "PUT", ME, d.clone(), 204).await;
    assert_eq!(get(&app, DRIVER, ME).await, d);
    assert_eq!(
        get(&app, SHIPPER, "/bookings/B-0002").await["status"],
        "scheduled"
    );
    drop(app);
    let later = server(&dir, END, json!([]));
    assert!(get(&later, DRIVER, ME).await.get("location").is_none());
    request(&later, DRIVER, "PUT", ME, d, 422).await;
}

#[tokio::test]
async fn identical_endpoints_consolidate_and_a_removed_driver_is_notified() {
    let dir = TempDir::new().unwrap();
    let app = server(&dir, NOW, json!([]));
    request(&app, DRIVER, "PUT", ME, driver(), 201).await;
    let mut distant = driver();
    distant["availability"][0]["startPlace"] = place(5);
    request(&app, "driver-2", "PUT", ME, distant, 201).await;
    let (a, b) = tokio::join!(book(&app, load(0, 1)), book(&app, load(0, 1)));
    assert_ne!(a["id"], b["id"]);
    let first = get(&app, DRIVER, SCHEDULE).await;
    let trip = &first["trips"][0];
    assert_eq!(trip["method"], "conventional");
    assert_eq!(trip["loads"].as_object().unwrap().len(), 2);
    assert_eq!(trip["stops"][0]["actions"].as_array().unwrap().len(), 2);
    assert_eq!(get(&app, "driver-2", SCHEDULE).await["revision"], 0);
    let mut unavailable = driver();
    unavailable["availability"] = json!([]);
    request(&app, DRIVER, "PUT", ME, unavailable, 204).await;
    assert_eq!(
        get(&app, DRIVER, SCHEDULE).await,
        json!({"revision":3,"trips":[]})
    );
    let reassigned = get(&app, "driver-2", SCHEDULE).await;
    assert_eq!(reassigned["revision"], 1);
    assert_eq!(reassigned["trips"][0]["loads"], trip["loads"]);
}

#[test]
fn spatial_keys_keep_colliding_values_and_respect_time() {
    let mut layer = spatial::Layer::new();
    let key = spatial::cell([139.4, 35.5]);
    let now = parse_time(NOW).unwrap();
    let later = parse_time(START).unwrap();
    layer.insert(key, now, 1);
    layer.insert(key, now, 2);
    layer.insert(key, later, 3);
    layer.insert(spatial::cell([138.0, 36.0]), now, 4);
    assert_eq!(layer.through(key, now).copied().collect::<Vec<_>>(), [1, 2]);
    assert_eq!(
        layer.through(key, later).copied().collect::<Vec<_>>(),
        [1, 2, 3]
    );
}

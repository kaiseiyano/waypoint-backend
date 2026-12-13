use super::*;
use axum::{
    Json,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    routing::get as route_get,
};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
use tokio::net::TcpListener;

const KEY: &str = "sb_publishable_test";
const ALICE: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const BOB: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";

type Rows = Arc<Mutex<BTreeMap<&'static str, Value>>>;

fn identity(headers: &HeaderMap) -> Result<&'static str, StatusCode> {
    assert_eq!(headers["apikey"], KEY);
    match headers[header::AUTHORIZATION].to_str().unwrap() {
        "Bearer alice" | "Bearer refreshed" => Ok(ALICE),
        "Bearer bob" => Ok(BOB),
        "Bearer expired" => Err(StatusCode::FORBIDDEN),
        "Bearer outage" => Err(StatusCode::BAD_GATEWAY),
        _ => Err(StatusCode::UNAUTHORIZED),
    }
}

async fn user(headers: HeaderMap) -> Result<Json<Value>, StatusCode> {
    // This deliberately disagrees with user_access. Metadata cannot grant a role.
    Ok(Json(
        json!({"id":identity(&headers)?, "user_metadata":{"role":"driver"}}),
    ))
}

async fn access(
    State(rows): State<Rows>,
    Query(query): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    let id = identity(&headers)?;
    assert_eq!(query["user_id"], format!("eq.{id}"));
    assert_eq!(query["select"], "user_id,roles,driver_id,shipper_id");
    Ok(Json(
        rows.lock().unwrap().get(id).cloned().unwrap_or(json!([])),
    ))
}

async fn app_with_supabase(dir: &TempDir) -> (Router, Rows) {
    let rows = Rows::default();
    let provider = Router::new()
        .route("/auth/v1/user", route_get(user))
        .route("/rest/v1/user_access", route_get(access))
        .with_state(rows.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, provider).await.unwrap() });

    // Even with local.json present, only Supabase may authorize these requests.
    let config: Config = serde_json::from_str(include_str!("../../local.json")).unwrap();
    let auth = Auth::new(config.accounts, Some(&url), Some(KEY)).unwrap();
    let app = api::router(
        dir.path().join("db.json"),
        config.conditions,
        Some(parse_time(NOW).unwrap()),
        auth,
    )
    .unwrap();
    (app, rows)
}

#[tokio::test]
async fn welcome_role_is_immediate_and_unlinked_users_have_private_records() {
    let dir = TempDir::new().unwrap();
    let (app, rows) = app_with_supabase(&dir).await;
    for roles in [json!([]), json!(["dispatcher"])] {
        rows.lock()
            .unwrap()
            .insert(ALICE, json!([{"user_id":ALICE,"roles":roles}]));
        request(&app, "alice", "GET", ME, Value::Null, 403).await;
    }
    for id in [ALICE, BOB] {
        rows.lock().unwrap().insert(
            id,
            json!([{
                "user_id": id, "roles": ["dispatcher", "shipper", "driver"],
                "driver_id": null, "shipper_id": null
            }]),
        );
    }
    request(&app, "alice", "GET", SCHEDULE, Value::Null, 403).await;
    request(&app, "alice", "PUT", "/warehouses/W", warehouse(), 201).await;
    request(&app, "alice", "POST", "/bookings", load(0, 1), 201).await;
    assert_eq!(
        get(&app, "refreshed", "/bookings/B-0001").await["load"]["cargo"],
        "Rice"
    );
    assert_eq!(
        get(&app, "refreshed", "/warehouses").await[0]["warehouseId"],
        "W"
    );
    assert_eq!(get(&app, "bob", "/bookings").await, json!([]));
    assert_eq!(get(&app, "bob", "/warehouses").await, json!([]));
    request(&app, "bob", "GET", "/bookings/B-0001", Value::Null, 404).await;
}

#[tokio::test]
async fn drivers_are_scoped_and_only_the_matching_role_link_is_used() {
    let dir = TempDir::new().unwrap();
    let (app, rows) = app_with_supabase(&dir).await;
    for id in [ALICE, BOB] {
        rows.lock().unwrap().insert(
            id,
            json!([{
                "user_id":id, "roles":["driver"], "driver_id":null, "shipper_id":"S-08"
            }]),
        );
    }
    request(&app, "alice", "PUT", ME, driver(), 201).await;
    assert_eq!(get(&app, "refreshed", ME).await, driver());
    request(&app, "bob", "GET", ME, Value::Null, 404).await;
    request(&app, "bob", "GET", "/warehouses", Value::Null, 403).await;
    rows.lock().unwrap().insert(
        BOB,
        json!([{"user_id":BOB,"roles":["driver"],"driver_id":"D-07"}]),
    );
    request(&app, "bob", "PUT", ME, driver(), 201).await;
    assert_eq!(get(&app, "bob", SCHEDULE).await["revision"], 0);
    rows.lock().unwrap().insert(
        ALICE,
        json!([{"user_id":ALICE,"roles":["shipper"],"shipper_id":"S-08"}]),
    );
    request(&app, "alice", "GET", ME, Value::Null, 403).await;
    request(&app, "alice", "POST", "/bookings", load(0, 1), 201).await;
    let saved: Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("db.json")).unwrap()).unwrap();
    assert_eq!(saved["drivers"]["D-07"], driver());
    assert_eq!(saved["orders"][0]["owner"], "S-08");
}

#[tokio::test]
async fn auth_fails_closed_for_invalid_tokens_unavailable_services_and_inconsistent_rows() {
    let dir = TempDir::new().unwrap();
    let (app, rows) = app_with_supabase(&dir).await;
    for (token, status) in [
        ("", 401),
        ("unknown", 401),
        ("expired", 401),
        (DRIVER, 401),
        (SHIPPER, 401),
        ("outage", 503),
        ("alice", 403),
    ] {
        request(&app, token, "GET", SCHEDULE, Value::Null, status).await;
    }
    let valid = json!({"user_id":ALICE, "roles":["driver"]});
    for response in [
        json!([{"user_id":BOB, "roles":["driver"]}]),
        json!([valid, valid]),
        json!({"error":"internal detail"}),
    ] {
        rows.lock().unwrap().insert(ALICE, response);
        let body = request(&app, "alice", "PUT", ME, driver(), 503).await;
        assert_eq!(body["code"], "auth_unavailable");
        assert!(!body.to_string().contains("internal detail"));
    }
    assert!(!dir.path().join("db.json").exists());
}

#[test]
fn incomplete_or_unsafe_supabase_settings_do_not_enable_demo_access() {
    let url = Some("https://example.supabase.co");
    for (url, key) in [
        (url, None),
        (None, Some(KEY)),
        (url, Some(" ")),
        (Some("http://example.org"), Some(KEY)),
        (url, Some("sb_secret_test")),
    ] {
        let config: Config = serde_json::from_str(include_str!("../../local.json")).unwrap();
        assert!(Auth::new(config.accounts, url, key).is_err());
    }
}

#[tokio::test]
async fn a_custom_data_file_cannot_expose_supabase_records_to_demo_tokens_or_another_project() {
    let dir = TempDir::new().unwrap();
    let (app, rows) = app_with_supabase(&dir).await;
    rows.lock().unwrap().insert(
        ALICE,
        json!([{"user_id":ALICE, "roles":["driver"], "driver_id":"D-01"}]),
    );
    request(&app, "alice", "PUT", ME, driver(), 201).await;
    drop(app);
    let config: Config = serde_json::from_str(include_str!("../../local.json")).unwrap();
    for auth in [
        Auth::new(config.accounts, None, None).unwrap(),
        Auth::new(
            BTreeMap::new(),
            Some("https://other.supabase.co"),
            Some(KEY),
        )
        .unwrap(),
    ] {
        assert!(api::router(dir.path().join("db.json"), vec![], None, auth).is_err());
    }
}

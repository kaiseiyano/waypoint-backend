use crate::{
    model::*,
    spatial::{Condition, Roads},
    store::{Record, Store, WriteError},
};
use axum::{
    Json, Router,
    extract::{
        FromRequest, FromRequestParts, Path, Query, Request, State, rejection::JsonRejection,
    },
    http::{HeaderValue, Method, StatusCode, header, request::Parts},
    response::{IntoResponse, Response},
    routing::{get, put},
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::PathBuf, sync::Arc, time::Duration};
use tower_http::cors::{AllowOrigin, CorsLayer};

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Account {
    Shipper(String),
    Driver(String),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    accounts: BTreeMap<String, Account>,
    #[serde(default)]
    conditions: Vec<Condition>,
}

#[derive(Clone)]
struct App {
    store: Arc<Store>,
    accounts: Arc<BTreeMap<String, Account>>,
}

pub fn router(
    path: PathBuf,
    config: Config,
    now: Option<Time>,
) -> Result<Router, Box<dyn std::error::Error>> {
    let store = Store::open(path, Roads::new(config.conditions)?, now)?;
    store.start_expiry();
    let app = App {
        store,
        accounts: Arc::new(config.accounts),
    };
    let cors = CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(|origin: &HeaderValue, _| {
            origin
                .to_str()
                .ok()
                .and_then(|s| s.parse::<axum::http::Uri>().ok())
                .is_some_and(|u| {
                    matches!(u.scheme_str(), Some("http" | "https"))
                        && matches!(u.host(), Some("localhost" | "127.0.0.1" | "[::1]"))
                })
        }))
        .allow_methods([Method::GET, Method::PUT, Method::POST])
        .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE])
        .expose_headers([header::LOCATION]);
    let routes = Router::new()
        .route("/bookings", get(list_bookings).post(create_booking))
        .route("/bookings/{id}", get(get_booking))
        .route("/warehouses", get(list_warehouses))
        .route("/warehouses/{id}", put(put_warehouse))
        .route("/drivers/me", get(get_driver).put(put_driver))
        .route("/drivers/me/schedule", get(schedule));
    Ok(Router::new()
        .nest("/api/v1", routes)
        .fallback(async || ApiError::missing())
        .method_not_allowed_fallback(async || {
            ApiError(
                StatusCode::METHOD_NOT_ALLOWED,
                "method_not_allowed",
                "Unsupported method.".into(),
            )
        })
        .layer(cors)
        .with_state(app))
}

struct ApiError(StatusCode, &'static str, String);
impl ApiError {
    fn missing() -> Self {
        Self(
            StatusCode::NOT_FOUND,
            "not_found",
            "Record not found.".into(),
        )
    }
    fn bad(msg: &str) -> Self {
        Self(StatusCode::BAD_REQUEST, "invalid_request", msg.into())
    }
}

impl From<WriteError> for ApiError {
    fn from(value: WriteError) -> Self {
        match value {
            WriteError::Invalid(msg) => Self(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_input",
                msg.into(),
            ),
            WriteError::Storage(e) => {
                eprintln!("Commit failed: {e}");
                Self(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "storage_error",
                    "Could not save changes.".into(),
                )
            }
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"code":self.1,"message":self.2}))).into_response()
    }
}

fn account<'a>(parts: &Parts, app: &'a App) -> Result<&'a Account, ApiError> {
    parts
        .headers
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.split_once(' '))
        .filter(|(scheme, token)| scheme.eq_ignore_ascii_case("Bearer") && !token.is_empty())
        .and_then(|(_, token)| app.accounts.get(token))
        .ok_or_else(|| {
            ApiError(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "Provide a valid bearer token.".into(),
            )
        })
}

struct Shipper(String);
struct DriverId(String);

impl FromRequestParts<App> for Shipper {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self, ApiError> {
        match account(parts, app)? {
            Account::Shipper(id) => Ok(Self(id.clone())),
            _ => Err(ApiError(
                StatusCode::FORBIDDEN,
                "forbidden",
                "Shipper account required.".into(),
            )),
        }
    }
}
impl FromRequestParts<App> for DriverId {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self, ApiError> {
        match account(parts, app)? {
            Account::Driver(id) => Ok(Self(id.clone())),
            _ => Err(ApiError(
                StatusCode::FORBIDDEN,
                "forbidden",
                "Driver account required.".into(),
            )),
        }
    }
}

struct Body<T>(T);
impl<T: DeserializeOwned + Send> FromRequest<App> for Body<T> {
    type Rejection = ApiError;
    async fn from_request(req: Request, app: &App) -> Result<Self, ApiError> {
        match Json::<T>::from_request(req, app).await {
            Ok(Json(v)) => Ok(Self(v)),
            Err(e @ JsonRejection::JsonDataError(_)) => Err(ApiError(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_input",
                e.body_text(),
            )),
            Err(e) => Err(ApiError::bad(&e.body_text())),
        }
    }
}

fn summary(b: &Booking) -> Value {
    let status = match b.outcome {
        Outcome::Pending => "pending",
        Outcome::Scheduled { .. } => "scheduled",
        Outcome::Unassigned { .. } => "unassigned",
    };
    json!({"id":b.id,"cargo":b.load.cargo,"status":status})
}

async fn create_booking(
    Shipper(owner): Shipper,
    State(app): State<App>,
    Body(load): Body<Load>,
) -> Result<impl IntoResponse, ApiError> {
    let n = app
        .store
        .update(move |db, _| {
            load.validate(db.warehouses.get(&owner))?;
            let n = db.orders.len();
            let booking = Booking {
                id: format!("B-{:04}", n + 1),
                load,
                outcome: Outcome::Pending,
            };
            db.orders.push(Record { owner, booking });
            Ok(n)
        })
        .await?;
    let db = app.store.read();
    let booking = &db.orders[n].booking;
    Ok((
        StatusCode::CREATED,
        [(header::LOCATION, format!("/api/v1/bookings/{}", booking.id))],
        Json(summary(booking)),
    ))
}

async fn list_bookings(Shipper(owner): Shipper, State(app): State<App>) -> Json<Vec<Value>> {
    Json(
        app.store
            .read()
            .orders
            .iter()
            .rev()
            .filter(|r| r.owner == owner)
            .map(|r| summary(&r.booking))
            .collect(),
    )
}

async fn get_booking(
    Shipper(owner): Shipper,
    State(app): State<App>,
    Path(id): Path<String>,
) -> Result<Json<Booking>, ApiError> {
    app.store
        .read()
        .orders
        .iter()
        .find(|r| r.owner == owner && r.booking.id == id)
        .map(|r| Json(r.booking.clone()))
        .ok_or_else(ApiError::missing)
}

async fn list_warehouses(Shipper(owner): Shipper, State(app): State<App>) -> Json<Vec<Value>> {
    let db = app.store.read();
    Json(
        db.warehouses
            .get(&owner)
            .into_iter()
            .flatten()
            .map(|(id, w)| {
                let mut value = json!(w);
                value["warehouseId"] = json!(id);
                value
            })
            .collect(),
    )
}

fn saved(replaced: bool) -> StatusCode {
    if replaced {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::CREATED
    }
}

async fn put_warehouse(
    Shipper(owner): Shipper,
    State(app): State<App>,
    Path(id): Path<String>,
    Body(warehouse): Body<Warehouse>,
) -> Result<StatusCode, ApiError> {
    warehouse.validate().map_err(WriteError::Invalid)?;
    let replaced = app
        .store
        .update(move |db, _| {
            Ok(db
                .warehouses
                .entry(owner)
                .or_default()
                .insert(id, warehouse)
                .is_some())
        })
        .await?;
    Ok(saved(replaced))
}

async fn get_driver(
    DriverId(id): DriverId,
    State(app): State<App>,
) -> Result<Json<Driver>, ApiError> {
    let mut driver = app
        .store
        .read()
        .drivers
        .get(&id)
        .cloned()
        .ok_or_else(ApiError::missing)?;
    if !driver.on_shift(app.store.now()) {
        driver.location = None;
    }
    Ok(Json(driver))
}

async fn put_driver(
    DriverId(id): DriverId,
    State(app): State<App>,
    Body(driver): Body<Driver>,
) -> Result<StatusCode, ApiError> {
    let replaced = app
        .store
        .update(move |db, now| {
            driver.validate(now)?;
            Ok(db.drivers.insert(id, driver).is_some())
        })
        .await?;
    Ok(saved(replaced))
}

#[derive(Deserialize)]
struct Cursor {
    after: Option<u64>,
}

async fn schedule(
    DriverId(id): DriverId,
    State(app): State<App>,
    cursor: Result<Query<Cursor>, axum::extract::rejection::QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(Cursor { after }) =
        cursor.map_err(|_| ApiError::bad("after must be a non-negative integer."))?;
    // Subscribe before reading so an update cannot fall between the read
    // and the wait. Unrelated writes never reset the timeout.
    let mut receiver = app.store.subscribe();
    let wait = async {
        loop {
            {
                let db = receiver.borrow_and_update();
                let empty = Schedule::default();
                let schedule = db.schedules.get(&id).unwrap_or(&empty);
                if after != Some(schedule.revision) {
                    return Json(schedule).into_response();
                }
            }
            if receiver.changed().await.is_err() {
                return StatusCode::NO_CONTENT.into_response();
            }
        }
    };
    Ok(tokio::time::timeout(Duration::from_secs(25), wait)
        .await
        .unwrap_or_else(|_| StatusCode::NO_CONTENT.into_response()))
}

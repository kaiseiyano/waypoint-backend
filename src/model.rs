use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize, de::Error};
use std::collections::BTreeMap;

pub type Time = DateTime<Utc>;
pub type Point = [f64; 2];
pub type Validation = Result<(), &'static str>;

pub fn parse_time(value: &str) -> Result<Time, &'static str> {
    let time = DateTime::parse_from_rfc3339(value)
        .map_err(|_| "Use a UTC timestamp ending in Z.")?
        .to_utc();
    if !value.ends_with('Z') {
        return Err("Use a UTC timestamp ending in Z.");
    }
    Ok(time)
}

pub fn utc<'de, D: Deserializer<'de>>(d: D) -> Result<Time, D::Error> {
    parse_time(&String::deserialize(d)?).map_err(D::Error::custom)
}

pub fn check_point([lon, lat]: Point) -> Validation {
    if !(-180.0..=180.0).contains(&lon) || !(-90.0..=90.0).contains(&lat) {
        return Err("Expected [longitude, latitude] in degrees.");
    }
    Ok(())
}

fn check_windows(mut windows: Vec<(Time, Time)>) -> Validation {
    windows.sort_unstable();
    if windows.iter().any(|(start, end)| start >= end) {
        return Err("A window must start before it ends.");
    }
    if windows.windows(2).any(|p| p[0].1 > p[1].0) {
        return Err("Time windows must not overlap.");
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Place {
    pub name: String,
    pub lng_lat: Point,
}

impl Place {
    pub fn validate(&self) -> Validation {
        if self.name.trim().is_empty() {
            return Err("A place name is required.");
        }
        check_point(self.lng_lat)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum Location {
    Warehouse {
        #[serde(rename = "warehouseId")]
        warehouse_id: String,
    },
    Place(Place),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Vacancy {
    #[serde(deserialize_with = "utc")]
    pub starts_at: Time,
    #[serde(deserialize_with = "utc")]
    pub ends_at: Time,
    pub available_pallets: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Warehouse {
    pub place: Place,
    pub capacity_pallets: f64,
    pub vacancies: Vec<Vacancy>,
}

impl Warehouse {
    pub fn validate(&self) -> Validation {
        self.place.validate()?;
        if self.capacity_pallets <= 0.0
            || self
                .vacancies
                .iter()
                .any(|v| !(0.0..=self.capacity_pallets).contains(&v.available_pallets))
        {
            return Err("Check warehouse capacity and free pallet counts.");
        }
        check_windows(
            self.vacancies
                .iter()
                .map(|v| (v.starts_at, v.ends_at))
                .collect(),
        )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Shift {
    #[serde(deserialize_with = "utc")]
    pub starts_at: Time,
    #[serde(deserialize_with = "utc")]
    pub ends_at: Time,
    pub start_place: Place,
}

impl Shift {
    pub fn contains(&self, t: Time) -> bool {
        self.starts_at <= t && t < self.ends_at
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Position {
    pub lng_lat: Point,
    #[serde(deserialize_with = "utc")]
    pub observed_at: Time,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum TruckType {
    Dry,
    Chilled,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Driver {
    pub truck_type: TruckType,
    pub capacity_pallets: f64,
    pub availability: Vec<Shift>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "position"
    )]
    pub location: Option<Position>,
}

// Omitting a live fix is valid. An explicit JSON null is not a position.
fn position<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Position>, D::Error> {
    Position::deserialize(d).map(Some)
}

impl Driver {
    pub fn on_shift(&self, now: Time) -> bool {
        self.location.as_ref().is_some_and(|fix| {
            fix.observed_at <= now
                && self
                    .availability
                    .iter()
                    .any(|s| s.contains(now) && s.contains(fix.observed_at))
        })
    }

    pub fn validate(&self, now: Time) -> Validation {
        if self.capacity_pallets <= 0.0 {
            return Err("Truck capacity must be positive.");
        }
        for shift in &self.availability {
            shift.start_place.validate()?;
        }
        if let Some(fix) = &self.location {
            check_point(fix.lng_lat)?;
            if !self.on_shift(now) {
                return Err(
                    "Location must be observed during the current shift and cannot be in the future.",
                );
            }
        }
        check_windows(
            self.availability
                .iter()
                .map(|s| (s.starts_at, s.ends_at))
                .collect(),
        )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Dimensions {
    pub length: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Load {
    pub cargo: String,
    pub pallets: f64,
    pub dimensions_cm: Dimensions,
    pub pickup: Location,
    pub dropoff: Location,
    #[serde(deserialize_with = "utc")]
    pub ready_at: Time,
    #[serde(deserialize_with = "utc")]
    pub deliver_by: Time,
    pub chilled: bool,
}

impl Load {
    pub fn validate(&self, warehouses: Option<&BTreeMap<String, Warehouse>>) -> Validation {
        let d = &self.dimensions_cm;
        if self.cargo.trim().is_empty()
            || self.pallets <= 0.0
            || d.length <= 0.0
            || d.width <= 0.0
            || d.height <= 0.0
        {
            return Err("Supply a cargo description and positive pallet count and dimensions.");
        }
        if self.ready_at >= self.deliver_by {
            return Err("readyAt must precede deliverBy.");
        }
        for location in [&self.pickup, &self.dropoff] {
            match location {
                Location::Place(place) => place.validate()?,
                Location::Warehouse { warehouse_id } => {
                    if !warehouses.is_some_and(|ws| ws.contains_key(warehouse_id)) {
                        return Err("Unknown warehouse for this shipper.");
                    }
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Method {
    Conventional,
    Waypoint,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Assignment {
    pub method: Method,
    pub pickup_at: Time,
    pub dropoff_at: Time,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum Outcome {
    Pending,
    Scheduled { assignment: Assignment },
    Unassigned { reason: String },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Booking {
    pub id: String,
    pub load: Load,
    #[serde(flatten)]
    pub outcome: Outcome,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Cargo {
    pub cargo: String,
    pub pallets: f64,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Handling {
    Load,
    Unload,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Action {
    #[serde(rename = "type")]
    pub kind: Handling,
    pub booking_id: String,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Leg {
    pub distance_meters: u64,
    pub travel_seconds: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Stop {
    pub id: String,
    pub place: Place,
    pub arrives_at: Time,
    pub departs_at: Time,
    pub actions: Vec<Action>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub incoming_leg: Option<Leg>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Trip {
    pub id: String,
    pub method: Method,
    pub loads: BTreeMap<String, Cargo>,
    pub stops: Vec<Stop>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Schedule {
    pub revision: u64,
    pub trips: Vec<Trip>,
}

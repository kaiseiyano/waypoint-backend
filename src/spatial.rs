//! Time-stamped spatial layers shared by the planner. Each key can have multiple
//! values (including different customers at the same building).
use crate::model::{Leg, Point, Time, Validation, check_point, utc};
use serde::Deserialize;
use spatial_id::{
    SingleId,
    geometry::{Coordinate, Point as _},
    time::Interval,
};
use std::collections::BTreeMap;

pub type Cell = SingleId;

pub fn cell([lon, lat]: Point) -> Cell {
    // Web Mercator has a smaller latitude range than WGS84. Only the index
    // is projected to the edge. Keep original coordinates for distances.
    Coordinate::new(lat.clamp(-85.0511, 85.0511), lon, 0.0)
        .and_then(|p| p.single_id(14u8))
        .expect("validated longitude and projected latitude")
}

fn key(cell: Cell, at: Time) -> SingleId {
    let seconds = at.timestamp().clamp(0, Interval::MAX_SECONDS as i64 - 1) as u64;
    cell.with_time_at(Interval::SECOND, seconds)
        .expect("bounded AirBee time")
}

pub struct Layer<T>(BTreeMap<SingleId, Vec<T>>);

impl<T> Layer<T> {
    pub fn new() -> Self {
        Self(BTreeMap::new())
    }

    pub fn insert(&mut self, cell: Cell, start: Time, value: T) {
        self.0.entry(key(cell, start)).or_default().push(value);
    }

    // Index the start only, so long windows take constant space. Callers
    // intersect the original precise intervals after selecting a spatial cell.
    pub fn through(&self, cell: Cell, end: Time) -> impl Iterator<Item = &T> {
        self.0
            .range(key(cell, Time::MIN_UTC)..=key(cell, end))
            .flat_map(|(_, v)| v)
    }

    pub fn into_values(self) -> impl Iterator<Item = T> {
        self.0.into_values().flatten()
    }
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Condition {
    pub lng_lat: Point,
    #[serde(deserialize_with = "utc")]
    pub starts_at: Time,
    #[serde(deserialize_with = "utc")]
    pub ends_at: Time,
    pub speed_kph: f64,
    pub risk: f64,
}

pub struct Roads {
    conditions: Layer<Condition>,
}

impl Roads {
    pub fn new(conditions: Vec<Condition>) -> Result<Self, &'static str> {
        let mut layer = Layer::new();
        for c in conditions {
            c.validate()?;
            layer.insert(cell(c.lng_lat), c.starts_at, c);
        }
        Ok(Self { conditions: layer })
    }

    /// Local road approximation. Cost combines seconds of driving with
    /// distance and risk penalties. Closed cells cannot be traversed.
    pub fn travel(&self, from: Point, to: Point, at: Time) -> Option<(Leg, u64)> {
        if from == to {
            return Some((
                Leg {
                    distance_meters: 0,
                    travel_seconds: 0,
                },
                0,
            ));
        }
        let mut speed: f64 = 50.0;
        let mut risk: f64 = 0.0;
        if !self.conditions.0.is_empty() {
            // Wrap longitude to sample the short path across the antimeridian.
            let delta = (to[0] - from[0] + 180.0).rem_euclid(360.0) - 180.0;
            let midpoint = [
                (from[0] + delta / 2.0 + 180.0).rem_euclid(360.0) - 180.0,
                (from[1] + to[1]) / 2.0,
            ];
            for p in [from, midpoint, to] {
                for c in self.conditions.through(cell(p), at) {
                    if c.starts_at <= at && at < c.ends_at {
                        speed = speed.min(c.speed_kph);
                        risk = risk.max(c.risk);
                    }
                }
            }
        }
        if risk == 1.0 {
            return None;
        }
        let [x1, y1] = from.map(f64::to_radians);
        let [x2, y2] = to.map(f64::to_radians);
        let a =
            ((y2 - y1) / 2.0).sin().powi(2) + y1.cos() * y2.cos() * ((x2 - x1) / 2.0).sin().powi(2);
        let meters = (1.25 * 2.0 * 6_371_000.0 * a.sqrt().min(1.0).asin()).ceil();
        let seconds = (meters * 3.6 / speed).ceil();
        let cost = seconds * (1.0 + 2.0 * risk) + meters / 25.0;
        Some((
            Leg {
                distance_meters: meters as u64,
                travel_seconds: seconds as i64,
            },
            cost.round() as u64,
        ))
    }
}

impl Condition {
    fn validate(&self) -> Validation {
        check_point(self.lng_lat)?;
        if self.starts_at >= self.ends_at
            || !(1.0..=50.0).contains(&self.speed_kph)
            || !(0.0..=1.0).contains(&self.risk)
        {
            return Err("Invalid road window, speed (1–50 km/h) or risk (0–1).");
        }
        Ok(())
    }
}
